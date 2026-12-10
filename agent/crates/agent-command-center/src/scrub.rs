//! Secret scrubbing for Command Center snapshots (never leak cookies/tokens into UI JSON).

use regex::Regex;
use std::sync::OnceLock;

fn patterns() -> &'static [Regex] {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            Regex::new(r"(?i)(authorization\s*[:=]\s*bearer\s+)([A-Za-z0-9\-._~+/]+=*)").unwrap(),
            Regex::new(r"(?i)(cookie\s*[:=]\s*)([^\s;]+)").unwrap(),
            Regex::new(r"(?i)(api[_-]?key\s*[:=]\s*)([A-Za-z0-9\-._]+)").unwrap(),
            Regex::new(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+").unwrap(),
        ]
    })
}

pub fn scrub_text(input: &str) -> String {
    let mut out = input.to_owned();
    for re in patterns() {
        out = re
            .replace_all(&out, |caps: &regex::Captures| {
                if caps.len() >= 3 {
                    format!("{}[REDACTED]", &caps[1])
                } else {
                    "[REDACTED_JWT]".to_owned()
                }
            })
            .into_owned();
    }
    out
}

pub fn scrub_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(scrub_text(s)),
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(scrub_json).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let key_l = k.to_ascii_lowercase();
                if key_l.contains("cookie")
                    || key_l.contains("token")
                    || key_l.contains("secret")
                    || key_l.contains("password")
                    || key_l.contains("authorization")
                {
                    out.insert(k.clone(), serde_json::Value::String("[REDACTED]".into()));
                } else {
                    out.insert(k.clone(), scrub_json(v));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_bearer_and_cookie_keys() {
        let v = json!({
            "authorization": "Bearer abc.def.ghi",
            "body": "Cookie: session=supersecret"
        });
        let scrubbed = scrub_json(&v);
        assert_eq!(scrubbed["authorization"], "[REDACTED]");
        assert!(scrubbed["body"].as_str().unwrap().contains("[REDACTED]"));
        assert!(!scrubbed["body"].as_str().unwrap().contains("supersecret"));
    }
}
