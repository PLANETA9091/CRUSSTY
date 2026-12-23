//! Brick 14: gc — GC control and visibility from native code.
//!
//! The user-facing problem: "Java's own GC gets in the way of what we want".
//! A JVMTI agent cannot stop the collector from running — but it CAN see
//! every GC as it happens (JVMTI `GarbageCollectionStart/Finish`), force one
//! when convenient (`ForceGarbageCollection`), sample allocation pressure
//! (`SampledObjectAlloc`), and retune the collector's ergonomics live via
//! the HotSpot diagnostic MBean (`MinHeapFreeRatio` / `MaxHeapFreeRatio` are
//! *manageable* flags — settable at runtime without a restart). This brick
//! exposes all four as one surface:
//!
//! - [`force_gc`] — request a full GC right now (module-driven compaction
//!   at a chosen moment instead of a random mid-tick stop);
//! - pause statistics: count / total / max / last pause, published to the
//!   event bus (`crussty.gc.pause`) and the telemetry snapshot on every
//!   finish;
//! - [`set_mode`] — heap-ergonomics presets: `Compact` (small heap, tighter
//!   ratios), `Balanced` (default-ish), `Performance` (keep more free heap,
//!   fewer GCs). The env `CRUSSTY_GC_MODE=compact|balanced|performance`
//!   arms one at bring-up; modules can switch at any time via the platform
//!   API;
//! - allocation sampling (opt-in: env `CRUSSTY_ALLOC_SAMPLE=<bytes>` or the
//!   platform API): JVMTI samples one allocation per interval; the brick
//!   accumulates an estimated allocation rate so modules can SEE what feeds
//!   the GC.
//!
//! The MBean dance happens inside a tiny Java helper (`GcHelper`, compiled
//! from `runtime/hook-src/dev/crussty/hooks/GcHelper.java`, embedded and
//! defined into the SYSTEM class loader — it references `javax.management`,
//! which lives in the platform loader: reachable from the application
//! loader, NOT from a bootstrap-defined class).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use jni::objects::JValue;
use jni::signature::RuntimeMethodSignature;

/// Heap ergonomics mode. The ratios are the classic *manageable* pair
/// (`MinHeapFreeRatio` / `MaxHeapFreeRatio`) the HotSpot ergonomics consult
/// after every full GC to decide whether to shrink or grow the heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Tuning off — the JVM's own ergonomics stay untouched.
    Off,
    /// Small resident heap: aggressive shrink after full GCs (good for
    /// memory-starved boxes / containers).
    Compact,
    /// Slightly tighter than the HotSpot defaults.
    Balanced,
    /// Keep more free heap: fewer GCs, faster ticks (throughput preset).
    Performance,
}

impl Mode {
    fn id(self) -> i32 {
        match self {
            Mode::Off => 0,
            Mode::Compact => 1,
            Mode::Balanced => 2,
            Mode::Performance => 3,
        }
    }
    pub fn from_id(v: i32) -> Option<Mode> {
        match v {
            0 => Some(Mode::Off),
            1 => Some(Mode::Compact),
            2 => Some(Mode::Balanced),
            3 => Some(Mode::Performance),
            _ => None,
        }
    }
    /// (MinHeapFreeRatio, MaxHeapFreeRatio)
    pub fn ratios(self) -> (i32, i32) {
        match self {
            Mode::Off => (0, 0),
            // HotSpot's own defaults are 40/70 (parallel GC ergonomics).
            Mode::Compact => (10, 30),
            Mode::Balanced => (25, 50),
            Mode::Performance => (40, 70),
        }
    }
}

/// Current mode (0 = Off) — readable lock-free by the stats snapshot.
static MODE: AtomicU32 = AtomicU32::new(0);
/// GC pause bookkeeping.
static GC_COUNT: AtomicU64 = AtomicU64::new(0);
static TOTAL_PAUSE_NS: AtomicU64 = AtomicU64::new(0);
static MAX_PAUSE_NS: AtomicU64 = AtomicU64::new(0);
static LAST_PAUSE_NS: AtomicU64 = AtomicU64::new(0);
/// Allocation sampling bookkeeping (sampled bytes x interval = estimate).
static SAMPLE_INTERVAL_BYTES: AtomicU32 = AtomicU32::new(0);
static SAMPLED_COUNT: AtomicU64 = AtomicU64::new(0);
static SAMPLED_EST_BYTES: AtomicU64 = AtomicU64::new(0);

