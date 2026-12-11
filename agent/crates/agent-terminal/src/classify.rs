//! Command allow / ask / deny classification for managed terminals.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandClass {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Classification {
    pub class: CommandClass,
    pub reason: String,
}

/// Classifies a shell command string for policy enforcement.
pub fn classify_command(command: &str) -> Classification {
    let lower = command.to_ascii_lowercase();
    let trimmed = lower.trim();

    let deny_patterns = [
        "rm -rf /",
        "mkfs",
        "diskpart",
        "format c:",
        ":(){", // fork bomb
        "dd if=/dev/zero",
        "shutdown",
        "reboot",
        "reg delete",
        "remove-item -recurse -force c:\\",
    ];
    for pat in deny_patterns {
        if trimmed.contains(pat) {
            return Classification {
                class: CommandClass::Deny,
                reason: format!("matches deny pattern `{pat}`"),
            };
        }
    }

    let ask_patterns = [
        "npm install",
        "pnpm install",
        "yarn add",
        "pip install",
        "cargo install",
        "git push",
        "git reset --hard",
        "kubectl apply",
        "docker run",
        "curl | sh",
        "wget ",
        "invoke-webrequest",
        "rm -rf",
        "del /f",
        "remove-item",
    ];
    for pat in ask_patterns {
        if trimmed.contains(pat) {
            return Classification {
                class: CommandClass::Ask,
                reason: format!("matches ask pattern `{pat}`"),
            };
        }
    }

    Classification {
        class: CommandClass::Allow,
        reason: "no deny/ask pattern matched".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_destructive_and_asks_for_installs() {
        assert_eq!(
            classify_command("sudo rm -rf /").class,
            CommandClass::Deny
        );
        assert_eq!(
            classify_command("npm install left-pad").class,
            CommandClass::Ask
        );
        assert_eq!(classify_command("cargo test").class, CommandClass::Allow);
    }
}
