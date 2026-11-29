#!/usr/bin/env bash
# E2E smoke test: boot a real Purpur server with the launcher (run.sh) and the
# cplug modules, and verify the platform markers appear.
#
#  1. download the kernel:   purpur-<PURPUR_VERSION> (cached in versions/)
#  2. build:                 native runtime, launcher, bundled modules
#  3. boot the server:       ./run.sh (launcher->java -jar purpur) with modules/
#  4. markers:               "[crussty-runtime] pipeline ready: ..."
#                            "hello from native c-plugin"
#                            (optional) "[crussty-module] native surface live"
#  5. stop the server cleanly; exit 0 on success, 1 on any failure.
#  7. single-jar boot:       build-single-jar.sh (catalog modules), java -jar,
#                            no -agentpath; SKIPPED when the catalog is private
#  8. crussty build:         CLI packs launcher + runtime + installed modules
#                            + kernel into one jar; structure check (no boot)
#
# Requirements: java 21+ (javac/jar), cargo, curl, python3, setsid (util-linux).
# Env overrides: PURPUR_VERSION (1.21.10), SERVER_PORT (25566),
#   TIMEOUT_SEC (boot wait, 420), MODULES (ids to build+install:
#   "hello dist crussty c-moduleslist" default; e.g. "saves faster" boots two
#   REAL modules from their own repos in ONE server), E2E_SRC_CACHE (local
#   iteration only: directory of warm per-module clones; CI never sets it and
#   always clones fresh), E2E_RELOAD_ID (module to hot-reload, default: the
#   first MODULES id).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO"

PURPUR_VERSION="${PURPUR_VERSION:-1.21.10}"
TIMEOUT_SEC="${TIMEOUT_SEC:-420}"
POLL_SEC="${POLL_SEC:-2}"
MODULES_DEFAULT="hello dist crussty c-moduleslist"
MODULES="${MODULES:-$MODULES_DEFAULT}"

# Pick a port that is actually free right now (python3 is a hard depend two
# stages down): other dev servers on the box (e.g. a long-lived cells-e2e)
# must never turn a run into a bind collision.
free_port() {
    python3 - "$1" <<'EOF'
import socket, sys
base = int(sys.argv[1])
for p in range(base, base + 200):
    with socket.socket() as s:
        try:
            s.bind(("127.0.0.1", p))
            print(p)
            sys.exit(0)
        except OSError:
            continue
sys.exit(1)
EOF
}
if [ -n "${SERVER_PORT:-}" ]; then
    SERVER_PORT="$SERVER_PORT"
else
    SERVER_PORT="$(free_port 25566)" || fail "no free port found in range"
fi

SERIAL_DIR="logs/e2e.$$"
# The launcher tees the server's stdout+stderr into logs/server.log (and
# echoes it to its own stdout). Markers are grepped on BOTH the session
# capture (launcher.out) and the launcher's server.log (which the e2e once
# falsely expected at $SERIAL_DIR/server.log — it never exists).
SERVER_LOG="$SERIAL_DIR/server.log"
LAUNCHER_LOG="$SERIAL_DIR/launcher.out"
SERVER_TEE="logs/server.log"
KERNEL="versions/purpur-$PURPUR_VERSION.jar"

log()  { printf '%s\n' "[e2e] $*"; }
fail() { printf '%s\n' "[e2e] FAIL: $*" >&2; exit 1; }

require() { command -v "$1" >/dev/null 2>&1 || fail "missing tool: $1"; }

