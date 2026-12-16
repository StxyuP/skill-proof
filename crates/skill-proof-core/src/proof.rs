//! Proof-contract execution-evidence evaluator.
//!
//! Port of the evaluator half of `skill_proof/_proof.py`: `ExecutionEvent`,
//! `GoalRun`, event-arg extractors, `evaluate_contract`, the claim
//! contradiction guard and `format_proof_report`. The parsing half lives in
//! `contract.rs`. `scripts/parity/proof_parity.py` checks the evaluator against
//! the Python oracle.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::contract::{ProofContract, ProofRequirement};
use crate::pycompat::{casefold, collapse_ws, py_str, py_truthy, str_or_empty, truncate_chars};

fn is_mutation_tool(tool: &str) -> bool {
    matches!(
        tool,
        "write_file"
            | "patch"
            | "edit"
            | "edit_file"
            | "write_to_file"
            | "replace_file_content"
            | "skill_manage"
    )
}

fn norm_id_str(value: &str) -> String {
    casefold(value.trim())
}

fn norm_id_opt(value: Option<&str>) -> String {
    casefold(value.unwrap_or("").trim())
}

fn norm_path(value: &str) -> String {
    casefold(&value.trim().replace('\\', "/"))
}

/// Python `s.lstrip("./")` — strips any leading `.` or `/` characters.
fn lstrip_dot_slash(s: &str) -> &str {
    s.trim_start_matches(|c| c == '.' || c == '/')
}

fn opt_display(value: Option<&str>) -> &str {
    value.unwrap_or("None")
}

fn default_trust() -> String {
    "runtime_observed".to_string()
}

