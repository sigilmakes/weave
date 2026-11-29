"""Tests for the Weave session cost rewriter.

Run from the repository root:
    uv run --with pytest pytest -q scripts/test_session_costs.py
"""

import hashlib
import json
import math
import os
import subprocess
import sys
import types
import zlib
from datetime import datetime, timezone

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
PACKAGE = os.path.join(HERE, "session_costs")
sys.path.insert(0, PACKAGE if os.path.isdir(PACKAGE) else HERE)

import jsonspan
import pricing
import rewrite_costs as rw

SCRIPT = os.path.join(sys.path[0], "rewrite_costs.py")
CHECKER = os.path.join(sys.path[0], "check_output.py")
FIXTURES = os.path.join(sys.path[0], "fixtures")
PRICES = os.path.join(FIXTURES, "prices.stub.json")
REAL_ROOT = os.environ.get("WEAVE_COST_REAL_SESSIONS")

OMIT = object()
ZEROS = object()


# --------------------------------------------------------------------------- helpers

def line_for(model="glm-5.3", provider="ollama-cloud", input=10908, output=434,
             cache_read=0, cache_write=0, cost=ZEROS, raw_cost=None, timestamp=None):
    usage = {"input": input, "output": output, "cacheRead": cache_read,
             "cacheWrite": cache_write,
             "totalTokens": input + output + cache_read + cache_write}
    if cost is OMIT:
        if raw_cost is not None:
            usage["cost"] = raw_cost
    elif cost is ZEROS:
        usage["cost"] = {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                         "total": 0}
    else:
        usage["cost"] = cost
    message = {"role": "assistant", "content": [], "api": "openai-chat",
               "provider": provider, "model": model, "usage": usage,
               "stopReason": "stop"}
    if timestamp is not None:
        message["timestamp"] = timestamp
    row = {"type": "message", "id": "abc123", "parentId": "def456",
           "timestamp": "2026-11-01T00:00:00.000Z", "message": message}
    return json.dumps(row, separators=(",", ":")).encode()


def envelope_line(row_bytes, seq=2):
    crc = zlib.crc32(seq.to_bytes(8, "little") + row_bytes) & 0xFFFFFFFF
    return (b'{"seq":%d,"ts":"2026-10-30T00:00:00.000Z","crc":"%08x","row":%s}'
            % (seq, crc, row_bytes))


def cfg_for(tmp_path, **kwargs):
    prices = pricing.load_prices(PRICES)
    out = str(tmp_path / "out") if tmp_path is not None else os.path.join(HERE, "out-unused")
    base = dict(prices=prices, out_dir=out, apply=False, backup_dir=None,
                envelope_crc=True, include_providerless=False, exclude_live=False,
                min_age_seconds=0, run_start=0.0, open_set=frozenset())
    base.update(kwargs)
    return rw.Config(**base)


def run_cli(tmp_path, *args, check=True):
    cmd = [sys.executable, SCRIPT, "--prices", PRICES, "--out", str(tmp_path / "out"),
           "--jobs", "1", "--min-age-seconds", "0", "--quiet", *args]
    return subprocess.run(cmd, capture_output=True, text=True, check=check)


def write_root(tmp_path, files, name="root"):
    root = tmp_path / name
    root.mkdir(parents=True, exist_ok=True)
    for filename, data in files.items():
        path = root / filename
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    return root


def utc_ms(text):
    return int(datetime.fromisoformat(text).replace(tzinfo=timezone.utc).timestamp() * 1000)


def peak_row(epoch_ms, model="deepseek-v4.1-flash:1017"):
    payload = json.loads(line_for(model=model))
    payload["message"]["timestamp"] = epoch_ms
    return json.dumps(payload, separators=(",", ":")).encode()


# --------------------------------------------------------------------------- arithmetic

def test_cost_math_matches_weaves_operation_order():
    price = pricing.load_prices(PRICES).get("glm-5.3")
    parts = pricing.compute_cost({"input": 10908, "output": 434, "cacheRead": 0,
                                  "cacheWrite": 0}, price.default_rates())
    assert parts["input"] == (1.4 / 1000000.0) * 10908
    assert parts["output"] == (4.4 / 1000000.0) * 434
    assert parts["cacheRead"] == 0.0
    assert parts["cacheWrite"] == 0.0
    assert parts["total"] == parts["input"] + parts["output"] + 0.0 + 0.0
    assert pricing.format_serde_f64(parts["input"]) == "0.015271199999999999"
    assert pricing.format_serde_f64(parts["output"]) == "0.0019096"
    assert pricing.format_serde_f64(parts["total"]) == "0.0171808"


def test_operation_order_is_divide_then_multiply():
    rate, tokens = 0.006, 3
    parts = pricing.compute_cost({"input": 0, "output": 0, "cacheRead": tokens,
                                  "cacheWrite": 0},
                                 pricing.Rates(0.0, rate, 0.0, 0.0))
    assert parts["cacheRead"] == (rate / 1000000.0) * tokens


