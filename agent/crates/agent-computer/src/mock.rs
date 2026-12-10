//! Deterministic in-process desktop adapter for tests and headless CI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use uuid::Uuid;

use crate::adapter::{AdapterCapabilities, DesktopPlatformAdapter};
use crate::error::{ComputerError, ComputerResult};
use crate::protocol::{
    ActionVerification, DesktopAction, Point, Rect, ScreenObservation, SessionConfig, SessionInfo,
    UiElement, WindowInfo, fingerprint_observation, now_unix_ms,
};

#[derive(Debug)]
struct MockSession {
    info: SessionInfo,
    mouse: Point,
    typed: String,
    closed_windows: Vec<String>,
}

/// Scriptable desktop world used by Phase 5 integration tests.
pub struct MockDesktopAdapter {
    emergency: AtomicBool,
    sessions: Mutex<HashMap<String, MockSession>>,
    windows: Mutex<Vec<WindowInfo>>,
    elements: Mutex<Vec<UiElement>>,
    fail_next_verify: AtomicBool,
}

impl Default for MockDesktopAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl MockDesktopAdapter {
    pub fn new() -> Self {
        Self {
            emergency: AtomicBool::new(false),
            sessions: Mutex::new(HashMap::new()),
            windows: Mutex::new(vec![
                WindowInfo {
                    window_id: "win-notepad".into(),
                    title: "Untitled - Notepad".into(),
                    app_name: "Notepad".into(),
                    pid: 4242,
                    focused: true,
                    bounds: Some(Rect {
                        x: 100.0,
                        y: 100.0,
                        width: 800.0,
                        height: 600.0,
                    }),
                },
                WindowInfo {
                    window_id: "win-explorer".into(),
                    title: "File Explorer".into(),
                    app_name: "Explorer".into(),
                    pid: 1000,
                    focused: false,
                    bounds: Some(Rect {
                        x: 0.0,
                        y: 0.0,
                        width: 400.0,
                        height: 300.0,
                    }),
                },
            ]),
            elements: Mutex::new(vec![UiElement {
                name: "File".into(),
                automation_id: Some("MenuFile".into()),
                control_type: Some("MenuItem".into()),
                value: None,
                bounds: Some(Rect {
                    x: 110.0,
                    y: 110.0,
                    width: 40.0,
                    height: 20.0,
                }),
            }]),
            fail_next_verify: AtomicBool::new(false),
        }
    }

    pub fn fail_next_verification(&self) {
        self.fail_next_verify.store(true, Ordering::SeqCst);
    }

    fn observe_locked(&self, session_id: &str) -> ComputerResult<ScreenObservation> {
        let sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get(session_id)
            .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
        if session.info.stopped || self.emergency.load(Ordering::SeqCst) {
            return Err(ComputerError::EmergencyStopped);
        }
        let windows = self.windows.lock().expect("windows").clone();
        let elements = self.elements.lock().expect("elements").clone();
        let focused = windows.iter().find(|w| w.focused).cloned();
        Ok(ScreenObservation {
            captured_at_ms: now_unix_ms(),
            screen_width: 1920,
            screen_height: 1080,
            focused_window: focused,
            windows,
            elements,
            ocr_text: Some("Untitled - Notepad".into()),
            screenshot_png_base64: None,
            notes: vec![format!("mock mouse at ({}, {})", session.mouse.x, session.mouse.y)],
        })
    }
}

