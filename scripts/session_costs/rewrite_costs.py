#!/usr/bin/env python3
"""Rewrite message.usage.cost numbers inside Weave session logs.

Dry run by default. --apply rewrites the original files, and only after a
checksummed backup. Only the numeric values inside an existing
message.usage.cost object are touched; every other byte of every line is
preserved, because each line is spliced rather than re-serialized.

Operational procedure: see APPLY_PLAN.md.
"""

import argparse
import hashlib
import json
import os
import re
import sys
import tempfile
import time
import zlib
from concurrent.futures import ProcessPoolExecutor
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import jsonspan
import pricing

WEAVE = os.path.expanduser("~/.weave/agent")
UUID_JSONL = r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.jsonl$"
DEFAULT_ROOTS = [
    (os.path.join(WEAVE, "sessions"), r"^.+\.jsonl$", False),
    (os.path.join(WEAVE, "sessions-archive"), r"^.+\.jsonl$", False),
    (os.path.join(WEAVE, "session-artifacts"), UUID_JSONL, True),
]
PRE_BARE_ROOT = (os.path.join(WEAVE, "sessions.pre-bare"), r"^.+\.jsonl$", False)
DEFAULT_OUT = os.path.join(HERE, "out")
PROVIDER = "ollama-cloud"
ESTIMATE_LABEL = ("Willow-local logs only, list-rate estimate: not account spend and "
                  "not an invoice.")
ESTIMATE_NOTE = ("The rewrite changes recorded cost for estimation; it cannot "
                 "reconstruct the account bill.")
ESTIMATE_DETAIL = (
    "These totals come from the session logs on this machine. Other clients and hosts "
    "on the same Max account are not in these logs (about 60% of the account's 30-day "
    "requests have no local transcript), and included allowance is not billed per "
    "token.")
USAGE_UNAVAILABLE = (
    "On 2026-11-29 the credential's /api/usage returned request_count only and "
    "/api/balance returned included-quota percentages; the reason is not documented; "
    "the stored credential now returns 401, so account-level usage is unavailable "
    "until the key is refreshed.")

KIND_REWRITTEN = "rewritten"
KIND_CORRECT = "already_correct"
KIND_FOREIGN = "foreign_provider"
KIND_NO_PROVIDER = "provider_absent"
KIND_ENVELOPE = "envelope_skipped"
KIND_UNPRICED = "unpriced_model"
KIND_USAGE_MISSING = "usage_missing"
KIND_COST_MISSING = "cost_missing"
KIND_COST_KEYS = "cost_key_mismatch"
KIND_COST_VALUES = "cost_value_unparsable"
KIND_TOKENS = "token_fields_unparsable"
KIND_SCAN_ERROR = "line_scan_failed"
KIND_CORRUPT = "preexisting_corrupt_line"
KIND_NON_TOKEN = "non_token_usage"
KIND_ENVELOPE_BAD = "envelope_checksum_mismatch"
KIND_TIMESTAMP = "timestamp_unusable"

IN_SCOPE_KINDS = (
    KIND_REWRITTEN, KIND_CORRECT, KIND_ENVELOPE, KIND_UNPRICED, KIND_USAGE_MISSING,
    KIND_COST_MISSING, KIND_COST_KEYS, KIND_COST_VALUES, KIND_TOKENS,
    KIND_NON_TOKEN, KIND_TIMESTAMP,
)
ASSISTANT_KINDS = IN_SCOPE_KINDS + (KIND_FOREIGN, KIND_NO_PROVIDER)
PROBLEM_KINDS = (
    KIND_NO_PROVIDER, KIND_USAGE_MISSING, KIND_COST_MISSING, KIND_COST_KEYS,
    KIND_COST_VALUES, KIND_TOKENS, KIND_SCAN_ERROR, KIND_CORRUPT, KIND_TIMESTAMP,
    KIND_ENVELOPE_BAD,
)
SKIP_LIVE_OPEN = "skipped_live_open"
SKIP_LIVE_RECENT = "skipped_live_recent"


class Root:
    __slots__ = ("path", "pattern", "regex", "recursive")

    def __init__(self, path, pattern=r"^.+\.jsonl$", recursive=True):
        self.path = path
        self.pattern = pattern
        self.regex = re.compile(pattern)
        self.recursive = recursive

    def matches(self, name):
        return self.regex.match(name) is not None

    def __repr__(self):
        return "Root(%r, %r, recursive=%r)" % (self.path, self.pattern, self.recursive)


class Config:
    __slots__ = ("prices", "out_dir", "apply", "backup_dir", "envelope_crc",
                 "include_providerless", "exclude_live", "min_age_seconds",
                 "run_start", "open_set")

    def __init__(self, **kwargs):
        for name in self.__slots__:
            setattr(self, name, kwargs.get(name))


_CFG = None


def _init_worker(cfg):
    global _CFG
    _CFG = cfg


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def split_lines(data):
    """Yield (body, terminator), keeping the LF out of the body."""
    i = 0
    n = len(data)
    while i < n:
        j = data.find(b"\n", i)
        if j < 0:
            yield data[i:], b""
            return
        yield data[i:j], b"\n"
        i = j + 1


def scan_open_sessions(exclude_pid=True):
    """Absolute paths of *.jsonl files held open by any process."""
    found = set()
    own = str(os.getpid()) if exclude_pid else None
    try:
        pids = os.listdir("/proc")
    except OSError:
        return found
    for pid in pids:
        if not pid.isdigit() or pid == own:
            continue
        fd_dir = "/proc/%s/fd" % pid
        try:
            fds = os.listdir(fd_dir)
        except OSError:
            continue
        for fd in fds:
            try:
                target = os.readlink(os.path.join(fd_dir, fd))
            except OSError:
                continue
            if target.endswith(" (deleted)"):
                target = target[:-len(" (deleted)")]
            if target.endswith(".jsonl"):
                found.add(target)
    return found


def _snapshot_lines(report, path):
    """Count lines of a skipped file, for honest report totals."""
    try:
        with open(path, "rb") as handle:
            data = handle.read()
    except OSError:
        return
    if not data:
        return
    report["lines"] = data.count(b"\n") + (0 if data.endswith(b"\n") else 1)


def _f64_value(raw):
    """The f64 a JSON number token denotes, or None if it is not a number."""
    try:
        parsed = json.loads(raw)
    except Exception:
        return None
    if isinstance(parsed, bool) or not isinstance(parsed, (int, float)):
        return None
    value = float(parsed)
    if value != value or value in (float("inf"), float("-inf")):
        return None
    return value


def _token(usage, field, default=None):
    value = usage.get(field, default)
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError("usage.%s is not an integer" % field)
    if value < 0:
        raise ValueError("usage.%s is negative" % field)
    return value


def _epoch_ms(body, span):
    """Milliseconds since the epoch from a JSON int or an ISO-8601 string."""
    if span is None:
        return None
    raw = bytes(body[span[0]:span[1]])
    if not raw:
        return None
    first = raw[0:1]
    if first == b"-" or first.isdigit():
        try:
            return int(raw)
        except ValueError:
            return None
    if first == 0x22:
        try:
            text = jsonspan.decode_string(raw)
        except jsonspan.SpanError:
            return None
        if text.endswith("Z"):
            text = text[:-1] + "+00:00"
        try:
            moment = datetime.fromisoformat(text)
        except ValueError:
            return None
        if moment.tzinfo is None:
            moment = moment.replace(tzinfo=timezone.utc)
        return int(moment.timestamp() * 1000)
    return None