def test_serde_number_notation():
    pairs = {
        6e-9: "6e-9", 1e-6: "1e-6", 9.99e-6: "9.99e-6", 1e-5: "0.00001",
        1.1e-5: "0.000011", 0.00029: "0.00029",
        0.05262000000000001: "0.05262000000000001", 1e16: "1e+16",
        0.0: "0", 4e-5: "0.00004", 1e-7: "1e-7", 1.5: "1.5",
        0.00045999999999999996: "0.00045999999999999996",
    }
    for value, text in pairs.items():
        assert pricing.format_serde_f64(value) == text, (value, text)
        assert float(text) == value
    for value in (1e-300, 2.5e-8, 1.2345678901234567e-7, 9.999e15, 1e-4):
        text = pricing.format_serde_f64(value)
        assert float(text) == value
        assert "e-0" not in text and "e+0" not in text


def test_formatting_is_idempotent():
    for value in (0.0, 1e-6, 0.0042, 1.4, 12.345678, 0.015271199999999999):
        once = pricing.format_serde_f64(value)
        assert pricing.format_serde_f64(float(once)) == once


def test_total_is_the_sum_of_components_in_order():
    rates = pricing.load_prices(PRICES).get("deepseek-v4.1-flash").rates_for(
        pricing.PERIOD_OFF_PEAK)
    for tokens in ({"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 0},
                   {"input": 7, "output": 999999, "cacheRead": 12345, "cacheWrite": 0},
                   {"input": 184467, "output": 3, "cacheRead": 1000000, "cacheWrite": 0},
                   {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}):
        parts = pricing.compute_cost(tokens, rates)
        assert parts["total"] == (parts["input"] + parts["output"]
                                  + parts["cacheRead"] + parts["cacheWrite"])
        for name in pricing.COST_KEYS:
            assert float(pricing.format_serde_f64(parts[name])) == parts[name]


def test_prices_load_and_unpriced_models_are_kept_out():
    prices = pricing.load_prices(PRICES)
    assert prices.get("clef:27b") is None
    assert "clef:27b" in prices.unpriced
    assert "web_search" not in prices.unpriced
    assert "web_search" not in prices.models


# --------------------------------------------------------------------------- classify_line

def test_exact_cost_line_is_rewritten():
    cfg = cfg_for(None)
    result = rw.classify_line(line_for(), cfg)
    assert result["kind"] == rw.KIND_REWRITTEN
    new = result["new_body"]
    span = jsonspan.find_path(new, ("message", "usage", "cost"))
    cost = json.loads(new[span[0]:span[1]])
    assert cost == {"input": 0.015271199999999999, "output": 0.0019096,
                    "cacheRead": 0, "cacheWrite": 0, "total": 0.0171808}
    assert list(cost) == list(pricing.COST_KEYS)


def test_already_correct_line_is_untouched():
    cfg = cfg_for(None)
    line = line_for(cost={"input": 0.015271199999999999, "output": 0.0019096,
                          "cacheRead": 0, "cacheWrite": 0, "total": 0.0171808})
    result = rw.classify_line(line, cfg)
    assert result["kind"] == rw.KIND_CORRECT
    assert "new_body" not in result


def test_one_ulp_difference_is_still_a_rewrite():
    cfg = cfg_for(None)
    bumped = math.nextafter((4.4 / 1000000.0) * 434, math.inf)
    line = line_for(cost={"input": 0.015271199999999999, "output": bumped,
                          "cacheRead": 0, "cacheWrite": 0, "total": 0.0171808})
    assert rw.classify_line(line, cfg)["kind"] == rw.KIND_REWRITTEN


def test_missing_cost_object_is_reported_not_invented():
    cfg = cfg_for(None)
    line = line_for(cost=OMIT)
    assert b'"cost"' not in line
    assert rw.classify_line(line, cfg)["kind"] == rw.KIND_COST_MISSING


def test_missing_cost_field_is_reported_not_invented():
    cfg = cfg_for(None)
    line = line_for(cost=OMIT, raw_cost={"input": 0, "output": 0, "cacheRead": 0,
                                         "total": 0})
    result = rw.classify_line(line, cfg)
    assert result["kind"] == rw.KIND_COST_KEYS
    assert "cacheWrite" not in result["detail"]


def test_unpriced_model_is_skipped():
    cfg = cfg_for(None)
    result = rw.classify_line(line_for(model="clef:27b"), cfg)
    assert result["kind"] == rw.KIND_UNPRICED
    assert result["model"] == "clef:27b"


def test_non_token_request_types_are_not_priced():
    cfg = cfg_for(None)
    for model in ("web_search", "web_fetch"):
        assert rw.classify_line(line_for(model=model), cfg)["kind"] == rw.KIND_NON_TOKEN


def test_foreign_provider_is_skipped():
    cfg = cfg_for(None)
    line = line_for(provider="openai-codex", model="gpt-6.1-sol")
    assert rw.classify_line(line, cfg)["kind"] == rw.KIND_FOREIGN


def test_provider_absent_is_skipped_unless_allowed():
    payload = json.loads(line_for())
    del payload["message"]["provider"]
    raw = json.dumps(payload, separators=(",", ":")).encode()
    assert rw.classify_line(raw, cfg_for(None, include_providerless=False))["kind"] == \
        rw.KIND_NO_PROVIDER
    assert rw.classify_line(raw, cfg_for(None, include_providerless=True))["kind"] == \
        rw.KIND_REWRITTEN


def test_line_corrupt_after_the_cost_object_is_left_alone():
    good = line_for()
    corrupt = good.replace(b'"stopReason":"stop"', b'"stopReason":"stop","junk"junk')
    with pytest.raises(Exception):
        json.loads(corrupt)
    result = rw.classify_line(corrupt, cfg_for(None))
    assert result["kind"] == rw.KIND_CORRUPT
    assert "new_body" not in result


# --------------------------------------------------------------------------- periods

def test_period_boundaries():
    p = pricing.period_for
    # 2026-11-27 is a Friday, 2026-11-28 a Saturday, 2026-11-30 a Monday.
    assert p(utc_ms("2026-11-27T11:59:59")) == pricing.PERIOD_OFF_PEAK
    assert p(utc_ms("2026-11-27T12:00:00")) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T17:59:59")) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T18:00:00")) == pricing.PERIOD_OFF_PEAK
    assert p(utc_ms("2026-11-28T13:00:00")) == pricing.PERIOD_OFF_PEAK
    assert p(utc_ms("2026-11-29T13:00:00")) == pricing.PERIOD_OFF_PEAK
    assert p(utc_ms("2026-11-30T13:00:00")) == pricing.PERIOD_PEAK