fn gc_start_slot() -> &'static Mutex<Option<Instant>> {
    static S: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

/// JVMTI GarbageCollectionStart — remember the timestamp.
pub fn on_gc_start() {
    *gc_start_slot().lock().unwrap() = Some(Instant::now());
}

/// JVMTI GarbageCollectionFinish — accumulate the pause, publish the event.
pub fn on_gc_finish() {
    let started = gc_start_slot().lock().unwrap().take();
    let pause_ns = started
        .map(|t| t.elapsed().as_nanos() as u64)
        .unwrap_or(0); // missed Start (event enabled mid-GC) — no pause math
    let count = GC_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    TOTAL_PAUSE_NS.fetch_add(pause_ns, Ordering::Relaxed);
    LAST_PAUSE_NS.store(pause_ns, Ordering::Relaxed);
    MAX_PAUSE_NS.fetch_max(pause_ns, Ordering::Relaxed);

    let pause_ms = pause_ns as f64 / 1_000_000.0;
    super::telemetry::publish_metric("crussty_gc_pause_ms", pause_ms, Some("ms"), None);
    // Event bus: modules can subscribe and react (e.g. re-tune caches after
    // a long pause). Zero payload cost when nobody listens (the bus gates).
    let bus = super::events::global_ref();
    bus.publish(
        "crussty.gc.pause",
        &serde_json::json!({
            "pause_ms": pause_ms,
            "count": count,
            "total_pause_ms": TOTAL_PAUSE_NS.load(Ordering::Relaxed) as f64 / 1_000_000.0,
        }),
    );
}

/// Force a full GC (JVMTI `ForceGarbageCollection`). Blocks until it ends.
pub fn force_gc() -> Result<(), String> {
    crate::with_attached_public(|| {
        let Some(env) = crate::jvmti_env() else {
            return Err("no jvmti env".to_string());
        };
        env.force_garbage_collection()
            .map_err(|e| format!("ForceGarbageCollection: {e:?}"))
    })
    .unwrap_or_else(|| Err("VM not attachable".to_string()))
}

// ---------------------------------------------------------------------------
// GC entry-point replacement — the system GC request path becomes OUR code
// ---------------------------------------------------------------------------

/// What a re-bound `java.lang.Runtime.gc()` does with a GC request.
///
/// `Runtime.gc` is the NATIVE entry the whole programmatic GC chain funnels
/// into (`System.gc()` is a plain Java method whose body calls
/// `Runtime.getRuntime().gc()`), so re-binding it via `RegisterNatives`
/// replaces the CODE of every programmatic GC request in the JVM with a
/// Rust handler — no bytecode rewriting, works on the already-loaded class.
/// The JVM's own native entry (`JVM_GC`) is no longer reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestPolicy {
    /// The request produces a real full GC — the original semantics, executed
    /// by our code (JVMTI ForceGarbageCollection) instead of the JVM's own
    /// native entry.
    Force,
    /// The request ends in Rust: counted, published, ignored. No GC runs —
    /// the strongest proof that the code is ours.
    Skip,
}

impl RequestPolicy {
    fn id(self) -> i32 {
        match self {
            RequestPolicy::Force => 0,
            RequestPolicy::Skip => 1,
        }
    }
    fn from_id(v: i32) -> Option<RequestPolicy> {
        match v {
            0 => Some(RequestPolicy::Force),
            1 => Some(RequestPolicy::Skip),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            RequestPolicy::Force => "force",
            RequestPolicy::Skip => "skip",
        }
    }
}

