"""A pretend Proton Drive for screenshots and demos (scripts/screenshots.sh).

It answers the `proton-drive` commands Proton Drive Sync uses from a folder
on this computer instead of the real Drive, so pictures of the app show
made-up files and a made-up account (you@example.com). Never use it for
anything else: nothing here talks to Proton.

DEMO_REMOTE is the folder that plays the Drive ("my-files" inside it is
/my-files, "trash" holds trashed items). An item keeps its id when it is
renamed or moved, as on the real Drive ("ids.json" there remembers the ids of
the items that were), and /my-files/ID reaches an item by its id.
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


IDS = os.path.join(REMOTE, "ids.json")


def kept_ids():
    try:
        with open(IDS) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def uid_of(path):
    """The id of the item at `path`: the one it took along from where it was, else one made from the path."""
    rel = os.path.relpath(path, REMOTE)
    return kept_ids().get(rel) or "demo-" + hashlib.sha1(path.encode()).hexdigest()[:12]


def by_uid(uid):
    for folder, dirs, files in os.walk(os.path.join(REMOTE, "my-files")):
        for name in dirs + files:
            if uid_of(os.path.join(folder, name)) == uid:
                return os.path.join(folder, name)
    return None


def local_of(rpath):
    parts = segments(rpath)
    if len(parts) >= 2 and parts[0] == "my-files" and parts[1].startswith("demo-"):
        found = by_uid(parts[1])
        if found:
            return os.path.join(found, *parts[2:])
    return os.path.join(REMOTE, *parts)


def relocate(src, dst):
    """Renames or moves an item; it and what is in it keep their ids."""
    if not os.path.exists(src) or os.path.exists(dst):
        print("Node not found" if not os.path.exists(src) else "An item with that name already exists", file=sys.stderr)
        return 1
    ids = kept_ids()
    below = [os.path.join(folder, name) for folder, dirs, files in os.walk(src) for name in dirs + files]
    for path in [src] + below:
        ids[os.path.relpath(dst + path[len(src):], REMOTE)] = uid_of(path)
        ids.pop(os.path.relpath(path, REMOTE), None)
    os.rename(src, dst)
    with open(IDS, "w") as f:
        json.dump(ids, f)
    return 0


def iso(secs):
    return time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(secs))


def node(path):
    name = os.path.basename(path)
    st = os.stat(path)
    base = {
        "uid": uid_of(path),
        **({} if path == os.path.join(REMOTE, "my-files") else {"parentUid": uid_of(os.path.dirname(path))}),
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
    if cmd == ["filesystem", "rename"]:
        src = local_of(args[2])
        return relocate(src, os.path.join(os.path.dirname(src), args[3]))
    if cmd == ["filesystem", "move"]:
        src = local_of(args[2])
        if relocate(src, os.path.join(local_of(args[3]), os.path.basename(src))):
            return 1
        print(json.dumps([{"ok": True}]))
        return 0
    if cmd == ["filesystem", "trash"]:
        src = local_of(args[2])
        if not os.path.exists(src):
            print("Node not found", file=sys.stderr)
            return 1
        uid, there, n = uid_of(src), os.path.join(REMOTE, "trash", os.path.basename(src)), 1
        while os.path.exists(there):
            n += 1
            there = os.path.join(REMOTE, "trash", f"{os.path.basename(src)} ({n})")
        os.makedirs(os.path.dirname(there), exist_ok=True)
        os.rename(src, there)
        print(json.dumps([{"uid": uid, "ok": True}]))
        return 0
    if cmd in (["photo", "timeline"], ["album", "list"], ["invitation", "list"], ["album", "photos"]):
        print("[]")
        return 0
    print("Command not available in the demo: " + " ".join(argv), file=sys.stderr)
    return 2


sys.exit(main(sys.argv[1:]))
