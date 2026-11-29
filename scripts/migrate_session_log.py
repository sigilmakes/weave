#!/usr/bin/env python3
"""Rewrite enveloped session logs as bare rows.

The 2026-10-30 core wrapped every row in
``{"seq":N,"ts":"...","crc":"...","row":{...}}``. The current core writes the
row itself and still reads the envelope, so the files on disk can be converted
one at a time without a flag day. This script does exactly that conversion and
nothing else: a converted file holds the bytes of each ``row`` value, in order,
with its own final-newline state.

The checksum covers the ``seq``'s little-endian bytes followed by the row's
exact bytes, so the row is sliced out of the line by a JSON scanner rather than
reparsed and re-serialized; re-serializing would change the bytes the checksum
covers. A file holding one invalid envelope line is refused as a whole, a bare
line is copied through unchanged, and a file with no envelope is not touched.
"""

import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import stat
import sys
import tempfile
import zlib
from pathlib import Path

ENVELOPE_MEMBERS = ("seq", "ts", "crc", "row")
HEX_DIGITS = frozenset("0123456789abcdefABCDEF")
FINAL_NEWLINE = b"\n"

WHITESPACE = b" \t\r\n"
QUOTE = 0x22
BACKSLASH = 0x5C
COLON = 0x3A
COMMA = 0x2C
OPENERS = {0x7B: 0x7D, 0x5B: 0x5D}
CLOSERS = (0x7D, 0x5D)
SIMPLE_END = b" \t\r\n,}]"


class Refusal(ValueError):
    """A file the conversion cannot make sense of without guessing."""


def _skip_whitespace(data, index):
    length = len(data)
    while index < length and data[index] in WHITESPACE:
        index += 1
    return index


def _string_end(data, index):
    index += 1
    while True:
        quote = data.find(b'"', index)
        if quote < 0:
            return None
        escapes = 0
        position = quote - 1
        while position >= index and data[position] == BACKSLASH:
            escapes += 1
            position -= 1
        if escapes % 2 == 0:
            return quote + 1
        index = quote + 1


def _container_end(data, index):
    closers = []
    while index < len(data):
        byte = data[index]
        if byte == QUOTE:
            end = _string_end(data, index)
            if end is None:
                return None
            index = end
            continue
        if byte in OPENERS:
            closers.append(OPENERS[byte])
        elif byte in CLOSERS:
            if not closers or closers.pop() != byte:
                return None
            if not closers:
                return index + 1
        index += 1
    return None


def _value_end(data, index):
    if index >= len(data):
        return None
    byte = data[index]
    if byte == QUOTE:
        return _string_end(data, index)
    if byte in OPENERS:
        return _container_end(data, index)
    start = index
    while index < len(data) and data[index] not in SIMPLE_END:
        index += 1
    return index if index > start else None


def _top_level_members(data):
    """The top-level member keys and raw value bytes of one JSON object."""
    index = _skip_whitespace(data, 0)
    if index >= len(data) or data[index] != ord("{"):
        return None
    index = _skip_whitespace(data, index + 1)
    members = []
    if index < len(data) and data[index] == ord("}"):
        return members if _skip_whitespace(data, index + 1) == len(data) else None
    while True:
        if index >= len(data) or data[index] != QUOTE:
            return None
        key_end = _string_end(data, index)
        if key_end is None:
            return None
        key = data[index:key_end]
        index = _skip_whitespace(data, key_end)
        if index >= len(data) or data[index] != COLON:
            return None
        index = _skip_whitespace(data, index + 1)
        value_end = _value_end(data, index)
        if value_end is None:
            return None
        members.append((key, data[index:value_end]))
        index = _skip_whitespace(data, value_end)
        if index >= len(data):
            return None
        if data[index] == COMMA:
            index = _skip_whitespace(data, index + 1)
            continue
        if data[index] == ord("}"):
            return members if _skip_whitespace(data, index + 1) == len(data) else None
        return None


