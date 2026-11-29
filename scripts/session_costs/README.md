# Session cost rewrite

Rewrite the `message.usage.cost` numbers recorded in Weave session logs so they
match the published Ollama Cloud rates.

```sh
python3 scripts/session_costs/rewrite_costs.py \
    --prices /path/to/prices.json \
    --periods /path/to/prices.periods.json
```

**Dry run is the default.** `--apply` writes and refuses to run without
`--backup-dir`. A run writes nothing outside `--out` (default:
`scripts/session_costs/out/`).

## Prices

Rates are never hardcoded. `--prices` takes a `prices.json` with
`models.<model_id>.{input, cached_input, output, cache_write}` in USD per million
tokens. Where a `prices.periods.json` sidecar exists beside it (or `--periods`
names one) it is authoritative: each row's `message.timestamp` picks `peak` or
`off_peak`. The schedule comes from the sidecar's `peak_rule`: `peak_windows_utc`
windows on the weekdays `weekdays_only` selects, with `pricing.DEFAULT_RULE`
(12:00-18:00 UTC, Monday to Friday) applying only to a field the sidecar omits.
Both files' sha256 are printed in the report, because the rates are baked into
history.

Every total this tool prints is a **list-rate estimate from the local session
logs**, not account spend and not an invoice: other clients and hosts on the same
account are not in these logs, and included allowance is not billed per token. The
rewrite changes recorded cost for estimation; it cannot reconstruct the account bill.

Each value is `(usd_per_mtok / 1_000_000) * tokens` in f64 and
`total = input + output + cacheRead + cacheWrite`, the same arithmetic
`crates/pa-ai/src/models.rs` uses. Numbers are written the way Weave writes them
(`6e-9`, `1e-6`, `0.00001`, `1e+16`, integrals without `.0`).

## Roots

By default: `~/.weave/agent/sessions`, `sessions-archive`, and `session-artifacts`.
`sessions.pre-bare` is deliberately excluded: it is a backup of sessions that
already exist in `sessions`, so rewriting it would double-count and mutate a
backup. `--include-pre-bare` adds it anyway.

`--roots`/`--roots-file` (one directory per line, optional whitespace plus a
basename regex) select other trees.

## Byte fidelity and envelopes

Only the digits inside the cost object change. Key order, spacing, unicode
escaping, other fields' number formatting, CRLF, and final-newline presence are
preserved because each line is spliced at byte level, never re-serialized.
`check_output.py` proves it: for every changed line, the differing bytes must lie
inside the cost object (plus the CRC field, below).

Lines written before 2026-10-30 are journal envelopes:
`{"seq":N,"ts":...,"crc":"xxxxxxxx","row":{...}}`, where the reader verifies
`crc32(seq_le_8 + row_bytes)`. For those the cost inside `row` is rewritten and
the 8 hex digits of `crc` are recomputed; that is the only place bytes outside the
cost object change, and skipping it would leave the line unreadable. A line whose
existing checksum does not match is left alone and reported.
`--no-envelope-crc` opts out entirely.

## Idempotency

A row is already correct when all five values are bit-equal to the computed ones
(`float.hex()` comparison), so a second run makes no change and writes nothing.

## Live files

Files open by a process or modified within `--min-age-seconds` (default 900) are
skipped, `/proc/*/fd` is re-checked immediately before every write, and a file
whose size, mtime, or inode changed after it was read is never rewritten.

## Apply and rollback

```sh
python3 scripts/session_costs/rewrite_costs.py --prices ... \
    --apply --backup-dir /path/to/backup
python3 scripts/session_costs/restore.py --backup-dir /path/to/backup          # dry run
python3 scripts/session_costs/restore.py --backup-dir /path/to/backup --apply
```

The backup holds byte-identical originals, a `MANIFEST.json`, and a
`sha256sum -c`-compatible `BUNDLE.sha256`.

## Tests

```sh
uv run --with pytest pytest -q scripts/test_session_costs.py
```

Set `WEAVE_COST_REAL_SESSIONS=~/.weave/agent/sessions` to include the check that
runs on real log lines; it skips when unset.
