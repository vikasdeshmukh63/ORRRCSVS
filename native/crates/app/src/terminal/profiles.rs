//! terminalProfiles.ts `detectAvailableProfiles` and terminalProfileResolverService.ts
//! `getDefaultProfile`: the shells a terminal can launch and the one a new terminal uses.
//! Unix: `/etc/shells` + `terminal.integrated.profiles.{osx,linux}`. Windows: ConPTY profiles
//! (PowerShell, Windows PowerShell, Git Bash, Command Prompt) + `terminal.integrated.profiles.windows`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub path: PathBuf,
    pub args: Vec<String>,
    pub env: HashMap<String, Option<String>>,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub override_name: bool,
    /// Found in /etc/shells, not configured.
    pub auto_detected: bool,
    /// `isFromPath`: the configured path was a bare name found on PATH.
    pub is_from_path: bool,
}

/// `detectAvailableUnixProfiles`: the shells of /etc/shells (named by basename, `name (2)` for the second
/// with that name), then `terminal.integrated.profiles.{osx,linux}` over them; each kept only if its path exists.
#[cfg_attr(windows, allow(dead_code))]
pub fn detect(configured: &Value, shells_file: &str, env_path: Option<&str>) -> Vec<Profile> {
    let mut entries: Vec<(String, Value)> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for line in shells_file.split('\n') {
        let line = line.split('#').next().unwrap_or_default();
        if line.trim().is_empty() {
            continue;
        }
        let base = Path::new(line).file_name().map_or(line.to_owned(), |name| name.to_string_lossy().into_owned());
        let count = counts.entry(base.clone()).or_default();
        *count += 1;
        let name = if *count > 1 { format!("{base} ({count})") } else { base };
        entries.push((name, serde_json::json!({ "path": line, "isAutoDetected": true })));
    }
    // applyConfigProfilesToMap: null or a profile without a path removes it; a new one keeps the old icon.
    for (name, value) in configured.as_object().into_iter().flatten() {
        let position = entries.iter().position(|(known, _)| known == name);
        if !value.is_object() || value.get("path").is_none() {
            if let Some(position) = position {
                entries.remove(position);
            }
            continue;
        }
        let mut value = value.clone();
        if value.get("icon").is_none_or(Value::is_null) {
            if let Some(icon) = position.and_then(|position| entries[position].1.get("icon").cloned()) {
                value["icon"] = icon;
            }
        }
        match position {
            Some(position) => entries[position].1 = value,
            None => entries.push((name.clone(), value)),
        }
    }
    entries.into_iter().filter_map(|(name, value)| validate(name, &value, env_path)).collect()
}

/// `getValidatedProfile` and `validateProfilePaths`: the first of the profile's paths that exists, a bare name
/// looked up on PATH.
fn validate(name: String, value: &Value, env_path: Option<&str>) -> Option<Profile> {
    let paths: Vec<String> = match &value["path"] {
        Value::String(path) => vec![path.clone()],
        Value::Array(paths) => paths.iter().filter_map(|path| path.as_str().map(str::to_owned)).collect(),
        _ => return None,
    };
    let (path, is_from_path) = paths.iter().filter(|path| !path.is_empty()).find_map(|path| {
        if Path::new(path).file_name().is_some_and(|name| name == path.as_str()) {
            return find_executable(path, env_path).map(|found| (found, true));
        }
        Path::new(path).is_file().then(|| (PathBuf::from(path), false))
    })?;
    let args = match &value["args"] {
        Value::Array(args) => args.iter().filter_map(|arg| arg.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    };
    let env = value["env"].as_object().into_iter().flatten().map(|(key, value)| (key.clone(), value.as_str().map(str::to_owned))).collect();
    Some(Profile {
        name,
        path,
        args,
        env,
        icon: value["icon"].as_str().map(str::to_owned),
        color: value["color"].as_str().map(str::to_owned),
        override_name: value["overrideName"] == true,
        auto_detected: value["isAutoDetected"] == true,
        is_from_path,
    })
}

/// processes.ts `findExecutable` without a cwd: the first PATH entry holding the file, on Windows first with each
/// `PATHEXT` extension.
pub fn find_executable(name: &str, env_path: Option<&str>) -> Option<PathBuf> {
    let extensions = if cfg!(windows) { std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()) } else { String::new() };
    for dir in std::env::split_paths(env_path?) {
        let full_path = dir.join(name);
        for extension in extensions.split(';').filter(|extension| !extension.is_empty()) {
            let mut with_extension = full_path.clone().into_os_string();
            with_extension.push(extension);
            let with_extension = PathBuf::from(with_extension);
            if with_extension.is_file() {
                return Some(with_extension);
            }
        }
        if full_path.is_file() {
            return Some(full_path);
        }
    }
    None
}