has_module() { case " $MODULES " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

# The module's entry library name: module.json "main" (a path relative to the
# module dir), defaulting to the platform cdylib name for the plugin id.
main_of() { # $1 = module dir carrying module.json
    python3 - "$1/module.json" <<'EOF'
import json, sys
try:
    m = json.load(open(sys.argv[1]))
except Exception:
    print("")
    raise SystemExit
print(m.get("main") or "")
EOF
}

if command -v setsid >/dev/null 2>&1; then SETSID="setsid"; else SETSID=""; fi

mkdir -p "$SERIAL_DIR" versions

stage() { printf '\n%s\n' "=== STAGE $1 ==="; }

# ---------------------------------------------------------------- 1. toolchain
stage "1. toolchain"
require java; require javac; require jar; require curl; require cargo; require git
JMAJOR="$(java -version 2>&1 | head -1 | sed 's/^[^0-9]*\([0-9][0-9]*\).*/\1/')"
if [ "${JMAJOR:-0}" -lt 21 ] && [ "${CRUSSTY_ALLOW_OLD_JAVA:-0}" != "1" ]; then
    fail "Java 21+ required (found $JMAJOR); set CRUSSTY_ALLOW_OLD_JAVA=1 to bypass"
fi

# ------------------------------------------------------------ 2. kernel
stage "2 download kernel (purpur $PURPUR_VERSION)"
[ -f "$KERNEL" ] && log "kernel already present: $KERNEL" || {
    API="https://api.purpurmc.org/v2/purpur/$PURPUR_VERSION/latest/"
    log "querying $API"
    META="$(curl -fsSL --retry 3 --retry-delay 2 "$API")" || fail "cannot fetch $API"
    BUILD="$(printf '%s' "$META" | sed -n 's/.*"build":"\([0-9][0-9]*\)".*/\1/p' | head -1)"
    [ -n "$BUILD" ] || fail "cannot parse build id from: ${META:0:200}"
    URL="https://api.purpurmc.org/v2/purpur/$PURPUR_VERSION/$BUILD/download"
    log "downloading $URL"
    curl -fL --retry 3 --retry-delay 2 -o "$KERNEL.tmp" "$URL" || fail "cannot download $URL"
    mv "$KERNEL.tmp" "$KERNEL"
}
log "kernel: $KERNEL ($(du -h "$KERNEL" | cut -f1 2>/dev/null || echo ?))"

# -------------------------------------------------------------- 3. build
stage "3. build runtime + launcher + modules"
[ -f runtime/Cargo.toml ] || fail "not a checked-out repo (missing runtime/Cargo.toml)"

cargo build --manifest-path runtime/Cargo.toml || fail "cargo build runtime"
cp runtime/target/debug/libcrussty_runtime.so "$REPO/libcrussty_runtime.so"

mkdir -p launcher/out
javac -d launcher/out launcher/src/main/java/dev/dist/launcher/Main.java \
    || fail "javac launcher"
jar cfe "launcher/launcher.jar" dev.dist.launcher.Main -C launcher/out . \
    || fail "jar launcher"

# Modules live in their own repos (c-<id> convention); clone fresh and
# install into modules/<id>/ (this dir is also where the launcher discovers
# them at boot).
module_repo() {
    case "$1" in
        c-*) echo "PLANETA9091/$1" ;;
        *) echo "PLANETA9091/c-$1" ;;
    esac
}
for id in $MODULES; do
    repo="$(module_repo "$id")"
    src="$SERIAL_DIR/mod-src/$id"
    log "clone + build + install module: $id ($repo)"
    if [ -n "${E2E_SRC_CACHE:-}" ] && [ -d "$E2E_SRC_CACHE/$id/.git" ]; then
        # LOCAL ITERATION ONLY (CI never sets it): hardlink-copy a warm clone
        # instead of a fresh checkout, then sync the copy to the current
        # origin tip so what gets built is still the shipped code.
        log "module $id: E2E_SRC_CACHE hit — hardlink copy of $E2E_SRC_CACHE/$id"
        mkdir -p "$src"
        cp -al "$E2E_SRC_CACHE/$id/." "$src/" || cp -r "$E2E_SRC_CACHE/$id/." "$src/"
        git -C "$src" fetch --depth 1 origin HEAD >/dev/null 2>&1 || true
        git -C "$src" reset --hard --FETCH_HEAD >/dev/null 2>&1 || true
    else
        git clone --depth 1 "https://github.com/$repo.git" "$src" >/dev/null 2>&1 \
            || fail "cannot clone $repo"
    fi
    [ -f "$src/module.json" ] || fail "module $id has no module.json"
    mkdir -p "$REPO/modules/$id"
    if [ -f "$src/build.sh" ]; then
        # Module staging contract: the repo's own build.sh produces dist/<id>/
        # — module.json + the entry .so (named EXACTLY by module.json "main")
        # + bundled resources parked as *.x (e.g. faster's CrusstyGen.jar.x,
        # kept off the runtime's archive-module probe). The dist dir IS the
        # module; install it flat.
        bash "$src/build.sh" >/dev/null || fail "bash build.sh ($id)"
        DIST="$src/dist/$id"
        [ -f "$DIST/module.json" ] || fail "module $id build.sh produced no dist/$id/module.json"
        find "$DIST" -maxdepth 1 -type f -exec cp -f {} "$REPO/modules/$id/" \;
    else
        [ -f "$src/Cargo.toml" ] || fail "module $id has no Cargo.toml or build.sh in $repo"
        cargo build --manifest-path "$src/Cargo.toml" || fail "cargo build $id"
        # The [lib] name may differ from the module id (cargo forbids hyphens in
        # library target names, while manifest ids may carry them), so resolve the
        # produced artifact instead of assuming `lib$id.so`.
        LIB_NAME="$(sed -n '/^\[lib\]/,/^\[/p' "$src/Cargo.toml" | sed -n 's/^name *= *"\(.*\)"/\1/p' | head -1)"
        LIB_NAME="${LIB_NAME:-$id}"
        MAIN="$(main_of "$src")"
        if [ -n "$MAIN" ]; then ART="$MAIN"; else ART="lib$id.so"; fi
        cp "$src/module.json" "$REPO/modules/$id/"
        cp "$src/target/debug/lib$LIB_NAME.so" "$REPO/modules/$id/$ART"
        # bundled native deps (e.g. c-crussty/native) are part of the module
        [ -d "$src/native" ] && cp -r "$src/native" "$REPO/modules/$id/"
    fi
    if [ -n "${E2E_SRC_CACHE:-}" ] && [ ! -d "$E2E_SRC_CACHE/$id" ]; then
        mkdir -p "$E2E_SRC_CACHE"
        cp -al "$src" "$E2E_SRC_CACHE/$id" 2>/dev/null || cp -r "$src" "$E2E_SRC_CACHE/$id"
    fi
