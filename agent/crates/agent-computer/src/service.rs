//! Computer Use service: Observe → Authorize → Act → Verify, with emergency stop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use uuid::Uuid;

use crate::adapter::DesktopPlatformAdapter;
use crate::error::{ComputerError, ComputerResult};
use crate::protocol::{
    ActionLogEntry, DesktopAction, ScreenObservation, SessionConfig, SessionInfo,
    now_unix_ms,
};
use crate::safety::{AuthorizationDecision, authorize_action};

/// Process-wide kill switch shared with UI / orchestrator.
#[derive(Clone, Default)]
pub struct EmergencyStopHandle {
    stopped: Arc<AtomicBool>,
}

impl EmergencyStopHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn reset_for_tests(&self) {
        self.stopped.store(false, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

/// Result of one Observe-Authorize-Act-Verify cycle.
#[derive(Clone, Debug, PartialEq)]
pub struct StepReport {
    pub observation_before: ScreenObservation,
    pub observation_after: Option<ScreenObservation>,
    pub authorized: bool,
    pub executed: bool,
    pub log: ActionLogEntry,
}

/// High-level Computer Use runtime consumed by agents (never talks to OS FFI directly).
pub struct ComputerUseService {
    adapter: Arc<dyn DesktopPlatformAdapter>,
    stop: EmergencyStopHandle,
    logs: std::sync::Mutex<Vec<ActionLogEntry>>,
}

impl ComputerUseService {
    pub fn new(adapter: Arc<dyn DesktopPlatformAdapter>, stop: EmergencyStopHandle) -> Self {
        Self {
            adapter,
            stop,
            logs: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn emergency_stop_handle(&self) -> EmergencyStopHandle {
        self.stop.clone()
    }

    pub async fn start_session(&self, config: SessionConfig) -> ComputerResult<SessionInfo> {
        self.ensure_not_stopped().await?;
        let info = self.adapter.start_session(config).await?;
        if !info.indicator_visible {
            return Err(ComputerError::Invalid(
                "automation indicator must be visible for authorized sessions".into(),
            ));
        }
        Ok(info)
    }

    pub async fn stop_session(&self, session_id: &str) -> ComputerResult<()> {
        self.adapter.stop_session(session_id).await
    }

    pub async fn emergency_stop(&self) -> ComputerResult<()> {
        self.stop.trigger();
        self.adapter.emergency_stop().await
    }

    pub async fn observe(&self, session_id: &str) -> ComputerResult<ScreenObservation> {
        self.ensure_not_stopped().await?;
        self.adapter.observe(session_id).await
    }

    pub fn action_log(&self) -> Vec<ActionLogEntry> {
        self.logs.lock().expect("logs").clone()
    }

    /// Full Observe → Authorize → Act → Verify loop for a single action.
    pub async fn run_step(
        &self,
        session_id: &str,
        config: &SessionConfig,
        action: DesktopAction,
        authorization_token: Option<&str>,
        irreversible_confirmed: bool,
    ) -> ComputerResult<StepReport> {
        self.ensure_not_stopped().await?;

        // 1–5. Inspect / observe current screen before mutating anything.
        let observation_before = self.adapter.observe(session_id).await?;

        // 6–7. Authorize under the active safety policy.
        let decision = authorize_action(
            config,
            &action,
            authorization_token,
            irreversible_confirmed,
        )?;

        let mut log = ActionLogEntry {
            entry_id: Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            action: action.clone(),
            authorized: false,
            executed: false,
            verification: None,
            error: None,
            created_at_ms: now_unix_ms(),
        };

        match decision {
            AuthorizationDecision::Deny { reason } => {
                log.error = Some(reason.clone());
                self.push_log(log.clone());
                return Err(ComputerError::SafetyRejected {
                    mode: config.mode.as_str().to_owned(),
                    action: action.kind_name().to_owned(),
                    reason,
                });
            }
            AuthorizationDecision::NeedsHumanToken { reason } => {
                log.error = Some(reason.clone());
                self.push_log(log.clone());
                return Err(ComputerError::NotAuthorized(reason));
            }
            AuthorizationDecision::NeedsIrreversibleConfirmation { reason } => {
                log.error = Some(reason.clone());
                self.push_log(log.clone());
                return Err(ComputerError::NeedsConfirmation(reason));
            }
            AuthorizationDecision::Allow => {
                log.authorized = true;
            }
        }

        // Non-mutating actions still go through the adapter (screenshot / list / wait).
        if !action.is_mutating() {
            let verification = self.adapter.execute_action(session_id, action.clone()).await?;
            log.executed = true;
            log.verification = Some(verification.clone());
            self.push_log(log.clone());
            let observation_after = self.adapter.observe(session_id).await.ok();
            return Ok(StepReport {
                observation_before,
                observation_after,
                authorized: true,
                executed: true,
                log,
            });
        }

        // 8. Execute
        self.ensure_not_stopped().await?;
        let verification = match self.adapter.execute_action(session_id, action.clone()).await {
            Ok(v) => v,
            Err(err) => {
                log.error = Some(err.to_string());
                self.push_log(log.clone());
                return Err(err);
            }
        };
        log.executed = true;
        log.verification = Some(verification.clone());

        // 9–11. Observe result and verify — never trust click success alone.
        let observation_after = self.adapter.observe(session_id).await?;
        if !verification.succeeded {
            log.error = Some(verification.details.clone());
            self.push_log(log.clone());
            return Err(ComputerError::VerificationFailed(verification.details));
        }

        self.push_log(log.clone());
        Ok(StepReport {
            observation_before,
            observation_after: Some(observation_after),
            authorized: true,
            executed: true,
            log,
        })
    }

    /// Runs an objective loop over a provided action plan until exhausted, cancelled, or stopped.
    pub async fn run_plan(
        &self,
        session_id: &str,
        config: &SessionConfig,
        actions: Vec<(DesktopAction, Option<String>, bool)>,
    ) -> ComputerResult<Vec<StepReport>> {
        let mut reports = Vec::new();
        for (action, token, irreversible_confirmed) in actions {
            if self.stop.is_stopped() || self.adapter.is_emergency_stopped().await {
                return Err(ComputerError::EmergencyStopped);
            }
            let report = self
                .run_step(
                    session_id,
                    config,
                    action,
                    token.as_deref(),
                    irreversible_confirmed,
                )
                .await?;
            reports.push(report);
        }
        Ok(reports)
    }

    async fn ensure_not_stopped(&self) -> ComputerResult<()> {
        if self.stop.is_stopped() || self.adapter.is_emergency_stopped().await {
            Err(ComputerError::EmergencyStopped)
        } else {
            Ok(())
        }
    }

    fn push_log(&self, entry: ActionLogEntry) {
        self.logs.lock().expect("logs").push(entry);
    }
}
