# Context editing

A `context_edit` session entry lets the acting model reshape the history it is
sent, without rewriting the transcript. The record stays append-only; the view
becomes a projection of it.

## Entry shape

```json
{"type":"context_edit","id":"add14d86","parentId":"cbc2d323","timestamp":"2026-11-29T16:29:38.783Z","by":"agent","patch":{"hide":["9f3c1a"],"place":[{"id":"0b7e42","after":"a1c2f0"}],"notes":[]}}
```

`patch` composes the view by entry id. `changes` is the older vocabulary, still
written to a v3 log and still read on rows an older build wrote:

```json
{"type":"context_edit","id":"0d2b9e","parentId":"add14d86","timestamp":"2026-11-29T16:29:41.204Z","by":"agent","changes":[{"op":"drop","at":[6,17]}]}
```

`by` names who made the edit. The entry sits in the session tree like any other
row, as a child of the current leaf.

## Composition

`patch` names rows rather than positions, and applies all or nothing:

- `hide` — entry ids that leave the view.
- `place` — `{"id", "after"}` pairs importing a row the record already holds,
  positioned after the view entry `after` names; `after: null` places it at the
  start of the view. `history.edit` mints the replacement message as a real row
  before the commit, and that row becomes the text the request carries.
- `notes` — text appended to the view, never sent to the provider.

The rows a commit places are ordinary message rows: the record keeps them, a
lookup by id returns them, and a fork past the commit carries them. The commit
row itself becomes the active leaf, so the edit is the tip of the branch it
wrote.

Nothing here reads a position, so a commit replays wherever its ids still
resolve. If a hide names a row the view no longer holds, or a placement names a
row that is absent, unreadable, already in the view, or carries no message, the
whole commit is refused: the view keeps what it has and `skipped_edits` counts
it. The view shows more than the model asked for, never less.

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

A change list is the vocabulary of a build that predates commits, so it counts
view positions, and a position means a different row once a commit has composed
the record's view. Such a row is refused whole rather than applied to the wrong
rows: the composed view stands and `skipped_edits` counts it. The rule lives in
`HistoryWalk::apply_edit`, the one entry point replay and the write path share,
so `history.edit` refuses a positional plan before it appends anything instead
of accepting a row the next walk drops.

## Replay

`walk_history` in `crates/pa-core/src/session/history.rs` walks the root-to-leaf
path and applies each `context_edit` in path order: a `patch` by id, a change
list by position. The view is derived, not stored: a resumed session rebuilds
the same view from the same rows. An edit whose selector or names no longer
resolve is skipped and counted in `skipped_edits`.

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
request are not searched. A native archive's summary is a view-only entry with
no message, so `{"turn": 1}` returns it while a query cannot match it. A search
only reads: `history.edit` refuses a `query` selector, and the record is
unchanged.

## Collapse

`history.edit` on a span is the collapse. The rows the span covers leave the
request and `text` takes their place; there is no fourth verb, no `summary`
field, and no dry run. The edit computes the row it writes from the selector — a
`patch` on a v4 log, a change list on a v3 one — so a `changes` list beside the
selector is refused rather than silently dropped.

```python
await history.status()                      # largest[].selector names reclaimable turns
await history.read({"turns": [12, 19]})     # what would leave
await history.edit({"turns": [12, 19], "text": "…"})
```

The receipt names the pre-edit bounds after widening, both view sizes, the
request figure the next call reports, and the inserted notes the edit kept:

```python
{"ok": True, "action": "replaced", "turns": [[12, 19]],
 "before": {"entries": 42, "estimate": 94382},
 "after": {"entries": 30, "estimate": 73900},
 "used_after": 74120, "kept_notes": 0, "widened": False}
```

- **Whole turns.** A span widens outward to whole turns, and then across a tool
  call and its result when a queued message split the pair between turns: one
  side cannot leave without the other. The row's effect records `widened: true`,
  the receipt repeats it, and `/tree` appends `\u{00b7} widened`.
- **Text lands at the anchor.** A span that starts at the view root inserts
  before the first row (`after: "start"`); every other span inserts after the
  row before it, never at the end of the view.
- **`text=""` drops.** A rewrite that is not smaller than the span refuses
  `no-gain`; so does a span that holds only notes.
- **The archive stays compaction's.** A span that covers the summary the request
  replays refuses `covers-archive`, and its `fix` is the turns after the
  summary: `{"turns": [first_turn_after_the_summary, last_addressable]}`. A
  portable summary message and a native archive's view-only summary behave the
  same way: the summary owns turn 1 by itself, and the first kept turn behind it
  is turn 2, unless the first kept row is not a user message and so belongs to
  turn 1 with the summary. Because both kinds refuse, no edit can clear an
  archive; a further compaction is the only change that does.
- **Pairing.** A pair that would have to reach into the turn being served cannot
  leave together, so the call refuses `pairing` with nothing written.
- **Staleness.** A message appended between the snapshot and the write makes the
  plan address a different view. The call re-plans once; a second change refuses
  `stale` with nothing written.
- **Pinning.** Every record-backed boundary is stored as an entry id, which is
  what lets a commit replay after later edits above it. A view row an older edit
  inserted has no id, so a span that holds one cannot become a `patch`: it takes
  the change-list form, which counts view positions and says
  `anchorKind: "position"`. Once a commit has composed the view, that form is
  refused. An inserted note inside the span is kept and counted in `kept_notes`.
- **Turn numbers are derived.** They come from the view on every call and restart
  at 1 behind an accepted compaction. A receipt names the pre-edit numbers,
  never `HistoryEntry.turn`.

`{"at_end": True, "text": "…"}` appends a note the request never carries.

The effect is part of the row, in its own additive field, so a reader that does
not model it still applies the changes:

```json
"effect": {"kind": "collapse", "turns": [12, 19], "widened": false,
           "tokensBefore": 4182, "tokensAfter": 310, "anchorKind": "ids"}
```

A note an older writer put in `note` stays a string and still parses.

`/tree` renders the effect as `[edit turns 12-19 · 4,182 → 310 · −3,872]`, and
keeps `[context edit: N changes]` for a row without one.

A collapse writes the v4 start anchor and the effect record. A log at format v3
still takes a mid-view collapse and an `at_end` note: the writer drops `effect`
and stores only the changes, so the row stays v3. A span that starts at the
first turn needs the v4 start anchor, so on a v3 log it refuses `needs-v4`,
names the start anchor, and writes nothing.

## Format

`patch` is additive at format v4; there is no bump. A build from before commits
cannot decode the row, treats it as `Unknown`, and keeps walking the pre-edit
view, so the request is the pre-edit one with no refusal and no content loss. Its
`/tree` shows the replacement message as an ordinary sibling row. A v3 log never
receives a commit: `history.edit` writes the change-list form there and the file
stays v3.