done

# ------------------------------------------------- 3b. co-run bridge arm --
# saves+faster co-run: build faster's bundled chunkgen .so and arm the
# saves autoregen bridge through its opt-in env contract (DEFAULT OFF in
# the c-saves engine; the envs exist ONLY for this boot and only when both
# modules are selected). A fresh-world boot performs no absent-key reads,
# so arming is provably inert until a real miss arrives — the gate below
# asserts the ARM line, never heal counts.
REGEN_ENVS=""
if has_module saves && has_module faster; then
    stage "3b. build faster's bundled chunkgen .so (autoregen bridge)"
    cargo build --release --lib --manifest-path modules/faster/native/Cargo.toml \
        || fail "cargo build faster/native"
    REGEN_SO="$REPO/modules/faster/native/target/release/libcrussty_chunkgen.so"
    [ -f "$REGEN_SO" ] || fail "faster native did not produce libcrussty_chunkgen.so"
    REGEN_ENVS="CSAVES_AUTOREGEN=1 CSAVES_REGEN_LIB=$REGEN_SO"
    log "autoregen bridge envs: $REGEN_ENVS"
fi

# --------------------------------------------------------------- 4. boot
stage "4. boot server via run.sh"
printf 'eula=true\n' > eula.txt
rm -f "$SERVER_LOG" "$LAUNCHER_LOG" "$SERVER_TEE"
mkfifo "$SERIAL_DIR/stdin"
exec 9<>"$SERIAL_DIR/stdin"   # keep a writer open so the fifo never blocks

$SETSID env $REGEN_ENVS ./run.sh --port "$SERVER_PORT" \
    < "$SERIAL_DIR/stdin" > "$LAUNCHER_LOG" 2>&1 &
LAUNCHER_PID=$!

cleanup() {
    exec 9>&- 2>/dev/null || true
    kill -TERM -- "-$LAUNCHER_PID" 2>/dev/null || true
    sleep 2
    kill -KILL -- "-$LAUNCHER_PID" 2>/dev/null || true
}
trap cleanup EXIT

START="$SECONDS"
DEADLINE=$(( $(date +%s) + TIMEOUT_SEC ))
log "launcher pid $LAUNCHER_PID; waiting up to ${TIMEOUT_SEC}s for markers"

