//! Differential dump for proof-contract parsing.
//!
//! Reads a JSON array of `{"skill": "...", "raw": <any>}` from stdin and writes
//! a JSON array of `{"contract": {...}, "error": <string|null>}` to stdout,
//! with every ProofRequirement field present (nulls included) so it compares
//! directly against Python's dataclass asdict output.

use serde_json::{json, Value};
use skill_proof_core::contract::{parse_contract_with_diagnostic, ProofRequirement};

fn req_json(r: &ProofRequirement) -> Value {
    json!({
        "id": r.id,
        "description": r.description,
        "verifier": r.verifier,
        "must_pass": r.must_pass,
        "tool": r.tool,
        "expected_exit_code": r.expected_exit_code,
        "before": r.before,
        "after": r.after,
        "path": r.path,
        "command_contains": r.command_contains,
    })
}

fn main() {
    let input = std::io::read_to_string(std::io::stdin()).expect("stdin");
    let items: Vec<Value> = serde_json::from_str(&input).expect("json array on stdin");
    let mut out = Vec::new();
    for item in items {
        let skill = item.get("skill").and_then(|v| v.as_str()).unwrap_or("");
        let raw = item.get("raw").cloned().unwrap_or(Value::Null);
        let (contract, err) = parse_contract_with_diagnostic(&raw, skill);
        out.push(json!({
            "contract": {
                "schema_version": contract.schema_version,
                "skill": contract.skill,
                "requirements": contract.requirements.iter().map(req_json).collect::<Vec<_>>(),
            },
            "error": err,
        }));
    }
    println!("{}", serde_json::to_string(&out).expect("serialize"));
}
