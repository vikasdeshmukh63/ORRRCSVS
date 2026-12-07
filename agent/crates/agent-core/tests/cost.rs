//! Cost estimator accuracy (Phase 6). The table is the one `estimate_cost_usd` uses, in US dollars per million tokens
//! (input, output). Update both together when a provider changes its prices.

use agent_core::{UsageMetrics, estimate_cost_usd};

/// (model, input $ per 1M tokens, output $ per 1M tokens).
const PRICES: &[(&str, f64, f64)] = &[
    ("claude-opus-4-1", 15.0, 75.0),
    ("claude-sonnet-4-5", 3.0, 15.0),
    ("claude-haiku-4-5", 0.80, 4.0),
    ("gpt-4o-mini", 0.15, 0.60),
    ("gemini-2.0-flash", 0.15, 0.60),
    ("o4-mini", 1.10, 4.40),
    ("gpt-4o", 2.50, 10.0),
    ("gpt-4.1", 2.50, 10.0),
    ("gemini-2.5-pro", 2.50, 10.0),
    ("some-unlisted-model", 1.0, 3.0),
];

/// Local models have no price: the estimator returns zero for them.
const LOCAL: &[&str] = &["mock", "llama3.1:8b", "qwen2.5-coder:7b", "mistral:7b", "codellama", "deepseek-r1:14b", ""];

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn one_million_input_and_output_tokens_cost_the_listed_prices() {
    for (model, input, output) in PRICES {
        let cost = estimate_cost_usd(model, 1_000_000, 1_000_000);
        assert!(close(cost, input + output), "{model}: {cost} vs {}", input + output);
    }
}

#[test]
fn input_and_output_are_priced_separately() {
    for (model, input, output) in PRICES {
        assert!(close(estimate_cost_usd(model, 1_000_000, 0), *input), "{model} input");
        assert!(close(estimate_cost_usd(model, 0, 1_000_000), *output), "{model} output");
    }
}

#[test]
fn cost_is_linear_in_tokens() {
    // 10k input and 2k output on Sonnet: 0.01 * $3 + 0.002 * $15 = $0.06.
    assert!(close(estimate_cost_usd("claude-sonnet-4-5", 10_000, 2_000), 0.06));
    let one = estimate_cost_usd("gpt-4o", 3_000, 700);
    let two = estimate_cost_usd("gpt-4o", 6_000, 1_400);
    assert!(close(two, one * 2.0));
}

#[test]
fn local_models_cost_nothing() {
    for model in LOCAL {
        assert!(close(estimate_cost_usd(model, 5_000_000, 5_000_000), 0.0), "{model:?} is free");
    }
}

#[test]
fn usage_adds_up_across_steps() {
    let mut usage = UsageMetrics::default();
    usage.record_step("claude-sonnet-4-5", 1_000_000, 0);
    usage.record_step("claude-sonnet-4-5", 0, 1_000_000);
    assert_eq!(usage.prompt_tokens, 1_000_000);
    assert_eq!(usage.completion_tokens, 1_000_000);
    assert!(close(usage.estimated_cost_usd, 18.0), "{}", usage.estimated_cost_usd);
}
