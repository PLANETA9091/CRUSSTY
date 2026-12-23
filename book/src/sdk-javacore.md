# JVM Core: graft, sweep, GC

Three bricks that push the platform past the kernel's own boundary: a
module can now **rewrite the whole JVM** — `java.*`/`jdk.*` included —
replace Java method bodies with Rust code, and stop fighting the
collector. Everything below lives behind the platform table (CPB 2; the
gc entry-point override was appended in CPB 3) with
`cplug-sdk` wrappers; the runtime-side implementation is
`runtime/src/platform/{graft,javacore,gc}.rs`.

## Graft: a Java method becomes a Rust function

`Injection::MethodEntry` only *prepends* a probe — the Java body still
runs. A **graft** replaces the body entirely: the registered Rust function
becomes THE implementation of the method. Mechanically the runtime
rewrites the target class on load (or retransform):

1. the method's `Code` attribute is replaced with `load args; invoke
   crussty$graft$N; return`;
2. a synthetic `private static|instance native crussty$graft$N(<same
   descriptor>)` is appended to the class itself;
3. the module's function pointer is bound to it via `RegisterNatives`
   (at JVMTI `ClassPrepare` for new loads, or right after a sweep for
   classes that loaded earlier).

Because the native is declared with the target's own descriptor, the JVM
hands over **typed** arguments — no boxing, no marshalling:

- static target: `fn(env, jclass, ...args) -> ret`
- instance target: `fn(env, jobject this, ...args) -> ret`

```rust
use cplug_sdk::graft::graft_native;

// Replace java.util.HashMap.hash(Object)'s Java mixing with pure Rust:
unsafe extern "C" fn my_hash(
    env: *mut jni_sys::JNIEnv,
    _class: jni_sys::jclass,
    key: jni_sys::jobject,
) -> jni_sys::jint {
    // read the key's hashCode via JNI, mix in Rust, return jint ...
    0
}

graft_native(
    "java/util/HashMap",
    "hash",
    "(Ljava/lang/Object;)I",
    my_hash as *const std::ffi::c_void,
);

// HashMap.hash loaded long ago? Sweep it (see below) and the graft bites:
cplug_sdk::javacore::retransform_sweep(Some("java/util/*"));
```

Rules and rails:

- the pointer's ABI must match the descriptor — the JVM passes typed args
  with no runtime check, so double-check it;
- constructors (`<init>`/`<clinit>`) and `synchronized` methods are
  refused; abstract/native targets are skipped;
- the exact method is claimed (`graft:<class>#<method>:<descriptor>`): two
  modules cannot graft the same method silently;
- a hot reload purges the replaced generation's grafts and retransforms
  the affected classes — their Java bodies come back automatically
  (retransformation replays the ORIGINAL bytes).

## Sweep: patch classes that loaded before you

Class-load hooks only fire while a class loads. `java.base` is up long
before modules run — to patch it, push already-loaded classes through
retransformation (JVMTI re-sends each class's ORIGINAL bytes through the
same pipeline, so transform rules, SDK byte hooks and grafts all apply):

```rust
use cplug_sdk::javacore::retransform_sweep;

retransform_sweep(Some("java/util/*"));       // one package tree
retransform_sweep(Some("net/minecraft/*"));   // the kernel
retransform_sweep(None);                      // the WHOLE JVM (heavy!)
```

The pattern grammar is the transform-rule one (exact / `prefix*` /
`*/suffix` / `*`). A sweep recompiles every touched class (interpreter
immediately, JIT lazily), so wide sweeps belong on a worker thread. The
runtime can also boot one automatically: `CRUSSTY_JVM_SWEEP=java/util/*`
in the environment arms a post-boot sweep.

Rules proven on a live JVM:

- **Run sweeps from a worker thread.** A `RetransformClasses` issued
  synchronously from `cplugin_init` (i.e. from inside `JNI_OnLoad` /
  the module handshake window) returns Ok but does not deliver the
  `ClassFileLoadHook` replays — the patch never lands. Spawn a thread,
  sleep a beat, sweep there.
