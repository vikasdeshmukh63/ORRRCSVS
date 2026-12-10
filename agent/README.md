# ORRRCSVS agent overlay

This directory is the soft-fork home for the agent harness on top of VSRustium.

ORRRCSVS keeps upstream VSRustium (`native/`, `port/`, and the VS Code checkout in `upstream/`) intact so `git merge upstream/main` stays easy. Harness design, docs, and runtime crates live under `agent/` first; only add thin hooks into `native/` or `port/` when a later phase needs them.

## Crates

Separate Cargo workspace (not part of `native/` yet):

```bash
cd agent && cargo test -p agent-core
```

| Crate | Purpose |
|---|---|
| [`crates/agent-core`](crates/agent-core) | Loop, `MockProvider` + OpenAI-compatible provider, tools (`search`, `graphify_query`, …), context assembly, path policy, disk sessions |
| [`crates/agent-cli`](crates/agent-cli) | Optional `orca-agent` CLI for harness testing outside the IDE |

The Workbench links `agent-core` **in-process** (secondary side bar **Orca Agent**). No separate agent executable is required for chat.

```bash
cd native && cargo build -p app
# optional CLI:
cd agent && cargo run -p agent-cli -- --mock "hello"
```

API keys: copy [`.env.example`](../.env.example) → repo-root `.env` (gitignored). Each provider has its own name (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `NVIDIA_API_KEY`, `GROQ_API_KEY`, …, plus `YEP_API_KEY` for tools). Prefer OS secret store / Agent Settings when available. Never commit secrets. Keep Offline mock off for live providers.

Self-hosted (Ollama, vLLM, LM Studio, llama.cpp, Custom): pick that provider in Agent Settings, set **Base URL** to the OpenAI-compatible root (`http://host:port/v1`), leave API key blank unless your gateway requires one, and set **Model** to the id your server expects (same as the JSON `model` field).

## Default skills

Always-on Agent Skills live under [`skills/`](skills/): bundled Anthropic + Vercel packs plus an [awesome-agent-skills](https://github.com/heilcheng/awesome-agent-skills) catalog. The system prompt lists bundled skills; `list_skills` / `read_skill` load full `SKILL.md` on demand. Refresh with `skills/scripts/sync-skills.sh`.

## What belongs here

- Harness architecture notes and sync docs (`docs/`, `SYNC.md`).
- Agent crates, prompts, tool schemas, and integration stubs under this workspace until intentionally wired into `native/`.
- Overlay-only decisions that must not rewrite upstream ledger or 1:1 port rules.
- Default skill packs and catalog under `skills/` (see `skills/README.md`).

## What does not belong here

- Edits that belong in VSRustium's port (`native/`, `port/ledger.md`, `port/notes.md`) unless they are deliberate integration hooks documented in `SYNC.md`.
- Credentials, API keys, personal data, or private URLs (this tree is public).

## Related docs

- Upstream agent rules: [`AGENTS.md`](../AGENTS.md)
- Soft-fork overlay rules: [`AGENTS.overlay.md`](../AGENTS.overlay.md)
- Human remotes and product note: [`ORRRCSVS.md`](../ORRRCSVS.md)
- Pull upstream: [`SYNC.md`](SYNC.md)
- Future harness shape: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)
- Feature roadmap (what to build): [`docs/FEATURES.md`](docs/FEATURES.md)
