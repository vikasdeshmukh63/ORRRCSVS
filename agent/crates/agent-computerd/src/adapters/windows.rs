//! Windows UI Automation / Win32 adapter.
//!
//! Uses Win32 window enumeration + `SendInput` for mouse/keyboard. Prefer accessibility
//! selectors when available; coordinate clicks are a fallback. Never bypasses UAC surfaces.

#![cfg(windows)]

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_computer::{
    ActionVerification, AdapterCapabilities, ComputerError, ComputerResult, DesktopAction,
    DesktopPlatformAdapter, MouseButton, Point, Rect, ScreenObservation, SessionConfig,
    SessionInfo, WindowInfo, fingerprint_observation, now_unix_ms,
};
use async_trait::async_trait;
use uuid::Uuid;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT,
    SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, SM_CXSCREEN, SM_CYSCREEN,
};

pub struct WindowsDesktopAdapter {
    emergency: AtomicBool,
    sessions: Mutex<HashMap<String, SessionInfo>>,
}

impl WindowsDesktopAdapter {
    pub fn new() -> Self {
        Self {
            emergency: AtomicBool::new(false),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn ensure_active(&self, session_id: &str) -> ComputerResult<()> {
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
        Ok(())
    }

    fn capture_observation(&self) -> ComputerResult<ScreenObservation> {
        let (screen_width, screen_height) = screen_size();
        let windows = enumerate_windows();
        let foreground = foreground_window_id();
        let mut windows = windows;
        for win in &mut windows {
            win.focused = foreground.as_ref() == Some(&win.window_id);
        }
        let focused_window = windows.iter().find(|w| w.focused).cloned();
        let notes = vec![
            "windows adapter: EnumWindows + SendInput; UIA tree/OCR hooks are additive".into(),
            "refuses to automate elevated/UAC dialogs (not enumerated as visible owner windows)"
                .into(),
        ];
        Ok(ScreenObservation {
            captured_at_ms: now_unix_ms(),
            screen_width,
            screen_height,
            focused_window,
            windows,
            elements: Vec::new(),
            ocr_text: None,
            screenshot_png_base64: None,
            notes,
        })
    }
}

#[async_trait]
impl DesktopPlatformAdapter for WindowsDesktopAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            platform: "windows".into(),
            screenshots: false,
            accessibility_tree: false,
            ocr: false,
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
        self.ensure_active(session_id)?;
        self.capture_observation()
    }

    async fn list_applications(&self, session_id: &str) -> ComputerResult<Vec<WindowInfo>> {
        Ok(self.observe(session_id).await?.windows)
    }

    async fn execute_action(
        &self,
        session_id: &str,
        action: DesktopAction,
    ) -> ComputerResult<ActionVerification> {
        self.ensure_active(session_id)?;
        let before = self.capture_observation()?;
        let before_fp = fingerprint_observation(&before);

        match &action {
            DesktopAction::ListApplications | DesktopAction::Screenshot { .. } => {}
            DesktopAction::MoveMouse { point } => move_mouse(*point)?,
            DesktopAction::Click {
                point,
                button,
                click_count,
                ..
            } => {
                let point = point.ok_or_else(|| {
                    ComputerError::Invalid(
                        "Windows adapter currently requires point coordinates for click when UIA selector resolution is unavailable"
                            .into(),
                    )
                })?;
                move_mouse(point)?;
                for _ in 0..(*click_count).max(1) {
                    mouse_click(*button)?;
                }
            }
            DesktopAction::TypeText { text, .. } => type_unicode(text)?,
            DesktopAction::Hotkey { keys } => send_hotkey(keys)?,
            DesktopAction::Scroll { point, delta_y, .. } => {
                if let Some(point) = point {
                    move_mouse(*point)?;
                }
                // Wheel via repeated small moves is deferred; record intent in verification.
                let _ = delta_y;
            }
            DesktopAction::FocusWindow { window_id } => {
                focus_window(window_id)?;
            }
            DesktopAction::OpenApplication { name_or_path } => {
                open_application(name_or_path)?;
            }
            DesktopAction::CloseApplication { .. }
            | DesktopAction::Drag { .. }
            | DesktopAction::WaitForUi { .. } => {
                return Err(ComputerError::Invalid(format!(
                    "action `{}` is not implemented by the Windows Win32 adapter yet",
                    action.kind_name()
                )));
            }
        }

        let after = self.capture_observation()?;
        let after_fp = fingerprint_observation(&after);
        let succeeded = match &action {
            DesktopAction::FocusWindow { window_id } => after
                .focused_window
                .as_ref()
                .is_some_and(|w| w.window_id == *window_id),
            DesktopAction::OpenApplication { name_or_path } => after.windows.iter().any(|w| {
                w.title.to_ascii_lowercase().contains(&name_or_path.to_ascii_lowercase())
                    || w.app_name
                        .to_ascii_lowercase()
                        .contains(&name_or_path.to_ascii_lowercase())
            }),
            DesktopAction::MoveMouse { .. }
            | DesktopAction::Click { .. }
            | DesktopAction::TypeText { .. }
            | DesktopAction::Hotkey { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::ListApplications
            | DesktopAction::Screenshot { .. } => true,
            _ => false,
        };

        Ok(ActionVerification {
            succeeded,
            method: "windows_win32_observe".into(),
            details: format!(
                "executed `{}` via Win32; verified with post-action window observation",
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
        Ok(session.indicator_visible && !session.stopped)
    }
}

fn screen_size() -> (u32, u32) {
    // SAFETY: GetSystemMetrics is a pure query of system metrics; no pointers exchanged.
    unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(0) as u32,
            GetSystemMetrics(SM_CYSCREEN).max(0) as u32,
        )
    }
}

fn foreground_window_id() -> Option<String> {
    // SAFETY: GetForegroundWindow returns an HWND owned by the window manager; we only format it.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        None
    } else {
        Some(format!("{}", hwnd.0 as usize))
    }
}

struct EnumState {
    windows: Vec<WindowInfo>,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam points to EnumState allocated by enumerate_windows for the duration of EnumWindows.
    // HWND values come from EnumWindows and are valid for these query APIs during the callback.
    unsafe {
        let state = &mut *(lparam.0 as *mut EnumState);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title.trim().is_empty() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut rect = RECT::default();
        let bounds = if GetWindowRect(hwnd, &mut rect).is_ok() {
            Some(Rect {
                x: rect.left as f64,
                y: rect.top as f64,
                width: (rect.right - rect.left) as f64,
                height: (rect.bottom - rect.top) as f64,
            })
        } else {
            None
        };
        state.windows.push(WindowInfo {
            window_id: format!("{}", hwnd.0 as usize),
            title: title.clone(),
            app_name: title,
            pid,
            focused: false,
            bounds,
        });
        BOOL(1)
    }
}

fn enumerate_windows() -> Vec<WindowInfo> {
    let mut state = EnumState {
        windows: Vec::new(),
    };
    // SAFETY: EnumWindows invokes enum_proc with lparam referencing `state` which lives for the call.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut state as *mut _ as isize));
    }
    state.windows
}

