# Agent harness architecture

Status: Phase 1 skeleton lives under `agent/` as its **own** Cargo workspace (`agent/Cargo.toml`). No chat UI and no GPUI hooks yet.

ORRRCSVS adds the agent harness beside VSRustium without absorbing the port. Upstream left AI features out of VSRustium on purpose; this overlay is where that work lives until a later phase adds thin integration points.

**Feature checklist:** [`FEATURES.md`](FEATURES.md) — every agentic feature, unique gap, phase, and MVP cut. Update statuses there when work lands.

**In-editor Graphify (C2 UI):** `native/crates/app/src/workbench/graphify.rs` — Explorer button + palette + folder-open offer call `graphify update` off the UI thread. Keep further agent-tool integration under `agent/`.

## Crates (Agent OS Phases 1–10)

| Crate | Path | Role |
|---|---|---|
| `agent-core` | `agent/crates/agent-core` | Loop, providers, tools, modes, context assembly, settings, path policy, disk `ThreadStore` |
| `agent-mcp` | `agent/crates/agent-mcp` | MCP client over stdio and HTTP JSON-RPC; registers `mcp__<server>__<tool>` tools |
| `agent-storage` | `agent/crates/agent-storage` | SQLite WAL pool (`.orca/agent-os.db` + `~/.orca/User/agent-os-user.db`), versioned 21-table Agent OS relational schema, core IDs & lifecycle state machines, transactional outbox rows |
| `agent-bus` | `agent/crates/agent-bus` | Internal typed `EventBus` (`agent.*`, `task.*`, `message.*`, `tool.*`, `approval.*`, `workflow.*`, `desktop.*`) backed by a crash-safe SQLite transactional outbox relay |
| `agent-queue` | `agent/crates/agent-queue` | Broker-independent `MessageBroker` + `SqliteBroker` across 9 logical queues and 17 typed message schemas with visibility leases, ack/nack, exponential backoff, idempotency deduplication, anti-loop `MessageRouter`, and Dead-Letter Queue |
| `agent-tasks` | `agent/crates/agent-tasks` | Central task engine: 10-status lifecycle, parent-child trees, finish-to-start DAG with cycle detection, lease ownership + fencing tokens, dependency wakeups, context reconstruction |
| `agent-registry` | `agent/crates/agent-registry` | Agent registry (create/clone/start/stop/pause/resume/import/export), heartbeat monitor, `AgentCommunicator` A2A protocol (`send_message` / `delegate_task` / `request_approval`), and `AgentInboxWorker` consumers |
| `agent-orch` | `agent/crates/agent-orch` | Legacy in-process `Supervisor` plus queue-driven `OrchestratorService` with Sequential / Parallel / Hierarchical / Dynamic / HITL strategies over persistent tasks + inboxes |
| `agent-memory` | `agent/crates/agent-memory` | File-based project/user/task markdown memory plus SQLite `StructuredMemoryStore` covering all 6 ACL-scoped layers (user/project/agent/conversation/task/workflow) |
| `agent-computer` | `agent/crates/agent-computer` | Safe Computer Use client: four safety modes, Observe→Authorize→Act→Verify loop, emergency stop, action log, JSON-Lines sidecar client (`#![forbid(unsafe_code)]`) |
| `agent-computerd` | `agent/crates/agent-computerd` | Out-of-process `orca-computerd` daemon: mock + Windows Win32 (`EnumWindows`/`SendInput`) adapters, macOS/Linux scaffolds; all OS FFI isolated here |
| `agent-browser` | `agent/crates/agent-browser` | Browser automation: multi-tab sessions, DOM refs, screenshots, sensitive-action confirmation, cookie/secret scrubbing, universal tool contracts; mock engine (Playwright worker-ready trait) |
| `agent-terminal` | `agent/crates/agent-terminal` | Managed terminal pool: Allow/Ask/Deny classification, streaming ring buffers, workspace-bounded cwd, process-tree kill, concurrency limits, tool contracts |
| `agent-workflow` | `agent/crates/agent-workflow` | Durable n8n-style DAG engine: versioned graphs, Trigger/Action/If/Switch/Loop/Parallel/Join/Delay/HumanApproval nodes, per-node idempotent checkpoints, crash resume |
| `agent-scheduler` | `agent/crates/agent-scheduler` | Automation scheduler: cron/interval/once wall-clock triggers, missed-run (`skip`/`fire_once`/`catch_up`) and concurrency (`allow`/`forbid`/`replace`) policies firing workflow executions |
| `agent-recovery` | `agent/crates/agent-recovery` | 7-step startup crash recovery (storage → outbox → message leases → sessions/agents → task leases → tool classification → workflow resume); two-phase tool intent log; non-idempotent `ambiguous_crash` HITL guard |
| `agent-approval` | `agent/crates/agent-approval` | Durable HITL approvals (`approve_once` / `approve_for_task` / `deny` / `cancel_task`) plus deterministic `PolicyEngine` (workspace bounds, git push, desktop, payment, egress) |
| `agent-command-center` | `agent/crates/agent-command-center` | 8-section Command Center view-models (Dashboard, Agents, Messages, Queues, Workflows, Computer, Tasks, Executions), workflow graph inspector, secret scrubbing, threat/perf gates for GPUI binding |
| `agent-runtime` | `agent/crates/agent-runtime` | Production host: startup recovery, durable workers, `AgentLoopInboxHandler`, intent-logged tools, ApprovalBridge, TraceBridge; CLI `--agent-os`; IDE opt-in `ORR_AGENT_OS` (see [`runtime-integration.md`](runtime-integration.md)) |

