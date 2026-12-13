---
name: rlm-heartbeat
description: Manage agent-owned RLM heartbeats from the Python REPL. Use when the user asks the agent to start, create, schedule, or manage a heartbeat, unless they explicitly request the user's /heartbeat.
---

# RLM Heartbeat

RLM heartbeats are internal scheduled prompts for the current agent session.
They are separate from the user's visible `/heartbeat`: this skill cannot read,
replace, pause, resume, or clear that user-level heartbeat.

Call directly from the Python REPL:

```python
await rlm_heartbeat.create("check test progress", schedule="every 5m", label="tests")
await rlm_heartbeat.create("watch build", delivery_mode="follow_up")
await rlm_heartbeat.create("re-check after the deploy", schedule="in 20m")
await rlm_heartbeat.create("daily review", schedule="at 2026-12-13 09:00")
await rlm_heartbeat.create("trim context", trigger="context:75")
await rlm_heartbeat.create("welcome back", trigger="session:resume")
await rlm_heartbeat.list()
await rlm_heartbeat.update("job-id", status="pause")
await rlm_heartbeat.delete("job-id")
```

## Schedules

`schedule` accepts:

- a cron expression, unchanged (`"*/10 * * * *"`, `"@hourly"`);
- an interval of at least 10 seconds (`"every 30s"`, `"each 2h"`);
- a one-shot delay (`"in 20m"`);
- a local wall-clock one-shot (`"at 2026-12-13 09:00"`), or an ISO
  timestamp with `Z`/an explicit offset.

A one-shot fires once, then reports `completed` and is not replayed after a
daemon restart. A paused one-shot keeps its target. The listing's
`next_run_at_local` is the local wall clock; `missed_runs` counts occurrences
skipped while the daemon was down (the first due occurrence still fires once).

## Triggers

Pass `trigger` instead of a time schedule:

- `session:start` / `session:resume` — once per session at a worker bind;
  a restart inside the same session does not fire it again.
- `idle:5m` — once per idle interval, where idle means a settled turn with
  no attached client. Activity and attachment re-arm the interval.
- `context:75` — once when usage crosses 75%; it re-arms only after usage
  falls into the 5-point band (70%) and crosses again. `context:75:10` sets
  a 10-point band.
- `compaction:settled` — once per compaction attempt, with `ran`, `skipped`,
  `failed`, or `aborted`, and the first kept entry id when one exists. A
  failed attempt carries the error text.

Context and compaction triggers share a one-minute delivery cooldown per
session, so a session that crosses 90% and then compacts gets at most one
prompt. A trigger hook has no `next_run_at`; its listing carries `trigger` and
`trigger_armed`.

## API

- `await rlm_heartbeat.list(include_inactive=False)` — list this session's
  internal RLM heartbeats. By default this includes active and paused entries.
- `await rlm_heartbeat.create(instruction, interval=None, label=None,
  delivery_mode=None, schedule=None, trigger=None)` — create a heartbeat.
  The default is every 5 minutes. Pass `schedule` for a cron, interval,
  one-shot delay, or local at-time; `interval` is the older name for the same
  field and cannot be combined with it. Multiple heartbeats may run at once;
  use labels to distinguish them. `delivery_mode` is `"steer"` (default) or
  `"follow_up"`.
- `await rlm_heartbeat.update(id, instruction=None, interval=None, label=None,
  status=None, delivery_mode=None, schedule=None, trigger=None)` — update one RLM heartbeat
  by id. `status` may be `"pause"` or `"resume"`; `delivery_mode` may be
  `"steer"` or `"follow_up"`. A one-shot keeps its target while paused.
- `await rlm_heartbeat.delete(id)` — cancel one RLM heartbeat by id.

## Delivery mode

Each heartbeat has a delivery mode controlling how the scheduled prompt reaches
the session when it is busy:

- `steer` (default): interrupt the current turn so the heartbeat runs promptly.
- `follow_up`: wait for the current turn to finish before running the heartbeat.

## Rules

- Use this when the user asks you to start, create, schedule, or manage your own
  heartbeat without explicitly referring to `/heartbeat`.
- Use this only for agent-internal recurring checks and long-running task
  coordination.
- Do not use this skill to satisfy a user's request to configure `/heartbeat`;
  that is a separate user-level surface.
- Keep heartbeat instructions specific and actionable so each recurring turn
  knows exactly what to inspect or continue.