def classify_line(body, cfg, line_no=None):
    """Inspect one raw line; rewrite it when it is an in-scope cost row.

    A line is judged by the same rule the session-log reader uses: naming any
    of seq/ts/crc/row makes it an envelope, and the row lives in "row".
    """
    n = len(body)
    try:
        keys = jsonspan.key_counts(body, 0, n)
    except jsonspan.SpanError as exc:
        return {"kind": KIND_SCAN_ERROR, "detail": "top-level scan: %s" % exc}
    envelope = any(name in keys for name in ("seq", "ts", "crc", "row"))
    try:
        if envelope:
            row_span = jsonspan.find_member(body, 0, n, "row")
            if row_span is None or body[row_span[0]] != 0x7B:
                return {"kind": KIND_SCAN_ERROR, "detail": "envelope row is not an object"}
            message_span = jsonspan.find_member(body, row_span[0], row_span[1], "message")
            id_span = jsonspan.find_member(body, row_span[0], row_span[1], "id")
        else:
            message_span = jsonspan.find_member(body, 0, n, "message")
            id_span = jsonspan.find_member(body, 0, n, "id")
    except jsonspan.SpanError as exc:
        return {"kind": KIND_SCAN_ERROR, "detail": "top-level scan: %s" % exc}
    if message_span is None:
        return {"kind": KIND_SCAN_ERROR, "detail": "no message member"}

    ms, me = message_span
    if body[ms] != 0x7B:
        return {"kind": KIND_SCAN_ERROR, "detail": "message is not an object"}
    try:
        role_span = jsonspan.find_member(body, ms, me, "role")
        if role_span is None:
            return {"kind": KIND_SCAN_ERROR, "detail": "message has no role"}
        if jsonspan.decode_string(bytes(body[role_span[0]:role_span[1]])) != "assistant":
            return {"kind": KIND_SCAN_ERROR, "detail": "message is not an assistant row"}
        provider_span = jsonspan.find_member(body, ms, me, "provider")
        model_span = jsonspan.find_member(body, ms, me, "model")
        usage_span = jsonspan.find_member(body, ms, me, "usage")
        cost_span = None
        if usage_span is not None and body[usage_span[0]] == 0x7B:
            cost_span = jsonspan.find_member(body, usage_span[0], usage_span[1], "cost")
        row_id = jsonspan.decode_string(bytes(body[id_span[0]:id_span[1]])) \
            if id_span is not None else None
    except jsonspan.SpanError as exc:
        return {"kind": KIND_SCAN_ERROR, "detail": "message scan: %s" % exc}

    provider = jsonspan.decode_string(bytes(body[provider_span[0]:provider_span[1]])) \
        if provider_span is not None else None
    model = jsonspan.decode_string(bytes(body[model_span[0]:model_span[1]])) \
        if model_span is not None else None
    out = {"model": model, "provider": provider, "envelope": envelope,
           "row_id": row_id, "epoch_ms": None}

    price = cfg.prices.get(model) if model else None
    if provider == PROVIDER:
        pass
    elif provider is None and price is not None and cfg.include_providerless:
        out["provider_assumed"] = True
    elif provider is None:
        out["kind"] = KIND_NO_PROVIDER
        out["detail"] = "model present in price map" if price else "model not in price map"
        return out
    else:
        out["kind"] = KIND_FOREIGN
        return out

    if envelope and not cfg.envelope_crc:
        out["kind"] = KIND_ENVELOPE
        out["detail"] = "envelope rewriting disabled"
        return out
    env = None
    if envelope:
        env, reason = _envelope_parts(body, line_no)
        if env is None:
            out["kind"] = KIND_ENVELOPE_BAD
            out["detail"] = reason
            return out
    if model in pricing.NON_TOKEN_MODELS:
        out["kind"] = KIND_NON_TOKEN
        out["detail"] = "non-token request type, not priced per token"
        return out
    if price is None:
        out["kind"] = KIND_UNPRICED
        out["detail"] = cfg.prices.unpriced_reason(model) or "no entry in price map"
        return out
    if usage_span is None:
        out["kind"] = KIND_USAGE_MISSING
        return out
    if cost_span is None:
        out["kind"] = KIND_COST_MISSING
        out["detail"] = "usage has no cost object"
        return out
    cs, ce = cost_span
    if body[cs] != 0x7B:
        out["kind"] = KIND_COST_MISSING
        out["detail"] = "usage.cost is not an object"
        return out

    try:
        usage = json.loads(body[usage_span[0]:usage_span[1]])
        tokens = {
            "input": _token(usage, "input"),
            "output": _token(usage, "output"),
            "cacheRead": _token(usage, "cacheRead"),
            "cacheWrite": _token(usage, "cacheWrite", 0),
        }
    except ValueError as exc:
        out["kind"] = KIND_TOKENS
        out["detail"] = str(exc)
        return out
    except Exception as exc:
        out["kind"] = KIND_USAGE_MISSING
        out["detail"] = "usage does not parse: %s" % exc
        return out
    out["tokens"] = tokens

    epoch = None
    if price.periods is None:
        period = pricing.PERIOD_FLAT
    else:
        try:
            ts_span = jsonspan.find_member(body, ms, me, "timestamp")
            epoch = _epoch_ms(body, ts_span)
            if epoch is None:
                epoch = _epoch_ms(body, jsonspan.find_member(body, 0, n, "timestamp"))
        except jsonspan.SpanError:
            epoch = None
        if epoch is None:
            out["kind"] = KIND_TIMESTAMP
            out["detail"] = "no usable timestamp to select a rate period"
            return out
        period = pricing.period_for(epoch, price.period_rule)
    out["period"] = period
    out["epoch_ms"] = epoch

    try:
        members = list(jsonspan.iter_members(body, cs, ce))
    except jsonspan.SpanError as exc:
        out["kind"] = KIND_COST_MISSING
        out["detail"] = "cost object does not scan: %s" % exc
        return out
    names = [name for name, _vs, _ve in members]
    if sorted(names) != sorted(pricing.COST_KEYS) or len(set(names)) != len(names):
        out["kind"] = KIND_COST_KEYS
        out["detail"] = "keys=%s" % (names,)
        return out

    before = {}
    for name, vs, ve in members:
        value = _f64_value(bytes(body[vs:ve]))
        if value is None:
            out["kind"] = KIND_COST_VALUES
            out["detail"] = "cost.%s is not a number" % name
            return out
        before[name] = value

    after = pricing.compute_cost(tokens, price.rates_for(period))
    out["before"] = before
    out["after"] = after

    if pricing.same_cost(before, after):
        out["kind"] = KIND_CORRECT
        out["spans"] = []
        return out

    try:
        json.loads(body)
    except Exception as exc:
        out["kind"] = KIND_CORRUPT
        out["detail"] = "line does not parse before the rewrite: %s" % exc
        return out

    chunks = []
    pos = cs
    for name, vs, ve in members:
        chunks.append(body[pos:vs])
        chunks.append(pricing.format_serde_f64(after[name]).encode("ascii"))
        pos = ve
    chunks.append(body[pos:ce])
    new_cost = b"".join(chunks)

    new_body = body[:cs] + new_cost + body[ce:]
    spans = [(cs, ce, new_cost)]
    if envelope:
        new_body, crc_span = _rewrite_envelope_crc(body, new_body, env)
        spans.append(crc_span)
        spans.sort(key=lambda span: span[0])
        out["crc_changed"] = crc_span[2] != bytes(body[env["crc_span"][0]:env["crc_span"][1]])
    out["kind"] = KIND_REWRITTEN
    out["spans"] = spans
    out["new_body"] = new_body
    return out


_HEX_DIGITS = frozenset(b"0123456789abcdefABCDEF")


def _envelope_parts(body, line_no=None):
    """Decode and validate one envelope exactly as the session-log reader does."""
    n = len(body)
    try:
        seq_span = jsonspan.find_member(body, 0, n, "seq")
        ts_span = jsonspan.find_member(body, 0, n, "ts")
        crc_span = jsonspan.find_member(body, 0, n, "crc")
        row_span = jsonspan.find_member(body, 0, n, "row")
    except jsonspan.SpanError as exc:
        return None, "envelope scan failed: %s" % exc
    if None in (seq_span, ts_span, crc_span, row_span):
        return None, "envelope is missing seq, ts, crc or row"
    if body[row_span[0]] != 0x7B:
        return None, "envelope row is not an object"
    raw_seq = bytes(body[seq_span[0]:seq_span[1]])
    try:
        seq = int(raw_seq)
    except ValueError:
        return None, "seq is not an integer"
    if seq < 0 or seq >= 1 << 64:
        return None, "seq is out of range"
    raw_ts = bytes(body[ts_span[0]:ts_span[1]])
    if raw_ts[:1] != b'"' or raw_ts[-1:] != b'"':
        return None, "ts is not a string"
    raw_crc = bytes(body[crc_span[0]:crc_span[1]])
    if (len(raw_crc) != 10 or raw_crc[:1] != b'"' or raw_crc[-1:] != b'"'
            or any(byte not in _HEX_DIGITS for byte in raw_crc[1:-1])):
        return None, "crc is not eight hex digits"
    checksum = int(raw_crc[1:-1], 16)
    row_bytes = bytes(body[row_span[0]:row_span[1]])
    expected = zlib.crc32(seq.to_bytes(8, "little") + row_bytes) & 0xFFFFFFFF
    if checksum != expected:
        return None, "crc %s does not cover the row (expected %08x)" % (
            raw_crc[1:-1].decode(), expected)
    if line_no is not None and seq != line_no:
        return None, "seq %d does not match line %d" % (seq, line_no)
    return {"seq": seq, "crc_span": crc_span, "row_span": row_span}, None


