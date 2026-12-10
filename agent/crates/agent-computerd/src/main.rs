//! `orca-computerd` — out-of-process Computer Use daemon.
//!
//! Speaks newline-delimited JSON on stdio (`--stdio`). OS FFI stays in this binary so
//! `agent-computer` and the rest of the Agent OS crates remain `forbid(unsafe_code)`.

mod adapters;
mod server;

use std::env;
use std::sync::Arc;

use adapters::select_adapter;

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!(
            "orca-computerd — ORRRCSVS Computer Use sidecar\n\nUsage:\n  orca-computerd --stdio [--backend mock|native|auto]\n"
        );
        return;
    }

    let stdio = args.iter().any(|a| a == "--stdio");
    if !stdio {
        eprintln!("orca-computerd requires --stdio (JSON-Lines over stdin/stdout)");
        std::process::exit(2);
    }

    let backend = args
        .windows(2)
        .find(|w| w[0] == "--backend")
        .map(|w| w[1].as_str())
        .unwrap_or("auto");

    let adapter = select_adapter(backend);
    eprintln!(
        "orca-computerd ready backend={} platform={}",
        backend,
        adapter.capabilities().platform
    );

    if let Err(err) = server::serve_stdio(Arc::clone(&adapter)).await {
        eprintln!("orca-computerd terminated: {err}");
        std::process::exit(1);
    }
}
