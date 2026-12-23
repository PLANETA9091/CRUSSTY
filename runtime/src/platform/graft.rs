//! Brick 13: graft — replace a Java method body with a native Rust function.
//!
//! The natural extension of the transform brick: `Injection::MethodEntry`
//! only *prepends* a probe call, while a GRAFT **replaces the whole method
//! body** — the Java code does not run at all. The registered Rust function
//! becomes THE implementation of that method, which is how a module swaps a
//! JDK/kernel hot path ("java") for its own Rust code: allocation-free, no
//! interpreter overhead, no JIT warmup.
//!
//! # Mechanics
//!
//! A graft registration is `(class internal name, method name, descriptor,
//! fn pointer)`. On class load (or retransform) the engine rewrites the
//! class bytes:
//!
//! 1. the target method's `Code` attribute is replaced with a minimal body:
//!    load the arguments, `invokestatic`/`invokespecial` a synthetic
//!    `private static|instance native crussty$graft$N(<same descriptor>)`,
//!    return;
//! 2. the synthetic native method is **appended to the target class itself**
//!    (8 bytes of method_info, `attributes_count = 0`, no Code attribute);
//! 3. three constant-pool entries are appended (Utf8 name, NameAndType,
//!    Methodref → `this_class`) and `constant_pool_count` /
//!    `methods_count` are bumped.
//!
//! Because the injected native lives INSIDE the target class with the same
//! descriptor, the JVM hands the module function **typed** arguments through
//! the standard JNI native ABI — zero boxing, zero marshalling. A static
//! target binds as `(env, jclass, args...) -> ret`; an instance target as
//! `(env, jobject this, args...) -> ret` (the receiver is pushed by the
//! rewritten body's `aload_0`).
//!
//! The methodref of the synthetic native resolves lazily: the JVM binds
//! native methods via `RegisterNatives` at [`on_class_prepare`]
//! (JVMTI `ClassPrepare`, which fires after the class is defined but before
//! any of its methods execute). The whole-JVM sweep path
//! (`platform::javacore`) binds directly on the jclass it already holds.
//! The fn pointers are exactly what the module passed — the runtime never
//! calls them itself, so the ABI contract is "the pointer's signature must
//! match the target descriptor" (see cplug-abi `graft_register`).
//!
//! # Safety rails
//!
//! - `<init>`/`<clinit>` and `synchronized` targets are refused (constructor
//!   grafting breaks invariants; a synchronized body replaced silently
//!   changes monitor semantics);
//! - abstract/native targets (no `Code`) are skipped;
//! - an already-grafted body (starts with an invoke of `crussty$graft$*`)
//!   is skipped — retransformation replays the ORIGINAL class bytes, so this
//!   only guards against chained double-grafting by two hooks on one load;
//! - retransformation uses the pre-graft bytes by JVMTI contract, so a
//!   hot-reload purge (`purge_owner`) simply unregisters and retransforms
//!   the affected classes: their bodies return to the Java originals.
//!
//! # Rebuild strategy
//!
//! Like the transform engine, edits are SURGICAL: every byte outside the
//! appended constant-pool entries, the replaced `Code` payloads and the
//! appended method_infos is copied verbatim. The class is rebuilt by
//! concatenation (`front ++ new_cp ++ mid ++ new_methods ++ tail`) — no
//! third-party serializer — and the two structure counts shift by explicit
//! patches (`constant_pool_count` at file offset 8, `methods_count` at the
//! methods section head, both BEFORE any variable-length splice, so their
//! output positions are statically computable).

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use super::transform::{matches_pattern, parse_class, ClassFile, CodeAttr, Member};

/// One registered graft.
#[derive(Clone)]
struct GraftEntry {
    /// Per-class registration slot (0..n, assigned in registration order) —
    /// becomes the synthetic method index N (`crussty$graft$N`).
    slot: usize,
    method: String,
    descriptor: String,
    /// The module's native function pointer (usize for Send/Sync).
    fn_ptr: usize,
    /// (module id, library generation) from the registration window, like
    /// class hooks — hot reload purges exactly the replaced generation.
    owner: Option<(String, u64)>,
}

struct Registry {
    by_class: HashMap<String, Vec<GraftEntry>>,
    /// Classes whose bytes this brick actually rewrote (apply() produced a
    /// replacement): ClassPrepare binding only makes sense for those.
    grafted: std::collections::HashSet<String>,
}

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| {
        Mutex::new(Registry {
            by_class: HashMap::new(),
            grafted: std::collections::HashSet::new(),
        })
    })
}

/// Live graft count — the per-class-load fast gate (mirrors the transform
/// engine's `live_rules`; one acquire load instead of a registry lock).
static LIVE: AtomicUsize = AtomicUsize::new(0);

pub fn live_count() -> usize {
    LIVE.load(Ordering::Acquire)
}

/// Names of classes this brick actually rewrote (inline mode, define-time —
/// their `crussty$graft$N` natives bind via ClassPrepare).
pub fn grafted_classes() -> std::collections::HashSet<String> {
    match registry().lock() {
        Ok(r) => r.grafted.clone(),
        Err(_) => std::collections::HashSet::new(),
    }
}

/// Names of classes that currently carry registered grafts (registry view,
/// independent of whether their bytes were already rewritten — the
/// retransform/redefine passes need to know WHERE to define dispatch
/// classes before replaying the pipeline).
pub fn classes_with_live_grafts() -> std::collections::HashSet<String> {
    match registry().lock() {
        Ok(r) => r.by_class.keys().cloned().collect(),
        Err(_) => std::collections::HashSet::new(),
    }
}

/// Register a graft. Returns 0 on success, -1 on bad arguments, -2 when the
/// same (class, method, descriptor) is already grafted by ANOTHER owner,
/// -3 when the descriptor is not a parseable method descriptor, -4 on the
/// registry lock being poisoned (a previous panic — refuse rather than
/// risk a JVM-hosted write through a stale table).
///
/// # Safety
/// `class`/`method`/`descriptor` must be valid NUL-terminated strings for
/// the duration of the call; `fn_ptr` must point at a function whose ABI
/// matches the JNI native form of `descriptor` (static form:
/// `fn(env, jclass, ...args) -> ret`; instance form:
/// `fn(env, jobject this, ...args) -> ret`).
pub unsafe fn register(
    owner: Option<(String, u64)>,
    class: *const c_char,
    method: *const c_char,
    descriptor: *const c_char,
    fn_ptr: *const c_void,
) -> i32 {
    if class.is_null() || method.is_null() || descriptor.is_null() || fn_ptr.is_null() {
        eprintln!(
            "[crussty-runtime] graft register: null argument (class={:p} method={:p} desc={:p} fn={:p})",
            class, method, descriptor, fn_ptr
        );
        return -1;
    }
    let class = super::c_bridge::cstr(class).to_string();
    let method = super::c_bridge::cstr(method).to_string();
    let descriptor = super::c_bridge::cstr(descriptor).to_string();
    if parse_descriptor(&descriptor).is_none() {
        eprintln!(
            "[crussty-runtime] graft {class}#{method}{descriptor}: not a method descriptor"
        );
        return -3;
    }
    if method.starts_with('<') {
        eprintln!(
            "[crussty-runtime] graft {class}#{method}: constructors cannot be grafted"
        );
        return -1;
    }
    let mut reg = match registry().lock() {
        Ok(r) => r,
        Err(_) => return -4,
    };
    let entries = reg.by_class.entry(class.clone()).or_default();
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.method == method && e.descriptor == descriptor)
    {
        if existing.owner != owner {
            eprintln!(
                "[crussty-runtime] graft {class}#{method}{descriptor}: already grafted by another module; refusing duplicate"
            );
            return -2;
        }
        // Same owner re-registering (handshake replay): refresh the pointer.
        existing.fn_ptr = fn_ptr as usize;
        return 0;
    }
    entries.push(GraftEntry {
        slot: entries.len(),
        method,
        descriptor,
        fn_ptr: fn_ptr as usize,
        owner,
    });
    LIVE.fetch_add(1, Ordering::Release);
    0
}