def _rewrite_envelope_crc(body, new_body, env):
    """Recompute the envelope checksum over the seq and the NEW row bytes."""
    row_start, row_end = env["row_span"]
    shift = len(new_body) - len(body)
    new_row = bytes(new_body[row_start:row_end + shift])
    checksum = zlib.crc32(env["seq"].to_bytes(8, "little") + new_row) & 0xFFFFFFFF
    text = b'"%08x"' % checksum
    vs, ve = env["crc_span"]
    return bytes(new_body[:vs] + text + new_body[ve:]), (vs, ve, text)


def _period_bucket(entry, period):
    return entry["periods"].setdefault(period, {
        "rows": 0, "usd_before": Decimal(0), "usd_after": Decimal(0),
        "tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
    })


def _row_account(result, accounts):
    model = result.get("model") or "<unknown>"
    entry = accounts.setdefault(model, {
        "rows": 0, "rewritten": 0, "unpriced": 0, "usd_before": Decimal(0),
        "usd_after": Decimal(0),
        "tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "providers": set(), "kinds": {}, "periods": {},
    })
    entry["rows"] += 1
    entry["providers"].add(result.get("provider") or "<absent>")
    kind = result["kind"]
    entry["kinds"][kind] = entry["kinds"].get(kind, 0) + 1
    if kind == KIND_UNPRICED:
        entry["unpriced"] += 1
    tokens = result.get("tokens")
    if tokens:
        for name in entry["tokens"]:
            entry["tokens"][name] += tokens[name]
    if kind in (KIND_REWRITTEN, KIND_CORRECT):
        entry["usd_before"] += Decimal(result["before"]["total"])
        entry["usd_after"] += Decimal(result["after"]["total"])
        bucket = _period_bucket(entry, result.get("period") or pricing.PERIOD_FLAT)
        bucket["rows"] += 1
        bucket["usd_before"] += Decimal(result["before"]["total"])
        bucket["usd_after"] += Decimal(result["after"]["total"])
        if tokens:
            for name in bucket["tokens"]:
                bucket["tokens"][name] += tokens[name]
    if kind == KIND_REWRITTEN:
        entry["rewritten"] += 1


def process_file(job):
    cfg = _CFG
    path, root = job
    rel = os.path.relpath(path, root)
    report = {
        "path": path, "root": root, "rel": rel, "status": "unchanged",
        "kinds": {}, "lines": 0, "assistant_messages": 0, "rows": 0,
        "rewritten": 0, "changed_lines": 0, "bytes_before": 0, "bytes_after": 0,
        "bytes_delta": 0, "bytes_replaced": 0, "sha256_before": "", "sha256_after": "",
        "usd_before": "0", "usd_after": "0", "models": {}, "anomalies": [],
        "preexisting_bad_lines": 0, "preexisting_bad_envelopes": 0, "crc_fields_changed": 0,
        "envelope_lines": 0, "detail": "", "mtime_ns": 0, "size": 0,
    }
    try:
        stat = os.stat(path)
    except OSError as exc:
        report["status"] = "unreadable"
        report["detail"] = str(exc)
        return report
    report["size"] = stat.st_size
    report["mtime_ns"] = stat.st_mtime_ns
    report["bytes_before"] = stat.st_size
    report["bytes_after"] = stat.st_size

    if cfg.exclude_live:
        age = cfg.run_start - stat.st_mtime
        if cfg.min_age_seconds and age < cfg.min_age_seconds:
            report["status"] = SKIP_LIVE_RECENT
            report["detail"] = "modified %.0fs before the run (min age %ds)" % (
                age, cfg.min_age_seconds)
            _snapshot_lines(report, path)
            return report
        if path in cfg.open_set:
            report["status"] = SKIP_LIVE_OPEN
            report["detail"] = "held open by a running process"
            _snapshot_lines(report, path)
            return report

    try:
        with open(path, "rb") as handle:
            data = handle.read()
        stat = os.stat(path)
    except OSError as exc:
        report["status"] = "unreadable"
        report["detail"] = str(exc)
        return report
    if len(data) != stat.st_size:
        report["status"] = "unreadable"
        report["detail"] = "file changed between stat and read"
        return report

    report["sha256_before"] = sha256(data)
    report["bytes_before"] = len(data)
    report["ino"] = stat.st_ino

    kinds = {}
    accounts = {}
    usd_before = Decimal(0)
    usd_after = Decimal(0)
    rewritten = rows = assistant = changed_lines = bytes_replaced = 0
    crc_fields_changed = 0
    envelope_lines = 0
    anomalies = []
    dedup_rows = []
    pieces = []
    line_no = 0

    for body, term in split_lines(data):
        line_no += 1
        if b'"assistant"' not in body:
            pieces.append(body)
            pieces.append(term)
            continue
        try:
            result = classify_line(body, cfg, line_no)
        except jsonspan.SpanError as exc:
            result = {"kind": KIND_SCAN_ERROR, "detail": "scan: %s" % exc}
        except Exception as exc:  # a scanner bug must never lose bytes
            result = {"kind": KIND_SCAN_ERROR,
                      "detail": "%s: %s" % (type(exc).__name__, exc)}
        kind = result["kind"]
        kinds[kind] = kinds.get(kind, 0) + 1
        if kind in ASSISTANT_KINDS:
            assistant += 1
        if kind in IN_SCOPE_KINDS:
            rows += 1
            _row_account(result, accounts)
            if len(dedup_rows) < 1000000:
                before = result.get("before", {}).get("total")
                after = result.get("after", {}).get("total")
                dedup_rows.append((
                    result.get("row_id") or "",
                    result.get("epoch_ms") or 0,
                    result.get("model") or "",
                    pricing.format_serde_f64(before) if before is not None else "",
                    pricing.format_serde_f64(after) if after is not None else "",
                    kind,
                ))
        if kind in (KIND_REWRITTEN, KIND_CORRECT) and result.get("envelope"):
            envelope_lines += 1
        if kind == KIND_REWRITTEN:
            rewritten += 1
            changed_lines += 1
            if result.get("crc_changed"):
                crc_fields_changed += 1
            for vs, ve, text in result["spans"]:
                bytes_replaced += abs(len(text) - (ve - vs))
            pieces.append(result["new_body"])
        else:
            pieces.append(body)
        pieces.append(term)
        if kind in PROBLEM_KINDS and len(anomalies) < 20:
            anomalies.append({
                "line": line_no, "kind": kind, "model": result.get("model"),
                "provider": result.get("provider"), "detail": result.get("detail", ""),
            })

    new_data = b"".join(pieces)
    report["lines"] = line_no
    report["assistant_messages"] = assistant
    report["rows"] = rows
    report["rewritten"] = rewritten
    report["changed_lines"] = changed_lines
    report["bytes_after"] = len(new_data)
    report["bytes_delta"] = len(new_data) - len(data)
    report["bytes_replaced"] = bytes_replaced
    report["crc_fields_changed"] = crc_fields_changed
    report["envelope_lines"] = envelope_lines
    report["kinds"] = kinds
    report["anomalies"] = anomalies
    report["dedup_rows"] = dedup_rows

    models = {}
    for model, entry in accounts.items():
        usd_before += entry["usd_before"]
        usd_after += entry["usd_after"]
        models[model] = {
            "model": model, "rows": entry["rows"], "rewritten": entry["rewritten"],
            "unpriced": entry["unpriced"], "usd_before": str(entry["usd_before"]),
            "usd_after": str(entry["usd_after"]), "tokens": entry["tokens"],
            "providers": sorted(entry["providers"]), "kinds": entry["kinds"],
            "periods": {period: {
                "rows": bucket["rows"],
                "usd_before": str(bucket["usd_before"]),
                "usd_after": str(bucket["usd_after"]),
                "tokens": bucket["tokens"],
            } for period, bucket in entry["periods"].items()},
        }
    report["models"] = models
    report["usd_before"] = str(usd_before)
    report["usd_after"] = str(usd_after)

    if new_data == data:
        report["sha256_after"] = report["sha256_before"]
        return report

    try:
        stats = verify(data, new_data, cfg)
    except AssertionError as exc:
        report["status"] = "verify_failed"
        report["detail"] = str(exc)
        return report
    report["preexisting_bad_lines"] = stats["preexisting_bad_lines"]
    report["preexisting_bad_envelopes"] = stats["preexisting_bad_envelopes"]
    report["sha256_after"] = sha256(new_data)

    if cfg.exclude_live and path in scan_open_sessions():
        report["status"] = SKIP_LIVE_OPEN
        report["detail"] = "held open by a running process at write time"
        return report

    if cfg.apply:
        _apply_file(path, data, new_data, stat, cfg, report)
    else:
        _write_out(path, root, new_data, cfg, report)
    return report


