#!/bin/sh
# Builds the Dolphin overlay plugin: a thin C++ shell around the Rust crate
# pds-overlay. Output: target/plugin/protondrivesync.so
# Needs: cargo, g++, Qt 6 and KDE Frameworks 6 (KIO) development files.
set -e
here="$(cd "$(dirname "$0")" && pwd)"
top="$(cd "$here/../.." && pwd)"
out="$top/target/plugin"
. "$here/qt-paths.sh"
if [ -z "$QT6_MOC" ] || [ ! -d /usr/include/KF6/KIOCore ]; then
    echo "Qt 6 and KDE Frameworks 6 (KIO) development files were not found; see README.md." >&2
    exit 1
fi
mkdir -p "$out"

# from /tmp, so a .cargo/config.toml in a parent folder does not apply
(cd /tmp && cargo build --release --manifest-path "$top/Cargo.toml" -p pds-overlay)

"$QT6_MOC" -I/usr/include/KF6/KIOCore $(pkg-config --cflags-only-I Qt6Core) \
    "$here/protondrivesync.cpp" -o "$out/protondrivesync.moc"
# shellcheck disable=SC2046
g++ -shared -fPIC -O2 -std=c++17 -DQT_PLUGIN -DQT_NO_DEBUG "$here/protondrivesync.cpp" -o "$out/protondrivesync.so" \
    -I"$out" -I"$here" -I/usr/include/KF6/KIOCore -I/usr/include/KF6/KIO \
    $(pkg-config --cflags --libs Qt6Core) -lKF6KIOCore \
    "$top/target/release/libpds_overlay.a" -Wl,--gc-sections -Wl,--exclude-libs,ALL -Wl,--no-undefined
echo "built $out/protondrivesync.so"
