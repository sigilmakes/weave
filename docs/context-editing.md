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
`history.search` and `history.read({"entry": "..."})` are the model-facing path
to that record; neither one changes it.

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

The model reaches this surface through four coroutines. `history.status()`
reports the request's `used` tokens, the window, the view estimate, how many
messages the request sends, the largest settled turns, and how many rows the
view hides; `history.read(selector)` returns the exact text of one view region,
one item per turn, or one recorded row named by `entry`;
`history.search(selector)` scans the record or the live view;
`history.edit(selector, text)` performs one write. A view selector names turns,
not positions: turn 1 is the oldest turn of the current request, and the newest
turn is the one being served, so it is never rewritten. An edit records the
entry ids it names, so the write survives later edits above it.

The live view stays the authority for edits and for turn reads. Record search
and the entry read exist because the view is what the model already sees:
rows hidden by an edit, covered by compaction, stranded by the tool-pair
repair, replaced by a rewrite, or recorded on another branch are not in it, even
though the append-only record keeps them.

## Search and record reads

`history.search({"query": "llama-swap"})` searches every recorded row for a
case-insensitive literal match; surrounding whitespace in the query is ignored.
The default `scope` is `record`. `{"query": "...", "scope": "view"}` searches
only the rows the request carries, which is the narrower question. Both scopes
return the same shape:

```python
{"ok": True, "count": 2, "truncated": False, "matches": [
    {"entry": "9f3c1a", "role": "tool", "preview": "… llama-swap …",
     "tokens": 412, "place": "covered"},
    {"entry": "b7e210", "role": "user", "preview": "llama-swap again",
     "tokens": 8, "place": "in_view", "turn": 12}]}
```

Each match names the recorded row that owns the text, not a synthetic id. At
most 20 matches are returned; `count` is every match found, so `truncated` says
more exist than were returned. `place` is one of:

- `in_view` — the matched text is in the current view and the request carries
  it.
- `dropped` — an edit removed the row from the view.
- `covered` — a compaction summary covers the row.
- `unpaired` — the tool-pair repair removed a result whose call is not in the
  view.
- `off_path` — the row is recorded on another branch.
- `not_sent` — record text the request does not carry: a note, the pre-edit text
  of a replaced row, or an assistant row whose calls were stranded.
- `stale` — the row is an edit that no longer resolves and the replay skipped.

`turn` is present only when the matched text sits in the current view. A hidden
row's old turn number is not a current position, so it is not reported; a live
hit reports the turn the text is in now. A note is never sent to the provider,
so it is `not_sent`, but its view position still has a `turn`. A replaced row's
pre-edit text is readable, but the view carries different text at that row, so
it has no `turn`.

`history.read({"entry": "9f3c1a"})` returns the exact text a recorded row
stores: `entry`, `text`, `tokens`, and `truncated`, with the same 64K-character
cap as a turn read. For a message row that is the message text. For an edit row
it is the text the row carries — the legacy `changes` insertions, a composition
commit's `notes`, or a legacy `note` — joined in that order. A row with no text
refuses `no-text`, and an id that is not in this session refuses
`unknown-entry`. The read is read-only: it never composes a view and never makes
a hidden or off-path row editable.

Record search covers both log formats without a new one. On a v3 log, text that
a legacy `changes` edit inserted is stored in the edit row; the search reports
that edit row's id and the read returns the text, even if a later edit dropped
the inserted row from the view. On a v4 log, a composition commit's `notes` are
handled the same way, and the replacement messages the commit places are
ordinary recorded rows with their own ids. A native archive's summary is a
view-only entry with no message; record search finds its compaction row and
`{"turn": 1}` returns the same text, while a view search looks only at message
rows the request sends.

The scan is linear over the session file. There is no sidecar, no index, no
format change, and no cross-session search. `history.edit` stays live-view-only:
it refuses an `entry` selector, a `query` selector, and a record row the view
does not hold.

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
