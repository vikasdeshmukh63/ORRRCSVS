//! Pluggable node handlers + built-in logic evaluation.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

use crate::error::{WorkflowError, WorkflowResult};
use crate::graph::{NodeKind, WorkflowNode};

/// Context passed into a node handler.
#[derive(Clone, Debug)]
pub struct NodeContext {
    pub execution_id: String,
    pub node: WorkflowNode,
    pub input: Value,
    pub attempt: i64,
    pub now_ms: i64,
}

/// Result of running a node.
#[derive(Clone, Debug)]
pub enum NodeOutcome {
    /// Node finished; `branch` selects If/Switch outbound edges (None = all unlabeled).
    Completed {
        output: Value,
        branch: Option<String>,
    },
    /// Park the execution (Delay not ready / HumanApproval pending).
    Waiting { output: Value },
    Failed { error: String },
}

/// Extension point for Action / Set / custom nodes.
#[async_trait]
pub trait NodeHandler: Send + Sync {
    fn name(&self) -> &str;
    async fn run(&self, ctx: &NodeContext) -> WorkflowResult<NodeOutcome>;
}

/// In-memory registry of named action handlers.
#[derive(Default, Clone)]
pub struct HandlerRegistry {
    handlers: HashMap<String, Arc<dyn NodeHandler>>,
}

impl HandlerRegistry {
    pub fn new() -> Self {
        let mut reg = Self {
            handlers: HashMap::new(),
        };
        reg.register(Arc::new(EchoHandler));
        reg.register(Arc::new(FailHandler));
        reg.register(Arc::new(SetFieldsHandler));
        reg
    }

    pub fn register(&mut self, handler: Arc<dyn NodeHandler>) {
        self.handlers.insert(handler.name().to_owned(), handler);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn NodeHandler>> {
        self.handlers.get(name).cloned()
    }
}

struct EchoHandler;
#[async_trait]
impl NodeHandler for EchoHandler {
    fn name(&self) -> &str {
        "echo"
    }
    async fn run(&self, ctx: &NodeContext) -> WorkflowResult<NodeOutcome> {
        let message = ctx
            .node
            .config
            .get("message")
            .cloned()
            .unwrap_or_else(|| json!("ok"));
        Ok(NodeOutcome::Completed {
            output: json!({
                "echo": message,
                "input": ctx.input,
            }),
            branch: None,
        })
    }
}

struct FailHandler;
#[async_trait]
impl NodeHandler for FailHandler {
    fn name(&self) -> &str {
        "fail"
    }
    async fn run(&self, ctx: &NodeContext) -> WorkflowResult<NodeOutcome> {
        let reason = ctx
            .node
            .config
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("intentional failure")
            .to_owned();
        Ok(NodeOutcome::Failed { error: reason })
    }
}

struct SetFieldsHandler;
#[async_trait]
impl NodeHandler for SetFieldsHandler {
    fn name(&self) -> &str {
        "set"
    }
    async fn run(&self, ctx: &NodeContext) -> WorkflowResult<NodeOutcome> {
        let mut out = ctx.input.clone();
        if let Some(fields) = ctx.node.config.get("fields").and_then(|v| v.as_object()) {
            if let Some(obj) = out.as_object_mut() {
                for (k, v) in fields {
                    obj.insert(k.clone(), v.clone());
                }
            } else {
                out = json!(fields.clone());
            }
        }
        Ok(NodeOutcome::Completed {
            output: out,
            branch: None,
        })
    }
}

/// Evaluate built-in logic nodes (If / Switch / Delay / Approval / Parallel / Join / Loop / Trigger).
pub async fn run_builtin(
    ctx: &NodeContext,
    handlers: &HandlerRegistry,
) -> WorkflowResult<NodeOutcome> {
    match ctx.node.kind {
        NodeKind::Trigger => Ok(NodeOutcome::Completed {
            output: ctx.input.clone(),
            branch: None,
        }),
        NodeKind::Parallel | NodeKind::Join => Ok(NodeOutcome::Completed {
            output: ctx.input.clone(),
            branch: None,
        }),
        NodeKind::Set => {
            let handler = handlers.get("set").expect("set handler registered");
            handler.run(ctx).await
        }
        NodeKind::Action => {
            let name = ctx
                .node
                .config
                .get("handler")
                .and_then(|v| v.as_str())
                .unwrap_or("echo");
            let handler = handlers.get(name).ok_or_else(|| {
                WorkflowError::Invalid(format!("unknown action handler `{name}`"))
            })?;
            handler.run(ctx).await
        }
        NodeKind::If => {
            let ok = eval_predicate(
                ctx.node.config.get("expr").unwrap_or(&Value::Null),
                &ctx.input,
            )?;
            Ok(NodeOutcome::Completed {
                output: ctx.input.clone(),
                branch: Some(if ok { "true".into() } else { "false".into() }),
            })
        }
        NodeKind::Switch => {
            let path = ctx
                .node
                .config
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("$.case");
            let val = lookup_path(&ctx.input, path)
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "default".into());
            Ok(NodeOutcome::Completed {
                output: ctx.input.clone(),
                branch: Some(val),
            })
        }
        NodeKind::Loop => {
            // Single-iteration control: if `continue_path` is true, branch "continue", else "done".
            let path = ctx
                .node
                .config
                .get("continue_path")
                .and_then(|v| v.as_str())
                .unwrap_or("$.continue");
            let cont = lookup_path(&ctx.input, path)
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Ok(NodeOutcome::Completed {
                output: ctx.input.clone(),
                branch: Some(if cont {
                    "continue".into()
                } else {
                    "done".into()
                }),
            })
        }
        NodeKind::Delay => {
            let until = ctx
                .node
                .config
                .get("until_ms")
                .and_then(|v| v.as_i64())
                .or_else(|| {
                    ctx.node
                        .config
                        .get("delay_ms")
                        .and_then(|v| v.as_i64())
                        .map(|d| ctx.now_ms + d)
                })
                .unwrap_or(ctx.now_ms);
            if ctx.now_ms < until {
                Ok(NodeOutcome::Waiting {
                    output: json!({ "until_ms": until }),
                })
            } else {
                Ok(NodeOutcome::Completed {
                    output: ctx.input.clone(),
                    branch: None,
                })
            }
        }
        NodeKind::HumanApproval => {
            let approved = ctx
                .node
                .config
                .get("auto_approve")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || ctx
                    .input
                    .get("_approved")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            if approved {
                Ok(NodeOutcome::Completed {
                    output: ctx.input.clone(),
                    branch: Some("approved".into()),
                })
            } else {
                Ok(NodeOutcome::Waiting {
                    output: json!({ "waiting_for": "human_approval" }),
                })
            }
        }
    }
}

fn eval_predicate(expr: &Value, input: &Value) -> WorkflowResult<bool> {
    if let Some(path) = expr.get("path").and_then(|v| v.as_str()) {
        let actual = lookup_path(input, path).cloned().unwrap_or(Value::Null);
        if let Some(eq) = expr.get("eq") {
            return Ok(&actual == eq);
        }
        if let Some(b) = actual.as_bool() {
            return Ok(b);
        }
        return Ok(!actual.is_null());
    }
    if let Some(b) = expr.as_bool() {
        return Ok(b);
    }
    Ok(true)
}

/// Resolve `$.a.b` style paths against a JSON value.
pub fn lookup_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let trimmed = path.trim().trim_start_matches('$').trim_start_matches('.');
    if trimmed.is_empty() {
        return Some(value);
    }
    let mut cur = value;
    for part in trimmed.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}