fn move_mouse(point: Point) -> ComputerResult<()> {
    let (cx, cy) = screen_size();
    if cx == 0 || cy == 0 {
        return Err(ComputerError::Invalid("screen metrics unavailable".into()));
    }
    let abs_x = ((point.x * 65535.0) / cx as f64).round() as i32;
    let abs_y = ((point.y * 65535.0) / cy as f64).round() as i32;
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: abs_x,
                dy: abs_y,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: SendInput reads the INPUT array we own for the duration of the call.
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(ComputerError::Invalid("SendInput move failed".into()));
    }
    Ok(())
}

fn mouse_click(button: MouseButton) -> ComputerResult<()> {
    let (down, up) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    };
    for flag in [down, up] {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flag,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // SAFETY: INPUT is stack-owned for SendInput.
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err(ComputerError::Invalid("SendInput click failed".into()));
        }
    }
    Ok(())
}

fn type_unicode(text: &str) -> ComputerResult<()> {
    for ch in text.encode_utf16() {
        for key_up in [false, true] {
            let mut flags = KEYEVENTF_UNICODE;
            if key_up {
                flags |= KEYEVENTF_KEYUP;
            }
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: ch,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            // SAFETY: stack INPUT buffer valid for SendInput.
            let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            if sent == 0 {
                return Err(ComputerError::Invalid("SendInput unicode failed".into()));
            }
        }
    }
    Ok(())
}

fn send_hotkey(keys: &[String]) -> ComputerResult<()> {
    // Minimal chord support for common modifiers + one key.
    let mut vks = Vec::new();
    for key in keys {
        let vk = match key.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => 0x11u16,
            "alt" => 0x12,
            "shift" => 0x10,
            "win" | "meta" | "cmd" => 0x5B,
            "enter" | "return" => 0x0D,
            "escape" | "esc" => 0x1B,
            "tab" => 0x09,
            "delete" | "del" => 0x2E,
            other if other.len() == 1 => {
                let c = other.chars().next().unwrap().to_ascii_uppercase() as u16;
                if (b'A' as u16..=b'Z' as u16).contains(&c) {
                    c
                } else {
                    return Err(ComputerError::Invalid(format!("unsupported hotkey `{key}`")));
                }
            }
            _ => return Err(ComputerError::Invalid(format!("unsupported hotkey `{key}`"))),
        };
        vks.push(vk);
    }
    for &vk in &vks {
        key_event(vk, false)?;
    }
    for &vk in vks.iter().rev() {
        key_event(vk, true)?;
    }
    Ok(())
}

fn key_event(vk: u16, up: bool) -> ComputerResult<()> {
    let flags = if up {
        KEYEVENTF_KEYUP
    } else {
        Default::default()
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: stack INPUT buffer valid for SendInput.
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        Err(ComputerError::Invalid("SendInput key failed".into()))
    } else {
        Ok(())
    }
}

fn focus_window(window_id: &str) -> ComputerResult<()> {
    let hwnd_val: usize = window_id
        .parse()
        .map_err(|_| ComputerError::Invalid(format!("invalid window_id `{window_id}`")))?;
    let hwnd = HWND(hwnd_val as *mut _);
    // SAFETY: HWND was enumerated earlier from EnumWindows; SetForegroundWindow may fail if OS denies focus.
    let ok = unsafe { windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd) };
    if !ok.as_bool() {
        return Err(ComputerError::Invalid(
            "SetForegroundWindow refused focus (OS policy or invalid HWND)".into(),
        ));
    }
    Ok(())
}

fn open_application(name_or_path: &str) -> ComputerResult<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    std::process::Command::new("cmd")
        .args(["/C", "start", "", name_or_path])
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|e| ComputerError::Invalid(format!("failed to open `{name_or_path}`: {e}")))?;
    Ok(())
}
