# Apply plan — Weave session-log cost rewrite

> **Willow-local logs only, list-rate estimate: not account spend and not an invoice.**
>
> These totals come from the session logs on this machine. Other clients and hosts on the
> same Max account are not in these logs (about 60% of the account's 30-day requests have
> no local transcript), and included allowance is not billed per token.
>
> The rewrite changes recorded cost for estimation; it cannot reconstruct the account bill.

Owner: worker C. Scripts: `/tmp/weave-cost/c/` (committed copy: `scripts/session_costs/`
in `weave-cost`). Nothing outside `/tmp/weave-cost/c/` is written until you run `--apply`
yourself.

On 2026-11-29 the credential's `/api/usage` returned request_count only and `/api/balance`
returned included-quota percentages; the reason is not documented; the stored credential
now returns 401, so account-level usage is unavailable until the key is refreshed. That is
why the figures below come from logs.

## Scope

Three roots:

* `~/.weave/agent/sessions` — **flat**, top-level `*.jsonl` only
* `~/.weave/agent/sessions-archive` — flat, top-level `*.jsonl` only
* `~/.weave/agent/session-artifacts` — recursive, basename `^[0-9a-f]{8}-…-{12}\.jsonl$`

`sessions/sessions-check/` (4 check copies, 739 rows, 1.532024 USD, all duplicates of
sessions that exist at the top level) and the empty `sessions/w.d/` are not scanned. The
report names any nested directory it skipped.

`sessions.pre-bare` is excluded: all 26,076 of its keys already exist in `sessions`, so it
would double-count unique rows by zero and mutate a backup. It would add 26,076 rows and
57.924167 USD per file. `--include-pre-bare` adds it; not recommended.

## What this changes

For every `message.usage.cost` object on an Ollama Cloud assistant row, the five numbers
(`input`, `output`, `cacheRead`, `cacheWrite`, `total`) are replaced with the cost the
published rates produce for that row:

* value: `component = (usd_per_mtok / 1_000_000.0) * tokens`, and
  `total = input + output + cacheRead + cacheWrite`, in f64, in that order — the same
  arithmetic as `crates/pa-ai/src/models.rs::calculate_cost_values`. No rounding.
* text: shortest round-trip digits with Weave's own notation (`6e-9`, `1e-6`, `0.00001`,
  `1e+16`; finite integrals inside ±2^53 as integers, so `0` stays `0`).
* rates: chosen per row from that row's own `message.timestamp` in UTC. Peak is whatever
  `prices.periods.json` says: its `peak_windows_utc` windows on the weekdays its
  `weekdays_only` selects; every other moment is off-peak at half price. The default
  window (12:00-18:00 UTC, Monday to Friday) is `pricing.DEFAULT_RULE` and applies only to
  a field the sidecar omits.

Nothing else is touched: key order, spacing, unicode escaping, other fields' number
formatting, CRLF, and final-newline presence, because each line is spliced at byte level
and never re-serialized.

### Journal envelopes

Some lines are the pre-2026-10-30 envelope `{"seq":N,"ts":...,"crc":"xxxxxxxx","row":{...}}`.
The cost lives inside `row`, and the reader verifies `crc = crc32(seq_le_8_bytes + row_bytes)`.
For those lines the cost numbers are rewritten **and** the 8 hex characters of `crc` are
recomputed — the only place bytes outside the cost object change, and unavoidable: leaving
the old checksum makes the line unreadable. Existing checksums and `seq` positions are
verified first; the new checksum is recomputed from the written bytes afterwards.
`--no-envelope-crc` disables envelope rewriting.

## Dry-run numbers (2026-11-29 16:xx UTC)

Pinned artifacts (rates are baked into history — record both):

```
prices.json          sha256 29466aec13d8465fc1d11834575d76d6e7fc7467c3f3fd3843790f67632ae24c
prices.periods.json  sha256 323d802c7435714eed282c33ac19a87e6b218c9027225e490777c6f2409bd003
```

**Willow-local logs only, list-rate estimate: not account spend and not an invoice.**

| root | files | changed | rows in scope | rows written | USD |
| --- | ---: | ---: | ---: | ---: | ---: |
| `sessions` | 270 | 116 | 44,721 | 44,455 | 177.413264 |
| `sessions-archive` | 79 | 41 | 2,637 | 2,567 | 29.798701 |
| `session-artifacts` | 1,382 | 532 | 61,377 | 61,265 | 156.469698 |
| **total** | **1,731** | **689** | **108,735** | **108,287** | **363.681662** |

*Willow-local logs only, list-rate estimate: not account spend and not an invoice.*

* Deduplicated by (row id, message timestamp): 108,709 unique rows, **363.657088 USD**.
  The key is global across roots. Duplicate occurrences: 26.
* The deduplicated figure moves with the live-skip set: on the same file set with no live
  skip it is 112,144 rows / 380.307559 USD. Quote one run, never a comparison.
* 34,444 journal-envelope rows in `session-artifacts`, 34,401 rewritten with a new CRC, 0
  checksum mismatches.
* 448 rows were already bit-correct and stay byte-identical.
* Period split: peak 21,581 rows / 50.589752, off-peak 68,157 / 87.402360, single-rate
  models 18,997 / 225.689551.
* 59-62 files were skipped as live (open by a process, or modified within 15 minutes). Re-run
  after the daemons are stopped.
* Pre-existing damage, left byte-identical and listed in the report: 65 structural scan
  failures, 26 corrupt-but-parsable rows, 102 lines that were already invalid JSON.