fn default_run_status() -> String {
    "running".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionEvent {
    #[serde(default)]
    pub event_id: String,
    #[serde(default)]
    pub evidence_id: String,
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub run_id: String,
    #[serde(default = "default_trust")]
    pub trust: String,
    #[serde(default)]
    pub command: String,
}

impl Default for ExecutionEvent {
    fn default() -> ExecutionEvent {
        ExecutionEvent {
            event_id: String::new(),
            evidence_id: String::new(),
            call_id: String::new(),
            tool: String::new(),
            phase: String::new(),
            status: String::new(),
            exit_code: None,
            path: String::new(),
            run_id: String::new(),
            trust: default_trust(),
            command: String::new(),
        }
    }
}

impl ExecutionEvent {
    /// Positional constructor matching the Python dataclass's required fields.
    pub fn new(
        event_id: &str,
        evidence_id: &str,
        call_id: &str,
        tool: &str,
        phase: &str,
        status: &str,
    ) -> ExecutionEvent {
        ExecutionEvent {
            event_id: event_id.to_string(),
            evidence_id: evidence_id.to_string(),
            call_id: call_id.to_string(),
            tool: tool.to_string(),
            phase: phase.to_string(),
            status: status.to_string(),
            ..ExecutionEvent::default()
        }
    }

    pub fn with_exit_code(mut self, exit_code: i64) -> ExecutionEvent {
        self.exit_code = Some(exit_code);
        self
    }

    pub fn with_path(mut self, path: &str) -> ExecutionEvent {
        self.path = path.to_string();
        self
    }

    pub fn with_run_id(mut self, run_id: &str) -> ExecutionEvent {
        self.run_id = run_id.to_string();
        self
    }

    pub fn with_command(mut self, command: &str) -> ExecutionEvent {
        self.command = command.to_string();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalRun {
    pub run_id: String,
    pub session_id: String,
    pub skill: String,
    pub contract: ProofContract,
    #[serde(default)]
    pub turn_ids: Vec<String>,
    #[serde(default)]
    pub events: Vec<ExecutionEvent>,
    #[serde(default)]
    pub pending_calls: HashMap<String, ExecutionEvent>,
    #[serde(default)]
    pub unmatched_calls: Vec<String>,
    #[serde(default = "default_run_status")]
    pub status: String,
}

impl GoalRun {
    pub fn new(
        run_id: &str,
        session_id: &str,
        skill: &str,
        contract: ProofContract,
    ) -> GoalRun {
        GoalRun {
            run_id: run_id.to_string(),
            session_id: session_id.to_string(),
            skill: skill.to_string(),
            contract,
            turn_ids: Vec::new(),
            events: Vec::new(),
            pending_calls: HashMap::new(),
            unmatched_calls: Vec::new(),
            status: default_run_status(),
        }
    }
}

/// Extract a bounded target path string from tool args without content.
pub fn extract_event_path(args: Option<&Map<String, Value>>) -> String {
    let Some(args) = args else {
        return String::new();
    };
    for key in ["path", "file_path", "target_file", "filename"] {
        if let Some(Value::String(val)) = args.get(key) {
            let stripped = val.trim();
            if !stripped.is_empty() {
                let replaced = stripped.replace('\\', "/");
                let count = replaced.chars().count();
                if count <= 240 {
                    return replaced;
                }
                return replaced.chars().skip(count - 240).collect();
            }
        }
    }
    String::new()
}

/// Extract a bounded, whitespace-normalized command string from tool args.
pub fn extract_event_command(args: Option<&Map<String, Value>>, limit: usize) -> String {
    let Some(args) = args else {
        return String::new();
    };
    for key in ["command", "cmd", "script"] {
        if let Some(Value::String(val)) = args.get(key) {
            if !val.trim().is_empty() {
                return truncate_chars(&collapse_ws(val), limit);
            }
        }
    }
    String::new()
}

/// `extract_event_command` with the Python default `limit=300`.
pub fn extract_event_command_default(args: Option<&Map<String, Value>>) -> String {
    extract_event_command(args, 300)
}

fn parse_event_spec(spec: Option<&str>) -> (String, Option<String>) {
    let clean = norm_id_opt(spec);
    if let Some(idx) = clean.find(':') {
        let tool = clean[..idx].trim().to_string();
        let st = clean[idx + 1..].trim();
        return (
            tool,
            if st.is_empty() {
                None
            } else {
                Some(st.to_string())
            },
        );
    }
    (clean, None)
}

fn matches_event_spec(ev: &ExecutionEvent, spec: Option<&str>) -> bool {
    let (tool, wanted_status) = parse_event_spec(spec);
    if tool.is_empty() || norm_id_str(&ev.tool) != tool {
        return false;
    }
    if let Some(status) = wanted_status {
        return ev.phase == "post" && norm_id_str(&ev.status) == status;
    }
    ev.status != "blocked"
}

fn req_result(
    req: &ProofRequirement,
    status: &str,
    evidence_refs: Vec<String>,
    reason: String,
) -> Value {
    json!({
        "id": req.id,
        "description": req.description,
        "must_pass": req.must_pass,
        "status": status,
        "evidence_refs": evidence_refs,
        "reason": reason,
    })
}

fn eval_tool_result(req: &ProofRequirement, events: &[&ExecutionEvent]) -> Value {
    let tool = norm_id_opt(req.tool.as_deref());
    let mut post: Vec<&ExecutionEvent> = events
        .iter()
        .copied()
        .filter(|ev| ev.phase == "post" && norm_id_str(&ev.tool) == tool)
        .collect();
    if let Some(command_contains) = req.command_contains.as_deref().filter(|s| !s.is_empty()) {
        let needle = casefold(command_contains);
        post.retain(|ev| casefold(&ev.command).contains(&needle));
        if post.is_empty() {
            return req_result(
                req,
                "unverified",
                Vec::new(),
                format!(
                    "No '{tool}' execution observed matching command '{command_contains}'"
                ),
            );
        }
    }
    if post.is_empty() {
        return req_result(
            req,
            "unverified",
            Vec::new(),
            format!("No execution result observed for tool '{tool}'"),
        );
    }
    let refs: Vec<String> = post.iter().map(|ev| ev.evidence_id.clone()).collect();
    if let Some(expected) = req.expected_exit_code {
        let matched_ok: Vec<&ExecutionEvent> = post
            .iter()
            .copied()
            .filter(|ev| ev.status == "success" && ev.exit_code == Some(expected))
            .collect();
        if !matched_ok.is_empty() {
            return req_result(
                req,
                "verified",
                matched_ok
                    .iter()
                    .map(|ev| ev.evidence_id.clone())
                    .collect(),
                format!("{tool} exited {expected}"),
            );
        }
        let explicit_fail: Vec<&ExecutionEvent> = post
            .iter()
            .copied()
            .filter(|ev| {
                ev.status == "failed"
                    || matches!(ev.exit_code, Some(code) if code != expected)
            })
            .collect();
        if !explicit_fail.is_empty() {
            return req_result(
                req,
                "failed",
                explicit_fail
                    .iter()
                    .map(|ev| ev.evidence_id.clone())
                    .collect(),
                format!("{tool} failed or exited non-matching code"),
            );
        }
        return req_result(
            req,
            "unverified",
            refs,
            format!("{tool} succeeded without observed exit_code"),
        );
    }

    let ok: Vec<&ExecutionEvent> = post
        .iter()
        .copied()
        .filter(|ev| ev.status == "success")
        .collect();
    if !ok.is_empty() {
        return req_result(
            req,
            "verified",
            ok.iter().map(|ev| ev.evidence_id.clone()).collect(),
            format!("{tool} completed successfully"),
        );
    }
    let failed: Vec<&ExecutionEvent> = post
        .iter()
        .copied()
        .filter(|ev| ev.status == "failed")
        .collect();
    let status = if failed.is_empty() {
        "unverified"
    } else {
        "failed"
    };
    let reason = if failed.is_empty() {
        format!("{tool} outcome unknown")
    } else {
        format!("{tool} execution failed")
    };
    req_result(req, status, refs, reason)
}

fn eval_event_order(req: &ProofRequirement, events: &[&ExecutionEvent]) -> Value {
    let before_spec = req.before.as_deref();
    let after_spec = req.after.as_deref();
    let before_matches: Vec<(usize, &ExecutionEvent)> = events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| {
            if matches_event_spec(ev, before_spec) {
                Some((i, *ev))
            } else {
                None
            }
        })
        .collect();
    let after_matches: Vec<(usize, &ExecutionEvent)> = events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| {
            if matches_event_spec(ev, after_spec) {
                Some((i, *ev))
            } else {
                None
            }
        })
        .collect();
    if before_matches.is_empty() && after_matches.is_empty() {
        return req_result(
            req,
            "unverified",
            Vec::new(),
            format!(
                "Neither '{}' nor '{}' observed",
                opt_display(before_spec),
                opt_display(after_spec)
            ),
        );
    }
    if !after_matches.is_empty() && before_matches.is_empty() {
        return req_result(
            req,
            "failed",
            after_matches.iter().map(|(_, ev)| ev.evidence_id.clone()).collect(),
            format!(
                "'{}' occurred before '{}' was satisfied",
                opt_display(after_spec),
                opt_display(before_spec)
            ),
        );
    }
    if !before_matches.is_empty() && after_matches.is_empty() {
        return req_result(
            req,
            "unverified",
            before_matches
                .iter()
                .map(|(_, ev)| ev.evidence_id.clone())
                .collect(),
            format!(
                "Waiting for '{}' after '{}'",
                opt_display(after_spec),
                opt_display(before_spec)
            ),
        );
    }
    let (first_before_idx, first_before_ev) = before_matches[0];
    let (first_after_idx, first_after_ev) = after_matches[0];
    if first_before_idx < first_after_idx {
        return req_result(
            req,
            "verified",
            vec![
                first_before_ev.evidence_id.clone(),
                first_after_ev.evidence_id.clone(),
            ],
            format!("{} -> {}", first_before_ev.event_id, first_after_ev.event_id),
        );
    }
    req_result(
        req,
        "failed",
        vec![
            first_after_ev.evidence_id.clone(),
            first_before_ev.evidence_id.clone(),
        ],
        format!(
            "Order violated: {} occurred before {}",
            first_after_ev.event_id, first_before_ev.event_id
        ),
    )
}

pub fn path_matches(target: &str, observed: &str) -> bool {
    let t_owned = norm_path(target);
    let o_owned = norm_path(observed);
    let t = lstrip_dot_slash(&t_owned);
    let o = lstrip_dot_slash(&o_owned);
    if t.is_empty() || o.is_empty() {
        return false;
    }
    if t.ends_with('/') {
        return format!("/{o}").contains(&format!("/{t}")) || o.starts_with(t);
    }
    o == t || o.ends_with(&format!("/{t}")) || o.split('/').any(|seg| seg == t)
}

fn eval_artifact_diff(req: &ProofRequirement, events: &[&ExecutionEvent]) -> Value {
    let target = req.path.as_deref().unwrap_or("");
    let mutations: Vec<&ExecutionEvent> = events
        .iter()
        .copied()
        .filter(|ev| {
            ev.phase == "post"
                && is_mutation_tool(&norm_id_str(&ev.tool))
                && !ev.path.is_empty()
        })
        .collect();
    let matching: Vec<&ExecutionEvent> = mutations
        .into_iter()
        .filter(|ev| path_matches(target, &ev.path))
        .collect();
    let ok: Vec<&ExecutionEvent> = matching
        .iter()
        .copied()
        .filter(|ev| ev.status == "success")
        .collect();
    if !ok.is_empty() {
        return req_result(
            req,
            "verified",
            ok.iter().map(|ev| ev.evidence_id.clone()).collect(),
            format!("Modified path matching '{target}'"),
        );
    }
    let failed: Vec<&ExecutionEvent> = matching
        .iter()
        .copied()
        .filter(|ev| ev.status == "failed")
        .collect();
    if !failed.is_empty() {
        return req_result(
            req,
            "failed",
            failed.iter().map(|ev| ev.evidence_id.clone()).collect(),
            format!("Modification failed for '{target}'"),
        );
    }
    req_result(
        req,
        "unverified",
        Vec::new(),
        format!("No verified modification observed matching '{target}'"),
    )
}

fn result_status(r: &Value) -> &str {
    r.get("status").and_then(|v| v.as_str()).unwrap_or("")
}

/// Deterministically evaluate a ProofContract against runtime ExecutionEvents.
pub fn evaluate_contract(
    contract: &ProofContract,
    events: &[ExecutionEvent],
    run_id: &str,
    unmatched_calls: &[String],
) -> Value {
    // Stale Evidence Guard: ignore events stamped with a different run_id.
    let scoped_events: Vec<&ExecutionEvent> = events
        .iter()
        .filter(|ev| {
            run_id.is_empty() || ev.run_id.is_empty() || ev.run_id.as_str() == run_id
        })
        .collect();

    let mut results: Vec<Value> = Vec::new();
    for req in &contract.requirements {
        let value = match req.verifier.as_str() {
            "tool_result" => eval_tool_result(req, &scoped_events),
            "event_order" => eval_event_order(req, &scoped_events),
            "artifact_diff" => eval_artifact_diff(req, &scoped_events),
            _ => req_result(
                req,
                "unverified",
                Vec::new(),
                format!("Unsupported verifier '{}'", req.verifier),
            ),
        };
        results.push(value);
    }

    let total = results.len();
    let verified_count = results
        .iter()
        .filter(|r| result_status(r) == "verified")
        .count();
    let must_reqs: Vec<&Value> = results
        .iter()
        .filter(|r| {
            r.get("must_pass")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .collect();
    let unmatched_list: Vec<String> = unmatched_calls
        .iter()
        .filter(|item| !item.is_empty())
        .cloned()
        .collect();

    let verdict = if results.is_empty() {
        "NEEDS_REVIEW"
    } else if must_reqs.iter().any(|r| result_status(r) == "failed") {
        "FAIL"
    } else if !unmatched_list.is_empty() {
        "NEEDS_REVIEW"
    } else if must_reqs.iter().all(|r| result_status(r) == "verified")
        && verified_count == total
    {
        "PASS"
    } else if !must_reqs.is_empty() && must_reqs.iter().all(|r| result_status(r) == "verified") {
        "PASS"
    } else {
        "NEEDS_REVIEW"
    };

    let mut payload = Map::new();
    payload.insert(
        "schema_version".to_string(),
        Value::String("skill-proof.proof.v1".to_string()),
    );
    payload.insert("skill".to_string(), Value::String(contract.skill.clone()));
    payload.insert("verdict".to_string(), Value::String(verdict.to_string()));
    payload.insert("verified_count".to_string(), json!(verified_count));
    payload.insert("total_count".to_string(), json!(total));
    payload.insert("requirements".to_string(), Value::Array(results));
    if !run_id.is_empty() {
        payload.insert("run_id".to_string(), Value::String(run_id.to_string()));
    }
    if !unmatched_list.is_empty() {
        payload.insert("unmatched_calls".to_string(), json!(unmatched_list));
    }
    Value::Object(payload)
}

/// `evaluate_contract` with the Python defaults `run_id=""` and no unmatched calls.
pub fn evaluate_contract_default(contract: &ProofContract, events: &[ExecutionEvent]) -> Value {
    evaluate_contract(contract, events, "", &[])
}

fn positive_claim_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            "(?i)(?:",
            r"\ball\s+tests?\s+pass(?:ed)?\b|",
            r"\btests?\s+pass(?:ed)?\b|",
            r"\ball\s+checks?\s+pass(?:ed)?\b|",
            r"\b(?:bug|issue)\s+(?:is\s+)?fixed\b|",
            r"\bfixed\s+the\s+(?:bug|issue)\b|",
            r"\bcompleted\s+successfully\b|",
            r"\bverified\s+(?:working|passing|fixed)\b|",
            "ทดสอบผ่าน(?:หมด)?|",
            "ผ่านหมด(?:แล้ว)?|",
            "แก้(?:ไข)?(?:บั๊ก|ปัญหา)?เรียบร้อย|",
            "แก้เสร็จ(?:แล้ว)?|",
            "ยืนยันแล้วว่าผ่าน",
            ")"
        ))
        .expect("positive claim regex")
    })
}

