//! Host bridge allowing `agent-core` tools and the Verification Gate to query live IDE state
//! (diagnostics / markers, active terminal tail) without taking any dependency on GPUI.

use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

impl DiagnosticSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARN",
            Self::Info => "INFO",
            Self::Hint => "HINT",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDiagnostic {
    pub severity: DiagnosticSeverity,
    /// Workspace-relative path (forward slashes) or URI when outside workspace.
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub message: String,
    pub source: Option<String>,
}

/// Thread-safe bridge implemented by the IDE Workbench (or mocked in headless tests).
pub trait IdeHostBridge: Send + Sync {
    /// Live compiler / LSP diagnostics, optionally filtered by workspace-relative path substring.
    fn diagnostics(&self, file_filter: Option<&str>) -> Vec<HostDiagnostic>;

    /// Recent lines from the IDE's active integrated terminal, if any.
    fn terminal_tail(&self, max_lines: usize) -> Option<String>;
}

#[derive(Default)]
struct SnapshotInner {
    diagnostics: Vec<HostDiagnostic>,
    terminal_lines: Vec<String>,
}

/// Lock-free-feeling `RwLock` snapshot bridge: the GPUI main thread pushes fresh marker/terminal
/// snapshots whenever a turn starts or markers change, and background agent threads read in O(1).
#[derive(Clone, Default)]
pub struct SnapshotHostBridge {
    inner: Arc<RwLock<SnapshotInner>>,
}

impl SnapshotHostBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_diagnostics(&self, diagnostics: Vec<HostDiagnostic>) {
        if let Ok(mut guard) = self.inner.write() {
            guard.diagnostics = diagnostics;
        }
    }

    pub fn set_terminal_lines(&self, lines: Vec<String>) {
        if let Ok(mut guard) = self.inner.write() {
            guard.terminal_lines = lines;
        }
    }
}

impl IdeHostBridge for SnapshotHostBridge {
    fn diagnostics(&self, file_filter: Option<&str>) -> Vec<HostDiagnostic> {
        let Ok(guard) = self.inner.read() else { return Vec::new() };
        let filter = file_filter.map(|f| f.trim().trim_start_matches('@').replace('\\', "/").to_ascii_lowercase());
        guard
            .diagnostics
            .iter()
            .filter(|d| match &filter {
                Some(f) if !f.is_empty() => d.file.replace('\\', "/").to_ascii_lowercase().contains(f),
                _ => true,
            })
            .cloned()
            .collect()
    }

    fn terminal_tail(&self, max_lines: usize) -> Option<String> {
        let Ok(guard) = self.inner.read() else { return None };
        if guard.terminal_lines.is_empty() {
            return None;
        }
        let start = guard.terminal_lines.len().saturating_sub(max_lines);
        Some(guard.terminal_lines[start..].join("\n"))
    }
}
