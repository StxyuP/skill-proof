//! Differential dump for the proof-contract evaluator.
//!
//! Reads a JSON array of
//! `{"contract": <any>, "events": [...], "run_id": "...", "unmatched_calls": [...]}`
//! from stdin (run_id and unmatched_calls optional) and writes a JSON array of
//! `evaluate_contract` payloads to stdout, for comparison against the Python
//! oracle.

use serde_json::Value;
use skill_proof_core::contract::parse_contract;
use skill_proof_core::proof::{evaluate_contract, ExecutionEvent};

fn main() {
    let input = std::io::read_to_string(std::io::stdin()).expect("stdin");
    let scenarios: Vec<Value> = serde_json::from_str(&input).expect("json array on stdin");
    let mut out = Vec::new();
    for scenario in scenarios {
        let contract_raw = scenario.get("contract").cloned().unwrap_or(Value::Null);
        let contract = parse_contract(&contract_raw, "");
        let events: Vec<ExecutionEvent> = scenario
            .get("events")
            .cloned()
            .map(|v| serde_json::from_value(v).expect("events array"))
            .unwrap_or_default();
        let run_id = scenario
            .get("run_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let unmatched_calls: Vec<String> = scenario
            .get("unmatched_calls")
            .cloned()
            .map(|v| serde_json::from_value(v).expect("unmatched_calls array"))
            .unwrap_or_default();
        out.push(evaluate_contract(
            &contract,
            &events,
            run_id,
            &unmatched_calls,
        ));
    }
    println!("{}", serde_json::to_string(&out).expect("serialize"));
}
