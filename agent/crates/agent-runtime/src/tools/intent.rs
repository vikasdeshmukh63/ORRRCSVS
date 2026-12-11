//! Idempotent tool wrapper over `ToolIntentLog`.

use std::sync::Arc;

use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use agent_recovery::{BeginToolExecution, ToolExecStatus, ToolIntentLog};
use agent_storage::{AgentId, ProjectId, TaskId};
use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

/// Wraps any `Tool` so every call is recorded and successful intents are never re-executed.
pub struct IntentLoggedTool {
    inner: Arc<dyn Tool>,
    intents: ToolIntentLog,
    project_id: ProjectId,
    task_id: Option<TaskId>,
    agent_id: Option<AgentId>,
    is_idempotent: bool,
}

impl IntentLoggedTool {
    pub fn new(
        inner: Arc<dyn Tool>,
        intents: ToolIntentLog,
        project_id: ProjectId,
        task_id: Option<TaskId>,
        agent_id: Option<AgentId>,
        is_idempotent: bool,
    ) -> Self {
        Self {
            inner,
            intents,
            project_id,
            task_id,
            agent_id,
            is_idempotent,
        }
    }
}

#[async_trait]
impl Tool for IntentLoggedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> Value {
        self.inner.parameters_schema()
    }

    fn timeout(&self) -> std::time::Duration {
        self.inner.timeout()
    }

    fn hidden(&self) -> bool {
        self.inner.hidden()
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let idempotency_key = arguments
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned())
            .unwrap_or_else(|| {
                format!(
                    "{}:{}:{}",
                    self.inner.name(),
                    self.task_id
                        .as_ref()
                        .map(|t| t.as_str().to_owned())
                        .unwrap_or_else(|| "none".into()),
                    Uuid::new_v4()
                )
            });

        let begin = BeginToolExecution {
            project_id: self.project_id.clone(),
            tool_name: self.inner.name().to_owned(),
            idempotency_key,
            args_redacted: redact_args(&arguments),
            session_id: None,
            task_id: self.task_id.clone(),
            agent_id: self.agent_id.clone(),
            is_idempotent: Some(self.is_idempotent),
        };

        let record = self
            .intents
            .begin(begin)
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;

        if record.status == ToolExecStatus::Succeeded {
            let content = record
                .output_summary_json
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| json!({"replayed": true}).to_string());
            return Ok(ToolOutcome::ok(content));
        }
        if record.status == ToolExecStatus::Failed {
            return Ok(ToolOutcome::err(
                record
                    .error_text
                    .unwrap_or_else(|| "prior failed intent".into()),
            ));
        }
        if record.status == ToolExecStatus::AmbiguousCrash {
            return Err(ToolError::Message(format!(
                "tool `{}` is ambiguous after crash; resolve approval before replay",
                self.inner.name()
            )));
        }

        let outcome = self.inner.call(arguments, cx).await;

        match &outcome {
            Ok(result) if !result.is_error => {
                let _ = self.intents.commit_side_effect(&record.id).await;
                let summary = json!({
                    "content": result.content,
                    "is_error": false,
                });
                let _ = self
                    .intents
                    .complete_success(&record.id, summary)
                    .await;
            }
            Ok(result) => {
                let _ = self
                    .intents
                    .complete_failure(&record.id, result.content.clone())
                    .await;
            }
            Err(err) => {
                let _ = self
                    .intents
                    .complete_failure(&record.id, err.to_string())
                    .await;
            }
        }

        outcome
    }
}

fn redact_args(args: &Value) -> Value {
    match args {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let key = k.to_ascii_lowercase();
                if key.contains("password")
                    || key.contains("secret")
                    || key.contains("token")
                    || key.contains("cookie")
                {
                    out.insert(k.clone(), Value::String("[redacted]".into()));
                } else {
                    out.insert(k.clone(), redact_args(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_args).collect()),
        other => other.clone(),
    }
}
