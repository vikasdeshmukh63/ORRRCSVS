//! MCP server definitions in the `mcpServers` shape Cursor and Claude Code use, so an existing file works as is.
//!
//! Sources, lowest priority first: `<user_home>/.orca/User/mcp.json`, `<workspace>/.cursor/mcp.json`,
//! `<workspace>/.orca/mcp.json`. A server defined later replaces one with the same name.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// How to reach one server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// A child process that speaks newline-delimited JSON-RPC on its standard input and output.
    Stdio { command: String, args: Vec<String>, env: BTreeMap<String, String>, cwd: Option<PathBuf> },
    /// A Streamable HTTP endpoint: one POST per message, answered with JSON or a Server-Sent Events stream.
    Http { url: String, headers: BTreeMap<String, String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    pub name: String,
    pub transport: Transport,
}

/// The enabled servers, and a message for each entry that could not be used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpConfig {
    pub servers: Vec<ServerSpec>,
    pub problems: Vec<String>,
}

/// One server as listed for the manager UI (includes disabled entries).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerListing {
    pub name: String,
    pub enabled: bool,
    pub summary: String,
    pub source: PathBuf,
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default, rename = "mcpServers")]
    servers: BTreeMap<String, RawServer>,
}

#[derive(Deserialize)]
struct RawServer {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

/// Reads one `mcpServers` document. A malformed document is an error; a malformed entry is a problem and is skipped.
pub fn parse_config(text: &str) -> Result<McpConfig, String> {
    let file: ConfigFile = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let mut config = McpConfig::default();
    for (name, raw) in file.servers {
        if name.trim().is_empty() {
            config.problems.push("a server has an empty name".into());
            continue;
        }
        if !raw.enabled {
            continue;
        }
        let transport = match (raw.command, raw.url) {
            (Some(command), _) if !command.trim().is_empty() => Transport::Stdio { command, args: raw.args, env: raw.env, cwd: raw.cwd },
            (_, Some(url)) if url.starts_with("http://") || url.starts_with("https://") => Transport::Http { url, headers: raw.headers },
            (_, Some(url)) => {
                config.problems.push(format!("server `{name}`: url `{url}` must start with http:// or https://"));
                continue;
            }
            _ => {
                config.problems.push(format!("server `{name}` needs a `command` or a `url`"));
                continue;
            }
        };
        config.servers.push(ServerSpec { name, transport });
    }
    Ok(config)
}

fn config_sources(workspace_root: &Path, user_home: Option<&Path>) -> Vec<PathBuf> {
    let mut sources: Vec<PathBuf> = Vec::new();
    if let Some(home) = user_home {
        sources.push(home.join(".orca").join("User").join("mcp.json"));
    }
    sources.push(workspace_root.join(".cursor").join("mcp.json"));
    sources.push(workspace_root.join(".orca").join("mcp.json"));
    sources
}

/// Loads and merges the MCP config sources for a workspace.
pub fn load_config(workspace_root: &Path, user_home: Option<&Path>) -> McpConfig {
    let mut merged = McpConfig::default();
    for path in config_sources(workspace_root, user_home) {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        match parse_config(&text) {
            Ok(config) => {
                merged.problems.extend(config.problems);
                for server in config.servers {
                    merged.servers.retain(|existing| existing.name != server.name);
                    merged.servers.push(server);
                }
            }
            Err(error) => merged.problems.push(format!("{}: {error}", path.display())),
        }
    }
    merged
}

/// Lists every server across MCP config files (including disabled) for the settings panel.
pub fn list_servers(workspace_root: &Path, user_home: Option<&Path>) -> Vec<McpServerListing> {
    let mut by_name: BTreeMap<String, McpServerListing> = BTreeMap::new();
    for path in config_sources(workspace_root, user_home) {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(file) = serde_json::from_str::<ConfigFile>(&text) else { continue };
        for (name, raw) in file.servers {
            let summary = match (&raw.command, &raw.url) {
                (Some(command), _) if !command.trim().is_empty() => {
                    let args = raw.args.join(" ");
                    if args.is_empty() {
                        format!("stdio: {command}")
                    } else {
                        format!("stdio: {command} {args}")
                    }
                }
                (_, Some(url)) => format!("http: {url}"),
                _ => "invalid".into(),
            };
            by_name.insert(
                name.clone(),
                McpServerListing { name, enabled: raw.enabled, summary, source: path.clone() },
            );
        }
    }
    by_name.into_values().collect()
}

/// Sets `enabled` on a named server in its source file (or creates `.orca/mcp.json` when missing).
pub fn set_server_enabled(workspace_root: &Path, user_home: Option<&Path>, name: &str, enabled: bool) -> Result<PathBuf, String> {
    let listing = list_servers(workspace_root, user_home);
    let source = listing
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| s.source)
        .unwrap_or_else(|| workspace_root.join(".orca").join("mcp.json"));
    let text = std::fs::read_to_string(&source).unwrap_or_else(|_| "{\n  \"mcpServers\": {}\n}\n".into());
    let mut value: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let servers = value
        .as_object_mut()
        .ok_or_else(|| "mcp.json root must be an object".to_string())?
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    let server = servers
        .as_object_mut()
        .ok_or_else(|| "mcpServers must be an object".to_string())?
        .get_mut(name)
        .ok_or_else(|| format!("server `{name}` not found in {}", source.display()))?;
    if let Some(obj) = server.as_object_mut() {
        obj.insert("enabled".into(), serde_json::Value::Bool(enabled));
    } else {
        return Err(format!("server `{name}` is not an object"));
    }
    if let Some(parent) = source.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let pretty = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    std::fs::write(&source, pretty + "\n").map_err(|e| e.to_string())?;
    Ok(source)
}
