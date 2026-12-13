"""Stand-in for the official proton-drive CLI, for the engine tests.

FAKE_REMOTE is a directory that plays the Drive ("my-files" inside it is
/my-files, ".trash" beside it is Drive's trash). A test changes what is on
Drive by changing that directory: a file written there is a new file, a file
or folder renamed or moved there (so that it stays the same file) keeps its
id like an item renamed or moved on Drive, and one removed there is deleted
for good. `filesystem trash` moves an item to the trash.

FAKE_CTL holds switches:
  not-logged-in   (file exists)  every command fails like an expired session
  fail-download   (lines)        names whose download breaks half-way, leaving
                                 truncated files behind
  fail-upload     (lines)        top-level names whose upload fails
  login-done      (file exists)  lets a waiting `auth login` finish
  slow            (a number)     seconds each download and upload takes
  slow-list       (a number)     seconds each listing of a folder takes
  linger          (a number)     seconds a download goes on after writing its files
  fail-list       (lines)        names of folders that cannot be listed
  logout-at       (lines)        names of folders at whose listing the session
                                 turns out to have expired
  fail-info       (lines)        names of items `filesystem info` fails for
  fail-trash-list (file exists)  the trash cannot be listed
  fail-move       (lines)        names of items that cannot be renamed or moved
  fail-trash      (lines)        names of items that cannot be moved to the trash
  unreadable      (lines)        names of items whose name cannot be decrypted
  no-sha1         (lines)        file names Drive states no SHA-1 for (uploaded
                                 long ago); an upload gives them one
  no-preview      (lines)        file names an upload fails for unless it is told
                                 to skip thumbnails (-t)
  no-uid-paths    (file exists)  an item cannot be reached by its id
  stale-totals    (file exists)  `filesystem size` answers what it answered before
  events          (JSON)         what `events list` (the events helper, played by
                                 this script too) answers when asked from a
                                 position: latestEventId, events, refresh, removed
  events-signed-out (file exists) the events helper has no login
  watch           (lines)        what `events watch` prints, each line as it is added
  events-broken   (file exists)  the events helper fails
  calls           (appended)     one line per invocation
  uploaded        (appended)     each file an upload sent, relative to the staging folder
"""
import datetime
import errno
import hashlib
import json
import os
import shutil
import sys

REMOTE = os.environ["FAKE_REMOTE"]
CTL = os.environ["FAKE_CTL"]
TRASH = os.path.join(REMOTE, ".trash")
# what a file takes on Drive beyond its own bytes (it is stored encrypted)
OVERHEAD = 16
UID_ATTR = "user.pds.uid"
PARENT_ATTR = "user.pds.parent"
TRASHED_ATTR = "user.pds.trashed"


class Missing(Exception):
    """The item a command names is not on Drive; the text is the real CLI's."""


def ctl_lines(name):
    try:
        with open(os.path.join(CTL, name)) as f:
            return [line.rstrip("\n") for line in f if line.strip()]
    except OSError:
        return []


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


def attr(path, name):
    try:
        return os.getxattr(path, name).decode()
    except OSError:
        return None


def uid_of(path):
    """A node's id. It is kept with the file or folder itself, so it stays the
    same through a rename or a move and is gone when the item is. Given out
    the first time the item is seen."""
    known = attr(path, UID_ATTR)
    if known:
        return known
    new = "uid~" + os.urandom(12).hex() + "=="
    try:
        os.setxattr(path, UID_ATTR, new.encode(), os.XATTR_CREATE)
        return new
    except FileExistsError:
        return attr(path, UID_ATTR)  # another process was first
    except OSError as err:
        if err.errno not in (errno.ENOTSUP, errno.EPERM, errno.EACCES):
            raise
        # no extended attributes on this file system: the inode stands in
        return "uid~i%x==" % os.stat(path).st_ino


def trash_tops():
    """The items in the trash (not what lies inside a trashed folder)."""
    found = []
    try:
        slots = sorted(os.listdir(TRASH))
    except OSError:
        return found
    for slot in slots:
        for name in sorted(os.listdir(os.path.join(TRASH, slot))):
            found.append(os.path.join(TRASH, slot, name))
    return found


