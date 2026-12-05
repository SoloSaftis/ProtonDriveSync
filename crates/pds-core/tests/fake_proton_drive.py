"""Stand-in for the official proton-drive CLI, for the engine tests.

FAKE_REMOTE is a directory that plays the Drive ("my-files" inside it is
/my-files). FAKE_CTL holds switches:
  not-logged-in   (file exists)  every command fails like an expired session
  fail-download   (lines)        top-level names whose download breaks half-way,
                                 leaving truncated files behind
  fail-upload     (lines)        top-level names whose upload fails
  login-done      (file exists)  lets a waiting `auth login` finish
  slow            (a number)     seconds each download and upload takes
  linger          (a number)     seconds a download goes on after writing its files
  fail-list       (lines)        names of folders that cannot be listed
  no-sha1         (lines)        file names Drive states no SHA-1 for (uploaded
                                 long ago); an upload gives them one
  no-preview      (lines)        file names an upload fails for unless it is told
                                 to skip thumbnails (-t)
  no-uid-paths    (file exists)  a folder cannot be reached by its id
  stale-totals    (file exists)  `filesystem size` answers what it answered before
  calls           (appended)     one line per invocation
  uploaded        (appended)     each file an upload sent, relative to the staging folder
"""
import datetime
import hashlib
import json
import os
import shutil
import sys

REMOTE = os.environ["FAKE_REMOTE"]
CTL = os.environ["FAKE_CTL"]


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


def uid_of(path):
    """A node's id: the same for the same place, different everywhere else."""
    rel = os.path.relpath(path, REMOTE)
    return "uid~" + hashlib.sha1(rel.encode()).hexdigest()[:24] + "=="


def by_uid(uid):
    for dirpath, dirs, files in os.walk(REMOTE):
        for name in dirs + files:
            if uid_of(os.path.join(dirpath, name)) == uid:
                return os.path.join(dirpath, name)
    return None


def local_of(rpath):
    """The place a Drive path names. Like the real CLI, a segment may be a
    node's id, which is looked up directly, wherever the node lies."""
    path = REMOTE
    for segment in segments(rpath):
        if segment.startswith("uid~") and not os.path.exists(os.path.join(CTL, "no-uid-paths")):
            path = by_uid(segment) or os.path.join(path, segment)
        else:
            path = os.path.join(path, segment)
    return path


def node(path):
    name = os.path.basename(path)
    if os.path.isdir(path):
        return {"uid": uid_of(path), "name": {"ok": True, "value": name}, "type": "folder"}
    with open(path, "rb") as f:
        data = f.read()
    digests = {"sha1": hashlib.sha1(data).hexdigest(), "sha1Verified": False}
    if name in ctl_lines("no-sha1"):
        digests = {"sha1Verified": False}
    return {
        "uid": uid_of(path),
        "name": {"ok": True, "value": name},
        "type": "file",
        "activeRevision": {
            "claimedSize": len(data),
            "claimedDigests": digests,
            # when this version was put on Drive
            "creationTime": datetime.datetime.fromtimestamp(os.path.getmtime(path), datetime.timezone.utc)
            .isoformat(timespec="milliseconds").replace("+00:00", "Z"),
        },
    }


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
    if os.path.exists(os.path.join(CTL, "not-logged-in")):
        print("Error: You need to login first")
        return 1
    args = [a for a in argv if a != "-j"]
    if args[:2] in (["filesystem", "download"], ["filesystem", "upload"]):
        try:
            with open(os.path.join(CTL, "slow")) as f:
                import time
                time.sleep(float(f.read().strip() or 0))
        except (OSError, ValueError):
            pass
    if args[:2] == ["filesystem", "list"]:
        path = local_of(args[2])
        if not os.path.isdir(path):
            print("Node not found", file=sys.stderr)
            return 1
        if os.path.basename(path) in ctl_lines("fail-list"):
            print("Error: the folder cannot be shown", file=sys.stderr)
            return 1
        print(json.dumps([node(os.path.join(path, n)) for n in sorted(os.listdir(path))]))
        return 0
    if args[:2] == ["filesystem", "size"]:
        path = local_of(args[2])
        if not os.path.exists(path):
            print("Node not found", file=sys.stderr)
            return 1
        memo = os.path.join(CTL, "totals-" + hashlib.sha1(path.encode()).hexdigest()[:16])
        if os.path.exists(os.path.join(CTL, "stale-totals")) and os.path.exists(memo):
            with open(memo) as f:
                print(f.read())
            return 0
        size = items = 0
        for dirpath, dirs, files in os.walk(path):
            items += len(dirs) + len(files)
            size += sum(os.path.getsize(os.path.join(dirpath, n)) for n in files)
        answer = json.dumps({"size": size, "numberOfDescendants": items})
        with open(memo, "w") as f:
            f.write(answer)
        print(answer)
        return 0
    if args[:2] == ["filesystem", "info"]:
        path = local_of(args[2])
        if not os.path.exists(path):
            print("Node not found", file=sys.stderr)
            return 1
        print(json.dumps(node(path)))
        return 0
    if args[:2] == ["filesystem", "create-folder"]:
        parent = local_of(args[2])
        if not os.path.isdir(parent):
            print("Node not found", file=sys.stderr)
            return 1
        os.mkdir(os.path.join(parent, args[3]))
        return 0
    if args[:2] == ["filesystem", "download"]:
        assert args[2:6] == ["-f", "skip", "-d", "merge"], args
        rpath, dest = args[6], args[7]
        name = segments(rpath)[-1]
        broken = name in ctl_lines("fail-download")
        count = merge(local_of(rpath), os.path.join(dest, name), overwrite=False, truncate=broken)
        if broken:
            print(f"Failed to download {name}: connection reset")
            return 1
        try:
            with open(os.path.join(CTL, "linger")) as f:
                import time
                time.sleep(float(f.read().strip() or 0))
        except (OSError, ValueError):
            pass
        print("Transfer summary:")
        print(f"  Downloaded: {count} items")
        return 0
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


sys.exit(main(sys.argv[1:]))