def _member_name(key):
    try:
        name = json.loads(key)
    except ValueError:
        return None
    return name if isinstance(name, str) else None


def _value(raw):
    try:
        return json.loads(raw)
    except ValueError:
        return None


def checksum(seq, row):
    """The envelope's crc32: the seq's little-endian bytes plus the row's."""
    return zlib.crc32(row, zlib.crc32(seq.to_bytes(8, "little"))) & 0xFFFFFFFF


def _refuse_unscannable(body, number):
    for name in ENVELOPE_MEMBERS:
        if f'"{name}"'.encode() in body:
            raise Refusal(f"line {number}: names an envelope member but is not a whole object")


def unwrap(body, number):
    """The row bytes of one envelope line, or None when the line is bare."""
    members = _top_level_members(body)
    if members is None:
        _refuse_unscannable(body, number)
        return None
    names = [_member_name(key) for key, _ in members]
    if not any(name in ENVELOPE_MEMBERS for name in names):
        return None
    if None in names:
        raise Refusal(f"line {number}: a member name is not a string")
    duplicates = sorted({name for name in names if names.count(name) > 1})
    if duplicates:
        raise Refusal(f"line {number}: duplicate member {duplicates[0]}")
    unknown = [name for name in names if name not in ENVELOPE_MEMBERS]
    if unknown:
        raise Refusal(f"line {number}: unknown member {unknown[0]}")
    missing = [name for name in ENVELOPE_MEMBERS if name not in names]
    if missing:
        raise Refusal(f"line {number}: missing member {missing[0]}")
    values = {name: raw for name, (_, raw) in zip(names, members)}
    seq = _value(values["seq"])
    if not isinstance(seq, int) or isinstance(seq, bool):
        raise Refusal(f"line {number}: seq is not an integer")
    if seq != number:
        raise Refusal(f"line {number}: seq {seq} is not this line's position")
    if not isinstance(_value(values["ts"]), str):
        raise Refusal(f"line {number}: ts is not a string")
    declared = _value(values["crc"])
    if not isinstance(declared, str) or len(declared) != 8 or not set(declared) <= HEX_DIGITS:
        raise Refusal(f"line {number}: crc is not eight hexadecimal digits")
    row = values["row"]
    if not row.startswith(b"{"):
        raise Refusal(f"line {number}: row is not an object")
    if checksum(seq, row) != int(declared, 16):
        raise Refusal(f"line {number}: crc does not match the row")
    return row


def line_body(line):
    return line[:-1] if line.endswith(FINAL_NEWLINE) else line


def inspect(path):
    """How many envelope lines the file holds; refuses an invalid one."""
    envelopes = 0
    with path.open("rb") as stream:
        for number, line in enumerate(stream, start=1):
            if unwrap(line_body(line), number) is not None:
                envelopes += 1
    return envelopes


def write_rows(source, out):
    """Write the converted file, honouring each line's own terminator."""
    envelopes = 0
    with source.open("rb") as stream:
        for number, line in enumerate(stream, start=1):
            row = unwrap(line_body(line), number)
            if row is None:
                out.write(line)
                continue
            envelopes += 1
            out.write(row)
            if line.endswith(FINAL_NEWLINE):
                out.write(FINAL_NEWLINE)
    return envelopes


def fsync_directory(directory):
    handle = os.open(directory, os.O_RDONLY)
    try:
        os.fsync(handle)
    finally:
        os.close(handle)


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            sha.update(chunk)
    return sha.digest()


def write_backup(source, destination, status):
    destination.parent.mkdir(parents=True, exist_ok=True)
    handle, temporary = tempfile.mkstemp(
        prefix=f"{destination.name}.", suffix=".tmp", dir=destination.parent
    )
    try:
        sha = hashlib.sha256()
        with os.fdopen(handle, "wb") as out, source.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1 << 20), b""):
                sha.update(chunk)
                out.write(chunk)
            out.flush()
            os.fchmod(out.fileno(), stat.S_IMODE(status.st_mode))
            os.utime(out.fileno(), ns=(status.st_atime_ns, status.st_mtime_ns))
            os.fsync(out.fileno())
        if digest(Path(temporary)) != sha.digest():
            raise Refusal(f"backup of {source} does not match the original")
        os.replace(temporary, destination)
        fsync_directory(destination.parent)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(temporary)
        raise


