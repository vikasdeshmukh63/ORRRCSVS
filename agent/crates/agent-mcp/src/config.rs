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

/// Loads and merges the MCP config sources for a workspace.
pub fn load_config(workspace_root: &Path, user_home: Option<&Path>) -> McpConfig {
    let mut sources: Vec<PathBuf> = Vec::new();
    if let Some(home) = user_home {
        sources.push(home.join(".orca").join("User").join("mcp.json"));
    }
    sources.push(workspace_root.join(".cursor").join("mcp.json"));
    sources.push(workspace_root.join(".orca").join("mcp.json"));

    let mut merged = McpConfig::default();
    for path in sources {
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