/// The armed request policy ([`RequestPolicy::id`]; default = Force — the
/// original semantics, only the code changed).
static REQUEST_POLICY: AtomicU32 = AtomicU32::new(0);
/// Programmatic GC requests that reached the re-bound entry.
static GC_REQUESTS: AtomicU64 = AtomicU64::new(0);
/// Whether `Runtime.gc` is currently re-bound (stats_json reporting).
static RUNTIME_GC_REBOUND: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Replace the code of `java.lang.Runtime.gc()` (and thereby `System.gc()`)
/// with [`runtime_gc_handler`]. `java.lang.Runtime` is long loaded by the
/// time anything can call this — `RegisterNatives` re-binds an existing
/// native method in place, no class-load machinery involved.
pub fn rebind_runtime_gc(policy: RequestPolicy) -> Result<(), String> {
    REQUEST_POLICY.store(policy.id() as u32, Ordering::Relaxed);
    let rc = register_runtime_gc_native(runtime_gc_handler as *mut c_void);
    if rc.is_ok() {
        RUNTIME_GC_REBOUND.store(true, Ordering::Release);
        eprintln!(
            "[crussty-runtime] gc: Runtime.gc() re-bound to CRUSSTY Rust code (policy: {}); \
             System.gc() now executes Rust",
            policy.name()
        );
    }
    rc
}

/// Restore the JVM's own linkage: `RegisterNatives` with a NULL function
/// pointer re-enables the default library lookup (the original
/// `Java_java_lang_Runtime_gc`).
pub fn restore_runtime_gc() -> Result<(), String> {
    let rc = register_runtime_gc_native(std::ptr::null_mut());
    if rc.is_ok() {
        RUNTIME_GC_REBOUND.store(false, Ordering::Release);
        eprintln!("[crussty-runtime] gc: Runtime.gc() restored to the JVM's own native");
    }
    rc
}

/// RegisterNatives on `java/lang/Runtime` for `gc()V` with the given fn
/// pointer (NULL = restore the default binding).
fn register_runtime_gc_native(fn_ptr: *mut c_void) -> Result<(), String> {
    crate::with_attached_env(|env| -> Result<(), String> {
        let cls = env
            .find_class(jni::jni_str!("java/lang/Runtime"))
            .map_err(|e| format!("find Runtime: {e:?}"))?;
        let name = std::ffi::CString::new("gc").expect("no interior NUL");
        let sig = std::ffi::CString::new("()V").expect("no interior NUL");
        let method = unsafe {
            jni::NativeMethod::from_raw_parts(
                jni::strings::JNIStr::from_ptr(name.as_ptr()),
                jni::strings::JNIStr::from_ptr(sig.as_ptr()),
                fn_ptr,
            )
        };
        unsafe { env.register_native_methods(cls, &[method]) }
            .map_err(|e| format!("RegisterNatives Runtime.gc: {e:?}"))
    })
    .unwrap_or(Err("VM not attachable".to_string()))
}

/// The Rust implementation of `Runtime.gc()` — the JVM hands over an attached
/// thread and typed arguments through the standard JNI native ABI (here:
/// `(env, this)` for the instance method), zero marshalling. Every
/// programmatic GC request in the process now flows through this function.
pub(crate) unsafe extern "system" fn runtime_gc_handler(
    _env: *mut jni::sys::JNIEnv,
    _this: jni::sys::jobject,
) {
    let n = GC_REQUESTS.fetch_add(1, Ordering::Relaxed) + 1;
    let policy = REQUEST_POLICY.load(Ordering::Relaxed) as i32;
    eprintln!(
        "[crussty-runtime] gc: Runtime.gc() #{} executed as CRUSSTY Rust code \
         (policy: {} — {})",
        n,
        RequestPolicy::from_id(policy).map(|p| p.name()).unwrap_or("?"),
        match RequestPolicy::from_id(policy) {
            Some(RequestPolicy::Force) => "forcing a real full GC",
            _ => "request absorbed, no collection",
        }
    );
    // Event bus: modules can subscribe to the REQUEST edge (before the
    // collection, unlike crussty.gc.pause) — e.g. flush caches first.
    super::events::global_ref().publish(
        "crussty.gc.request",
        &serde_json::json!({
            "source": "Runtime.gc",
            "calls": n,
            "policy": RequestPolicy::from_id(policy).map(|p| p.name()).unwrap_or("?"),
        }),
    );
    match RequestPolicy::from_id(policy) {
        Some(RequestPolicy::Force) => {
            if let Err(e) = force_gc() {
                eprintln!("[crussty-runtime] gc request #{n}: force failed: {e}");
            }
        }
        _ => {} // Skip — the request ends here, in Rust
    }
}