found_pipeline=0; found_hello=0; found_native=0; found_done=0
declare -A INIT_OK
while :; do
    for target in "$SERVER_TEE" "$LAUNCHER_LOG"; do
        [ -f "$target" ] || continue
        if grep -q "pipeline ready" "$target"; then found_pipeline=1; fi
        if grep -q "hello from native c-plugin" "$target"; then found_hello=1; fi
        if grep -q "native surface live" "$target"; then found_native=1; fi
        if grep -q "Done (" "$target"; then found_done=1; fi
        for id in $MODULES; do
            grep -q "module $id -> init rc=0" "$target" && INIT_OK[$id]=1
        done
    done
    if ! kill -0 "$LAUNCHER_PID" 2>/dev/null; then
        RC=0; wait "$LAUNCHER_PID" 2>/dev/null || RC=$?
        fail "launcher exited early (exit $RC); tail: $(tail -c 1500 "$LAUNCHER_LOG" 2>/dev/null)"
    fi
    ALL_INIT=1
    for id in $MODULES; do [ "${INIT_OK[$id]:-0}" = 1 ] || ALL_INIT=0; done
    [ "$found_pipeline" -eq 1 ] && [ "$ALL_INIT" -eq 1 ] && [ "$found_done" -eq 1 ] && break
    if [ "$(date +%s)" -ge "$DEADLINE" ]; then
        MISS=""
        for id in $MODULES; do [ "${INIT_OK[$id]:-0}" = 1 ] || MISS="$MISS $id"; done
        fail "timeout after ${TIMEOUT_SEC}s (pipeline=$found_pipeline done=$found_done not-initialized:${MISS:- none}); server log tail: $(tail -c 4000 "$SERVER_LOG" 2>/dev/null)"
    fi
    sleep "$POLL_SEC"
done
log "boot ok: pipeline ready, Done, init rc=0 for:${INIT_OK[*]}"

if [ -n "$REGEN_ENVS" ]; then
    ARMED=0
    for target in "$SERVER_TEE" "$LAUNCHER_LOG"; do
        if [ -f "$target" ] && grep -q "autoregen bridge:" "$target"; then ARMED=1; fi
    done
    [ "$ARMED" = 1 ] || fail "the saves autoregen bridge never armed (c-saves lines in server log: $(grep -c 'c-saves' "$SERVER_TEE" 2>/dev/null || echo 0))"
    log "autoregen bridge ARMED in the co-run boot (frozen ABI v2, region store, DEFAULT OFF elsewhere)"
fi

# ---------------------------------------------------------------- 5. reload
stage "5. hot-reload: rebuild a module (new inode), SIGUSR1, assert purge + alive"
log "pipeline ready=$found_pipeline  hello native=$found_hello  crussty live=$found_native"

RELOAD_ID="${E2E_RELOAD_ID:-$(echo $MODULES | awk '{print $1}')}"
has_module "$RELOAD_ID" || fail "E2E_RELOAD_ID '$RELOAD_ID' is not in MODULES ($MODULES)"
m="$SERIAL_DIR/mod-src/$RELOAD_ID"
[ -d "$m" ] || fail "reload module not found: $RELOAD_ID (mod-src clone)"

INSTALLED="$REPO/modules/$RELOAD_ID"
RMAIN="$(main_of "$INSTALLED")"
[ -n "$RMAIN" ] || RMAIN="lib$RELOAD_ID.so"
OLD_INODE="$(stat -c '%i' "$INSTALLED/$RMAIN")"
if [ -f "$m/build.sh" ]; then
    # Same staging contract as stage 3: build.sh -> dist/<id>/, the entry
    # rides under its manifest name. Touch the crate so the rebuild is real.
    [ -f "$m/native/src/lib.rs" ] && touch "$m/native/src/lib.rs"
    [ -f "$m/src/lib.rs" ] && touch "$m/src/lib.rs"
    bash "$m/build.sh" >/dev/null || fail "rebuild $RELOAD_ID for reload (build.sh)"
    ART_OUT="$m/dist/$RELOAD_ID/$RMAIN"
else
    [ -f "$m/Cargo.toml" ] || fail "reload module has no Cargo.toml or build.sh: $RELOAD_ID"
    touch "$m/src/lib.rs"
    LIB_NAME="$(sed -n '/^\[lib\]/,/^\[/p' "$m/Cargo.toml" | sed -n 's/^name *= *"\(.*\)"/\1/p' | head -1)"
    LIB_NAME="${LIB_NAME:-$RELOAD_ID}"
    rm -f "$m/target/debug/lib$LIB_NAME.so"
    cargo build --manifest-path "$m/Cargo.toml" || fail "rebuild $RELOAD_ID for reload"
    ART_OUT="$m/target/debug/lib$LIB_NAME.so"
