"""A pretend Proton Drive for screenshots and demos (scripts/screenshots.sh).

It answers the `proton-drive` commands Proton Drive Sync uses from a folder
on this computer instead of the real Drive, so pictures of the app show
made-up files and a made-up account (you@example.com). Never use it for
anything else: nothing here talks to Proton.

DEMO_REMOTE is the folder that plays the Drive ("my-files" inside it is
/my-files, "trash" holds trashed items).
"""
import hashlib
import json
import os
import shutil
import sys
import time

REMOTE = os.environ["DEMO_REMOTE"]
EMAIL = "you@example.com"
USED_MY_FILES = int(41.7 * 1024**3)
USED_PHOTOS = int(12.2 * 1024**3)


def segments(rpath):
    out, cur, i = [], "", 0
    while i < len(rpath):
        c = rpath[i]
        if c == "\\" and i + 1 < len(rpath):
            cur += rpath[i + 1]
            i += 2
            continue
        if c == "/":
            if cur:
                out.append(cur)
            cur = ""
        else:
            cur += c
        i += 1
    if cur:
        out.append(cur)
    return out


def local_of(rpath):
    return os.path.join(REMOTE, *segments(rpath))


def iso(secs):
    return time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(secs))


def node(path):
    name = os.path.basename(path)
    st = os.stat(path)
    base = {
        "uid": "demo-" + hashlib.sha1(path.encode()).hexdigest()[:12],
        "name": {"ok": True, "value": name},
        "ownedBy": {"email": EMAIL},
        "modificationTime": iso(st.st_mtime),
        "creationTime": iso(st.st_mtime),
    }
    if os.path.isdir(path):
        return dict(base, type="folder")
    return dict(base, type="file", activeRevision={"claimedSize": st.st_size, "storageSize": st.st_size})


def merge(src, dst, overwrite):
    if os.path.isdir(src):
        os.makedirs(dst, exist_ok=True)
        return sum(merge(os.path.join(src, n), os.path.join(dst, n), overwrite) for n in sorted(os.listdir(src)))
    if os.path.exists(dst) and not overwrite:
        return 0
    shutil.copy2(src, dst)
    return 1


def main(argv):
    args = [a for a in argv if a != "-j"]
    cmd = args[:2]
    if args[:1] == ["version"]:
        print("Proton Drive CLI cli-drive@0.9.0+00000000\nProton Drive SDK js@0.22.2+00000000\nYou are running the latest version.")
        return 0
    if cmd == ["auth", "logout"] or cmd == ["auth", "login"]:
        return 0
    if cmd == ["filesystem", "list"]:
        path = local_of(args[2])
        if not os.path.isdir(path):
            print("Node not found", file=sys.stderr)
            return 1
        print(json.dumps([node(os.path.join(path, n)) for n in sorted(os.listdir(path))]))
        return 0
    if cmd == ["filesystem", "info"]:
        path = local_of(args[2])
        if not os.path.exists(path):
            print("Node not found", file=sys.stderr)
            return 1
        print(json.dumps(node(path)))
        return 0
    if cmd == ["filesystem", "size"]:
        print(json.dumps({"size": USED_PHOTOS if args[2].startswith("/photos") else USED_MY_FILES}))
        return 0
    if cmd == ["filesystem", "create-folder"]:
        os.makedirs(os.path.join(local_of(args[2]), args[3]), exist_ok=True)
        return 0
    if cmd == ["filesystem", "download"]:
        rpath, dest = args[6], args[7]
        count = merge(local_of(rpath), os.path.join(dest, segments(rpath)[-1]), overwrite=False)
        print(f"Transfer summary:\n  Downloaded: {count} items")
        return 0
    if cmd == ["filesystem", "upload"]:
        src, parent = args[6], args[7]
        count = merge(src, os.path.join(local_of(parent), os.path.basename(src)), overwrite=True)
        print(f"Transfer summary:\n  Uploaded: {count} items")
        return 0
    if cmd in (["photo", "timeline"], ["album", "list"], ["invitation", "list"], ["album", "photos"]):
        print("[]")
        return 0
    print("Command not available in the demo: " + " ".join(argv), file=sys.stderr)
    return 2


sys.exit(main(sys.argv[1:]))
