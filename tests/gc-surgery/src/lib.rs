//! gc-surgery — the live proof module for the "system Java code is
//! replaceable" claim. Loaded by the CRUSSTY runtime, it performs two
//! surgeries on the running JVM from `cplugin_init`:
//!
//! 1. **GC entry points → Rust** (`cplug_sdk::gc::override_gc_requests`):
//!    the native `java.lang.Runtime.gc()V` — the entry `System.gc()` funnels
//!    into — is re-bound via `RegisterNatives` to the runtime's Rust
//!    handler. Every programmatic GC request in the process now executes
//!    Rust (counted, published on `crussty.gc.request`, and with the Skip
//!    policy: absorbed — no collection runs at all).
//! 2. **A java.base method body → Rust** (`graft_register` + sweep):
//!    `java.lang.Math.max(int,int)` loaded LONG before the module armed, so
//!    the graft applies through the whole-JVM retransform/redefine sweep —
//!    dispatch-mode bytes, a bootstrap-defined dispatch class, and (the
//!    piece that previously broke with IllegalAccessError) the JVMTI
//!    AddModuleReads/AddModuleExports edges that let java.base link to it.
//!
//! Run it through scripts/ (see the JVM Core report): the runtime brings the
//! module up on the JNI path (`System.load`) or the agent path.

use cplug_sdk::gc::{override_gc_requests, GcRequestMode};
use cplug_sdk::graft::graft_native;
use cplug_sdk::javacore::retransform_sweep;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

/// How many Math.max calls reached the Rust implementation.
static MAX_CALLS: AtomicU64 = AtomicU64::new(0);
/// How many HashMap.hash calls reached the Rust implementation.
static HASH_CALLS: AtomicU64 = AtomicU64::new(0);
/// How many Integer.signum calls reached the Rust implementation.
static SIGNUM_CALLS: AtomicU64 = AtomicU64::new(0);

/// Which policy the GC entry override uses: the module reads the same env
/// contract the runtime's own boot arming uses (`CRUSSTY_SYSTEM_GC`), so the
/// proof run can pick Skip (requests absorbed) or Force (real GC, still our
/// code). Default: Skip — the loudest possible "this code is ours".
fn policy_from_env() -> GcRequestMode {
    match std::env::var("CRUSSTY_SYSTEM_GC")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "force" => GcRequestMode::Force,
        _ => GcRequestMode::Skip,
    }
}

/// The single required export. Runs on the caller's thread (attached, live
/// phase on the JNI path) — synchronous, so when System.load returns the
/// surgeries are already in place.
#[no_mangle]
pub extern "system" fn cplugin_init(
    api: *const cplug_abi::CPluginApi,
    vm: cplug_abi::JavaVmPtr,
    _options: *const std::ffi::c_char,
) -> i32 {
    unsafe { cplug_sdk::init(api, vm) };

    // 1) The programmatic GC request path becomes Rust code.
    let rc = override_gc_requests(policy_from_env());
    eprintln!("[gc-surgery] gc entry override: rc={rc} (policy {:?})", policy_from_env());

    // 2) java.base method bodies become Rust code. These classes loaded
    //    LONG before this module armed — the sweep is what makes it stick.
    let gr = graft_native(
        "java/lang/Math",
        "max",
        "(II)I",
        rust_max as *const c_void,
    );
    eprintln!("[gc-surgery] graft Math.max(II)I registered: rc={gr}");
    let gr2 = graft_native(
        "java/util/HashMap",
        "hash",
        "(Ljava/lang/Object;)I",
        rust_hash as *const c_void,
    );
    eprintln!("[gc-surgery] graft HashMap.hash(Ljava/lang/Object;)I registered: rc={gr2}");
    // signum: never called during JVM boot (no compiled code, no inlining)
    // — the cleanest dispatch proof for a redefine-patched java.base body.
    let gr3 = graft_native(
        "java/lang/Integer",
        "signum",
        "(I)I",
        rust_signum as *const c_void,
    );
    eprintln!("[gc-surgery] graft Integer.signum(I)I registered: rc={gr3}");
    // The sweeps run on a WORKER thread (the documented usage): a
    // RetransformClasses issued synchronously from cplugin_init (inside
    // JNI_OnLoad) returns Ok but does not deliver the ClassFileLoadHook
    // replays — from a plain live-phase thread it does.
    let sweeps = std::thread::Builder::new()
        .name("gc-surgery-sweeps".into())
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            // Bisect switch: CRUSSTY_TEST_SWEEPS="Math,HashMap,Integer"
            // (default: all three) — which java.base classes get patched.
            let wanted: Vec<String> = std::env::var("CRUSSTY_TEST_SWEEPS")
                .unwrap_or_else(|_| "Math,HashMap,Integer".to_string())
                .split(',')
                .map(|s| s.trim().to_string())
                .collect();
            let do_sweep = |name: &str| {
                if wanted.iter().any(|w| w == name) {
                    let n = retransform_sweep(Some(&format!("java/lang/{name}")));
                    eprintln!("[gc-surgery] java.base sweep 'java/lang/{name}': swept={n}");
                } else {
                    eprintln!("[gc-surgery] sweep 'java/lang/{name}' skipped (env)");
                }
            };
            do_sweep("Math");
            do_sweep("HashMap");
            do_sweep("Integer");
        })
        .is_ok();
    eprintln!("[gc-surgery] sweeps scheduled on worker: {sweeps}");
    0
}

/// The Rust implementation of `java.lang.Math.max(int,int)`. The JVM hands
/// over typed arguments through the standard JNI native ABI — static form:
/// `(env, jclass, jint, jint) -> jint`. Correct semantics (the JVM calls it
/// everywhere), plus a counter and proof lines for the first calls.
unsafe extern "system" fn rust_max(
    _env: *mut c_void,
    _class: *mut c_void,
    a: i32,
    b: i32,
) -> i32 {
    let n = MAX_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 {
        eprintln!("[gc-surgery] PROOF: Math.max is executing as RUST CODE (call #{n})");
    }
    if a > b {
        a
    } else {
        b
    }
}

/// The Rust implementation of `java.util.HashMap.hash(Object)`. A constant
/// hash keeps the map fully consistent (put and get both flow through the
/// same constant — entries collide, lookups stay correct); the counter and
/// the proof line are the point.
unsafe extern "system" fn rust_hash(
    _env: *mut c_void,
    _class: *mut c_void,
    _key: *mut c_void,
) -> i32 {
    let n = HASH_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 {
        eprintln!("[gc-surgery] PROOF: HashMap.hash is executing as RUST CODE (call #{n})");
    }
    777
}

/// The Rust implementation of `java.lang.Integer.signum(int)` — correct
/// semantics, first-call proof lines.
unsafe extern "system" fn rust_signum(
    _env: *mut c_void,
    _class: *mut c_void,
    a: i32,
) -> i32 {
    let n = SIGNUM_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 {
        eprintln!("[gc-surgery] PROOF: Integer.signum is executing as RUST CODE (call #{n})");
    }
    if a == 0 {
        0
    } else if a > 0 {
        1
    } else {
        -1
    }
}
