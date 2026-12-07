//! node-pty's Windows `spawn` (conpty.cc `PtyStartProcess` and `PtyConnect`): the shell runs attached to a fresh
//! pseudoconsole; its output is read on a thread and its exit is waited for on another.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::channel::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::{PtyEvent, args_to_command_line};

pub struct Pty {
    console: HPCON,
    input: File,
    process: Arc<OwnedHandle>,
    executable: String,
    cwd: String,
    pub pid: i32,
}

impl Pty {
    pub fn spawn(executable: &Path, args: &[String], cwd: &Path, env: &HashMap<String, String>, cols: u16, rows: u16, events: UnboundedSender<PtyEvent>) -> io::Result<Pty> {
        // Console reads input / writes output: those ends stay inheritable; our write/read ends do not.
        let (console_input, input) = pipe(true, false)?;
        let (output, console_output) = pipe(false, true)?;
        let mut console: HPCON = 0;
        // SAFETY: both pipe ends are open; the console duplicates them, so ours close at the end of this function.
        check_hresult(unsafe { CreatePseudoConsole(size(cols, rows), console_input.as_raw_handle(), console_output.as_raw_handle(), 0, &mut console) })?;
        let started = start_process(console, executable, args, cwd, env);
        let (process, pid) = match started {
            Ok(started) => started,
            Err(error) => {
                // SAFETY: the console CreatePseudoConsole returned, closed once.
                unsafe { ClosePseudoConsole(console) };
                return Err(error);
            }
        };
        let process = Arc::new(process);
        let mut reader = output;
        let data_events = events.clone();
        std::thread::Builder::new().name("pty-read".into()).spawn(move || {
            let mut buffer = vec![0; 64 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if data_events.unbounded_send(PtyEvent::Data(buffer[..read].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        })?;
        let waited = process.clone();
        std::thread::Builder::new().name("pty-wait".into()).spawn(move || {
            let mut code = 0;
            // SAFETY: the process handle stays open while `waited` holds it.
            let exited = unsafe { WaitForSingleObject(waited.as_raw_handle(), INFINITE) == 0 && GetExitCodeProcess(waited.as_raw_handle(), &mut code) != 0 };
            // windowsPtyAgent.ts flushes the output for FLUSH_DATA_INTERVAL (1 s) after the shell exited.
            std::thread::sleep(std::time::Duration::from_secs(1));
            let _ = events.unbounded_send(PtyEvent::Exit(exited.then_some(code as i32)));
        })?;
        let executable = executable.to_string_lossy().into_owned();
        Ok(Pty { console, input, process, executable, cwd: cwd.to_string_lossy().into_owned(), pid: pid as i32 })
    }

    pub fn write(&mut self, data: &[u8]) {
        // A write after the console closed fails; node-pty drops it the same way.
        let _ = self.input.write_all(data);
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        // SAFETY: the console stays open until drop.
        unsafe { ResizePseudoConsole(self.console, size(cols, rows)) };
    }

    /// windowsTerminal.ts `kill(signal)` throws "Signals not supported on windows."; without a signal it ends the shell.
    /// The port has no signal-less kill entry: any signal request ends the shell process (Drop closes the console).
    pub fn kill(&self, _signal: i32) {
        // SAFETY: the process handle stays open for this Pty.
        unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
    }

    /// childProcessMonitor.ts `hasChildProcesses`: a process whose parent is the shell.
    pub fn has_child_processes(&self) -> bool {
        crate::ps::child_pids(self.pid as u32).is_some_and(|children| !children.is_empty())
    }

    /// windowsTerminal.ts `process`: the name of the file the terminal started.
    pub fn foreground_process(&self) -> Option<String> {
        Some(self.executable.clone())
    }

    /// terminalProcess.ts `getCwd` on Windows: the initial cwd, as no API reads another process's.
    pub fn cwd(&self) -> Option<String> {
        Some(self.cwd.clone())
    }
}

impl Drop for Pty {
    /// windowsPtyAgent.ts `kill`: the console closes, which ends the processes attached to it, then the shell ends.
    fn drop(&mut self) {
        // SAFETY: the process handle is open.
        unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
        let console = self.console;
        // Before Windows 11 24H2 ClosePseudoConsole waits until its output is read; node-pty closes it off the main thread too.
        // SAFETY: the console is closed only here.
        std::thread::spawn(move || unsafe { ClosePseudoConsole(console) });
    }
}

fn size(cols: u16, rows: u16) -> COORD {
    COORD { X: cols as i16, Y: rows as i16 }
}

/// A read end and a write end. CreatePseudoConsole needs inheritable pipe ends (MSDN sample); the ends this
/// process keeps clear `HANDLE_FLAG_INHERIT` so CreateProcess does not leak them into the shell.
fn pipe(inherit_read: bool, inherit_write: bool) -> io::Result<(File, File)> {
    let mut security = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: std::ptr::null_mut(), bInheritHandle: 1 };
    let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: both out pointers are valid; on success each handle is owned once.
    if unsafe { CreatePipe(&mut read, &mut write, &mut security, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    for (handle, inherit) in [(read, inherit_read), (write, inherit_write)] {
        if !inherit {
            // SAFETY: `handle` is an open pipe end from CreatePipe.
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
                let error = io::Error::last_os_error();
                // SAFETY: abandon both ends on failure.
                unsafe {
                    drop(File::from_raw_handle(read));
                    drop(File::from_raw_handle(write));
                }
                return Err(error);
            }
        }
    }
    // SAFETY: fresh handles CreatePipe returned.
    Ok(unsafe { (File::from_raw_handle(read), File::from_raw_handle(write)) })
}

fn check_hresult(result: i32) -> io::Result<()> {
    match result {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// conpty.cc `PtyConnect`: CreateProcessW with the console in the startup attributes, the environment as a sorted
/// UTF-16 block (libuv's `make_program_env`).
fn start_process(console: HPCON, executable: &Path, args: &[String], cwd: &Path, env: &HashMap<String, String>) -> io::Result<(OwnedHandle, u32)> {
    let mut command_line = wide(OsStr::new(&args_to_command_line(&executable.to_string_lossy(), args)));
    let cwd = wide(cwd.as_os_str());
    let mut variables: Vec<_> = env.iter().collect();
    variables.sort_by_key(|(name, _)| name.to_uppercase());
    let mut block: Vec<u16> = Vec::new();
    for (name, value) in variables {
        block.extend(OsStr::new(&format!("{name}={value}")).encode_wide());
        block.push(0);
    }
    // An empty block is two NULs.
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);

    let mut list_size = 0;
    // SAFETY: the size query with a null list, as documented.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut list_size) };
    let mut list = vec![0u8; list_size];
    // SAFETY: STARTUPINFOEXW is integers and pointers, valid when zeroed.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    // portable-pty / wezterm: clear inherited stdio so the shell attaches to the pseudoconsole, not the parent.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = list.as_mut_ptr().cast();
    // SAFETY: `list` has the size the query gave and outlives the attribute list, deleted below.
    if unsafe { InitializeProcThreadAttributeList(startup.lpAttributeList, 1, 0, &mut list_size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: lpValue is the HPCON handle value (portable-pty / MSDN sample), sized as HPCON.
    let updated = unsafe {
        UpdateProcThreadAttribute(startup.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize, console as *const _, std::mem::size_of::<HPCON>(), std::ptr::null_mut(), std::ptr::null())
    };
    // SAFETY: PROCESS_INFORMATION is handles and integers, valid when zeroed.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is valid for the call; the command line buffer is mutable as CreateProcessW requires.
    let created = updated != 0
        && unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                block.as_ptr().cast(),
                cwd.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        } != 0;
    let error = io::Error::last_os_error();
    // SAFETY: initialized above.
    unsafe { DeleteProcThreadAttributeList(startup.lpAttributeList) };
    if !created {
        return Err(error);
    }
    // SAFETY: fresh handles CreateProcessW returned; the thread handle is not needed.
    unsafe {
        drop(OwnedHandle::from_raw_handle(info.hThread));
        Ok((OwnedHandle::from_raw_handle(info.hProcess), info.dwProcessId))
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::mpsc::unbounded;
    use std::time::{Duration, Instant};

    fn collect_until(receiver: &mut futures::channel::mpsc::UnboundedReceiver<PtyEvent>, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut output = String::new();
        while Instant::now() < deadline {
            match receiver.try_next() {
                Ok(Some(PtyEvent::Data(bytes))) => output.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(Some(PtyEvent::Exit(_))) => break,
                Ok(None) => break,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
            if output.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()) {
                break;
            }
        }
        output
    }

    #[test]
    fn conpty_runs_cmd_echo() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let comspec = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("ComSpec")).map(|(_, v)| v.clone()).unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into());
        let cwd = std::env::temp_dir();
        let (sender, mut receiver) = unbounded();
        let pty = Pty::spawn(Path::new(&comspec), &["/d".into(), "/c".into(), "echo orca-conpty".into()], &cwd, &env, 80, 24, sender).expect("spawn");
        let output = collect_until(&mut receiver, "orca-conpty", Duration::from_secs(8));
        drop(pty);
        assert!(output.to_ascii_lowercase().contains("orca-conpty"), "output was {output:?}");
    }

    #[test]
    fn conpty_interactive_powershell_echo() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let windir = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("WINDIR")).map(|(_, v)| v.clone()).unwrap_or_else(|| r"C:\Windows".into());
        let powershell = PathBuf::from(windir).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        assert!(powershell.is_file(), "missing {powershell:?}");
        let cwd = std::env::temp_dir();
        let (sender, mut receiver) = unbounded();
        let mut pty = Pty::spawn(&powershell, &["-NoLogo".into(), "-NoProfile".into()], &cwd, &env, 120, 30, sender).expect("spawn powershell");
        // Wait for a prompt-ish screen, then type a command.
        let _ = collect_until(&mut receiver, "PS ", Duration::from_secs(5));
        pty.write(b"Write-Output 'orca-ps-interactive'\r");
        let output = collect_until(&mut receiver, "orca-ps-interactive", Duration::from_secs(8));
        drop(pty);
        assert!(output.to_ascii_lowercase().contains("orca-ps-interactive"), "output was {output:?}");
    }
}
