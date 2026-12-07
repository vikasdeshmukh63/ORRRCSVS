//! Typed tools with JSON schemas for the provider and a shared execution context.

mod apply_patch;
mod code_intel;
pub(crate) mod codebase_search;
mod delete_file;
mod echo;
mod edit_file;
mod find_files;
mod fs_util;
mod git;
mod graphify_query;
mod list_dir;
mod move_file;
mod read_file;
mod run_terminal;
mod search;
mod todo_write;
mod web_fetch;
mod web_search;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::apply::ApplyModel;
use crate::changes::ChangeTracker;
use crate::error::AgentError;
use crate::host::IdeHostBridge;
use crate::loop_::AgentEvent;
use crate::mode::AgentMode;
use crate::policy::PathPolicy;

pub use apply_patch::{ApplyPatchArgs, ApplyPatchTool, WriteFileTool};
pub use code_intel::{AnalyzeImportsTool, FindReferencesTool, FindSymbolTool, ReadDiagnosticsTool};
pub use codebase_search::{CodebaseSearchArgs, CodebaseSearchTool};
pub use delete_file::{DeleteFileArgs, DeleteFileTool};
pub use echo::EchoTool;
pub use edit_file::{EditFileArgs, EditFileTool, ReapplyArgs, ReapplyTool, SearchReplaceArgs, SearchReplaceTool};
pub use find_files::{FindFilesArgs, FindFilesTool};
pub use git::{GitTool, GitWriteTool};
pub use graphify_query::{GraphifyQueryArgs, GraphifyQueryTool};
pub use list_dir::{ListDirArgs, ListDirTool};
pub use move_file::{MoveFileArgs, MoveFileTool};
pub use read_file::{ReadFileArgs, ReadFileTool};
pub use run_terminal::{RunTerminalArgs, RunTerminalTool};
pub use search::{SearchArgs, SearchTool};
pub use todo_write::{TodoItem, TodoWriteTool, todo_markdown};
pub use web_fetch::{WebFetchArgs, WebFetchTool};
pub use web_search::{WebSearchArgs, WebSearchTool};

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<ToolError> for AgentError {
    fn from(error: ToolError) -> Self {
        AgentError::Tool { name: "tool".into(), message: error.to_string() }
    }
}

#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true }
    }
}

/// The last `edit_file` of a file in a run, for `reapply`.
#[derive(Clone, Debug)]
pub struct LastEdit {
    /// The file before that edit.
    pub before: String,
    pub instructions: String,
    pub code_edit: String,
}

/// Workspace-scoped context every tool receives.
#[derive(Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    pub mode: AgentMode,
    /// When false, `run_terminal` and `web_fetch` refuse to start (approval not granted).
    pub terminal_approved: bool,
    pub path_policy: PathPolicy,
    /// When true, file-writing tools snapshot the target file into `.orca/checkpoints` before writing.
    pub auto_checkpoint: bool,
    /// Every write is recorded here so the host can show, keep or undo the agent's changes.
    pub changes: ChangeTracker,
    /// Where tools report `FileChanged`; `None` outside a running loop.
    pub events: Option<broadcast::Sender<AgentEvent>>,
    /// Rewrites a file when `edit_file`'s own merge can not place an edit; `None` leaves such edits failed.
    pub apply_model: Option<Arc<dyn ApplyModel>>,
    /// The last `edit_file` per file, for `reapply`.
    pub edits: Arc<Mutex<HashMap<String, LastEdit>>>,
    /// The run's task list (`todo_write`).
    pub todos: Arc<Mutex<Vec<TodoItem>>>,
    /// Optional bridge to live IDE state (diagnostics, integrated terminal output).
    pub host_bridge: Option<Arc<dyn IdeHostBridge>>,
}