Build/test from the overlay workspace:

```bash
cd agent && cargo test -p agent-core
cd agent && cargo test -p agent-runtime
```

`native/crates/app` already depends on `agent-core` / `agent-runtime` via soft-fork path deps; keep additional hooks thin.

### Loop shape & Centralized Runtime (Phase 3)

`AgentLoop::run` executes under an `ExecutionId` and transitions through the 11-state `AgentRunState` machine (`Idle`, `Thinking`, `Planning`, `Executing`, `WaitingForApproval`, `RunningTools`, `Reviewing`, `Completed`, `Failed`, `Cancelled`, `Paused`), emitting `AgentEvent::StateChanged` and `AgentEvent::Metrics` (`UsageMetrics` with prompt/completion tokens, tool calls, retries, duration, and USD cost estimate) while appending structured `TraceRecord` rows to `.orca/traces/<execution-id>.jsonl` (`TraceStore`). `PauseController` cooperatively pauses and resumes foreground or background runs at step and tool boundaries, and every `Tool` runs inside `tokio::time::timeout(tool.timeout(), ...)`. Before finishing a write-capable turn with modified files, `AgentLoop` enters `AgentRunState::Reviewing` and runs `verify_workspace_changes` against live `IdeHostBridge` `ERROR` diagnostics, unresolved conflict markers, and JSON syntax, feeding issues back to the model to self-heal before marking `Completed`.

Only the tools a mode allows are offered to the model (`ToolRegistry::definitions_for`), so Ask and Plan never see a write tool. `run_terminal_cmd`, `web_search`, `web_fetch`, and `git_write` go through the `Approver` in `LoopConfig` before running (`ChannelApprover` hands the question to the chat panel or Command Center; `AutoApprove` is for tests).

