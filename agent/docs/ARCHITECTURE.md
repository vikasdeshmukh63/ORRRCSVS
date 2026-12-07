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

`AgentLoop::run` takes messages + a cancel `watch` + a `broadcast` of `AgentEvent`, then: provider stream → assistant message → tool_calls → execute under `ToolContext` (workspace root, mode, terminal approval, path policy) → append tool results → repeat until no tools, cancel, or step budget.

### MVP tools

`echo`, `read_file`, `search`, `apply_patch` (full-file write), `run_terminal` (needs `terminal_approved`), `graphify_query` (requires `graphify-out/graph.json`). Paths stay under the workspace root. Ask mode allows read/search/graphify only. `PathPolicy` warns or blocks writes under `native/`, `port/`, `upstream/`, `.git/`.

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

Commands: `orr.workbench.action.inlineEdit`, `orr.workbench.action.attachActiveFileToAgent`, `orr.workbench.action.restoreAgentCheckpoint`.

## Next phases

- Per-hunk accept UI (B4); ghost-text completions (B2).
- SSE streaming for providers; MCP client (B7); `vscode.lm` bridge (B12).