def test_peak_window_comes_from_the_rule():
    p = pricing.period_for
    all_day = {"peak_windows_utc": [["00:00", "24:00"]], "weekdays_only": False}
    assert p(utc_ms("2026-11-28T03:00:00"), all_day) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T23:59:59"), all_day) == pricing.PERIOD_PEAK

    morning = {"peak_windows_utc": [["06:00", "09:00"]], "weekdays_only": True}
    assert p(utc_ms("2026-11-27T07:00:00"), morning) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T12:00:00"), morning) == pricing.PERIOD_OFF_PEAK
    assert p(utc_ms("2026-11-27T09:00:00"), morning) == pricing.PERIOD_OFF_PEAK
    assert p(utc_ms("2026-11-28T07:00:00"), morning) == pricing.PERIOD_OFF_PEAK


def test_weekdays_only_false_includes_the_weekend():
    rule = {"peak_windows_utc": [["12:00", "18:00"]], "weekdays_only": False}
    assert pricing.period_for(utc_ms("2026-11-28T13:00:00"), rule) == pricing.PERIOD_PEAK
    assert pricing.period_for(utc_ms("2026-11-28T13:00:00")) == pricing.PERIOD_OFF_PEAK


def test_several_windows_and_one_that_wraps_midnight():
    rule = {"peak_windows_utc": [["06:00", "09:00"], ["22:00", "02:00"]],
            "weekdays_only": True}
    p = pricing.period_for
    assert p(utc_ms("2026-11-27T07:00:00"), rule) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T23:00:00"), rule) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T01:00:00"), rule) == pricing.PERIOD_PEAK
    assert p(utc_ms("2026-11-27T12:00:00"), rule) == pricing.PERIOD_OFF_PEAK


def test_rule_text_reports_the_schedule_it_will_use():
    assert pricing.rule_text({}) == "Mon-Fri 12:00-18:00 UTC, off-peak otherwise"
    assert pricing.rule_text({"peak_windows_utc": [["00:00", "24:00"]],
                              "weekdays_only": False}) == "all day, every day, UTC"
    assert pricing.rule_text({"peak_windows_utc": [["06:00", "09:00"]]}) == (
        "Mon-Fri 06:00-09:00 UTC, off-peak otherwise")


def test_bad_windows_are_refused():
    for bad in ([["25:00", "26:00"]], [["12:00"]], "12:00-18:00", []):
        with pytest.raises(pricing.PriceError):
            pricing.parse_schedule({"peak_windows_utc": bad})