def in_trash(path):
    return os.path.commonpath([path, TRASH]) == TRASH and path != TRASH


def by_uid(uid):
    files = os.path.join(REMOTE, "my-files")
    if uid_of(files) == uid:
        return files
    tops = [files] + trash_tops()
    for top in tops[1:]:
        if uid_of(top) == uid:
            return top
    for top in tops:
        for dirpath, dirs, names in os.walk(top):
            for name in dirs + names:
                if uid_of(os.path.join(dirpath, name)) == uid:
                    return os.path.join(dirpath, name)
    return None


def resolve(rpath):
    """The place a Drive path names. Like the real CLI, a segment may be a
    node's id, which is looked up directly, wherever the node lies."""
    parts = segments(rpath)
    path = REMOTE
    if parts[:1] == ["trash"]:
        if len(parts) == 1:
            return TRASH
        found = [top for top in trash_tops() if parts[1] in (uid_of(top), os.path.basename(top))]
        if not found:
            raise Missing("Trashed node not found")
        path, parts = found[0], parts[2:]
    by_id = not os.path.exists(os.path.join(CTL, "no-uid-paths"))
    for segment in parts:
        if segment.startswith("uid~") and by_id:
            path = by_uid(segment)
            if path is None:
                raise Missing("Item not found")
        else:
            path = os.path.join(path, segment)
            if not os.path.lexists(path):
                raise Missing("Node not found: " + segment)
    return path


def local_of(rpath):
    """As `resolve`, for a place that need not exist yet."""
    try:
        return resolve(rpath)
    except Missing:
        return os.path.join(REMOTE, *segments(rpath))


def storage(path):
    return os.path.getsize(path) + OVERHEAD


def parent_uid(path):
    if in_trash(path) and os.path.dirname(os.path.dirname(path)) == TRASH:
        return attr(path, PARENT_ATTR)
    if path == os.path.join(REMOTE, "my-files"):
        return None
    return uid_of(os.path.dirname(path))


def node(path):
    name = os.path.basename(path)
    shown = {"ok": True, "value": name}
    if name in ctl_lines("unreadable"):
        shown = {"ok": False, "error": "Failed to decrypt the name"}
    uid = uid_of(path)
    out = {"uid": uid, "parentUid": parent_uid(path), "name": shown}
    trashed = attr(path, TRASHED_ATTR)
    if trashed:
        out["trashTime"] = trashed
    if os.path.isdir(path):
        out["type"] = "folder"
        return out
    with open(path, "rb") as f:
        data = f.read()
    digests = {"sha1": hashlib.sha1(data).hexdigest(), "sha1Verified": False}
    if name in ctl_lines("no-sha1"):
        digests = {"sha1Verified": False}
    changed = os.stat(path).st_mtime_ns
    out["type"] = "file"
    out["totalStorageSize"] = len(data) + OVERHEAD
    out["activeRevision"] = {
        # another one for every version of the file
        "uid": "rev~" + hashlib.sha1(f"{uid} {changed} {len(data)}".encode()).hexdigest()[:20],
        "claimedSize": len(data),
        "storageSize": len(data) + OVERHEAD,
        "claimedDigests": digests,
        # when this version was put on Drive
        "creationTime": datetime.datetime.fromtimestamp(os.path.getmtime(path), datetime.timezone.utc)
        .isoformat(timespec="milliseconds").replace("+00:00", "Z"),
    }
    return out


def totals(path):
    """What a folder holds, as Drive counts it: what is in the trash still
    counts for the folder it was in."""
    size = items = 0
    folders = {uid_of(path)}
    tops = [path]
    seen = 0
    while seen < len(tops):
        top = tops[seen]
        seen += 1
        if top != path:
            items += 1
            if not os.path.isdir(top):
                size += storage(top)
        for dirpath, dirs, files in os.walk(top):
            items += len(dirs) + len(files)
            size += sum(storage(os.path.join(dirpath, n)) for n in files)
            folders.update(uid_of(os.path.join(dirpath, d)) for d in dirs)
        if seen == len(tops):
            # (once: what was trashed out of the folders counted so far)
            tops += [t for t in trash_tops() if t not in tops and attr(t, PARENT_ATTR) in folders]
    return size, items


