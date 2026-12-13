#!/bin/sh
# Makes the download for the Releases page: the programs built already, with
# the installer, so that nobody needs build tools to install the app.
#
#   scripts/make-release.sh         writes, in target/dist/:
#       proton-drive-sync-linux-ARCH.tar.gz
#       proton-drive-sync-linux-ARCH.tar.gz.sha256
#
# The file's name has no version in it, so that the address of the newest
# one stays the same (…/releases/latest/download/…); it unpacks into the
# folder "proton-drive-sync", and the file PREBUILT there has the version.
#
# In the download, ./install.sh installs for the current user like
# scripts/install.sh does after a build (it is that script: the file PREBUILT
# beside it tells it not to build).
#
# What is in it: the two programs, the Dolphin plugin (if it can be built
# here), data/, helper/ (the build script of the optional events helper, not
# the helper itself), the installer and the documents. Never Proton's CLI.
#
# The programs are built in a folder of their own (target/dist/build), with
# the paths of this computer taken out of them: a build keeps the full path
# of every source file otherwise, and with it the name of whoever built it.
# The script stops if such a path is still found.
set -eu

top="$(cd "$(dirname "$0")/.." && pwd)"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$top/Cargo.toml" | head -n 1)
arch=$(uname -m)
name="proton-drive-sync-linux-$arch"
folder=proton-drive-sync
dist="$top/target/dist"
build="$dist/build"
stage="$dist/$folder"
[ -n "$version" ] || { echo "No version found in Cargo.toml" >&2; exit 1; }
for tool in cargo rustc tar sha256sum strings; do
    command -v "$tool" >/dev/null 2>&1 || { echo "Missing: $tool" >&2; exit 1; }
done

# --- the programs, without this computer's paths
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
sysroot=$(rustc --print sysroot)
sep=$(printf '\037')
# (where several fit a path, the last one given is used: the widest comes first)
flags="--remap-path-prefix=$HOME=/home/user"
flags="$flags$sep--remap-path-prefix=$sysroot=/rust"
flags="$flags$sep--remap-path-prefix=$cargo_home=/cargo"
flags="$flags$sep--remap-path-prefix=$top=/build/proton-drive-sync"
echo "Building $name ($version)…"
# (from /tmp, so a .cargo/config.toml in a parent folder does not apply; the
# flags are given in the form that may hold paths with spaces)
(cd /tmp && CARGO_ENCODED_RUSTFLAGS="$flags" cargo build --release --locked --manifest-path "$top/Cargo.toml" --target-dir "$build")

. "$top/plugin/dolphin/qt-paths.sh"
plugin=""
if [ -n "$QT6_MOC" ] && [ -d /usr/include/KF6/KIOCore ] && command -v g++ >/dev/null 2>&1; then
    # (the plugin links the Rust part built with the same flags)
    out="$dist/plugin"
    mkdir -p "$out"
    here="$top/plugin/dolphin"
    "$QT6_MOC" -I/usr/include/KF6/KIOCore $(pkg-config --cflags-only-I Qt6Core) "$here/protondrivesync.cpp" -o "$out/protondrivesync.moc"
    # shellcheck disable=SC2046
    g++ -shared -fPIC -O2 -std=c++17 -DQT_PLUGIN -DQT_NO_DEBUG "$here/protondrivesync.cpp" -o "$out/protondrivesync.so" \
        -I"$out" -I"$here" -I/usr/include/KF6/KIOCore -I/usr/include/KF6/KIO \
        $(pkg-config --cflags --libs Qt6Core) -lKF6KIOCore \
        "$build/release/libpds_overlay.a" -Wl,--gc-sections -Wl,--exclude-libs,ALL -Wl,--no-undefined
    plugin="$out/protondrivesync.so"
else
    echo "The Dolphin plugin is left out: Qt 6 and KDE Frameworks 6 development files were not found."
fi

# --- the folder that is packed
rm -rf "$stage"
mkdir -p "$stage/target/release" "$stage/scripts" "$stage/plugin/dolphin"
install -m 755 "$build/release/proton-drive-sync" "$build/release/proton-drive-sync-gui" "$stage/target/release/"
if [ -n "$plugin" ]; then
    mkdir -p "$stage/target/plugin"
    install -m 755 "$plugin" "$stage/target/plugin/protondrivesync.so"
fi
install -m 755 "$top/scripts/install.sh" "$stage/scripts/install.sh"
install -m 644 "$top/plugin/dolphin/qt-paths.sh" "$stage/plugin/dolphin/qt-paths.sh"
# data/ and helper/: what belongs to the source (in a git checkout, the files git knows)
if git -C "$top" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git -C "$top" ls-files -z -- data helper | (cd "$top" && tar --null -T - -cf -) | tar -xf - -C "$stage"
else
    cp -R "$top/data" "$top/helper" "$stage/"
fi
for doc in README.md LICENSE THIRD-PARTY.md AI-DISCLOSURE.md; do
    [ ! -f "$top/$doc" ] || install -m 644 "$top/$doc" "$stage/$doc"
done
cat > "$stage/install.sh" <<'EOF'
#!/bin/sh
# Installs Proton Drive Sync for the current user (in ~/.local). Nothing is
# built: the programs are in this folder.
#   ./install.sh              install (or update)
#   ./install.sh --dry-run    only show what would be done
#   ./install.sh --uninstall  remove the program; your files, settings and
#                             Proton login are kept
exec "$(dirname "$0")/scripts/install.sh" "$@"
EOF
chmod 755 "$stage/install.sh"
{
    echo "version=$version"
    echo "arch=$arch"
    echo "qt=${plugin:+$QT6_VERSION}"
} > "$stage/PREBUILT"

# --- nothing of this computer may be in it
me=$(id -un)
host=$(cat /etc/hostname 2>/dev/null || uname -n)
found=0
for word in "$HOME" "$me" "$host"; do
    # (a very short name would be found in any program by chance; the home folder's path is looked for anyway)
    [ "${#word}" -ge 5 ] || continue
    if grep -r -l -a -F -- "$word" "$stage" >/dev/null 2>&1; then
        echo "Found a name or path of this computer in:" >&2
        grep -r -l -a -F -- "$word" "$stage" | sed "s|^$stage/|  |" >&2
        found=1
    fi
done
[ "$found" = 0 ] || { echo "Nothing was packed." >&2; exit 1; }

# --- packed the same way every time, and without the name of who packed it
(cd "$dist" && tar --owner=0 --group=0 --numeric-owner --sort=name -czf "$name.tar.gz" "$folder" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "Made:"
echo "  $dist/$name.tar.gz"
echo "  $dist/$name.tar.gz.sha256"
