//! Versioned SQLite schema migrations for the 21 core Agent OS relational tables (Section 18).

use rusqlite::{Connection, OptionalExtension, params};

use crate::contracts::now_unix_ms;
use crate::error::{StorageError, StorageResult};

/// Canonical list of all 21 core Agent OS tables required by Section 18.
pub const REQUIRED_TABLES: [&str; 21] = [
    "users",
    "projects",
    "agents",
    "agent_configs",
    "tasks",
    "task_dependencies",
    "messages",
    "conversations",
    "workflows",
    "workflow_versions",
    "workflow_executions",
    "workflow_node_executions",
    "tool_registry",
    "tool_executions",
    "approvals",
    "checkpoints",
    "memory_records",
    "schedules",
    "event_logs",
    "execution_sessions",
    "model_usage",
];

#[derive(Clone, Copy, Debug)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedMigration {
    pub version: i64,
    pub name: String,
    pub checksum: String,
    pub applied_at_ms: i64,
}

pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "0001_agent_os_core_21_tables",
    sql: MIGRATION_0001_SQL,
}];

/// Deterministic 64-bit FNV-1a hex checksum so schema drift is detected immediately on startup.
pub fn fnv1a_hex(sql: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in sql.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub fn run_migrations(conn: &mut Connection) -> StorageResult<Vec<AppliedMigration>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY NOT NULL,
            name TEXT NOT NULL,
            checksum TEXT NOT NULL,
            applied_at_ms INTEGER NOT NULL
        );",
    )?;

    for migration in MIGRATIONS {
        let expected = fnv1a_hex(migration.sql);
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT name, checksum FROM schema_migrations WHERE version = ?1",
                params![migration.version],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((applied_name, actual)) = existing {
            if actual != expected {
                return Err(StorageError::MigrationChecksumMismatch {
                    version: migration.version,
                    name: applied_name,
                    expected,
                    actual,
                });
            }
            continue;
        }

        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![migration.version, migration.name, expected, now_unix_ms()],
        )?;
        tx.commit()?;
    }

    list_applied_migrations(conn)
}

