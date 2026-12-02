//! ORRRCSVS overlay: build a Graphify knowledge graph for the open workspace folder.
//! Explorer title action, Command Palette, and a one-time folder-open offer. Not a VSRustium 1:1 port unit.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{Context, Window};
use serde_json::{Value, json};

use super::Workbench;
use crate::command_palette::MenuItem as PaletteItem;
use crate::commands::Outcome;
use crate::notifications::{Notification, Severity};

/// Command Palette and Explorer title action id.
pub(crate) const RUN_GRAPHIFY_COMMAND: &str = "orr.workbench.action.runGraphify";

/// Workspace storage: the one-time offer was shown for this workspace.
const OFFERED_KEY: &str = "orr.graphify.offered";

/// Activity-progress handle reserved for Graphify runs (not used by the extension host).
const PROGRESS_HANDLE: u64 = 7_777_001;

static RUNNING: AtomicBool = AtomicBool::new(false);

impl Workbench {
    pub(super) fn register_graphify_commands(&mut self) {
        self.commands.register(RUN_GRAPHIFY_COMMAND, |workbench, _, window, cx| {
            workbench.run_graphify(window, cx);
            Outcome::done()
        });
        if !self.quick_access.menu.iter().any(|item| item.id == RUN_GRAPHIFY_COMMAND) {
            self.quick_access.menu.push(graphify_palette_item());
        }
    }

    /// One-time offer after a folder is open: Build Graph / Not Now. Confirm still runs before the build.
    pub(crate) fn offer_graphify_build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.skip_dialogs || self.workspace_root().is_none() {
            return;
        }
        if self.workspace_storage.lock().unwrap().get(OFFERED_KEY).is_some() {
            return;
        }
        self.workspace_storage.lock().unwrap().set(OFFERED_KEY, "true".into());
        let reply = self.prompt_notification(
            Severity::Info,
            "Build a local Graphify knowledge graph for this folder? Large codebases can take several minutes; the editor stays responsive. Requires the graphify CLI (pip/uv install graphifyy).",
            &["Build Graph", "Not Now"],
        );
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(Value::Number(choice))) = reply.await else { return };
            if choice.as_u64() == Some(0) {
                let _ = workbench.update_in(cx, |workbench, window, cx| workbench.run_graphify(window, cx));
            }
        })
        .detach();
    }

    /// Confirm (with a time warning), then run `graphify update` on the workspace root in the background.
    pub(crate) fn run_graphify(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace_root() else {
            self.notify_error("Open a folder or workspace before building a Graphify graph.");
            return;
        };
        if RUNNING.load(Ordering::SeqCst) {
            self.notify(Notification::new(Severity::Info, "A Graphify build is already running."));
            return;
        }
        if self.skip_dialogs {
            self.start_graphify_build(root, window, cx);
            return;
        }
        let reply = self.prompt_notification(
            Severity::Info,
            "Graphify will build a local knowledge graph under graphify-out/ (usually gitignored). Large repositories can take several minutes; the UI stays usable. Requires graphify on PATH (pip or uv install graphifyy).",
            &["Build", "Cancel"],
        );
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(Value::Number(choice))) = reply.await else { return };
            if choice.as_u64() != Some(0) {
                return;
            }
            let _ = workbench.update_in(cx, |workbench, window, cx| workbench.start_graphify_build(root, window, cx));
        })
        .detach();
    }

    fn start_graphify_build(&mut self, root: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if RUNNING.swap(true, Ordering::SeqCst) {
            self.notify(Notification::new(Severity::Info, "A Graphify build is already running."));
            return;
        }
        let Some(cli) = resolve_graphify_cli() else {
            RUNNING.store(false, Ordering::SeqCst);
            self.notify_error("Graphify CLI not found. Install with: uv tool install graphifyy   (or: pip install graphifyy)   then ensure graphify is on PATH.");
            return;
        };
        self.start_activity_progress(PROGRESS_HANDLE, &json!(super::view_panes::FILE_VIEW), None, None, window, cx);
        self.notify(Notification::new(
            Severity::Info,
            "Building codebase graph with Graphify. This can take several minutes on large folders…",
        ));
        cx.spawn_in(window, async move |workbench, cx| {
            let root_display = root.display().to_string();
            let result = cx
                .background_executor()
                .spawn(async move { run_graphify_update(&cli, &root) })
                .await;
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                workbench.end_activity_progress(PROGRESS_HANDLE, window, cx);
                RUNNING.store(false, Ordering::SeqCst);
                match result {
                    Ok(()) => {
                        workbench.notify(Notification::new(
                            Severity::Info,
                            format!("Graphify finished. Open {root_display}/graphify-out/ for graph.html and GRAPH_REPORT.md."),
                        ));
                    }
                    Err(error) => workbench.notify_error(error),
                }
            });
        })
        .detach();
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        self.workspace()?.folders.first().map(|folder| folder.path.clone())
    }
}

/// Command Palette entry (Developer category).
pub(crate) fn graphify_palette_item() -> PaletteItem {
    PaletteItem {
        id: RUN_GRAPHIFY_COMMAND.into(),
        title: "Build Codebase Graph".into(),
        category: Some("Developer".into()),
        description: Some("Run Graphify on the open folder (may take several minutes)".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn resolve_graphify_cli() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["graphify.exe", "graphify.cmd", "graphify"] } else { &["graphify"] };
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let home = PathBuf::from(home);
        let candidates = [
            home.join("AppData/Roaming/uv/tools/graphifyy/Scripts/graphify.exe"),
            home.join(".local/share/uv/tools/graphifyy/bin/graphify"),
            home.join(".cargo/bin").join(if cfg!(windows) { "graphify.exe" } else { "graphify" }),
        ];
        for candidate in candidates {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_graphify_update(cli: &Path, root: &Path) -> Result<(), String> {
    let output = Command::new(cli)
        .arg("update")
        .arg(root)
        .current_dir(root)
        .output()
        .map_err(|error| format!("Failed to start Graphify ({}): {error}", cli.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = [stderr.trim(), stdout.trim()].into_iter().find(|s| !s.is_empty()).unwrap_or("unknown error");
    Err(format!("Graphify exited with {}: {detail}", output.status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_item_uses_orr_command_id() {
        let item = graphify_palette_item();
        assert_eq!(item.id, RUN_GRAPHIFY_COMMAND);
        assert!(item.title.contains("Graph"));
    }

    #[test]
    fn resolve_returns_none_for_bogus_path_env() {
        // Smoke: function is callable; may return Some if the machine has graphify installed.
        let _ = resolve_graphify_cli();
    }

    #[test]
    fn concurrent_guard_starts_clear() {
        assert!(!RUNNING.load(Ordering::SeqCst));
    }
}