def test_sidecar_window_change_changes_the_written_costs(tmp_path):
    sidecar = json.loads(open(os.path.join(FIXTURES, "prices.periods.json")).read())
    sidecar["peak_rule"]["peak_windows_utc"] = [["00:00", "24:00"]]
    sidecar["peak_rule"]["weekdays_only"] = False
    for key in ("weekdays", "peak_start_hour", "peak_end_hour"):
        sidecar["peak_rule"].pop(key, None)
    mutated = tmp_path / "prices.periods.json"
    mutated.write_text(json.dumps(sidecar))
    root = write_root(tmp_path, {"s.jsonl": peak_row(utc_ms("2026-11-28T03:00:00"))})
    run_cli(tmp_path, "--roots", str(root), "--out", str(tmp_path / "base"),
            "--report-json", str(tmp_path / "base.json"))
    run_cli(tmp_path, "--roots", str(root), "--out", str(tmp_path / "wide"),
            "--periods", str(mutated), "--report-json", str(tmp_path / "wide.json"))
    base = json.loads((tmp_path / "base.json").read_text())
    wide = json.loads((tmp_path / "wide.json").read_text())
    assert base["prices"]["peak_rule"] != wide["prices"]["peak_rule"]
    assert base["grand"]["usd_after"] == "0.001897"
    assert wide["grand"]["usd_after"] == "0.003793"


def test_same_row_costed_at_peak_and_off_peak_rates():
    cfg = cfg_for(None)
    peak = rw.classify_line(peak_row(utc_ms("2026-11-27T13:00:00")), cfg)
    off = rw.classify_line(peak_row(utc_ms("2026-11-27T19:00:00")), cfg)
    assert peak["period"] == pricing.PERIOD_PEAK
    assert off["period"] == pricing.PERIOD_OFF_PEAK
    assert peak["after"]["input"] == off["after"]["input"] * 2
    assert peak["after"]["total"] > off["after"]["total"]


def test_flat_model_ignores_the_period_sidecar():
    result = rw.classify_line(line_for(model="glm-5.3"), cfg_for(None))
    assert result["period"] == pricing.PERIOD_FLAT
    assert result["after"]["input"] == (1.4 / 1000000.0) * 10908


def test_period_source_top_level_flattens_the_rates():
    flat = pricing.load_prices(PRICES, period_source="top-level")
    period = pricing.load_prices(PRICES, period_source="auto")
    assert flat.get("deepseek-v4.1-flash").periods is None
    assert period.get("deepseek-v4.1-flash").periods is not None
    assert flat.get("deepseek-v4.1-flash").rates_for("peak").input == 0.15


def test_period_source_periods_only_drops_uncovered_models():
    only = pricing.load_prices(PRICES, period_source="periods")
    assert only.get("glm-5.3") is None
    assert "glm-5.3" in only.unpriced


def test_row_without_a_timestamp_cannot_be_priced_per_period():
    payload = json.loads(line_for(model="deepseek-v4.1-flash:1017"))
    payload["message"].pop("timestamp", None)
    payload.pop("timestamp", None)
    raw = json.dumps(payload, separators=(",", ":")).encode()
    assert rw.classify_line(raw, cfg_for(None))["kind"] == rw.KIND_TIMESTAMP


def test_report_splits_usd_by_period(tmp_path):
    data = (peak_row(utc_ms("2026-11-27T13:00:00")) + b"\n"
            + peak_row(utc_ms("2026-11-27T02:00:00")) + b"\n")
    root = write_root(tmp_path, {"p.jsonl": data})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    report = json.loads((tmp_path / "r.json").read_text())
    periods = report["grand"]["periods"]
    assert periods["peak"]["rows"] == 1
    assert periods["off_peak"]["rows"] == 1
    assert pricing.Decimal(periods["peak"]["usd_after"]) > \
        pricing.Decimal(periods["off_peak"]["usd_after"])
    model = [m for m in report["models"] if m["model"] == "deepseek-v4.1-flash:1017"][0]
    assert model["rate_source"] == "periods"
    assert set(model["periods"]) == {"peak", "off_peak"}


# --------------------------------------------------------------------------- envelopes

def test_envelope_is_skipped_when_the_flag_is_off():
    cfg = cfg_for(None, envelope_crc=False)
    assert rw.classify_line(envelope_line(line_for()), cfg, 2)["kind"] == rw.KIND_ENVELOPE


def test_envelope_crc_is_recomputed_by_default():
    cfg = cfg_for(None)
    env = envelope_line(line_for(), seq=2)
    result = rw.classify_line(env, cfg, 2)
    assert result["kind"] == rw.KIND_REWRITTEN
    assert result["crc_changed"] is True
    new = result["new_body"]
    rw._check_envelope_checksum(new, 2)
    assert json.loads(new)["row"]["message"]["usage"]["cost"]["input"] == \
        (1.4 / 1000000.0) * 10908


def test_envelope_with_a_stale_crc_is_left_alone():
    env = envelope_line(line_for(), seq=2)
    start = env.index(b'"crc":"') + 7
    stale = env[:start] + b"00000000" + env[start + 8:]
    result = rw.classify_line(stale, cfg_for(None), 2)
    assert result["kind"] == rw.KIND_ENVELOPE_BAD
    assert "crc" in result["detail"]
    assert "new_body" not in result


