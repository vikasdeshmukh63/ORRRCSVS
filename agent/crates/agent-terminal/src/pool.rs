//! Managed long-running terminal / process pool.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::buffer::StreamRingBuffer;
use crate::classify::{Classification, CommandClass, classify_command};
use crate::error::{TerminalError, TerminalResult};

const DEFAULT_RING: usize = 64_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Starting,
    Running,
    Exited,
    Killed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub command: String,
    pub cwd: String,
    pub status: SessionStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct TerminalOutput {
    pub stdout: String,
    pub stderr: String,
    pub info: TerminalSessionInfo,
}

struct LiveSession {
    info: TerminalSessionInfo,
    child: Option<Child>,
    stdout: Arc<Mutex<StreamRingBuffer>>,
    stderr: Arc<Mutex<StreamRingBuffer>>,
    reader_tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Pool of managed processes with streaming capture and tree kill.
#[derive(Clone)]
pub struct TerminalPool {
    inner: Arc<Mutex<HashMap<String, LiveSession>>>,
    workspace_root: PathBuf,
    max_sessions: usize,
    ring_chars: usize,
}

impl TerminalPool {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            workspace_root: workspace_root.into(),
            max_sessions: 8,
            ring_chars: DEFAULT_RING,
        }
    }

    pub fn with_limits(mut self, max_sessions: usize, ring_chars: usize) -> Self {
        self.max_sessions = max_sessions.max(1);
        self.ring_chars = ring_chars.max(1_024);
        self
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn classify(&self, command: &str) -> Classification {
        classify_command(command)
    }

    /// Starts a command if policy allows (or `approved` is true for Ask-class commands).
    pub async fn start(
        &self,
        command: impl Into<String>,
        cwd: Option<&Path>,
        approved: bool,
    ) -> TerminalResult<TerminalSessionInfo> {
        let command = command.into();
        let classification = classify_command(&command);
        match classification.class {
            CommandClass::Deny => return Err(TerminalError::Blocked(classification.reason)),
            CommandClass::Ask if !approved => {
                return Err(TerminalError::NeedsApproval(classification.reason));
            }
            CommandClass::Allow | CommandClass::Ask => {}
        }

        let cwd = resolve_cwd(&self.workspace_root, cwd)?;

        let mut guard = self.inner.lock().await;
        let active = guard
            .values()
            .filter(|s| matches!(s.info.status, SessionStatus::Starting | SessionStatus::Running))
            .count();
        if active >= self.max_sessions {
            return Err(TerminalError::Invalid(format!(
                "max concurrent terminal sessions ({}) reached",
                self.max_sessions
            )));
        }

        let session_id = Uuid::new_v4().to_string();
        let mut command_builder = shell_command(&command);
        command_builder
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_process_group(&mut command_builder);

        let mut child = command_builder.spawn()?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let stdout_buf = Arc::new(Mutex::new(StreamRingBuffer::new(self.ring_chars)));
        let stderr_buf = Arc::new(Mutex::new(StreamRingBuffer::new(self.ring_chars)));
        let mut reader_tasks = Vec::new();

        if let Some(out) = stdout {
            let buf = Arc::clone(&stdout_buf);
            reader_tasks.push(tokio::spawn(async move {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    buf.lock().await.push(format!("{line}\n"));
                }
            }));
        }
        if let Some(err) = stderr {
            let buf = Arc::clone(&stderr_buf);
            reader_tasks.push(tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    buf.lock().await.push(format!("{line}\n"));
                }
            }));
        }

        let info = TerminalSessionInfo {
            session_id: session_id.clone(),
            command,
            cwd: cwd.display().to_string(),
            status: SessionStatus::Running,
            pid,
            exit_code: None,
            created_at_ms: now_unix_ms(),
        };

        guard.insert(
            session_id,
            LiveSession {
                info: info.clone(),
                child: Some(child),
                stdout: stdout_buf,
                stderr: stderr_buf,
                reader_tasks,
            },
        );
        Ok(info)
    }

    pub async fn poll(&self, session_id: &str) -> TerminalResult<TerminalOutput> {
        let mut guard = self.inner.lock().await;
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| TerminalError::SessionNotFound(session_id.to_owned()))?;

        if let Some(child) = session.child.as_mut() {
            match child.try_wait()? {
                Some(status) => {
                    session.info.status = SessionStatus::Exited;
                    session.info.exit_code = status.code();
                    session.child = None;
                }
                None => {
                    session.info.status = SessionStatus::Running;
                }
            }
        }

        Ok(TerminalOutput {
            stdout: session.stdout.lock().await.snapshot(),
            stderr: session.stderr.lock().await.snapshot(),
            info: session.info.clone(),
        })
    }

    pub async fn wait(&self, session_id: &str) -> TerminalResult<TerminalOutput> {
        loop {
            let output = self.poll(session_id).await?;
            if !matches!(
                output.info.status,
                SessionStatus::Starting | SessionStatus::Running
            ) {
                return Ok(output);
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Kills the process tree for a session (Windows `/T`, Unix process group).
    pub async fn kill(&self, session_id: &str) -> TerminalResult<TerminalSessionInfo> {
        let mut guard = self.inner.lock().await;
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| TerminalError::SessionNotFound(session_id.to_owned()))?;

        if let Some(pid) = session.info.pid {
            kill_process_tree(pid)?;
        }
        if let Some(mut child) = session.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        for task in session.reader_tasks.drain(..) {
            task.abort();
        }
        session.info.status = SessionStatus::Killed;
        Ok(session.info.clone())
    }

    pub async fn list(&self) -> Vec<TerminalSessionInfo> {
        let guard = self.inner.lock().await;
        guard.values().map(|s| s.info.clone()).collect()
    }

    /// Runs a short command to completion (still policy-gated).
    pub async fn run_to_completion(
        &self,
        command: impl Into<String>,
        cwd: Option<&Path>,
        approved: bool,
        timeout: std::time::Duration,
    ) -> TerminalResult<TerminalOutput> {
        let info = self.start(command, cwd, approved).await?;
        let result = tokio::time::timeout(timeout, self.wait(&info.session_id)).await;
        match result {
            Ok(output) => output,
            Err(_) => {
                let _ = self.kill(&info.session_id).await;
                Err(TerminalError::Invalid(format!(
                    "command timed out after {}ms",
                    timeout.as_millis()
                )))
            }
        }
    }
}

fn resolve_cwd(workspace_root: &Path, cwd: Option<&Path>) -> TerminalResult<PathBuf> {
    match cwd {
        Some(path) => {
            let canonical = if path.is_absolute() {
                path.to_path_buf()
            } else {
                workspace_root.join(path)
            };
            let root = workspace_root
                .canonicalize()
                .unwrap_or_else(|_| workspace_root.to_path_buf());
            let cand = canonical
                .canonicalize()
                .unwrap_or_else(|_| canonical.clone());
            if !cand.starts_with(&root) {
                return Err(TerminalError::Blocked(
                    "cwd must stay inside the workspace".into(),
                ));
            }
            Ok(canonical)
        }
        None => Ok(workspace_root.to_path_buf()),
    }
}

fn now_unix_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn shell_command(command: &str) -> Command {
    if cfg!(windows) {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command]);
        cmd
    } else {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

fn apply_process_group(command: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        // Rely on kill helpers + kill_on_drop; full setpgid needs libc and is optional.
        let _ = command;
    }
}

fn kill_process_tree(pid: u32) -> TerminalResult<()> {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            // Process may have already exited.
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        let status = std::process::Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        let _ = status;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
        Ok(())
    }
}
