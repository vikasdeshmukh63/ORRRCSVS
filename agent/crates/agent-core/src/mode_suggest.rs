//! Heuristic mode suggestion for Ask / Plan / Debug / Agent.
//!
//! Pure and unit-tested: the UI never auto-switches — it only asks the user to confirm.

use crate::mode::AgentMode;

/// A suggested mode change with a short user-facing reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeSuggestion {
    pub mode: AgentMode,
    pub reason: String,
    /// Higher = more confident; UI may ignore weak suggestions.
    pub score: i32,
}

/// Suggest a better mode for `prompt` when it clearly differs from `current`.
///
/// Returns `None` when the prompt fits the current mode or confidence is low.
pub fn suggest_mode(prompt: &str, current: AgentMode) -> Option<ModeSuggestion> {
    let text = prompt.trim();
    if text.is_empty() {
        return None;
    }
    // Explicit slash already chose a mode.
    if text.starts_with('/') {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let scored = [
        (AgentMode::Debug, score_debug(&lower), "This looks like a debugging / root-cause task."),
        (AgentMode::Plan, score_plan(&lower), "This looks like a planning / design task."),
        (AgentMode::Ask, score_ask(&lower), "This looks like a read-only question."),
        (AgentMode::Agent, score_agent(&lower), "This looks like an implementation task."),
    ];
    let (mode, score, reason) = scored.into_iter().max_by_key(|(_, s, _)| *s)?;
    // Need a clear winner that differs from the current mode.
    if score < 3 || mode == current {
        return None;
    }
    // Require margin over the current mode's score so we do not nag on ambiguous prompts.
    let current_score = match current {
        AgentMode::Debug => score_debug(&lower),
        AgentMode::Plan => score_plan(&lower),
        AgentMode::Ask => score_ask(&lower),
        AgentMode::Agent => score_agent(&lower),
        AgentMode::Port => 0,
    };
    if score < current_score + 2 {
        return None;
    }
    Some(ModeSuggestion {
        mode,
        reason: reason.to_owned(),
        score,
    })
}

fn score_debug(lower: &str) -> i32 {
    let mut s: i32 = 0;
    for w in [
        "bug", "error", "failing", "failed", "failure", "stack trace", "traceback", "exception", "crash", "broken",
        "regression", "fix", "why doesn't", "why doesnt", "not working", "doesn't work", "doesnt work", "root cause",
        "diagnos", "reproduce",
    ] {
        if lower.contains(w) {
            s += if w.len() > 8 { 3 } else { 2 };
        }
    }
    s
}

fn score_plan(lower: &str) -> i32 {
    let mut s: i32 = 0;
    for w in [
        "plan ", "make a plan", "roadmap", "architecture", "design ", "how should we", "steps to", "approach for",
        "propose", "outline", "break down", "strategy",
    ] {
        if lower.contains(w) {
            s += 3;
        }
    }
    // Planning usually does not ask to implement immediately.
    if lower.contains("implement now") || lower.contains("just do it") || lower.contains("write the code") {
        s = s.saturating_sub(4);
    }
    s
}

fn score_ask(lower: &str) -> i32 {
    let mut s: i32 = 0;
    for w in [
        "explain", "what does", "what is", "how does", "read-only", "don't edit", "dont edit", "do not edit",
        "without changing", "summarize", "describe", "tell me about",
    ] {
        if lower.contains(w) {
            s += 3;
        }
    }
    // Question mark alone is weak; pair with no write verbs.
    if lower.contains('?') && score_agent(lower) == 0 && score_debug(lower) == 0 {
        s += 1;
    }
    if score_agent(lower) >= 3 {
        s = s.saturating_sub(3);
    }
    s
}

fn score_agent(lower: &str) -> i32 {
    let mut s: i32 = 0;
    for w in [
        "implement", "add ", "create ", "write ", "build ", "refactor", "change the", "update the", "fix the",
        "apply ", "generate ", "scaffold", "migrate", "rewrite",
    ] {
        if lower.contains(w) {
            s += 3;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prompt_suggests_debug_from_agent() {
        let s = suggest_mode("Why is this stack trace failing?", AgentMode::Agent).expect("suggest");
        assert_eq!(s.mode, AgentMode::Debug);
    }

    #[test]
    fn plan_prompt_suggests_plan() {
        let s = suggest_mode("Make a plan for the new auth architecture", AgentMode::Agent).expect("suggest");
        assert_eq!(s.mode, AgentMode::Plan);
    }

    #[test]
    fn ask_prompt_suggests_ask() {
        let s = suggest_mode("Explain what this function does without changing anything", AgentMode::Agent).expect("suggest");
        assert_eq!(s.mode, AgentMode::Ask);
    }

    #[test]
    fn implement_in_ask_suggests_agent() {
        let s = suggest_mode("Please implement the login form", AgentMode::Ask).expect("suggest");
        assert_eq!(s.mode, AgentMode::Agent);
    }

    #[test]
    fn matching_mode_returns_none() {
        assert!(suggest_mode("Please implement the login form", AgentMode::Agent).is_none());
    }

    #[test]
    fn slash_command_skipped() {
        assert!(suggest_mode("/debug fix the crash", AgentMode::Agent).is_none());
    }
}
