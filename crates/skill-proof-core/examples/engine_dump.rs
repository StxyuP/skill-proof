//! Differential dump for SkillProofEngine: scripted steps in, JSON steps out.
//!
//! stdin: {"roots": {...}, "steps": [...]}
//! Step ops: begin_turn, receipt, guard_tool, observe_tool_result, finish_turn.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{json, Map, Value};
use skill_proof_core::engine::{EngineOptions, SkillProofEngine};

fn str_field(step: &Map<String, Value>, key: &str) -> String {
    step.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn str_set(step: &Map<String, Value>, key: &str) -> Option<BTreeSet<String>> {
    step.get(key).and_then(|v| v.as_array()).map(|items| {
        items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect()
    })
}

fn map_field(step: &Map<String, Value>, key: &str) -> Option<Map<String, Value>> {
    step.get(key).and_then(|v| v.as_object()).cloned()
}

fn main() {
    let input = std::io::read_to_string(std::io::stdin()).expect("stdin");
    let request: Value = serde_json::from_str(&input).expect("json request");
    let mut roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (id, path) in request
        .get("roots")
        .and_then(|v| v.as_object())
        .expect("roots object")
    {
        roots.insert(id.clone(), PathBuf::from(path.as_str().expect("root path")));
    }
    let engine = SkillProofEngine::new(roots, EngineOptions::default());
    let steps = request
        .get("steps")
        .and_then(|v| v.as_array())
        .expect("steps array");
    let mut out = Vec::new();
    for step in steps {
        let step = step.as_object().expect("step object");
        let result = match str_field(step, "op").as_str() {
            "begin_turn" => {
                let turn = engine.begin_turn(
                    &str_field(step, "turn_id"),
                    &str_field(step, "session_id"),
                    &str_field(step, "task_id"),
                    &str_field(step, "query"),
                    str_set(step, "available_names").as_ref(),
                    step.get("availability_error").and_then(|v| v.as_bool()).unwrap_or(false),
                    step.get("contract"),
                );
                let selection = &turn.selection;
                json!({
                    "status": selection.status,
                    "reason": selection.reason,
                    "selected": selection.selected.as_ref().map(|c| &c.skill.name),
                    "score": selection.selected.as_ref().map(|c| c.score),
                    "explicit": selection.explicit,
                    "required": selection.required,
                    "context": turn.context,
                })
            }
            "receipt" => Value::Object(engine.receipt(
                Some(&str_field(step, "turn_id")),
                None,
                None,
            )),
            "guard_tool" => {
                let g = engine.guard_tool(
                    Some(&str_field(step, "turn_id")),
                    &str_field(step, "session_id"),
                    &str_field(step, "task_id"),
                    &str_field(step, "tool_name"),
                    &str_field(step, "tool_call_id"),
                    map_field(step, "args").as_ref(),
                );
                json!({"allowed": g.allowed, "reason": g.reason, "message": g.message})
            }
            "observe_tool_result" => json!(engine.observe_tool_result(
                Some(&str_field(step, "turn_id")),
                &str_field(step, "session_id"),
                &str_field(step, "task_id"),
                &str_field(step, "tool_name"),
                map_field(step, "args").as_ref(),
                step.get("result").unwrap_or(&Value::Null),
                step.get("status").and_then(|v| v.as_str()),
                &str_field(step, "tool_call_id"),
                step.get("error_type").and_then(|v| v.as_str()),
            )),
            "finish_turn" => Value::Object(engine.finish_turn(&str_field(step, "turn_id"))),
            other => json!({"error": format!("unknown op {other}")}),
        };
        out.push(result);
    }
    println!("{}", serde_json::to_string(&out).expect("serialize"));
}