#[async_trait]
impl DesktopPlatformAdapter for MockDesktopAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            platform: "mock".into(),
            screenshots: true,
            accessibility_tree: true,
            ocr: true,
            mouse: true,
            keyboard: true,
            window_management: true,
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
        self.sessions.lock().expect("sessions").insert(
            info.session_id.clone(),
            MockSession {
                info: info.clone(),
                mouse: Point { x: 0.0, y: 0.0 },
                typed: String::new(),
                closed_windows: Vec::new(),
            },
        );
        Ok(info)
    }

    async fn stop_session(&self, session_id: &str) -> ComputerResult<()> {
        let mut sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
        session.info.stopped = true;
        Ok(())
    }

    async fn emergency_stop(&self) -> ComputerResult<()> {
        self.emergency.store(true, Ordering::SeqCst);
        let mut sessions = self.sessions.lock().expect("sessions");
        for session in sessions.values_mut() {
            session.info.stopped = true;
        }
        Ok(())
    }

    async fn is_emergency_stopped(&self) -> bool {
        self.emergency.load(Ordering::SeqCst)
    }

    async fn observe(&self, session_id: &str) -> ComputerResult<ScreenObservation> {
        self.observe_locked(session_id)
    }

    async fn list_applications(&self, session_id: &str) -> ComputerResult<Vec<WindowInfo>> {
        Ok(self.observe_locked(session_id)?.windows)
    }

    async fn execute_action(
        &self,
        session_id: &str,
        action: DesktopAction,
    ) -> ComputerResult<ActionVerification> {
        if self.emergency.load(Ordering::SeqCst) {
            return Err(ComputerError::EmergencyStopped);
        }
        let before = self.observe_locked(session_id)?;
        let before_fp = fingerprint_observation(&before);

        {
            let mut sessions = self.sessions.lock().expect("sessions");
            let session = sessions
                .get_mut(session_id)
                .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
            if session.info.stopped {
                return Err(ComputerError::EmergencyStopped);
            }
            match &action {
                DesktopAction::MoveMouse { point } => {
                    session.mouse = *point;
                }
                DesktopAction::Click {
                    selector,
                    point,
                    ..
                } => {
                    if let Some(point) = point {
                        session.mouse = *point;
                    } else if let Some(sel) = selector {
                        if let Some(el) = self
                            .elements
                            .lock()
                            .expect("elements")
                            .iter()
                            .find(|e| {
                                sel.name
                                    .as_ref()
                                    .map(|n| n == &e.name)
                                    .unwrap_or(false)
                                    || sel
                                        .automation_id
                                        .as_ref()
                                        .zip(e.automation_id.as_ref())
                                        .is_some_and(|(a, b)| a == b)
                            })
                        {
                            if let Some(bounds) = el.bounds {
                                session.mouse = Point {
                                    x: bounds.x + bounds.width / 2.0,
                                    y: bounds.y + bounds.height / 2.0,
                                };
                            }
                        }
                    }
                }
                DesktopAction::TypeText { text, .. } => {
                    session.typed.push_str(text);
                }
                DesktopAction::FocusWindow { window_id } => {
                    let mut windows = self.windows.lock().expect("windows");
                    for win in windows.iter_mut() {
                        win.focused = win.window_id == *window_id;
                    }
                }
                DesktopAction::CloseApplication { window_id } => {
                    session.closed_windows.push(window_id.clone());
                    let mut windows = self.windows.lock().expect("windows");
                    windows.retain(|w| w.window_id != *window_id);
                    if let Some(first) = windows.first_mut() {
                        first.focused = true;
                    }
                }
                DesktopAction::OpenApplication { name_or_path } => {
                    let mut windows = self.windows.lock().expect("windows");
                    for win in windows.iter_mut() {
                        win.focused = false;
                    }
                    windows.push(WindowInfo {
                        window_id: format!("win-{}", name_or_path.to_ascii_lowercase()),
                        title: name_or_path.clone(),
                        app_name: name_or_path.clone(),
                        pid: 9000,
                        focused: true,
                        bounds: Some(Rect {
                            x: 200.0,
                            y: 200.0,
                            width: 640.0,
                            height: 480.0,
                        }),
                    });
                }
                DesktopAction::ListApplications | DesktopAction::Screenshot { .. } => {}
                DesktopAction::Scroll { point, .. } => {
                    if let Some(point) = point {
                        session.mouse = *point;
                    }
                }
                DesktopAction::Hotkey { .. } | DesktopAction::Drag { .. } | DesktopAction::WaitForUi { .. } => {}
            }
        }

        let after = self.observe_locked(session_id)?;
        let after_fp = fingerprint_observation(&after);
        if self.fail_next_verify.swap(false, Ordering::SeqCst) {
            return Ok(ActionVerification {
                succeeded: false,
                method: "mock_forced_failure".into(),
                details: "injected verification failure".into(),
                before_fingerprint: Some(before_fp),
                after_fingerprint: Some(after_fp),
            });
        }

        let succeeded = match &action {
            DesktopAction::Click { .. } | DesktopAction::MoveMouse { .. } => true,
            DesktopAction::TypeText { text, .. } => {
                let sessions = self.sessions.lock().expect("sessions");
                sessions
                    .get(session_id)
                    .map(|s| s.typed.contains(text))
                    .unwrap_or(false)
            }
            DesktopAction::FocusWindow { window_id } => after
                .focused_window
                .as_ref()
                .is_some_and(|w| w.window_id == *window_id),
            DesktopAction::CloseApplication { window_id } => {
                after.windows.iter().all(|w| w.window_id != *window_id)
            }
            DesktopAction::OpenApplication { name_or_path } => after
                .windows
                .iter()
                .any(|w| w.app_name.eq_ignore_ascii_case(name_or_path)),
            _ => true,
        };

        Ok(ActionVerification {
            succeeded,
            method: "observe_diff".into(),
            details: format!(
                "action `{}` verified via post-condition observation",
                action.kind_name()
            ),
            before_fingerprint: Some(before_fp),
            after_fingerprint: Some(after_fp),
        })
    }

    async fn indicator_visible(&self, session_id: &str) -> ComputerResult<bool> {
        let sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get(session_id)
            .ok_or_else(|| ComputerError::SessionNotFound(session_id.to_owned()))?;
        Ok(session.info.indicator_visible && !session.info.stopped)
    }
}