* No unpriced model rows; `web_search` / `web_fetch` are non-token rows (none present).

Per model (rows in scope / USD):

```
deepseek-v4.1-flash:1017  83,576   121.736280   glm-5.3          4,076   155.362896
glm-5.3-flash             14,344    63.583342   deepseek-v4.1-flash 4,760   8.259267
deepseek-v4-pro:0813       1,400     7.986777   kimi-k2.7-code     278     3.885220
minimax-m3.1-flash           224     1.939031   kimi-k3.1-pro       75     0.919062
deepseek-v4-flash:0731         2     0.009788
```

Disk: the corpus is 2.36 GB; 689 files change, 1.34 GB of content, so the backup tree is
about **1.34 GB** and the dry-run tree about **1.34 GB**.

## Commands

```sh
PRICES=/tmp/weave-cost/a/prices.json
PERIODS=/tmp/weave-cost/a/prices.periods.json
sha256sum "$PRICES" "$PERIODS"   # 29466aec… 323d802c…
```

### 1. Dry run

```sh
cd /tmp/weave-cost/c
python3 rewrite_costs.py --prices "$PRICES" --periods "$PERIODS" \
    --out out --jobs 8 --report-json out/report.json --report-md out/report.md
python3 check_output.py --report out/report.json
```

`check_output.py` proves, for every changed line, that the only differing bytes are inside
the cost object (plus the CRC field on envelope lines) and that the new line parses. Last
run: 689 files, 108,287 changed lines, 0 problems.

### 2. Stop the writers

```sh
systemctl --user stop 'weave*' 2>/dev/null || true   # adjust to your units
```

The script refuses files whose size/mtime/inode changed after the read, re-scans
`/proc/*/fd` immediately before every write, and skips files modified within
`--min-age-seconds` (default 900).

### 3. Apply

```sh
cd /tmp/weave-cost/c
python3 rewrite_costs.py --prices "$PRICES" --periods "$PERIODS" \
    --apply --backup-dir /tmp/weave-cost/c/backup \
    --jobs 8 --min-age-seconds 900 \
    --report-json /tmp/weave-cost/c/apply-report.json \
    --report-md /tmp/weave-cost/c/apply-report.md
```

Per file: read → transform → verify in memory → re-check live fds → backup (temp file,
fsync, rename, sha256 verified) → stat re-check → write temp in the same directory → fsync
→ atomic rename → re-read and compare sha256. A file is either the old bytes or the new
bytes, never a mixture.

`--roots` / `--roots-file` override the roots (one directory per line, optionally followed
by whitespace and a basename regex).

### 4. Verify after applying

```sh
cd /tmp/weave-cost/c
(cd backup && sha256sum -c BUNDLE.sha256)

python3 - <<'PY'
import json, subprocess, sys
report = json.load(open('/tmp/weave-cost/c/apply-report.json'))
bad = 0
for entry in report["files"]:
    if not entry.get("backup_path"):
        continue
    proc = subprocess.run([sys.executable, "check_output.py",
                           "--a", entry["backup_path"], "--b", entry["path"]],
                          capture_output=True, text=True)
    if proc.returncode:
        bad += 1
        print(proc.stdout)
print("files with differences outside cost/crc spans:", bad)
PY

python3 rewrite_costs.py --prices "$PRICES" --periods "$PERIODS" \
    --out out-after --no-exclude-live \
    --report-json after.json --report-md after.md
# expect: 0 files changed, 0 rows rewritten
```

### 5. Rollback

```sh
cd /tmp/weave-cost/c
python3 restore.py --backup-dir backup            # dry run: lists every file
python3 restore.py --backup-dir backup --apply    # verifies each backup sha256 first
```

Each restore is atomic and re-hashed. A file that changed since the rewrite is refused
unless `--force` is given, so a rollback cannot silently clobber newer appends.

## Backup layout

```
backup/
  MANIFEST.json            path, rel, root, backup_path, sha256, size, mtime_ns, mode,
                           rewritten_sha256, rewritten_size
  BUNDLE.sha256            sha256sum -c compatible, covers every backup file
  sessions/<rel>           byte-identical originals
  sessions/<rel>.orig.json sidecar metadata (exclude when copying by hand)
  sessions-archive/...
  session-artifacts/...
```

## Risks and limits

1. **CRC bytes.** Envelope lines change outside the cost object (8 hex characters).
   Mandatory for the format; `--no-envelope-crc` avoids it and skips 34,444 rows.
2. **Pre-existing damage.** 65 scan failures, 26 corrupt rows, 102 non-JSON lines are left
   exactly as they are. They were already unreadable to Weave.
3. **Live files.** Whatever is open or freshly written is skipped. Re-run after stopping the
   daemons.
4. **Rates are baked into history.** Re-running with a different price table rewrites again
   (comparison is by value). Record both artifact sha256 values with the report.
5. **Tagged model.** `deepseek-v4.1-flash:1017` (83,576 rows) is priced from its own
   tagged page (`deepseek-v4.1-flash:1017-cloud`), which publishes both schedules; the bare
   `/library/deepseek-v4.1-flash:1017` page 404s, so the `-cloud` suffix is what resolves.
6. **Report totals** are display-rounded to 6 decimals; the rows hold exact f64.
7. **Estimation, not an invoice.** The rewrite restores the cost Weave should have recorded.
   It cannot reconstruct what the account was billed or what allowance covered.
