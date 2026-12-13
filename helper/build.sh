#!/bin/sh
# Builds the events helper: Proton's Drive CLI (MIT, github.com/ProtonDriveApps/sdk)
# at the release this app is tested with, plus the two commands in src/ and the
# changes in proton-cli.patch. See README.md in this folder.
#
# Needs: git, curl, unzip, sha256sum. Downloads Proton's source, the Bun version
# that release is built with, and the packages its lock files name (about 1 GB in
# the work folder). Nothing is installed: the result is one file,
#     <work folder>/proton-drive-events
# which scripts/install.sh copies to ~/.local/bin if it is there.
#
# Usage: helper/build.sh [WORK_FOLDER]     (default: target/helper)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
top=$(dirname "$here")
work=${1:-$top/target/helper}

# Proton's source: the commit of the tag cli/v0.9.0 (CLI 0.9.0, SDK js 0.22.2).
sdk_repo=https://github.com/ProtonDriveApps/sdk.git
sdk_tag=cli/v0.9.0
sdk_commit=df581d96a1eae92afdf088e684f5244fab6da75d
sdk_version=0.22.2
# The Bun that release names in cli/package.json ("engines"), for x86-64 Linux.
bun_version=1.4.2
bun_sha256=36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913
# What this build calls itself to Proton's servers (the x-pm-appversion header):
# an external application, never Proton's own CLI (`cli-drive`).
app_name=external-drive-linux_sync_events
helper_version=0.1.0
# Its data folders and its entry in the secret store.
data_name=proton-drive-sync-events

for tool in git curl unzip sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || { echo "Missing: $tool" >&2; exit 1; }
done
[ "$(uname -m)" = x86_64 ] || { echo "This script fetches Bun for x86-64 only; on $(uname -m), set up Bun $bun_version yourself and adapt it." >&2; exit 1; }
mkdir -p "$work"
work=$(cd "$work" && pwd)

echo "==> Proton's source ($sdk_tag)"
src=$work/sdk
if [ ! -d "$src/.git" ]; then
    git init -q "$src"
    git -C "$src" remote add origin "$sdk_repo"
fi
git -C "$src" fetch -q --depth 1 origin "refs/tags/$sdk_tag"
got=$(git -C "$src" rev-parse 'FETCH_HEAD^{commit}')
[ "$got" = "$sdk_commit" ] || { echo "The tag $sdk_tag is $got, not the commit this helper was made for ($sdk_commit). Not building." >&2; exit 1; }
# (a clean tree each time: the patch applies to Proton's files as they are)
git -C "$src" checkout -q --force --detach "$sdk_commit"
git -C "$src" clean -q -fd -- cli/src cli/scripts

echo "==> Bun $bun_version"
bun_dir=$work/bun-$bun_version
if [ ! -x "$bun_dir/bun-linux-x64/bun" ]; then
    mkdir -p "$bun_dir"
    curl -fsSL -o "$bun_dir/bun-linux-x64.zip" "https://github.com/oven-sh/bun/releases/download/bun-v$bun_version/bun-linux-x64.zip"
    echo "$bun_sha256  $bun_dir/bun-linux-x64.zip" | sha256sum -c - >/dev/null || { echo "The Bun download does not have the expected checksum. Not building." >&2; exit 1; }
    unzip -q -o "$bun_dir/bun-linux-x64.zip" -d "$bun_dir"
fi
PATH="$bun_dir/bun-linux-x64:$PATH"
export PATH

echo "==> the helper's own files"
git -C "$src" apply --whitespace=nowarn "$here/proton-cli.patch"
cp -R "$here/src/." "$src/cli/src/"

echo "==> packages"
# The SDK and the account module are bundled from their source, so each needs its own packages.
for part in client/js incubating/account/js cli; do
    (cd "$src/$part" && bun install --frozen-lockfile >/dev/null)
done

echo "==> build"
short=$(printf %s "$sdk_commit" | cut -c1-8)
# JS_VERSION is the SDK release this source is: the servers may ask for a minimum.
(cd "$src/cli" &&
    CLI_APP_VERSION_NAME=$app_name \
    CLI_VERSION="$helper_version+$short" \
    JS_VERSION="$sdk_version+$short" \
    HELPER_NAME=$data_name \
    CLI_OUTPUT_DIR="$work/out" \
    bun run build >/dev/null)
mv "$work/out/proton-drive" "$work/proton-drive-events"
rm -rf "$work/out"
"$work/proton-drive-events" version
echo "Built: $work/proton-drive-events"