fn negation_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            "(?i)(?:",
            r"\b(?:not|never|no|didn't|did\s+not|cannot|can't|unable\s+to|fail(?:ed|ing)?)\b|",
            "ยังไม่|ไม่ได้|ไม่ผ่าน|ล้มเหลว",
            ")"
        ))
        .expect("negation regex")
    })
}

/// Check whether agent completion claims contradict observed ProofContract verdict.
pub fn check_claim_contradiction(response_text: &str, proof_report: Option<&Value>) -> Value {
    let report = match proof_report {
        Some(Value::Object(map)) if !map.is_empty() => map,
        _ => {
            return json!({
                "checked": false,
                "claimed_success": false,
                "contradicted": false,
                "reason": "",
            })
        }
    };

    let clauses: Vec<&str> = response_text
        .split(|c: char| matches!(c, '.' | '\n' | ';' | '!' | '?'))
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .collect();
    let claimed = clauses
        .iter()
        .any(|c| positive_claim_re().is_match(c) && !negation_re().is_match(c));
    let verdict = match report.get("verdict") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => "NEEDS_REVIEW".to_string(),
    };
    if !claimed || verdict == "PASS" {
        return json!({
            "checked": true,
            "claimed_success": claimed,
            "contradicted": false,
            "reason": "",
        });
    }

    let reqs: &[Value] = match report.get("requirements") {
        Some(Value::Array(items)) => items.as_slice(),
        _ => &[],
    };
    if verdict == "FAIL" {
        let mut ids: Vec<String> = Vec::new();
        let mut refs: Vec<Value> = Vec::new();
        for r in reqs {
            let Some(obj) = r.as_object() else { continue };
            if obj.get("status").and_then(|v| v.as_str()) != Some("failed") {
                continue;
            }
            let id = str_or_empty(obj.get("id"));
            ids.push(if id.is_empty() {
                "unknown".to_string()
            } else {
                id
            });
            if let Some(evidence) = obj.get("evidence_refs") {
                if py_truthy(evidence) {
                    match evidence {
                        Value::Array(items) => refs.extend(items.iter().cloned()),
                        Value::String(s) => refs.extend(
                            s.chars()
                                .map(|ch| Value::String(ch.to_string())),
                        ),
                        Value::Object(map) => refs.extend(
                            map.keys().map(|k| Value::String(k.clone())),
                        ),
                        _ => {}
                    }
                }
            }
        }
        let ids_text = if ids.is_empty() {
            "FAIL".to_string()
        } else {
            ids.join(", ")
        };
        return json!({
            "checked": true,
            "claimed_success": true,
            "contradicted": true,
            "reason": format!("Claim contradicted by failed proof: {ids_text}"),
            "contradicted_requirements": ids,
            "evidence_refs": refs,
        });
    }

    let mut missing: Vec<String> = Vec::new();
    for r in reqs {
        let Some(obj) = r.as_object() else { continue };
        if obj.get("status").and_then(|v| v.as_str()) == Some("verified") {
            continue;
        }
        let id = str_or_empty(obj.get("id"));
        missing.push(if id.is_empty() {
            "unknown".to_string()
        } else {
            id
        });
    }
    let missing_text = if missing.is_empty() {
        "none".to_string()
    } else {
        missing.join(", ")
    };
    json!({
        "checked": true,
        "claimed_success": true,
        "contradicted": true,
        "reason": format!("Claim unsubstantiated ({verdict}; unverified: {missing_text})"),
        "contradicted_requirements": missing,
        "evidence_refs": [],
    })
}