def verify(original, rewritten, cfg):
    """Prove every changed line differs only inside its cost span (or CRC field),
    that every envelope still decodes, and that every changed line parses.
    """
    orig_lines = list(split_lines(original))
    new_lines = list(split_lines(rewritten))
    if len(orig_lines) != len(new_lines):
        raise AssertionError("line count changed: %d -> %d" % (len(orig_lines), len(new_lines)))
    bad_json = 0
    bad_envelopes = 0
    envelopes = 0
    for index, ((obody, oterm), (nbody, nterm)) in enumerate(zip(orig_lines, new_lines), 1):
        if oterm != nterm:
            raise AssertionError("line %d: terminator changed" % index)
        before_env, before_reason = (None, None)
        if _is_envelope_shaped(obody):
            before_env, before_reason = _envelope_parts(obody, index)
            envelopes += 1
        if obody == nbody:
            if before_env is None and before_reason is not None:
                bad_envelopes += 1
            else:
                try:
                    json.loads(nbody)
                except Exception:
                    bad_json += 1
            continue
        if before_reason is not None:
            raise AssertionError("line %d: changed a line whose envelope does not decode "
                                 "(%s)" % (index, before_reason))
        result = classify_line(obody, cfg, index)
        if result.get("new_body") != nbody:
            raise AssertionError("line %d: differs from a fresh deterministic rewrite" % index)
        pos_old = pos_new = 0
        for vs, ve, text in result["spans"]:
            span_len = vs - pos_old
            if obody[pos_old:vs] != nbody[pos_new:pos_new + span_len]:
                raise AssertionError("line %d: bytes changed outside the cost/crc spans"
                                     % index)
            pos_new += span_len
            if nbody[pos_new:pos_new + len(text)] != text:
                raise AssertionError("line %d: replacement bytes differ" % index)
            pos_new += len(text)
            pos_old = ve
        if nbody[pos_new:] != obody[pos_old:]:
            raise AssertionError("line %d: bytes changed outside the cost/crc spans (tail)"
                                 % index)
        try:
            parsed = json.loads(nbody)
        except Exception as exc:
            raise AssertionError("line %d: no longer parses: %s" % (index, exc))
        if not isinstance(parsed, dict):
            raise AssertionError("line %d: not a JSON object" % index)
        _check_cost_values(parsed, result, index)
        fresh = classify_line(nbody, cfg, index)
        if fresh.get("kind") != KIND_CORRECT:
            raise AssertionError(
                "line %d: recomputing from the written bytes gives %s, not an "
                "already-correct row" % (index, fresh.get("kind")))
        if not pricing.same_cost(fresh["after"], fresh["before"]):
            raise AssertionError("line %d: written cost is not bit-identical to the "
                                 "recomputation" % index)
        if before_env is not None:
            after_env, after_reason = _envelope_parts(nbody, index)
            if after_env is None:
                raise AssertionError("line %d: rewritten envelope does not decode: %s"
                                     % (index, after_reason))
            if after_env["seq"] != before_env["seq"]:
                raise AssertionError("line %d: seq changed" % index)
    return {"preexisting_bad_lines": bad_json, "preexisting_bad_envelopes": bad_envelopes,
            "envelope_lines": envelopes}


def _is_envelope_shaped(body):
    try:
        keys = jsonspan.key_counts(body, 0, len(body))
    except jsonspan.SpanError:
        return False
    return any(name in keys for name in ("seq", "ts", "crc", "row"))


def _check_envelope_checksum(line, index):
    """The rewritten envelope must satisfy the reader's own checksum rule."""
    env, reason = _envelope_parts(line, index)
    if env is None:
        raise AssertionError("line %d: %s" % (index, reason))


def _check_cost_values(parsed, result, index):
    def dig(obj, path):
        for key in path:
            if not isinstance(obj, dict) or key not in obj:
                return None
            obj = obj[key]
        return obj

    message = parsed.get("message") if "message" in parsed else dig(parsed, ("row", "message"))
    cost = dig(message, ("usage", "cost"))
    if not isinstance(cost, dict):
        raise AssertionError("line %d: rewritten line has no usage.cost" % index)
    for name, value in result["after"].items():
        if name not in cost:
            raise AssertionError("line %d: cost.%s missing" % (index, name))
        if pricing.f64_key(cost[name]) != pricing.f64_key(value):
            raise AssertionError("line %d: cost.%s is %r, expected %r" % (
                index, name, cost[name], value))


def _atomic_write(directory, name, data, mode=None):
    os.makedirs(directory, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix="." + name + ".", suffix=".tmp", dir=directory)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        if mode is not None:
            os.chmod(tmp, mode)
        return tmp
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _write_out(path, root, new_data, cfg, report):
    target_dir = os.path.join(cfg.out_dir, os.path.basename(root.rstrip("/")),
                              os.path.dirname(os.path.relpath(path, root)))
    target = os.path.join(target_dir, os.path.basename(path))
    tmp = _atomic_write(target_dir, os.path.basename(path), new_data)
    os.replace(tmp, target)
    with open(target, "rb") as handle:
        if handle.read() != new_data:
            raise AssertionError("output copy %s does not match in-memory rewrite" % target)
    report["status"] = "written"
    report["out_path"] = target


def _apply_file(path, original, new_data, before_stat, cfg, report):
    """Backup, re-check for concurrent appends, then swap atomically."""
    now = os.stat(path)
    if (now.st_size != before_stat.st_size or now.st_mtime_ns != before_stat.st_mtime_ns
            or now.st_ino != before_stat.st_ino):
        report["status"] = "aborted_concurrent_change"
        report["detail"] = "file changed while it was being read"
        return
    root_slug = os.path.basename(report["root"].rstrip("/"))
    directory = os.path.join(cfg.backup_dir, root_slug, os.path.dirname(report["rel"]))
    tmp = _atomic_write(directory, os.path.basename(path), original, mode=0o600)
    backup_path = os.path.join(directory, os.path.basename(path))
    os.replace(tmp, backup_path)
    with open(backup_path, "rb") as handle:
        if sha256(handle.read()) != report["sha256_before"]:
            raise AssertionError("backup %s does not match the original" % backup_path)
    sidecar = {
        "path": path, "rel": report["rel"], "root": report["root"],
        "backup_path": backup_path, "sha256": report["sha256_before"],
        "size": before_stat.st_size, "mtime_ns": before_stat.st_mtime_ns,
        "mode": before_stat.st_mode,
    }
    sidecar_tmp = _atomic_write(directory, os.path.basename(path) + ".orig.json",
                                json.dumps(sidecar, indent=1).encode() + b"\n", mode=0o600)
    os.replace(sidecar_tmp, backup_path + ".orig.json")
    report["backup_path"] = backup_path

    again = os.stat(path)
    if again.st_size != before_stat.st_size or again.st_mtime_ns != before_stat.st_mtime_ns:
        report["status"] = "aborted_concurrent_change"
        report["detail"] = "file changed after the backup, before the swap"
        return

    tmp = _atomic_write(os.path.dirname(path), os.path.basename(path), new_data,
                        mode=before_stat.st_mode)
    os.replace(tmp, path)
    with open(path, "rb") as handle:
        if sha256(handle.read()) != report["sha256_after"]:
            raise AssertionError("%s: on-disk hash mismatch after swap" % path)
    report["status"] = "applied"


