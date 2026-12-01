---
name: agent-observe
description: Read-only roster and observation of an agent's parent, siblings, and direct children. Use to discover reachable agents and to inspect family status and bounded recent-message previews without mutating sessions.
---

# Agent Observe

Observe the current agent's nuclear family through the local daemon: parent,
siblings, direct children, and self. `list_agents` is the one family roster and
covers every member `agent_message.send` can reach. `get_agent` and
`recent_messages` hydrate an inactive child before reading it. They cannot read
a root sibling that has no live session in this worker.
This skill is read-only: it can list family sessions, inspect one session, and fetch
bounded recent message previews. It cannot prompt, steer, clear, kill, rename, or
otherwise mutate another session.

Call directly from the kernel:

```python
children = await rlm.list_subagents()
child = next((item for item in children if item.active_session_id), None)
if child is not None:
    worker = await agent_observe.get_agent(child.session_name)
    recent = await agent_observe.recent_messages(child.session_name, limit=6)
    # Deletion is a parent-owned RLM operation, not an observe mutation:
    await rlm.delete_subagent(child)
```

## API

- `await agent_observe.list_agents()` returns `{agents: [...]}`, the full
  nuclear family: parent, siblings, and direct children, active or not, with
  your own row marked `isCurrent`. Each row carries `activeSessionId` (absent
  when the member has no live session), `sessionId`, optional `sessionName`,
  `relationship` (`parent`/`sibling`/`child`), `runtimeKind`, `status`,
  `activity`, `isCurrent`, `isStreaming`, `isCompacting`, `attachedClients`,
  `queuedCount`, and `isSessionActive`. Address a member with
  `agent_message.send` using its `relationship` plus its `sessionName`, or its
  `sessionId` when the member has no name. For direct children,
  `await rlm.list_subagents()` also exposes the parent-owned roster rows.
- `await agent_observe.get_agent(target)` returns `{agent: {...}}` with one
  live agent summary in the shape above, and fails when the target is not
  reachable. `target` is resolved like other live-session selectors: active id,
  session id/name, or unambiguous suffix.
- `await agent_observe.recent_messages(target, limit=8, max_chars=800)`
  returns `{messages: [...]}`, up to `limit` bounded previews with `index`,
  `role`, `timestamp`, `text`, `truncated`, `toolCalls`, and `customType`.
  `limit` must be 1-50, and `max_chars` must be 80-2000.

## Safety

- This skill is read-only and exposes no mutation commands.
- Targets outside the nuclear family are rejected; transcript reads follow the
  same family rule as messaging.
- Message access is bounded by count and per-message character limit.
- Prefer status and recent previews for orchestration. Ask the user before
  using observed context to steer or message another session.
