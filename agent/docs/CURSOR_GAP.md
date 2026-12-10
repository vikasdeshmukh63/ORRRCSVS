# Cursor REA gap map (ORRRCSVS)

**Evidence:** REA `analyze_javascript_application` on Cursor 3.33.34 (`D:\cursor\resources\app`, digest `63ac9455…`), focused pass on `extensions/cursor-mcp` (digest `967086d9…`), and 2026-12-08 string/schema pass on `cursor-always-local/schemas/permissions.schema.json` plus `cursor-agent-host` chunks (`4893.js`, `9741.js`, `3185.js`). Static only — no runtime execution.

## Observed Cursor agent surface

| Surface | Shipped artifact | Notes |
|---|---|---|
| Agent exec / tools / approvals | `extensions/cursor-agent-exec` (~33 MB) | Tool runtime + Agent SDK |
| Agent host / sessions / hooks | `extensions/cursor-agent-host` (~58 MB) | `hooks.json` enterprise/team/user/project; PreToolUse/PostToolUse/stop/… |
| Retrieval / indexing | `extensions/cursor-retrieval` (~48 MB) | Codebase snapshot + composer telemetry hooks |
| MCP | `extensions/cursor-mcp` | MCP client extension |
| Browser automation | `extensions/cursor-browser-automation` | MCP browser server |
| Computer use | `extensions/cursor-computer-use` | Desktop control |
| Shadow workspace | `extensions/cursor-shadow-workspace` | Hidden refine window |
| Background composer | `cursor-always-local` + `cursor-resolver` | `background-composer` remote authority |
| Permissions / auto-run | `cursor-always-local/schemas/permissions.schema.json` | `mcpAllowlist`, `terminalAllowlist`, `approvalMode`, `autoRun`/`autoReview` |
| Skills | agent-host path resolution | Always-on bundled packs + awesome catalog (`list_skills` / `read_skill`); also `.orca/.cursor/.agents/.claude/skills` |
| Memories | agent-host prompt wiring | `MEMORIES.md` + `memories/` durable directory |
| Local private inference | `cursor-local-agent-runtime` | Hosted outside workspace EH |

**Hooks events observed in host bundles:** `preToolUse`, `postToolUse`, `postToolUseFailure`, `beforeSubmitPrompt`, `stop`, `afterAgentResponse`, `afterAgentThought`, `sessionStart`, shell/MCP/file/tab variants, `subagentStart` / `subagentStop`.

## ORRRCSVS vs Cursor (product)

| Capability | Cursor | ORRRCSVS | Verdict |
|---|---|---|---|
| Agent loop + tools + modes | Yes | A1–A10 + `/port` | Parity+ (native Rust, traces, verification gate, port mode) |
| Chat / composer | Yes | A5 done + Orca companion | Parity+ UI differentiator |
| Inline edit (Cmd-K) | Yes | B1 done (`Ctrl/Cmd+Alt+K`) | Parity |
| Inline / Tab complete | Yes (Tab) | B2 ghost-text InjectedText + Tab/Esc | Closing |
| MCP client | Yes + UI | Client done; settings toggles shipped (B7); optional YepAPI provider crate (`agent-provider-yepapi`) behind Integrations | Closing |
| Subagents | Yes | Supervisor + `/orch` + Library Orchestrate (B8) | Closing |
| Hooks | Yes | Cursor-compatible runner in agent-core (B9) | Closing |
| Permissions / Auto-Run | Yes | Cursor schema fields + `/import-cursor` | Closing |
| Checkpoints / diff review | Yes | B4/B5 done | Parity |
| Rules / skills / memories | Yes | Rules + SKILL.md load + MEMORIES.md | Closing |
| Import Cursor config | N/A | `/import-cursor` (rules/MCP/hooks/permissions/skills) | Differentiator |
| Settings → Source Control | Glass settings (`git-prs`, bugbot, attribution) | Orca Agent Settings → Source Control (persisted in `orca-agent.json`) | Closing |
| Graphify-first context | No | C2 doing | Differentiator |
| Port-aware agent | No | C4/D6 done (`/port`) | Differentiator |
| Privacy-local default | Partial | C5 done (Ollama default) | Differentiator |
| Agent OS durable host | No | C11 done | Differentiator |
| `vscode.lm` bridge | Yes (EH) | B12 todo | Still open |
| Shadow workspace / Bugbot cloud | Yes | Deferred (E / privacy) | Intentional |

## How we aim to work better than Cursor

1. **Local-first + auditable** — JSONL traces, Cursor-compatible permission matrix, untrusted envelopes, no required cloud account.
2. **Graph + port awareness** — `graphify_query`, ledger/ARCHITECTURE-aware `/port` mode (C4/C2).
3. **Native GPUI** — no Electron AI tax on the chat path; Orca state mirrors real tool activity.
4. **Supervisor leases** — file leases prevent multi-agent write collisions Cursor soft-forks often lack in-process.
5. **Import + run** — reuse existing `.cursor/mcp.json`, rules, `hooks.json`, `permissions.json`, and skills without lock-in.

## Chat UX obligations (2026-12-09)

REA summary of `D:\cursor\resources\app\extensions\cursor-agent-host` (digest `4fea9dd3…`, evidence `ev_ae3a916b…`) plus prior host-chunk string passes. Static only.

**Observed / inferred Cursor chat behaviors to match in ORRRCSVS:**

| Behavior | ORRRCSVS obligation |
|---|---|
| Stick-to-bottom while streaming; user scroll releases latch | `stick_to_bottom` + scroll-wheel latch on transcript |
| Tool calls appear as rows while running, then settle | In-transcript `tool_running` → `tool` cards with stable id |
| Streamed markdown stays stable (no fence flicker) | `parse_streaming` / `close_incomplete_fences` |
| Code blocks are copyable and readable in a narrow panel | Lang + Copy + horizontal scroll on code body |
| Mode / intent changes are explicit | Mode suggest card + `suggest_mode` HITL (never silent) |

## Remaining todos (honest)

- B12 / D5: real `vscode.lm` / `vscode.chat` providers for marketplace extensions.
- C1/C7: frame-time gates while agent streams.
- C2: finish graphify-first UX (folder-open offer already partial).
- Auto-trigger ghost complete on idle typing (B2 currently explicit `Ctrl/Cmd+Alt+\`).
- Background composer / shadow workspace: optional later; prefer Agent OS worktrees over cloning Cursor’s hidden window.
