"""Byte-span JSON scanning.

Finds the exact byte range of a nested member inside a JSON line without
re-serializing anything. The scanner never decodes the whole document; values
it is not asked about are skipped with C-speed regex searches so multi-megabyte
content strings cost almost nothing.
"""

import json
import re

_WS = frozenset(b" \t\r\n")
_STRUCT = re.compile(rb'["{}\[\]]')
_SCALAR_END = re.compile(rb'[,}\] \t\r\n]')


class SpanError(ValueError):
    """The bytes are not the JSON shape the scanner expected."""


def _ws(buf, i, n):
    while i < n and buf[i] in _WS:
        i += 1
    return i


def string_end(buf, i, n):
    """Given buf[i] == b'"', return the index just past the closing quote."""
    j = i + 1
    while True:
        q = buf.find(b'"', j, n)
        if q < 0:
            raise SpanError("unterminated string")
        k = q - 1
        backslashes = 0
        while k > i and buf[k] == 0x5C:
            backslashes += 1
            k -= 1
        if backslashes % 2 == 0:
            return q + 1
        j = q + 1


def skip_value(buf, i, n):
    """Return the index just past the JSON value starting at i."""
    if i >= n:
        raise SpanError("value expected")
    c = buf[i]
    if c == 0x22:
        return string_end(buf, i, n)
    if c == 0x7B or c == 0x5B:
        depth = 0
        j = i
        while True:
            m = _STRUCT.search(buf, j, n)
            if m is None:
                raise SpanError("unterminated container")
            ch = buf[m.start()]
            if ch == 0x22:
                j = string_end(buf, m.start(), n)
                continue
            if ch == 0x7B or ch == 0x5B:
                depth += 1
            else:
                depth -= 1
                if depth == 0:
                    return m.start() + 1
            j = m.start() + 1
    m = _SCALAR_END.search(buf, i, n)
    return n if m is None else m.start()


def decode_string(raw):
    """Decode a raw JSON string token (quotes included) to text."""
    if b"\\" in raw:
        try:
            return json.loads(raw)
        except Exception as exc:
            raise SpanError("bad string token") from exc
    return raw[1:-1].decode("utf-8", "surrogatepass")


def iter_members(buf, start, n):
    """Yield (key, value_start, value_end) for one JSON object."""
    if buf[start] != 0x7B:
        raise SpanError("object expected")
    i = _ws(buf, start + 1, n)
    if i < n and buf[i] == 0x7D:
        return
    while True:
        if i >= n or buf[i] != 0x22:
            raise SpanError("key expected")
        ke = string_end(buf, i, n)
        key = decode_string(bytes(buf[i:ke]))
        i = _ws(buf, ke, n)
        if i >= n or buf[i] != 0x3A:
            raise SpanError("colon expected")
        vs = _ws(buf, i + 1, n)
        ve = skip_value(buf, vs, n)
        yield key, vs, ve
        i = _ws(buf, ve, n)
        if i >= n:
            raise SpanError("unterminated object")
        if buf[i] == 0x2C:
            i = _ws(buf, i + 1, n)
            continue
        if buf[i] == 0x7D:
            return
        raise SpanError("comma or close brace expected")


def find_member(buf, start, n, key):
    """Return (value_start, value_end) of a key in one object, or None.

    The first occurrence wins; duplicates are the caller's problem to detect
    with key_counts().
    """
    for name, vs, ve in iter_members(buf, start, n):
        if name == key:
            return vs, ve
    return None


def key_counts(buf, start, n):
    """Count top-level keys of one object, to detect duplicates."""
    out = {}
    for name, _vs, _ve in iter_members(buf, start, n):
        out[name] = out.get(name, 0) + 1
    return out


def find_path(buf, path):
    """Return (start, end) of a nested member path, or None.

    path is a tuple of object keys, e.g. ("message", "usage", "cost").
    Every prefix must be an object.
    """
    n = len(buf)
    i = _ws(buf, 0, n)
    if i >= n or buf[i] != 0x7B:
        return None
    start, end = i, skip_value(buf, i, n)
    for depth, key in enumerate(path):
        span = find_member(buf, start, end, key)
        if span is None:
            return None
        vs, ve = span
        if depth == len(path) - 1:
            return vs, ve
        j = _ws(buf, vs, n)
        if j >= n or buf[j] != 0x7B:
            return None
        start, end = j, ve
    return None
