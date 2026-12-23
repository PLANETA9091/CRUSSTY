//! Brick 15: javacore — patch the WHOLE JVM, not just kernel classes.
//!
//! The transform engine already applies registered rules to every class the
//! ClassFileLoadHook delivers — including `java.*`/`jdk.*` — but only at
//! LOAD time. Classes the JVM loaded before a module registered (java.base
//! is long up by the time modules run) can only be patched by
//! **retransformation**: JVMTI re-sends a loaded class's ORIGINAL bytes
//! through the same pipeline, where transform rules, SDK byte hooks and the
//! graft engine all see it.
//!
//! This brick is that bulk primitive: walk `GetLoadedClasses`, keep every
//! class whose internal name matches a pattern (the same wildcard grammar as
//! transform rules: `x`, `x*`, `*x`, `*`), batch them through
//! `RetransformClasses`, then re-bind any graft natives on the classes the
//! graft engine rewrote (retransformation does not re-fire ClassPrepare).
//!
//! Cost warning: a sweep recompiles every touched class (interpreter entry
//! is immediate, JIT re-queues lazily) — it is an explicit opt-in, never run
//! automatically. Modules trigger it via the platform API
//! (`java_retransform_sweep`) or a runtime env var boots one after startup.

use std::ffi::c_char;
use std::sync::atomic::Ordering;

/// The jvmti-bindings' raw JNI sys types (its own `jni` module — see
/// graft.rs): GetLoadedClasses/RetransformClasses speak THIS jclass, not the
/// jni crate's.
use jni::signature::RuntimeMethodSignature;
use jvmti_bindings::prelude::Jvmti;
use jvmti_bindings::sys::jni as jni_sys;

/// Sweep-batch size: RetransformClasses takes an array; 64 keeps every call
/// well inside the JVMTI allocation comfort zone while a `*` sweep over a
/// whole server (~10-20k classes) finishes in a few hundred batches.
const SWEEP_BATCH: usize = 64;

/// Filter for the sweep: `None` matches EVERY loaded class (the whole JVM);
/// `Some(pattern)` uses the transform rule grammar via
/// `transform::matches_pattern`. Returns the matched internal names plus a
/// **retransformability pre-filter**: JVMTI's own `IsModifiableClass`
/// gate (hidden classes — lambdas! — primitive arrays and primitives are
/// NOT retransformable; a batch containing one fails wholesale with
/// INVALID_CLASS, which the first real-world `*` sweep proved loudly).
fn filter_loaded(pattern: Option<&str>) -> Result<Vec<(String, jni_sys::jclass)>, String> {
    let env = crate::jvmti_env().ok_or("no jvmti env")?;
    let classes = env
        .get_loaded_classes()
        .map_err(|e| format!("get_loaded_classes: {e:?}"))?;
    let mut out = Vec::new();
    for cls in classes {
        // get_class_signature returns "Lname;" — normalize to internal form.
        // Array classes ("[L...;") and primitives fail the strip and are
        // dropped here, before the (cheap) modifiable check below.
        let name = env.get_class_signature(cls).ok().and_then(|(sig, _)| {
            sig.strip_prefix('L')
                .and_then(|s| s.strip_suffix(';'))
                .map(|s| s.to_string())
        });
        if let Some(name) = name {
            let hit = match pattern {
                None => true,
                Some(p) => super::transform::matches_pattern(p, &name),
            };
            if hit && env.is_modifiable_class(cls).unwrap_or(false) {
                out.push((name, cls));
            }
        }
    }
    Ok(out)
}

/// Retransform one loaded class by internal name — the graft-purge restore
/// path. Runs on any thread (attaches itself). Returns Err with the JVMTI
/// error name on failure.
pub fn retransform_one(internal_name: &str) -> Result<(), String> {
    crate::with_attached_public(|| {
        let matched = filter_loaded(Some(internal_name))?;
        let Some((_, cls)) = matched.into_iter().find(|(n, _)| n == internal_name) else {
            return Err("class not loaded".to_string());
        };
        // The retransform pipeline re-runs the CFLH with Dispatch-mode grafts
        // (retransformation forbids schema changes) — the dispatch class must
        // exist and carry the bound natives BEFORE the pass.
        define_dispatch_for(&[internal_name]);
        let env = crate::jvmti_env().ok_or("no jvmti env")?;
        RETRANSFORM_GATE.store(true, Ordering::Release);
        let rc = env.retransform_classes(&[cls]);
        RETRANSFORM_GATE.store(false, Ordering::Release);
        rc.map_err(|e| format!("RetransformClasses: {e:?}"))?;
        Ok(())
    })
    .unwrap_or(Err("VM not attachable".to_string()))
}

