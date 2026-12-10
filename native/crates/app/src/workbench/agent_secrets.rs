//! Per-provider API keys for Orca Agent. Values live in the OS secret store (Windows Credential
//! Manager / macOS Keychain); never in the git tree or plaintext settings.

use std::path::{Path, PathBuf};
use std::sync::Once;

const SERVICE: &str = "Orca Agent Secrets";

/// Load repo / cwd `.env` once. Existing process env wins (dotenvy default).
pub fn load_dotenv() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for path in dotenv_candidates() {
            if path.is_file() {
                match dotenvy::from_path(&path) {
                    Ok(_) => eprintln!("[orca-agent] loaded env from {}", path.display()),
                    Err(error) => eprintln!("[orca-agent] .env load skipped ({}): {error}", path.display()),
                }
                return;
            }
        }
        let _ = dotenvy::dotenv();
    });
}

fn dotenv_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd.join(".env"));
        out.push(cwd.join("..").join(".env"));
        out.push(cwd.join("../..").join(".env"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(".env"));
            out.push(dir.join("..").join(".env"));
            out.push(dir.join("../..").join(".env"));
            out.push(dir.join("../../..").join(".env"));
        }
    }
    out
}

/// Prefer workspace-root `.env` when a folder is open (still Once-safe via load_dotenv first).
pub fn load_dotenv_from_workspace(workspace_root: &Path) {
    load_dotenv();
    let path = workspace_root.join(".env");
    if path.is_file() {
        let _ = dotenvy::from_path(&path);
    }
}

pub fn account_for(provider_id: &str) -> String {
    format!("apiKey.{}", provider_id.trim().to_ascii_lowercase())
}

pub fn get(provider_id: &str) -> Option<String> {
    let account = account_for(provider_id);
    match platform::get(SERVICE, &account) {
        Ok(value) => value.filter(|text| !text.is_empty()),
        Err(error) => {
            eprintln!("[orca-agent] secret get: {error}");
            None
        }
    }
}

pub fn set(provider_id: &str, value: &str) -> Result<(), String> {
    let account = account_for(provider_id);
    if value.is_empty() {
        return delete(provider_id);
    }
    platform::set(SERVICE, &account, value).map_err(|error| error.to_string())
}

pub fn delete(provider_id: &str) -> Result<(), String> {
    let account = account_for(provider_id);
    platform::delete(SERVICE, &account).map_err(|error| error.to_string()).map(|_| ())
}

pub fn has(provider_id: &str) -> bool {
    get(provider_id).is_some()
}

/// Resolve the API key for a turn: OS secret store → named env for that provider → legacy fallbacks.
pub fn resolve_api_key(provider_id: &str, env_name: &str) -> Option<String> {
    load_dotenv();
    get(provider_id)
        .or_else(|| env_nonempty(env_name))
        .or_else(|| env_nonempty(canonical_env_for_provider(provider_id)))
        .or_else(|| {
            // Legacy generic name (older .env files).
            env_nonempty("ORR_AGENT_API_KEY")
        })
}

fn env_nonempty(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Canonical `.env` variable name for a provider id (matches `ProviderKind::default_api_key_env`).
fn canonical_env_for_provider(provider_id: &str) -> &'static str {
    match provider_id.trim().to_ascii_lowercase().as_str() {
        "openai" => "OPENAI_API_KEY",
        "anthropic" => "ANTHROPIC_API_KEY",
        "gemini" => "GEMINI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "nvidia" => "NVIDIA_API_KEY",
        "groq" => "GROQ_API_KEY",
        "opencode" => "OPENCODE_API_KEY",
        "ollama" => "OLLAMA_API_KEY",
        "vllm" => "VLLM_API_KEY",
        "custom" => "CUSTOM_LLM_API_KEY",
        "yepapi" => "YEP_API_KEY",
        _ => "",
    }
}

