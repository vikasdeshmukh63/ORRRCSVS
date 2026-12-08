//! Authorization gates for the four Computer Use safety modes.

use crate::error::{ComputerError, ComputerResult};
use crate::protocol::{DesktopAction, SafetyMode, SessionConfig};

/// Decision produced by the safety engine before any OS interaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthorizationDecision {
    Allow,
    Deny { reason: String },
    NeedsHumanToken { reason: String },
    NeedsIrreversibleConfirmation { reason: String },
}

/// Evaluates whether an action may proceed under the active session policy.
pub fn authorize_action(
    config: &SessionConfig,
    action: &DesktopAction,
    authorization_token: Option<&str>,
    irreversible_confirmed: bool,
) -> ComputerResult<AuthorizationDecision> {
    if !action.is_mutating() {
        return Ok(AuthorizationDecision::Allow);
    }

    match config.mode {
        SafetyMode::ObserveOnly => Ok(AuthorizationDecision::Deny {
            reason: "ObserveOnly mode forbids all mutating desktop actions".into(),
        }),
        SafetyMode::AskEveryAction => {
            if authorization_token.map(str::trim).filter(|t| !t.is_empty()).is_some() {
                gate_irreversible(config, action, irreversible_confirmed)
            } else {
                Ok(AuthorizationDecision::NeedsHumanToken {
                    reason: format!(
                        "AskEveryAction requires an authorization token for `{}`",
                        action.kind_name()
                    ),
                })
            }
        }
        SafetyMode::AllowlistedApps => {
            let hint = action.target_app_hint().unwrap_or("");
            if hint.is_empty() {
                // Coordinate-only actions still require an allowlisted focused app to be checked
                // by the adapter against the current observation; policy here requires a hint
                // or an authorization token as an explicit operator override.
                if authorization_token.map(str::trim).filter(|t| !t.is_empty()).is_some() {
                    return gate_irreversible(config, action, irreversible_confirmed);
                }
                return Ok(AuthorizationDecision::NeedsHumanToken {
                    reason: "AllowlistedApps requires an app target or operator override token"
                        .into(),
                });
            }
            if !is_allowlisted(&config.allowed_apps, hint) {
                return Err(ComputerError::AppNotAllowlisted(hint.to_owned()));
            }
            gate_irreversible(config, action, irreversible_confirmed)
        }
        SafetyMode::TrustedAutomation => {
            gate_irreversible(config, action, irreversible_confirmed)
        }
    }
}

fn gate_irreversible(
    config: &SessionConfig,
    action: &DesktopAction,
    irreversible_confirmed: bool,
) -> ComputerResult<AuthorizationDecision> {
    if action.is_irreversible()
        && config.require_confirmation_for_irreversible
        && !irreversible_confirmed
    {
        return Ok(AuthorizationDecision::NeedsIrreversibleConfirmation {
            reason: format!(
                "action `{}` is irreversible and needs explicit confirmation",
                action.kind_name()
            ),
        });
    }
    Ok(AuthorizationDecision::Allow)
}

fn is_allowlisted(allowed: &[String], target: &str) -> bool {
    let target_l = target.to_ascii_lowercase();
    allowed.iter().any(|entry| {
        let entry_l = entry.to_ascii_lowercase();
        target_l == entry_l || target_l.contains(&entry_l) || entry_l.contains(&target_l)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Point;

    #[test]
    fn observe_only_blocks_clicks() {
        let config = SessionConfig {
            mode: SafetyMode::ObserveOnly,
            ..SessionConfig::default()
        };
        let action = DesktopAction::Click {
            selector: None,
            point: Some(Point { x: 1.0, y: 2.0 }),
            button: Default::default(),
            click_count: 1,
        };
        let decision = authorize_action(&config, &action, None, false).unwrap();
        assert!(matches!(decision, AuthorizationDecision::Deny { .. }));
    }

    #[test]
    fn ask_every_action_requires_token() {
        let config = SessionConfig::default();
        let action = DesktopAction::TypeText {
            text: "hello".into(),
            selector: None,
        };
        let decision = authorize_action(&config, &action, None, false).unwrap();
        assert!(matches!(
            decision,
            AuthorizationDecision::NeedsHumanToken { .. }
        ));
        let allowed = authorize_action(&config, &action, Some("tok-1"), false).unwrap();
        assert_eq!(allowed, AuthorizationDecision::Allow);
    }
}