/// Drop every graft owned by module `id` of library generation `gen` (the
/// generation a hot reload replaced) and retransform the affected classes in
/// the background: retransformation replays the ORIGINAL bytes through the
/// pipeline, and with the entries gone no body is rewritten — the Java code
/// takes over again. The dangling `crussty$graft$N` natives stay declared in
/// the retransformed classes (harmless: nothing calls them; their bindings
/// point at the unloaded library only until the retransform completes).
pub fn purge_owner(id: &str, gen: u64) {
    let affected: Vec<String> = {
        let mut reg = match registry().lock() {
            Ok(r) => r,
            Err(_) => return,
        };
        let mut affected = Vec::new();
        for (class, list) in reg.by_class.iter_mut() {
            let before = list.len();
            list.retain(|e| e.owner.as_ref() != Some(&(id.to_string(), gen)));
            if list.len() != before {
                LIVE.fetch_sub(before - list.len(), Ordering::Release);
                affected.push(class.clone());
            }
        }
        reg.by_class.retain(|_, v| !v.is_empty());
        affected
    };
    if affected.is_empty() {
        return;
    }
    eprintln!(
        "[crussty-runtime] graft purge: {id}/g{gen} unregistered from {} class(es); scheduling retransform",
        affected.len()
    );
    // Restore the Java bodies on a worker thread (the purge caller runs on
    // the hot-reload swap path; RetransformClasses is a safepoint-heavy op).
    std::thread::Builder::new()
        .name("crussty-graft-purge".into())
        .spawn(move || {
            for class in affected {
                if let Err(e) = super::javacore::retransform_one(&class) {
                    eprintln!(
                        "[crussty-runtime] graft purge: retransform {class} failed: {e}"
                    );
                }
            }
        })
        .ok();
}

/// Bind the synthetic natives of a grafted class: `RegisterNatives` for every
/// `crussty$graft$N` the registry expects on `class_name`. Used by the
/// ClassPrepare callback (normal loads) and by the javacore sweep (classes
/// that loaded before the agent armed).
///
/// # Safety
/// `env` must be a live JNIEnv for the current thread and `klass` a live
/// jclass reference.
pub unsafe fn bind_class(env: &mut jni::Env, class_name: &str, klass: jni::sys::jclass) {
    let entries: Vec<(String, String, usize)> = match registry().lock() {
        Ok(r) => match r.by_class.get(class_name) {
            Some(list) => list
                .iter()
                .map(|e| (format!("crussty$graft${}", e.slot), e.descriptor.clone(), e.fn_ptr))
                .collect(),
            None => return,
        },
        Err(_) => return,
    };
    if entries.is_empty() {
        return;
    }
    // The CStrings backing the JNIStrs must outlive the JNI call: keep them
    // in the same vector of lifetimes as the NativeMethods.
    let mut backing: Vec<(std::ffi::CString, std::ffi::CString)> = Vec::with_capacity(entries.len());
    let methods: Vec<jni::NativeMethod> = entries
        .iter()
        .map(|(name, sig, ptr)| {
            let n = std::ffi::CString::new(name.as_str()).expect("no interior NUL");
            let s = std::ffi::CString::new(sig.as_str()).expect("no interior NUL");
            backing.push((n, s));
            let (n, s) = backing.last().unwrap();
            // SAFETY: n/s are valid NUL-terminated C strings owned by
            // `backing`, alive until after register_native_methods below.
            unsafe { jni::NativeMethod::from_raw_parts(
                jni::strings::JNIStr::from_ptr(n.as_ptr()),
                jni::strings::JNIStr::from_ptr(s.as_ptr()),
                *ptr as *mut c_void,
            ) }
        })
        .collect();
    let class = jni::objects::JClass::from_raw(env, klass);
    match env.register_native_methods(class, &methods) {
        Ok(()) => {}
        Err(e) => {
            // The class bytes may predate the registration (e.g. a class that
            // loaded untransformed because the registry raced the load) —
            // natives simply are not there. Log and move on.
            eprintln!(
                "[crussty-runtime] graft {class_name}: RegisterNatives failed (class may not be grafted): {e:?}"
            );
        }
    }
}

/// JVMTI ClassPrepare callback (wired in lib.rs). Cheap gate first: no JNI
/// work unless some graft registration exists at all. The types here are the
/// jvmti-bindings' raw sys surface (its own `jni` sys module, NOT the jni
/// crate) — exactly what the Agent trait hands over.
pub fn on_class_prepare(
    env: *mut jvmti_bindings::sys::jni::JNIEnv,
    klass: jvmti_bindings::sys::jni::jclass,
) {
    if live_count() == 0 || env.is_null() {
        return;
    }
    let Some(jvmti) = crate::jvmti_env() else {
        return;
    };
    // "Lname;" -> "name" (get_class_signature returns the field-descriptor
    // form; array classes end in ';' too — they never carry grafts, the
    // prefix check below fails for them naturally).
    let name = match jvmti.get_class_signature(klass) {
        Ok((sig, _generic)) => sig
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
            .map(|s| s.to_string()),
        Err(_) => None,
    };
    let Some(name) = name else { return };
    let grafted = matches!(registry().lock(), Ok(r) if r.grafted.contains(&name));
    if !grafted {
        return;
    }
    // The JVM thread that fires ClassPrepare is attached; attach_current_thread
    // hands back the existing env without touching the attachment.
    crate::with_attached_env(|env| unsafe {
        bind_class(env, &name, klass as jni::sys::jclass);
    });
}

/// Rewrite the class bytes for every registered graft matching `class_name`
/// (inline mode — the synthetic native is appended to the target class).
/// Lock-free fast exit when nothing is registered; `Ok(None)` when the class
/// has no matching entries (or none of them applied). Never panics on
/// malformed input — parse failures are `Err` and the class runs
/// untransformed (the platform never fails a load).
pub fn apply(class_name: &str, bytes: &[u8]) -> Result<Option<Vec<u8>>, String> {
    apply_with(class_name, bytes, ApplyMode::Inline)
}

/// How the rewritten body reaches the module's native function:
///
/// - [`ApplyMode::Inline`] appends a `private static|instance native
///   crussty$graft$N` to the TARGET class — zero indirection, but the class
///   schema grows by one method, which RETRANSFORMATION (JDK 11+) accepts
///   and **RedefinedClasses does not**;
/// - [`ApplyMode::Dispatch`] rewrites the body to invoke a static native on
///   a runtime-defined bootstrap class ([`define_and_bind_dispatch`]) — the
///   target's schema never changes, so pre-capability classes (java.base's
///   core, defined before the agent armed) are patchable through the
///   redefine fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    Inline,
    Dispatch,
}

/// The internal name of the bootstrap dispatch class for `target_class`
/// (stable per class name within the process — the registry slots for a
/// class are stable, so a re-pass reuses the same shape).
fn dispatch_class_name(target_class: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in target_class.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("dev/crussty/graft/D{h:016x}")
}

/// Set of dispatch classes already defined + bound in this process.
static DISPATCH_DEFINED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

