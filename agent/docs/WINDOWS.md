# Building ORRRCSVS / VSRustium on Windows

Native Windows builds are milestone **M24** (still in progress upstream). This page is the ORRRCSVS overlay guide for compiling and testing on a Windows machine or via [`.github/workflows/windows.yml`](../../.github/workflows/windows.yml).

macOS/Linux packaging and the Studio cross-build (`port/tools/windows-build`) are documented in the root README and `port/notes.md`. Prefer this file for **local Windows** work.

## Prerequisites

| Tool | Notes |
|---|---|
| **Visual Studio Build Tools** (MSVC) | C++ workload + Windows SDK; required to link `*-pc-windows-msvc` |
| **Rust** (stable) | `rustup` default host `x86_64-pc-windows-msvc` (or arm64) |
| **Zig 0.17.x** | On `PATH`. Builds `libghostty-vt` for the terminal. Without it, `cargo` fails with `failed to execute zig build: program not found` |
| **Node.js 24** | VS Code upstream compile; also optional host via `orca --node` |
| **Bun** | Extension host build (`bun port/tools/build-exthost`). Default host runtime; use `--node` if Bun misbehaves |
| **cargo-gc** (optional) | `cargo install cargo-gc --version 0.2.0 --locked`; README uses `cargo gc …` |

### Git settings (required)

The Windows CI workflow sets these; do the same locally so patches and fixtures stay LF:

```sh
git config core.autocrlf false
git config core.longpaths true
```

## Upstream VS Code checkout

The port reads VS Code from `upstream/` and never edits it. **A bare `orca.exe` (including the CI artifact) is not an installer** — without `upstream/` compiled and `out-exthost/` built, the window opens then exits (look for `Module not found …/out-exthost/bootstrap-exthost.js` in a console redirect).

```sh
git clone --branch 1.148.0 --depth 1 https://github.com/microsoft/vscode upstream
cd upstream
# Node 24 is ideal; Node 26 works with the skip flag (CI does the same).
export VSCODE_SKIP_NODE_VERSION_CHECK=1
pnpm@12.16.0 install   # or: npx -y pnpm@12.16.0 install
pnpm run compile
cd ..
# Windows `cp -R` can fail on Playwright junctions under sessions e2e tests:
rm -rf upstream/src/vs/sessions/test/e2e/node_modules
bun port/tools/build-exthost
```

`VSCODE_SRC` defaults to `upstream/` relative to the repo (see crate `build.rs` / `vscode_src.rs`). Missing `upstream/` makes `cargo check -p app` fail early.

If native modules fail with **MSB8040 Spectre-mitigated libraries**, install “MSVC Spectre-mitigated libs” in Visual Studio Installer (Individual components), or temporarily set `"SpectreMitigation": "false"` in the failing package’s `binding.gyp` and rebuild that package.

## Dev loop (no installer)

Do **not** rebuild `OrcaUserSetup-*.exe` to try UI changes. Run from the checkout so `upstream/` and `out-exthost/` are used as the app root:

```sh
# from repo root (Git Bash / WSL): builds debug and launches
agent/scripts/dev-run

# open a folder
agent/scripts/dev-run -- /e/ORRRCSVS

# faster iteration after the first build: skip rebuild, just run
native/target/debug/orca.exe

# optional release-profile binary (slower compile)
agent/scripts/dev-run --release
```

On Windows you can also double-click / call `agent\scripts\dev-run.cmd`.

One-time prerequisites (same as below): `upstream/` compiled, `bun port/tools/build-exthost`, Zig 0.17 on `PATH`. After Rust edits, `dev-run` rebuilds then starts; after only doc/config tweaks that the running app reloads, keep the window open.

If the window vanishes right after `launching …/orca.exe`, check the console for `SyntaxError: Export named 'flushCompileCache'` (rebuild with `bun port/tools/build-exthost` — the builder rewrites that import for Bun) or for a second start that handed off to an already-running instance (`claimInstance` exits the new process).

Installer / zip packaging is only for shipping (see Packaging).

## Build and test

```sh
cd native
cargo build -p app
# or release:
cargo build --release -p app

cargo test -p app -p exthost --no-fail-fast
```

Binary: `native/target/debug/orca.exe` or `native/target/release/orca.exe`. Run that from the repo after `out-exthost/` exists — a bare exe is not an installer (see packaging below).

WebView2 Runtime ships with Windows 10/11; no separate install is usually needed for smoke runs.

Integrated terminal uses ConPTY and Windows profiles (PowerShell, Windows PowerShell, Command Prompt, Git Bash when present). Rebuild `app` after pulling terminal fixes so a packaged or `cargo run` binary picks them up.

Terminal letter-spacing / panel overlap on Windows: (1) macOS `Menlo` defaults → proportional Segoe UI; fixed by Consolas + walking the CSS font stack. (2) DirectWrite design metrics are wider than hinted paint advances — cell width now uses `layout_width`. (3) Editor cards now `overflow_hidden` so Welcome footers cannot paint over the panel tabs. Relaunch with `agent/scripts/dev-run` after a rebuild.

## Packaging (zip + user setup)

After a release build and `bun port/tools/build-exthost`:

```sh
bun port/tools/package-windows
```

If `ISCC` is not installed, the script downloads the npm `innosetup` package (ships `ISCC.exe`) into `native/target/innosetup-npm/`. You can also install Inno Setup 6+ yourself (`winget install JRSoftware.InnoSetup --source winget`) or set `ISCC=C:\Path\ISCC.exe`.

Outputs under `native/target/` (names use the display version from `port/product.json` `release`):

| Artifact | Role |
|---|---|
| `Orca-win32-<arch>/` | Staged layout: `orca.exe`, `bun.exe`, `bin\orca.cmd`, `resources\app\` |
| `Orca-<version>-win32-<arch>.zip` | Portable archive + `win32-<arch>.json` update feed entry |
| `OrcaUserSetup-<version>-<arch>.exe` | Per-user Inno setup (`%LOCALAPPDATA%\Programs\Orca`), Start Menu, optional PATH / file associations |

`SKIP_SETUP=1` skips Inno. The setup is unsigned (M24 Authenticode still open).

## CI (manual)

[`.github/workflows/windows.yml`](../../.github/workflows/windows.yml) is **`workflow_dispatch` only** (not on every PR). It builds release `app` and runs `cargo test -p app -p exthost` on `windows-latest` (x64) and `windows-11-arm` (arm64), then uploads `orca.exe`.

```sh
gh workflow run windows.yml --ref <branch>
gh run list --workflow=windows.yml --limit 5
```

## Common failures

| Symptom | Fix |
|---|---|
| `failed to execute zig build: program not found` | Install Zig **0.17.x** and ensure `zig` is on `PATH` |
| `VSCODE_SRC … upstream: The system cannot find the file` | Clone and compile the VS Code tag into `upstream/` |
| Patch / fixture failures after clone | `core.autocrlf false`; re-checkout clean |
| Unix-only test compile errors | Should be cfg-gated for Windows; see M24 ledger row `update/install/tests.rs:80` |

## Orca Agent API keys

Provider API keys for Orca Agent are stored in **Windows Credential Manager** as generic credentials under the service name `Orca Agent Secrets` (account `apiKey.<providerId>`). They are never written into `orca-agent.json` or the git tree. If Credential Manager write fails (policy / profile), paste still works for the session only when set via env `ORR_AGENT_API_KEY`.

## What this does not cover yet

Authenticode signing, in-place updates through the user setup, and full disk/clipboard/keyboard parity remain open M24 ledger rows. See [`FEATURES.md`](FEATURES.md) E4 and `port/ledger.md` milestone M24.