/// `getDefaultProfile`: the configured `terminal.integrated.defaultProfile.osx` if it names a configured profile,
/// else the profile of the system shell ($SHELL), else a generated one that launches a zsh or bash as a login
/// shell (`_getUnresolvedFallbackDefaultProfile`).
pub fn default_profile(profiles: &[Profile], default_name: Option<&str>, system_shell: &str) -> Profile {
    if let Some(profile) = default_name.and_then(|name| profiles.iter().find(|profile| profile.name == name && !profile.auto_detected)) {
        return profile.clone();
    }
    let stem = |path: &Path| path.file_stem().map(|stem| stem.to_string_lossy().into_owned());
    let shell_stem = stem(Path::new(system_shell));
    if let Some(profile) = profiles.iter().find(|profile| stem(&profile.path) == shell_stem) {
        return profile.clone();
    }
    let login = shell_stem.as_deref().is_some_and(|stem| stem.contains("zsh") || stem.contains("bash"));
    Profile {
        name: "Generated".into(),
        path: PathBuf::from(system_shell),
        args: if login { vec!["--login".into()] } else { Vec::new() },
        env: HashMap::new(),
        icon: None,
        color: None,
        override_name: false,
        auto_detected: false,
        is_from_path: false,
    }
}

/// shell.ts `getSystemShell`: on Unix `$SHELL` / login shell / `sh`; on Windows the first PowerShell, else `ComSpec`.
pub fn system_shell(env: &HashMap<String, String>) -> String {
    #[cfg(windows)]
    {
        return system_shell_windows(env);
    }
    #[cfg(not(windows))]
    {
        let shell = env.get("SHELL").cloned().filter(|shell| !shell.is_empty()).or_else(login_shell).unwrap_or_else(|| "sh".into());
        if shell == "/bin/false" { "/bin/bash".into() } else { shell }
    }
}

/// Setting segment for this OS: `osx`, `linux`, or `windows` (`terminal.integrated.profiles.<os>`, …).
pub fn platform_key() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "osx"
    }
}

#[cfg(unix)]
pub(crate) fn login_shell() -> Option<String> {
    // SAFETY: passwd is integers and pointers, valid when zeroed.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0; 1024];
    let mut found = std::ptr::null_mut();
    // getpwuid_r, not getpwuid: getpwuid's static buffer races with a call on another thread.
    loop {
        // SAFETY: `entry` and `found` are locals the call fills; `buffer` is writable for the length given.
        let status = unsafe { libc::getpwuid_r(libc::getuid(), &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found) };
        if status != libc::ERANGE {
            break;
        }
        buffer.resize(buffer.len() * 2, 0);
    }
    if found.is_null() || entry.pw_shell.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r found the entry, so `pw_shell` is a NUL-terminated string inside `buffer`, alive here.
    Some(unsafe { std::ffi::CStr::from_ptr(entry.pw_shell) }.to_string_lossy().into_owned())
}