def test_envelope_with_a_wrong_seq_is_left_alone():
    env = envelope_line(line_for(), seq=7)
    result = rw.classify_line(env, cfg_for(None), 3)
    assert result["kind"] == rw.KIND_ENVELOPE_BAD
    assert "seq" in result["detail"]


def test_envelope_with_unusual_spacing_and_unicode():
    payload = json.loads(line_for(cache_read=12345))
    payload["message"]["content"] = [{"type": "text", "text": "caf\u00e9 \U0001f600 \"q\" \\ b"}]
    row = json.dumps(payload, separators=(",", ":")).encode()
    row = row.replace(b'"cost":{', b'"cost" : { ')
    row = row.replace(b',"output":0.0', b', "output" : 0.0')
    env = envelope_line(row, seq=2)
    result = rw.classify_line(env, cfg_for(None), 2)
    assert result["kind"] == rw.KIND_REWRITTEN
    new = result["new_body"]
    old_crc = jsonspan.find_member(env, 0, len(env), "crc")
    new_crc = jsonspan.find_member(new, 0, len(new), "crc")
    old_cost = jsonspan.find_path(env, ("row", "message", "usage", "cost"))
    new_cost = jsonspan.find_path(new, ("row", "message", "usage", "cost"))
    assert new[:old_crc[0]] == env[:old_crc[0]]
    assert new[new_crc[1]:new_cost[0]] == env[old_crc[1]:old_cost[0]]
    assert new[new_cost[1]:] == env[old_cost[1]:]
    rw._check_envelope_checksum(new, 2)
    assert json.loads(new)["row"]["message"]["content"][0]["text"] == \
        "caf\u00e9 \U0001f600 \"q\" \\ b"


def test_already_correct_envelope_is_byte_identical():
    cfg = cfg_for(None)
    first = rw.classify_line(envelope_line(line_for(), seq=2), cfg, 2)["new_body"]
    assert rw.classify_line(first, cfg, 2)["kind"] == rw.KIND_CORRECT


def test_bare_and_envelope_files_in_one_run(tmp_path):
    bare = line_for()
    env = envelope_line(line_for(output=7), seq=1)
    root = write_root(tmp_path, {"bare.jsonl": bare + b"\n", "env.jsonl": env + b"\n"})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    report = json.loads((tmp_path / "r.json").read_text())
    assert report["grand"]["rows_rewritten"] == 2
    assert report["grand"]["files_changed"] == 2
    assert report["grand"]["crc_fields_changed"] == 1
    written = (tmp_path / "out" / "root" / "env.jsonl").read_bytes().rstrip(b"\n")
    assert written == rw.classify_line(env, cfg_for(None), 1)["new_body"]
    rw._check_envelope_checksum(written, 1)


# --------------------------------------------------------------------------- byte fidelity

WEIRD_LINE = (
    b'{"type":"message",  "id":"w1",\t"message":{ "role" : "assistant",'
    b'"content":[{"type":"text","text":"caf\\u00e9 \\ud83d\\ude00 \\"quoted\\" \\\\ backslash"}],'
    b'"provider":"ollama-cloud","model":"glm-5.3",'
    b'"usage" : { "input" : 10908 , "output":434, "cacheRead" :0, "cacheWrite":0,'
    b' "totalTokens":11342, "cost" : { "input" : 0 , "output" : 0.0, '
    b'"cacheRead":0,"cacheWrite":0,"total":0 } }, "stopReason":"stop"}}'
)


def test_byte_fidelity_on_unusual_spacing_unicode_and_escapes():
    result = rw.classify_line(WEIRD_LINE, cfg_for(None))
    assert result["kind"] == rw.KIND_REWRITTEN
    new = result["new_body"]
    old_span = jsonspan.find_path(WEIRD_LINE, ("message", "usage", "cost"))
    new_span = jsonspan.find_path(new, ("message", "usage", "cost"))
    assert new[:old_span[0]] == WEIRD_LINE[:old_span[0]]
    assert new[new_span[1]:] == WEIRD_LINE[old_span[1]:]
    text = new[new_span[0]:new_span[1]]
    assert text.startswith(b'{ "input" : ')
    assert text.endswith(b' }')
    assert b'"cacheRead":0' in text
    assert json.loads(new)["message"]["content"][0]["text"] == \
        json.loads(WEIRD_LINE)["message"]["content"][0]["text"]


def test_crlf_file_keeps_crlf(tmp_path):
    data = line_for() + b"\r\n" + line_for(output=7) + b"\r\n"
    root = write_root(tmp_path, {"a.jsonl": data})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    out = (tmp_path / "out" / "root" / "a.jsonl").read_bytes()
    assert out.count(b"\r\n") == 2
    assert out.endswith(b"\r\n")
    assert out.replace(b"\r\n", b"").count(b"\n") == 0
    assert json.loads(out.split(b"\r\n")[0])["message"]["usage"]["cost"]["input"] == \
        (1.4 / 1000000.0) * 10908