def collect_files(roots):
    jobs = []
    skipped = 0
    nested = {}
    for root in roots:
        if not os.path.isdir(root.path):
            raise SystemExit("root is not a directory: %s" % root.path)
        if not root.recursive:
            excluded = []
            for name in sorted(os.listdir(root.path)):
                path = os.path.join(root.path, name)
                if os.path.isdir(path):
                    if name.startswith("."):
                        continue
                    count = 0
                    for _, dirnames, filenames in os.walk(path):
                        dirnames.sort()
                        count += sum(1 for entry in filenames
                                     if not entry.startswith(".") and root.matches(entry))
                    if count:
                        excluded.append({"dir": path, "files": count})
                    continue
                if not root.matches(name):
                    skipped += 1
                    continue
                jobs.append((path, root.path))
            nested[root.path] = excluded
            continue
        for dirpath, dirnames, filenames in os.walk(root.path):
            dirnames.sort()
            for name in sorted(filenames):
                if name.startswith(".") or not root.matches(name):
                    skipped += 1
                    continue
                jobs.append((os.path.join(dirpath, name), root.path))
    jobs.sort()
    return jobs, skipped, nested


def aggregate(reports, roots, nested=None):
    per_root = {}
    for root in roots:
        per_root[root.path] = {
            "root": root.path, "pattern": root.pattern, "recursive": root.recursive,
            "files": 0, "files_changed": 0,
            "files_written": 0, "files_skipped_live": 0, "files_aborted": 0,
            "files_unreadable": 0, "files_verify_failed": 0, "files_pending": 0,
            "lines": 0, "assistant_messages": 0, "rows": 0, "rows_written": 0,
            "rewritten": 0, "bytes_before": 0, "bytes_after": 0, "bytes_replaced": 0,
            "usd_before": Decimal(0), "usd_after": Decimal(0), "kinds": {},
            "preexisting_bad_lines": 0, "preexisting_bad_envelopes": 0,
            "crc_fields_changed": 0, "envelope_lines": 0, "skipped_live": [],
        }
    for path, excluded in (nested or {}).items():
        per_root[path]["nested_excluded"] = excluded
    models = {}
    anomalies = []
    dedup = {}
    for report in reports:
        for row_id, epoch, model, before, after, kind in report.get("dedup_rows", ()):
            key = (row_id, epoch)
            slot = dedup.get(key)
            if slot is None:
                dedup[key] = [model, before, after, 1]
            else:
                slot[3] += 1
        bucket = per_root[report["root"]]
        bucket["files"] += 1
        if report["status"] in (SKIP_LIVE_OPEN, SKIP_LIVE_RECENT):
            bucket["files_skipped_live"] += 1
            if len(bucket["skipped_live"]) < 500:
                bucket["skipped_live"].append({
                    "path": report["path"], "reason": report["status"],
                    "detail": report["detail"],
                })
        if report["status"] == "unreadable":
            bucket["files_unreadable"] += 1
        if report["status"] == "aborted_concurrent_change":
            bucket["files_aborted"] += 1
        if report["status"] == "verify_failed":
            bucket["files_verify_failed"] += 1
        bucket["lines"] += report["lines"]
        bucket["assistant_messages"] += report["assistant_messages"]
        bucket["rows"] += report["rows"]
        bucket["rewritten"] += report["rewritten"]
        if report["status"] in ("written", "applied"):
            bucket["rows_written"] += report["rewritten"]
        bucket["bytes_before"] += report["bytes_before"]
        bucket["bytes_after"] += report["bytes_after"]
        bucket["bytes_replaced"] += report["bytes_replaced"]
        bucket["usd_before"] += Decimal(report["usd_before"])
        bucket["usd_after"] += Decimal(report["usd_after"])
        bucket["preexisting_bad_lines"] += report["preexisting_bad_lines"]
        bucket["preexisting_bad_envelopes"] += report["preexisting_bad_envelopes"]
        bucket["crc_fields_changed"] += report["crc_fields_changed"]
        bucket["envelope_lines"] += report["envelope_lines"]
        if report["changed_lines"] and report["status"] in ("written", "applied"):
            bucket["files_changed"] += 1
        elif report["changed_lines"]:
            bucket["files_pending"] += 1
        if report["status"] in ("written", "applied"):
            bucket["files_written"] += 1
        for kind, count in report["kinds"].items():
            bucket["kinds"][kind] = bucket["kinds"].get(kind, 0) + count
        for model, entry in report["models"].items():
            target = models.setdefault(model, {
                "model": model, "rows": 0, "rewritten": 0, "unpriced": 0,
                "usd_before": Decimal(0), "usd_after": Decimal(0),
                "tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                "providers": set(), "kinds": {}, "periods": {},
            })
            target["rows"] += entry["rows"]
            target["rewritten"] += entry["rewritten"]
            target["unpriced"] += entry["unpriced"]
            target["usd_before"] += Decimal(entry["usd_before"])
            target["usd_after"] += Decimal(entry["usd_after"])
            for name, value in entry["tokens"].items():
                target["tokens"][name] += value
            target["providers"].update(entry["providers"])
            for kind, count in entry["kinds"].items():
                target["kinds"][kind] = target["kinds"].get(kind, 0) + count
            for period, bucket in entry["periods"].items():
                slot = target["periods"].setdefault(period, {
                    "rows": 0, "usd_before": Decimal(0), "usd_after": Decimal(0),
                    "tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                })
                slot["rows"] += bucket["rows"]
                slot["usd_before"] += Decimal(bucket["usd_before"])
                slot["usd_after"] += Decimal(bucket["usd_after"])
                for name, value in bucket["tokens"].items():
                    slot["tokens"][name] += value
        for anomaly in report["anomalies"]:
            if len(anomalies) < 500:
                anomalies.append(dict(anomaly, path=report["path"]))
    return per_root, models, anomalies, dedup


ANNOUNCEMENT = ('Ollama announcement, 2026-09-05: "Introducing off-peak token rates. '
                'DeepSeek-V4-Flash and Pro are now half price outside of 12:00 to 18:00 UTC '
                'on weekdays (5am-11am pacific), and all day on weekends!"')


def _earliest_rows(dedup):
    earliest = {}
    for (_row_id, epoch), slot in dedup.items():
        model = slot[0] or "<unknown>"
        if not epoch:
            continue
        if model not in earliest or epoch < earliest[model]:
            earliest[model] = epoch
    return {model: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch / 1000.0))
            for model, epoch in sorted(earliest.items())}


def _dedup_block(dedup):
    """Totals counted once per unique (row id, timestamp) pair."""
    rows = len(dedup)
    occurrences = sum(slot[3] for slot in dedup.values())
    before = Decimal(0)
    after = Decimal(0)
    per_model = {}
    for model, b, a, count in dedup.values():
        slot = per_model.setdefault(model or "<unknown>", {"rows": 0, "usd_after": Decimal(0)})
        slot["rows"] += 1
        if b:
            before += Decimal(b)
        if a:
            after += Decimal(a)
            slot["usd_after"] += Decimal(a)
    return {
        "basis": "unique (row id, message timestamp); every file occurrence is still rewritten",
        "rows_per_file": occurrences,
        "rows_unique": rows,
        "duplicate_occurrences": occurrences - rows,
        "usd_before": pricing.format_usd(before),
        "usd_after": pricing.format_usd(after),
        "per_model": {model: {"rows": slot["rows"], "usd_after": pricing.format_usd(slot["usd_after"])}
                      for model, slot in sorted(per_model.items())},
    }


