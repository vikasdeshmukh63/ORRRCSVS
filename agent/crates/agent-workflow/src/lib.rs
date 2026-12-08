//! ORRRCSVS Agent OS durable n8n-style DAG workflow engine (`agent-workflow`, Phase 7):
//! - Versioned immutable graphs (`workflow_versions`) with trigger + action/logic nodes
//! - Per-node `workflow_node_executions` checkpoints with idempotency keys
//! - Crash-safe resume that skips completed nodes and re-runs only incomplete steps
//! - HumanApproval / Delay parking + If/Switch/Parallel/Join branch semantics

#![forbid(unsafe_code)]

mod engine;
mod error;
mod graph;
mod model;
mod nodes;

pub use engine::WorkflowEngine;
pub use error::{WorkflowError, WorkflowResult};
pub use graph::{
    NodeKind, RetryPolicy, TriggerSpec, WorkflowEdge, WorkflowGraph, WorkflowNode,
};
pub use model::{
    CreateWorkflowRequest, ExecutionStatus, NodeExecStatus, NodeExecution, StartExecutionRequest,
    WorkflowExecution, WorkflowRecord, WorkflowVersionRecord,
};
pub use nodes::{HandlerRegistry, NodeContext, NodeHandler, NodeOutcome, lookup_path};
