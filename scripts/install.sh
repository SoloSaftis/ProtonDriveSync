#!/bin/sh
# Builds and installs Proton Drive Sync for the current user (in ~/.local),
# turns on the background sync and the tray icon at login. In the download
# from the Releases page the programs are built already: nothing is built
# then, and no build tools are needed (there it is also ./install.sh).
#
#   scripts/install.sh              build and install (or update)
#   scripts/install.sh --dry-run    only show what would be done
#   scripts/install.sh --uninstall  remove the program; your files, settings
#                                   and Proton login are kept (the events
#                                   helper, if installed, is signed out)
#   scripts/install.sh --restore    put back an older Python setup that this
#                                   script replaced (only if it kept a backup)
#
# The Dolphin emblem plugin (KDE only) is installed for you alone too, in
# ~/.local/lib/qt6/plugins: no password is needed. Dolphin finds it there
# from your next login on (a line in ~/.config/plasma-workspace/env tells it).
#
# The events helper (helper/, optional: it tells at once what changed on
# Proton Drive) is installed with the rest if helper/build.sh has built it.
set -eu

top="$(cd "$(dirname "$0")/.." && pwd)"
bin="$HOME/.local/bin"
share="${XDG_DATA_HOME:-$HOME/.local/share}"
config="${XDG_CONFIG_HOME:-$HOME/.config}"
state="${PROTON_SYNC_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/proton-drive-sync}"
backup="$share/proton-drive-sync/legacy-backup"
units="$config/systemd/user"
app_id=io.github.solosaftis.ProtonDriveSync
helper="$bin/proton-drive-events"
. "$top/plugin/dolphin/qt-paths.sh"
# where older versions asked to put the plugin (with sudo); still removed by --uninstall's advice
plugin_dir="${QT6_PLUGINS:-/usr/lib/qt6/plugins}/kf6/overlayicon"
# where it goes now: for this user, found through QT_PLUGIN_PATH
user_plugins="$HOME/.local/lib/qt6/plugins"
user_plugin="$user_plugins/kf6/overlayicon/protondrivesync.so"
# (read at login in the order of the names: last, so that it adds to what others set)
plasma_env="$config/plasma-workspace/env/zz-proton-drive-sync.sh"
plasma_env_old="$config/plasma-workspace/env/proton-drive-sync.sh"
# other add-ons' files that start Dolphin with QT_PLUGIN_PATH set to their
# own folder only, to which this folder was added (undone by --uninstall)
added_list="$share/proton-drive-sync/plugin-path-added"
overrides_backup="$share/proton-drive-sync/overrides-backup"

mode=install
case "${1:-}" in
    "") ;;
    --dry-run) mode=dry ;;
    --uninstall) mode=uninstall ;;
    --restore) mode=restore ;;
    -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "usage: $0 [--dry-run | --uninstall | --restore]" >&2; exit 2 ;;
esac

run() {
    if [ "$mode" = dry ]; then echo "  would run: $*"; else "$@"; fi
}

