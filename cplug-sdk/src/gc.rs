//! gc: GC control and visibility ("Java's own GC stops being an obstacle").
//!
//! A JVMTI agent cannot stop the collector from running — but it CAN force
//! one at a chosen moment, SEE every pause as it happens, measure allocation
//! pressure, and retune the heap ergonomics live (the `MinHeapFreeRatio` /
//! `MaxHeapFreeRatio` pair is *manageable*: settable at runtime through the
//! HotSpot diagnostic MBean, no restart).
//!
//! ```ignore
//! use cplug_sdk::gc::{self, GcMode};
//!
//! // Compact the heap between rounds instead of gambling on a mid-tick GC:
//! gc::force_gc();
//!
//! // Throughput preset: keep more free heap, fewer pauses:
//! gc::set_mode(GcMode::Performance);
//!
//! // Where do the allocations come from? (1 sample / 512 KiB)
//! gc::enable_alloc_sampling(512 * 1024);
//!
//! // Everything as JSON: pauses, sampling, heap usage
//! println!("{}", gc::stats_json().unwrap_or_default());
//! ```
//!
//! Pause events also land on the platform event bus as `crussty.gc.pause`
//! (`{"pause_ms": .., "count": .., "total_pause_ms": ..}`) — subscribe via
//! `crate::events` if a module wants to react to long pauses.

use crate::platform_api;
use std::ffi::c_char;

/// Heap ergonomics preset (see runtime gc.rs for the ratio table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcMode {
    Off,
    Compact,
    Balanced,
    Performance,
}

impl GcMode {
    fn id(self) -> i32 {
        match self {
            GcMode::Off => 0,
            GcMode::Compact => 1,
            GcMode::Balanced => 2,
            GcMode::Performance => 3,
        }
    }
}

/// Request a full GC now (JVMTI ForceGarbageCollection; blocks until it
/// ends). Returns 0 on success, negative on failure.
pub fn force_gc() -> i32 {
    let Some(api) = platform_api() else {
        return -1;
    };
    let Some(f) = api.gc_force else {
        return -1; // runtime predates the JVM Core update
    };
    unsafe { f() }
}

/// GC stats snapshot (JSON): mode, count, total/max/last/avg pause ms,
/// alloc sampling interval + estimate, heap usage. `None` when the runtime
/// predates the JVM Core update.
pub fn stats_json() -> Option<String> {
    let api = platform_api()?;
    let f = api.gc_stats_json?;
    unsafe {
        let ptr = f();
        if ptr.is_null() {
            return None;
        }
        Some(cstr_to_string(ptr))
    }
}

/// Switch the heap-ergonomics preset live. Returns 0 on success, -2 unknown
/// mode (cannot happen for this enum), -3 the MBean bridge failed.
pub fn set_mode(mode: GcMode) -> i32 {
    let Some(api) = platform_api() else {
        return -1;
    };
    let Some(f) = api.gc_set_mode else {
        return -1;
    };
    unsafe { f(mode.id()) }
}

/// Arm allocation sampling: one JVMTI SampledObjectAlloc per
/// `interval_bytes` allocated (0 = off). The estimate accumulates in
/// [`stats_json`].
pub fn enable_alloc_sampling(interval_bytes: i32) -> i32 {
    let Some(api) = platform_api() else {
        return -1;
    };
    let Some(f) = api.gc_alloc_sampling else {
        return -1;
    };
    unsafe { f(interval_bytes) }
}

/// What the re-bound programmatic GC request entry does (see
/// [`override_gc_requests`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcRequestMode {
    /// The request still performs a real full GC — original semantics,
    /// executed by the runtime's Rust code.
    Force,
    /// The request ends in Rust: counted, published (`crussty.gc.request`),
    /// NO collection runs.
    Skip,
    /// Restore the JVM's own native linkage (undo a previous override).
    Original,
}

impl GcRequestMode {
    fn id(self) -> i32 {
        match self {
            GcRequestMode::Force => 0,
            GcRequestMode::Skip => 1,
            GcRequestMode::Original => 2,
        }
    }
}

/// Replace the CODE of Java's programmatic GC request path with the
/// runtime's Rust handler: the native `java.lang.Runtime.gc()V` (the entry
/// `System.gc()` funnels into) is re-bound via `RegisterNatives` — the JVM's
/// own native entry is no longer reached by any caller. Works on the
/// already-loaded class, no sweep needed. Every request is counted and
/// published; stats_json reports `gc_request_policy` / `gc_requests`.
///
/// ```ignore
/// use cplug_sdk::gc::{self, GcRequestMode};
///
/// // GC requests become ours: count + absorb them (no collection):
/// gc::override_gc_requests(GcRequestMode::Skip)?;
/// // ...or keep the original semantics, just in our code:
/// gc::override_gc_requests(GcRequestMode::Force)?;
/// // ...and restore the JVM's own binding at any time:
/// gc::override_gc_requests(GcRequestMode::Original)?;
/// ```
///
/// Returns 0 on success, -1 when the runtime predates CPB 3, -2 unknown
/// mode, negative on failure.
pub fn override_gc_requests(mode: GcRequestMode) -> i32 {
    let Some(api) = platform_api() else {
        return -1;
    };
    // The table entry was appended in CPB 3: on an older runtime the struct
    // ENDS before this field — reading it would be out-of-bounds, so gate on
    // the version first.
    if api.version < 3 {
        return -1;
    }
    let Some(f) = api.gc_system_gc_override else {
        return -1;
    };
    unsafe { f(mode.id()) }
}

/// Borrowed-pointer read (the runtime owns the stats buffer until the next
/// call).
unsafe fn cstr_to_string(p: *const c_char) -> String {
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    let bytes = std::slice::from_raw_parts(p.cast::<u8>(), len);
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn mode_ids_match_the_runtime_table() {
        assert_eq!(GcMode::Off.id(), 0);
        assert_eq!(GcMode::Compact.id(), 1);
        assert_eq!(GcMode::Balanced.id(), 2);
        assert_eq!(GcMode::Performance.id(), 3);
    }

    #[test]
    fn wrappers_degrade_without_runtime() {
        // No cplugin_init in this process: every wrapper must return the
        // "unsupported" -1 without panicking.
        assert_eq!(force_gc(), -1);
        assert_eq!(stats_json(), None);
        assert_eq!(set_mode(GcMode::Compact), -1);
        assert_eq!(enable_alloc_sampling(1024), -1);
        assert_eq!(override_gc_requests(GcRequestMode::Skip), -1);
        assert_eq!(override_gc_requests(GcRequestMode::Original), -1);
    }

    #[test]
    fn request_mode_ids_match_the_runtime_contract() {
        assert_eq!(GcRequestMode::Force.id(), 0);
        assert_eq!(GcRequestMode::Skip.id(), 1);
        assert_eq!(GcRequestMode::Original.id(), 2);
    }

    #[test]
    fn cstr_reader_handles_utf8() {
        let src = CString::new("hello 世界").unwrap();
        let s = unsafe { cstr_to_string(src.as_ptr()) };
        assert_eq!(s, "hello 世界");
    }
}
