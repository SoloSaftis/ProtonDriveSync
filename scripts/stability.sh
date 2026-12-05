#!/bin/sh
# Stability check: full sync rounds of the built `proton-drive-sync` against
# the stand-in CLI (crates/pds-core/tests/fake_proton_drive.py), never against
# the real Proton Drive, the real settings or the systemd service.
#
#   scripts/stability.sh [rounds]     default 10 (KEEP=1 keeps the folders)
#
# Each round builds a new Drive and local folder in /tmp and then:
#   1. starts a sync and breaks it off (SIGTERM, or SIGKILL as in a crash)
#   2. runs with one download and one upload failing
#   3. runs cleanly: the folder must turn "synced", the unfinished-round file
#      must be gone, both sides must hold the same files, and what came from
#      Drive is not sent back (except the two items that broke off half-way,
#      whose earlier part the CLI skips as identical)
#   4. changes a few local files and runs again: only those go up
set -eu

top="$(cd "$(dirname "$0")/.." && pwd)"
rounds="${1:-10}"
bin="$top/target/release/proton-drive-sync"
fake="$top/crates/pds-core/tests/fake_proton_drive.py"
[ -x "$bin" ] || { echo "Build first: cargo build --release" >&2; exit 1; }

failures=0
fail() {
    echo "  FAILED: $*"
    failures=$((failures + 1))
}

i=1
while [ "$i" -le "$rounds" ]; do
    w="$(mktemp -d /tmp/pds-stability.XXXXXX)"
    mkdir -p "$w/remote/my-files" "$w/ctl" "$w/state" "$w/local" "$w/home" "$w/run"
    chmod 700 "$w/run"
    cat > "$w/proton-drive" <<EOF
#!/bin/sh
FAKE_REMOTE="$w/remote" FAKE_CTL="$w/ctl" exec python3 -I "$fake" "\$@"
EOF
    chmod 755 "$w/proton-drive"
    cat > "$w/config.json" <<EOF
{"cli_path": "$w/proton-drive", "notifications": false,
 "pairs": [{"id": "default", "enabled": true, "local": "$w/local", "remote": "/my-files"}]}
EOF
    # a Drive with 12 folders, a local folder with 4 of its own and one in common
    python3 -I - "$w" "$i" <<'EOF'
import os, random, sys
w, seed = sys.argv[1], int(sys.argv[2])
rnd = random.Random(seed)
def put(path, n):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(rnd.randbytes(n))
for d in range(12):
    for f in range(rnd.randint(5, 30)):
        sub = f"sub{f % 3}/" if f % 2 else ""
        put(f"{w}/remote/my-files/Drive{d:02}/{sub}file{f}.bin", rnd.randint(0, 40000))
for d in range(4):
    for f in range(rnd.randint(5, 20)):
        put(f"{w}/local/Mine{d}/file{f}.bin", rnd.randint(0, 40000))
put(f"{w}/remote/my-files/Both/from-drive.bin", 1000)
put(f"{w}/local/Both/from-here.bin", 1000)
EOF
    run_sync() {
        env HOME="$w/home" XDG_RUNTIME_DIR="$w/run" DBUS_SESSION_BUS_ADDRESS=disabled: \
            XDG_CONFIG_HOME="$w/home/.config" XDG_DATA_HOME="$w/home/.local/share" \
            PROTON_SYNC_CONFIG="$w/config.json" PROTON_SYNC_STATE="$w/state" \
            "$bin" sync --force >> "$w/sync.log" 2>&1
    }
    status() { cat "$w/state/status" 2>/dev/null || echo none; }
    echo "Round $i ($w)"

    # 1. broken off
    echo 0.25 > "$w/ctl/slow"
    run_sync &
    pid=$!
    sleep "$(python3 -I -c "import random; print(round(random.Random($i).uniform(1, 4), 2))")"
    if [ $((i % 2)) -eq 0 ]; then sig=KILL; else sig=TERM; fi
    pkill -"$sig" -P "$pid" 2>/dev/null || true   # the env wrapper's child
    kill -"$sig" "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    # after a SIGKILL the CLI it had started may still be finishing
    while pgrep -f "$w/" >/dev/null 2>&1; do sleep 0.1; done
    [ "$(status)" != synced ] || fail "a broken-off run must not be synced"
    rm -f "$w/ctl/slow"

    # 2. one download and one upload fail
    echo "Drive0$((i % 10))" > "$w/ctl/fail-download"
    echo "Mine$((i % 4))" > "$w/ctl/fail-upload"
    run_sync || true
    [ "$(status)" = failed ] || fail "run 2: status $(status), expected failed"
    [ -f "$w/state/round.json" ] || fail "run 2: the unfinished round was not kept"

    # 3. clean run
    : > "$w/ctl/fail-download"
    : > "$w/ctl/fail-upload"
    run_sync || fail "run 3 exited with an error"
    [ "$(status)" = synced ] || fail "run 3: status $(status), expected synced"
    [ ! -f "$w/state/round.json" ] || fail "run 3: round.json left behind"
    [ -s "$w/state/synced-until" ] || fail "run 3: synced-until missing"
    diff -r -x .directory "$w/remote/my-files" "$w/local" > "$w/diff.txt" 2>&1 || fail "run 3: Drive and local differ ($(wc -l < "$w/diff.txt") lines, see $w/diff.txt)"
    sent_back=$(grep '^filesystem upload' "$w/ctl/calls" | grep -o '/Drive[0-9]* ' | sort -u | wc -l)
    [ "$sent_back" -le 2 ] || fail "run 3: $sent_back Drive folders were uploaded back"

    # 4. a few local changes
    sleep 1.1
    before=$(grep -c '^filesystem upload' "$w/ctl/calls")
    echo "changed in round $i" > "$w/local/Mine1/file0.bin"
    echo "new in round $i" > "$w/local/Drive03/new.txt"
    run_sync || fail "run 4 exited with an error"
    after=$(grep -c '^filesystem upload' "$w/ctl/calls")
    [ "$(status)" = synced ] || fail "run 4: status $(status), expected synced"
    [ $((after - before)) -eq 2 ] || fail "run 4: $((after - before)) uploads, expected 2"
    cmp -s "$w/local/Mine1/file0.bin" "$w/remote/my-files/Mine1/file0.bin" || fail "run 4: changed file not on Drive"
    cmp -s "$w/local/Drive03/new.txt" "$w/remote/my-files/Drive03/new.txt" || fail "run 4: new file not on Drive"

    if [ "$failures" -eq 0 ] && [ -z "${KEEP:-}" ]; then rm -rf "$w"; fi
    i=$((i + 1))
done

if [ "$failures" -eq 0 ]; then
    echo "All $rounds rounds passed."
else
    echo "$failures check(s) failed; the folders of failed rounds are kept in /tmp."
    exit 1
fi