# Files that start Dolphin with QT_PLUGIN_PATH set (by another Dolphin
# add-on): a launcher in the applications folder, or a setting of the
# plasma-dolphin service. One path a line.
dolphin_overrides() {
    for f in "$share"/applications/*.desktop; do
        [ -f "$f" ] && grep -qE '^Exec=.*QT_PLUGIN_PATH=.*dolphin' "$f" && echo "$f"
    done
    for f in "$units/plasma-dolphin.service" "$units"/plasma-dolphin.service.d/*.conf; do
        [ -f "$f" ] && grep -qE '^Environment=.*QT_PLUGIN_PATH=' "$f" && echo "$f"
    done
    return 0
}

# Adds this app's plugin folder to the QT_PLUGIN_PATH that file $1 sets,
# keeping a copy of the file first. False if it is in there already.
add_plugin_path() {
    if grep -qE "QT_PLUGIN_PATH=[^ \"]*$user_plugins" "$1"; then
        return 1
    fi
    if [ "$mode" = dry ]; then
        echo "  would add $user_plugins to the QT_PLUGIN_PATH in $1"
        return 0
    fi
    mkdir -p "$overrides_backup"
    cp -p "$1" "$overrides_backup/$(basename "$1").$(date +%Y%m%d-%H%M%S)"
    case "$1" in
        *.desktop) sed -i "/^Exec=/s#QT_PLUGIN_PATH=\([^ \"]*\)#QT_PLUGIN_PATH=\1:$user_plugins#g" "$1" ;;
        *) sed -i "/^Environment=/s#QT_PLUGIN_PATH=\([^ \"]*\)#QT_PLUGIN_PATH=\1:$user_plugins#g" "$1" ;;
    esac
    mkdir -p "$(dirname "$added_list")"
    grep -qxF "$1" "$added_list" 2>/dev/null || echo "$1" >> "$added_list"
}

# Takes this app's plugin folder out of the files it was added to.
remove_plugin_path() {
    [ -f "$added_list" ] || return 0
    while IFS= read -r f; do
        [ -f "$f" ] && sed -i "s#:$user_plugins##g" "$f"
    done < "$added_list"
    rm -f "$added_list"
    command -v kbuildsycoca6 >/dev/null 2>&1 && kbuildsycoca6 >/dev/null 2>&1
    return 0
}

# A run in progress holds a lock on $state/lock; replacing the program under
# it would leave a half-finished download unverified.
if [ -e "$state/lock" ] && ! flock -n "$state/lock" true; then
    echo "A sync is running right now. Pause it (Pause sync in the window, or" >&2
    echo "  proton-drive-sync pause" >&2
    echo "in a terminal) or wait until it is done, then run this again. Nothing was changed." >&2
    [ "$mode" = dry ] || exit 1
fi

# Closes the window and tray icon of this user, and waits until they are gone
# (a new one started too early would only wake the old one and exit).
# By command line: a process name holds 15 characters, so "pkill -x" with the
# program's full name matches nothing, and the 15 it holds are the same for
# the window and for a running sync.
window='(^|/)proton-drive-sync-gui( |$)'
stop_window() {
    pkill -u "$(id -u)" -f "$window" 2>/dev/null || return 0
    n=0
    while pgrep -u "$(id -u)" -f "$window" >/dev/null 2>&1 && [ "$n" -lt 50 ]; do
        sleep 0.1
        n=$((n + 1))
    done
}

remove_program() {
    systemctl --user disable --now proton-drive-sync.timer 2>/dev/null || true
    systemctl --user disable --now proton-drive-sync-watch.service 2>/dev/null || true
    rm -f "$units/proton-drive-sync-watch.service"
    stop_window
    rm -f "$config/autostart/$app_id.desktop" "$bin/proton-drive-sync-gui" \
        "$share/applications/$app_id.desktop" \
        "$share/icons/hicolor/scalable/apps/$app_id.svg" \
        "$share"/icons/hicolor/*/apps/$app_id.png
}

if [ "$mode" = uninstall ]; then
    echo "Removing Proton Drive Sync"
    remove_program
    # The events helper has a sign-in of its own, which serves nothing else:
    # it is ended, so that no session of a removed program stays in your
    # Proton account. (Proton's own CLI and its login are not touched.)
    helper_note=""
    if [ -x "$helper" ]; then
        if "$helper" auth logout >/dev/null 2>&1; then
            helper_note="The events helper was signed out and removed."
        else
            helper_note="The events helper was removed. It could not be signed out: if it was signed in, end its session under Security in your Proton account settings."
        fi
        rm -f "$helper"
    fi
    rm -f "$units/proton-drive-sync.service" "$units/proton-drive-sync.timer" "$bin/proton-drive-sync" \
        "$share"/icons/hicolor/scalable/emblems/emblem-protonsync-*.svg
    rm -rf "$share/proton-drive-sync/icons"
    rm -f "$user_plugin" "$plasma_env" "$plasma_env_old"
    rmdir -p "$(dirname "$user_plugin")" 2>/dev/null || true
    remove_plugin_path
    systemctl --user daemon-reload 2>/dev/null || true
    echo "Done. Your synced folders, your settings ($config/proton-drive-sync)"
    echo "and your Proton login were left as they are."
    [ -z "$helper_note" ] || echo "$helper_note"
    if [ -f "$plugin_dir/protondrivesync.so" ]; then
        echo
        echo "An older version put the Dolphin plugin in a system folder. To remove it too (needs your password):"
        echo "  sudo rm $plugin_dir/protondrivesync.so"
    fi
    exit 0