def replace_with_rows(path, status):
    handle, temporary = tempfile.mkstemp(prefix=f"{path.name}.", suffix=".migrate", dir=path.parent)
    try:
        with os.fdopen(handle, "wb") as out:
            write_rows(path, out)
            out.flush()
            os.fchmod(out.fileno(), stat.S_IMODE(status.st_mode))
            os.utime(out.fileno(), ns=(status.st_atime_ns, status.st_mtime_ns))
            os.fsync(out.fileno())
        os.replace(temporary, path)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(temporary)
        raise


def apply_file(path, root, backup_root):
    status = path.stat()
    write_backup(path, backup_root / path.relative_to(root), status)
    replace_with_rows(path, status)
    fsync_directory(path.parent)


@contextlib.contextmanager
def apply_lock(root):
    handle = os.open(root / ".migrate.lock", os.O_RDWR | os.O_CREAT, 0o644)
    try:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as busy:
            raise Refusal(f"another migration holds {root / '.migrate.lock'}") from busy
        yield
    finally:
        os.close(handle)


def session_logs(root, backup_root):
    return [
        path
        for path in sorted(root.rglob("*.jsonl"))
        if path.is_file() and backup_root not in path.parents
    ]


def shown(path, root):
    try:
        return str(path.relative_to(root))
    except ValueError:
        return str(path)


def report(paths, root, backup_root, apply):
    counts = {"total": 0, "convert": 0, "bare": 0, "refused": 0}
    for path in paths:
        counts["total"] += 1
        try:
            envelopes = inspect(path)
            if envelopes == 0:
                counts["bare"] += 1
                continue
            if apply:
                apply_file(path, root, backup_root)
        except (Refusal, OSError) as problem:
            counts["refused"] += 1
            print(f"refused {shown(path, root)}: {problem}", file=sys.stderr)
            continue
        counts["convert"] += 1
        verb = "converted" if apply else "would convert"
        print(f"{verb} {shown(path, root)} ({envelopes} envelopes)")
    verb = "applied" if apply else "dry run"
    converting = "converted" if apply else "to convert"
    print(
        f"{verb}: total {counts['total']}, {converting} {counts['convert']}, "
        f"bare {counts['bare']}, refused {counts['refused']}"
    )
    if apply:
        print(f"backups: {backup_root}")
    return 0 if counts["refused"] == 0 else 1


def parser():
    arguments = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    arguments.add_argument(
        "--root",
        type=Path,
        default=Path.home() / ".weave" / "agent" / "sessions",
        help="session log directory (default: ~/.weave/agent/sessions)",
    )
    arguments.add_argument(
        "--backup-root",
        type=Path,
        default=None,
        help="where verified backup copies go (default: <root>.pre-bare)",
    )
    arguments.add_argument(
        "--apply",
        action="store_true",
        help="rewrite the files; without it the run only reports what it would do",
    )
    return arguments


def main(argv=None):
    arguments = parser().parse_args(argv)
    root = arguments.root.expanduser().resolve()
    if not root.is_dir():
        print(f"not a directory: {root}", file=sys.stderr)
        return 2
    backup_root = (
        arguments.backup_root.expanduser().resolve()
        if arguments.backup_root
        else root.with_name(f"{root.name}.pre-bare")
    )
    if not arguments.apply:
        return report(session_logs(root, backup_root), root, backup_root, apply=False)
    try:
        with apply_lock(root):
            return report(session_logs(root, backup_root), root, backup_root, apply=True)
    except Refusal as refusal:
        print(refusal, file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