/// Current mode id (0 = Off) — cheap, lock-free.
pub fn current_mode() -> i32 {
    MODE.load(Ordering::Relaxed) as i32
}

/// Switch the heap-ergonomics mode at runtime. Applies the ratios through
/// the GcHelper MBean bridge.
pub fn set_mode(mode: Mode) -> Result<(), String> {
    MODE.store(mode.id() as u32, Ordering::Relaxed);
    if mode == Mode::Off {
        return Ok(());
    }
    let (min, max) = mode.ratios();
    call_gc_helper(
        jni::jni_str!("setHeapFreeRatios"),
        "(II)V",
        &[JValue::from(min), JValue::from(max)],
    )
    .map_err(|e| format!("set_mode {mode:?}: {e}"))
}

/// Heap snapshot through GcHelper — `(used, committed, max)`.
pub fn heap_usage() -> Option<(u64, u64, u64)> {
    let used = call_gc_helper_long(jni::jni_str!("heapUsed"), "()J").ok()?;
    let committed = call_gc_helper_long(jni::jni_str!("heapCommitted"), "()J").ok()?;
    let max = call_gc_helper_long(jni::jni_str!("heapMax"), "()J").ok()?;
    Some((used as u64, committed as u64, max as u64))
}

static GC_HELPER_DEFINED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

const GC_HELPER_BYTES: &[u8] =
    include_bytes!("../../build/hooks/dev/crussty/hooks/GcHelper.class");

/// Define GcHelper into the SYSTEM class loader (once per process). The
/// helper references javax.management — a platform-loader package reachable
/// from the application loader, not from a bootstrap-defined class.
fn define_gc_helper_once(env: &mut jni::Env) -> Result<(), String> {
    if GC_HELPER_DEFINED.load(Ordering::Acquire) {
        return Ok(());
    }
    let loader = jni::objects::JClassLoader::get_system_class_loader(env)
        .map_err(|e| format!("get_system_class_loader: {e:?}"))?;
    let name = jni::jni_str!("dev/crussty/hooks/GcHelper");
    env.define_class(Some(name), &loader, GC_HELPER_BYTES)
        .map_err(|e| format!("define GcHelper: {e:?}"))?;
    GC_HELPER_DEFINED.store(true, Ordering::Release);
    Ok(())
}

/// Call a static `dev.crussty.hooks.GcHelper` method that returns void.
fn call_gc_helper(name: &jni::strings::JNIStr, sig: &str, args: &[JValue]) -> Result<(), String> {
    crate::with_attached_env(|env| -> Result<(), String> {
        define_gc_helper_once(env)?;
        let cls = env
            .find_class(jni::jni_str!("dev/crussty/hooks/GcHelper"))
            .map_err(|e| format!("find GcHelper: {e:?}"))?;
        let runtime_sig = RuntimeMethodSignature::from_str(sig)
            .map_err(|e| format!("sig {sig}: {e:?}"))?;
        let parsed = runtime_sig.method_signature();
        env.call_static_method(cls, name, parsed, args)
            .map_err(|e| format!("GcHelper.{name:?}{sig}: {e:?}"))?;
        Ok(())
    })
    .unwrap_or(Err("VM not attachable".to_string()))
}

/// Call a static GcHelper method that returns a long.
fn call_gc_helper_long(name: &jni::strings::JNIStr, sig: &str) -> Result<i64, String> {
    crate::with_attached_env(|env| -> Result<i64, String> {
        define_gc_helper_once(env)?;
        let cls = env
            .find_class(jni::jni_str!("dev/crussty/hooks/GcHelper"))
            .map_err(|e| format!("find GcHelper: {e:?}"))?;
        let runtime_sig = RuntimeMethodSignature::from_str(sig)
            .map_err(|e| format!("sig {sig}: {e:?}"))?;
        let parsed = runtime_sig.method_signature();
        let ret = env
            .call_static_method(cls, name, parsed, &[])
            .map_err(|e| format!("GcHelper.{name:?}{sig}: {e:?}"))?;
        match ret {
            jni::objects::JValueOwned::Long(v) => Ok(v),
            other => Err(format!("GcHelper.{name:?}: expected long, got {}", other.type_name())),
        }
    })
    .unwrap_or(Err("VM not attachable".to_string()))
}