/// Run a retransform sweep over every loaded class matching `pattern`
/// (`None` = the whole JVM). Returns the number of classes swept, or an
/// error string on failure. Classes are retransformed in batches; a batch
/// failure is logged and the sweep continues with the next batch (the count
/// only includes successfully retransformed classes).
///
/// Runs on the CALLING thread — module callers should invoke it from a
/// worker (the platform C bridge already runs it on the module's thread).
/// The caller must be an attached JVM thread or one that can attach
/// (any thread, once the VM is live).
pub fn sweep(pattern: Option<&str>) -> Result<usize, String> {
    let matched = filter_loaded(pattern)?;
    let total = matched.len();
    if total == 0 {
        return Ok(0);
    }
    let env = crate::jvmti_env().ok_or("no jvmti env")?;
    let mut swept = 0usize;
    let mut skipped = 0usize;
    // Dispatch classes first (the retransform runs the CFLH in Dispatch
    // mode; the bodies reference these classes).
    let names: Vec<&str> = matched.iter().map(|(n, _)| n.as_str()).collect();
    define_dispatch_for(&names);
    RETRANSFORM_GATE.store(true, Ordering::Release);
    let swept_result = (|| {
        let mut swept = 0usize;
        let mut skipped = 0usize;
        for batch in matched.chunks(SWEEP_BATCH) {
            let classes: Vec<jni_sys::jclass> = batch.iter().map(|(_, c)| *c).collect();
            let (ok, fail) = retransform_tolerant(&env, &classes);
            swept += ok;
            skipped += fail;
        }
        (swept, skipped)
    })();
    RETRANSFORM_GATE.store(false, Ordering::Release);
    swept = swept_result.0;
    skipped = swept_result.1;
    if skipped > 0 {
        // Classes may sneak in between IsModifiableClass and the batch call
        // (parallel loads, still-linking classes). The bisect fallback keeps
        // the sweep making progress; the residue is named, not silent.
        eprintln!(
            "[crussty-runtime] sweep: {skipped} class(es) skipped (not retransformable in this pass)"
        );
    }
    Ok(swept)
}

/// Retransform a batch with binary-search fallback: a batch fails WHOLESALE
/// when one member is un-retransformable (hidden classes appearing between
/// the pre-filter and the call, classes mid-link on parallel loads) — split
/// it until singletons, count the residue. Returns (swept, skipped).
fn retransform_tolerant(env: &Jvmti, batch: &[jni_sys::jclass]) -> (usize, usize) {
    match env.retransform_classes(batch) {
        Ok(()) => (batch.len(), 0),
        Err(e) => {
            if batch.len() == 1 {
                // JVMTI's most stubborn INVALID_CLASS case: the class was
                // DEFINED BEFORE the agent claimed can_retransform_classes —
                // and java.base's core (Object, String, Math, …) is defined
                // during JVM creation, before Agent_OnLoad ever runs. Those
                // are exactly the classes the user wants to reach, so fall
                // back to RedefineClasses (no such restriction): fetch the
                // pristine bytes from the runtime image, run the platform
                // pipeline over them, redefine.
                let name = env
                    .get_class_signature(batch[0])
                    .ok()
                    .and_then(|(sig, _)| {
                        sig.strip_prefix('L')
                            .and_then(|s| s.strip_suffix(';'))
                            .map(|s| s.to_string())
                    });
                let Some(name) = name else {
                    return (0, 1);
                };
                eprintln!(
                    "[crussty-runtime] sweep: retransform {name} refused ({e:?}) — redefine fallback"
                );
                match redefine_through_pipeline(env, &name, batch[0]) {
                    Ok(true) => return (1, 0),
                    Ok(false) => return (0, 0), // no patch matched — nothing to do
                    Err(red_e) => {
                        eprintln!(
                            "[crussty-runtime] sweep: skip {name} ({e:?}; redefine fallback also failed: {red_e})"
                        );
                        return (0, 1);
                    }
                }
            }
            let mid = batch.len() / 2;
            let (a, b) = batch.split_at(mid);
            let (ok_a, fail_a) = retransform_tolerant(env, a);
            let (ok_b, fail_b) = retransform_tolerant(env, b);
            (ok_a + ok_b, fail_a + fail_b)
        }
    }
}

// ---------------------------------------------------------------------------
// redefine fallback — the pre-capability classes
// ---------------------------------------------------------------------------
//
// `RedefineClasses` carries NO "defined before the capability" restriction —
// it takes explicit bytes. We fetch the class's PRISTINE bytes from the
// runtime image (`ClassLoader.getSystemResourceAsStream` — platform-module
// resources are visible through the application loader via jrt:/), run them
// through the platform pipeline (engine rules + grafts — everything is
// byte-level and idempotent) and redefine. Since JDK 11 redefinition may
// add private methods, the appended `crussty$graft$N` natives are legal
// here too.

