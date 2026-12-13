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
#   5. deletes, renames and moves files and folders on Drive and here, and
#      runs with --full: what was deleted on Drive is in the trash (the one of
#      the round's own folder, never yours), every rename and move is repeated
#      on the other side, and nothing is sent or fetched again
#   6. deletes more on Drive than is removed without asking: everything stays
#      until it is answered with "changes remove" and "changes keep"
#   7. runs once more, slowly, with nothing to do: the run is "syncing", and
#      the folder's entry in the file manager's Places keeps the green check
# After the steps the Places entry (a made-up one in the round's own home
# folder, never yours) must show what "proton-drive-sync status" says.
set -eu

top="$(cd "$(dirname "$0")/.." && pwd)"
rounds="${1:-10}"
bin="$top/target/release/proton-drive-sync"
fake="$top/crates/pds-core/tests/fake_proton_drive.py"
[ -x "$bin" ] || { echo "Build first: cargo build --release" >&2; exit 1; }

real_trash="${XDG_DATA_HOME:-$HOME/.local/share}/Trash"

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
    # the file manager's Places with an entry for the synced folder, and the pictures it can show
    places="$w/home/.local/share/user-places.xbel"
    mkdir -p "$w/home/.local/share/proton-drive-sync/icons"
    for state in synced syncing failed paused; do : > "$w/home/.local/share/proton-drive-sync/icons/$state.png"; done
    cat > "$places" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<xbel xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks">
 <bookmark href="file://$w/other">
  <title>Other</title>
  <info><metadata owner="http://freedesktop.org"><bookmark:icon name="folder"/></metadata></info>
 </bookmark>
 <bookmark href="file://$w/local">
  <title>Proton Drive</title>
  <info><metadata owner="http://freedesktop.org"><bookmark:icon name="folder"/></metadata></info>
 </bookmark>
</xbel>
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
    program() {
        env HOME="$w/home" XDG_RUNTIME_DIR="$w/run" DBUS_SESSION_BUS_ADDRESS=disabled: \
            XDG_CONFIG_HOME="$w/home/.config" XDG_DATA_HOME="$w/home/.local/share" \
            PROTON_SYNC_CONFIG="$w/config.json" PROTON_SYNC_STATE="$w/state" \
            "$bin" "$@"
    }
    run_sync() { program sync --force "$@" >> "$w/sync.log" 2>&1; }
    calls() { grep -c "^filesystem $1" "$w/ctl/calls" || true; }
    same_on_both_sides() {
        diff -r -x .directory "$w/remote/my-files" "$w/local" > "$w/diff.txt" 2>&1 || fail "$1: Drive and local differ ($(wc -l < "$w/diff.txt") lines, see $w/diff.txt)"
    }
    trash="$w/home/.local/share/Trash"
    status() { cat "$w/state/status" 2>/dev/null || echo none; }
    # what the Places entry of the synced folder shows: synced, syncing, failed or paused
    places_icon() { grep -A 3 "href=\"file://$w/local\"" "$places" | sed -n 's|.*<bookmark:icon name="[^"]*/\([a-z]*\)\.png"/>.*|\1|p'; }
    places_shows() {
        [ "$(places_icon)" = "$2" ] || fail "$1: the Places entry shows '$(places_icon)', expected $2"
        grep -q '<bookmark:icon name="folder"/>' "$places" || fail "$1: another Places entry was changed"
    }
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
    places_shows "run 1" syncing
    rm -f "$w/ctl/slow"

    # 2. one download and one upload fail
    echo "Drive0$((i % 10))" > "$w/ctl/fail-download"
    echo "Mine$((i % 4))" > "$w/ctl/fail-upload"
    run_sync || true
    [ "$(status)" = failed ] || fail "run 2: status $(status), expected failed"
    [ -f "$w/state/round.json" ] || fail "run 2: the unfinished round was not kept"
    places_shows "run 2" failed

    # 3. clean run
    : > "$w/ctl/fail-download"
    : > "$w/ctl/fail-upload"
    run_sync || fail "run 3 exited with an error"
    [ "$(status)" = synced ] || fail "run 3: status $(status), expected synced"
    [ ! -f "$w/state/round.json" ] || fail "run 3: round.json left behind"
    [ -s "$w/state/synced-until" ] || fail "run 3: synced-until missing"
    places_shows "run 3" synced
    same_on_both_sides "run 3"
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

    # 5. deletions, renames and moves, on Drive and here
    sleep 1.1
    r="$w/remote/my-files"
    l="$w/local"
    rm "$r/Drive00/file0.bin"                                             # deleted for good on Drive
    "$w/proton-drive" filesystem trash /my-files/Drive01/file0.bin > /dev/null   # moved to Drive's trash
    mv "$r/Drive02/file0.bin" "$r/Drive02/renamed-on-drive.bin"           # renamed on Drive
    mkdir "$r/Moved" && mv "$r/Drive04/file0.bin" "$r/Moved/file0.bin"    # moved on Drive, into a new folder
    mv "$r/Drive05" "$r/Drive05-renamed"                                  # a folder renamed on Drive
    mv "$l/Mine0/file0.bin" "$l/Mine0/renamed-here.bin"                   # renamed here
    mkdir "$l/Mine2/deeper" && mv "$l/Mine2/file1.bin" "$l/Mine2/deeper/file1.bin"   # moved here, into a new folder
    mv "$l/Mine3" "$l/Mine3-renamed"                                      # a folder renamed here
    kept=$(find "$l" -type f | wc -l)
    up=$(calls upload)
    down=$(calls download)
    run_sync --full || fail "run 5 exited with an error"
    [ "$(status)" = synced ] || fail "run 5: status $(status), expected synced"
    [ ! -e "$l/Drive00/file0.bin" ] && [ ! -e "$l/Drive01/file0.bin" ] || fail "run 5: a file deleted on Drive is still here"
    [ "$(find "$trash/files" -type f 2>/dev/null | wc -l)" -eq 2 ] || fail "run 5: expected the 2 deleted files in the trash"
    [ "$(find "$l" -type f | wc -l)" -eq $((kept - 2)) ] || fail "run 5: $(find "$l" -type f | wc -l) files here, expected $((kept - 2))"
    [ -f "$l/Drive02/renamed-on-drive.bin" ] && [ ! -e "$l/Drive02/file0.bin" ] || fail "run 5: a rename on Drive was not repeated here"
    [ -f "$l/Moved/file0.bin" ] && [ ! -e "$l/Drive04/file0.bin" ] || fail "run 5: a move on Drive was not repeated here"
    [ -d "$l/Drive05-renamed" ] && [ ! -e "$l/Drive05" ] || fail "run 5: a folder renamed on Drive was not renamed here"
    [ -f "$r/Mine0/renamed-here.bin" ] && [ ! -e "$r/Mine0/file0.bin" ] || fail "run 5: a rename here was not repeated on Drive"
    [ -f "$r/Mine2/deeper/file1.bin" ] && [ ! -e "$r/Mine2/file1.bin" ] || fail "run 5: a move here was not repeated on Drive"
    [ -d "$r/Mine3-renamed" ] && [ ! -e "$r/Mine3" ] || fail "run 5: a folder renamed here was not renamed on Drive"
    [ "$(calls upload)" -eq "$up" ] || fail "run 5: $(( $(calls upload) - up )) uploads, expected none"
    [ "$(calls download)" -eq "$down" ] || fail "run 5: $(( $(calls download) - down )) downloads, expected none"
    same_on_both_sides "run 5"
    program changes | grep -q '^Nothing waits' || fail "run 5: something waits for a decision"

    # 6. more deleted on Drive than is removed without asking
    sleep 1.1
    python3 -I - "$w/config.json" <<'EOF'