Events beyond tokens and tool results: `FileChanged` (one tool call's diff and counts), `ApprovalRequested`, `Notice` (for example, the model can not call tools).

#### Tool calls written as text

Local models served through an OpenAI-compatible API (Ollama `qwen2.5-coder`, for one) often answer a request that offers tools with the call as JSON in the reply instead of a structured call. When a reply has no tool calls, `tool_calls::recover_tool_calls` reads such calls (a bare object, a fenced block, `<tool_call>` tags, OpenAI's `tool_calls` shape) for tools the registry knows, and the loop runs them as real calls. A value that is not quite JSON (a JavaScript backtick string, single or triple quotes, raw newlines in a string, a trailing comma) is repaired once (`tool_calls::relaxed_value`); a reply that still names a known tool without a readable call is answered with a request to resend it, at most `MAX_CALL_RETRIES` times a run (`tool_calls::attempted_tool_call`). A model offered tools that has not called one yet and pastes its edit as a block for a file gets the block applied as a text-protocol model's; once it has called a tool, blocks in its text are explanations. In Agent mode, a short reply that only announces the change ("I'll update the title", `tool_calls::announces_action`) before any tool ran is sent back with a request to make it, within the same retry budget. Every file path goes through `AgentLoop::resolve_path` first: `@file`, `@root/@file`, placeholder and wrong-folder paths map to the file the user named with `@`, or to the one file with that name.

#### Models without tool calling

When a provider rejects tool schemas (`ProviderStream::ToolsUnsupported`, remembered per model for the process), the loop does not drop to plain chat. It swaps the tool-calling guide for a text protocol (`text_edit::protocol_prompt`) in every mode: code blocks labelled ```` ```lang:path ```` (or under a line that is only a path) run as `edit_file` lazy edits (Agent mode only), Aider's SEARCH/REPLACE blocks still run as `search_replace` / `write_file`, and fenced ```` ```tool ```` blocks holding `{"name", "arguments"}` JSON run any tool the mode allows. Every action goes through the same dispatch as a native tool call, so permissions, approval, the protected-path policy and change tracking apply unchanged. Results go back as a user message. `strip_actions` hides the raw blocks from the chat.

### Tools

The tool set is Cursor's agent's, with its names and argument names: `codebase_search` (chunks ranked by the query's words, weighted by rarity and path; no embedding index), `read_file` (`target_file`, line range or `should_read_entire_file`), `list_dir`, `grep_search` (regex, `include_pattern` / `exclude_pattern` globs, smart case), `file_search` (glob, substring, then fuzzy), `edit_file`, `search_replace`, `reapply`, `delete_file`, `run_terminal_cmd` (asks the user first; `is_background`), `web_search` (DuckDuckGo HTML, asks first) and `todo_write` (the run's task list, sent as `AgentEvent::Todos`). Added to Cursor's set: `git` (read-only allowlist), `web_fetch` (asks first), `move_file`, `graphify_query`. Earlier names are `AliasTool`s, callable but not offered: `search`, `find_files`, `run_terminal`; `write_file` and `apply_patch` are hidden whole-file writers.

#### Applying an edit

`edit_file` takes Cursor's lazy edit: the changed lines with a little context, and a comment such as `// ... existing code ...` for each stretch of unchanged code left out. `apply::merge_code_edit` places each part between markers by its first line found in the file and the point where its last lines match the file again; lines after the last anchor are inserted, never used to delete. A short fragment with no line in the file (a minified file) is placed by the shortest unique text at its two ends; an edit about as long as the file with no anchor replaces it. When the merge can not place the edit, an `ApplyModel` rewrites the whole file: `ProviderApply`, the chat model with an apply prompt, as Cursor uses a separate apply model. The tool result carries the applied diff so the model can check it, and a failed edit carries the file's text. `reapply` runs the last `edit_file` of a file again through the apply model.

Write paths are resolved without touching the disk and must stay inside the workspace (`..`, absolute paths and symlinks are refused). `PathPolicy` warns or blocks writes under `native/`, `port/`, `upstream/`, `.git/`.

### Context usage

`context_usage::measure` splits a request into System prompt, Tool definitions (or the text protocol), Rules (`## Project instructions` sections), Attached files (the `# Attached context` appendix) and Conversation, at about four characters a token, against `LoopConfig::context_window` (`AgentSettings::effective_context_window`: the setting, or 32K for Ollama, 200K for Anthropic, 128K otherwise). The loop sends it as `AgentEvent::ContextUsage` before every request; the chat's Context Usage popover shows the last one, or an estimate from the system prompt and tool schemas before the first message.

### Change tracking & Per-Hunk / Native Diff Review (Phase 4)

`ChangeTracker` is a shared handle on the files the agent wrote: the baseline text before its first edit (`before`) and the text now (`after`). Beyond whole-file `keep` and `undo`, `ChangeTracker::hunks` splits each modified file into individual `DiffHunk`s (`diff::diff_hunks`), while `accept_hunk` advances the baseline by a single hunk and `revert_hunk` selectively undoes one hunk on disk while keeping sibling hunks intact. In the Workbench (`agent_chat_changes.rs`), `Diff` opens VSRustium's native side-by-side `DiffEditor` against an `orca-agent-orig` virtual `TextDocument`, `Review all` / `/diff` opens VSRustium's native `MultiDiffEditor` across all pending agent edits, and `Hunks` expands inline `Keep hunk` / `Undo hunk` controls. `diff` is a pure in-crate LCS line/hunk engine, so the overlay adds zero dependencies to `native/Cargo.lock`.

### Codebase Intelligence Indexer & Wave Checkpoints (Phase 4)

`WorkspaceIndex` (`agent-core::indexer`) maintains an incremental `(mtime_secs, size)`-tracked symbol and chunk index at `.orca/index/workspace-index.json`, honoring `.gitignore` and `.orcaignore` (`IgnoreMatcher`), splitting source files along top-level Rust/TS/Python/Go declarations (`chunk_source_file`), and scoring `codebase_search` queries with BM25 lexical rarity, camelCase/snake_case sub-token overlap, symbol-definition boosts, and `graphify-out/graph.json` 1-hop neighbor boosts. `CheckpointStore` (`agent-core::checkpoint`) automatically snapshots a Git-aware wave (`git_head`, `git_branch`, `post_hashes`) before the first write of each turn (`record_wave_before_sync` / `seal_wave_sync`) and verifies FNV-1a post-wave hashes during `restore_checked` so manual user edits made after an agent run are never clobbered silently.

### Providers

`Provider::complete` returns a true incremental stream of `ProviderStream::{Delta, Finished, ToolsUnsupported}`. `OpenAiCompatibleProvider` (`OpenAI`, `Gemini`, `OpenRouter`, `Ollama`, `vLLM`, `OpenCode`, `Custom`) and `AnthropicProvider` send `"stream": true` and decode chunked `text/event-stream` responses via `SseDecoder` + `OpenAiStreamAssembler` / `AnthropicStreamAssembler` (reassembling fragmented tool-call JSON across arbitrary TCP chunk boundaries, with automatic buffered JSON fallback if an upstream proxy omits SSE), backed by exponential-backoff retries on transient `429`/`502`/`503`/`504` responses and optional `FallbackProvider` failover. API keys are never written by this crate: the Workbench secret store (OS keychain / Credential Manager) or env (`AgentSettings::api_key_env`, default `ORR_AGENT_API_KEY`).

### Context, settings, sessions

- `ContextAssembler` assembles a priority-ordered prompt (`System/Mode` -> `Active File & Selection` -> `Live IDE Diagnostics & Terminal Tail` -> `Git branch/dirty snapshot` -> `CLAUDE.md`/`AGENTS*.md`/`ORRRCSVS.md` -> YAML-frontmatter `alwaysApply` & `globs`-filtered `.cursor/rules/*.mdc`), while `compact_messages_for_budget` automatically summarizes older middle turns when prompt tokens exceed `85%` of `context_window`.
- `AgentSettings` holds provider, model, base URL, budgets, path policy, optional tool allowlist; non-secret config loads/saves as `<userHome>/orca-agent.json`.
- `ThreadStore::with_disk(root)` persists sessions as `<id>.json`.

## Boundaries

| Area | Home | Notes |
|---|---|---|
| Agent loop, tools, providers | `agent/crates/*` (later maybe `native/crates/agent_*`) | Keep out of `port/` ledger units until intentional |
| Chat / agent UI | Thin hooks in `native/crates/app` workbench | Prefer additive views; avoid rewriting 1:1 ported parts |
| Editor / workspace tools | Call existing models via Workbench-owned APIs | Follow repo `ARCHITECTURE.md` invariants: no second window state owner |
| Extension-based surface | Optional VS Code extension in the Bun exthost | Useful if native hooks are not ready |

## Invariants

- GPUI main thread never waits on network or LLM I/O; run the agent loop off the UI thread.
- Prefer new crates or `agent/` modules over editing large 1:1-ported files.
- Document deliberate differences from VSRustium in overlay docs here, not by silently rewriting `port/notes.md` unless the change is a real port decision.
- No credentials in the public tree.

### In-IDE chat + optional CLI (Phase 3)

| Piece | Path | Role |
|---|---|---|
| Orca Agent view | `native/crates/app/src/workbench/agent_chat.rs` | Secondary side bar multi-turn chat, `/slash` commands, image attachments, expandable tool inspector, and background task runner; **links `agent-core` in-process** |
| Orca character | `native/crates/app/src/workbench/agent_orca.rs` + `assets/orca/*.gif` | State-driven GIF companion (`OrcaCharacterStateManager`) mapped from `AgentRunState` / tool / approval events; does not control execution |
| Agents sidebar & Command Center | `workbench/agent_command_center.rs` | Left Activity Bar `Agents` container (`History` + `Library`) and Center Editor Tab `Agent Command Center` (`orca-agent-center` scheme) |
| Agent settings | `workbench/agent_settings.rs` + `agent_secrets.rs` | Provider / model / base URL panel; keys in OS secret store (`orca.agent` style accounts) |
| `orca-agent` | `agent/crates/agent-cli` | Optional CLI / REPL for harness testing outside the IDE |

The `app` crate depends on `agent-core` via path (`../../../agent/crates/agent-core`). The UI thread never awaits the LLM: a background Tokio runtime runs `AgentLoop` and streams `AgentEvent`s into the panel.

Commands: `orr.workbench.action.openAgentChat`, `orr.workbench.action.askAgent`, `orr.workbench.action.openAgentSettings`. Keys: OS secret store first, then env `ORR_AGENT_API_KEY`.

### Editor integration (Phase 4)

| Piece | Path | Role |
|---|---|---|
| Mentions | `agent-core` `mentions` | Parse `@path`, load attachments into the turn |
| Checkpoints | `agent-core` `checkpoint` + `apply_patch` auto-snapshot | `.orca/checkpoints/<id>/`; restore via Command Palette |
| Inline edit | `workbench/agent_editor.rs` | Selection → instruction → in-process rewrite → `execute_edits` |
| Edit cards, change list, approvals, Stop | `workbench/agent_chat_changes.rs` | A card per file write (path, +/-, diff; click opens the file), a change list with Keep / Undo, the command approval prompt, Stop for a running turn |

Commands: `orr.workbench.action.inlineEdit`, `orr.workbench.action.attachActiveFileToAgent`, `orr.workbench.action.restoreAgentCheckpoint`.

### Security hardening & replay evals (Phase 6)

| Piece | Path | Role |
|---|---|---|
| Permission matrix | `agent-core` `permissions` | `evaluate` returns `Deny` (a path that leaves the workspace), `Ask` (deleting a file, git commit or checkout, installing packages: asked on every call, never covered by "allow for this run"), `Trusted` (`web_fetch` to a listed domain), or `Allow` (the tool's own rules) |
| Approval gate | `agent-core` `loop_` `run_call` | Runs the matrix before the tool; `Ask` with no approver is refused, so an unattended team run cannot delete or install |
| Envelopes | `agent-core` `untrusted` | `fence` wraps the output of `read_file`, search, `git`, web and `mcp__*` tools; a closing or opening envelope tag inside the text is escaped; `UNTRUSTED_NOTE` is in every system prompt |
| Replay | `agent-core` `replay` | `canonical_trace` keeps the order of states and each tool's name, error flag and first 160 characters of result; timestamps, durations and ids are left out |

The envelope is a boundary the model is told about, not a sandbox: a model can still be persuaded to act on text inside it. Its guarantee is that the text cannot close the envelope early. The golden suite is `agent/crates/agent-core/tests/replay.rs`, with the expected text in `tests/golden/loop_trace.txt`; set `UPDATE_GOLDEN=1` to regenerate it after an intended change. The cost table is checked against the prices in `estimate_cost_usd` in `tests/cost.rs`, and those prices must be checked against the providers' pricing pages by hand.

Not yet built: the `vscode.lm` bridge (p6-3), the GPUI frame-time gates in p6-4, and a settings panel for the permission matrix (the web domain list is edited in `orca-agent.json`).

### Multi-agent, memory & MCP (Phase 5)

| Piece | Path | Role |
|---|---|---|
| Supervisor | `agent-orch` `supervisor` | Plans a goal with the Planner role, then runs subtasks in dependency order with at most `DEFAULT_MAX_PARALLEL` at once; a failed subtask skips its dependents |
| Roles | `agent-orch` `role` | Fixed mode per role: Planner in Plan, Research and Reviewer in Ask, Frontend, Backend and Testing in Agent, Debugging in Debug |
| File leases | `agent-orch` `lease` | Folder leases cover their children; a subtask takes all of its write paths at once or waits, and releases them when it ends |
| Lease guard | `agent-orch` `guard` | Wraps each file-writing tool so a write outside the subtask's leases is refused in the tool result, not only in the prompt |
| Model routing | `agent-orch` `router` | `ModelRouter::from_settings` maps each role to a provider and model, using `AgentSettings::role_models` and the default model otherwise |
| Memory | `agent-memory` | `MemoryStore` reads and writes `.orca/memory/project`, `.orca/memory/tasks/<session>` and `<user_home>/.orca/User/memory`; entries are markdown with front matter, and a user can edit them by hand |
| MCP | `agent-mcp` | `load_config` merges `mcpServers` from the user home and the workspace; `connect_all` starts every server within a timeout and a server that fails is reported, not fatal |

The Workbench builds each turn's registry with `agent_tools`: the built-in set, the memory tools, and the MCP tools. MCP servers start for the turn and stop when its registry is dropped (`kill_on_drop`). Memory is reached through the tools only; it is not injected into the prompt yet.

The Supervisor, file leases and memory are not yet exposed in the chat or the CLI, and Background Agent lanes (p5-2) and the browser verification tool (p5-5) are deferred.

## Next phases

- Per-hunk accept UI (B4); ghost-text completions (B2).
- MCP server manager and per-tool permission toggles (B7); `vscode.lm` bridge (B12).
- Team runs from the chat or CLI; Background Agent lanes; browser verification.