/// Fetch the pristine class bytes of `internal_name` ("a/b/C") through the
/// system class loader's resource view (covers java.base via jrt:/).
fn fetch_class_resource(internal_name: &str) -> Result<Vec<u8>, String> {
    let resource = format!("{internal_name}.class");
    crate::with_attached_env(|env| -> Result<Vec<u8>, String> {
        use jni::objects::JValue;
        let cl_cls = env
            .find_class(jni::jni_str!("java/lang/ClassLoader"))
            .map_err(|e| format!("find ClassLoader: {e:?}"))?;
        let name_str = env
            .new_string(&resource)
            .map_err(|e| format!("new_string: {e:?}"))?;
        let stream = {
            let r = RuntimeMethodSignature::from_str("(Ljava/lang/String;)Ljava/io/InputStream;")
                .map_err(|e| format!("sig: {e:?}"))?;
            env.call_static_method(
                cl_cls,
                jni::jni_str!("getSystemResourceAsStream"),
                r.method_signature(),
                &[JValue::Object(&name_str)],
            )
            .map_err(|e| format!("getSystemResourceAsStream({resource}): {e:?}"))?
        };
        let stream_obj = stream
            .l()
            .map_err(|e| format!("stream: {e:?}"))?;
        if stream_obj.as_raw().is_null() {
            return Err(format!("resource {resource} not found"));
        }
        let mut out = Vec::new();
        loop {
            let buf = env
                .new_byte_array(65536)
                .map_err(|e| format!("new_byte_array: {e:?}"))?;
            let r = RuntimeMethodSignature::from_str("([B)I")
                .map_err(|e| format!("sig: {e:?}"))?;
            let n = env
                .call_method(
                    &stream_obj,
                    jni::jni_str!("read"),
                    r.method_signature(),
                    &[JValue::Object(&buf)],
                )
                .map_err(|e| format!("read: {e:?}"))?;
            let n = match n {
                jni::objects::JValueOwned::Int(v) => v,
                other => return Err(format!("read returned {}", other.type_name())),
            };
            if n <= 0 {
                break;
            }
            let chunk = env
                .convert_byte_array(&buf)
                .map_err(|e| format!("convert_byte_array: {e:?}"))?;
            out.extend_from_slice(&chunk[..n as usize]);
        }
        let r = RuntimeMethodSignature::from_str("()V").map_err(|e| format!("sig: {e:?}"))?;
        let _ = env.call_method(
            &stream_obj,
            jni::jni_str!("close"),
            r.method_signature(),
            &[],
        );
        Ok(out)
    })
    .unwrap_or(Err("VM not attachable".to_string()))
}

/// Redefine one class through the platform pipeline: pristine bytes → graft
/// pass → engine pass → RedefineClasses. Returns Ok(true) when the class
/// was redefined with patched bytes, Ok(false) when no patch matched
/// (nothing to do), Err on failure.
pub fn redefine_through_pipeline(
    env: &Jvmti,
    name: &str,
    cls: jni_sys::jclass,
) -> Result<bool, String> {
    let pristine = fetch_class_resource(name)?;
    let mut bytes = pristine.clone();
    let mut patched = false;
    // TEST GATE: raw redefine (no pipeline passes) — isolates whether
    // RedefineClasses itself accepts the class.
    if std::env::var_os("CRUSSTY_TEST_RAW_REDEFINE").is_some() {
        patched = true;
        let def = jvmti_bindings::sys::jvmti::jvmtiClassDefinition {
            klass: cls,
            class_byte_count: bytes.len() as i32,
            class_bytes: bytes.as_ptr() as *const u8,
        };
        return env
            .redefine_classes(&[def])
            .map(|_| true)
            .map_err(|e| format!("RedefineClasses(raw): {e:?}"));
    }
    // The same pipeline the CFLH runs, in the same order: graft first (whole
    // bodies), then the transform engine's probes. Both are pure byte work —
    // idempotent, safe to run twice over a class. The graft pass runs in
    // DISPATCH mode: RedefineClasses refuses schema changes (adding the
    // crussty$graft$N method), so the rewritten body invokes a runtime-defined
    // bootstrap class instead (define + bind the natives first).
    if super::graft::live_count() > 0 {
        crate::with_attached_env(|env| unsafe {
            super::graft::define_and_bind_dispatch(env, name)
        })
        .unwrap_or(Err("VM not attachable".to_string()))?;
        match super::graft::apply_with(name, &bytes, super::graft::ApplyMode::Dispatch) {
            Ok(Some(g)) => {
                bytes = g;
                patched = true;
            }
            Ok(None) => {}
            Err(e) => return Err(format!("graft pass: {e}")),
        }
    }
    if super::transform::global_engine().rule_count() > 0 {
        match super::transform::global_engine().apply(name, &bytes) {
            Ok(Some(t)) => {
                bytes = t.into_bytes();
                patched = true;
            }
            Ok(None) => {}
            Err(e) => return Err(format!("engine pass: {e}")),
        }
    }
    if !patched {
        return Ok(false);
    }
    eprintln!(
        "[crussty-runtime] redefine {name}: {} → {} bytes (pipeline-patched), RedefineClasses…",
        pristine.len(),
        bytes.len()
    );
    let def = jvmti_bindings::sys::jvmti::jvmtiClassDefinition {
        klass: cls,
        class_byte_count: bytes.len() as i32,
        class_bytes: bytes.as_ptr() as *const u8,
    };
    // RedefineClasses re-fires the ClassFileLoadHook with OUR bytes — the
    // platform pipeline must NOT run on them again (the inline graft would
    // append its native method to already-dispatch-patched bytes and the
    // JVM would reject the schema change). The bytes are final here.
    REDefINE_GATE.store(true, Ordering::Release);
    let rc = env.redefine_classes(&[def]);
    REDefINE_GATE.store(false, Ordering::Release);
    rc.map_err(|e| format!("RedefineClasses: {e:?}"))?;
    Ok(true)
}