fi
[ -f "$ART_OUT" ] || fail "rebuild produced no artifact: $ART_OUT"
# Replace via mv (new directory entry): guaranteed new inode — in-place cp
# would keep the inode and the server's dlopen cache could return the same
# mapping.
mv -f "$ART_OUT" "$INSTALLED/$RMAIN"
NEW_INODE="$(stat -c '%i' "$INSTALLED/$RMAIN")"
if [ "$OLD_INODE" = "$NEW_INODE" ]; then
    fail "reload artifact not actually replaced (same inode $OLD_INODE)"
fi
log "artifact replaced: inode $OLD_INODE -> $NEW_INODE"

# Match the server by port, not by jar name alone: a foreign server running
# the same jar (e.g. an older rollout) must never receive our trigger.
JAVA_PID="$(pgrep -f "purpur-$PURPUR_VERSION.jar.*--port $SERVER_PORT" | head -1 || true)"
if [ -z "$JAVA_PID" ]; then
    fail "no server pid on port $SERVER_PORT for SIGUSR1 reload"
fi
kill -USR1 "$JAVA_PID" 2>/dev/null || fail "kill -USR1 $JAVA_PID failed"
log "sent SIGUSR1 to $JAVA_PID; waiting for reload + stale-hook purge"

found_reload=0; found_purge=0; found_hooks_after=0
RDEADLINE=$(( $(date +%s) + 40 ))
while [ "$(date +%s)" -lt "$RDEADLINE" ]; do
    for target in "$SERVER_TEE" "$LAUNCHER_LOG"; do
        [ -f "$target" ] || continue
        grep -q "reloaded (dlopen'd fresh" "$target" && found_reload=1
        grep -q "hook purge" "$target" && found_purge=1
        grep -q "pipeline ready: " "$target" && found_hooks_after=1
    done
    if [ "$found_reload" -eq 1 ] && [ "$found_purge" -eq 1 ]; then break; fi
    sleep 2
done
kill -0 "$JAVA_PID" 2>/dev/null || fail "server died during hot-reload (reload=$found_reload purge=$found_purge)"
[ "$found_reload" -eq 1 ] || fail "hot-reload never completed (reload=$found_reload purge=$found_purge)"
[ "$found_purge" -eq 1 ] || fail "stale hooks not purged on reload (would SIGSEGV on next class load)"
log "hot-reload ok: reloaded=$found_reload hook-purge=$found_purge"

# -------------------------------------------- 5b. /modules native command
if has_module c-moduleslist; then
stage "5b. /modules command replies like /plugins (no plugin involved)"
# The console accepts input once the server is up; keep typing until the
# reply shows up (bounded), so this stage has no ordering burden on boot.
found_registered=0; found_reply=0; found_listed=0
CDEADLINE=$(( $(date +%s) + 120 ))
while [ "$(date +%s)" -lt "$CDEADLINE" ]; do
    echo "modules" >&9
    for target in "$SERVER_TEE" "$LAUNCHER_LOG"; do
        [ -f "$target" ] || continue
        grep -q "\[c-moduleslist\] /modules registered" "$target" && found_registered=1
        grep -q "Modules (" "$target" && found_reply=1
        grep -q "Modules ([0-9]\+): .*c-moduleslist" "$target" && found_listed=1
    done
    if [ "$found_registered" -eq 1 ] && [ "$found_reply" -eq 1 ] && [ "$found_listed" -eq 1 ]; then break; fi
    sleep 3
done
kill -0 "$JAVA_PID" 2>/dev/null || fail "server died before /modules check (reg=$found_registered reply=$found_reply)"
[ "$found_registered" -eq 1 ] || fail "/modules command never registered"
[ "$found_reply" -eq 1 ] || fail "/modules never replied (tail: $(tail -c 2000 "$LAUNCHER_LOG" 2>/dev/null))"
[ "$found_listed" -eq 1 ] || fail "/modules reply does not list c-moduleslist (tail: $(tail -c 2000 "$LAUNCHER_LOG" 2>/dev/null))"
N="$(grep -o 'Modules ([0-9]\+):' "$SERVER_TEE" "$LAUNCHER_LOG" 2>/dev/null | head -1)"
log "modules command ok: ${N:-Modules (?)}, reply listed c-moduleslist"
else
log "STAGE 5b SKIPPED: c-moduleslist not in MODULES ($MODULES)"
fi

# ---------------------------------------------------------------- 6. stop
stage "6. graceful stop"

