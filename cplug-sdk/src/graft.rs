//! Graft: replace Java method bodies with native Rust implementations.
//!
//! The strongest form of "change Java to Rust": the Java code of the target
//! method does not run at all — its body becomes a direct call into YOUR
//! function, with the JVM marshalling **typed** arguments through the
//! standard JNI native ABI (zero boxing, zero marshalling overhead).
//!
//! ```ignore
//! use cplug_sdk::graft::graft_native;
//!
//! // Replace java.util.HashMap.putNode's hash mixing with a Rust version:
//! // the target is static `(II)I`-shaped, so the native is
//! // fn(env, jclass, jint, jint) -> jint.
//! unsafe extern "C" fn my_mixing(
//!     env: *mut jni_sys::JNIEnv,
//!     class: jni_sys::jclass,
//!     a: i32,
//!     b: i32,
//! ) -> i32 {
//!     // ... pure Rust, no JNI needed ...
//!     (a ^ b).wrapping_mul(0x9E37_79B9)
//! }
//!
//! graft_native(
//!     "java/util/HashMap",
//!     "hash",
//!     "(Ljava/lang/Object;)I",
//!     my_mixing as *const std::ffi::c_void,
//! );
//! ```
//!
//! Contract (enforced by the runtime, see cplug-abi `graft_register`):
//! - static target  → `fn(env: *mut JNIEnv, class: jclass, ...args) -> ret`
//! - instance target → `fn(env: *mut JNIEnv, this: jobject, ...args) -> ret`
//!   (the receiver arrives as the first JVM-pushed argument, exactly like a
//!   normal JNI native method);
//! - the function pointer's signature MUST match the target descriptor — the
//!   JVM hands over typed arguments with no runtime check; a mismatch is
//!   undefined behavior at the JVM level, so double-check the descriptor;
//! - refused targets: constructors and synchronized methods;
//! - if the class already loaded, trigger a sweep afterwards
//!   (`javacore::retransform_sweep("java/util/*")`) — the graft applies on
//!   retransform and the natives re-bind automatically.
//!
//! The registration is claimed under the key
//! `graft:<class>#<method>:<descriptor>`: two modules grafting the SAME
//! method cannot happen silently — the second one gets -2.

use crate::{claim, platform_api};

/// Register a graft. Returns 0 on success, negative on failure (-2 = another
/// module already owns this exact method; -3 = malformed descriptor; -1 =
/// the runtime predates the graft API or arguments are bad).
pub fn graft_native(
    class_internal: &str,
    method: &str,
    descriptor: &str,
    native_fn: *const std::ffi::c_void,
) -> i32 {
    let key = format!("graft:{class_internal}#{method}:{descriptor}");
    if !claim(&key) {
        eprintln!(
            "[cplug-sdk] graft {key}: already claimed by another module; skipping"
        );
        return -2;
    }
    let Some(api) = platform_api() else {
        return -1;
    };
    let Some(f) = api.graft_register else {
        return -1; // runtime predates the JVM Core update
    };
    let Ok(class) = std::ffi::CString::new(class_internal) else {
        return -1;
    };
    let Ok(method) = std::ffi::CString::new(method) else {
        return -1;
    };
    let Ok(desc) = std::ffi::CString::new(descriptor) else {
        return -1;
    };
    unsafe { f(class.as_ptr(), method.as_ptr(), desc.as_ptr(), native_fn) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn graft_without_runtime_reports_unsupported() {
        // No cplugin_init happened in this test process: the platform table
        // is unknown, the wrapper must degrade to -1 (never panic).
        unsafe extern "C" fn noop(
            _env: *mut jni_sys_stub::JNIEnv,
            _class: jni_sys_stub::jclass,
        ) {
        }
        mod jni_sys_stub {
            #[allow(non_camel_case_types)]
            pub type JNIEnv = std::ffi::c_void;
            #[allow(non_camel_case_types)]
            pub type jclass = std::ffi::c_void;
        }
        let rc = super::graft_native(
            "java/util/HashMap",
            "hash",
            "(Ljava/lang/Object;)I",
            noop as *const std::ffi::c_void,
        );
        assert_eq!(rc, -1);
    }
}