/// terminalProfiles.ts `detectAvailableWindowsProfiles` (without WSL/Cygwin/Cmder): PowerShell, Windows PowerShell,
/// Git Bash, Command Prompt, then `terminal.integrated.profiles.windows` over them.
#[cfg(windows)]
pub fn detect_windows(configured: &Value, env: &HashMap<String, String>) -> Vec<Profile> {
    let system32 = system32_dir(env);
    let mut entries: Vec<(String, Value)> = Vec::new();
    let pwsh_paths: Vec<String> = powershell_core_paths(env).into_iter().filter(|path| Path::new(path).is_file()).collect();
    if !pwsh_paths.is_empty() {
        entries.push(("PowerShell".into(), json!({ "path": pwsh_paths, "icon": "terminal-powershell", "isAutoDetected": true })));
    }
    let win_ps = system32.join(r"WindowsPowerShell\v1.0\powershell.exe");
    if win_ps.is_file() {
        entries.push(("Windows PowerShell".into(), json!({ "path": win_ps.to_string_lossy(), "icon": "terminal-powershell", "isAutoDetected": true })));
    }
    let git_bash: Vec<String> = git_bash_paths(env).into_iter().filter(|path| Path::new(path).is_file()).collect();
    if !git_bash.is_empty() {
        entries.push(("Git Bash".into(), json!({ "path": git_bash, "args": ["--login", "-i"], "icon": "terminal-bash", "isAutoDetected": true })));
    }
    let cmd = system32.join("cmd.exe");
    if cmd.is_file() {
        entries.push(("Command Prompt".into(), json!({ "path": cmd.to_string_lossy(), "icon": "terminal-cmd", "isAutoDetected": true })));
    }
    apply_configured_profiles(&mut entries, configured);
    let path = env_get(env, "PATH").map(String::as_str);
    entries.into_iter().filter_map(|(name, value)| validate(name, &value, path)).collect()
}

#[cfg(windows)]
fn apply_configured_profiles(entries: &mut Vec<(String, Value)>, configured: &Value) {
    for (name, value) in configured.as_object().into_iter().flatten() {
        let position = entries.iter().position(|(known, _)| known == name);
        if !value.is_object() || value.get("path").is_none() {
            if let Some(position) = position {
                entries.remove(position);
            }
            continue;
        }
        let mut value = value.clone();
        if value.get("icon").is_none_or(Value::is_null) {
            if let Some(icon) = position.and_then(|position| entries[position].1.get("icon").cloned()) {
                value["icon"] = icon;
            }
        }
        match position {
            Some(position) => entries[position].1 = value,
            None => entries.push((name.clone(), value)),
        }
    }
}

/// shell.ts `getSystemShellWindows`: first pwsh, else Windows PowerShell, else `ComSpec` / `cmd.exe`.
#[cfg(windows)]
fn system_shell_windows(env: &HashMap<String, String>) -> String {
    for path in powershell_core_paths(env) {
        if Path::new(&path).is_file() {
            return path;
        }
    }
    let win_ps = system32_dir(env).join(r"WindowsPowerShell\v1.0\powershell.exe");
    if win_ps.is_file() {
        return win_ps.to_string_lossy().into_owned();
    }
    env_get(env, "ComSpec").cloned().filter(|shell| !shell.is_empty()).unwrap_or_else(|| system32_dir(env).join("cmd.exe").to_string_lossy().into_owned())
}

#[cfg(windows)]
fn system32_dir(env: &HashMap<String, String>) -> PathBuf {
    env_get(env, "WINDIR").or_else(|| env_get(env, "SystemRoot")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32")
}

#[cfg(windows)]
fn env_get<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a String> {
    env.get(key).or_else(|| env.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)).map(|(_, value)| value))
}