- **java.base targets link through a runtime-defined dispatch class**
  (`dev/crussty/graft/D*`, bootstrap loader, Dispatch mode — the class
  schema never changes). The runtime grants the JVM-module edges for it
  (JVMTI `AddModuleReads` from the target's module +
  `AddModuleExports` of the dispatch package), which is what cured the
  historical `IllegalAccessError` on the first call from a patched
  `java.base` body.
- **CDS caveat.** Redefining MANY CDS-archived core classes in one
  process can trip a HotSpot edge (an indy bootstrap such as
  `StringConcatFactory` failing its module check on JDK 21.0.13).
  Individually the same grafts work; for aggressive multi-class
  surgery of archived core classes run the JVM with `-Xshare:off`.
- A hot Java method keeps its already-JIT-compiled (and inlined into
  callers) copy until the JVM deoptimizes it — patching affects new
  interpreted execution immediately and compiled callers after the
  settle. Never-compiled methods dispatch on the very first call.

## GC entry-point replacement: the system GC request path IS Rust

Beyond ergonomics, the gc brick can replace the CODE of Java's
programmatic GC request path. `java.lang.Runtime.gc()` is a **native**
method — the entry `System.gc()` funnels into — and `RegisterNatives`
re-binds an existing native in place, no bytecode work needed:

```rust
use cplug_sdk::gc::{self, GcRequestMode};

// The request still performs a real full GC — original semantics,
// now executed by the runtime's Rust handler:
gc::override_gc_requests(GcRequestMode::Force)?;

// ...or absorb the requests entirely: counted, published on the bus
// as crussty.gc.request, NO collection runs (the loudest proof that
// the code is ours):
gc::override_gc_requests(GcRequestMode::Skip)?;

// ...and restore the JVM's own linkage at any time (RegisterNatives
// with a NULL pointer re-enables the default library lookup):
gc::override_gc_requests(GcRequestMode::Original)?;
```

Every re-bound request is logged and counted; `stats_json()` reports
`gc_request_policy` (`force` / `skip` / `original`) and `gc_requests`.
Env shortcut: `CRUSSTY_SYSTEM_GC=force|skip` arms it at boot — a
module-free JVM still runs the GC request path as CRUSSTY code.

## GC: make the collector predictable

`runtime/src/platform/gc.rs` gives modules four levers:

| Lever | What it does |
|---|---|
| `gc::force_gc()` | JVMTI `ForceGarbageCollection` — compact at a chosen moment (between rounds), not mid-tick |
| pause stats | every GC's pause is measured (`GarbageCollectionStart/Finish`), published to the bus as `crussty.gc.pause` and the telemetry snapshot |
| `gc::set_mode(..)` | heap ergonomics presets applied LIVE through the HotSpot diagnostic MBean — `Compact` (10/30), `Balanced` (25/50), `Performance` (40/70) (`MinHeapFreeRatio`/`MaxHeapFreeRatio`, no restart) |
| `gc::enable_alloc_sampling(n)` | JVMTI sampled allocation: 1 sample per ~n bytes → allocation-pressure estimate in the stats |

```rust
use cplug_sdk::gc::{self, GcMode};

gc::set_mode(GcMode::Performance);   // keep more free heap, fewer pauses
gc::force_gc();                       // compact right now
println!("{}", gc::stats_json().unwrap_or_default());
```

Stats JSON shape (stable names, parse it): `mode`, `count`,
`total_pause_ms`, `max_pause_ms`, `last_pause_ms`, `avg_pause_ms`,
`alloc_sampling_interval`, `alloc_estimate_bytes`,
`gc_request_policy`, `gc_requests`, `runtime_gc_rebound`,
`heap{used,committed,max}`.

Env shortcuts (no code needed): `CRUSSTY_GC_MODE=compact|balanced|performance`
arms a preset at boot; `CRUSSTY_ALLOC_SAMPLE=<bytes>` arms sampling;
`CRUSSTY_JVM_SWEEP=<pattern>` arms the boot sweep.