def merge(src, dst, overwrite, truncate=False):
    """Copies src (file or folder) to dst. Returns the number of files written."""
    if os.path.isdir(src):
        os.makedirs(dst, exist_ok=True)
        return sum(merge(os.path.join(src, n), os.path.join(dst, n), overwrite, truncate) for n in sorted(os.listdir(src)))
    if os.path.exists(dst) and not overwrite:
        return 0
    if truncate:
        with open(src, "rb") as f:
            data = f.read()
        with open(dst, "wb") as f:
            f.write(data[: len(data) // 2])
    else:
        shutil.copyfile(src, dst)
    return 1


def pause(name):
    try:
        with open(os.path.join(CTL, name)) as f:
            import time
            time.sleep(float(f.read().strip() or 0))
    except (OSError, ValueError):
        pass


def to_trash(path):
    slot = 1
    while True:
        try:
            os.makedirs(os.path.join(TRASH, f"{slot:06}"))
            break
        except FileExistsError:
            slot += 1
    uid = uid_of(path)
    parent = uid_of(os.path.dirname(path))
    there = os.path.join(TRASH, f"{slot:06}", os.path.basename(path))
    os.rename(path, there)
    now = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
    os.setxattr(there, PARENT_ATTR, parent.encode())
    os.setxattr(there, TRASHED_ATTR, now.encode())
    return uid


def out_of_trash(top):
    """Removes a trashed item's slot once the item itself is gone from it."""
    try:
        os.rmdir(os.path.dirname(top))
    except OSError:
        pass


def main(argv):
    with open(os.path.join(CTL, "calls"), "a") as f:
        f.write(" ".join(argv) + "\n")
    if argv[:2] == ["auth", "login"]:
        # like the real CLI: print the address, then wait for the browser
        print("Sign in in your browser. Keep the terminal open. Waiting for authentication to complete...", flush=True)
        print("Open following URL manually (can be on another device) if browser did not open automatically: "
              "https://account.proton.me/fake-sign-in#selector", flush=True)
        import time
        deadline = time.time() + 30
        while not os.path.exists(os.path.join(CTL, "login-done")):
            if time.time() > deadline:
                return 1
            time.sleep(0.1)
        try:
            os.remove(os.path.join(CTL, "not-logged-in"))
        except OSError:
            pass
        return 0
    if argv[:2] == ["events", "watch"]:
        # prints the lines that are added to the `watch` switch, until it is stopped
        if os.path.exists(os.path.join(CTL, "events-signed-out")):
            print("You need to login first")
            return 1
        import time
        seen = 0
        while True:
            lines = ctl_lines("watch")
            for line in lines[seen:]:
                print(line, flush=True)
            seen = len(lines)
            time.sleep(0.2)
    if argv[:2] == ["events", "list"]:
        # the events helper: another program in real life, with a login of its own
        if os.path.exists(os.path.join(CTL, "events-signed-out")):
            print("You need to login first")
            return 1
        if os.path.exists(os.path.join(CTL, "events-broken")):
            print("Error: fetch failed", file=sys.stderr)
            return 1
        since = argv[argv.index("--since") + 1] if "--since" in argv else None
        try:
            with open(os.path.join(CTL, "events")) as f:
                told = json.load(f)
        except OSError:
            told = {}
        print(json.dumps({
            "scope": told.get("scope", "uid"),
            "latestEventId": told.get("latestEventId", since or "e0"),
            "refresh": bool(told.get("refresh")) and since is not None,
            "removed": bool(told.get("removed")),
            # (without a position the helper only tells where the stream is)
            "events": told.get("events", []) if since else [],
        }))
        return 0
    if os.path.exists(os.path.join(CTL, "not-logged-in")):
        print("Error: You need to login first")
        return 1
    as_json = "-j" in argv
    args = [a for a in argv if a != "-j"]
    if args[:2] in (["filesystem", "download"], ["filesystem", "upload"]):
        pause("slow")
    if args[:2] == ["filesystem", "list"]:
        pause("slow-list")
        path = resolve(args[2])
        if path == TRASH:
            if os.path.exists(os.path.join(CTL, "fail-trash-list")):
                print("Error: the trash cannot be shown", file=sys.stderr)
                return 1
            print(json.dumps([node(top) for top in trash_tops()]))
            return 0
        if in_trash(path):
            raise Missing("File or folder not found")
        if not os.path.isdir(path):
            raise Missing("Node not found: " + os.path.basename(path))
        if os.path.basename(path) in ctl_lines("logout-at"):
            print("Error: You need to login first")
            return 1
        if os.path.basename(path) in ctl_lines("fail-list"):
            print("Error: the folder cannot be shown", file=sys.stderr)
            return 1
        print(json.dumps([node(os.path.join(path, n)) for n in sorted(os.listdir(path))]))
        return 0
    if args[:2] == ["filesystem", "size"]:
        path = resolve(args[2])
        memo = os.path.join(CTL, "totals-" + hashlib.sha1(path.encode()).hexdigest()[:16])
        if os.path.exists(os.path.join(CTL, "stale-totals")) and os.path.exists(memo):
            with open(memo) as f:
                print(f.read())
            return 0
        size, items = totals(path)
        answer = json.dumps({"size": size, "numberOfDescendants": items})
        with open(memo, "w") as f:
            f.write(answer)
        print(answer)
        return 0
    if args[:2] == ["filesystem", "info"]:
        path = resolve(args[2])
        if os.path.basename(path) in ctl_lines("fail-info"):
            print("Error: the item cannot be shown", file=sys.stderr)
            return 1
        print(json.dumps(node(path)))
        return 0
    if args[:2] == ["filesystem", "create-folder"]:
        parent = resolve(args[2])
        new = os.path.join(parent, args[3])
        if os.path.lexists(new):
            print("A file or folder with that name already exists", file=sys.stderr)
            return 1
        os.mkdir(new)
        if as_json:
            print(json.dumps(node(new)))
        return 0
    if args[:2] == ["filesystem", "rename"]:
        path = resolve(args[2])
        new = os.path.join(os.path.dirname(path), args[3])
        if os.path.basename(path) in ctl_lines("fail-move"):
            print("Error: the item cannot be renamed", file=sys.stderr)
            return 1
        if os.path.lexists(new):
            print("A file or folder with that name already exists", file=sys.stderr)
            return 1
        os.rename(path, new)
        return 0
    if args[:2] == ["filesystem", "move"]:
        path, target = resolve(args[2]), resolve(args[3])
        name = os.path.basename(path)
        new = os.path.join(target, name)
        if name in ctl_lines("fail-move"):
            print("Error: the item cannot be moved", file=sys.stderr)
            return 1
        if os.path.lexists(new):
            # like the real CLI: said for the item, with exit status 0
            if as_json:
                why = {"name": "ValidationError", "message": "An item with that name already exists in destination folder",
                       "code": 2500, "existingNodeUid": uid_of(new)}
                print(json.dumps([{"uid": uid_of(path), "ok": False, "error": why}]))
            else:
                print(f"❌ {name}: An item with that name already exists in destination folder")
            return 0
        os.rename(path, new)
        print(json.dumps([{"uid": uid_of(new), "ok": True}]) if as_json else f"✅ {name}")
        return 0
    if args[:2] == ["filesystem", "trash"]:
        path = resolve(args[2])
        if os.path.basename(path) in ctl_lines("fail-trash"):
            # (like the real CLI: it ends well, and says for the item that it failed)
            print(json.dumps([{"uid": uid_of(path), "ok": False, "error": {"message": "Drive is busy"}}]) if as_json else "❌ Drive is busy")
            return 0
        uid = to_trash(path)
        print(json.dumps([{"uid": uid, "ok": True}]) if as_json else "✅ moved to the trash")
        return 0
    if args[:2] == ["filesystem", "restore"]:
        top = resolve(args[2])
        home = by_uid(attr(top, PARENT_ATTR) or "")
        if home is None or in_trash(home) or os.path.lexists(os.path.join(home, os.path.basename(top))):
            print("Error: the item cannot be put back", file=sys.stderr)
            return 1
        back = os.path.join(home, os.path.basename(top))
        os.rename(top, back)
        os.removexattr(back, PARENT_ATTR)
        os.removexattr(back, TRASHED_ATTR)
        out_of_trash(top)
        return 0
    if args[:2] == ["filesystem", "delete"]:
        top = resolve(args[2])
        if not in_trash(top):
            print("Error: only what is in the trash can be deleted for good", file=sys.stderr)
            return 1
        shutil.rmtree(top) if os.path.isdir(top) else os.remove(top)
        out_of_trash(top)
        return 0
    if args[:2] == ["filesystem", "empty-trash"]:
        shutil.rmtree(TRASH, ignore_errors=True)
        return 0
    if args[:2] == ["filesystem", "download"]:
        assert args[2:6] == ["-f", "skip", "-d", "merge"], args
        sources, dest = args[6:-1], args[-1]
        assert sources, args
        count, failed = 0, []
        for rpath in sources:
            try:
                path = resolve(rpath)
            except Missing as gone:
                failed.append(str(gone))
                continue
            # (like the real CLI, an item in the trash is fetched all the same when it is named by its id)
            name = os.path.basename(path)
            broken = name in ctl_lines("fail-download")
            count += merge(path, os.path.join(dest, name), overwrite=False, truncate=broken)
            if broken:
                failed.append(f"Failed to download {name}: connection reset")
        if not failed:
            pause("linger")
        print("Transfer summary:")
        print(f"  Downloaded: {count} items")
        for line in failed:
            print(line)
        return 1 if failed else 0
    if args[:2] == ["filesystem", "upload"]:
        assert args[2:6] == ["-f", "create-new-revision", "-d", "merge"], args
        previews = args[6] != "-t"
        src, parent = args[6:] if previews else args[7:]
        name = os.path.basename(src)
        if name in ctl_lines("fail-upload"):
            print(f"Failed to upload {name}: quota exceeded")
            return 0  # the real CLI's exit status is not relied on
        # like the real CLI: a file no preview can be made of fails, the others go up
        refused = []
        if previews:
            base = os.path.dirname(src)
            for dirpath, _, files in os.walk(src):
                for n in sorted(files):
                    if n in ctl_lines("no-preview"):
                        refused.append(os.path.join(dirpath, n))
        held = [(path, path + ".held-back") for path in refused]
        for path, aside in held:
            os.rename(path, aside)
        count = merge(src, os.path.join(local_of(parent), name), overwrite=True)
        for path, aside in held:
            os.rename(aside, path)
            os.remove(os.path.join(local_of(parent), os.path.relpath(aside, os.path.dirname(src))))
        with open(os.path.join(CTL, "uploaded"), "a") as f:
            base = os.path.dirname(src)
            for dirpath, _, files in os.walk(src):
                for n in sorted(files):
                    if os.path.join(dirpath, n) not in refused:
                        f.write(os.path.relpath(os.path.join(dirpath, n), base) + "\n")
            if os.path.isfile(src):
                f.write(name + "\n")
        print("Transfer summary:")
        print(f"  Uploaded: {count - len(refused)} items")
        if refused:
            print(f"  Failed: {len(refused)} items")
            for path in refused:
                print(f"  - {os.path.basename(path)}: ValidationError: Failed to generate thumbnails "
                      "(use --skip-thumbnails to upload without thumbnails): Image: format not supported")
            print(f"{len(refused)} item(s) failed to upload")
            return 1
        return 0
    print("Command not found: " + " ".join(argv))
    return 2


try:
    sys.exit(main(sys.argv[1:]))
except Missing as gone:
    print(gone, file=sys.stderr)
    sys.exit(1)