fn dispatch_defined() -> &'static Mutex<std::collections::HashSet<String>> {
    DISPATCH_DEFINED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Define (once) the bootstrap dispatch class carrying `private static
/// native` slots for every graft registered on `target_class`, and bind the
/// module fn pointers to them. Called by the redefine fallback BEFORE the
/// target class is redefined — the grafted body resolves the dispatch class
/// at first execution.
///
/// # Safety
/// `env` must be a live JNIEnv for the current (attached) thread.
pub unsafe fn define_and_bind_dispatch(
    env: &mut jni::Env,
    target_class: &str,
) -> Result<(), String> {
    let name = dispatch_class_name(target_class);
    {
        let mut set = dispatch_defined()
            .lock()
            .map_err(|_| "dispatch set poisoned".to_string())?;
        if set.contains(&name) {
            return Ok(());
        }
        set.insert(name.clone());
    }
    let entries: Vec<(String, String, usize)> = match registry().lock() {
        Ok(r) => match r.by_class.get(target_class) {
            Some(list) => list
                .iter()
                .map(|e| (format!("dispatch{}", e.slot), e.descriptor.clone(), e.fn_ptr))
                .collect(),
            None => return Ok(()), // nothing to graft — caller skips the pass
        },
        Err(_) => return Ok(()),
    };
    if entries.is_empty() {
        return Ok(());
    }
    // define into the BOOTSTRAP loader: the targets are java.base classes
    // whose invocations resolve through the bootstrap table (the same shape
    // as the transform hook classes).
    let bytes = dispatch_class_bytes(&name, &entries);
    let loader = jni::objects::JClassLoader::null();
    let name_str = std::ffi::CString::new(name.as_str()).expect("no interior NUL");
    let name_ref = jni::strings::JNIStr::from_ptr(name_str.as_ptr());
    let cls = env
        .define_class(Some(name_ref), &loader, &bytes)
        .map_err(|e| format!("define {name}: {e:?}"))?;
    // Bind the natives immediately: the fn pointers are in the registry.
    let mut backing: Vec<(std::ffi::CString, std::ffi::CString)> =
        Vec::with_capacity(entries.len());
    let methods: Vec<jni::NativeMethod> = entries
        .iter()
        .map(|(mname, sig, ptr)| {
            let n = std::ffi::CString::new(mname.as_str()).expect("no interior NUL");
            let s = std::ffi::CString::new(sig.as_str()).expect("no interior NUL");
            backing.push((n, s));
            let (n, s) = backing.last().unwrap();
            // SAFETY: n/s live in `backing` past the register call below.
            unsafe { jni::NativeMethod::from_raw_parts(
                jni::strings::JNIStr::from_ptr(n.as_ptr()),
                jni::strings::JNIStr::from_ptr(s.as_ptr()),
                *ptr as *mut c_void,
            ) }
        })
        .collect();
    let cls_raw = cls.as_raw();
    unsafe { env.register_native_methods(cls, &methods) }
        .map_err(|e| format!("bind {name}: {e:?}"))?;
    // Module access: the dispatch class lives in the bootstrap loader's
    // UNNAMED module, while java.base (and every other named module) can
    // only link to it across an explicit read edge + export. Without those
    // the FIRST call from a retransformed java.base body dies with
    // IllegalAccessError — exactly what the whole-JVM sweep path hit.
    if let Err(e) = unsafe { grant_dispatch_module_access(env, target_class, cls_raw) } {
        eprintln!(
            "[crussty-runtime] graft dispatch {name}: module access not granted ({e}); \
             targets in named modules may fail with IllegalAccessError"
        );
    }
    eprintln!(
        "[crussty-runtime] graft dispatch class {name} defined ({} native slot(s)) for {target_class}",
        entries.len()
    );
    Ok(())
}

/// Grant the JVM-module access a dispatch class needs for targets living in
/// NAMED modules (java.base above all): a read edge
/// `target-module → dispatch-module` (JVMTI AddModuleReads) and the
/// `dev.crussty.graft` package exported to ALL modules (JVMTI
/// AddModuleExports with a NULL `to_module` — unnamed modules export
/// everything already, this covers exotic named-module configurations).
///
/// # Safety
/// `env` must be a live JNIEnv for the current (attached) thread;
/// `dispatch_cls_raw` a live jclass.
unsafe fn grant_dispatch_module_access(
    env: &mut jni::Env,
    target_class: &str,
    dispatch_cls_raw: jni::sys::jclass,
) -> Result<(), String> {
    // The target must be resolvable from the system-loader view (bootstrap
    // classes are). App classes resolve into the app loader's unnamed module
    // — which already reads everything — so this fix only really fires for
    // java.base-class targets; a resolution failure there means no module
    // fix and the caller logs it.
    // The JVMTI surface speaks the raw sys jni types (jvmti-bindings' own
    // `jni` module) — raw pointer interchange, same object. The jclass came
    // in raw (the JClass was consumed by RegisterNatives).
    let dispatch_cls = jni::objects::JClass::from_raw(env, dispatch_cls_raw);
    let target_c = std::ffi::CString::new(target_class).expect("no interior NUL");
    let target_name = jni::strings::JNIStr::from_ptr(target_c.as_ptr());
    let target_cls = env
        .find_class(target_name)
        .map_err(|e| format!("resolve {target_class}: {e:?}"))?;
    let sig = jni::signature::RuntimeMethodSignature::from_str("()Ljava/lang/Module;")
        .map_err(|e| format!("getModule sig: {e:?}"))?;
    let target_mod = env
        .call_method(
            &target_cls,
            jni::jni_str!("getModule"),
            sig.method_signature(),
            &[],
        )
        .map_err(|e| format!("{target_class}.getModule: {e:?}"))?
        .l()
        .map_err(|e| format!("target module: {e:?}"))?;
    let dispatch_mod = env
        .call_method(
            dispatch_cls,
            jni::jni_str!("getModule"),
            sig.method_signature(),
            &[],
        )
        .map_err(|e| format!("dispatch.getModule: {e:?}"))?
        .l()
        .map_err(|e| format!("dispatch module: {e:?}"))?;
    let Some(jvmti) = crate::jvmti_env() else {
        return Err("no jvmti env".to_string());
    };
    // The JVMTI surface speaks the raw sys jni types (jvmti-bindings' own
    // `jni` module) — raw pointer interchange, same object.
    let target_raw =
        target_mod.as_raw() as jvmti_bindings::sys::jni::jobject;
    let dispatch_raw =
        dispatch_mod.as_raw() as jvmti_bindings::sys::jni::jobject;
    jvmti
        .add_module_reads(target_raw, dispatch_raw)
        .map_err(|e| format!("AddModuleReads: {e:?}"))?;
    // Export to the TARGET module specifically: JVMTI AddModuleExports
    // rejects a NULL to_module with NULL_POINTER, and the unnamed-module
    // default (export everything) already covers every OTHER module.
    jvmti
        .add_module_exports(dispatch_raw, "dev/crussty/graft", target_raw)
        .map_err(|e| format!("AddModuleExports: {e:?}"))?;
    eprintln!(
        "[crussty-runtime] graft dispatch: module access granted \
         (read edge → {target_class}, package dev.crussty.graft exported)"
    );
    Ok(())
}

