//! Judge hand-made turns with the **live** audit: rules, spotter, guard and chains,
//! against a real audit backend.
//!
//! ```text
//! cargo run --example audit_live -- http://npu:8731 cases.jsonl
//! ```
//!
//! Each line of `cases.jsonl` is one turn, judged in file order:
//! `{"name": "...", "key": "...", "body": {chat request}, "resp": {chat completion}}`.
//! Turns that share a `key` are one conversation, so a chain can span them. Each
//! turn prints as one JSON line: its name and the flags the audit recorded.
//!
//! This calls the same [`audit::judge`] the proxy runs after it serves a turn, so
//! it proves what unit tests cannot: what the models answer on real text. It
//! spends NPU on the backend it names, so it is an example, not a test.

use std::sync::Arc;

use ollamamq::audit;
use ollamamq::config::AuditSettings;
use ollamamq::convlog::ConvLogger;
use ollamamq::dispatcher::AppState;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [backend, cases] = args.as_slice() else {
        eprintln!("usage: cargo run --example audit_live -- <audit-backend-url> <cases.jsonl>");
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(cases).unwrap_or_else(|e| {
        eprintln!("audit_live: {cases}: {e}");
        std::process::exit(2);
    });
    let state = Arc::new(AppState::new(
        vec![(backend.clone(), None)],
        30,
        86400,
        30,
        1,
        "appconf.yaml".into(),
        Vec::new(),
        ConvLogger::disabled(),
        65_536,
        512 * 1024 * 1024,
    ));
    let settings = AuditSettings {
        enabled: "full".into(),
        backend: backend.clone(),
        ..AuditSettings::default()
    };
    state.audit.apply(&settings);

    for (rid, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
            eprintln!("audit_live: line {}: {e}", rid + 1);
            std::process::exit(2);
        });
        let rid = rid as u64 + 1;
        let job = audit::Job {
            key: case["key"].as_str().unwrap_or("k").to_string(),
            rid,
            redacted: false,
            body: case["body"].to_string().into(),
            resp: case.get("resp").filter(|r| !r.is_null()).map(|r| r.to_string().into()),
        };
        audit::judge(&state, job).await;
        let flags = state.audit.flags_for(rid).unwrap_or_default();
        println!(
            "{}",
            serde_json::json!({ "name": case["name"], "flags": flags, "backend_down": state.audit.backend_down() })
        );
    }
}