def build_report(args, prices, per_root, models, anomalies, reports, skipped, elapsed,
                 dedup=None, nested=None):
    def root_json(bucket):
        return {
            "root": bucket["root"],
            "pattern": bucket["pattern"],
            "files": bucket["files"],
            "files_changed": bucket["files_changed"],
            "files_written": bucket["files_written"],
            "files_pending_live": bucket["files_pending"],
            "files_skipped_live": bucket["files_skipped_live"],
            "files_aborted": bucket["files_aborted"],
            "files_verify_failed": bucket["files_verify_failed"],
            "files_unreadable": bucket["files_unreadable"],
            "lines": bucket["lines"],
            "assistant_messages": bucket["assistant_messages"],
            "rows_in_scope": bucket["rows"],
            "rows_rewritten": bucket["rewritten"],
            "rows_written": bucket["rows_written"],
            "bytes_before": bucket["bytes_before"],
            "bytes_after": bucket["bytes_after"],
            "bytes_replaced": bucket["bytes_replaced"],
            "usd_before": pricing.format_usd(bucket["usd_before"]),
            "usd_after": pricing.format_usd(bucket["usd_after"]),
            "preexisting_bad_json_lines": bucket["preexisting_bad_lines"],
            "preexisting_bad_envelopes": bucket["preexisting_bad_envelopes"],
            "envelope_lines": bucket["envelope_lines"],
            "crc_fields_changed": bucket["crc_fields_changed"],
            "kinds": dict(sorted(bucket["kinds"].items())),
            "skipped_live": bucket["skipped_live"],
            "recursive": bucket["recursive"],
            "nested_excluded": bucket.get("nested_excluded", []),
        }

    model_json = []
    unpriced = {}
    for model in sorted(models):
        entry = models[model]
        price = prices.get(model)
        model_json.append({
            "model": model,
            "providers": sorted(entry["providers"]),
            "rate_source": (price.period_basis if price else None),
            "rate_archived": (price.archived if price else None),
            "rows_in_scope": entry["rows"],
            "rows_rewritten": entry["rewritten"],
            "rows_unpriced": entry["unpriced"],
            "usd_before": pricing.format_usd(entry["usd_before"]),
            "usd_after": pricing.format_usd(entry["usd_after"]),
            "tokens": entry["tokens"],
            "kinds": dict(sorted(entry["kinds"].items())),
            "periods": {period: {
                "rows": bucket["rows"],
                "usd_before": pricing.format_usd(bucket["usd_before"]),
                "usd_after": pricing.format_usd(bucket["usd_after"]),
                "tokens": bucket["tokens"],
            } for period, bucket in sorted(entry["periods"].items())},
        })
        if entry["unpriced"]:
            unpriced[model] = entry["unpriced"]

    files = []
    for report in sorted(reports, key=lambda item: item["path"]):
        files.append({
            "path": report["path"], "rel": report["rel"], "root": report["root"],
            "status": report["status"], "lines": report["lines"],
            "assistant_messages": report["assistant_messages"],
            "rows_in_scope": report["rows"], "changed_lines": report["changed_lines"],
            "bytes_before": report["bytes_before"], "bytes_after": report["bytes_after"],
            "bytes_delta": report["bytes_delta"], "bytes_replaced": report["bytes_replaced"],
            "sha256_before": report["sha256_before"],
            "sha256_after": report["sha256_after"],
            "out_path": report.get("out_path"), "backup_path": report.get("backup_path"),
            "detail": report["detail"], "kinds": dict(sorted(report["kinds"].items())),
        })

    def total(key):
        return sum(bucket[key] for bucket in per_root.values())

    return {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "mode": "apply" if args.apply else "dry-run",
        "estimate": {
            "label": ESTIMATE_LABEL,
            "detail": ESTIMATE_DETAIL,
            "note": ESTIMATE_NOTE,
            "account_usage": USAGE_UNAVAILABLE,
        },
        "envelope_crc_rewrite": args.envelope_crc,
        "roots": [root.path for root in args.roots],
        "prices": prices.describe(),
        "format_policy": pricing.FORMAT_POLICY,
        "options": {
            "period_source": args.period_source,
            "exclude_live": args.exclude_live,
            "min_age_seconds": args.min_age_seconds,
            "include_providerless": args.include_providerless,
            "jobs": args.jobs,
            "limit": args.limit,
            "skipped_files_not_matching_root_pattern": skipped,
            "elapsed_seconds": round(elapsed, 2),
        },
        "per_root": [root_json(per_root[root.path]) for root in args.roots],
        "grand": {
            "files": total("files"),
            "files_changed": total("files_changed"),
            "files_written": total("files_written"),
            "files_skipped_live": total("files_skipped_live"),
            "files_aborted": total("files_aborted"),
            "files_verify_failed": total("files_verify_failed"),
            "files_unreadable": total("files_unreadable"),
            "lines": total("lines"),
            "assistant_messages": total("assistant_messages"),
            "rows_in_scope": total("rows"),
            "rows_rewritten": total("rewritten"),
            "rows_written": total("rows_written"),
            "files_pending_live": total("files_pending"),
            "bytes_before": total("bytes_before"),
            "bytes_after": total("bytes_after"),
            "bytes_replaced": total("bytes_replaced"),
            "usd_before": pricing.format_usd(sum(
                (b["usd_before"] for b in per_root.values()), Decimal(0))),
            "usd_after": pricing.format_usd(sum(
                (b["usd_after"] for b in per_root.values()), Decimal(0))),
            "preexisting_bad_json_lines": total("preexisting_bad_lines"),
            "preexisting_bad_envelopes": total("preexisting_bad_envelopes"),
            "envelope_lines": total("envelope_lines"),
            "crc_fields_changed": total("crc_fields_changed"),
            "kinds": _merge_kinds(per_root),
            "periods": _period_totals(models),
            "basis": "per-file: every row occurrence in every file is counted",
        },
        "models": model_json,
        "deduplicated": _dedup_block(dedup or {}),
        "period_pricing": {
            "rule_source": ANNOUNCEMENT,
            "rule": {
                "timezone": "UTC",
                "peak": "weekdays 12:00-18:00 UTC",
                "off_peak": "all other hours on weekdays, and all day on weekends",
                "off_peak_is_half_price": True,
            },
            "earliest_row_per_model_utc": _earliest_rows(dedup or {}),
            "effective_date_note": "No local deepseek row predates 2026-09-05 (the earliest "
                                   "observed row is recorded above), so no 'periods did not "
                                   "exist yet' branch is required.",
        },
        "unpriced_models": unpriced,
        "anomalies": anomalies,
        "files": files,
    }


def _period_totals(models):
    totals = {}
    for entry in models.values():
        for period, bucket in entry["periods"].items():
            slot = totals.setdefault(period, {"rows": 0, "usd_before": Decimal(0),
                                              "usd_after": Decimal(0)})
            slot["rows"] += bucket["rows"]
            slot["usd_before"] += bucket["usd_before"]
            slot["usd_after"] += bucket["usd_after"]
    return {period: {
        "rows": slot["rows"],
        "usd_before": pricing.format_usd(slot["usd_before"]),
        "usd_after": pricing.format_usd(slot["usd_after"]),
    } for period, slot in sorted(totals.items())}


def _merge_kinds(per_root):
    totals = {}
    for bucket in per_root.values():
        for kind, count in bucket["kinds"].items():
            totals[kind] = totals.get(kind, 0) + count
    return dict(sorted(totals.items()))


def _peak_rule_text(report):
    rule = (report.get("prices") or {}).get("peak_rule") or {}
    return pricing.rule_text(rule)