/// Synthesize a minimal valid class: `name` with one `private static native`
/// method per (name, descriptor) entry, nothing else. The bytes are handed
/// to DefineClass as-is.
fn dispatch_class_bytes(
    name: &str,
    entries: &[(String, String, usize)],
) -> Vec<u8> {
    let mut cp: Vec<u8> = Vec::new();
    let mut count: u16 = 1; // slot 0 reserved
    let mut push_utf8 = |cp: &mut Vec<u8>, count: &mut u16, s: &str| -> u16 {
        let idx = *count;
        *count += 1;
        cp.push(1);
        cp.extend_from_slice(&(s.len() as u16).to_be_bytes());
        cp.extend_from_slice(s.as_bytes());
        idx
    };
    let this_utf8 = push_utf8(&mut cp, &mut count, name);
    let super_utf8 = push_utf8(&mut cp, &mut count, "java/lang/Object");
    // The class header references CLASS entries, not the raw Utf8s.
    let push_class = |cp: &mut Vec<u8>, count: &mut u16, name_idx: u16| -> u16 {
        let idx = *count;
        *count += 1;
        cp.push(7);
        cp.extend_from_slice(&name_idx.to_be_bytes());
        idx
    };
    let this_class = push_class(&mut cp, &mut count, this_utf8);
    let super_class = push_class(&mut cp, &mut count, super_utf8);
    let mut method_infos: Vec<u8> = Vec::new();
    for (mname, desc, _ptr) in entries {
        let n_idx = push_utf8(&mut cp, &mut count, mname);
        let d_idx = push_utf8(&mut cp, &mut count, desc);
        // NAT
        let nat_idx = count;
        count += 1;
        cp.push(12);
        cp.extend_from_slice(&n_idx.to_be_bytes());
        cp.extend_from_slice(&d_idx.to_be_bytes());
        // method_info: ACC_PUBLIC|ACC_STATIC|ACC_NATIVE, name, desc, 0 attrs
        // (public: the grafted bodies live in OTHER classes — java.lang.Math
        // invoking a private static native of the dispatch class is an
        // IllegalAccessError)
        method_infos.extend_from_slice(&0x0109u16.to_be_bytes());
        method_infos.extend_from_slice(&n_idx.to_be_bytes());
        method_infos.extend_from_slice(&d_idx.to_be_bytes());
        method_infos.extend_from_slice(&[0, 0]);
        let _ = nat_idx;
    }
    let mut out = Vec::with_capacity(64 + cp.len() + method_infos.len());
    out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // minor
    out.extend_from_slice(&52u16.to_be_bytes()); // major 8 — minimum everywhere
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&cp);
    out.extend_from_slice(&0x0021u16.to_be_bytes()); // public super
    out.extend_from_slice(&this_class.to_be_bytes());
    out.extend_from_slice(&super_class.to_be_bytes());
    out.extend_from_slice(&[0, 0]); // interfaces_count
    out.extend_from_slice(&[0, 0]); // fields_count
    out.extend_from_slice(&(entries.len() as u16).to_be_bytes());
    out.extend_from_slice(&method_infos);
    out.extend_from_slice(&[0, 0]); // class attributes_count
    out
}

/// Mode-aware entry: rewrite the class bytes for every registered graft.
/// In Dispatch mode the caller must have run
/// [`define_and_bind_dispatch`] for `class_name` first.
pub fn apply_with(
    class_name: &str,
    bytes: &[u8],
    mode: ApplyMode,
) -> Result<Option<Vec<u8>>, String> {
    if live_count() == 0 {
        return Ok(None);
    }
    // Registered grafts for this class (exact-name registry; the transform
    // engine's wildcard layer does not apply — a graft is always a concrete
    // (class, method, descriptor) triple).
    let mut entries: Vec<GraftEntry> = match registry().lock() {
        Ok(r) => match r.by_class.get(class_name) {
            Some(list) => list.clone(),
            None => return Ok(None),
        },
        Err(_) => return Ok(None),
    };
    if entries.is_empty() {
        return Ok(None);
    }
    // Ordinals are dense (0..n in slot order): the appended constant-pool
    // layout depends on them, not on possibly non-dense slots after a purge.
    entries.sort_by_key(|e| e.slot);
    let class = parse_class(bytes).map_err(|e| format!("graft {class_name}: {e}"))?;
    let mut replacements: Vec<Replacement> = Vec::new();
    for (ordinal, entry) in entries.iter().enumerate() {
        let Some(m) = class
            .methods
            .iter()
            .find(|m| m.name == entry.method && m.descriptor == entry.descriptor)
        else {
            eprintln!(
                "[crussty-runtime] graft {class_name}#{}{}: method not found; skipped",
                entry.method, entry.descriptor
            );
            continue;
        };
        match resolve_replacement(&class, m, entry.slot, ordinal, mode, class_name)? {
            Some(r) => replacements.push(r),
            None => continue,
        }
    }
    if replacements.is_empty() {
        return Ok(None);
    }
    let out = rebuild(&class, &replacements)?;
    if mode == ApplyMode::Inline {
        let mut reg = registry()
            .lock()
            .map_err(|_| "graft registry poisoned".to_string())?;
        reg.grafted.insert(class_name.to_string());
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Descriptor parsing and body generation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    Int,    // I, S, B, C, Z — one slot, iload family
    Long,   // J — two slots
    Float,  // F — one slot
    Double, // D — two slots
    Ref,    // L...; / [...; — one slot
}

impl ArgKind {
    fn slots(self) -> usize {
        match self {
            ArgKind::Long | ArgKind::Double => 2,
            _ => 1,
        }
    }
}

/// A parsed method descriptor: argument kinds in order plus the return kind
/// (`None` = `V`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MethodDescriptor {
    pub(crate) args: Vec<ArgKind>,
    pub(crate) ret: Option<ArgKind>,
}

/// Parse `(...)T` where T may be `V`. Returns None on anything malformed
/// (the graft is refused; the class keeps its Java body).
fn parse_descriptor(d: &str) -> Option<MethodDescriptor> {
    let mut chars = d.chars();
    if chars.next()? != '(' {
        return None;
    }
    let mut args = Vec::new();
    loop {
        let c = chars.next()?;
        match c {
            ')' => break,
            'B' | 'C' | 'I' | 'S' | 'Z' => args.push(ArgKind::Int),
            'J' => args.push(ArgKind::Long),
            'F' => args.push(ArgKind::Float),
            'D' => args.push(ArgKind::Double),
            'L' => {
                let mut closed = false;
                for k in chars.by_ref() {
                    if k == ';' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return None;
                }
                args.push(ArgKind::Ref);
            }
            '[' => {
                // arrays: any number of '[' then a component base type.
                loop {
                    match chars.next()? {
                        '[' => continue,
                        'L' => {
                            let mut closed = false;
                            for k in chars.by_ref() {
                                if k == ';' {
                                    closed = true;
                                    break;
                                }
                            }
                            if !closed {
                                return None;
                            }
                            break;
                        }
                        'B' | 'C' | 'I' | 'S' | 'Z' | 'J' | 'F' | 'D' => break,
                        _ => return None,
                    }
                }
                args.push(ArgKind::Ref);
            }
            _ => return None,
        }
    }
    let ret = match chars.next()? {
        'V' => None,
        'B' | 'C' | 'I' | 'S' | 'Z' => Some(ArgKind::Int),
        'J' => Some(ArgKind::Long),
        'F' => Some(ArgKind::Float),
        'D' => Some(ArgKind::Double),
        'L' => {
            let mut closed = false;
            for k in chars.by_ref() {
                if k == ';' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return None;
            }
            Some(ArgKind::Ref)
        }
        '[' => {
            loop {
                match chars.next()? {
                    '[' => continue,
                    'L' => {
                        let mut closed = false;
                        for k in chars.by_ref() {
                            if k == ';' {
                                closed = true;
                                break;
                            }
                        }
                        if !closed {
                            return None;
                        }
                        break;
                    }
                    'B' | 'C' | 'I' | 'S' | 'Z' | 'J' | 'F' | 'D' => break,
                    _ => return None,
                }
            }
            Some(ArgKind::Ref)
        }
        _ => return None,
    };
    if chars.next().is_some() {
        return None; // trailing garbage after the return type
    }
    Some(MethodDescriptor { args, ret })
}

const OP_ILOAD_0: u8 = 0x1A;
const OP_LLOAD_0: u8 = 0x1E;
const OP_FLOAD_0: u8 = 0x22;
const OP_DLOAD_0: u8 = 0x26;
const OP_ALOAD_0: u8 = 0x2A;
const OP_ILOAD: u8 = 0x15;
const OP_LLOAD: u8 = 0x16;
const OP_FLOAD: u8 = 0x17;
const OP_DLOAD: u8 = 0x18;
const OP_ALOAD: u8 = 0x19;
const OP_INVOKESPECIAL: u8 = 0xB7;
const OP_INVOKESTATIC: u8 = 0xB8;
const OP_IRETURN: u8 = 0xAC;
const OP_LRETURN: u8 = 0xAD;
const OP_FRETURN: u8 = 0xAE;
const OP_DRETURN: u8 = 0xAF;
const OP_ARETURN: u8 = 0xB0;
const OP_RETURN: u8 = 0xB1;