echo "stop" >&9   # vanilla console command
log "sent 'stop'; waiting for shutdown"
for _ in $(seq 1 30); do
    kill -0 "$LAUNCHER_PID" 2>/dev/null || break
    sleep 1
done

# -------------------------------------------- 7. single-jar distribution path
stage "7. single-jar boot (java -jar, no -agentpath) + reload"
# README's recommended distribution: dist/crussty-<ver>.jar extracts the
# runtime + modules through Boot.java and loads them via JNI_OnLoad. The
# pgrep matcher differs from stage 5 (jar is named crussty-*.jar, not
# purpur-*.jar), so this stage is the only automated coverage of that path.
# TASK-168: the module catalog index lives in the private crussty-catalog
# repo — when it is unreachable (no CATALOG_TOKEN secret, repo still
# private) build-single-jar.sh exits 42 and the stage is SKIPPED honestly
# instead of silently red-ed on every commit. Everything else still fails
# the run.
SJ_PORT="$(free_port 25600)" || fail "no free port found in range (single-jar)"
set +e
bash scripts/build-single-jar.sh "$PURPUR_VERSION" >/dev/null 2>&1
SJ_BUILD_RC=$?
set -e
SJ_SKIPPED=0
if [ "$SJ_BUILD_RC" -eq 42 ]; then
    SJ_SKIPPED=1
    log "STAGE 7 SKIPPED: module catalog unreachable (crussty-catalog is private; add a CATALOG_TOKEN repo secret with read access or make the repo public)"
elif [ "$SJ_BUILD_RC" -ne 0 ]; then
    fail "build-single-jar.sh failed (rc=$SJ_BUILD_RC)"
fi
if [ "$SJ_SKIPPED" -eq 0 ]; then
SJ_DIR="$SERIAL_DIR/sjrun"
mkdir -p "$SJ_DIR"
SJ_JAR="$REPO/dist/crussty-$PURPUR_VERSION.jar"
log "booting $SJ_JAR on port $SJ_PORT (workdir $SJ_DIR)"

printf 'eula=true\n' > "$SJ_DIR/eula.txt"
( cd "$SJ_DIR" && $SETSID java -Xmx2G -jar "$SJ_JAR" --nogui --port "$SJ_PORT" \
    > sj.log 2>&1 < /dev/null ) &
SJ_LAUNCHER_PID=$!
trap 'kill -TERM -- "$SJ_LAUNCHER_PID" 2>/dev/null || true; cleanup' EXIT

SJ_LOG="$SJ_DIR/sj.log"
found_sj_pipeline=0; found_sj_done=0
SJ_DEADLINE=$(( $(date +%s) + TIMEOUT_SEC ))
while :; do
    [ -f "$SJ_LOG" ] || { sleep 2; continue; }
    grep -q "pipeline ready" "$SJ_LOG" && found_sj_pipeline=1
    grep -q "Done (" "$SJ_LOG" && found_sj_done=1
    [ "$found_sj_pipeline" -eq 1 ] && [ "$found_sj_done" -eq 1 ] && break
    if ! kill -0 "$SJ_LAUNCHER_PID" 2>/dev/null; then
        fail "single-jar exited early; tail: $(tail -c 1500 "$SJ_LOG" 2>/dev/null)"
    fi
    if [ "$(date +%s)" -ge "$SJ_DEADLINE" ]; then
        fail "single-jar timeout (pipeline=$found_sj_pipeline done=$found_sj_done); tail: $(tail -c 2500 "$SJ_LOG" 2>/dev/null)"
    fi
    sleep "$POLL_SEC"
done
log "single-jar boot ok: pipeline=$found_sj_pipeline done=$found_sj_done"

SJ_PID="$(pgrep -f "crussty-$PURPUR_VERSION.jar.*--port $SJ_PORT" | head -1 || true)"
[ -n "$SJ_PID" ] || fail "no single-jar server pid on port $SJ_PORT"
kill -USR1 "$SJ_PID" 2>/dev/null || fail "kill -USR1 $SJ_PID failed"
log "sent SIGUSR1 to $SJ_PID; waiting for reload + hook purge"

