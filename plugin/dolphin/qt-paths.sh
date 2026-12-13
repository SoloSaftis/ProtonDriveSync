# Finds Qt 6's moc and plugin folder on Arch, Fedora, openSUSE, Debian and
# Ubuntu. Sourced by build.sh and scripts/install.sh; sets QT6_MOC,
# QT6_PLUGINS and QT6_VERSION (empty when not found). Qt 5's moc must not be
# used.

QT6_MOC=""
QT6_PLUGINS=""
if command -v qtpaths6 >/dev/null 2>&1; then
    libexec=$(qtpaths6 --query QT_HOST_LIBEXECS 2>/dev/null || true)
    [ -n "$libexec" ] && [ -x "$libexec/moc" ] && QT6_MOC="$libexec/moc"
    QT6_PLUGINS=$(qtpaths6 --query QT_INSTALL_PLUGINS 2>/dev/null || true)
fi
if [ -z "$QT6_MOC" ]; then
    for candidate in /usr/lib/qt6/moc /usr/lib/qt6/libexec/moc /usr/lib64/qt6/libexec/moc \
        /usr/libexec/qt6/moc /usr/lib/x86_64-linux-gnu/qt6/libexec/moc /usr/lib/aarch64-linux-gnu/qt6/libexec/moc; do
        if [ -x "$candidate" ]; then QT6_MOC="$candidate"; break; fi
    done
fi
if [ -z "$QT6_PLUGINS" ] || [ ! -d "$QT6_PLUGINS" ]; then
    QT6_PLUGINS=""
    for candidate in /usr/lib/qt6/plugins /usr/lib64/qt6/plugins \
        /usr/lib/x86_64-linux-gnu/qt6/plugins /usr/lib/aarch64-linux-gnu/qt6/plugins; do
        if [ -d "$candidate/kf6" ]; then QT6_PLUGINS="$candidate"; break; fi
    done
fi
# The version of Qt 6 that programs here run with, e.g. 6.8.2 (from the name
# of the library file: no development tools are needed for it).
QT6_VERSION=""
for candidate in /usr/lib /usr/lib64 /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu; do
    if [ -e "$candidate/libQt6Core.so.6" ]; then
        QT6_VERSION=$(basename "$(readlink -f "$candidate/libQt6Core.so.6")" | sed -n 's/^libQt6Core\.so\.\(6\.[0-9.]*\)$/\1/p')
        [ -z "$QT6_VERSION" ] || break
    fi
done