/// The load instruction for `kind` at local slot `n`.
fn load_op(kind: ArgKind, n: usize) -> Result<Vec<u8>, String> {
    if n > 255 {
        return Err(format!("local slot {n} exceeds the non-wide load form"));
    }
    let (base, wide) = match kind {
        ArgKind::Int => (OP_ILOAD_0, OP_ILOAD),
        ArgKind::Long => (OP_LLOAD_0, OP_LLOAD),
        ArgKind::Float => (OP_FLOAD_0, OP_FLOAD),
        ArgKind::Double => (OP_DLOAD_0, OP_DLOAD),
        ArgKind::Ref => (OP_ALOAD_0, OP_ALOAD),
    };
    if n <= 3 {
        Ok(vec![base + n as u8])
    } else {
        Ok(vec![wide, n as u8])
    }
}

/// The return instruction for a descriptor's return kind.
fn return_op(kind: Option<ArgKind>) -> u8 {
    match kind {
        None => OP_RETURN,
        Some(ArgKind::Int) => OP_IRETURN,
        Some(ArgKind::Long) => OP_LRETURN,
        Some(ArgKind::Float) => OP_FRETURN,
        Some(ArgKind::Double) => OP_DRETURN,
        Some(ArgKind::Ref) => OP_ARETURN,
    }
}

/// The rewritten body: load receiver (instance targets) + arguments, invoke
/// the graft native, return. The invoked method's descriptor equals the
/// target's, so slot numbering matches the original method exactly — the
/// receiver arrives as the first JVM-pushed argument either way (inline:
/// `invokespecial` on the private instance native; dispatch: `invokestatic`
/// whose arg0 IS the receiver).
pub(crate) fn body_bytes(desc: &MethodDescriptor, is_static: bool, invoke_op: u8, mref: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + desc.args.len() * 2 + 3);
    if !is_static {
        b.push(OP_ALOAD_0); // receiver — slot 0, first arg of the native
    }
    let mut slot = if is_static { 0 } else { 1 };
    for &kind in &desc.args {
        b.extend_from_slice(&load_op(kind, slot).unwrap_or_default());
        slot += kind.slots();
    }
    b.extend_from_slice(&[invoke_op, (mref >> 8) as u8, mref as u8]);
    b.push(return_op(desc.ret));
    b
}

// ---------------------------------------------------------------------------
// Replacement planning + rebuild
// ---------------------------------------------------------------------------

struct Replacement {
    /// The synthetic native name, e.g. "crussty$graft$0" (from the registry
    /// slot — stable across a purge-and-re-register cycle of OTHER slots).
    native_name: String,
    is_static: bool,
    /// Dense ordinal (slot order): drives the appended cp layout.
    ordinal: usize,
    /// Original payload span of the target's Code attribute
    /// ([attr payload start, attr_end) — replaced wholesale).
    payload_off: usize,
    payload_len: usize,
    /// File offset of the Code attribute's u4 attribute_length field.
    attr_len_off: usize,
    /// Original max_stack / max_locals (kept for the new body).
    max_stack: u16,
    max_locals: u16,
    /// The synthetic native's descriptor index in the ORIGINAL constant pool
    /// (reused — same signature as the target method).
    desc_idx: u16,
    /// The appended constant-pool entries for THIS graft, in order.
    cp_bytes: Vec<u8>,
    /// How many slots `cp_bytes` adds (3 inline, 5 dispatch).
    cp_entries: u16,
    /// Inline mode only: append the `crussty$graft$N` method_info to the
    /// target class. Dispatch mode leaves the schema untouched.
    add_method: bool,
    /// Inline mode only: the appended Utf8 index for the native name.
    name_utf8_idx: u16,
    /// The rewritten body bytes.
    body: Vec<u8>,
}

/// Resolve one graft entry against a parsed method. `Ok(None)` = skip
/// (missing code, synchronized, already grafted); `Err` = malformed
/// structures (the whole class stays untransformed).
fn resolve_replacement(
    class: &ClassFile<'_>,
    m: &Member,
    slot: usize,
    ordinal: usize,
    mode: ApplyMode,
    class_name: &str,
) -> Result<Option<Replacement>, String> {
    let is_static = m.access_flags & 0x0008 != 0;
    if m.access_flags & 0x0020 != 0 {
        eprintln!(
            "[crussty-runtime] graft {}#{}{}: synchronized method — skipped (monitor semantics)",
            class_name_of(class),
            m.name,
            m.descriptor
        );
        return Ok(None);
    }
    let Some(code) = &m.code else {
        return Ok(None); // abstract/native — nothing to replace
    };
    let Some(desc) = parse_descriptor(&m.descriptor) else {
        return Ok(None);
    };
    // Idempotency: a body already invoking a crussty$graft$ native (chained
    // hooks on one load) is left alone.
    if body_starts_with_graft_invoke(class, code) {
        return Ok(None);
    }
    // Appended constant-pool layout (base = the original constant_pool_count,
    // i.e. the first free index; entries append in ordinal order):
    // - Inline (3 entries): utf8(native name) at +0, NAT at +1,
    //   MREF(this_class, nat) at +2;
    // - Dispatch (5 entries): utf8(dispatch class) at +0, CLASS at +1,
    //   utf8("dispatchN") at +2, NAT at +3, MREF(dispatch class, nat) at +4.
    let base = class.cp.len() as u32;
    let native_name = format!("crussty$graft${slot}");
    let mut cp_bytes: Vec<u8> = Vec::new();
    let (cp_entries, mref_idx, name_utf8_idx, add_method, invoke_op) = match mode {
        ApplyMode::Inline => {
            let name_idx = base + (3 * ordinal) as u32;
            let nat_idx = name_idx + 1;
            let mref_idx = name_idx + 2;
            let name = native_name.as_bytes();
            cp_bytes.push(1);
            cp_bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
            cp_bytes.extend_from_slice(name);
            cp_bytes.push(12);
            cp_bytes.extend_from_slice(&(name_idx as u16).to_be_bytes());
            cp_bytes.extend_from_slice(&m.desc_idx.to_be_bytes());
            cp_bytes.push(10);
            cp_bytes.extend_from_slice(&class.this_class.to_be_bytes());
            cp_bytes.extend_from_slice(&(nat_idx as u16).to_be_bytes());
            (
                3u16,
                mref_idx,
                name_idx as u16,
                true,
                if is_static { OP_INVOKESTATIC } else { OP_INVOKESPECIAL },
            )
        }
        ApplyMode::Dispatch => {
            // Layout: +0 utf8(dispatch class), +1 CLASS(utf8), +2 utf8(method),
            // +3 NAT(method utf8, desc), +4 MREF(CLASS, NAT).
            let dclass = dispatch_class_name(class_name);
            let class_idx = base + (5 * ordinal) as u32;
            let mref_idx = class_idx + 4;
            let dname = dclass.as_bytes();
            cp_bytes.push(1);
            cp_bytes.extend_from_slice(&(dname.len() as u16).to_be_bytes());
            cp_bytes.extend_from_slice(dname);
            cp_bytes.push(7);
            cp_bytes.extend_from_slice(&(class_idx as u16).to_be_bytes());
            let mname = format!("dispatch{slot}");
            let mn = mname.as_bytes();
            cp_bytes.push(1);
            cp_bytes.extend_from_slice(&(mn.len() as u16).to_be_bytes());
            cp_bytes.extend_from_slice(mn);
            cp_bytes.push(12);
            cp_bytes.extend_from_slice(&((class_idx + 2) as u16).to_be_bytes());
            cp_bytes.extend_from_slice(&m.desc_idx.to_be_bytes());
            cp_bytes.push(10);
            cp_bytes.extend_from_slice(&((class_idx + 1) as u16).to_be_bytes());
            cp_bytes.extend_from_slice(&((class_idx + 3) as u16).to_be_bytes());
            (5u16, mref_idx, 0, false, OP_INVOKESTATIC)
        }
    };
    if mref_idx > u32::from(u16::MAX) {
        return Err("constant pool exhausted (>= 65535 entries)".to_string());
    }
    let body = body_bytes(&desc, is_static, invoke_op, mref_idx as u16);
    Ok(Some(Replacement {
        native_name,
        is_static,
        ordinal,
        payload_off: code.attr_len_off + 4,
        payload_len: code.attr_len,
        attr_len_off: code.attr_len_off,
        max_stack: u16::from_be_bytes([
            class.data[code.attr_len_off + 4],
            class.data[code.attr_len_off + 5],
        ]),
        max_locals: u16::from_be_bytes([
            class.data[code.attr_len_off + 6],
            class.data[code.attr_len_off + 7],
        ]),
        desc_idx: m.desc_idx,
        cp_bytes,
        cp_entries,
        add_method,
        name_utf8_idx,
        body,
    }))
}