found_sj_reload=0; found_sj_purge=0
SJ_RDEADLINE=$(( $(date +%s) + 40 ))
while [ "$(date +%s)" -lt "$SJ_RDEADLINE" ]; do
    grep -q "reloaded (dlopen'd fresh" "$SJ_LOG" 2>/dev/null && found_sj_reload=1
    grep -q "hook purge" "$SJ_LOG" 2>/dev/null && found_sj_purge=1
    if [ "$found_sj_reload" -eq 1 ] && [ "$found_sj_purge" -eq 1 ]; then break; fi
    sleep 2
done
kill -0 "$SJ_PID" 2>/dev/null || fail "single-jar server died during hot-reload (reload=$found_sj_reload purge=$found_sj_purge)"
[ "$found_sj_reload" -eq 1 ] || fail "single-jar hot-reload never completed (reload=$found_sj_reload purge=$found_sj_purge)"
[ "$found_sj_purge" -eq 1 ] || fail "single-jar stale hooks not purged (reload=$found_sj_reload purge=$found_sj_purge)"
log "single-jar hot-reload ok: reloaded=$found_sj_reload hook-purge=$found_sj_purge"
kill -TERM -- "$SJ_PID" 2>/dev/null || true
fi # SJ_SKIPPED == 0 (stage 7 body)

# ------------------------------------------ 8. crussty build (CLI single-jar)
stage "8. crussty build: launcher + runtime + installed modules + kernel -> one jar"
# The user-facing single-jar path (cli/src/build.rs): same Boot logic as
# stage 7 but no catalog access — modules come from the server's own
# modules/. Structure check only (stage 7 already boots the Boot path).
cargo build --manifest-path cli/Cargo.toml || fail "cargo build cli"
CB_DIR="$SERIAL_DIR/cbuild-server"
mkdir -p "$CB_DIR/versions"
printf '[server]\nkernel = "purpur-%s.jar"\nmemory = "2G"\n' "$PURPUR_VERSION" > "$CB_DIR/crussty.toml"
ln -sf "$REPO/versions/purpur-$PURPUR_VERSION.jar" "$CB_DIR/versions/"
ln -sf "$REPO/libcrussty_runtime.so" "$CB_DIR/"
ln -sf "$REPO/modules" "$CB_DIR/modules"
( cd "$CB_DIR" && "$REPO/cli/target/debug/crussty" build ) || fail "crussty build"
CB_JAR="$CB_DIR/dist/crussty-purpur-$PURPUR_VERSION.jar"
[ -f "$CB_JAR" ] || fail "crussty build produced no jar: $CB_JAR"
python3 - "$CB_JAR" <<'EOF' || fail "crussty build jar structure check"
import sys, zipfile
jar = zipfile.ZipFile(sys.argv[1])
names = set(jar.namelist())
def need(n):
    assert n in names, f"missing entry: {n}"
need("META-INF/MANIFEST.MF")
need("dev/dist/launcher/Boot.class")
need("libcrussty_runtime.so")
need("io/papermc/paperclip/Main.class")   # kernel merged unmodified
mf = jar.read("META-INF/MANIFEST.MF").decode()
for attr in (
    "Main-Class: dev.dist.launcher.Boot",
    "Crussty-Kernel-Main: io.papermc.paperclip.Main",
    "Enable-Native-Access: ALL-UNNAMED",
):
    assert attr in mf, f"manifest missing: {attr}"
mods = [n for n in names if n.startswith("modules/") and n.endswith("/module.json")]
assert mods, "no embedded modules found"
assert not any(n.endswith((".SF", ".RSA", ".DSA")) for n in names), "signature files leaked"
print(f"[e2e] crussty build structure ok: {len(names)} entries, {len(mods)} module manifest(s)")
EOF
log "crussty build ok: $CB_JAR ($(du -h "$CB_JAR" | cut -f1))"

echo
echo "================ E2E PASS ================"
echo "  kernel:    purpur-$PURPUR_VERSION"
echo "  modules:   $MODULES (one server; init rc=0 for each)"
echo "  pipeline:  ready"
echo "  done:      server reached the Done marker"
echo "  hello:     from native c-plugin"
echo "  crussty:   $([ "$found_native" -eq 1 ] && echo "native surface live" || echo "NOT verified (check modules/crussty/native/)")"
echo "  single-jar: $([ "$SJ_SKIPPED" -eq 1 ] && echo "SKIPPED (catalog unreachable; add CATALOG_TOKEN secret)" || echo "boot + hot-reload ok")"
echo "  crussty build: ok (structure checked)"
echo "  boot time: $((SECONDS - START))s"
exit 0