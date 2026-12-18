#!/bin/sh
# Makes the pictures in assets/screenshots/ from made-up demo data, never from
# your own files or account: a pretend Drive (scripts/demo/fake-proton-drive.py,
# signed in as you@example.com) in /tmp/pds-demo, synced three times by the
# real engine so the Activity page has something to show: files fetched and
# sent, a rename and a move.
#
#   scripts/screenshots.sh        needs a release build, gtk4-broadwayd and Pillow (python3-pil)
set -eu

top="$(cd "$(dirname "$0")/.." && pwd)"
demo=/tmp/pds-demo
out="$top/assets/screenshots"
display=:9
for program in "$top/target/release/proton-drive-sync" "$top/target/release/proton-drive-sync-gui"; do
    [ -x "$program" ] || { echo "Build first: cargo build --release" >&2; exit 1; }
done
command -v gtk4-broadwayd >/dev/null || { echo "Needs gtk4-broadwayd (part of GTK 4)" >&2; exit 1; }

rm -rf "$demo"
mkdir -p "$demo/remote/my-files" "$demo/remote/trash" "$demo/home/ProtonDrive" "$demo/state" "$demo/run" "$out"
chmod 700 "$demo/run"
cat > "$demo/proton-drive" <<EOF
#!/bin/sh
DEMO_REMOTE="$demo/remote" exec python3 -I "$top/scripts/demo/fake-proton-drive.py" "\$@"
EOF
chmod 755 "$demo/proton-drive"
cat > "$demo/config.json" <<EOF
{"cli_path": "$demo/proton-drive", "notifications": false, "storage_plan_gb": 200,
 "pairs": [{"id": "default", "enabled": true, "local": "$demo/home/ProtonDrive", "remote": "/my-files"}]}
EOF

# made-up files (sparse, so they take no space)
file() { mkdir -p "$(dirname "$1")"; truncate -s "$2" "$1"; }
r="$demo/remote/my-files"
file "$r/Documents/Budget 2026.ods" 48K
file "$r/Documents/Lease agreement.pdf" 1200K
file "$r/Documents/Notes/Ideas.md" 3K
file "$r/Documents/Notes/Reading list.md" 2K
file "$r/Pictures/Holiday 2026/Beach.jpg" 4300K
file "$r/Pictures/Holiday 2026/Sunset.jpg" 3900K
file "$r/Pictures/Holiday 2026/Harbour.jpg" 5100K
file "$r/Projects/Website/index.html" 9K
file "$r/Projects/Website/style.css" 4K
file "$r/Music/Demo track.flac" 31M
file "$r/Taxes 2025.pdf" 640K
file "$r/Inbox/Scan.pdf" 310K
# drawn pictures for the Photos page, two albums, and made-up sharing
DEMO_REMOTE="$demo/remote" python3 -I "$top/scripts/demo/make-demo-photos.py"
l="$demo/home/ProtonDrive"
file "$l/Recipes/Pancakes.md" 2K
file "$l/Recipes/Lasagne.md" 3K

sync() {
    env HOME="$demo/home" XDG_CONFIG_HOME="$demo/home/.config" XDG_DATA_HOME="$demo/home/.local/share" \
        XDG_RUNTIME_DIR="$demo/run" DBUS_SESSION_BUS_ADDRESS=disabled: \
        PROTON_SYNC_CONFIG="$demo/config.json" PROTON_SYNC_STATE="$demo/state" \
        "$top/target/release/proton-drive-sync" sync --force >> "$demo/sync.log" 2>&1
}
sync
sleep 1.2
# what you change on this computer goes up in the next run
file "$l/Projects/Garden plan.odt" 86K
file "$l/Documents/Notes/Shopping.md" 1K
file "$l/Pictures/Holiday 2026/Picnic.jpg" 4700K
sleep 1.2
sync
# a rename and a move made on this computer follow on Drive in the run after that
mv "$l/Documents/Notes/Ideas.md" "$l/Documents/Notes/Plans.md"
mv "$l/Inbox/Scan.pdf" "$l/Documents/Scan.pdf"
sleep 1.2
sync
grep -q '^synced' "$demo/state/status" || { echo "The demo sync did not finish; see $demo/sync.log" >&2; exit 1; }

started_broadway=""
if ! pgrep -f "gtk4-broadwayd $display" >/dev/null; then
    gtk4-broadwayd "$display" >/dev/null 2>&1 &
    started_broadway=$!
    sleep 1
fi
today=$(date +%F)
for page in sync:activity files:my-files account:account about:about photos:photos "photos:$today:photos-day" "share:/my-files/Pictures/Holiday 2026:share"; do
    env HOME="$demo/home" XDG_CONFIG_HOME="$demo/home/.config" XDG_DATA_HOME="$demo/home/.local/share" \
        XDG_CACHE_HOME="$demo/home/.cache" GDK_BACKEND=broadway BROADWAY_DISPLAY="$display" \
        PROTON_SYNC_CONFIG="$demo/config.json" PROTON_SYNC_STATE="$demo/state" \
        "$top/target/release/proton-drive-sync-gui" --no-tray --page "${page%:*}" \
        --screenshot "$out/${page##*:}.png" --screenshot-delay 8
    echo "saved $out/${page##*:}.png"
done
[ -z "$started_broadway" ] || kill "$started_broadway"
