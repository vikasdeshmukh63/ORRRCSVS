//! Linux AT-SPI / X11 / Wayland adapter scaffold.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_computer::{
    ActionVerification, AdapterCapabilities, ComputerError, ComputerResult, DesktopAction,
    DesktopPlatformAdapter, ScreenObservation, SessionConfig, SessionInfo, WindowInfo, now_unix_ms,
};
use async_trait::async_trait;
use uuid::Uuid;

pub struct LinuxDesktopAdapter {
    emergency: AtomicBool,
    sessions: Mutex<HashMap<String, SessionInfo>>,
}

impl LinuxDesktopAdapter {
    pub fn new() -> Self {
        Self {
            emergency: AtomicBool::new(false),
            sessions: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl DesktopPlatformAdapter for LinuxDesktopAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            platform: "linux".into(),
            screenshots: false,
            accessibility_tree: false,
            ocr: false,
            mouse: false,
            keyboard: false,
            window_management: false,
        }
    }

    async fn start_session(&self, config: SessionConfig) -> ComputerResult<SessionInfo> {
        if self.emergency.load(Ordering::SeqCst) {
            return Err(ComputerError::EmergencyStopped);
        }
        let info = SessionInfo {
            session_id: Uuid::new_v4().to_string(),
            mode: config.mode,
            indicator_visible: config.show_indicator,
            stopped: false,
            created_at_ms: now_unix_ms(),
        };
        self.sessions
            .lock()
            .expect("sessions")
            .insert(info.session_id.clone(), info.clone());
        Ok(info)
    }

    async fn stop_session(&self, session_id: &str) -> ComputerResult<()> {
        let mut sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
        session.stopped = true;
        Ok(())
    }

    async fn emergency_stop(&self) -> ComputerResult<()> {
        self.emergency.store(true, Ordering::SeqCst);
        for session in self.sessions.lock().expect("sessions").values_mut() {
            session.stopped = true;
        }
        Ok(())
    }

    async fn is_emergency_stopped(&self) -> bool {
        self.emergency.load(Ordering::SeqCst)
    }

    async fn observe(&self, session_id: &str) -> ComputerResult<ScreenObservation> {
        if self.emergency.load(Ordering::SeqCst) {
            return Err(ComputerError::EmergencyStopped);
        }
        let sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get(session_id)
            .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
        if session.stopped {
            return Err(ComputerError::EmergencyStopped);
        }
        Ok(ScreenObservation {
            captured_at_ms: now_unix_ms(),
            screen_width: 0,
            screen_height: 0,
            focused_window: None,
            windows: Vec::new(),
            elements: Vec::new(),
            ocr_text: None,
            screenshot_png_base64: None,
            notes: vec![
                "Linux AT-SPI adapter scaffold: wire AT-SPI + X11/Wayland input backends to unlock control".into(),
            ],
        })
    }

    async fn list_applications(&self, session_id: &str) -> ComputerResult<Vec<WindowInfo>> {
        Ok(self.observe(session_id).await?.windows)
    }

    async fn execute_action(
        &self,
        session_id: &str,
        action: DesktopAction,
    ) -> ComputerResult<ActionVerification> {
        let _ = self.observe(session_id).await?;
        if action.is_mutating() {
            return Err(ComputerError::Invalid(
                "Linux mutating desktop actions are not enabled in this scaffold build".into(),
            ));
        }
        Ok(ActionVerification {
            succeeded: true,
            method: "linux_scaffold_observe".into(),
            details: "observe-only path".into(),
            before_fingerprint: None,
            after_fingerprint: None,
        })
    }

    async fn indicator_visible(&self, session_id: &str) -> ComputerResult<bool> {
        let sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get(session_id)
            .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
        Ok(session.indicator_visible && !session.stopped)
    }
}
