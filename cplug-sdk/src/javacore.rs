//! javacore: patch the WHOLE JVM, not just classes that load after you.
//!
//! A transform rule / graft registered at `cplugin_init` applies to every
//! class loaded afterwards — but `java.base` and friends loaded LONG before.
//! The sweep walks every loaded class matching a pattern and pushes them
//! through the JVMTI retransformation pipeline, where your byte hooks, the
//! transform engine and grafts all see their ORIGINAL bytes again.
//!
//! ```ignore
//! use cplug_sdk::javacore::retransform_sweep;
//!
//! // Patch every already-loaded java.util class:
//! retransform_sweep(Some("java/util/*"));
//!
//! // ...or the entire JVM (heavy — run it from a worker thread):
//! std::thread::spawn(|| retransform_sweep(None));
//! ```
//!
//! Pattern grammar (same as transform rules): exact name, `prefix*`, `*/suffix`,
//! `*`. `None` = every loaded class. A `*` sweep over a running server
//! recompiles ~10-20k classes — use it deliberately, from a worker thread.

use crate::platform_api;

/// Retransform every loaded class matching `pattern` (`None` = all).
/// Returns the number of retransformed classes, negative on failure.
/// Runs synchronously on the CALLING thread — spawn a worker for wide sweeps.
pub fn retransform_sweep(pattern: Option<&str>) -> i32 {
    let Some(api) = platform_api() else {
        return -1;
    };
    let Some(f) = api.java_retransform_sweep else {
        return -1; // runtime predates the JVM Core update
    };
    let pattern_c = pattern.and_then(|p| std::ffi::CString::new(p).ok());
    let ptr = pattern_c
        .as_ref()
        .map(|c| c.as_ptr())
        .unwrap_or(std::ptr::null());
    unsafe { f(ptr) }
}