fi

if [ "$mode" = restore ]; then
    [ -f "$backup/proton-drive-sync" ] || { echo "No backup in $backup; nothing to restore." >&2; exit 1; }
    remove_program
    install -m 755 "$backup/proton-drive-sync" "$bin/proton-drive-sync"
    for unit in proton-drive-sync.service proton-drive-sync.timer proton-drive-tray.service; do
        [ -f "$backup/$unit" ] && install -m 644 "$backup/$unit" "$units/$unit"
    done
    systemctl --user daemon-reload
    systemctl --user enable --now proton-drive-sync.timer
    [ -f "$backup/proton-drive-tray.service" ] && systemctl --user enable --now proton-drive-tray.service
    echo "The original Python setup is back."
    exit 0
fi

# What a program that is built already lacks to run here: a library that is
# not installed or is too old. Empty if it runs (or if that cannot be told).
lacks() {
    command -v ldd >/dev/null 2>&1 || return 0
    ldd -r "$1" 2>&1 | grep -E 'not found|undefined symbol' | sed 's/^[[:space:]]*//' | sort -u | head -4
}
# True if version $1 is at least version $2.
at_least() {
    [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1)" = "$2" ]
}

with_plugin=no
if [ -f "$top/PREBUILT" ]; then
    # --- the download with the programs built already: what they need to run
    built_for=$(sed -n 's/^arch=//p' "$top/PREBUILT")
    if [ "$(uname -m)" != "$built_for" ]; then
        echo "This download is for $built_for computers; this one is $(uname -m)." >&2
        echo "Build it from source instead: see \"Install\" in README.md. Nothing was changed." >&2
        exit 1
    fi
    problems=$(for program in proton-drive-sync proton-drive-sync-gui; do lacks "$top/target/release/$program"; done | sort -u)
    if [ -n "$problems" ]; then
        echo "This download does not run on this system:" >&2
        echo "$problems" | sed 's/^/  /' >&2
        echo "It needs GTK 4.14 and libadwaita 1.6 or newer (README.md, \"Install\", has the command" >&2
        echo "that installs them for your Linux). On an older system, build it from source there." >&2
        echo "Nothing was changed." >&2
        exit 1
    fi
    # The Dolphin plugin runs with the Qt it was built with, or a newer one.
    plugin_qt=$(sed -n 's/^qt=//p' "$top/PREBUILT")
    if [ -f "$top/target/plugin/protondrivesync.so" ] && [ -n "$QT6_PLUGINS" ] && [ -d "$QT6_PLUGINS/kf6" ]; then
        if [ -n "$QT6_VERSION" ] && [ -n "$plugin_qt" ] && at_least "$QT6_VERSION" "$plugin_qt" && [ -z "$(lacks "$top/target/plugin/protondrivesync.so")" ]; then
            with_plugin=yes
        else
            echo "Skipping the Dolphin emblem plugin: the one in this download was built for Qt $plugin_qt or newer"
            echo "  (here: Qt ${QT6_VERSION:-unknown}). Everything else works; for the emblems, build from source (README.md)."
        fi
    fi
else
    # --- what the build needs
    missing=""
    command -v cargo >/dev/null 2>&1 || missing="$missing Rust(cargo)"
    command -v cc >/dev/null 2>&1 || missing="$missing C-compiler"
    if command -v pkg-config >/dev/null 2>&1; then
        pkg-config --atleast-version=4.14 gtk4 2>/dev/null || missing="$missing GTK-4.14-dev"
        pkg-config --atleast-version=1.6 libadwaita-1 2>/dev/null || missing="$missing libadwaita-1.6-dev"
    else
        missing="$missing pkg-config"
    fi
    if [ -n "$missing" ]; then
        echo "Missing to build:$missing" >&2
        echo "See \"Install\" in README.md for the command for your Linux." >&2
        exit 1
    fi
    if [ -n "$QT6_MOC" ] && [ -d /usr/include/KF6/KIOCore ] && command -v g++ >/dev/null 2>&1; then
        with_plugin=yes
    fi

    echo "Building…"
    (cd /tmp && run cargo build --release --manifest-path "$top/Cargo.toml")
    if [ "$with_plugin" = yes ]; then
        run "$top/plugin/dolphin/build.sh"
    else
        echo "Skipping the Dolphin emblem plugin (needs Qt 6 and KDE Frameworks 6 development files; KDE only)."
    fi