impl ToolContext {
    pub fn new(workspace_root: impl Into<PathBuf>, mode: AgentMode) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            mode,
            terminal_approved: false,
            path_policy: PathPolicy::default(),
            auto_checkpoint: true,
            changes: ChangeTracker::new(),
            events: None,
            apply_model: None,
            edits: Arc::default(),
            todos: Arc::default(),
            host_bridge: None,
        }
    }

    pub(crate) fn remember_edit(&self, path: &str, edit: LastEdit) {
        self.edits.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(path.to_owned(), edit);
    }

    pub(crate) fn last_edit(&self, path: &str) -> Option<LastEdit> {
        self.edits.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(path).cloned()
    }

    pub fn resolve(&self, relative: &Path) -> PathBuf {
        if relative.is_absolute() {
            relative.to_path_buf()
        } else {
            self.workspace_root.join(relative)
        }
    }

    /// Reject paths that escape the workspace (soft-fork / C3 hygiene).
    pub fn ensure_inside_workspace(&self, path: &Path) -> Result<PathBuf, ToolError> {
        let resolved = self.resolve(path);
        let root = self.workspace_root.canonicalize().unwrap_or_else(|_| self.workspace_root.clone());
        let full = resolved.canonicalize().unwrap_or(resolved.clone());
        if full.starts_with(&root) {
            Ok(full)
        } else {
            Err(ToolError::Message(format!("path `{}` is outside the workspace", path.display())))
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError>;

    /// Maximum wall-clock execution time allowed for a single invocation of this tool.
    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }

    /// A hidden tool still runs when called by name but is not offered to the model (legacy aliases).
    fn hidden(&self) -> bool {
        false
    }

    fn definition(&self) -> Value {
        serde_json::json!({
            "type": "function",
            "function": {
                "name": self.name(),
                "description": self.description(),
                "parameters": self.parameters_schema(),
            }
        })
    }
}

/// A tool under another name: an older name kept callable but not offered to the model.
pub struct AliasTool {
    name: &'static str,
    target: Arc<dyn Tool>,
}

impl AliasTool {
    pub fn new(name: &'static str, target: Arc<dyn Tool>) -> Self {
        Self { name, target }
    }
}

#[async_trait]
impl Tool for AliasTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.target.description()
    }

    fn parameters_schema(&self) -> Value {
        self.target.parameters_schema()
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        self.target.call(arguments, cx).await
    }

    fn timeout(&self) -> Duration {
        self.target.timeout()
    }

    fn hidden(&self) -> bool {
        true
    }
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_owned(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn definitions(&self) -> Vec<Value> {
        let mut names: Vec<_> = self.tools.keys().cloned().collect();
        names.sort();
        names.into_iter().filter_map(|name| self.tools.get(&name)).filter(|tool| !tool.hidden()).map(|tool| tool.definition()).collect()
    }

    /// The tools offered to the model in `mode`: hidden aliases and tools the mode would refuse are left out.
    pub fn definitions_for(&self, mode: AgentMode) -> Vec<Value> {
        let mut names: Vec<_> = self.tools.keys().cloned().collect();
        names.sort();
        names
            .into_iter()
            .filter(|name| mode.allows(name))
            .filter_map(|name| self.tools.get(&name))
            .filter(|tool| !tool.hidden())
            .map(|tool| tool.definition())
            .collect()
    }

    /// Cursor's agent tool set (codebase_search, read_file, list_dir, grep_search, file_search, edit_file,
    /// search_replace, delete_file, reapply, run_terminal_cmd, web_search, todo_write) plus git, web_fetch,
    /// move_file and graphify_query. Earlier names stay callable as hidden aliases.
    pub fn mvp() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(EchoTool));
        registry.register(Arc::new(CodebaseSearchTool));
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(ListDirTool));
        let grep: Arc<dyn Tool> = Arc::new(SearchTool);
        registry.register(grep.clone());
        registry.register(Arc::new(AliasTool::new("search", grep)));
        let file_search: Arc<dyn Tool> = Arc::new(FindFilesTool);
        registry.register(file_search.clone());
        registry.register(Arc::new(AliasTool::new("find_files", file_search)));
        registry.register(Arc::new(EditFileTool));
        registry.register(Arc::new(SearchReplaceTool));
        registry.register(Arc::new(ReapplyTool));
        registry.register(Arc::new(WriteFileTool));
        registry.register(Arc::new(ApplyPatchTool));
        registry.register(Arc::new(MoveFileTool));
        registry.register(Arc::new(DeleteFileTool));
        let terminal: Arc<dyn Tool> = Arc::new(RunTerminalTool);
        registry.register(terminal.clone());
        registry.register(Arc::new(AliasTool::new("run_terminal", terminal)));
        registry.register(Arc::new(WebSearchTool));
        registry.register(Arc::new(WebFetchTool));
        registry.register(Arc::new(GitTool));
        registry.register(Arc::new(GitWriteTool));
        registry.register(Arc::new(ReadDiagnosticsTool));
        registry.register(Arc::new(FindSymbolTool));
        registry.register(Arc::new(FindReferencesTool));
        registry.register(Arc::new(AnalyzeImportsTool));
        registry.register(Arc::new(TodoWriteTool));
        registry.register(Arc::new(GraphifyQueryTool));
        registry
    }
}
