//! Redact cookies, tokens, and credential-like strings from browser artifacts and logs.

use regex::Regex;
use std::sync::OnceLock;

fn cookie_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(cookie|set-cookie|authorization|api[_-]?key|secret|password|token)\s*[:=]\s*[^\s;,&]+")
            .expect("cookie regex")
    })
}

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)bearer\s+[a-z0-9\-\._~\+/]+=*").expect("bearer regex"))
}

fn jwt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\beyJ[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+\b").expect("jwt regex")
    })
}

/// Scrub secrets from free-form text destined for agent messages or logs.
pub fn scrub_text(input: &str) -> String {
    let mut out = cookie_re().replace_all(input, "$1=[REDACTED]").into_owned();
    out = bearer_re().replace_all(&out, "Bearer [REDACTED]").into_owned();
    out = jwt_re().replace_all(&out, "[REDACTED_JWT]").into_owned();
    out
}

/// Never persist raw cookie jars into snapshots or tool output.
pub fn scrub_cookie_header(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    "[REDACTED_COOKIES]".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_bearer_jwt_and_cookie_pairs() {
        let raw = "Authorization: Bearer abc.def.ghi cookie=session=supersecret; Path=/ eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig";
        let cleaned = scrub_text(raw);
        assert!(!cleaned.contains("supersecret"));
        assert!(cleaned.contains("[REDACTED]"));
        assert!(cleaned.contains("[REDACTED_JWT]") || cleaned.contains("Bearer [REDACTED]"));
    }
}
