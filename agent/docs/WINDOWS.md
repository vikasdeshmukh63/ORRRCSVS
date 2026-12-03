# Building ORRRCSVS / VSRustium on Windows

Native Windows builds are milestone **M24** (still in progress upstream). This page is the ORRRCSVS overlay guide for compiling and testing on a Windows machine or via [`.github/workflows/windows.yml`](../../.github/workflows/windows.yml).

macOS/Linux packaging and the Studio cross-build (`port/tools/windows-build`) are documented in the root README and `port/notes.md`. Prefer this file for **local Windows** work.

## Prerequisites

| Tool | Notes |
|---|---|
| **Visual Studio Build Tools** (MSVC) | C++ workload + Windows SDK; required to link `*-pc-windows-msvc` |
| **Rust** (stable) | `rustup` default host `x86_64-pc-windows-msvc` (or arm64) |
| **Zig 0.17.x** | On `PATH`. Builds `libghostty-vt` for the terminal. Without it, `cargo` fails with `failed to execute zig build: program not found` |
| **Node.js 24** | VS Code upstream compile |
| **Bun** | Extension host build (`bun port/tools/build-exthost`) |
| **cargo-gc** (optional) | `cargo install cargo-gc --version 0.2.0 --locked`; README uses `cargo gc …` |

### Git settings (required)

The Windows CI workflow sets these; do the same locally so patches and fixtures stay LF:

```sh
git config core.autocrlf false
git config core.longpaths true
```

## Upstream VS Code checkout

The port reads VS Code from `upstream/` and never edits it. **A bare `vsrustium.exe` (including the CI artifact) is not an installer** — without `upstream/` compiled and `out-exthost/` built, the window opens then exits (look for `Module not found …/out-exthost/bootstrap-exthost.js` in a console redirect).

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

## Build and test

```sh
cd native
cargo build -p app
# or release:
cargo build --release -p app

cargo test -p app -p exthost --no-fail-fast
```

Binary: `native/target/debug/vsrustium.exe` or `native/target/release/vsrustium.exe`. Run that from the repo after `out-exthost/` exists — do not expect a setup wizard.

WebView2 Runtime ships with Windows 10/11; no separate install is usually needed for smoke runs.

## CI (manual)

[`.github/workflows/windows.yml`](../../.github/workflows/windows.yml) is **`workflow_dispatch` only** (not on every PR). It builds release `app` and runs `cargo test -p app -p exthost` on `windows-latest` (x64) and `windows-11-arm` (arm64), then uploads `vsrustium.exe`.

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

## What this does not cover yet

Packaging (zip / Inno Setup), Authenticode, full disk/clipboard/keyboard parity, and in-place updates remain open M24 ledger rows. See [`FEATURES.md`](FEATURES.md) E4 and `port/ledger.md` milestone M24.