fn class_name_of(class: &ClassFile<'_>) -> String {
    // Best-effort for logs only.
    super::transform::class_name(class, class.this_class).unwrap_or_else(|_| "<unknown>".to_string())
}

/// True if the method's Code begins with an invokestatic/invokespecial whose
/// constant-pool entry names a `crussty$graft$*` method (already grafted).
fn body_starts_with_graft_invoke(class: &ClassFile<'_>, code: &CodeAttr) -> bool {
    if code.code_len < 3 {
        return false;
    }
    let op = class.data[code.code_off];
    if op != OP_INVOKESTATIC && op != OP_INVOKESPECIAL {
        return false;
    }
    let idx = u16::from_be_bytes([class.data[code.code_off + 1], class.data[code.code_off + 2]]);
    match super::transform::resolve_methodref(class, idx) {
        Ok((owner, name, _)) => {
            name.starts_with("crussty$graft$")
                || (owner.starts_with("dev/crussty/graft/D") && name.starts_with("dispatch"))
        }
        Err(_) => false,
    }
}

/// Rebuild the class bytes: front (through the constant pool, cp entries
/// appended) ++ middle (through the last method, Code payloads replaced) ++
/// appended synthetic native method_infos ++ tail (class attributes).
///
/// Layout note: constant-pool entries and method_infos are appended in
/// ORDINAL order (dense 0..n); the Code payload splices follow file order.
/// The two count patches sit at statically known output positions (both
/// precede any variable-length splice in their section).
fn rebuild(class: &ClassFile<'_>, replacements: &[Replacement]) -> Result<Vec<u8>, String> {
    let total_cp_entries: u32 = replacements.iter().map(|r| u32::from(r.cp_entries)).sum();
    if class.cp.len() as u32 + total_cp_entries > u32::from(u16::MAX) {
        return Err("constant pool exhausted (>= 65535 entries)".to_string());
    }
    // ---- appended constant-pool entries (ordinal order) -------------------
    let mut ordinals: Vec<&Replacement> = replacements.iter().collect();
    ordinals.sort_by_key(|r| r.ordinal);
    let mut new_cp: Vec<u8> = Vec::new();
    let mut appended: u16 = 0;
    for r in &ordinals {
        new_cp.extend_from_slice(&r.cp_bytes);
        appended += r.cp_entries;
    }

    // ---- assemble ---------------------------------------------------------
    let bytes = class.data;
    let cp_end = class.cp_end;
    let mid_start = cp_end;
    let mid_end = class.methods_end;
    let front_len = cp_end;
    let method_infos_to_add = replacements.iter().filter(|r| r.add_method).count();
    let mut out = Vec::with_capacity(
        bytes.len() + new_cp.len() + method_infos_to_add * 8 + 32,
    );
    // front: [0..cp_end) with constant_pool_count patched (offset 8).
    out.extend_from_slice(&bytes[..8]);
    let cp_count = u16::from_be_bytes([bytes[8], bytes[9]]);
    out.extend_from_slice(&(cp_count + appended).to_be_bytes());
    out.extend_from_slice(&bytes[10..cp_end]);
    // appended cp
    out.extend_from_slice(&new_cp);
    // middle: [cp_end..methods_end) with Code payload splices (file order).
    let mut splice: Vec<&Replacement> = replacements.iter().collect();
    splice.sort_by_key(|r| r.payload_off);
    let mut cursor = mid_start;
    for r in &splice {
        let payload_end = r.payload_off + r.payload_len;
        if r.payload_off < cursor || payload_end > mid_end {
            return Err("graft payload span overlaps or escapes the methods section".to_string());
        }
        out.extend_from_slice(&bytes[cursor..r.attr_len_off]);
        // attribute_length = 8 (stack/locals/code_len) + body + 2 (exc) + 2 (attrs)
        out.extend_from_slice(&((8 + r.body.len() + 4) as u32).to_be_bytes());
        // payload: max_stack, max_locals, code_len, body, exc_count=0, attrs_count=0
        out.extend_from_slice(&r.max_stack.to_be_bytes());
        out.extend_from_slice(&r.max_locals.to_be_bytes());
        out.extend_from_slice(&(r.body.len() as u32).to_be_bytes());
        out.extend_from_slice(&r.body);
        out.extend_from_slice(&[0, 0, 0, 0]);
        cursor = payload_end;
    }
    out.extend_from_slice(&bytes[cursor..mid_end]);
    // methods_count bump — output position = original - mid_start + front_len
    // + appended cp; the count precedes every method, hence every splice.
    let mc_out = class.methods_count_off - mid_start + front_len + new_cp.len();
    if mc_out + 2 > out.len() {
        return Err("methods_count outside the rebuilt middle section".to_string());
    }
    let methods_count = u16::from_be_bytes([bytes[class.methods_count_off], bytes[class.methods_count_off + 1]]);
    out[mc_out..mc_out + 2]
        .copy_from_slice(&(methods_count + method_infos_to_add as u16).to_be_bytes());
    // appended method_infos (ordinal order; Dispatch mode adds none):
    // flags, name_idx, desc_idx, attrs=0
    for r in &ordinals {
        if !r.add_method {
            continue;
        }
        let flags: u16 = if r.is_static {
            0x010A // ACC_PRIVATE | ACC_STATIC | ACC_NATIVE
        } else {
            0x0102 // ACC_PRIVATE | ACC_NATIVE
        };
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&r.name_utf8_idx.to_be_bytes());
        out.extend_from_slice(&r.desc_idx.to_be_bytes());
        out.extend_from_slice(&[0, 0]); // attributes_count = 0
    }
    // tail: class attributes verbatim.
    out.extend_from_slice(&bytes[mid_end..]);
    Ok(out)
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_parse_scalars_and_refs() {
        let d = parse_descriptor("(II)I").unwrap();
        assert_eq!(d.args, vec![ArgKind::Int, ArgKind::Int]);
        assert_eq!(d.ret, Some(ArgKind::Int));

        let d = parse_descriptor("(JDFLjava/lang/String;[B)V").unwrap();
        assert_eq!(
            d.args,
            vec![ArgKind::Long, ArgKind::Double, ArgKind::Float, ArgKind::Ref, ArgKind::Ref]
        );
        assert_eq!(d.ret, None);
        assert!(parse_descriptor("()V").unwrap().args.is_empty());
    }

    #[test]
    fn descriptor_parse_rejects_garbage() {
        assert!(parse_descriptor("").is_none());
        assert!(parse_descriptor("(").is_none());
        assert!(parse_descriptor("()X").is_none());
        assert!(parse_descriptor("(I").is_none());
        assert!(parse_descriptor("(Lno-close)I").is_none());
        assert!(parse_descriptor("([)I").is_none());
        assert!(parse_descriptor("(I)II").is_none());
        assert!(parse_descriptor("()VI").is_none());
    }

    #[test]
    fn body_static_void() {
        // ()V static: [invokestatic mr][return]
        let d = parse_descriptor("()V").unwrap();
        assert_eq!(body_bytes(&d, true, OP_INVOKESTATIC, 42), vec![0xB8, 0, 42, 0xB1]);
    }

    #[test]
    fn body_static_args_with_slots() {
        // (JI)V static: lload_0 (2 slots), iload_2, invokestatic, return
        let d = parse_descriptor("(JI)V").unwrap();
        assert_eq!(body_bytes(&d, true, OP_INVOKESTATIC, 7), vec![OP_LLOAD_0, 0x1A + 2, 0xB8, 0, 7, OP_RETURN]);
    }

    #[test]
    fn body_instance_receiver() {
        // (I)V instance: aload_0, iload_1, invokespecial, return
        let d = parse_descriptor("(I)V").unwrap();
        assert_eq!(
            body_bytes(&d, false, OP_INVOKESPECIAL, 9),
            vec![OP_ALOAD_0, 0x1A + 1, OP_INVOKESPECIAL, 0, 9, OP_RETURN]
        );
    }

    #[test]
    fn body_long_return_and_wide_loads() {
        // (JJ)J static: lload_0, lload_2, invokestatic, lreturn
        let d = parse_descriptor("(JJ)J").unwrap();
        assert_eq!(
            body_bytes(&d, true, OP_INVOKESTATIC, 5),
            vec![OP_LLOAD_0, OP_LLOAD_0 + 2, 0xB8, 0, 5, OP_LRETURN]
        );
        // ([JIIIIII)I static: ref slot 0, ints 1..6 — the last int at slot 6
        // uses the wide iload form. Body: aload_0, iload_1..3, wide iload 4,
        // wide iload 5, wide iload 6, invokestatic, return.
        let d = parse_descriptor("([JIIIIII)I").unwrap();
        let b = body_bytes(&d, true, OP_INVOKESTATIC, 1);
        assert_eq!(b[0], OP_ALOAD_0);
        assert_eq!(b[8], OP_ILOAD); // wide form for slot 6
        assert_eq!(b[9], 6);
        assert_eq!(b[10], OP_INVOKESTATIC);
    }

    #[test]
    fn body_reference_and_double() {
        // (Ljava/lang/String;)Ljava/lang/Object; static: aload_0, invokestatic, areturn
        let d = parse_descriptor("(Ljava/lang/String;)Ljava/lang/Object;").unwrap();
        assert_eq!(
            body_bytes(&d, true, OP_INVOKESTATIC, 3),
            vec![OP_ALOAD_0, 0xB8, 0, 3, OP_ARETURN]
        );
        // (D)V instance: aload_0 (slot 0), dload_1 (slots 1-2)
        let d = parse_descriptor("(D)V").unwrap();
        assert_eq!(
            body_bytes(&d, false, OP_INVOKESPECIAL, 11),
            vec![OP_ALOAD_0, OP_DLOAD_0 + 1, OP_INVOKESPECIAL, 0, 11, OP_RETURN]
        );
    }

    // --- class rebuild tests on synthetic class files --------------------

    /// Minimal class builder mirroring the transform tests' Cb (kept local —
    /// that one is #[cfg(test)] inside transform.rs and not shareable).
    struct Cb {
        cp: Vec<(u8, Vec<u8>)>,
    }

    impl Cb {
        fn new() -> Self {
            Self { cp: vec![(0, vec![])] }
        }
        fn utf8(&mut self, s: &str) -> u16 {
            let n = self.cp.len() as u16;
            let mut payload = (s.len() as u16).to_be_bytes().to_vec();
            payload.extend_from_slice(s.as_bytes());
            self.cp.push((1, payload));
            n
        }
        fn class(&mut self, name_utf8: u16) -> u16 {
            let n = self.cp.len() as u16;
            self.cp.push((7, name_utf8.to_be_bytes().to_vec()));
            n
        }
        fn build(
            &self,
            this: u16,
            super_: u16,
            code_name: u16,
            methods: Vec<(u16, u16, u16, Option<Vec<u8>>)>,
        ) -> Vec<u8> {
            // methods: (access, name_idx, desc_idx, code-bytes or None).
            let mut out = Vec::new();
            out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&52u16.to_be_bytes());
            out.extend_from_slice(&(self.cp.len() as u16).to_be_bytes());
            for (tag, payload) in self.cp.iter().skip(1).filter(|(t, _)| *t != 0) {
                out.push(*tag);
                out.extend_from_slice(payload);
            }
            out.extend_from_slice(&0x0021u16.to_be_bytes());
            out.extend_from_slice(&this.to_be_bytes());
            out.extend_from_slice(&super_.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // interfaces
            out.extend_from_slice(&0u16.to_be_bytes()); // fields
            out.extend_from_slice(&(methods.len() as u16).to_be_bytes());
            for (access, name, desc, code) in methods {
                out.extend_from_slice(&access.to_be_bytes());
                out.extend_from_slice(&name.to_be_bytes());
                out.extend_from_slice(&desc.to_be_bytes());
                if let Some(c) = code {
                    let attr_len = (8 + c.len() + 4) as u32;
                    out.extend_from_slice(&1u16.to_be_bytes());
                    out.extend_from_slice(&code_name.to_be_bytes());
                    out.extend_from_slice(&attr_len.to_be_bytes());
                    out.extend_from_slice(&1u16.to_be_bytes()); // max_stack
                    out.extend_from_slice(&8u16.to_be_bytes()); // max_locals
                    out.extend_from_slice(&(c.len() as u32).to_be_bytes());
                    out.extend_from_slice(&c);
                    out.extend_from_slice(&[0, 0, 0, 0]); // exc + attrs count
                } else {
                    out.extend_from_slice(&0u16.to_be_bytes());
                }
            }
            out.extend_from_slice(&0u16.to_be_bytes()); // class attrs
            out
        }
    }

    /// Build a test class with one static `run()V` method (iconst + return).
    fn test_class_static() -> Vec<u8> {
        let mut c = Cb::new();
        let t = c.utf8("Test");
        let o = c.utf8("java/lang/Object");
        let run = c.utf8("run");
        let v = c.utf8("()V");
        let code_n = c.utf8("Code");
        let cl_t = c.class(t);
        let cl_o = c.class(o);
        c.build(
            cl_t,
            cl_o,
            code_n,
            vec![(0x0009, run, v, Some(vec![0x03, 0xAC]))],
        )
    }

    #[test]
    fn apply_grafts_static_method_and_rebuilds_class() {
        let bytes = test_class_static();
        let cf = parse_class(&bytes).unwrap();
        let m = cf.methods.iter().find(|m| m.name == "run").unwrap();
        let rep = resolve_replacement(&cf, m, 0, 0, ApplyMode::Inline, "Test").unwrap().unwrap();
        assert_eq!(rep.native_name, "crussty$graft$0");
        let rebuilt = rebuild(&cf, &[rep]).unwrap();
        // parse the rebuilt class and verify structure
        let cf2 = parse_class(&rebuilt).unwrap();
        assert_eq!(cf2.methods.len(), cf.methods.len() + 1, "native method appended");
        let native = cf2
            .methods
            .iter()
            .find(|m| m.name == "crussty$graft$0")
            .expect("synthetic native present");
        assert_eq!(native.descriptor, "()V");
        assert_eq!(native.access_flags & 0x0100, 0x0100, "ACC_NATIVE");
        assert_eq!(native.access_flags & 0x0008, 0x0008, "ACC_STATIC");
        assert_eq!(native.access_flags & 0x0002, 0x0002, "ACC_PRIVATE");
        assert!(native.code.is_none(), "native methods carry no Code");
        // the target body: invokestatic + return
        let run2 = cf2.methods.iter().find(|m| m.name == "run").unwrap();
        let code = run2.code.as_ref().unwrap();
        let body = &cf2.data[code.code_off..code.code_off + code.code_len];
        assert_eq!(body.len(), 4, "invokestatic(3) + return(1)");
        assert_eq!(body[0], OP_INVOKESTATIC);
        let mref = u16::from_be_bytes([body[1], body[2]]);
        let (owner, name, dsig) =
            super::super::transform::resolve_methodref(&cf2, mref).unwrap();
        assert_eq!(name, "crussty$graft$0");
        assert_eq!(dsig, "()V");
        assert_eq!(owner, "Test");
        assert_eq!(body[3], OP_RETURN);
        // idempotent: resolving against the rebuilt bytes finds an
        // already-grafted body and skips it.
        let m2 = cf2.methods.iter().find(|m| m.name == "run").unwrap();
        assert!(resolve_replacement(&cf2, m2, 0, 0, ApplyMode::Inline, "Test").unwrap().is_none());
    }

    #[test]
    fn apply_grafts_instance_method_with_receiver() {
        let mut c = Cb::new();
        let t = c.utf8("Test");
        let o = c.utf8("java/lang/Object");
        let run = c.utf8("run");
        let v = c.utf8("(I)V");
        let code_n = c.utf8("Code");
        let cl_t = c.class(t);
        let cl_o = c.class(o);
        // instance method (access 0x0001 public, no ACC_STATIC)
        let bytes = c.build(
            cl_t,
            cl_o,
            code_n,
            vec![(0x0001, run, v, Some(vec![0x03, 0xAC]))],
        );
        let cf = parse_class(&bytes).unwrap();
        let m = cf.methods.iter().find(|m| m.name == "run").unwrap();
        let rep = resolve_replacement(&cf, m, 0, 0, ApplyMode::Inline, "Test").unwrap().unwrap();
        assert!(!rep.is_static);
        let rebuilt = rebuild(&cf, &[rep]).unwrap();
        let cf2 = parse_class(&rebuilt).unwrap();
        let run2 = cf2.methods.iter().find(|m| m.name == "run").unwrap();
        let code = run2.code.as_ref().unwrap();
        let body = &cf2.data[code.code_off..code.code_off + code.code_len];
        // aload_0, iload_1, invokespecial, return
        assert_eq!(body, &[OP_ALOAD_0, 0x1A + 1, OP_INVOKESPECIAL, 0, body[4], OP_RETURN]);
        let native = cf2
            .methods
            .iter()
            .find(|m| m.name == "crussty$graft$0")
            .unwrap();
        assert_eq!(native.access_flags & 0x0008, 0, "instance native is NOT static");
    }

    #[test]
    fn rebuild_preserves_unrelated_bytes() {
        let bytes = test_class_static();
        let cf = parse_class(&bytes).unwrap();
        let m = cf.methods.iter().find(|m| m.name == "run").unwrap();
        let rep = resolve_replacement(&cf, m, 0, 0, ApplyMode::Inline, "Test").unwrap().unwrap();
        let rebuilt = rebuild(&cf, &[rep]).unwrap();
        // The tail (class attributes) is byte-identical.
        let tail_len = bytes.len() - cf.methods_end;
        assert_eq!(
            &bytes[cf.methods_end..],
            &rebuilt[rebuilt.len() - tail_len..],
            "class attributes verbatim"
        );
        // original constant pool verbatim after the patched count
        assert_eq!(&bytes[10..cf.cp_end], &rebuilt[10..cf.cp_end]);
        let cp_count_orig = u16::from_be_bytes([bytes[8], bytes[9]]);
        let cp_count_new = u16::from_be_bytes([rebuilt[8], rebuilt[9]]);
        assert_eq!(cp_count_new, cp_count_orig + 3, "utf8 + nat + mref appended");
    }

    #[test]
    fn synchronized_method_is_skipped() {
        let mut c = Cb::new();
        let t = c.utf8("Test");
        let o = c.utf8("java/lang/Object");
        let run = c.utf8("run");
        let v = c.utf8("()V");
        let code_n = c.utf8("Code");
        let cl_t = c.class(t);
        let cl_o = c.class(o);
        // ACC_SYNCHRONIZED static method
        let bytes = c.build(
            cl_t,
            cl_o,
            code_n,
            vec![(0x0029, run, v, Some(vec![0x03, 0xAC]))],
        );
        let cf = parse_class(&bytes).unwrap();
        let m = cf.methods.iter().find(|m| m.name == "run").unwrap();
        assert!(resolve_replacement(&cf, m, 0, 0, ApplyMode::Inline, "Test").unwrap().is_none());
    }

    #[test]
    fn abstract_method_is_skipped() {
        let bytes = {
            let mut c = Cb::new();
            let t = c.utf8("Test");
            let o = c.utf8("java/lang/Object");
            let run = c.utf8("run");
            let v = c.utf8("()V");
            let cl_t = c.class(t);
            let cl_o = c.class(o);
            // ACC_ABSTRACT | ACC_PUBLIC, no Code attribute
            c.build(cl_t, cl_o, 0, vec![(0x0401, run, v, None)])
        };
        let cf = parse_class(&bytes).unwrap();
        let m = cf.methods.iter().find(|m| m.name == "run").unwrap();
        assert!(resolve_replacement(&cf, m, 0, 0, ApplyMode::Inline, "Test").unwrap().is_none());
    }

    #[test]
    fn two_grafts_get_stable_slots_and_mrefs() {
        let mut c = Cb::new();
        let t = c.utf8("Test");
        let o = c.utf8("java/lang/Object");
        let a = c.utf8("aaa");
        let b = c.utf8("bbb");
        let v = c.utf8("()V");
        let code_n = c.utf8("Code");
        let cl_t = c.class(t);
        let cl_o = c.class(o);
        let bytes = c.build(
            cl_t,
            cl_o,
            code_n,
            vec![
                (0x0009, b, v, Some(vec![0x03, 0xAC])), // registered SECOND (slot 1)
                (0x0009, a, v, Some(vec![0x03, 0xAC])), // registered FIRST (slot 0)
            ],
        );
        let cf = parse_class(&bytes).unwrap();
        let m0 = cf.methods.iter().find(|m| m.name == "aaa").unwrap();
        let m1 = cf.methods.iter().find(|m| m.name == "bbb").unwrap();
        let r0 = resolve_replacement(&cf, m0, 0, 0, ApplyMode::Inline, "Test").unwrap().unwrap();
        let r1 = resolve_replacement(&cf, m1, 1, 1, ApplyMode::Inline, "Test").unwrap().unwrap();
        assert_eq!(r0.native_name, "crussty$graft$0");
        assert_eq!(r1.native_name, "crussty$graft$1");
        let rebuilt = rebuild(&cf, &[r0, r1]).unwrap();
        let cf2 = parse_class(&rebuilt).unwrap();
        assert_eq!(
            cf2.methods
                .iter()
                .filter(|m| m.name.starts_with("crussty$graft$"))
                .count(),
            2
        );
        for (mi, slot) in [("aaa", 0u16), ("bbb", 1u16)] {
            let m = cf2.methods.iter().find(|m| m.name == mi).unwrap();
            let code = m.code.as_ref().unwrap();
            let body = &cf2.data[code.code_off..code.code_off + code.code_len];
            let mref = u16::from_be_bytes([body[1], body[2]]);
            let (_, name, _) = super::super::transform::resolve_methodref(&cf2, mref).unwrap();
            assert_eq!(name, format!("crussty$graft${slot}"));
        }
    }

    #[test]
    fn pattern_grammar_shared_with_transform() {
        // The transform wildcard grammar: `x*` is a prefix match (no
        // mid-patterns), exact names match exactly.
        assert!(matches_pattern("java/util/*", "java/util/HashMap"));
        assert!(matches_pattern("java/util/*", "java/util/concurrent/ConcurrentMap"));
        assert!(!matches_pattern("java/util/HashMap", "java/util/ArrayList"));
        assert!(!matches_pattern("*/HashMap", "java/util/TreeMap"));
    }
}
