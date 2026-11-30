# Context editing

A `context_edit` session entry lets the acting model reshape the history it is
sent, without rewriting the transcript. The record stays append-only; the view
becomes a projection of it.

## Entry shape

```json
{"type":"context_edit","id":"add14d86","parentId":"cbc2d323","timestamp":"2026-11-29T16:29:38.783Z","by":"agent","changes":[{"op":"drop","at":[6,17]}]}
```

`changes` applies in order. `by` names who made the edit. The entry sits in the
session tree like any other row, as a child of the current leaf.

## Changes

- `drop` — `at` is a position, an entry id, or a half-open `[start, end]` range.
  `null` names the path bound on its side, so `[null, 40]` is the start of the
  path through position 39 and `[9, null]` is position 9 through the end.
- `replace` — `at` is a position or an entry id, plus `text`. Refused for an
  assistant entry that carries tool calls.
- `insert` — `text`, plus `role` of `user` or `notes` (default `notes`), plus an
  optional `after` anchor (default: end of the path). Notes are harness-visible
  bookkeeping and are never sent to the provider.

Every change in one entry resolves against the path as it stood before that
entry. Naming the same entry in a `drop` and a `replace` in the same edit is
rejected.

## Replay

`walk_history` in `crates/pa-core/src/session/history.rs` walks the root-to-leaf
path and applies each `context_edit` in path order. The view is derived, not
stored: a resumed session rebuilds the same view from the same rows. An edit
whose selector no longer resolves is skipped and counted in `skipped_edits`.

Because edits are tree entries, they are branch-scoped. A child that forks above
an edit never sees it.

## The record is separate

A drop removes an entry from the view only. The original message row remains in
the session file, and a lookup by entry id still returns its text. Nothing is
rewritten, so the original turns and every compaction archive stay inspectable.

## Effect on accounting

The newest usage observation describes the view as it stood when it was
reported. Dropping an entry above that anchor reduces the correction applied to
it; dropping the anchor itself marks it lost, and the next fresh usage
observation replaces it.

## Working practice

A view that carries its own state — paths, pids, commit ids, settled decisions —
in a leading block can drop the middle of a long session and stay coherent after
resume. Dropping rows that carry invariants loses those facts on the next
replay: the record has them, the view does not.

## Model surface

The model reaches this surface through three coroutines. `history.status()`
reports the request's `used` tokens, the window, the view estimate, how many
messages the request sends, the largest settled turns, and how many rows the
view hides; `history.read(selector)`
returns the exact text of one region, one item per turn, or, with a `query`, the
rows that match it;
`history.edit(selector, text)` performs one write. A
history selector names turns, not positions: turn 1 is the oldest turn of the
current request, and the newest turn is the one being served, so it is never
rewritten. An edit records the entry ids it names, so the write survives later
edits above it.

## Search

`history.read({"query": "llama-swap"})` searches the rows the request carries
for a case-insensitive literal match; surrounding whitespace in the query is
ignored. It returns at most 20 `matches`, each with the row's `turn`, `role`, a
120-character `preview` around the first hit, and its `tokens`. `count` is every
match found, so `truncated` is true when more exist than the cap returns. Notes,
rows an edit dropped, and assistant rows the tool-pair repair leaves out of the
request are not searched. A search only reads: `history.edit` refuses a `query`
selector, and the record is unchanged.