// ---------------------------------------------------------------------------
// allocation sampling
// ---------------------------------------------------------------------------

/// Enable allocation sampling at `interval_bytes` (one JVMTI sample per
/// ~interval bytes allocated; 0 disables). The capability is claimed at
/// agent init; the event is armed lazily here.
pub fn enable_alloc_sampling(interval_bytes: u32) -> Result<(), String> {
    SAMPLE_INTERVAL_BYTES.store(interval_bytes, Ordering::Relaxed);
    crate::with_attached_public(|| {
        let Some(env) = crate::jvmti_env() else {
            return Err("no jvmti env".to_string());
        };
        if interval_bytes == 0 {
            env.set_event_notification_mode(
                false,
                jvmti_bindings::sys::jvmti::JVMTI_EVENT_SAMPLED_OBJECT_ALLOC,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("disable sampled alloc: {e:?}"))?;
            return Ok(());
        }
        env.set_heap_sampling_interval(interval_bytes as i32)
            .map_err(|e| format!("set sampling interval: {e:?}"))?;
        env.set_event_notification_mode(
            true,
            jvmti_bindings::sys::jvmti::JVMTI_EVENT_SAMPLED_OBJECT_ALLOC,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("enable sampled alloc: {e:?}"))?;
        Ok(())
    })
    .unwrap_or(Err("VM not attachable".to_string()))
}

/// JVMTI SampledObjectAlloc — one sample per interval. Each sample
/// represents roughly `interval` bytes of allocation: accumulate the
/// estimate (the observable allocation-pressure signal).
pub fn on_alloc_sample(size: i64) {
    let interval = SAMPLE_INTERVAL_BYTES.load(Ordering::Relaxed) as u64;
    SAMPLED_COUNT.fetch_add(1, Ordering::Relaxed);
    if interval > 0 {
        SAMPLED_EST_BYTES.fetch_add(size.max(0) as u64 * interval, Ordering::Relaxed);
    } else {
        SAMPLED_EST_BYTES.fetch_add(size.max(0) as u64, Ordering::Relaxed);
    }
}

/// The sampling interval currently armed (0 = off).
pub fn alloc_sampling_interval() -> u32 {
    SAMPLE_INTERVAL_BYTES.load(Ordering::Relaxed)
}