#[cfg(all(target_os = "windows", not(test)))]
mod platform {
    use std::io::{Error, ErrorKind, Result};

    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_ENTERPRISE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    pub fn get(service: &str, account: &str) -> Result<Option<String>> {
        let target = wide(&format!("{service}/{account}"));
        let mut credential = std::ptr::null_mut::<CREDENTIALW>();
        // SAFETY: `target` is NUL-terminated UTF-16; CredReadW fills `credential`.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
            return not_found_as(None);
        }
        // SAFETY: CredReadW succeeded.
        let secret = unsafe { blob(&*credential) };
        // SAFETY: allocated by CredReadW.
        unsafe { CredFree(credential.cast()) };
        Ok(Some(secret))
    }

    pub fn set(service: &str, account: &str, value: &str) -> Result<()> {
        if value.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(Error::new(ErrorKind::InvalidInput, "API key too long for Credential Manager"));
        }
        let _ = delete(service, account);
        let mut target = wide(&format!("{service}/{account}"));
        let mut user_name = wide(account);
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
            CredentialBlobSize: value.len() as u32,
            CredentialBlob: value.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_ENTERPRISE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user_name.as_mut_ptr(),
        };
        // SAFETY: buffers live for the CredWriteW call.
        match unsafe { CredWriteW(&credential, 0) } {
            0 => Err(Error::last_os_error()),
            _ => Ok(()),
        }
    }

    pub fn delete(service: &str, account: &str) -> Result<bool> {
        let target = wide(&format!("{service}/{account}"));
        // SAFETY: `target` is NUL-terminated UTF-16.
        match unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } {
            0 => not_found_as(false),
            _ => Ok(true),
        }
    }

    fn not_found_as<T>(value: T) -> Result<T> {
        let error = Error::last_os_error();
        match error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            true => Ok(value),
            false => Err(error),
        }
    }

    unsafe fn blob(credential: &CREDENTIALW) -> String {
        if credential.CredentialBlobSize == 0 {
            return String::new();
        }
        // SAFETY: CredReadW-filled blob.
        let bytes = unsafe { std::slice::from_raw_parts(credential.CredentialBlob, credential.CredentialBlobSize as usize) };
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(all(target_os = "macos", not(test)))]
mod platform {
    use std::io::Result;

    const ITEM_NOT_FOUND: i32 = -25300;

    pub fn get(service: &str, account: &str) -> Result<Option<String>> {
        match security_framework::passwords::get_generic_password(service, account) {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(std::io::Error::other(error.to_string())),
        }
    }

    pub fn set(service: &str, account: &str, value: &str) -> Result<()> {
        security_framework::passwords::set_generic_password(service, account, value.as_bytes()).map_err(|error| std::io::Error::other(error.to_string()))
    }

    pub fn delete(service: &str, account: &str) -> Result<bool> {
        match security_framework::passwords::delete_generic_password(service, account) {
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(false),
            Err(error) => Err(std::io::Error::other(error.to_string())),
            Ok(()) => Ok(true),
        }
    }
}

/// Tests and non-macOS/non-Windows: process-local map (Linux MVP until Secret Service is wired).
#[cfg(any(test, not(any(target_os = "windows", target_os = "macos"))))]
mod platform {
    use std::collections::HashMap;
    use std::io::Result;
    use std::sync::Mutex;

    static STORE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

    fn key(service: &str, account: &str) -> String {
        format!("{service}\0{account}")
    }

    pub fn get(service: &str, account: &str) -> Result<Option<String>> {
        let map = STORE.lock().expect("agent secrets");
        Ok(map.as_ref().and_then(|store| store.get(&key(service, account)).cloned()))
    }

    pub fn set(service: &str, account: &str, value: &str) -> Result<()> {
        let mut map = STORE.lock().expect("agent secrets");
        map.get_or_insert_with(HashMap::new).insert(key(service, account), value.to_owned());
        Ok(())
    }

    pub fn delete(service: &str, account: &str) -> Result<bool> {
        let mut map = STORE.lock().expect("agent secrets");
        Ok(map.get_or_insert_with(HashMap::new).remove(&key(service, account)).is_some())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip_in_memory_store() {
        let id = format!("test-{}", std::process::id());
        super::set(&id, "secret-value").unwrap();
        assert_eq!(super::get(&id).as_deref(), Some("secret-value"));
        super::delete(&id).unwrap();
        assert!(super::get(&id).is_none());
    }
}