pub fn list_applied_migrations(conn: &Connection) -> StorageResult<Vec<AppliedMigration>> {
    let mut stmt = conn.prepare(
        "SELECT version, name, checksum, applied_at_ms
         FROM schema_migrations
         ORDER BY version ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(AppliedMigration {
            version: row.get(0)?,
            name: row.get(1)?,
            checksum: row.get(2)?,
            applied_at_ms: row.get(3)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
}

const MIGRATION_0001_SQL: &str = r#"
-- 1. users
CREATE TABLE users (
    id TEXT PRIMARY KEY NOT NULL,
    handle TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'operator',
    preferences_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

-- 2. projects
CREATE TABLE projects (
    id TEXT PRIMARY KEY NOT NULL,
    owner_user_id TEXT NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    root_path TEXT NOT NULL UNIQUE,
    policy_json TEXT NOT NULL DEFAULT '{}',
    quota_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

-- 3. agents
CREATE TABLE agents (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    role TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    lifecycle_state TEXT NOT NULL DEFAULT 'REGISTERED'
        CHECK (lifecycle_state IN (
            'REGISTERED','INITIALIZING','IDLE','ASSIGNED','RUNNING',
            'WAITING','PAUSED','COMPLETED','FAILED','STOPPED'
        )),
    active_config_version INTEGER NOT NULL DEFAULT 1,
    current_task_id TEXT,
    last_heartbeat_ms INTEGER,
    resource_usage_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_agents_project_state ON agents(project_id, lifecycle_state);
CREATE INDEX idx_agents_heartbeat ON agents(lifecycle_state, last_heartbeat_ms);

-- 4. agent_configs
CREATE TABLE agent_configs (
    id TEXT PRIMARY KEY NOT NULL,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    system_instructions TEXT NOT NULL DEFAULT '',
    model_config_json TEXT NOT NULL DEFAULT '{}',
    available_tools_json TEXT NOT NULL DEFAULT '[]',
    permission_profile_json TEXT NOT NULL DEFAULT '{}',
    memory_namespace TEXT NOT NULL,
    max_concurrency INTEGER NOT NULL DEFAULT 1 CHECK (max_concurrency >= 1),
    timeout_ms INTEGER NOT NULL DEFAULT 120000 CHECK (timeout_ms > 0),
    created_at_ms INTEGER NOT NULL,
    UNIQUE(agent_id, version)
);

-- 5. conversations
CREATE TABLE conversations (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    initiator_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','archived','closed')),
    root_task_id TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_conversations_project_updated ON conversations(project_id, updated_at_ms DESC);

-- 6. tasks
CREATE TABLE tasks (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    conversation_id TEXT REFERENCES conversations(id) ON DELETE SET NULL,
    parent_task_id TEXT REFERENCES tasks(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    priority INTEGER NOT NULL DEFAULT 1 CHECK (priority BETWEEN 0 AND 3),
    status TEXT NOT NULL DEFAULT 'inbox'
        CHECK (status IN (
            'inbox','queued','planning','ready','running',
            'blocked','waiting_for_approval','completed','failed','cancelled'
        )),
    assigned_agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
    lease_owner TEXT,
    lease_token TEXT,
    lease_expires_ms INTEGER,
    fencing_token INTEGER NOT NULL DEFAULT 0,
    delegation_depth INTEGER NOT NULL DEFAULT 0 CHECK (delegation_depth >= 0),
    retry_count INTEGER NOT NULL DEFAULT 0,
    max_retries INTEGER NOT NULL DEFAULT 3,
    progress_pct INTEGER NOT NULL DEFAULT 0 CHECK (progress_pct BETWEEN 0 AND 100),
    execution_plan_json TEXT NOT NULL DEFAULT '{}',
    result_json TEXT,
    error_json TEXT,
    deadline_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_tasks_status_priority ON tasks(project_id, status, priority DESC, created_at_ms ASC);
CREATE INDEX idx_tasks_assigned_agent ON tasks(assigned_agent_id, status);
CREATE INDEX idx_tasks_parent ON tasks(parent_task_id);
CREATE INDEX idx_tasks_expired_leases ON tasks(status, lease_expires_ms);

-- 7. task_dependencies
CREATE TABLE task_dependencies (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    depends_on_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    dependency_kind TEXT NOT NULL DEFAULT 'finish_to_start',
    satisfied_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (task_id, depends_on_task_id),
    CHECK (task_id <> depends_on_task_id)
);
CREATE INDEX idx_task_dependencies_reverse ON task_dependencies(depends_on_task_id);

-- 8. messages
CREATE TABLE messages (
    message_id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
    queue_name TEXT NOT NULL,
    original_queue TEXT NOT NULL,
    conversation_id TEXT REFERENCES conversations(id) ON DELETE SET NULL,
    task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
    workflow_id TEXT,
    sender_id TEXT NOT NULL,
    receiver_id TEXT NOT NULL,
    message_type TEXT NOT NULL
        CHECK (message_type IN (
            'USER_MESSAGE','AGENT_MESSAGE','TASK_REQUEST','TASK_ASSIGNED',
            'TASK_STARTED','TASK_COMPLETED','TASK_FAILED','TASK_CANCELLED',
            'TOOL_REQUEST','TOOL_RESPONSE','APPROVAL_REQUEST','APPROVAL_RESPONSE',
            'AGENT_HANDOFF','AGENT_STATUS','WORKFLOW_TRIGGER','SYSTEM_EVENT','HEARTBEAT'
        )),
    priority INTEGER NOT NULL DEFAULT 1 CHECK (priority BETWEEN 0 AND 3),
    payload_json TEXT NOT NULL,
    correlation_id TEXT NOT NULL,
    causation_id TEXT,
    idempotency_key TEXT UNIQUE,
    delegation_depth INTEGER NOT NULL DEFAULT 0 CHECK (delegation_depth >= 0),
    hop_count INTEGER NOT NULL DEFAULT 0 CHECK (hop_count >= 0),
    ancestor_agents_json TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL DEFAULT 'QUEUED'
        CHECK (status IN (
            'CREATED','QUEUED','DELIVERED','PROCESSING','ACKNOWLEDGED','COMPLETED',
            'RETRY_PENDING','FAILED','DEAD_LETTER','EXPIRED','CANCELLED'
        )),
    retry_count INTEGER NOT NULL DEFAULT 0,
    max_retries INTEGER NOT NULL DEFAULT 3,
    consumer_id TEXT,
    lease_token TEXT,
    visibility_expires_ms INTEGER,
    available_at_ms INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    delivered_at_ms INTEGER,
    acknowledged_at_ms INTEGER,
    completed_at_ms INTEGER,
    expires_at_ms INTEGER,
    last_error TEXT
);
CREATE INDEX idx_messages_dequeue
    ON messages(queue_name, status, available_at_ms ASC, priority DESC, created_at_ms ASC);
CREATE INDEX idx_messages_receiver_inbox
    ON messages(receiver_id, status, priority DESC, created_at_ms ASC);
CREATE INDEX idx_messages_visibility_reap
    ON messages(status, visibility_expires_ms ASC);
CREATE INDEX idx_messages_expiration
    ON messages(status, expires_at_ms ASC) WHERE expires_at_ms IS NOT NULL;
CREATE INDEX idx_messages_correlation
    ON messages(correlation_id, created_at_ms ASC);
CREATE INDEX idx_messages_task
    ON messages(task_id, created_at_ms ASC) WHERE task_id IS NOT NULL;

-- 9. workflows
CREATE TABLE workflows (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    active_version INTEGER NOT NULL DEFAULT 1,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_workflows_project ON workflows(project_id, enabled);

-- 10. workflow_versions
CREATE TABLE workflow_versions (
    workflow_id TEXT NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    trigger_spec_json TEXT NOT NULL,
    node_graph_json TEXT NOT NULL,
    error_policy_json TEXT NOT NULL DEFAULT '{}',
    retry_policy_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (workflow_id, version)
);

-- 11. workflow_executions
CREATE TABLE workflow_executions (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    workflow_id TEXT NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'running'
        CHECK (status IN ('queued','running','paused','waiting_for_approval','completed','failed','cancelled')),
    trigger_source TEXT NOT NULL,
    correlation_id TEXT NOT NULL,
    input_json TEXT NOT NULL DEFAULT '{}',
    output_json TEXT,
    error_json TEXT,
    started_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    FOREIGN KEY (workflow_id, version) REFERENCES workflow_versions(workflow_id, version) ON DELETE RESTRICT
);
CREATE INDEX idx_workflow_executions_status ON workflow_executions(project_id, status, started_at_ms DESC);

-- 12. workflow_node_executions
CREATE TABLE workflow_node_executions (
    execution_id TEXT NOT NULL REFERENCES workflow_executions(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    attempt INTEGER NOT NULL DEFAULT 1,
    node_kind TEXT NOT NULL,
    status TEXT NOT NULL
        CHECK (status IN ('pending','running','waiting','completed','failed','skipped','cancelled')),
    idempotency_key TEXT NOT NULL UNIQUE,
    input_json TEXT NOT NULL DEFAULT '{}',
    output_json TEXT,
    error_json TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    PRIMARY KEY (execution_id, node_id, attempt)
);
CREATE INDEX idx_workflow_node_exec_status ON workflow_node_executions(execution_id, status);

-- 13. tool_registry
CREATE TABLE tool_registry (
    tool_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL UNIQUE,
    category TEXT NOT NULL
        CHECK (category IN ('filesystem','terminal','computer','browser','git','communication','external')),
    description TEXT NOT NULL,
    input_schema_json TEXT NOT NULL,
    output_schema_json TEXT NOT NULL DEFAULT '{}',
    permission_requirement TEXT NOT NULL DEFAULT 'allow',
    is_idempotent INTEGER NOT NULL DEFAULT 0 CHECK (is_idempotent IN (0, 1)),
    timeout_ms INTEGER NOT NULL DEFAULT 30000 CHECK (timeout_ms > 0),
    retry_policy_json TEXT NOT NULL DEFAULT '{}',
    resource_limits_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_tool_registry_category ON tool_registry(category, enabled);

-- 14. execution_sessions (created before tool_executions & model_usage FKs)
CREATE TABLE execution_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
    task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
    worker_pid INTEGER NOT NULL,
    runtime_kind TEXT NOT NULL DEFAULT 'in_process',
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active','paused','completed','failed','expired','terminated')),
    lease_heartbeat_ms INTEGER NOT NULL,
    lease_expires_ms INTEGER NOT NULL,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER
);
CREATE INDEX idx_execution_sessions_lease ON execution_sessions(status, lease_expires_ms ASC);

-- 15. tool_executions
CREATE TABLE tool_executions (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    session_id TEXT REFERENCES execution_sessions(id) ON DELETE SET NULL,
    task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
    agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
    tool_id TEXT NOT NULL REFERENCES tool_registry(tool_id) ON DELETE RESTRICT,
    idempotency_key TEXT NOT NULL UNIQUE,
    status TEXT NOT NULL
        CHECK (status IN ('running','succeeded','failed','cancelled','ambiguous_crash')),
    is_idempotent INTEGER NOT NULL DEFAULT 0 CHECK (is_idempotent IN (0, 1)),
    side_effect_committed INTEGER NOT NULL DEFAULT 0 CHECK (side_effect_committed IN (0, 1)),
    args_redacted_json TEXT NOT NULL DEFAULT '{}',
    output_summary_json TEXT,
    error_text TEXT,
    duration_ms INTEGER,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
);
CREATE INDEX idx_tool_executions_task ON tool_executions(task_id, started_at_ms ASC);
CREATE INDEX idx_tool_executions_recovery ON tool_executions(status, is_idempotent, side_effect_committed);

-- 16. approvals
CREATE TABLE approvals (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    task_id TEXT REFERENCES tasks(id) ON DELETE CASCADE,
    workflow_execution_id TEXT REFERENCES workflow_executions(id) ON DELETE CASCADE,
    requesting_agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
    requested_action TEXT NOT NULL,
    action_category TEXT NOT NULL,
    target_resource TEXT NOT NULL,
    reason TEXT NOT NULL,
    potential_impact TEXT NOT NULL,
    choices_json TEXT NOT NULL DEFAULT '["approve_once","approve_for_task","deny","cancel_task"]',
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending','approve_once','approve_for_task','deny','cancel_task','expired')),
    resolved_by_user_id TEXT REFERENCES users(id) ON DELETE SET NULL,
    resolution_note TEXT,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER,
    resolved_at_ms INTEGER
);
CREATE INDEX idx_approvals_pending ON approvals(project_id, status, created_at_ms ASC);
CREATE INDEX idx_approvals_task_scope ON approvals(task_id, action_category, status);

-- 17. checkpoints
CREATE TABLE checkpoints (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    task_id TEXT REFERENCES tasks(id) ON DELETE CASCADE,
    workflow_execution_id TEXT REFERENCES workflow_executions(id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    git_head TEXT,
    git_branch TEXT,
    file_hashes_json TEXT NOT NULL DEFAULT '{}',
    state_snapshot_json TEXT NOT NULL DEFAULT '{}',
    artifact_dir TEXT,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_checkpoints_task ON checkpoints(task_id, created_at_ms DESC);
CREATE INDEX idx_checkpoints_workflow ON checkpoints(workflow_execution_id, created_at_ms DESC);

-- 18. memory_records
CREATE TABLE memory_records (
    id TEXT PRIMARY KEY NOT NULL,
    layer TEXT NOT NULL
        CHECK (layer IN ('user','project','agent','conversation','task','workflow')),
    namespace TEXT NOT NULL,
    project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
    user_id TEXT REFERENCES users(id) ON DELETE CASCADE,
    agent_id TEXT REFERENCES agents(id) ON DELETE CASCADE,
    conversation_id TEXT REFERENCES conversations(id) ON DELETE CASCADE,
    task_id TEXT REFERENCES tasks(id) ON DELETE CASCADE,
    workflow_id TEXT REFERENCES workflows(id) ON DELETE CASCADE,
    record_kind TEXT NOT NULL DEFAULT 'note'
        CHECK (record_kind IN ('note','summary','decision_log','fact','context_snapshot')),
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    tags_json TEXT NOT NULL DEFAULT '[]',
    acl_read_roles_json TEXT NOT NULL DEFAULT '["*"]',
    embedding_json TEXT,
    expires_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_memory_layer_ns ON memory_records(project_id, layer, namespace, updated_at_ms DESC);
CREATE INDEX idx_memory_expiry ON memory_records(expires_at_ms) WHERE expires_at_ms IS NOT NULL;

-- 19. schedules
CREATE TABLE schedules (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('workflow','task')),
    target_spec_json TEXT NOT NULL,
    schedule_kind TEXT NOT NULL
        CHECK (schedule_kind IN ('once','interval','cron','after_task','condition','file_change','app_event')),
    cron_or_spec TEXT NOT NULL,
    timezone TEXT NOT NULL DEFAULT 'UTC',
    concurrency_policy TEXT NOT NULL DEFAULT 'forbid'
        CHECK (concurrency_policy IN ('allow','forbid','replace')),
    missed_run_policy TEXT NOT NULL DEFAULT 'fire_once'
        CHECK (missed_run_policy IN ('skip','fire_once','catch_up')),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    next_fire_ms INTEGER,
    last_fire_ms INTEGER,
    last_status TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_schedules_due ON schedules(enabled, next_fire_ms ASC);

-- 20. event_logs (Audit trail + Transactional Outbox)
CREATE TABLE event_logs (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
    event_type TEXT NOT NULL,
    aggregate_kind TEXT NOT NULL,
    aggregate_id TEXT NOT NULL,
    correlation_id TEXT,
    causation_id TEXT,
    payload_json TEXT NOT NULL DEFAULT '{}',
    outbox_published INTEGER NOT NULL DEFAULT 0 CHECK (outbox_published IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    published_at_ms INTEGER
);
CREATE INDEX idx_event_logs_outbox ON event_logs(outbox_published, seq ASC) WHERE outbox_published = 0;
CREATE INDEX idx_event_logs_correlation ON event_logs(correlation_id, seq ASC) WHERE correlation_id IS NOT NULL;
CREATE INDEX idx_event_logs_type_time ON event_logs(event_type, created_at_ms DESC);

-- 21. model_usage
CREATE TABLE model_usage (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    session_id TEXT REFERENCES execution_sessions(id) ON DELETE SET NULL,
    task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
    agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL DEFAULT 0,
    completion_tokens INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    latency_ms INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL NOT NULL DEFAULT 0.0,
    succeeded INTEGER NOT NULL DEFAULT 1 CHECK (succeeded IN (0, 1)),
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_model_usage_task ON model_usage(task_id, created_at_ms ASC);
CREATE INDEX idx_model_usage_agent ON model_usage(agent_id, created_at_ms DESC);
"#;