def test_no_trailing_newline_is_preserved(tmp_path):
    data = line_for() + b"\n" + line_for(output=7)
    root = write_root(tmp_path, {"b.jsonl": data})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    out = (tmp_path / "out" / "root" / "b.jsonl").read_bytes()
    assert not out.endswith(b"\n")
    assert out.split(b"\n")[0].endswith(b'}')


def test_verify_rejects_a_change_outside_the_cost_span():
    cfg = cfg_for(None)
    line = line_for()
    good = rw.classify_line(line, cfg)["new_body"]
    tampered = good.replace(b'"stopReason":"stop"', b'"stopReason":"end"')
    with pytest.raises(AssertionError):
        rw.verify(line + b"\n", tampered + b"\n", cfg)


def test_verify_rejects_a_one_ulp_perturbation():
    cfg = cfg_for(None)
    line = line_for()
    good = rw.classify_line(line, cfg)["new_body"]
    span = jsonspan.find_path(good, ("message", "usage", "cost"))
    cost = json.loads(good[span[0]:span[1]])
    bumped = math.nextafter(cost["input"], math.inf)
    broken = good.replace(str(cost["input"]).encode(), repr(bumped).encode())
    assert broken != good
    with pytest.raises(AssertionError):
        rw.verify(line + b"\n", broken + b"\n", cfg)


def test_verify_rejects_an_unparsable_line():
    cfg = cfg_for(None)
    line = line_for()
    good = rw.classify_line(line, cfg)["new_body"]
    with pytest.raises(AssertionError):
        rw.verify(line + b"\n", good[:-1] + b"\n", cfg)


def test_concurrent_change_aborts_the_file(tmp_path, monkeypatch):
    data = line_for() + b"\n"
    root = write_root(tmp_path, {"c.jsonl": data})
    path = root / "c.jsonl"
    cfg = cfg_for(tmp_path, apply=True, backup_dir=str(tmp_path / "backup"))
    rw._init_worker(cfg)
    real_stat = os.stat
    calls = {"n": 0}

    class Future:
        def __init__(self, stat, mtime_ns):
            self.st_mode = stat.st_mode
            self.st_ino = stat.st_ino
            self.st_size = stat.st_size
            self.st_mtime_ns = mtime_ns
            self.st_mtime = mtime_ns / 1e9

    class OsProxy:
        def __getattr__(self, name):
            return getattr(os, name)

        def stat(self, target, *args, **kwargs):
            result = real_stat(target, *args, **kwargs)
            if str(target) == str(path):
                calls["n"] += 1
                if calls["n"] >= 3:
                    return Future(result, result.st_mtime_ns + 10 ** 9)
            return result

    monkeypatch.setattr(rw, "os", OsProxy())
    report = rw.process_file((str(path), str(root)))
    assert report["status"] == "aborted_concurrent_change"
    assert path.read_bytes() == data
    assert not (tmp_path / "backup" / "root" / "c.jsonl").exists()


def test_live_open_file_is_skipped(tmp_path):
    data = line_for() + b"\n"
    root = write_root(tmp_path, {"d.jsonl": data})
    path = root / "d.jsonl"
    cfg = cfg_for(tmp_path, exclude_live=True, open_set=frozenset({str(path)}))
    rw._init_worker(cfg)
    report = rw.process_file((str(path), str(root)))
    assert report["status"] == rw.SKIP_LIVE_OPEN
    assert path.read_bytes() == data
    assert report["bytes_before"] == len(data) == report["bytes_after"]
    assert report["lines"] == 1


def test_recent_file_is_skipped(tmp_path):
    data = line_for() + b"\n"
    root = write_root(tmp_path, {"e.jsonl": data})
    path = root / "e.jsonl"
    cfg = cfg_for(tmp_path, exclude_live=True, min_age_seconds=900, run_start=1e9)
    rw._init_worker(cfg)
    assert rw.process_file((str(path), str(root)))["status"] == rw.SKIP_LIVE_RECENT
    assert path.read_bytes() == data


# --------------------------------------------------------------------------- end to end

