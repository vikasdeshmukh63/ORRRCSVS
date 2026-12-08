# Agent OS Runtime Integration

Production facade crate [`agent-runtime`](../crates/agent-runtime) boots Phases 1–10 into a live process:

1. Open `AgentStorage` (WAL) for the workspace
2. Run `StartupRecoveryManager::run_startup_recovery`
3. Start EventBus outbox relay + lease maintenance
4. Register role agents and spawn `AgentInboxWorker`s with `AgentLoopInboxHandler`
5. Register verified tools (`terminal_*`, `browser_*`, `computer_*`) wrapped in `ToolIntentLog`
6. Bridge `agent-core::Approver` → durable `ApprovalService`
7. Mirror EventBus domain events into JSONL `TraceStore`

## Entry points

- **Tests:** `cargo test -p agent-runtime`
- **CLI:** `orca-agent --agent-os --mock "your goal"` (requires a prompt)
- **IDE:** set `ORR_AGENT_OS=1` (optional `ORR_AGENT_OS_MOCK=1`) before launching Orca; Agent chat routes through `AgentOsHost` instead of the plain AgentLoop path

## Idempotency and success rules

- Tool calls begin an intent row before side effects; succeeded intents replay recorded output and never re-execute
- Message acks happen only after `complete_task` verifies `TaskLifecycleStatus::Completed`
- `SubmitReport.succeeded` requires completed root + children **and** a verified summary from storage-backed results
- Browser/computer backends fail closed when sidecars are not configured (no fake success)

## Rollback

Unset `ORR_AGENT_OS` (IDE) or omit `--agent-os` (CLI) to keep the classic AgentLoop-only path.