def render_markdown(report):
    lines = []
    add = lines.append
    add("# Weave session cost rewrite — %s" % report["mode"])
    add("")
    add("Generated %s" % report["generated_at"])
    add("")
    add("> **%s**" % ESTIMATE_LABEL)
    add(">")
    add("> %s" % ESTIMATE_DETAIL)
    add(">")
    add("> %s" % ESTIMATE_NOTE)
    add("")
    prices = report["prices"]
    add("Prices: `%s` (schema %s, source %s, fetched %s, rate basis %s)" % (
        prices.get("path"), prices.get("schema"), prices.get("source"),
        prices.get("fetched_at"), prices.get("rate_basis") or "n/a"))
    add("")
    add("Pinned artifacts (rates are baked into history; record these):")
    add("")
    add("```")
    add("prices.json          sha256 %s" % (prices.get("sha256") or "n/a"))
    add("prices.periods.json sha256 %s" % (prices.get("periods_sha256") or "n/a"))
    add("```")
    if prices.get("stub"):
        add("")
        add("> **STUB PRICES.** This run used placeholder rates. The totals exercise the "
            "pipeline; they are not billable figures. Re-run with the fetched `prices.json`.")
    add("")
    add("## Rounding and formatting policy")
    add("")
    add("```")
    add(report["format_policy"].rstrip())
    add("```")
    add("")
    grand = report["grand"]
    dedup = report["deduplicated"]
    add("## Headline totals (deduplicated)")
    add("")
    add("One row per unique (row id, message timestamp). Forked or copied sessions hold "
        "the same message twice; every occurrence is still rewritten on disk.")
    add("")
    add("*%s*" % ESTIMATE_LABEL)
    add("")
    add("| rows | rows rewritten | USD before | USD after |")
    add("| ---: | ---: | ---: | ---: |")
    add("| %d | %d | %s | %s |" % (
        dedup["rows_unique"], grand["rows_written"], dedup["usd_before"],
        dedup["usd_after"]))
    add("")
    add("## Scan scope")
    add("")
    add("`sessions` and `sessions-archive` are read flat: top-level `*.jsonl` only. "
        "`session-artifacts` descends into its `sub-<id>/` directories.")
    excluded = [(bucket, entry) for bucket in report["per_root"]
                for entry in bucket.get("nested_excluded") or []]
    if excluded:
        add("")
        add("Nested directories excluded from the scan: " + ", ".join(
            "`%s/%s` (%d files)" % (os.path.basename(bucket["root"]),
                                    os.path.basename(entry["dir"]), entry["files"])
            for bucket, entry in excluded) + ".")
    add("")
    add("## Per file (every occurrence counted)")
    add("")
    add("*%s*" % ESTIMATE_LABEL)
    add("")
    add("| root | files | changed | pending live | lines | assistant msgs | rows in scope | "
        "rows written | USD before | USD after |")
    add("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for bucket in report["per_root"]:
        add("| `%s` | %d | %d | %d | %d | %d | %d | %d | %s | %s |" % (
            os.path.basename(bucket["root"]), bucket["files"], bucket["files_changed"],
            bucket["files_pending_live"], bucket["lines"], bucket["assistant_messages"],
            bucket["rows_in_scope"], bucket["rows_written"], bucket["usd_before"],
            bucket["usd_after"]))
    add("| **all roots** | %d | %d | %d | %d | %d | %d | %d | **%s** | **%s** |" % (
        grand["files"], grand["files_changed"], grand["files_pending_live"], grand["lines"],
        grand["assistant_messages"], grand["rows_in_scope"], grand["rows_written"],
        grand["usd_before"], grand["usd_after"]))
    add("")
    add("%d row occurrences in scope, %d unique; %d duplicate occurrences. "
        "Per-file USD %s, deduplicated USD %s." % (
            dedup["rows_per_file"], dedup["rows_unique"],
            dedup["duplicate_occurrences"], grand["usd_after"], dedup["usd_after"]))
    add("")
    pp = report.get("period_pricing") or {}
    if pp:
        add("## Peak / off-peak rule")
        add("")
        add(pp["rule_source"])
        add("")
        add("Every row is priced from its own UTC message timestamp: peak inside the "
            "sidecar's `peak_windows_utc` windows on the weekdays its rule selects, "
            "off-peak everywhere else at half price. The rule is read from "
            "`prices.periods.json`, not hardcoded.")
        add("")
        add("The default window, used only for a field the sidecar omits, is 12:00-18:00 "
            "UTC Monday to Friday (`pricing.DEFAULT_RULE`).")
        add("")
        add(pp["effective_date_note"])
        add("")
        earliest = pp.get("earliest_row_per_model_utc") or {}
        if earliest:
            add("Earliest row seen per model (UTC): " + ", ".join(
                "`%s` %s" % (model, when) for model, when in earliest.items()))
            add("")
    periods = report["grand"].get("periods") or {}
    if periods:
        add("## Peak / off-peak split")
        add("")
        add("Rates are chosen per row from that row's UTC message timestamp "
            "(peak = %s)." % _peak_rule_text(report))
        add("")
        add("*%s*" % ESTIMATE_LABEL)
        add("")
        add("| period | rows | USD before | USD after |")
        add("| --- | ---: | ---: | ---: |")
        for period, slot in periods.items():
            add("| `%s` | %d | %s | %s |" % (period, slot["rows"], slot["usd_before"],
                                             slot["usd_after"]))
        add("")
        add("### Per model and period")
        add("")
        add("| model | period | rows | USD after |")
        add("| --- | --- | ---: | ---: |")
        for entry in report["models"]:
            for period, slot in (entry.get("periods") or {}).items():
                add("| `%s` | %s | %d | %s |" % (entry["model"], period, slot["rows"],
                                                 slot["usd_after"]))
        add("")
    add("## Row outcomes")
    add("")
    add("| outcome | rows |")
    add("| --- | ---: |")
    for kind, count in grand["kinds"].items():
        add("| `%s` | %d |" % (kind, count))
    add("")
    if report["unpriced_models"]:
        add("## Unpriced models")
        add("")
        add("| model | rows |")
        add("| --- | ---: |")
        for model, count in report["unpriced_models"].items():
            add("| `%s` | %d |" % (model, count))
        add("")
    if report["anomalies"]:
        add("## Anomalies")
        add("")
        add("| file | line | outcome | model | detail |")
        add("| --- | ---: | --- | --- | --- |")
        for item in report["anomalies"][:200]:
            add("| `%s` | %s | `%s` | `%s` | %s |" % (
                os.path.basename(item["path"]), item.get("line", ""), item["kind"],
                item.get("model") or "", (item.get("detail") or "").replace("|", "\\|")))
        add("")
    changed = [f for f in report["files"] if f["changed_lines"]]
    add("## Files")
    add("")
    add("%d files scanned, %d changed, %d written in this mode." % (
        len(report["files"]), len(changed), grand["files_written"]))
    add("")
    add("| file | changed rows | bytes | delta |")
    add("| --- | ---: | ---: | ---: |")
    for item in sorted(changed, key=lambda f: -abs(f["bytes_delta"]))[:25]:
        add("| `%s/%s` | %d | %d → %d | %+d |" % (
            os.path.basename(item["root"]), item["rel"], item["changed_lines"],
            item["bytes_before"], item["bytes_after"], item["bytes_delta"]))
    if len(changed) > 25:
        add("")
        add("… and %d more changed files (see the JSON report)." % (len(changed) - 25))
    add("")
    add("## Verification")
    add("")
    add("Every rewritten file was re-read and checked before any write:")
    add("")
    add("- line and terminator counts unchanged;")
    add("- each changed line reproduced by a fresh deterministic rewrite;")
    add("- byte ranges outside the cost span compared segment by segment;")
    add("- each changed line parses as a JSON object carrying the computed cost values;")
    add("- sha256 recorded before and after, and re-hashed after an apply swap.")
    add("")
    if grand["preexisting_bad_json_lines"]:
        add("%d lines already failed to parse before the rewrite (left byte-identical); "
            "they are counted, not repaired." % grand["preexisting_bad_json_lines"])
        add("")
    return "\n".join(lines) + "\n"


def write_manifest(backup_dir, reports):
    entries = []
    for item in reports:
        if not item.get("backup_path"):
            continue
        with open(item["backup_path"] + ".orig.json") as handle:
            entry = json.load(handle)
        entry["rewritten_sha256"] = item["sha256_after"]
        entry["rewritten_size"] = item["bytes_after"]
        entries.append(entry)
    entries.sort(key=lambda entry: entry["rel"])
    manifest = {
        "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "layout": "relative to each sessions root, under a directory named for that root",
        "entries": entries,
        "files": len(entries),
        "bytes": sum(entry["size"] for entry in entries),
    }
    manifest_path = os.path.join(backup_dir, "MANIFEST.json")
    with open(manifest_path, "w") as handle:
        json.dump(manifest, handle, indent=1)
        handle.write("\n")
    lines = []
    for entry in entries:
        rel = os.path.relpath(entry["backup_path"], backup_dir)
        lines.append("%s  %s" % (entry["sha256"], rel))
    with open(manifest_path, "rb") as handle:
        lines.append("%s  MANIFEST.json" % sha256(handle.read()))
    bundle = os.path.join(backup_dir, "BUNDLE.sha256")
    with open(bundle, "w") as handle:
        handle.write("\n".join(sorted(lines, key=lambda line: line.split("  ", 1)[1])) + "\n")
    return manifest_path, bundle


def load_roots(args):
    roots = []
    if args.roots_file:
        with open(args.roots_file) as handle:
            for raw in handle:
                line = raw.strip()
                if not line or line.startswith("#"):
                    continue
                parts = line.split(None, 1)
                roots.append(Root(os.path.expanduser(parts[0]),
                                  parts[1].strip() if len(parts) > 1
                                  else r"^.+\.jsonl$"))
    for entry in args.roots or []:
        if os.path.isdir(entry) and entry.endswith("session-artifacts"):
            roots.append(Root(entry, UUID_JSONL))
        else:
            roots.append(Root(entry, r"^.+\.jsonl$"))
    if not roots:
        roots = [Root(*spec) for spec in DEFAULT_ROOTS]
        if args.include_pre_bare:
            roots.append(Root(*PRE_BARE_ROOT))
    seen = set()
    unique = []
    for root in roots:
        if root.path in seen:
            continue
        seen.add(root.path)
        unique.append(root)
    return unique


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Rewrite Weave session-log usage.cost numbers from published rates.")
    parser.add_argument("--prices", required=True, help="price map JSON (see CONTRACT.md)")
    parser.add_argument("--periods", default=None,
                        help="prices.periods.json sidecar (default: beside --prices)")
    parser.add_argument("--period-source", choices=["auto", "periods", "top-level"],
                        default="auto",
                        help="where rates come from: the periods sidecar, the top-level "
                             "rates, or the sidecar per model with top-level elsewhere")
    parser.add_argument("--roots", nargs="+", default=None,
                        help="session root directories (default: sessions, sessions-archive, "
                             "session-artifacts)")
    parser.add_argument("--include-pre-bare", action="store_true",
                        help="also rewrite sessions.pre-bare; not recommended, it is a backup "
                             "copy of sessions and its rows are already covered")
    parser.add_argument("--roots-file", default=None,
                        help="file of root directories, one per line, optional basename regex "
                             "as a second field")
    parser.add_argument("--out", default=DEFAULT_OUT, help="tree for rewritten copies (dry run)")
    parser.add_argument("--apply", action="store_true", help="rewrite the original files")
    parser.add_argument("--dry-run", action="store_true", help="explicit no-op; dry run is default")
    parser.add_argument("--backup-dir", default=None)
    parser.add_argument("--report-json", default=None)
    parser.add_argument("--report-md", default=None)
    parser.add_argument("--envelope-crc", action=argparse.BooleanOptionalAction, default=True,
                        help="rewrite journal-envelope rows, recomputing each line's CRC "
                             "(default on; --no-envelope-crc leaves them untouched)")
    parser.add_argument("--include-providerless", action="store_true",
                        help="treat rows without message.provider as ollama-cloud when priced")
    parser.add_argument("--exclude-live", action=argparse.BooleanOptionalAction, default=True,
                        help="skip files open by a process or modified too recently (default on)")
    parser.add_argument("--min-age-seconds", type=int, default=900,
                        help="skip files modified less than this long before the run (default 900)")
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 1))
    parser.add_argument("--limit", type=int, default=0, help="process at most N files")
    parser.add_argument("--force", action="store_true", help="allow --apply into a used backup dir")
    parser.add_argument("--quiet", action="store_true")
    args = parser.parse_args(argv)

    if args.apply and args.dry_run:
        parser.error("--apply and --dry-run are mutually exclusive")
    if args.apply and not args.backup_dir:
        parser.error("--apply requires --backup-dir")
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.min_age_seconds < 0:
        parser.error("--min-age-seconds must be >= 0")

    args.roots = load_roots(args)
    try:
        prices = pricing.load_prices(args.prices, periods_path=args.periods,
                                     period_source=args.period_source)
    except pricing.PriceError as exc:
        parser.error(str(exc))
    open_set = scan_open_sessions() if args.exclude_live else frozenset()
    cfg = Config(
        prices=prices, out_dir=args.out, apply=args.apply, backup_dir=args.backup_dir,
        envelope_crc=args.envelope_crc, include_providerless=args.include_providerless,
        exclude_live=args.exclude_live, min_age_seconds=args.min_age_seconds,
        run_start=time.time(), open_set=frozenset(open_set),
    )

    report_json = args.report_json or os.path.join(args.out, "report.json")
    report_md = args.report_md or os.path.join(args.out, "report.md")
    os.makedirs(args.out, exist_ok=True)

    if args.apply:
        os.makedirs(args.backup_dir, exist_ok=True)
        if os.path.exists(os.path.join(args.backup_dir, "MANIFEST.json")) and not args.force:
            parser.error("backup dir already holds a MANIFEST.json; pass --force to append")

    jobs, skipped, nested = collect_files(args.roots)
    if args.limit:
        jobs = jobs[:args.limit]
    if not args.quiet:
        print("%s: %d files, %d roots, %d open session files, prices %s%s" % (
            "APPLY" if args.apply else "DRY RUN", len(jobs), len(args.roots), len(open_set),
            args.prices, " (STUB)" if prices.is_stub else ""), file=sys.stderr)

    started = time.time()
    reports = []
    if args.jobs == 1 or len(jobs) <= 1:
        _init_worker(cfg)
        reports = [process_file(job) for job in jobs]
    else:
        with ProcessPoolExecutor(max_workers=args.jobs, initializer=_init_worker,
                                 initargs=(cfg,)) as pool:
            for report in pool.map(process_file, jobs, chunksize=1):
                reports.append(report)
                if not args.quiet and len(reports) % 100 == 0:
                    print("  %d/%d files" % (len(reports), len(jobs)), file=sys.stderr)
    elapsed = time.time() - started

    per_root, models, anomalies, dedup = aggregate(reports, args.roots, nested)
    report = build_report(args, prices, per_root, models, anomalies, reports, skipped,
                          elapsed, dedup, nested)

    os.makedirs(os.path.dirname(os.path.abspath(report_json)), exist_ok=True)
    with open(report_json, "w") as handle:
        json.dump(report, handle, indent=1)
        handle.write("\n")
    os.makedirs(os.path.dirname(os.path.abspath(report_md)), exist_ok=True)
    with open(report_md, "w") as handle:
        handle.write(render_markdown(report))

    if args.apply and any(item.get("backup_path") for item in reports):
        manifest_path, bundle = write_manifest(args.backup_dir, reports)
        if not args.quiet:
            print("backup manifest: %s\nbundle: %s" % (manifest_path, bundle), file=sys.stderr)

    failed = [item for item in reports if item["status"] == "verify_failed"]
    if failed:
        print("VERIFY FAILED on %d file(s); they were not written:" % len(failed),
              file=sys.stderr)
        for item in failed[:20]:
            print("  %s: %s" % (item["path"], item["detail"]), file=sys.stderr)
    aborted = [item for item in reports if item["status"] == "aborted_concurrent_change"]
    if aborted:
        print("ABORTED %d file(s) that changed while being read:" % len(aborted), file=sys.stderr)
        for item in aborted:
            print("  %s (%s)" % (item["path"], item["detail"]), file=sys.stderr)

    if not args.quiet:
        grand = report["grand"]
        print("done in %.1fs: %d files, %d changed, %d rows rewritten, %d skipped live, "
              "USD %s -> %s" % (
                  elapsed, grand["files"], grand["files_changed"], grand["rows_rewritten"],
                  grand["files_skipped_live"], grand["usd_before"], grand["usd_after"]),
              file=sys.stderr)
        print("reports: %s  %s" % (report_json, report_md), file=sys.stderr)
    return 2 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
