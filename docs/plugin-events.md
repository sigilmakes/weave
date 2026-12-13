# Plugin events

A session-local event slice: an enabled plugin publishes attributed events into
the session that owns it. The event row is durable canonical history. A
`react` or `prompt` turn is best-effort and is never replayed after a restart.

This is not a plugin-to-plugin bus and has no outbound routing.

## Producer declaration

```lua
return {
  name = "weave_mpv",
  events = {
    { name = "mpv", description = "mpv playback segments", media = true },
  },
  -- exports/commands/hooks...
}
```

A plugin declares at most eight sources. `media = true` is required before a
subscription or grant may carry media.

## Explicit subscription

The subscription is the opt-in. It is bound to the owning session and the
active branch at grant time.

```
/events observe <plugin>/<source>
/events react   <plugin>/<source>
/events prompt  <plugin>/<source> --media
/events off     <plugin>/<source>
```

The source may be omitted when the plugin declares exactly one active source.
Modes form a ceiling: `observe < react < prompt`. A producer may request a
lower mode per event. An omitted `mode` follows the effective grant: the lower
of the live subscription and the handoff ceiling. A mode-only `/events` change updates every live handoff for that source on the
current branch path in place (sibling-branch tokens are untouched), so an
active watch follows it without a restart. Lowering either path to `observe`
cancels a pending wake for that exact source; the event row stays canonical and
the subscription and live token remain valid for a later raise.
`/events <mode> <plugin>/<source> --media` is the host way to enable media on an active watch; omitting `--media`
preserves an enabled media grant. This is a host-owned
grant update; an external producer holding the token cannot change it, and an
explicit event mode can only lower the effective grant.

A plugin's own export or command may also call:

```lua
ctx.call("events.subscribe", {
  source = "mpv", mode = "react", media = true,
})
ctx.call("events.handoff", { source = "mpv" })
```

`events.subscribe` and `events.handoff` are available to plugin exports and
commands. Hooks, providers, and context-strategy callbacks cannot issue grants.
A mode-only subscription change preserves the current media consent; `/events
off` then a fresh subscription, or a plugin `events.subscribe({media = false})`,
drops it. An active handoff follows the live subscription for both mode and
media; the host `/events` path updates existing tokens in place, while a plugin
`events.subscribe` only changes future grants and cannot raise an existing
token by itself.

## Local helper handoff

`events.handoff` requires an existing enabled subscription for the same
plugin/source. It returns:

```json
{
  "token": "wv-evt-<32 hex>",
  "expiresAt": 1760003600000,
  "session": "<active session id>",
  "source": "mpv",
  "mode": "react",
  "allowMedia": true
}
```

The token is server-bound to the plugin generation, session, branch, source,
consent epoch, media scope, and delivery ceiling. It expires after six hours,
aligned with the helper's hard lifetime; each call mints a new token and at
most eight live tokens per source are kept. Publish re-checks the live
subscription, consent epoch, branch ancestry, and token at commit time, so a
stop, reload, revoke, or branch move during media decode records no row. The response carries `expiresAt`
and `lifetimeMs`.
There is no generation value in the response and no renewal by omission.

The plugin must pass the token to its local helper over stdin, an inherited fd,
or a `0600` read-once file that the helper unlinks immediately. Never put it in
argv, the environment, a settings file, a session row, a transcript, a log, or
a diagnostic. The host redacts `wv-evt-...` spellings from command results and
event text, but that is hygiene, not the permission boundary.

## Publish ingress

The helper connects to the supervisor socket (the daemon's normal client
socket), reads the server's `daemon_hello` line, then writes one JSON line:

```json
{"type":"command","id":"mpv-1","protocol":{"name":"prime-agent.daemon","version":7},"command":{"type":"plugin_events","activeSessionId":"<session from handoff>","op":"publish","handoff":"wv-evt-...","event":{"eventId":"mpv-42","mode":"react","text":"...","data":{"k":"v"},"media":[{"path":"/abs/clip.mp4","start":0,"end":15.0,"fps":0.5,"maxFrames":8,"maxDimension":640,"audio":true}]}}}
```

The event object has no `source`; identity comes only from the token. The
response is a normal daemon line:

```json
{"id":"mpv-1","command":"plugin_events","success":true,"data":{"status":"accepted","eventId":"mpv-42","delivery":"react","generation":"...","wake":"best-effort"}}
```

Receipts are `accepted`, `duplicate`, or `rejected` with a `reason`:

| reason | action |
| --- | --- |
| `accepted`, `duplicate` | delete the spooled event |
| `revoked`, `disabled`, `not-subscribed`, `stale-generation` | stop the watcher; a new explicit start is required |
| `invalid` | drop the item |
| `storage-limit` | stop; canonical event storage reached `limitBytes`; start a new session (never delete history) |
| `budget` | stop; a remaining non-storage budget was reached |
| `rate-limited` | retry with backoff (10 events/minute, burst 5, observe included) |
| `timeout`, `unavailable` | retry the same item with a bound |

`accepted` means the row is durable. `wake` is `best-effort` for react/prompt
(the row survives even if the wake is lost), `skipped` when a post-commit
revalidation could not deliver the wake (the receipt warning names the cause),
and `none` for observe. A pre-commit rejection with reason `unavailable` added
no row; retry the same item. `revoked` still means stop and start again.

## Delivery and suppression

- `observe`: row only; no turn and no inference.
- `react`: one background wake; a no-op reply is empty and renders no rows.
- `prompt`: the wake is visible in the queue while the session is busy.

A burst from one `(plugin, source)` replaces the pending wake, so one turn
reads all event rows. This slice has no queue-depth rejection: the coalesced
wake is the backpressure. `#204`'s 64-item overflow reason is not produced;
record it as a divergence.

Wakes are paced per `(plugin, source)` so one noisy feed cannot consume another
source's allowance. A 15 second clip cadence is 240 wakes per hour, so the
allowance is 240 wakes per source per rolling hour; the session-wide publish
bucket (10 per minute, burst 5) remains the aggregate backstop. Wakes are
suppressed to `observe` with a warning under these conditions:

- the same source woke a turn less than 2 seconds ago (`pacing`);
- the source has used 240 wakes in the rolling hour (`source-hourly`);
- a publish from the same plugin/source that caused the running event turn
  (`self-delivery-suppressed`).

A busy session coalesces a burst into one pending wake; the receipt notes the
coalesced wake. Suppression never drops the durable row. `/events` reports the
effective pacing constants and per-source `wakesThisHour` and
`lastSuppressed` reason under `wakePacing`.

## Context projection

Only event rows whose subscription is still enabled, whose consent epoch still
matches, whose branch anchor is on the live root-to-leaf path, and whose source
is still active project into model context. A window-backed restore keeps the
active branch's full id set from its backward walk, so a pre-window anchor
classifies exactly without hydrating history; sibling rows stay out.
Disabling and re-enabling creates a new epoch, so old rows stay canonical but
never re-enter context. The model sees the newest 16 event rows within 64 KiB
of text (including `dataBytes`), the newest 4 media rows, and 16 MiB of media bytes; an omitted prefix is replaced by one
core-owned budget marker. Event text is framed as untrusted external data.

## Media and bounds

- text: 8 KiB, truncated with a warning;
- data: object, 8 KiB, rejected if larger;
- media: 4 attachments, 16 MiB decoded per event, 24 frames, 1 MiB/frame,
  60 seconds audio;
- context text budget: 64 KiB across the newest 16 rows;
- context media budget: 16 MiB across at most 4 rows;
- canonical event storage: 1 GiB per session (text, data, media); reaching it
  rejects new events as `storage-limit` with the used and limit bytes, never
  deleting history;
- subscriptions: 32.

Media decode is bounded to 25 seconds for the whole event, in parallel. A
timeout strips media and still delivers text. Media paths must be regular
files; symlinks, devices, and FIFOs are rejected. Media outside the grant is
stripped before decode.

## Lifecycle

`stop`, `disable`, `reload`, session close, and branch retirement revoke live
tokens and pending wakes immediately. In-flight publishes fail closed. Stop
never flushes a final clip. A branch move makes queued wakes stale and drops
them; a publish from another branch returns `revoked`. There is no wake replay
on resume.

Rows remain canonical after revocation. They project again only if a new
explicit start establishes a new consent epoch for the same source; rows from
the old epoch stay hidden.
