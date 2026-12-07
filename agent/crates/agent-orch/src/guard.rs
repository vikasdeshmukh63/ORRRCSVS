//! Enforces leases at the moment a file is changed. A subtask's write tools are wrapped so a call that names a
//! path outside its leases is refused, and the model is told which paths it may change.

use std::sync::Arc;
use std::time::Duration;

use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use async_trait::async_trait;
use serde_json::Value;

use crate::lease::LeaseSet;

/// Tools that change a file's content or name. Other tools (terminal, memory, git) are refused or not file writers.
pub const FILE_WRITE_TOOLS: &[&str] = &["edit_file", "search_replace", "reapply", "write_file", "apply_patch", "move_file", "delete_file"];

/// Argument names that name a file a write tool changes.
const PATH_ARGUMENTS: &[&str] = &["path", "file_path", "target_file", "from", "to"];

/// The paths a write call names, in the order they appear in `PATH_ARGUMENTS`.
pub fn named_paths(arguments: &Value) -> Vec<String> {
    PATH_ARGUMENTS.iter().filter_map(|key| arguments.get(*key).and_then(Value::as_str)).map(str::to_owned).collect()
}

pub struct LeaseGuard {
    inner: Arc<dyn Tool>,
    leases: Arc<LeaseSet>,
}

impl LeaseGuard {
    pub fn new(inner: Arc<dyn Tool>, leases: Arc<LeaseSet>) -> Self {
        Self { inner, leases }
    }
}

#[async_trait]
impl Tool for LeaseGuard {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> Value {
        self.inner.parameters_schema()
    }

    fn timeout(&self) -> Duration {
        self.inner.timeout()
    }

    fn hidden(&self) -> bool {
        self.inner.hidden()
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let paths = named_paths(&arguments);
        if paths.is_empty() {
            return Ok(ToolOutcome::err(format!("`{}` must name the file it changes in `path`.", self.name())));
        }
        for path in &paths {
            if !self.leases.covers(path) {
                let allowed = if self.leases.paths().is_empty() { "none".to_owned() } else { self.leases.paths().join(", ") };
                return Ok(ToolOutcome::err(format!(
                    "`{path}` is not leased to this subtask, so it was not changed. Paths you may change: {allowed}."
                )));
            }
        }
        self.inner.call(arguments, cx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_path_argument_is_collected() {
        assert_eq!(named_paths(&json!({"from": "a.rs", "to": "b.rs"})), vec!["a.rs".to_owned(), "b.rs".to_owned()]);
        assert!(named_paths(&json!({"contents": "x"})).is_empty());
    }
}
