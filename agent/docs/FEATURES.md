# ORRRCSVS agentic features roadmap

This file is the checklist of agent harness and agentic product work for ORRRCSVS. Agents and humans should read it before planning or implementing AI features. Keep status current when a row ships or is deferred.

**Product context:** ORRRCSVS is a soft fork of [VSRustium](https://github.com/rokartur/vsrustium) (VS Code rebuilt in Rust on GPUI). Upstream ships **no AI** by decision: no Copilot Chat, inline chat, language-model providers, MCP UI, agent sessions, or AI sign-in. Extension APIs such as `vscode.lm` and `vscode.chat` stay **inert** so third-party extensions still load. ORRRCSVS fills that gap as an **overlay harness** under [`agent/`](../), not by cloning Microsoft Copilot.

**Related docs:** [`ARCHITECTURE.md`](ARCHITECTURE.md) (boundaries), [`../README.md`](../README.md) (overlay home), [`../SYNC.md`](../SYNC.md) (upstream sync), [`../../AGENTS.overlay.md`](../../AGENTS.overlay.md) (agent rules).

**Status legend:** `todo` · `doing` · `done` · `deferred` · `wont`

---

## A. Core harness (must-have)

Build these first. Without them there is no real agent.

| ID | Feature | Description | Status |
|---|---|---|---|
| A1 | Agent loop | Centralized 11-state `AgentRunState` machine (`ExecutionId`), `PauseController` (pause/resume), per-tool timeouts, JSONL `TraceStore`, `UsageMetrics` cost ledger, and self-healing Post-Edit Verification Gate | done |
| A2 | Provider layer | True HTTP SSE byte-stream chunking (`SseDecoder` + `OpenAiStreamAssembler` / `AnthropicStreamAssembler` + JSON fallback), transient HTTP backoff retries, `FallbackProvider` failover, and 10 providers (`OpenAI`, `Anthropic`, `Gemini`, `OpenRouter`, `NVIDIA NIM`, `Groq`, `Ollama`, `vLLM`, `OpenCode`, `Custom`) | done |
| A3 | Tool runtime | Typed tools with per-tool timeouts, permissions, streaming progress, structured errors. Cursor's agent tool set + code intelligence (`read_diagnostics` via live `IdeHostBridge`, `find_symbol`, `find_references`, `analyze_imports`) + `git_write` (approval-gated `add`/`commit`/`checkout`/`switch`/`branch`/`stash`/`restore`, destructive flags refused); per-mode tool lists | done |
| A4 | Context assembly | Priority-scored `ContextAssembler` (System/Mode -> Active File & Selection -> Live IDE Diagnostics & Terminal Tail -> Git snapshot -> `.cursor/rules/*.mdc` glob-scoped & `alwaysApply` rules + `@file` mentions) + automatic context-window compaction (`> 85%` window) | done |
| A5 | Chat panel UI | Secondary side bar **Orca Agent** + Left Activity Bar **Agents** (`History` & `Library`) + Center **Agent Command Center** tab (`orca-agent-center`); in-panel `InputBox` composer (`@file`, `/slash` commands, image attachments, `Plan -> Agent` one-click approval); streaming tokens, expandable tool traces, and diff cards | done |
| A6 | Modes | Ask (read-only) / Agent (edit) / Plan (read-only, replies with a plan + one-click Approve & Execute) / Debug (root-cause workflow, fix & verification) / Background (isolated parallel tasks). Mode-specific system prompt; write tools are not even offered in Ask and Plan | done |
| A7 | Edit application | As Cursor: `edit_file` takes a lazy edit (changed lines with `// ... existing code ...` for the rest) and an apply step merges it: a deterministic merge by context lines (or by unique text for minified files), else the chat model rewrites the file (`ApplyModel`); the result returns the applied diff; `reapply` redoes the last edit through the apply model; `search_replace` for exact replacements (CRLF-safe, whitespace-tolerant). Each write is an edit card with its diff; change list with Keep / Undo per file and for all; undo refuses when the file was edited since. Tool calls a model writes as JSON text are run; models without tool calling edit through ```` ```lang:path ```` code blocks and run tools through `tool` blocks; a failed edit sends the file's text back. Per-hunk accept is B4 | done |
| A8 | Terminal tool | Run commands with cwd, timeout, output capture; approval prompt in the chat (Run / Always this run / Deny), CLI asks on the terminal | done |
| A9 | Session persistence | Multi-turn `ThreadStore` persistence under `<workspace>/.orca/sessions/<id>.json` with `SessionSummary`, `TimelineEntry` trace, session switching/deletion, `/compact` history compression, and concurrent Background Agents | done |
| A10 | Settings | Model, API base URL, keys, tool allowlists, step/token budgets | done |

**Likely homes (see ARCHITECTURE.md):** loop/tools/providers in `agent/` then `native/crates/agent_*`; chat as a thin Workbench view; never block the GPUI main thread on LLM or network I/O.

---

## B. Editor-native agent features (parity)

Features users expect from Cursor / Copilot-class products.

| ID | Feature | Description | Status |
|---|---|---|---|
| B1 | Inline edit (Cmd-K style) | Selection → instruction → in-editor apply (`Ctrl/Cmd+Alt+K`) | done |
| B2 | Inline completion | Ghost-text InjectedText at caret (`Ctrl/Cmd+Alt+\`); Tab accepts / Esc dismisses (`orcaInlineCompleteVisible`) | done |
| B3 | @-mentions | `@` in Agent chat shows matching file suggestions; Tab/Enter insert `@path`; attachments load into the turn | done |
| B4 | Apply / accept hunks | Per-hunk `DiffHunk` inspection (`Keep hunk` / `Undo hunk` in chat) + native side-by-side `DiffEditor` (`Diff`) & multi-file `MultiDiffEditor` (`Review all` / `/diff`) | done |
| B5 | Checkpoints / restore | Automatic Git-aware wave checkpoints (`git_head`, `git_branch`, `post_hashes`) in `.orca/checkpoints/` with non-destructive `restore_checked` conflict detection | done |
| B6 | Rules system | `CLAUDE.md`, `AGENTS*.md`, `ORRRCSVS.md`, and `.cursor/rules/*.mdc` / `.claude/rules/*.md` with YAML frontmatter `alwaysApply` and `globs` matching | done |
| B7 | MCP client | Connect MCP servers over stdio and HTTP (JSON-RPC, SSE replies); `mcp__<server>__<tool>` tools need approval and are refused in Ask and Plan modes; servers come from `mcpServers` in `.cursor/mcp.json` or `.orca/mcp.json` in the workspace, or `.orca/User/mcp.json` in the user home. Agent Settings lists servers with enable/disable toggles | done |
| B8 | Subagents | Supervisor with seven specialist roles (Planner, Research, Frontend, Backend, Testing, Debugging, Reviewer), per-role modes and model routes, file leases enforced on each write, and dependency-ordered parallel runs (`agent-orch`). Started from chat via `/orch`, Library **Orchestrate**, and Agent OS when `ORR_AGENT_OS` is set | done |
| B9 | Hooks | Cursor-compatible `.cursor/hooks.json` / `.orca/hooks.json` command hooks (`preToolUse`, `postToolUse`, `beforeSubmitPrompt`, `stop`, shell/MCP/file variants) wired through `AgentLoop` (graphify stop hook already uses this file) | done |
| B10 | Image / screenshot in chat | Multimodal `ContentPart::ImageUrl` serialized to OpenAI & Anthropic vision formats; native OS image picker + removable composer chips | done |
| B11 | Voice / dictation | Optional; upstream left speech out | deferred |
| B12 | Extension LM / Chat API | Real `vscode.lm` / `vscode.chat` providers so marketplace AI extensions work | todo |

---

## C. Unique ORRRCSVS / VSRustium-native features

Differentiate on Rust/GPUI, soft-fork hygiene, and local-first defaults—not on cloning Electron AI UIs.

| ID | Feature | Gap we fill | Status |
|---|---|---|---|
| C1 | Native-perf agent | Agent + UI without Electron AI tax; keep main thread free | todo |
| C2 | Graphify-first context | Codebase Q&A and blast-radius via `graphify-out/` (not only embedding RAG). UI: Explorer **Build Codebase Graph** button, Command Palette, one-time folder-open offer (`orr.workbench.action.runGraphify` → `graphify update`). Agent tool: `graphify_query`. | doing |
| C3 | Soft-fork sync hygiene | Prefer `agent/` overlay; warn before editing upstream-owned `native/` / `port/` | doing |
| C4 | Port-aware agent | `/port` mode + Port Maintainer preset; seeds ledger/ARCHITECTURE/SYNC into context | done |
| C5 | Privacy-local by default | Default provider Ollama; cloud opt-in; Cursor permissions/skills importable | done |
| C12 | Default Agent Skills library | Always-on bundled Anthropic/Vercel skills + awesome-agent-skills catalog; `/skills` `/skill` slash + `list_skills` / `read_skill` | done |
| C6 | Deterministic tool replay | Per-execution JSONL traces in `.orca/traces/<execution-id>.jsonl` (`TraceStore` + `TraceRecord`) for CI, debugging, and evals | doing |
| C7 | GPUI retained-mode awareness | Know UI hot paths / `cx.notify()` when editing workbench views | todo |
| C8 | Built-in bench / test gates | Can run `port/tools/cargo-test` / pixel checks; refuse “done” until green when asked | todo |
| C9 | Import from Cursor / VS Code | `/import-cursor` copies rules, MCP, hooks, and ignore patterns into `.orca/` | done |
| C10 | Agent-as-crate | Open harness others can embed; optional cloud later | todo |
| C11 | Agent OS runtime host | `agent-runtime` boots recovery, durable inbox workers, real AgentLoop, verified tools, approvals, traces; CLI `--agent-os`; IDE opt-in via `ORR_AGENT_OS` | done |

---

## D. Market gaps we can own

Strategic opportunities beyond checklist parity.

| ID | Gap | Opportunity | Status |
|---|---|---|---|
| D1 | Opaque commercial harnesses | Open, auditable tool loop + permission model | todo |
| D2 | Cloud-only agents | Strong offline / air-gapped path | todo |
| D3 | Context pollution | Graph + rules + protected paths beats dump-all-files | todo |
| D4 | AI that fights the editor | Harness designed for GPUI / Workbench invariants from day one | todo |
| D5 | Dead extension AI APIs in VSRustium | Re-enable `vscode.lm` / `vscode.chat` with ORRRCSVS providers | todo |
| D6 | No “port maintainer” agent | `AgentMode::Port` + Library preset + mode guide | done |
| D7 | Weak eval culture in editor AI | Fixture transcripts + golden tool traces as first-class | todo |

---

## E. Explicit non-goals (near term)

Do not spend harness MVP effort on these unless product priority changes.

| ID | Non-goal | Reason |
|---|---|---|
| E1 | Microsoft Copilot account / telemetry stack | Conflicts with VSRustium privacy decisions |
| E2 | Rewriting large 1:1-ported workbench modules for AI | Breaks soft-fork sync; prefer thin hooks |
| E3 | Secrets or vendor API keys in the public tree | Security; repo is public |
| E4 | Full Windows polish before harness MVP | Upstream Windows still in progress |
| E5 | Remote / tunnels AI | VSRustium left remotes out by decision |
| E6 | Replacing VSRustium extension host with a custom one | Extensions must keep running unchanged |

---

## F. Build phases

| Phase | Scope | Exit criteria | Status |
|---|---|---|---|
| 0 | Docs | This file + ARCHITECTURE boundaries agreed | done |
| 1 | Skeleton | `agent-core` (or `agent/`) loop, tool trait, mock provider; no UI | done |
| 2 | Tools MVP | `read_file`, search, `apply_patch`, `run_terminal`; Ask vs Agent permissions | done |
| 3 | Chat UI | Streaming panel + thread store; work off UI thread | done |
| 4 | Editor integration | Inline edit, @files, per-hunk accept/undo, native DiffEditor/MultiDiffEditor review, Git-aware wave checkpoints | done |
| 5 | Differentiators | Supervisor with file leases, three-tier memory, MCP client; Background Agent lanes and browser verification deferred | partial |
| 6 | Security hardening, subagents + hooks + evals | Permission matrix (outside-workspace deny, asked deletes, git commits and checkouts, package installs, web domain allowlist), untrusted-content envelopes for file, web and tool-server text, and a golden trace suite with cost-table tests are done; the vscode.lm bridge, GPUI frame-time gates, richer hooks and subagent UI are not | partial |

---

## G. MVP cut (smallest useful product)

Ship this slice before expanding:

1. **A1–A4, A6–A8, A10** — loop, providers, tools, context, modes, edits, terminal, settings  
2. **A5** — streaming chat panel  
3. **A7** — multi-file apply  
4. **C2** — graphify query as a tool  
5. **C3** — protected-path warnings  

Done when: a user can Ask or Agent over a workspace, apply a multi-file patch, run a terminal command with approval, and query the code graph—without editing upstream port files by accident.

---

## H. Upstream voids ORRRCSVS is filling

Taken from VSRustium `port/notes.md` decisions (AI removed). Each row is a product opportunity for this overlay.

| Upstream void | ORRRCSVS response (feature IDs) |
|---|---|
| Copilot Chat / chat views removed | A5, B12 |
| Inline chat / language models removed | A2, B1, B2 |
| MCP and agent parts removed | A1, B7, B8 |
| Accounts / AI sign-in removed | A2, A10, C5 (local keys; no MS account required) |
| Embeddings / code mapper / canvases / sessions removed | A4, A9, B5; embeddings optional later |
| `vscode.lm` / `vscode.chat` inert | B12, D5 |
| Agents window profile left out | A5, A9 |
| AI search results left out | Tool-backed search via A3 + existing `search` crate |
| Secondary side bar empty with AI off | Chat / agent view can occupy it (A5) |

---

## I. Implementation notes for agents

- Prefer new code under `agent/` until an intentional Cargo workspace integration.  
- Thin hooks only into `native/crates/app` workbench; do not rewrite 1:1-ported modules for AI.  
- GPUI main thread must never wait on LLM or network I/O.  
- No credentials in commits, fixtures, or docs.  
- After shipping a row, set its **Status** in this file in the same PR/commit when practical.  
- After code changes, graphify auto-updates via git/Cursor hooks; after doc-only changes to this roadmap, a full graph rebuild is optional.

---

## J. Change log

| Date | Change |
|---|---|
| 2026-12-02 | Initial roadmap (sections A–J) from soft-fork scaffold planning |
| 2026-12-02 | C2 UI: Explorer / palette / offer for `graphify update` (`feat/graphify-explorer-button`) |
| 2026-12-03 | Phase 1: `agent/` Cargo workspace + `agent-core` (loop, MockProvider, MVP tools, modes, in-memory sessions) on `feat/agent-core` |
| 2026-12-03 | Phase 2: `search`, `graphify_query`, OpenAI-compatible provider, context assembly, settings, path policy, disk sessions |
| 2026-12-03 | Phase 3 start: `orca-agent` CLI (`agent-cli`) + Workbench **Orca Agent** secondary-side-bar panel (`agent_chat.rs`) |
| 2026-12-03 | Phase 3: in-process `agent-core` in the IDE (no `orca-agent.exe` spawn); status-bar Ask + streaming panel |
| 2026-12-03 | Chat composer is `InputId::AgentChat` in the right AuxiliaryBar only (removed QuickInput / middle-header ask) |
| 2026-12-03 | Agent chat `@` mention popup: fuzzy file matches above the in-panel composer |
| 2026-12-03 | Phase 4 start: `@file` mentions, inline edit command, `.orca/checkpoints` + restore picker |
| 2026-12-04 | Real providers + Agent Settings panel: OpenAI / Anthropic / OpenCode / Ollama / custom; OS secret store for keys (A2/A10) |
| 2026-12-08 | Cursor REA wave 2: Cursor-compatible `approvalMode`/`mcpAllowlist`/`terminalAllowlist`/`autoRun`, skills + MEMORIES context load, `/port` mode, ghost-text inline complete (Tab/Esc), privacy-local Ollama defaults, `/import-cursor` permissions+skills |
| 2026-12-07 | Agent writes and tracks changes (A3/A6/A7/A8): `edit_file` / `write_file` / `delete_file` / `list_dir`; `ChangeTracker` with diff, keep and undo; edit cards, change list, approval prompt and Stop in the chat; SEARCH/REPLACE protocol for models without tool calling; mode-aware system prompt |
| 2026-12-07 | Chat readability and controls: Markdown parsed into blocks (tables, numbered and task lists, quotes, links, inline code chips, line breaks kept); code blocks with a language label, Copy and syntax colors; mode switch, model, @, clear, settings and Send/Stop moved under the input; Esc stops a running turn |
| 2026-12-07 | More tools and a text protocol v2 (A3/A7): `find_files`, `move_file`, read-only `git`, `web_fetch`; models without tool calling run tools through ```tool blocks and edit through tolerant SEARCH/REPLACE blocks (placeholder paths, minified files, file text sent back on a failed edit); raw action blocks hidden from the chat |
| 2026-12-07 | Cursor-shaped agent core (A3/A7): Cursor's tool names and arguments, lazy `edit_file` with a deterministic merge and an apply-model fallback, `search_replace`, `reapply`, `codebase_search`, `web_search`, `todo_write` (checklist in the chat); tool calls written as JSON text (Ollama `qwen2.5-coder`) are recovered and run; wrong or `@` paths map to the mentioned file; ```` ```lang:path ```` code-block edits for models without tool calling; the CLI attaches @ files |
| 2026-12-07 | Context Usage (as Cursor's): the loop reports what each request fills of the context window (`AgentEvent::ContextUsage`: system prompt, tool definitions, rules, attached files, conversation; about 4 characters a token); a gauge in the chat input and the "Show Context Usage" command open a popover with percent full, tokens used of the window, a bar by kind and the list; `context_window` in `orca-agent.json` (0 picks one from the provider) |
| 2026-12-07 | Harness Phase 2 UI Foundation & Session Continuity (A5/A6/A9/B10): multi-turn `ThreadStore` session replay & disk persistence in `.orca/sessions/`, `Debug` mode, concurrent Background Agents, Left Activity Bar **Agents** container (`History` + 7-specialist `Library`), Center **Agent Command Center** editor tab (`orca-agent-center`) with KPI cards & expandable tool-call timeline inspector, `/slash` command popup (`/agent`, `/ask`, `/plan`, `/debug`, `/new`, `/bg`, `/compact`, `/review`, `/fix`, `/center`, `/history`, `/clear`), `Plan -> Agent` one-click execution banner, native image attachments, and full Command Palette + shortcut suite |
| 2026-12-07 | Harness Phase 3 Core Runtime, True SSE Streaming, Provider Gateway & Verification Gate (A1/A2/A3/C6): `ExecutionId` + 11-state `AgentRunState` machine + `PauseController` (Pause/Resume in Chat & Command Center) + `UsageMetrics` cost telemetry + `.orca/traces/<id>.jsonl` `TraceStore`; true HTTP SSE streaming (`SseDecoder`, `OpenAiStreamAssembler`, `AnthropicStreamAssembler`) with transient retries, `FallbackProvider`, and `Gemini` / `OpenRouter` / `vLLM` providers; `IdeHostBridge` (`SnapshotHostBridge`) syncing live Workbench `MarkerService` diagnostics into `read_diagnostics`, `find_symbol`, `find_references`, `analyze_imports`, approval-gated `git_write`, per-tool timeouts, and self-healing Post-Edit `verify_workspace_changes` gate |
| 2026-12-07 | Harness Phase 4 Codebase Intelligence, Priority Context, Native Diff Review & Wave Checkpoints (A4/B3/B4/B5/B6): incremental `.gitignore`-aware `WorkspaceIndex` (`.orca/index/workspace-index.json`) with symbol-boundary chunking and BM25 + symbol + Graphify neighbor ranking; priority-scored `ContextAssembler` with live IDE diagnostics injection, `.mdc` `globs`/`alwaysApply` rule filtering, and automatic `> 85%` context-window compaction; per-hunk `accept_hunk` / `revert_hunk` (`Keep hunk` / `Undo hunk`) plus native VSRustium `DiffEditor` (`Diff`) and `MultiDiffEditor` (`Review all` / `/diff`) review bridges; and Git-aware wave checkpoints (`git_head`, `git_branch`, `post_hashes`) with safe `restore_checked` |
| 2026-12-07 | Harness Phase 5 Multi-Agent Supervisor, Memory & MCP (B7/B8): `agent-orch` supervisor with seven specialist roles, `FileLeaseManager` (folder leases, all-or-nothing acquire, `LeaseGuard` refusing unleased writes), per-role `ModelRouter`, and a planner JSON plan validated for cycles; `agent-memory` project, user and task memory as editable markdown with `memory_search` and `memory_save` tools; `agent-mcp` stdio and HTTP MCP client whose tools register at turn start; new-file writes into a missing folder no longer redirect to a same-named file elsewhere |
| 2026-12-07 | Harness Phase 6 Security Hardening & Replay Evals (canvas Phase 6, p6-1, p6-2, p6-4): `permissions` matrix per tool call (`Deny` for paths outside the workspace, `Ask` every time for file deletes, git commit and checkouts, and package installs, `Trusted` for `web_fetch` to domains in `permissions.web_domains`); `untrusted` envelopes (`<untrusted_content source=...>`) around file, search, git, web and MCP output with the system prompt rule that such text is data; `replay` canonical traces with a golden file under `tests/golden/`; cost-table and usage accuracy tests |
| 2026-12-07 | Autonomous Agent OS Phases 1 & 2 (`agent-storage`, `agent-bus`, `agent-queue`): SQLite WAL storage pool (`.orca/agent-os.db` + user-global DB) with checksum-verified migrations for all 21 Agent OS relational tables and hot-path indexes; typed `EventBus` with SQLite transactional outbox relay and startup backlog recovery; broker-independent `MessageBroker` + `SqliteBroker` supporting 9 logical queues, 17 validated message types, 11-state delivery lifecycle, visibility-timeout reaper, exponential backoff, idempotency deduplication, delegation depth & circular-handoff guards, consumer concurrency caps, Dead-Letter Queue replay, and `QueueMonitor` snapshots |
| 2026-12-08 | Autonomous Agent OS Phases 3 & 4 (`agent-tasks`, `agent-registry`, `agent-orch`, `agent-memory`): 10-status task DAG engine with lease fencing and dependency promotion; agent registry lifecycle + heartbeat reclaim + import/export; A2A communicator and inbox workers over persistent queues; queue-driven `OrchestratorService` (sequential/parallel/hierarchical/dynamic/HITL) with crash recovery; six-layer ACL-scoped `StructuredMemoryStore` with task-context reconstruction |
| 2026-12-08 | Autonomous Agent OS Phase 5 (`agent-computer`, `orca-computerd`): Observe→Authorize→Act→Verify desktop loop with four safety modes, irreversible confirmation, allowlists, emergency stop + action log; JSON-Lines sidecar IPC; Windows Win32 window enum/input adapter; macOS/Linux scaffolds; mock-backed integration tests |
| 2026-12-08 | Autonomous Agent OS Phase 6 (`agent-browser`, `agent-terminal`): multi-tab browser runtime with DOM refs, checkout/payment confirmation gates, cookie/JWT scrubbing, and tool contracts; managed terminal pool with Allow/Ask/Deny policy, streaming buffers, tree kill, concurrency limits |
| 2026-12-08 | Autonomous Agent OS Phase 7 (`agent-workflow`, `agent-scheduler`): durable versioned DAG workflows with node-level checkpoint/replay, HumanApproval parking, branch-aware completion; cron/interval/once scheduler with missed-run and concurrency policies |
| 2026-12-08 | Autonomous Agent OS Phase 8 (`agent-recovery`): ordered 7-step startup recovery across storage/outbox/queues/sessions/tasks/tools/workflows; two-phase `tool_executions` intent log; non-idempotent incomplete tools → `ambiguous_crash` + task `WaitingForApproval` (never auto-replay) |
| 2026-12-08 | Autonomous Agent OS Phase 9–10 (`agent-approval`, `agent-command-center`): durable HITL policy/approvals; 8-section Command Center snapshots + workflow inspector with secret scrubbing and threat/perf row-budget gates (GPUI thin bind deferred under soft-fork boundary) |
| 2026-12-08 | Runtime Integration (`agent-runtime`): production host wiring Phases 1–10 into live AgentLoop — startup recovery, durable workers, intent-logged terminal/browser/computer tools, ApprovalBridge, TraceBridge, CLI `--agent-os`, IDE `ORR_AGENT_OS` opt-in; acceptance E2E with restart recovery |
| 2026-12-08 | Provider catalog: NVIDIA NIM (`https://integrate.api.nvidia.com/v1`, `NVIDIA_API_KEY`) as OpenAI-compatible provider with Nemotron / Llama presets |
| 2026-12-08 | Orca character companion (A5): seven original GIF loops under `assets/orca/` driven by `OrcaCharacterStateManager` from AgentLoop `StateChanged` / tool / approval / pause events; chat header + empty-state greeting + compact reply avatar + multi-agent activity cards; reduced-motion still frames |
| 2026-12-08 | REA study of Cursor 3.33.34 agent surface (`agent/docs/CURSOR_GAP.md`); shipped leftover agentic parity: Cursor-compatible hooks in `agent-core` (B9), `/orch` + Library Orchestrate supervisor (B8), MCP enable/disable manager in Agent Settings (B7), `/import-cursor` (C9), inline complete at caret (B2 partial), marked inline edit done (B1) |
| 2026-12-08 | Production harden + UI: turn-epoch gating so Stop/Done ignore late events; settle stuck AGENT_RUNNING latch; standard IDE agent chrome (flat composer, quieter header/empty state, theme-token controls) |
| 2026-12-08 | Optional YepAPI tool provider (`agent-provider` + `agent-provider-yepapi`): MCP-first (`npx @yepapi/mcp`) with HTTP fallback, OS-secret key injection, Integrations UI (enable/tools/usage), spend ledger + ResourceQuota/Payment gating; agent-core has no yepapi dependency |
| 2026-12-09 | Stop/Esc reliability: AgentLoop races cancel against provider HTTP/stream and in-flight tools; dropping the cancel sender aborts; Esc bound via `orcaAgentTurnActive`; Stop button also handles click; cancel tests cover blocked stream + slow tool |
| 2026-12-09 | Cursor-like chat UX: stick-to-bottom latch, streaming MD fence stability, in-transcript running tool cards, mode suggest + confirm (Ask/Plan/Debug/Agent) + mid-turn `suggest_mode`, chat code-block scroll, `agent.formatOnWrite` Silent format after agent writes |
| 2026-12-09 | Providers: Groq (`GROQ_API_KEY`); Gemini strips `models/` + rejects Antigravity non-chat ids; NVIDIA key mix-up hints (`nvapi-` vs `yep_sk_`); multiline Agent composer (Shift+Enter newline, Enter send) |
| 2026-12-09 | Model picker loads exclusively from the provider `/models` API (Refresh Models / open dropdown / paste key); static presets are mock-only; save requires a live-list id |
| 2026-12-09 | Self-hosted OpenAI-compatible servers: Custom / Ollama / vLLM / OpenCode need no API key; paste Base URL (+ optional `/chat/completions` trimmed); type model id from request body when `/models` is empty |
| 2026-12-09 | Local providers omit OpenAI `tools`/`tool_choice` in HTTP requests (vLLM without tool parsers); AgentLoop uses in-app text tool protocol; also recover from vLLM auto-tool-choice 400s |
| 2026-12-09 | Step budget: default 96 (legacy ≤16 lifted on load), soft-complete + continue notice instead of Failed, workspace file-count scaling up to 256, Agent Settings presets |
| 2026-12-09 | Cursor-like Agent chat chrome: floating rounded composer, “Plan, Build…” placeholder, ∞ Agent + model footer pills, flat N Files / Undo All / Keep All / Review strip, quieter header + empty state |
| 2026-12-09 | Extension host on Bun: `build-exthost` rewrites `nodeCompileCache` so `flushCompileCache` is not a static ESM named import (Bun 1.3.x SyntaxError); Windows `node_modules` junction cleanup hardened |
| 2026-12-10 | Agent turn end UX: hide live “working” chrome on terminal run states; prominent Turn ended banner (budget/stop/fail/idle); settle interrupted tool cards; quiet-turn watchdog |
| 2026-12-10 | Default Agent Skills (C12): vendored Anthropic + Vercel packs under `agent/skills/bundled`, awesome-agent-skills catalog embedded; system prompt index + `list_skills` / `read_skill` progressive load |
| 2026-12-10 | Cursor-like Agent Settings shell (left nav: General / Agents / Models / Source Control / Behavior / Browser & Network). Source Control persists PR provider, Agent Review, attribution, branch prefix (REA keys `autoRunBugbotOnCommit`, `attributeCommitsToAgent`, …); `git_write commit` appends Co-authored-by when attribution is on |
| 2026-12-10 | Soft path hygiene for Plan/Ask tools: `list_dir`/`read_file` clamp `..`, soft-hint missing folders (no red tool_error), redirect absolute skill AppData paths to `read_skill` |