import json, sys
config = json.load(open(sys.argv[1]))
config["removal_limit"] = 1
json.dump(config, open(sys.argv[1], "w"))
EOF
    rm "$r/Drive06/file0.bin" "$r/Drive07/file0.bin" "$r/Drive08/file0.bin"
    up=$(calls upload)
    run_sync || fail "run 6 exited with an error"
    for d in Drive06 Drive07 Drive08; do
        [ -f "$l/$d/file0.bin" ] && [ ! -e "$r/$d/file0.bin" ] || fail "run 6: $d/file0.bin was removed or sent again without being asked"
    done
    [ "$(calls upload)" -eq "$up" ] || fail "run 6: something was uploaded"
    [ "$(wc -l < "$w/state/held-paths")" -eq 3 ] || fail "run 6: expected 3 files to wait for a decision"
    program status | grep -q 'Your decision is needed' || fail "run 6: the status does not ask for a decision"
    places_shows "run 6" paused
    program changes remove Drive06/file0.bin > /dev/null || fail "run 6: changes remove failed"
    program changes keep "$l/Drive07/file0.bin" > /dev/null || fail "run 6: changes keep failed"
    run_sync || fail "run 6 (answers) exited with an error"
    [ ! -e "$l/Drive06/file0.bin" ] && [ "$(find "$trash/files" -type f | wc -l)" -eq 3 ] || fail "run 6: the file to remove is not in the trash"
    cmp -s "$l/Drive07/file0.bin" "$r/Drive07/file0.bin" || fail "run 6: the file to keep is not on Drive again"
    [ -f "$l/Drive08/file0.bin" ] && [ ! -e "$r/Drive08/file0.bin" ] || fail "run 6: the file without an answer did not stay as it was"
    [ "$(wc -l < "$w/state/held-paths")" -eq 1 ] || fail "run 6: expected 1 file to wait still"
    program changes keep > /dev/null || fail "run 6: changes keep (all) failed"
    run_sync || fail "run 6 (last answer) exited with an error"
    [ "$(status)" = synced ] || fail "run 6: status $(status), expected synced"
    [ ! -e "$w/state/held-paths" ] || fail "run 6: something still waits"
    same_on_both_sides "run 6"
    program status | grep -q 'Everything is synced' || fail "run 6: the status is not synced"
    places_shows "run 6 (last answer)" synced

    # 7. a run with nothing to do: "syncing" for the run, the green check for the folder
    echo 0.25 > "$w/ctl/slow"
    run_sync --full &
    pid=$!
    seen=0
    while kill -0 "$pid" 2>/dev/null; do
        shown="$(places_icon)"
        if [ "$(status)" = syncing ] && kill -0 "$pid" 2>/dev/null; then
            seen=$((seen + 1))
            [ "$shown" = synced ] || fail "run 7: the Places entry shows '$shown' during the run, expected synced"
        fi
        sleep 0.2
    done
    wait "$pid" || fail "run 7 exited with an error"
    rm -f "$w/ctl/slow"
    [ "$seen" -gt 0 ] || fail "run 7: the run was never seen as syncing"
    [ "$(status)" = synced ] || fail "run 7: status $(status), expected synced"
    places_shows "run 7" synced
    # (never the trash of the person who runs this)
    ! grep -rqs "$w/" "$real_trash/info" || fail "a file of this round is in your own trash"

    if [ "$failures" -eq 0 ] && [ -z "${KEEP:-}" ]; then rm -rf "$w"; fi
    i=$((i + 1))
done

if [ "$failures" -eq 0 ]; then
    echo "All $rounds rounds passed."
else
    echo "$failures check(s) failed; the folders of failed rounds are kept in /tmp."
    exit 1
fi