def test_cli_dry_run_writes_copies_and_reports(tmp_path):
    data = line_for() + b"\n" + line_for(model="minimax-m3.1-flash") + b"\n"
    root = write_root(tmp_path, {"f.jsonl": data})
    report_path = tmp_path / "r.json"
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(report_path))
    report = json.loads(report_path.read_text())
    assert report["mode"] == "dry-run"
    assert report["grand"]["files"] == 1
    assert report["grand"]["files_changed"] == 1
    assert report["grand"]["rows_rewritten"] == 1
    assert report["grand"]["usd_before"] == "0"
    # report totals are display-rounded to 6 decimals; the row itself keeps the exact f64
    assert pricing.Decimal(report["grand"]["usd_after"]) == pricing.Decimal("0.017181")
    assert report["unpriced_models"] == {"minimax-m3.1-flash": 1}
    out = (tmp_path / "out" / "root" / "f.jsonl").read_bytes()
    assert out.endswith(b"\n")
    assert root.joinpath("f.jsonl").read_bytes() == data
    proc = subprocess.run([sys.executable, CHECKER, "--report", str(report_path)],
                          capture_output=True, text=True)
    assert proc.returncode == 0, proc.stdout


def test_second_run_is_idempotent(tmp_path):
    data = line_for() + b"\n" + line_for(cache_read=4000) + b"\n"
    root = write_root(tmp_path, {"g.jsonl": data})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r1.json"))
    first = (tmp_path / "out" / "root" / "g.jsonl").read_bytes()
    root2 = write_root(tmp_path, {"g.jsonl": first}, name="root2")
    out2 = tmp_path / "out2"
    run_cli(tmp_path, "--roots", str(root2), "--out", str(out2),
            "--report-json", str(tmp_path / "r2.json"))
    report = json.loads((tmp_path / "r2.json").read_text())
    assert report["grand"]["files_changed"] == 0
    assert report["grand"]["rows_rewritten"] == 0
    assert not (out2 / "root2" / "g.jsonl").exists()
    assert report["grand"]["usd_before"] == report["grand"]["usd_after"]


def test_apply_backs_up_and_swaps(tmp_path):
    data = line_for() + b"\n"
    root = write_root(tmp_path, {"h.jsonl": data})
    path = root / "h.jsonl"
    backup = tmp_path / "backup"
    run_cli(tmp_path, "--roots", str(root), "--apply", "--backup-dir", str(backup),
            "--report-json", str(tmp_path / "r.json"))
    report = json.loads((tmp_path / "r.json").read_text())
    assert report["mode"] == "apply"
    assert report["files"][0]["status"] == "applied"
    new = path.read_bytes()
    assert new != data
    assert json.loads(new)["message"]["usage"]["cost"]["input"] == (1.4 / 1000000.0) * 10908
    assert (backup / "root" / "h.jsonl").read_bytes() == data
    manifest = json.loads((backup / "MANIFEST.json").read_text())
    assert manifest["files"] == 1
    assert manifest["entries"][0]["sha256"] == rw.sha256(data)
    assert rw.sha256(data) in (backup / "BUNDLE.sha256").read_text()
    proc = subprocess.run(["sha256sum", "-c", "BUNDLE.sha256"], cwd=str(backup),
                          capture_output=True, text=True)
    assert proc.returncode == 0, proc.stdout + proc.stderr


def test_apply_requires_a_backup_dir(tmp_path):
    root = write_root(tmp_path, {"i.jsonl": line_for() + b"\n"})
    proc = run_cli(tmp_path, "--roots", str(root), "--apply", check=False)
    assert proc.returncode != 0
    assert "backup-dir" in (proc.stderr + proc.stdout)


def test_preexisting_broken_line_is_left_identical(tmp_path):
    broken = b'{"type":"message","message":{"role":"assistant","usage":{"cost":{"input":'
    data = broken + b"\n" + line_for() + b"\n"
    root = write_root(tmp_path, {"j.jsonl": data})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    out = (tmp_path / "out" / "root" / "j.jsonl").read_bytes()
    assert out.split(b"\n")[0] == broken
    report = json.loads((tmp_path / "r.json").read_text())
    assert report["grand"]["preexisting_bad_json_lines"] >= 1


def test_deduplicated_totals_are_reported(tmp_path):
    row = peak_row(utc_ms("2026-11-27T13:00:00"))
    root = write_root(tmp_path, {"d1.jsonl": row + b"\n", "d2.jsonl": row + b"\n"})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    report = json.loads((tmp_path / "r.json").read_text())
    dedup = report["deduplicated"]
    assert dedup["rows_per_file"] == 2
    assert dedup["rows_unique"] == 1
    assert dedup["duplicate_occurrences"] == 1
    assert pricing.Decimal(dedup["usd_after"]) * 2 == \
        pricing.Decimal(report["grand"]["usd_after"])


def test_unpriced_rows_are_left_byte_identical(tmp_path):
    line = line_for(model="clef:27b")
    root = write_root(tmp_path, {"u.jsonl": line + b"\n"})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    report = json.loads((tmp_path / "r.json").read_text())
    assert report["unpriced_models"] == {"clef:27b": 1}
    assert report["grand"]["files_changed"] == 0
    assert report["files"][0]["kinds"] == {"unpriced_model": 1}
    assert (root / "u.jsonl").read_bytes() == line + b"\n"
    assert not (tmp_path / "out" / "root" / "u.jsonl").exists()


