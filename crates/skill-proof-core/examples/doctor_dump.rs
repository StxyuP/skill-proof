//! Differential dump for the doctor layer.
//!
//! Reads an optional JSON object from stdin:
//!   {"roots": {"agents": "C:/...", "hermes": "C:/..."},  // optional
//!    "vault_dir": "C:/...",                             // optional
//!    "audit_path": "C:/..."}                            // optional
//! and writes the doctor report JSON to stdout. Missing/null fields fall back
//! to the same defaults as Python's `doctor.run_doctor()` (detected agent
//! roots, canonical vault, resolved audit path). An empty stdin is `{}`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;
use skill_proof_core::doctor::run_doctor;

fn main() {
    let input = std::io::read_to_string(std::io::stdin()).unwrap_or_default();
    let request: Value = if input.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&input).expect("json object on stdin")
    };

    let roots: Option<BTreeMap<String, PathBuf>> = match request.get("roots") {
        Some(Value::Object(map)) => Some(
            map.iter()
                .map(|(root_id, path)| {
                    (
                        root_id.clone(),
                        PathBuf::from(path.as_str().expect("root path string")),
                    )
                })
                .collect(),
        ),
        _ => None,
    };
    let vault_dir = request
        .get("vault_dir")
        .and_then(|value| value.as_str())
        .map(PathBuf::from);
    let audit_path = request
        .get("audit_path")
        .and_then(|value| value.as_str())
        .map(PathBuf::from);

    let report = run_doctor(roots.as_ref(), vault_dir.as_deref(), audit_path.as_deref());
    println!("{}", serde_json::to_string(&report).expect("serialize"));
}