fi

# an older Python setup of this project, if there is one, is kept for --restore
if [ ! -f "$backup/proton-drive-sync" ] && [ -f "$bin/proton-drive-sync" ] && head -c 2 "$bin/proton-drive-sync" | grep -q '#!'; then
    echo "Keeping a copy of the older Python setup in $backup"
    run mkdir -p "$backup"
    run cp -p "$bin/proton-drive-sync" "$backup/proton-drive-sync"
    for unit in proton-drive-sync.service proton-drive-sync.timer proton-drive-tray.service; do
        [ -f "$units/$unit" ] && run cp -p "$units/$unit" "$backup/$unit"
    done
    run systemctl --user disable --now proton-drive-tray.service 2>/dev/null || true
    run rm -f "$units/proton-drive-tray.service"
fi
run systemctl --user stop proton-drive-sync.timer 2>/dev/null || true

echo "Installing to $bin"
run mkdir -p "$bin" "$share/applications" "$share/icons/hicolor/scalable/emblems" "$share/icons/hicolor/scalable/apps" "$share/proton-drive-sync/icons"
# install(1) writes a new file, so a program that is running is not disturbed
run install -m 755 "$top/target/release/proton-drive-sync" "$bin/proton-drive-sync"
run install -m 755 "$top/target/release/proton-drive-sync-gui" "$bin/proton-drive-sync-gui"
run install -m 644 "$top/data/applications/$app_id.desktop" "$share/applications/"
for icon in "$top"/data/icons/*.svg; do run install -m 644 "$icon" "$share/icons/hicolor/scalable/emblems/"; done
run install -m 644 "$top/data/icons/apps/$app_id.svg" "$share/icons/hicolor/scalable/apps/"
for size in 16 22 24 32 48 64 128 256; do
    run install -D -m 644 "$top/data/icons/apps/$size/$app_id.png" "$share/icons/hicolor/${size}x$size/apps/$app_id.png"
done
for icon in "$top"/data/icons/*.png; do run install -m 644 "$icon" "$share/proton-drive-sync/icons/"; done
# the events helper, if it was built (helper/build.sh); its sign-in is kept
with_helper=no
if [ -x "$top/target/helper/proton-drive-events" ]; then
    with_helper=yes
    run install -m 755 "$top/target/helper/proton-drive-events" "$helper"
fi
# the Dolphin emblem plugin, for this user (no password): Plasma reads the
# line in plasma-workspace/env at login, so Dolphin looks in this folder too
plugin_changed=no
if [ "$with_plugin" = yes ]; then
    cmp -s "$top/target/plugin/protondrivesync.so" "$user_plugin" 2>/dev/null || plugin_changed=yes
    run install -D -m 755 "$top/target/plugin/protondrivesync.so" "$user_plugin"
    if [ "$mode" = dry ]; then
        echo "  would write: $plasma_env"
    else
        mkdir -p "$(dirname "$plasma_env")"
        rm -f "$plasma_env_old"
        cat > "$plasma_env" <<'ENV'
# Written by the Proton Drive Sync installer, removed by its --uninstall.
# Lets Dolphin find the sync emblem plugin in ~/.local/lib/qt6/plugins.
case ":${QT_PLUGIN_PATH:-}:" in
    *":$HOME/.local/lib/qt6/plugins:"*) ;;
    *) export QT_PLUGIN_PATH="$HOME/.local/lib/qt6/plugins${QT_PLUGIN_PATH:+:$QT_PLUGIN_PATH}" ;;
esac
ENV
    fi
    # Another Dolphin add-on may start Dolphin with QT_PLUGIN_PATH set to its
    # own folder only, which would hide this plugin: this folder is added.
    overrides_changed=""
    # (read line by line in this shell: a name may have spaces)
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        if add_plugin_path "$f"; then
            overrides_changed="$overrides_changed
    $f"
        fi
    done <<EOF
$(dolphin_overrides)
EOF
    if [ -n "$overrides_changed" ] && [ "$mode" != dry ]; then
        systemctl --user daemon-reload 2>/dev/null || true
        if command -v kbuildsycoca6 >/dev/null 2>&1; then kbuildsycoca6 >/dev/null 2>&1 || true; fi
    fi
fi
run gtk4-update-icon-cache -q -t -f "$share/icons/hicolor" 2>/dev/null || true
# a running Plasma panel and menu only see icons in folders that existed when they started
run gdbus emit --session --object-path /KIconLoader --signal org.kde.KIconLoader.iconChanged 0 >/dev/null 2>&1 || true

echo "Turning on the background sync, the watcher and the tray icon at login"
run "$bin/proton-drive-sync" timer on
run "$bin/proton-drive-sync" autostart on
if [ "$mode" != dry ]; then
    stop_window
    (setsid "$bin/proton-drive-sync-gui" >/dev/null 2>&1 &)
fi

echo
if [ "$mode" = dry ]; then
    echo "Dry run: nothing was changed."
else
    echo "Done. Proton Drive Sync is open; later, start it from the application menu or the tray icon."
fi
case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "Note: $bin is not in your PATH, so type $bin/proton-drive-sync to use the command." ;;
esac
command -v proton-drive >/dev/null 2>&1 || [ -x "$bin/proton-drive" ] ||
    echo "Note: Proton's proton-drive CLI was not found. Install it first (see README.md); the app asks for it too."
[ -f "$backup/proton-drive-sync" ] && echo "To go back to the older Python setup: $0 --restore"
if [ "$with_helper" = yes ]; then
    if [ "$mode" != dry ] && ! "$bin/proton-drive-sync" events status 2>/dev/null | grep -q 'signed in; Proton Drive answers it'; then
        echo
        echo "The events helper is installed. To have changes on Proton Drive synced at once, turn it on and sign it in"
        echo "(a sign-in of its own; it is a third-party program, not officially supported by Proton):"
        echo "  proton-drive-sync events on"
        echo "  proton-drive-sync events sign-in"
    fi
elif [ ! -x "$helper" ]; then
    echo "Note: changes on Proton Drive are found by the regular sync. To have them synced at once, build the"
    echo "  events helper (helper/build.sh, see \"Changes at once\" in README.md) and run this again."
    [ ! -f "$top/PREBUILT" ] || echo "  (The helper is not in the download: it is built from Proton's source on your computer.)"
fi
if [ -n "${overrides_changed:-}" ]; then
    echo
    if [ "$mode" = dry ]; then
        echo "Another Dolphin add-on sets Dolphin's plugin folder; the sync plugin's folder would be added in:$overrides_changed"
    else
        echo "Another Dolphin add-on sets Dolphin's plugin folder; the sync plugin's folder was added in:$overrides_changed"
        echo "  (copies of these files as they were: $overrides_backup; --uninstall takes it out again)"
        echo "  Close all Dolphin windows and open Dolphin again."
    fi
fi
if [ "$with_plugin" = yes ] && [ "$plugin_changed" = yes ] && [ "$mode" = dry ]; then
    echo
    echo "The sync emblems in Dolphin (the green checks) would be installed, without a password."
    echo "  They would appear after you log out and in again."
elif [ "$with_plugin" = yes ] && [ "$plugin_changed" = yes ]; then
    echo
    case ":${QT_PLUGIN_PATH:-}:" in
        *":$user_plugins:"*)
            echo "The sync emblems in Dolphin are updated: close all Dolphin windows and open Dolphin again." ;;
        *)
            echo "The sync emblems in Dolphin (the green checks) are installed. They appear after you log out"
            echo "  and in again: Dolphin finds the plugin from your next login on." ;;
    esac
fi
