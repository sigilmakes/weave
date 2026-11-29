# Changelog

Release notes for Weave. Historical TypeScript release notes are
recorded in the [TypeScript changelog](https://github.com/PrimeIntellect-ai/prime-agent/blob/v0.9.8/packages/coding-agent/CHANGELOG.md).

## [0.1.1] - 2026-11-29

- Codex catalog discovery now queries at the current client-version ceiling and projects the ids it discovers through the builtin Codex template, so `gpt-6.2-sol` resolves with the context limit and rates the API reports instead of the gpt-5.5 fallback.
- A builtin provider can carry discovered ids that the curated catalog does not list; custom providers keep rejecting them.
- Ollama Cloud costs are derived from each model's published rate page, including the weekday peak window and off-peak half rate, instead of being recorded as zero.
- A rate fetch that fails keeps the last-good rates; with no cached rates the model records zero and the reason is logged.
- `scripts/session_costs` rewrites recorded session costs byte-for-byte from those rates, with a dry run, manifests, and restore.
- Documented `context_edit` session rows: what they persist, how replay re-derives the view, and what the append-only record keeps.

## [0.1.0] - 2026-11-29

- A corrupted line in the RLM spawn ledger is now skipped and logged instead of failing every ledger read, so session listings and new subagent spawns keep working.
- Idle passivation now defers while a command to the session is still in flight (for example adding a heartbeat or cron job), so such a job no longer stays dormant until the session is resumed.
- On macOS the daemon no longer spawns a `ps` process for every client connection and every process-liveness check; start times and zombie states are read in-process from the kernel's process record, cutting idle battery drain.
- The chat title and the agents view now include the spend of deleted subagents, and both show the same number.
- Large sessions reopen faster: the usage scan is saved when a session closes and reused on the next open.
- Removed the `-t/--tools`, `-nt/--no-tools` and `-nbt/--no-builtin-tools` flags. They were silently ignored; they now fail as unknown options.
- `/update` in the TUI no longer hangs on an installer prompt or swallows keystrokes: the installer now runs detached from the terminal.
- The daemon no longer wakes up every second for each session it keeps running across a restart or update: it now waits on the operating system's process-exit notification (kqueue on macOS, pidfd on Linux), which cuts idle battery drain. On macOS this also stops a `ps` process being spawned every second for each such session.
- ACP sessions and TUI `--no-session` sessions are now owned by the client that created them: they are never idle-passivated, and their agents-view row is removed when they stop instead of lingering as a passive row that cannot be resumed.
- Messaging a subagent whose worker was idle-passivated now wakes it and delivers the message, instead of failing with "Unknown active session".
- Nightly updates download the nightly installer directly instead of going through the stable installer first.
- A malformed escape sequence containing a non-ASCII character (for example, Option-key input mixed with Cyrillic or accented text) is now passed through as typed text instead of crashing the terminal UI.
- A session file whose header id is not a plain file name (for example `../x` or an absolute path) is now treated as an invalid session, so its artifacts can no longer be written outside the session-artifacts folder.
- `prime-agent list` and other daemon commands no longer hang until they time out when a busy daemon sends a large response slowly.
- A subagent that fails because its task cannot be delivered, or whose worker becomes unreachable, now sends a failure notice with the error to its parent, and a goal waiting on it resumes.
- Cancelling a running prompt by its admission id now reports it as `owned` instead of `cancelled`, and with `cancelOwned` the cancel now stops the turn.
- On Linux the daemon no longer spawns a `ps` process each time it checks the identity of a process that has already exited (stale session leases, session reuse, update checks).
- Agent runs no longer stall the session while recording git state: the git checks at the start and end of each run now run in parallel in the background instead of blocking other work on the session.
- Long lines inside fenced code blocks now wrap onto the next row instead of being cut off at the edge of the terminal.
- An ipython cell that mostly runs shell commands now shows as `bash` in its collapsed card, with its first `bash()` command and how many more it ran, including commands run through helper functions.
- A prompt stashed with ctrl+s now returns to the empty prompt box after you send another prompt, as it did in the TypeScript version.
- ACP sessions run one prompt turn at a time: a prompt sent while a turn runs, or while a cancel is stopping it, is refused instead of overlapping it; a cancel now stops only its own turn, and a failed turn no longer reports itself as finished.
- The installer's `--force` no longer stops the daemon the install runs under, waits for the normal drain before signalling a stuck daemon, and no longer leaves a temp directory behind when it exits early.
- After a daemon restart or update, a parent session lists its subagents again, and messaging one wakes it as the parent's subagent, instead of rlm.list_subagents() coming back empty.
- Each model request now carries a request id header, and each session writes a semantic-edge ledger (request, subagent and compaction events) matching the TS agent.
- ACP mode over the daemon now rejects an `initialize` request with invalid params (for example a string `protocolVersion`), as the TypeScript version does.
- `--mode acp` no longer falls back to a separate in-process engine when the background service cannot start: it now requires the daemon, and a startup failure prints `Error:` and exits 1, like the TypeScript version. A `session/cancel` sent as a request instead of a notification now answers "method not found", like the TypeScript version.
- ACP mode now reports heartbeat schedule changes and shell commands that another client runs in the session (as tool calls), and leaves out empty tool output, like the TypeScript version.
- ACP `session/new` now clears the connection's MCP servers when admitting them fails or times out, so servers the worker applied before a lost acknowledgement no longer stay admitted, matching the TypeScript behavior.
- ACP prompts now finish only once the subagents they started have finished: the completion update reports how many were still running, the final update reports zero, and cancelling or closing the session cancels them. Closing stdin no longer waits for running work to finish.
- ACP mode over the daemon now honors the session flags: without `--no-session` the conversation is saved like any other session and `--resume`, `--continue`, `--fork` and `--session-dir` open or place it; only `--no-session` sessions belong to the editor's connection and end when it disconnects, and `session/close` stops the running work without ending the session.
- ACP prompts and other long daemon requests (waiting for a turn, idle or headless completion, compaction, tree navigation, session start) now wait up to 24 hours like the TypeScript daemon instead of failing with "Session worker timed out" after 10 minutes, and a session worker that dies mid-request now fails it right away instead of after its restart.
- The daemon now always delivers a turn's events before the reply that ends the turn, and ACP mode no longer waits up to 30 seconds after some turns before answering.
- Added the `rlm.rename(new_name, session_id=...)` kernel function: renames the calling session (no `session_id`) or a direct child selected by spawn handle, `list_subagents()` row, or session id — never by child name — reusing spawn-name validation and daemon-owned sibling uniqueness; the renamed session gets a `Session renamed `old` -> `new`` transcript notice (suffixed ` by parent` when a parent renamed it), and the kernel readiness check now requires a runtime with `rlm.rename`.
- Agents view: the rename affordance (ctrl+r / `/name`) now also applies to subagent rows, which carry the same renameable session identity as top-level agent rows.
- A request that a crashed session worker never answered now fails with "Daemon worker socket closed", the same error the TypeScript daemon reports.
- Client-owned sessions (`--no-session` ACP and TUI sessions) now stop 30 seconds after their client disconnects without closing them, or 30 seconds after a daemon restart if the client does not reconnect, instead of running on hidden until the daemon stops.
- Clicking a compaction summary, a skill invocation, or an injected prompt (heartbeat, goal, subagent status) in the transcript expands or collapses it again.
- openai-completions streams no longer hang forever when a server keeps the response body open past the `data: [DONE]` marker (a persistent SSE channel with no content length, chunked terminator, or half-close): the stream now ends at the marker like the TypeScript SDK, so the turn runs its tool call instead of waiting silently for an EOF that never comes.
- A `maxTokens` configured in models.json (or a per-model override) now reaches the provider unchanged instead of being silently clamped to the 32000 default output ceiling; catalog models keep the default ceiling ([#755](https://github.com/PrimeIntellect-ai/prime-agent/issues/755)).
- The Windows one-liner is real again: the release pipeline publishes `install.ps1` (the stable-channel render, the channel's own base + fallback to beta when stable carries no Windows build) on every beta cut instead of waiting for a first Rust stable that has not been cut, and the README's PowerShell command points at the copy that actually serves (the merged repo file, the same route the Windows battery installs from) instead of the domain prefix that 404s.
- Session resume no longer wedges when the saved state held a `bash()` handle: snapshots skip live process handles, whose restore reopened a stale fd number and killed the restored kernel's event loop. Restoring also refuses to reopen any pickled raw fd number (legacy snapshots, user pipe objects), failing just that saved name instead of the whole kernel. A kernel that drops a protocol frame now logs it to kernel-stderr.log instead of failing silently. A timed-out request whose code was still being sent to a stalled kernel no longer leaves the kernel permanently busy; the kernel restarts instead.
- Internal: daemon log, panic, and test assertion messages no longer print session ids or fixture API keys (CodeQL `rust/cleartext-logging` cleanup).
- ACP mode now resolves a prompt turn whose final model response stopped at the provider's output-token limit with `stopReason: "max_tokens"` instead of `end_turn`, so a truncated answer is no longer indistinguishable from a finished one (the TypeScript version does not map the truncation case).
- A spawned subagent's kickoff task now renders as an agent message from the parent (labeled `[task from parent]`) instead of an unlabeled user message, and spawn prompts are no longer expanded as slash commands or prompt templates, matching the TypeScript version.
- `prime-agent update` on a Homebrew-managed install (Cellar formula or Caskroom cask) no longer attempts an installer self-update: it now refuses and points at `brew upgrade prime-agent` (or `brew upgrade --cask prime-agent`).
- Model output streamed over HTTP no longer shows replacement characters in place of CJK characters or emoji when a provider's chunk boundary lands inside one: the stream holds the split bytes and decodes the character once it is complete.
- The `/` and `@` autocomplete dropdowns now open, and drag auto-scroll keeps scrolling, while a reply streams, instead of waiting for the stream to pause.
- With many agents running, session workers send at most one roster update at a time and no longer look up model details while holding the session lock, which cuts background CPU during subagent fan-outs and keeps state queries responsive.
- Listing agents (CLI list, resume preflight, the agent roster) and spawning a named session no longer stall behind one unresponsive session worker: resident summaries are read concurrently under a short per-worker bound that degrades an unreachable worker to its recovering row, and the saved-session and scheduled-jobs roster scans moved off the supervisor's runtime threads.
- Session workers whose registration reaches an interrupted stop now retire and release their session lease instead of repeatedly registering and re-running the stop after a daemon restart.
- Print and JSON runs now release their session lease after the runtime stops, including error exits and panic unwinding, so detached session writers finish or are cancelled before another run can reopen the session.
- Daemon housekeeping now reclaims dead-owner session leases and obsolete cache files, retains recent socket logs, and removes retired worker recovery journals only after their writer is proven gone. Journals with unverifiable ownership and flat TypeScript update status records are preserved. Premature explicit lease releases on RPC disposal and orphan teardown have been removed.
- Print-mode goals consume eligible empty-turn backoff wakeups and report the no-progress continuation cap rather than silently losing further progress.
- Opening a session no longer scans the whole RLM spawn ledger and the whole session-artifacts tree: only the opened parent's own subagents are re-listed, and a create that makes a brand-new session skips the scan, so session opens stay fast as the ledger grows.
- Keep a submitted prompt draft consumed when the daemon connection closes before its reply, preventing an accidental duplicate submission after reconnect. Inspired by [Pi Durable](https://github.com/earendil-works/pi/tree/main/packages/durable) and [Pi Pocket's §05 “Exactly once” explanation](https://tannermidd.github.io/pi-pocket/durable.html#once).
- Replacement session workers stay supervised after re-registration, and failed worker relaunches after an abandoned update resume crash recovery instead of leaving the session unsupervised.
- Agents view: the selected agent's row now expands to show its latest `rlm.progress_note` (live child progress) while it runs.
- Progress notes fit narrow panes and clear before an aborted run is published as idle.
- HTTPS clients and Codex WebSockets now trust operating system certificate authorities alongside bundled roots, and honor custom CA bundles supplied through `NODE_EXTRA_CA_CERTS`, including the default proxy streaming path.
- Daemon recovery journals now preserve intact records and safely remove an incomplete trailing record after a crash, including a cut in Unicode text, so subsequent records survive reopening. Healing syncs worker recovery data before replacement and stops on journal read failures instead of rewriting unreadable data.
- A parent session's usage and cost totals include its subagents' usage again: child usage attribution rows are written to the parent's transcript file, so live totals count child cost and a resumed parent keeps it, matching the TypeScript version.
- Attribution retries are idempotent: each row keeps the stable identity of its frozen report, and a re-delivered report appends nothing once that identity is already in the transcript, so a partial save or a lost cursor cannot double-count child usage.
- Wrap complete sign-in URLs and login actions in narrow terminals, giving the onboarding login panel more space when needed.
- Upgrading from the npm package no longer deletes the native `prime-agent` command when npm and the installer share a bin directory, even if the npm uninstall fails or is interrupted. The installer now fails when the installed command cannot answer `--version`, instead of reporting success with a broken command.
- On macOS, socket paths are now checked against the native 103-byte limit, and a long `TMPDIR` (for example under Nix) no longer breaks the daemon: its sockets move to `/tmp/prime-agent-<uid>` when the default location would be too long.
- Settings changes preserve unrelated and concurrently updated fields, and no longer overwrite a settings file that failed to parse. Adding the first MCP server also recovers from the null server map written by older settings saves.
- `mcp.config` host requests now resolve integrations live: an MCP server connected or configured mid-session (e.g. through `/mcp`) is dispatchable from the kernel without restarting the session.
Added a configurable auto-compaction percentage with five-point settings steps, retention-aware triggering, and preserved model output headroom.
- On macOS, a long `TMPDIR` no longer breaks the daemon socket for installer and npm installs: when the default socket path would exceed the 103-byte limit, it moves to `/tmp/weave-rust-<uid>`.
- The kernel's `model.info` and `compact.status` context window now follow daemon model switches (set_model, cycle_model, and provider failover) instead of reporting the session-creation model.
- Mermaid code blocks in the chat render as Unicode diagrams again: flowcharts, sequence, class, and state diagrams draw inline while the answer streams, the `markdown.mermaid` setting (`off`, `final`, `streaming`) now takes effect, and a diagram wider than the pane keeps its source text.
- Stopping a session persists its durable stop intent before the worker is told, so a supervisor that dies mid-stop, or a worker that ignores the shutdown, is never adopted as healthy; a worker that refuses the stop clears the intent again.
---
kind: fix
area: daemon
---

A wire `kill` of a session whose worker was mid-adoption now re-asks the worker
instead of failing with `AdoptionConflict`: the pending caller's ACK lands within
milliseconds, and a hard stop must not be refused by that handshake. A refusal
that outlives the two-second window still stands — an owed accounting close
stays refused.
- CI runs the `check` and `workspace` gates at the same time instead of queueing one behind the other, and each job uses eight build jobs rather than two.
- A custom theme is loaded before the first frame, so opening the TUI no longer flashes the default palette; a theme that fails to load reports a warning row and keeps the default, and a slow read never holds the surface for more than a quarter second.
- A flowchart with a titled subgraph that has no member nodes (`subgraph x ["label"] end`) no longer kills the process: it panicked the Rust renderer with "no entry found for key" on any diagram that reaches the layered engine. The fork now pins a patched `mmdflux` 2.6.1 (`vendor/mmdflux`) that keeps such subgraphs inside the compound set; layout completes, the rest of the diagram draws, and the empty cluster contributes no bounds (its source shows via the existing fallback). Upstream `kevinswiber/mmdflux` has not addressed it as of 2.6.1.
- A new attach-path e2e regression covers the titled-empty-subgraph poison end to end: the scripted engine sends the poisoning fence, the headless verifier attaches to the settled turn (the report's manual in-session check, now automated), and asserts the surviving clusters draw, the empty cluster is omitted, and a follow-up turn still settles.
- The terminal is no longer frozen on a pre-edit transcript slice after a Ctrl+G external-editor handoff that started during a streaming turn: the suspend flush's measurement pass now brackets its mode-flag side effect, so the fullscreen compose keeps re-anchoring at the live tail, and the next turn paints on return.
- A PTY regression test drives the real supervisor and TUI end to end (paced faux streaming, a scripted editor that appends a marker mid-turn) and asserts the tail still paints after the handoff plus a follow-up turn.
- The MCP service catalog is gone: the daemon no longer ships or serves a compiled catalog of services, its catalog browsing and search surfaces are removed, and `/mcp` plus `pa mcp list` show only the servers configured in `mcpServers` and the built-in integrations. Generic MCP tools, `mcp.begin_login`, and OAuth login keep working, and `mcpCatalogSources` is no longer a setting. The kernel `mcp` module drops `list_connections`, `list_plugins`, and `search_plugins`; `mcp.search_tools` now searches one named connection.
- Child sessions write artifacts to the agent's `session-artifacts` tree instead of nesting a second tree under their parent's partition, and `list --check` / `sessions --check` report every nested root with its size.
- `prime-agent sessions delete [--dry-run] <id>...` removes a saved session's artifacts, kernel state, log, and info cache, refuses any live session, and removes nothing if any id in the list is live or unknown.
- `prime-agent sessions -a` shows each session's file-backed id, log size, and artifact directory size beside the existing status columns.
- Removed the Snapcompact compaction strategy, its builtin plugin, renderer, and bundled assets. The builtin rolling chain now uses server-side compaction, then standard summarization.
- Sessions that still hold a Snapcompact context archive now report the session id, the serde reason, and that the session file was left unchanged, then are skipped. No session file is rewritten, moved, or deleted.
- A custom `plugins.default_context.config.compactors` that still names `snapcompact/snapcompact` now fails compaction with `context contribution is not active: snapcompact/snapcompact`; remove the route.
- A `"snapcompact": {"enabled": true}` settings block now fails plugin reload with `plugin snapcompact needs an explicit path`; remove the block.
- A session now records model-authored `context_edit` entries, and the kernel binds a `history` namespace: `index()`, `path()`, `get(selector)` and `edit(changes)` read and change the view a request is built from without touching the recorded conversation.
- The system prompt gains a `## History` section that explains the session tree, the selectors, and what an edit costs.
- The TUI session tree shows a `context_edit` row as the number of changes it makes and includes the change text in search.
- The product is now Weave and the CLI binary is `wv` (version 0.1.0). Installers, update paths, and release assets use `share/weave`, `.weave-install`, and `wv-*`; an existing Prime Agent install must rerun the installer.
- The installers, the npm bridge, and the release manifests now use `~/.weave/agent` as Weave's default state directory instead of `~/.prime/agent`.
- The Rust daemon socket namespace is now `${TMPDIR:-/tmp}/weave-rust-<uid>/daemon.sock`, with the hashed `/tmp/weave-rust-<uid>-<hash>/daemon.sock` fallback for a deep TMPDIR; the TypeScript `prime-agent-<uid>` socket stays in place for migration detection and cleanup.
- The default state directory is now `~/.weave/agent` (sessions, settings, skills, logs, and the kernel venv all move together; the project config directory follows as `.weave/agent`).
- The old `~/.prime/agent` directory is not read automatically: use `PRIME_AGENT_CODING_AGENT_DIR` to point at it.
