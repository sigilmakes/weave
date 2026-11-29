#!/usr/bin/env python3
"""Independent audit of a rewrite: every difference must be a cost number.

Reads the rewritten copies (dry run) or the applied files and compares each one
with the original byte for byte. For every line that differs, the single
differing byte range [first difference, last difference] must lie inside the
original line's message.usage.cost object, and the rewritten line must parse.

Usage:
  check_output.py --report out/report.json
  check_output.py --a ORIGINAL --b REWRITTEN
"""

import argparse
import json
import os
import sys
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import jsonspan


def cost_span(line):
    span = jsonspan.find_path(line, ("message", "usage", "cost"))
    if span is None:
        row = jsonspan.find_path(line, ("row", "message", "usage", "cost"))
        span = row
    return span


def common_prefix(a, b, limit):
    lo, hi = 0, limit
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if a[:mid] == b[:mid]:
            lo = mid
        else:
            hi = mid - 1
    return lo


def crc_span(line):
    return jsonspan.find_member(line, 0, len(line), "crc")


def compare_file(original_path, rewritten_path, strict_parse=True, allow_crc=False):
    with open(original_path, "rb") as handle:
        before = handle.read()
    with open(rewritten_path, "rb") as handle:
        after = handle.read()
    problems = []
    changed = 0
    old_lines = before.split(b"\n")
    new_lines = after.split(b"\n")
    if len(old_lines) != len(new_lines):
        problems.append("line count %d -> %d" % (len(old_lines), len(new_lines)))
        return problems, 0
    for index, (old, new) in enumerate(zip(old_lines, new_lines), 1):
        if old == new:
            continue
        changed += 1
        if not old:
            problems.append("line %d: blank line changed" % index)
            continue
        span = cost_span(old)
        if span is None:
            problems.append("line %d: changed but has no usage.cost" % index)
            continue
        cs, ce = span
        crc = crc_span(old) if allow_crc else None
        if crc is None:
            limit = min(len(old), len(new))
            prefix = common_prefix(old, new, limit)
            suffix = 0
            max_suffix = limit - prefix
            while suffix < max_suffix and old[-1 - suffix] == new[-1 - suffix]:
                suffix += 1
            if prefix < cs or limit - suffix > ce:
                problems.append("line %d: change outside cost span (prefix %d, span %d..%d, "
                                "suffix starts %d)" % (index, prefix, cs, ce, limit - suffix))
                continue
        else:
            new_span = cost_span(new)
            new_crc = crc_span(new)
            if new_span is None or new_crc is None:
                problems.append("line %d: envelope lost its cost or crc member" % index)
                continue
            ncs, nce = new_span
            if old[:crc[0]] != new[:new_crc[0]]:
                problems.append("line %d: bytes before the crc changed" % index)
                continue
            if old[crc[1]:cs] != new[new_crc[1]:ncs]:
                problems.append("line %d: bytes between the crc and the cost changed" % index)
                continue
            if old[ce:] != new[nce:]:
                problems.append("line %d: bytes after the cost changed" % index)
                continue
            row = jsonspan.find_member(new, 0, len(new), "row")
            seq = jsonspan.find_member(new, 0, len(new), "seq")
            if row is None or seq is None:
                problems.append("line %d: envelope lost row or seq" % index)
                continue
            checksum = zlib.crc32(int(new[seq[0]:seq[1]]).to_bytes(8, "little")
                                  + new[row[0]:row[1]]) & 0xFFFFFFFF
            got = new[new_crc[0]:new_crc[1]]
            if got != b'"%08x"' % checksum:
                problems.append("line %d: crc does not cover the rewritten row" % index)
                continue
        if strict_parse:
            try:
                parsed = json.loads(new)
            except Exception as exc:
                problems.append("line %d: does not parse: %s" % (index, exc))
                continue
            message = parsed.get("message") or (parsed.get("row") or {}).get("message")
            cost = ((message or {}).get("usage") or {}).get("cost")
            if not isinstance(cost, dict):
                problems.append("line %d: no usage.cost after rewrite" % index)
                continue
            for key in ("input", "output", "cacheRead", "cacheWrite", "total"):
                if key not in cost:
                    problems.append("line %d: cost.%s missing" % (index, key))
                elif not isinstance(cost[key], (int, float)) or isinstance(cost[key], bool):
                    problems.append("line %d: cost.%s is not a number" % (index, key))
    return problems, changed


def check_report(report_path, allow_crc=False):
    with open(report_path) as handle:
        report = json.load(handle)
    problems = []
    checked = 0
    changed_lines = 0
    for entry in report["files"]:
        if not entry["changed_lines"]:
            continue
        target = entry.get("out_path") or entry["path"]
        if report["mode"] == "apply":
            target = entry["path"]
        if not os.path.exists(target):
            problems.append("%s: rewritten file missing" % target)
            continue
        found, changed = compare_file(entry["path"], target, allow_crc=allow_crc)
        checked += 1
        changed_lines += changed
        for problem in found:
            problems.append("%s: %s" % (target, problem))
    return checked, changed_lines, problems


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--report")
    parser.add_argument("--allow-crc", action="store_true",
                        help="tolerate a rewritten envelope CRC outside the cost span")
    parser.add_argument("--a", nargs="+")
    parser.add_argument("--b")
    args = parser.parse_args(argv)
    if args.report:
        with open(args.report) as handle:
            mode = json.load(handle).get("envelope_crc_rewrite", False)
        checked, changed, problems = check_report(
            args.report, allow_crc=args.allow_crc or bool(mode))
        print("files checked: %d  changed lines: %d  problems: %d" % (
            checked, changed, len(problems)))
        for problem in problems[:200]:
            print("  " + problem)
        return 1 if problems else 0
    if not args.a or not args.b:
        parser.error("give --report, or --a ORIGINAL --b REWRITTEN")
    failures = 0
    for path in args.a:
        problems, changed = compare_file(path, args.b)
        print("%s: %d changed lines, %d problems" % (path, changed, len(problems)))
        for problem in problems[:50]:
            print("  " + problem)
        failures += len(problems)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
