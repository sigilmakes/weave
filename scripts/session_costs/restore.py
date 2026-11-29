#!/usr/bin/env python3
"""Restore session logs from a rewriter backup tree.

Reads <backup>/MANIFEST.json, verifies every backup file against the sha256 it
was recorded with, and copies it back over the path it came from. Each restore
is atomic (temp file in the target directory, then rename) and verified.

Dry run by default; --apply to write.
"""

import argparse
import hashlib
import json
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backup-dir", required=True)
    parser.add_argument("--apply", action="store_true", help="write; default is a dry run")
    parser.add_argument("--force", action="store_true",
                        help="restore even when the target changed since the rewrite")
    args = parser.parse_args(argv)

    manifest_path = os.path.join(args.backup_dir, "MANIFEST.json")
    with open(manifest_path) as handle:
        manifest = json.load(handle)
    entries = manifest["entries"]
    print("%s: %d files, %d bytes" % (manifest_path, len(entries), manifest["bytes"]))

    problems = 0
    restored = 0
    for entry in entries:
        backup = entry["backup_path"]
        target = entry["path"]
        if not os.path.exists(backup):
            print("MISSING BACKUP %s" % backup)
            problems += 1
            continue
        actual = sha256_file(backup)
        if actual != entry["sha256"]:
            print("BAD BACKUP %s: %s != %s" % (backup, actual, entry["sha256"]))
            problems += 1
            continue
        if os.path.exists(target):
            current = sha256_file(target)
            if current != entry.get("rewritten_sha256") and not args.force:
                print("TARGET CHANGED since the rewrite, skipping %s "
                      "(pass --force to overwrite)" % target)
                problems += 1
                continue
        print("%s %s -> %s" % ("restore" if args.apply else "would restore", backup, target))
        if not args.apply:
            restored += 1
            continue
        directory = os.path.dirname(target)
        os.makedirs(directory, exist_ok=True)
        fd, tmp = tempfile.mkstemp(prefix=".restore.", dir=directory)
        with os.fdopen(fd, "wb") as out, open(backup, "rb") as source:
            out.write(source.read())
            out.flush()
            os.fsync(out.fileno())
        os.chmod(tmp, entry.get("mode", 0o644))
        os.replace(tmp, target)
        if sha256_file(target) != entry["sha256"]:
            print("RESTORE MISMATCH %s" % target)
            problems += 1
            continue
        restored += 1

    print("%s %d files, %d problems" % ("restored" if args.apply else "would restore",
                                        restored, problems))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