/// Estimated allocated bytes since sampling was enabled.
pub fn sampled_alloc_estimate() -> u64 {
    SAMPLED_EST_BYTES.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// stats
// ---------------------------------------------------------------------------

/// The full GC stats snapshot as JSON (stable field names, modules parse it):
/// `{"mode":1,"count":4,"total_pause_ms":..,"max_pause_ms":..,
///   "last_pause_ms":..,"avg_pause_ms":..,
///   "alloc_sampling_interval":0,"alloc_estimate_bytes":0,
///   "gc_request_policy":"force","gc_requests":2,"runtime_gc_rebound":true,
///   "heap":{"used":..,"committed":..,"max":..}}`.
pub fn stats_json() -> String {
    let count = GC_COUNT.load(Ordering::Relaxed);
    let total_ns = TOTAL_PAUSE_NS.load(Ordering::Relaxed);
    let max_ns = MAX_PAUSE_NS.load(Ordering::Relaxed);
    let last_ns = LAST_PAUSE_NS.load(Ordering::Relaxed);
    let avg_ms = if count > 0 {
        total_ns as f64 / 1_000_000.0 / count as f64
    } else {
        0.0
    };
    let heap = heap_usage().map(|(u, c, m)| serde_json::json!({ "used": u, "committed": c, "max": m }));
    let policy = match RequestPolicy::from_id(REQUEST_POLICY.load(Ordering::Relaxed) as i32) {
        Some(p) if RUNTIME_GC_REBOUND.load(Ordering::Relaxed) => p.name(),
        _ => "original",
    };
    serde_json::json!({
        "mode": MODE.load(Ordering::Relaxed),
        "count": count,
        "total_pause_ms": total_ns as f64 / 1_000_000.0,
        "max_pause_ms": max_ns as f64 / 1_000_000.0,
        "last_pause_ms": last_ns as f64 / 1_000_000.0,
        "avg_pause_ms": avg_ms,
        "alloc_sampling_interval": SAMPLE_INTERVAL_BYTES.load(Ordering::Relaxed),
        "alloc_estimate_bytes": SAMPLED_EST_BYTES.load(Ordering::Relaxed),
        "sample_count": SAMPLED_COUNT.load(Ordering::Relaxed),
        "gc_request_policy": policy,
        "gc_requests": GC_REQUESTS.load(Ordering::Relaxed),
        "runtime_gc_rebound": RUNTIME_GC_REBOUND.load(Ordering::Relaxed),
        "heap": heap,
    })
    .to_string()
}

/// Boot-time arming: env `CRUSSTY_GC_MODE` + `CRUSSTY_ALLOC_SAMPLE` +
/// `CRUSSTY_SYSTEM_GC`. Called from bring_up (the VM is live; GcHelper
/// defines lazily on first JNI use).
pub fn install() {
    if let Ok(m) = std::env::var("CRUSSTY_SYSTEM_GC") {
        match m.trim().to_ascii_lowercase().as_str() {
            "force" => match rebind_runtime_gc(RequestPolicy::Force) {
                Ok(()) => {}
                Err(e) => eprintln!("[crussty-runtime] CRUSSTY_SYSTEM_GC=force failed: {e}"),
            },
            "skip" => match rebind_runtime_gc(RequestPolicy::Skip) {
                Ok(()) => {}
                Err(e) => eprintln!("[crussty-runtime] CRUSSTY_SYSTEM_GC=skip failed: {e}"),
            },
            "original" => {
                if let Err(e) = restore_runtime_gc() {
                    eprintln!("[crussty-runtime] CRUSSTY_SYSTEM_GC=original failed: {e}");
                }
            }
            "" => {}
            other => eprintln!(
                "[crussty-runtime] unknown CRUSSTY_SYSTEM_GC '{other}' (want force|skip|original)"
            ),
        }
    }
    if let Ok(m) = std::env::var("CRUSSTY_GC_MODE") {
        let mode = match m.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Mode::Compact),
            "balanced" => Some(Mode::Balanced),
            "performance" => Some(Mode::Performance),
            _ => None,
        };
        if let Some(mode) = mode {
            match set_mode(mode) {
                Ok(()) => eprintln!(
                    "[crussty-runtime] gc mode '{mode:?}' armed (ratios {:?})",
                    mode.ratios()
                ),
                Err(e) => eprintln!("[crussty-runtime] gc mode '{m}' failed: {e}"),
            }
        } else if !m.is_empty() {
            eprintln!(
                "[crussty-runtime] unknown CRUSSTY_GC_MODE '{m}' (want compact|balanced|performance)"
            );
        }
    }
    if let Ok(v) = std::env::var("CRUSSTY_ALLOC_SAMPLE") {
        match v.trim().parse::<u32>() {
            Ok(bytes) if bytes > 0 => match enable_alloc_sampling(bytes) {
                Ok(()) => {
                    eprintln!("[crussty-runtime] alloc sampling armed (1 sample / {bytes} bytes)")
                }
                Err(e) => eprintln!("[crussty-runtime] alloc sampling failed: {e}"),
            },
            _ => eprintln!("[crussty-runtime] bad CRUSSTY_ALLOC_SAMPLE '{v}' (want bytes)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_ids_and_ratios() {
        for (m, id) in [
            (Mode::Off, 0),
            (Mode::Compact, 1),
            (Mode::Balanced, 2),
            (Mode::Performance, 3),
        ] {
            assert_eq!(m.id(), id);
            assert_eq!(Mode::from_id(id), Some(m));
        }
        assert_eq!(Mode::from_id(9), None);
        assert_eq!(Mode::Compact.ratios(), (10, 30));
        assert_eq!(Mode::Performance.ratios(), (40, 70));
        assert_eq!(Mode::Balanced.ratios(), (25, 50));
    }

    #[test]
    fn pause_stats_accumulate() {
        // Simulate one GC cycle without a real JVM.
        on_gc_start();
        on_gc_start(); // second start overwrites (JVMTI Start/Finish pairs)
        std::thread::sleep(std::time::Duration::from_millis(2));
        on_gc_finish();
        let count = GC_COUNT.load(Ordering::Relaxed);
        assert!(count >= 1);
        let total = TOTAL_PAUSE_NS.load(Ordering::Relaxed);
        assert!(total >= 1_000_000, "a 2ms pause must register (ns={total})");
        assert_eq!(MAX_PAUSE_NS.load(Ordering::Relaxed), total);
        assert_eq!(LAST_PAUSE_NS.load(Ordering::Relaxed), total);
        // stats json parses and carries the fields
        let v: serde_json::Value = serde_json::from_str(&stats_json()).unwrap();
        assert_eq!(v["mode"], current_mode() as u64);
        assert!(v["count"].as_u64().unwrap() >= 1);
        assert!(v["total_pause_ms"].as_f64().unwrap() >= 1.0);
    }

    #[test]
    fn alloc_sample_estimate_scales_with_interval() {
        SAMPLE_INTERVAL_BYTES.store(512, Ordering::Relaxed);
        let before = SAMPLED_EST_BYTES.load(Ordering::Relaxed);
        on_alloc_sample(100); // one 100-byte sample at interval 512
        let after = SAMPLED_EST_BYTES.load(Ordering::Relaxed);
        assert_eq!(after - before, 51200);
        SAMPLE_INTERVAL_BYTES.store(0, Ordering::Relaxed);
    }

    #[test]
    fn request_policy_mapping() {
        assert_eq!(RequestPolicy::Force.id(), 0);
        assert_eq!(RequestPolicy::Skip.id(), 1);
        assert_eq!(RequestPolicy::from_id(0), Some(RequestPolicy::Force));
        assert_eq!(RequestPolicy::from_id(1), Some(RequestPolicy::Skip));
        assert_eq!(RequestPolicy::from_id(9), None);
        assert_eq!(RequestPolicy::Force.name(), "force");
        assert_eq!(RequestPolicy::Skip.name(), "skip");
    }

    #[test]
    fn stats_json_shape() {
        let v: serde_json::Value = serde_json::from_str(&stats_json()).unwrap();
        for key in [
            "mode",
            "count",
            "total_pause_ms",
            "max_pause_ms",
            "last_pause_ms",
            "avg_pause_ms",
            "alloc_sampling_interval",
            "alloc_estimate_bytes",
            "gc_request_policy",
            "gc_requests",
            "runtime_gc_rebound",
        ] {
            assert!(v.get(key).is_some(), "stats missing {key}");
        }
    }

    #[test]
    fn gc_request_handler_counts_and_absorbs() {
        // Skip policy: the handler runs on a bare thread (env/this unused),
        // counts the request, publishes the event, collects NOTHING — no JVM
        // involved (force would only degrade to an Err log without one).
        REQUEST_POLICY.store(RequestPolicy::Skip.id() as u32, Ordering::Relaxed);
        let before = GC_REQUESTS.load(Ordering::Relaxed);
        unsafe { runtime_gc_handler(std::ptr::null_mut(), std::ptr::null_mut()) };
        unsafe { runtime_gc_handler(std::ptr::null_mut(), std::ptr::null_mut()) };
        assert_eq!(GC_REQUESTS.load(Ordering::Relaxed), before + 2);
        // The stats snapshot carries the new fields and reports the rebind.
        RUNTIME_GC_REBOUND.store(true, Ordering::Release);
        let v: serde_json::Value = serde_json::from_str(&stats_json()).unwrap();
        assert_eq!(v["gc_request_policy"], "skip");
        assert!(v["gc_requests"].as_u64().unwrap() >= 2);
        assert_eq!(v["runtime_gc_rebound"], true);
        RUNTIME_GC_REBOUND.store(false, Ordering::Release);
        // Un-rebound state reports the original policy regardless of the
        // stored mode.
        let v: serde_json::Value = serde_json::from_str(&stats_json()).unwrap();
        assert_eq!(v["gc_request_policy"], "original");
        REQUEST_POLICY.store(RequestPolicy::Force.id() as u32, Ordering::Relaxed);
    }
}