/// powershell.ts `enumeratePowerShellInstallations` paths that commonly exist (stable first).
#[cfg(windows)]
fn powershell_core_paths(env: &HashMap<String, String>) -> Vec<String> {
    let mut paths = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        let Some(root) = env_get(env, key).map(PathBuf::from) else { continue };
        let dir = root.join("PowerShell");
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut versions: Vec<(u32, PathBuf)> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let version: u32 = name.parse().ok()?;
                let exe = entry.path().join("pwsh.exe");
                exe.is_file().then_some((version, exe))
            })
            .collect();
        versions.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, exe) in versions {
            paths.push(exe.to_string_lossy().into_owned());
        }
    }
    if let Some(local) = env_get(env, "LOCALAPPDATA").map(PathBuf::from) {
        let apps = local.join(r"Microsoft\WindowsApps");
        if let Ok(entries) = std::fs::read_dir(apps) {
            for entry in entries.filter_map(|entry| entry.ok()) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("Microsoft.PowerShell") {
                    let exe = entry.path().join("pwsh.exe");
                    if exe.is_file() {
                        paths.push(exe.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    let home = env_get(env, "USERPROFILE").or_else(|| env_get(env, "HOME")).map(PathBuf::from);
    if let Some(home) = home {
        for relative in [r".dotnet\tools\pwsh.exe", r"scoop\apps\pwsh\current\pwsh.exe"] {
            let exe = home.join(relative);
            if exe.is_file() {
                paths.push(exe.to_string_lossy().into_owned());
            }
        }
    }
    paths
}

/// terminalProfiles.ts `getGitBashPaths`.
#[cfg(windows)]
fn git_bash_paths(env: &HashMap<String, String>) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Some(git) = find_executable("git.exe", env_get(env, "PATH").map(String::as_str)) {
        if let Some(root) = git.parent().and_then(|cmd| cmd.parent()).and_then(|git_dir| git_dir.parent()) {
            dirs.push(root.to_path_buf());
        }
    }
    for key in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = env_get(env, key) {
            dirs.push(PathBuf::from(root));
        }
    }
    if let Some(local) = env_get(env, "LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Program"));
    }
    let mut paths = Vec::new();
    for dir in &dirs {
        for relative in [r"Git\bin\bash.exe", r"Git\usr\bin\bash.exe", r"usr\bin\bash.exe"] {
            paths.push(dir.join(relative).to_string_lossy().into_owned());
        }
    }
    if let Some(home) = env_get(env, "USERPROFILE").or_else(|| env_get(env, "HOME")) {
        for relative in [r"scoop\apps\git\current\bin\bash.exe", r"scoop\apps\git-with-openssh\current\bin\bash.exe"] {
            paths.push(PathBuf::from(home).join(relative).to_string_lossy().into_owned());
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // macOS only: a container's user may have no passwd entry.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_login_shell_is_the_passwd_entry() {
        assert!(login_shell().is_some_and(|shell| shell.starts_with('/')));
    }

    #[cfg(unix)]
    #[test]
    fn profiles_come_from_etc_shells_and_settings() {
        let dir = std::env::temp_dir().join(format!("code-gpui-profiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["bash", "zsh"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let shells = format!("# comment\n{0}/bash\n{0}/zsh\n/missing/bash\n", dir.display());
        let configured = json!({ "zsh": { "path": "zsh", "args": ["-l"] }, "bash": null, "custom": { "path": ["/missing", format!("{}/bash", dir.display())] } });
        let profiles = detect(&configured, &shells, Some(&dir.display().to_string()));
        let names: Vec<_> = profiles.iter().map(|profile| (profile.name.as_str(), profile.auto_detected, profile.args.clone())).collect();
        assert_eq!(names, [("zsh", false, vec!["-l".to_owned()]), ("custom", false, vec![])]);

        assert_eq!(default_profile(&profiles, Some("custom"), "/bin/zsh").name, "custom");
        assert_eq!(default_profile(&profiles, None, "/bin/zsh").name, "zsh");
        let generated = default_profile(&profiles, None, "/opt/bin/bash");
        assert_eq!((generated.name.as_str(), generated.args.clone()), ("custom", vec![]));
        let generated = default_profile(&[], None, "/bin/bash");
        assert_eq!((generated.name.as_str(), generated.args), ("Generated", vec!["--login".to_owned()]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_detects_powershell_and_cmd() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let profiles = detect_windows(&json!({}), &env);
        let names: Vec<_> = profiles.iter().map(|profile| profile.name.as_str()).collect();
        assert!(names.contains(&"Windows PowerShell") || names.contains(&"PowerShell"), "{names:?}");
        assert!(names.contains(&"Command Prompt"), "{names:?}");
        let shell = system_shell(&env);
        assert!(Path::new(&shell).is_file(), "{shell}");
        let default = default_profile(&profiles, None, &shell);
        assert!(default.path.is_file(), "{default:?}");
    }
}
