# ORRRCSVS overlay agent instructions

ORRRCSVS is a soft fork of [rokartur/vsrustium](https://github.com/rokartur/vsrustium): VS Code rebuilt in Rust (VSRustium), plus an isolated agent-harness overlay under `agent/`.

## Which rules apply

- Port / VSRustium work in `native/`, `port/`, `docs/`, and upstream skills: follow root [`AGENTS.md`](AGENTS.md), [`ARCHITECTURE.md`](ARCHITECTURE.md), and `.agents/skills/`.
- Soft-fork / harness work: follow this file, [`agent/README.md`](agent/README.md), [`agent/SYNC.md`](agent/SYNC.md), and `.cursor/rules/`.
- Product remotes and sync summary for humans: [`ORRRCSVS.md`](ORRRCSVS.md).

## Protected paths

Treat these as upstream-owned; prefer not to edit them for harness features:

- `native/` — Rust/GPUI port
- `port/` — ledger, notes, patches, tools
- `upstream/` — VS Code checkout used by the build (never commit edits)
- Upstream docs and skills unless a sync merge requires resolving a conflict

Put new harness design and code under `agent/` first. Only add thin hooks into `native/` or `port/` in a later, intentional integration phase.

## Sync policy

- Remotes: `origin` = this fork, `upstream` = `rokartur/vsrustium`.
- Regularly: `git fetch upstream` then `git merge upstream/main` on `main` (see [`agent/SYNC.md`](agent/SYNC.md)).
- Conflicts in upstream trees: favor upstream unless preserving a documented ORRRCSVS hook.
- Conflicts in overlay files (`agent/`, `.cursor/rules/`, this file, `ORRRCSVS.md`): favor the overlay.

## Agentic product roadmap

- Feature checklist, gaps, phases, and MVP cut: [`agent/docs/FEATURES.md`](agent/docs/FEATURES.md). Read it before planning or implementing harness work; update row statuses when something ships.
- Agent OS live wiring (recovery, durable workers, verified tools, approvals, traces): [`agent/docs/runtime-integration.md`](agent/docs/runtime-integration.md) and crate `agent-runtime`.

## Knowledge graph (graphify)

- Outputs live in `graphify-out/` (gitignored). Query with `/graphify query "…"` when `graphify-out/graph.json` exists.
- **Auto:** git post-commit/merge/checkout hooks and the Cursor `stop` hook (`.cursor/hooks.json`) run `graphify update` for code changes.
- **Manual:** after doc/image edits, run `/graphify --update`. Optional live mode: `graphify watch .`.
- Skip hooks for one command with `GRAPHIFY_SKIP_HOOK=1`.

## Public repository rules

- No credentials, API keys, personal data, or internal-only links in code, commits, or docs.
- Commits for overlay work use Conventional Commits (for example `docs(agent): …`, `chore(overlay): …`).
- Do not remove or hollow out upstream `AGENTS.md` or `.agents/skills/`; layer on top.

