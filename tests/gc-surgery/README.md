# gc-surgery — live-proof module ("system Java code is replaceable")

A minimal test fixture that performs two surgeries on the running JVM from
`cplugin_init` and logs `PROOF:` lines the moment they take effect:

1. **GC entry points → Rust** — `cplug_sdk::gc::override_gc_requests`:
   the native `java.lang.Runtime.gc()V` (the entry `System.gc()` funnels
   into) is re-bound to the runtime's Rust handler. Policy comes from the
   same env contract the runtime boot uses (`CRUSSTY_SYSTEM_GC`,
   default: skip).
2. **java.base method bodies → Rust** — grafts + sweeps:
   `java.lang.Math.max(int,int)`, `java.util.HashMap.hash(Object)` and
   `java.lang.Integer.signum(int)` become Rust functions (correct
   semantics, counters, first-call proof lines). Which classes get swept
   is selectable: `CRUSSTY_TEST_SWEEPS="Math,HashMap,Integer"`.

## Run the proof (plain JDK 21, no Minecraft kernel)

```bash
cargo build --release --manifest-path runtime/Cargo.toml
cargo build --release --manifest-path tests/gc-surgery/Cargo.toml

mkdir -p /tmp/live-test/modules/gc-surgery
cp tests/gc-surgery/target/release/libgc_surgery.so /tmp/live-test/modules/gc-surgery/
printf '{"id":"gc-surgery","main":"libgc_surgery.so"}\n' > /tmp/live-test/modules/gc-surgery/module.json

# then a plain Java program (scripts in the runtime repo docs / report):
#   System.load("<runtime>/target/release/libcrussty_runtime.so")
#   ... call System.gc() x3, Math.max, HashMap.put/get, Integer.signum
CRUSSTY_RUNTIME_OPTIONS="modules=/tmp/live-test/modules" \
CRUSSTY_SYSTEM_GC=skip \
CRUSSTY_NO_SIGNALS=1 \
java -Xshare:off LiveGcTest.java \
  runtime/target/release/libcrussty_runtime.so
```

Notes (proven on OpenJDK 21.0.13, Debian):

- sweeps run on the module's worker thread (a sweep issued synchronously
  from `cplugin_init` does not deliver the CFLH replays);
- `-Xshare:off` for multi-class surgery of CDS-archived core classes —
  three archived classes redefined in one process can trip a HotSpot
  module-check edge in the indy bootstrap otherwise;
- with `CRUSSTY_SYSTEM_GC=skip` the three `System.gc()` calls take
  ~40 µs total; with `force` — ~30 ms (four real full GCs executed by
  the Rust handler).