fn value_or_default(map: &Map<String, Value>, key: &str, default: &str) -> String {
    match map.get(key) {
        Some(v) => py_str(v),
        None => default.to_string(),
    }
}

fn value_or_none_str(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(v) => py_str(v),
        None => "None".to_string(),
    }
}

/// Format a human-readable Proof Report from a turn receipt.
pub fn format_proof_report(receipt: &Map<String, Value>) -> String {
    let proof = match receipt.get("proof") {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    };
    let Some(proof) = proof else {
        let sel = match receipt.get("selected") {
            Some(Value::Object(map)) => Some(map),
            _ => None,
        };
        let skill_name = sel
            .and_then(|m| m.get("name"))
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "none".to_string());
        let compliance = value_or_default(receipt, "compliance", "unassessed");
        let verification = value_or_default(receipt, "verification", "unverified");
        return format!(
            "Skill Proof Report — skill={skill_name} | compliance={compliance} | verification={verification}\nNo proof_contract attached to this turn."
        );
    };

    let skill = proof
        .get("skill")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "unknown".to_string());
    let mut header_meta = format!("Skill: {skill}");
    if let Some(run_id) = proof.get("run_id") {
        if py_truthy(run_id) {
            let turn_count = value_or_default(proof, "turn_count", "1");
            header_meta.push_str(&format!(
                " | Run: {} (turns: {})",
                py_str(run_id),
                turn_count
            ));
        }
    }
    let verdict = value_or_default(proof, "verdict", "NEEDS_REVIEW");
    let verified_count = value_or_default(proof, "verified_count", "0");
    let total_count = value_or_default(proof, "total_count", "0");
    let mut lines: Vec<String> = vec![
        "GOAL / SKILL EXECUTION REPORT".to_string(),
        format!("Verdict: {verdict} ({verified_count} / {total_count} requirements verified)"),
        header_meta,
        String::new(),
    ];
    if let Some(Value::Array(reqs)) = proof.get("requirements") {
        for req in reqs {
            let Some(req) = req.as_object() else {
                continue;
            };
            let refs_text = match req.get("evidence_refs") {
                Some(Value::Array(items)) if !items.is_empty() => {
                    let joined = items.iter().map(py_str).collect::<Vec<_>>().join(", ");
                    if joined.is_empty() {
                        "none".to_string()
                    } else {
                        joined
                    }
                }
                _ => "none".to_string(),
            };
            let status = match req.get("status") {
                Some(v) => py_str(v).to_uppercase(),
                None => "UNVERIFIED".to_string(),
            };
            let id = value_or_none_str(req, "id");
            let description = value_or_none_str(req, "description");
            lines.push(format!("- [{status}] {id}: {description}"));
            let reason = value_or_none_str(req, "reason");
            lines.push(format!("  Evidence: {refs_text} — {reason}"));
        }
    }
    if let Some(Value::Array(items)) = proof.get("unmatched_calls") {
        if !items.is_empty() {
            let joined = items.iter().map(py_str).collect::<Vec<_>>().join(", ");
            lines.push(format!("\nUnmatched concurrent calls: {joined}"));
        }
    }
    if let Some(Value::Object(claim_check)) = receipt.get("claim_check") {
        if claim_check
            .get("contradicted")
            .map(py_truthy)
            .unwrap_or(false)
        {
            let reason = value_or_none_str(claim_check, "reason");
            lines.push(format!("\nClaim Check: CONTRADICTED — {reason}"));
        }
    }
    lines.join("\n")
}
