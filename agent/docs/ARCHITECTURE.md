# Agent harness architecture

Status: Phase 1 skeleton lives under `agent/` as its **own** Cargo workspace (`agent/Cargo.toml`). No chat UI and no GPUI hooks yet.

ORRRCSVS adds the agent harness beside VSRustium without absorbing the port. Upstream left AI features out of VSRustium on purpose; this overlay is where that work lives until a later phase adds thin integration points.

**Feature checklist:** [`FEATURES.md`](FEATURES.md) — every agentic feature, unique gap, phase, and MVP cut. Update statuses there when work lands.

**In-editor Graphify (C2 UI):** `native/crates/app/src/workbench/graphify.rs` — Explorer button + palette + folder-open offer call `graphify update` off the UI thread. Keep further agent-tool integration under `agent/`.

## Crates (Phase 1–2)

| Crate | Path | Role |
|---|---|---|
| `agent-core` | `agent/crates/agent-core` | Loop, providers, tools, modes, context assembly, settings, path policy, disk `ThreadStore` |

Build/test from the overlay workspace:

```bash
cd agent && cargo test -p agent-core
```

Do **not** add `agent-core` to the root `native/` workspace yet; that stays a deliberate later hook.

### Loop shape

`AgentLoop::run` takes messages + a cancel `watch` + a `broadcast` of `AgentEvent`, then: provider stream → assistant message → tool_calls → execute under `ToolContext` (workspace root, mode, terminal approval, path policy, `ChangeTracker`, event sender) → append tool results → repeat until no tools, cancel, or step budget.

Only the tools a mode allows are offered to the model (`ToolRegistry::definitions_for`), so Ask and Plan never see a write tool. `run_terminal` goes through the `Approver` in `LoopConfig` before it runs (`ChannelApprover` hands the question to the chat panel; `AutoApprove` is for tests).

Events beyond tokens and tool results: `FileChanged` (one tool call's diff and counts), `ApprovalRequested`, `Notice` (for example, the model can not call tools).

#### Models without tool calling

When a provider rejects tool schemas (`ProviderStream::ToolsUnsupported`, remembered per model for the process), the loop does not drop to plain chat. It swaps the tool-calling guide for a text protocol (`text_edit::protocol_prompt`) in every mode: SEARCH/REPLACE blocks (Agent mode only) run as `edit_file` / `write_file`, and fenced ```` ```tool ```` blocks holding `{"name", "arguments"}` JSON run any tool the mode allows. Parsing is tolerant of small models (marker lengths 6-9, the path in its own fence, `@` or placeholder paths resolved through the @-mentions and unique basenames, minified one-line files). Every action goes through the same dispatch as a native tool call, so permissions, approval, the protected-path policy and change tracking apply unchanged. Results go back as a user message; a failed edit also carries the file's current text so the retry can copy it exactly. `strip_actions` hides the raw blocks from the chat.

### MVP tools

Read: `read_file`, `list_dir`, `find_files` (glob), `search`, `git` (read-only allowlist: status, diff, log, show, branch, blame), `web_fetch` (http(s) page as text; asks the user first), `graphify_query` (requires `graphify-out/graph.json`), `echo`. Write: `move_file` (rename or move), `edit_file` (replace a unique `old_string`; CRLF files stay CRLF; indentation drift tolerated when the match is still unique), `write_file` (create or replace; keeps a CRLF file CRLF), `delete_file`, and `run_terminal` (asks the user first). `apply_patch` is the old name of `write_file`: hidden from the model, still callable by name.

Write paths are resolved without touching the disk and must stay inside the workspace (`..`, absolute paths and symlinks are refused). `PathPolicy` warns or blocks writes under `native/`, `port/`, `upstream/`, `.git/`.

### Change tracking

`ChangeTracker` is a shared handle on the files the agent wrote: the text before its first edit and the text now. It gives the net change per file (`list`), a unified diff (`diff`), `keep` (accept, drop from the list) and `undo` (restore the original; refuses when the file no longer holds what the agent wrote, unless forced). `diff` is a small in-crate line diff, so the overlay adds no dependency to `native/Cargo.lock`.

### Providers

`Provider::complete` returns a stream of `ProviderStream::{Delta, Finished}`. `MockProvider` scripts `CALL <tool> <json>` for offline tests / explicit Offline mock. `OpenAiCompatibleProvider` posts to `{base}/chat/completions` (OpenAI, OpenCode, Ollama `/v1`, custom). `AnthropicProvider` posts to Anthropic Messages API. `AgentSettings::build_provider` selects from `ProviderKind`. API keys are never written by this crate: the Workbench secret store (OS keychain / Credential Manager) or env (`AgentSettings::api_key_env`, default `ORR_AGENT_API_KEY`).

### Context, settings, sessions

- `ContextAssembler` loads `AGENTS.md`, `AGENTS.overlay.md`, `ORRRCSVS.md`, and `.cursor/rules/*.mdc` into a system prompt under a char budget.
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
| Orca Agent view | `native/crates/app/src/workbench/agent_chat.rs` | Secondary side bar chat; **links `agent-core` in-process** (Cursor-style; no child process) |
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

## Next phases

- Per-hunk accept UI (B4); ghost-text completions (B2).
- SSE streaming for providers; MCP client (B7); `vscode.lm` bridge (B12).
