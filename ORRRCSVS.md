# ORRRCSVS

ORRRCSVS is a soft fork of [VSRustium](https://github.com/rokartur/vsrustium) (VS Code rebuilt in Rust on GPUI). This repository keeps the upstream port and adds an isolated overlay for a future agent harness.

## Remotes

| Remote | URL | Role |
|---|---|---|
| `origin` | https://github.com/vikasdeshmukh63/ORRRCSVS.git | Your fork (push here) |
| `upstream` | https://github.com/rokartur/vsrustium.git | VSRustium (pull updates from here) |

## Pull upstream changes

See [`agent/SYNC.md`](agent/SYNC.md). Short form:

```sh
git fetch upstream
git checkout main
git merge upstream/main
git push origin main
```

Prefer keeping custom work under `agent/` so merges into `native/` and `port/` stay rare.

## Overlay map

| Path | Purpose |
|---|---|
| [`agent/`](agent/) | Agent harness scaffold and sync docs |
| [`agent/docs/FEATURES.md`](agent/docs/FEATURES.md) | Agentic feature roadmap, gaps, phases, MVP |
| [`AGENTS.overlay.md`](AGENTS.overlay.md) | Soft-fork rules for agents |
| [`.cursor/rules/`](.cursor/rules/) | Cursor rules for overlay vs port work |
| [`AGENTS.md`](AGENTS.md) | Upstream VSRustium agent instructions (with ORRRCSVS pointer at top) |

## Build

Follow the VSRustium [`README.md`](README.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md) for toolchain and build steps. The agent overlay does not change the build in this scaffold phase.

**Windows (native):** see [`agent/docs/WINDOWS.md`](agent/docs/WINDOWS.md) (MSVC, Zig 0.17, `upstream/`, manual `windows.yml`).

## Knowledge graph (graphify)

`graphify-out/` is a local knowledge graph of this repo (gitignored). It auto-refreshes:

| Trigger | What updates |
|---|---|
| `git commit` / merge / checkout | Changed **code** files (AST rebuild via installed git hooks) |
| Cursor agent turn end | `graphify update` via [`.cursor/hooks.json`](.cursor/hooks.json) |
| Doc / image edits | Run `/graphify --update` (or `graphify update .` for code-only) |
| Live while editing | Optional: `graphify watch .` in a terminal |

First build (already done once): `/graphify`. Hook status: `graphify hook status`.

### In-editor Graphify

With a folder open, use the Explorer title action **Build Codebase Graph** (type-hierarchy icon), or Command Palette → **Developer: Build Codebase Graph**, or accept the one-time offer after opening a folder. The app confirms that large repos can take several minutes, then runs `graphify update` on the workspace root in the background (requires the `graphify` CLI on PATH).