# --------------------------------------------------------------------------- scope and pinning

def test_default_roots_exclude_pre_bare():
    paths = [spec[0] for spec in rw.DEFAULT_ROOTS]
    assert not any("pre-bare" in path for path in paths)
    assert any(path.endswith("sessions") for path in paths)
    assert any(path.endswith("sessions-archive") for path in paths)
    assert any(path.endswith("session-artifacts") for path in paths)
    assert rw.PRE_BARE_ROOT[0].endswith("sessions.pre-bare")


def test_sessions_root_is_scanned_flat_and_reports_nested_dirs(tmp_path):
    root = write_root(tmp_path, {"top.jsonl": line_for(),
                                 "sessions-check/copy.jsonl": line_for(),
                                 "w.d/other.jsonl": line_for()})
    specs = {os.path.basename(spec[0]): spec for spec in rw.DEFAULT_ROOTS}
    assert specs["sessions"][2] is False
    assert specs["sessions-archive"][2] is False
    assert specs["session-artifacts"][2] is True
    jobs, _, nested = rw.collect_files([rw.Root(str(root), recursive=False)])
    assert [os.path.basename(job[0]) for job in jobs] == ["top.jsonl"]
    assert {os.path.basename(entry["dir"]): entry["files"]
            for entry in nested[str(root)]} == {"sessions-check": 1, "w.d": 1}


def test_recursive_root_still_descends(tmp_path):
    root = write_root(tmp_path, {"top.jsonl": line_for(),
                                 "sub/copy.jsonl": line_for()})
    jobs, _, nested = rw.collect_files([rw.Root(str(root), recursive=True)])
    assert len(jobs) == 2
    assert nested == {}


def test_include_pre_bare_flag_adds_the_backup_root():
    base = {"roots_file": None, "roots": None}
    without = rw.load_roots(types.SimpleNamespace(include_pre_bare=False, **base))
    with_it = rw.load_roots(types.SimpleNamespace(include_pre_bare=True, **base))
    assert not any("pre-bare" in root.path for root in without)
    assert [root.path for root in with_it] == (
        [root.path for root in without] + [rw.PRE_BARE_ROOT[0]])


def test_report_pins_both_price_artifact_hashes(tmp_path):
    root = write_root(tmp_path, {"f.jsonl": line_for()})
    report_path = tmp_path / "r.json"
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(report_path))
    report = json.loads(report_path.read_text())
    prices = report["prices"]
    with open(PRICES, "rb") as handle:
        assert prices["sha256"] == hashlib.sha256(handle.read()).hexdigest()
    with open(os.path.join(FIXTURES, "prices.periods.json"), "rb") as handle:
        assert prices["periods_sha256"] == hashlib.sha256(handle.read()).hexdigest()


# --------------------------------------------------------------------------- real data

def real_lines(limit=3):
    if not REAL_ROOT or not os.path.isdir(REAL_ROOT):
        return []
    for name in sorted(os.listdir(REAL_ROOT)):
        if not name.endswith(".jsonl"):
            continue
        found = []
        with open(os.path.join(REAL_ROOT, name), "rb") as handle:
            for raw in handle:
                if b'"ollama-cloud"' not in raw or b'"role":"assistant"' not in raw:
                    continue
                try:
                    parsed = json.loads(raw)
                except Exception:
                    continue
                usage = parsed["message"].get("usage") or {}
                if usage.get("cacheRead", 0) > 0 and usage.get("input", 0) > 0:
                    found.append(raw.rstrip(b"\n"))
                    if len(found) >= limit:
                        return found
        if found:
            return found
    return []


def test_real_lines_rewrite_cleanly(tmp_path):
    lines = real_lines()
    if not lines:
        pytest.skip("no real Ollama session lines available")
    root = write_root(tmp_path, {"real.jsonl": b"\n".join(lines) + b"\n"})
    run_cli(tmp_path, "--roots", str(root), "--report-json", str(tmp_path / "r.json"))
    out = (tmp_path / "out" / "root" / "real.jsonl").read_bytes()
    originals = out.split(b"\n")
    report = json.loads((tmp_path / "r.json").read_text())
    for index, line in enumerate(lines):
        new = originals[index]
        old_span = jsonspan.find_path(line, ("message", "usage", "cost"))
        new_span = jsonspan.find_path(new, ("message", "usage", "cost"))
        assert new[:old_span[0]] == line[:old_span[0]]
        assert new[new_span[1]:] == line[old_span[1]:]
        before = json.loads(line[old_span[0]:old_span[1]])
        after = json.loads(new[new_span[0]:new_span[1]])
        assert list(before) == list(after)
        assert after["total"] == (after["input"] + after["output"]
                                  + after["cacheRead"] + after["cacheWrite"])
    assert report["grand"]["rows_rewritten"] == len(lines)