/// Set while a RedefineClasses call is in flight on this process — the CFLH
/// graft pass checks it and passes the bytes through untouched (see
/// redefine_through_pipeline). The engine pass stays enabled: it is
/// idempotent and byte-count-neutral here.
pub static REDefINE_GATE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set while a RETRANSFORM batch driven by this brick is in flight. JVMTI's
/// retransformation forbids schema changes (methods may not be added), so
/// the CFLH graft pass must switch from Inline (define-time: the synthetic
/// native is appended to the target) to Dispatch (the body invokes a
/// runtime-defined bootstrap class — the schema is untouched).
pub static RETRANSFORM_GATE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Define + bind the dispatch classes for every class in `names` that
/// carries live grafts. Must run BEFORE the retransform whose rewritten
/// bodies will invoke them.
fn define_dispatch_for(names: &[&str]) {
    if super::graft::live_count() == 0 || names.is_empty() {
        return;
    }
    let with_grafts = super::graft::classes_with_live_grafts();
    crate::with_attached_env(|env| {
        for name in names {
            if with_grafts.contains(&name.to_string()) {
                if let Err(e) = unsafe { super::graft::define_and_bind_dispatch(env, name) } {
                    eprintln!(
                        "[crussty-runtime] dispatch class for {name} not defined: {e} — its grafts are inert this pass"
                    );
                }
            }
        }
    });
}

/// Sweep from the C bridge: `pattern` may be NULL (= every class).
///
/// # Safety
/// `pattern` must be NULL or a valid NUL-terminated string.
pub unsafe fn sweep_from_c(pattern: *const c_char) -> i32 {
    let pattern = if pattern.is_null() {
        None
    } else {
        Some(super::c_bridge::cstr(pattern).to_string())
    };
    match crate::with_attached_public(|| sweep(pattern.as_deref())) {
        Some(Ok(n)) => n as i32,
        Some(Err(e)) => {
            eprintln!("[crussty-runtime] javacore sweep failed: {e}");
            -1
        }
        None => -2, // could not attach (VM not live yet)
    }
}

/// Boot-time sweep runner (env `CRUSSTY_JVM_SWEEP=<pattern>`): waits for the
/// hook classes to be installed (the engine gate), then runs one sweep and
/// logs the summary. Called from bring_up when the env var is set.
pub fn schedule_boot_sweep(pattern: String) {
    std::thread::Builder::new()
        .name("crussty-jvm-sweep".into())
        .spawn(move || {
            // The sweep re-transforms through the engine; wait until the
            // platform is armed so the sweep sees the full rule set.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while !crate::hook_classes_ready() {
                if std::time::Instant::now() >= deadline {
                    eprintln!("[crussty-runtime] jvm sweep: engine never armed; skipping");
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            match crate::with_attached_public(|| sweep(Some(&pattern))) {
                Some(Ok(n)) => eprintln!(
                    "[crussty-runtime] jvm sweep '{pattern}': {n} class(es) retransformed"
                ),
                Some(Err(e)) => eprintln!("[crussty-runtime] jvm sweep '{pattern}' failed: {e}"),
                None => eprintln!("[crussty-runtime] jvm sweep: VM not attachable"),
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_size_is_sane() {
        // A 20k-class server sweeps in ~313 batches; the constant is part of
        // the documented contract, keep it pinned.
        assert_eq!(SWEEP_BATCH, 64);
        assert_eq!(20000usize.div_ceil(SWEEP_BATCH), 313);
    }
}
