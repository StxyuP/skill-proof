//! Native Antigravity lifecycle hook handler (SessionStart, PreInvocation, PostToolUse, Stop).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use skill_proof_core::candidates::{
    extract_signals_from_receipt, now_unix_secs, record_signal, DEFAULT_MIN_RECURRENCE,
};
use skill_proof_core::catalog::{canonical_vault_root, detect_agent_roots};
use skill_proof_core::doctor::run_doctor;
use skill_proof_core::engine::{EngineOptions, SkillProofEngine};

const AUDIT_LIMIT: usize = 2000;
const MAX_OBSERVED_TOOLS: usize = 24;
const GENERIC_AGY_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "edit_file",
    "write_file",
    "run_command",
    "replace_file_content",
    "multi_replace_file_content",
];

/// Execute one AGY hook event from stdin JSON and print strict protojson to stdout.
pub fn run(event: &str) {
    if std::env::var("SKILL_PROOF_AGY_DISABLE").as_deref() == Ok("1") {
        emit_default(event);
        return;
    }
    let payload = read_stdin_json();
    let result = match event {
        "session-start" => handle_session_start(),
        "pre-invocation" => handle_pre_invocation(&payload),
        "post-tool-use" => handle_post_tool_use(&payload),
        "stop" => handle_stop(&payload),
        _ => {
            emit_default(event);
            return;
        }
    };
    println!(
        "{}",
        serde_json::to_string(&result).unwrap_or_else(|_| default_json(event).to_string())
    );
}

fn default_json(event: &str) -> Value {
    if event == "stop" {
        json!({"decision": "stop"})
    } else {
        json!({})
    }
}

fn emit_default(event: &str) {
    println!("{}", default_json(event));
}

fn read_stdin_json() -> Map<String, Value> {
    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn data_dir() -> PathBuf {
    for key in ["SKILL_PROOF_DATA_DIR", "PLUGIN_DATA"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let _ = fs::create_dir_all(&p);
                return p;
            }
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let p = home
        .join(".gemini")
        .join("antigravity")
        .join("plugin_data")
        .join("skill-proof");
    let _ = fs::create_dir_all(&p);
    p
}

fn candidates_path() -> PathBuf {
    data_dir().join("candidates.json")
}

fn audit_path() -> PathBuf {
    data_dir().join("audit.jsonl")
}

fn session_file(conv_id: &str) -> PathBuf {
    let safe: String = conv_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    let name = if safe.is_empty() {
        "default".to_string()
    } else {
        safe
    };
    let dir = data_dir().join("sessions");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!("{name}.json"))
}

fn atomic_write(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp-{nonce}-{}", std::process::id()));
    fs::write(&tmp, content.as_bytes())?;
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::copy(&tmp, path);
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

fn load_json_map(path: &Path) -> Option<Map<String, Value>> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.as_object().cloned())
}

fn sha256_hex(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

fn extract_skill_from_args(args: Option<&Map<String, Value>>) -> Option<String> {
    let obj = args?;
    for key in ["Path", "AbsolutePath", "TargetFile", "path"] {
        let Some(val) = obj.get(key).and_then(|v| v.as_str()) else {
            continue;
        };
        let norm = val.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if !lower.ends_with("/skill.md") {
            continue;
        }
        let mut parts = norm.rsplit('/');
        let _file = parts.next()?;
        let dir = parts.next()?;
        if !dir.is_empty() {
            return Some(dir.to_string());
        }
    }
    None
}

fn min_recurrence() -> u32 {
    std::env::var("SKILL_PROOF_MIN_RECURRENCE")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n.max(1))
        .unwrap_or(DEFAULT_MIN_RECURRENCE)
}

fn pending_candidates_count(path: &Path, min_rec: u32) -> usize {
    let entries = skill_proof_core::candidates::list_candidates(path, false);
    entries
        .into_iter()
        .filter(|e| e.severity == "blocker" || e.recurrence >= min_rec)
        .count()
}

fn is_generic_no_match_noise(sig: &skill_proof_core::candidates::SignalInput) -> bool {
    if sig.kind != "repeated_no_match" {
        return false;
    }
    let parts: Vec<&str> = sig.signature.split('+').filter(|p| !p.is_empty()).collect();
    !parts.is_empty() && parts.iter().all(|t| GENERIC_AGY_TOOLS.contains(t))
}

fn handle_session_start() -> Value {
    let roots: BTreeMap<String, PathBuf> = detect_agent_roots(None, None, None, None)
        .into_iter()
        .collect();
    let vault = canonical_vault_root(None);
    let doctor = run_doctor(Some(&roots), Some(&vault), Some(&audit_path()));

    let mut lines: Vec<String> = Vec::new();
    let mut fails: Vec<String> = Vec::new();
    let mut warns: Vec<String> = Vec::new();
    for check in &doctor.checks {
        if check.status == "fail" {
            fails.push(check.id.clone());
        } else if check.status == "warn" {
            warns.push(check.id.clone());
        }
    }
    if doctor.status == "fail" || !fails.is_empty() {
        let warn_part = if warns.is_empty() {
            String::new()
        } else {
            format!(" warn=[{}]", warns.join(", "))
        };
        lines.push(format!(
            "[Skill Proof] doctor={}: fail=[{}]{} — run `skill-proof doctor` to inspect.",
            doctor.status,
            fails.join(", "),
            warn_part
        ));
    }
    let pending = pending_candidates_count(&candidates_path(), min_recurrence());
    if pending > 0 {
        lines.push(format!(
            "[Skill Proof] {pending} pending Curator proposal(s) — use `skill_proof_ctl.py candidates` to review."
        ));
    }
    if lines.is_empty() {
        json!({})
    } else {
        json!({"injectSteps": [{"systemMessage": {"systemMessage": lines.join("\n")}}]})
    }
}

fn handle_pre_invocation(payload: &Map<String, Value>) -> Value {
    let inv_num = payload
        .get("invocationNum")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if inv_num != 0 {
        return json!({});
    }
    let query = payload
        .get("lastUserInput")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if query.chars().count() < 6 {
        return json!({});
    }
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    let now = now_unix_secs();
    let turn_id = format!("agy-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0) & 0xffff_ffff_ffff);

    let roots: BTreeMap<String, PathBuf> = detect_agent_roots(None, None, None, None)
        .into_iter()
        .collect();
    let mut opts = EngineOptions::default();
    if let Ok(m) = std::env::var("SKILL_PROOF_MODE") {
        if !m.trim().is_empty() {
            opts.mode = m;
        }
    }
    opts.telemetry_enabled = false;
    let engine = SkillProofEngine::new(roots, opts);
    let turn = engine.begin_turn(&turn_id, conv_id, conv_id, query, None, false, None);
    let sel = &turn.selection;
    let selected = sel
        .selected
        .as_ref()
        .map(|c| c.skill.name.clone())
        .unwrap_or_default();
    let score = sel.selected.as_ref().map(|c| c.score);

    let state = json!({
        "turn_id": turn_id,
        "conversation_id": conv_id,
        "query_sha256": &sha256_hex(query)[..16],
        "status": sel.status,
        "selected": selected,
        "score": score,
        "reason": sel.reason,
        "required": sel.required,
        "loaded_skills": [],
        "observed_tools": [],
        "tool_errors": [],
        "started_at": now,
    });
    let _ = atomic_write(
        &session_file(conv_id),
        &serde_json::to_string(&state).unwrap_or_else(|_| "{}".to_string()),
    );

    if sel.status == "selected" && !selected.is_empty() {
        let score_str = score
            .map(|s| format!("{s:.2}"))
            .unwrap_or_else(|| "?".to_string());
        let msg = format!(
            "[Skill Proof] Matched skill `{selected}` (score={score_str}). Read its SKILL.md before executing if relevant."
        );
        json!({"injectSteps": [{"systemMessage": {"systemMessage": msg}}]})
    } else {
        json!({})
    }
}

fn handle_post_tool_use(payload: &Map<String, Value>) -> Value {
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    let sf = session_file(conv_id);
    let Some(mut state) = load_json_map(&sf) else {
        return json!({});
    };
    let tc = payload.get("toolCall").and_then(|v| v.as_object());
    let tname = tc
        .and_then(|t| t.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let targs = tc.and_then(|t| t.get("args")).and_then(|v| v.as_object());
    let err = payload
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let mut changed = false;
    if !tname.is_empty() {
        let mut tools: Vec<Value> = state
            .get("observed_tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let already = tools.iter().any(|v| v.as_str() == Some(tname));
        if !already && tools.len() < MAX_OBSERVED_TOOLS {
            tools.push(json!(tname));
            state.insert("observed_tools".to_string(), Value::Array(tools));
            changed = true;
        }
    }
    if matches!(tname, "read_file" | "view_file") {
        if let Some(skill) = extract_skill_from_args(targs) {
            let mut loaded: Vec<Value> = state
                .get("loaded_skills")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if !loaded.iter().any(|v| v.as_str() == Some(skill.as_str())) {
                loaded.push(json!(skill));
                state.insert("loaded_skills".to_string(), Value::Array(loaded));
                changed = true;
            }
        }
    }
    if !err.is_empty() {
        let mut errs: Vec<Value> = state
            .get("tool_errors")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if errs.len() < 10 {
            let snippet: String = err.chars().take(160).collect();
            errs.push(json!({"tool": tname, "error": snippet}));
            state.insert("tool_errors".to_string(), Value::Array(errs));
            changed = true;
        }
    }
    if changed {
        let _ = atomic_write(
            &sf,
            &serde_json::to_string(&Value::Object(state)).unwrap_or_else(|_| "{}".to_string()),
        );
    }
    json!({})
}

fn append_audit(mut entry: Map<String, Value>) {
    let ap = audit_path();
    let mut lines: Vec<String> = fs::read_to_string(&ap)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect();
    let prev_sha = lines
        .last()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v.get("sha256").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();
    entry.insert("ts".to_string(), json!(now_unix_secs()));
    entry.insert("prev_sha256".to_string(), json!(prev_sha));
    let canonical = serde_json::to_string(&Value::Object(entry.clone())).unwrap_or_default();
    let digest = sha256_hex(&canonical);
    entry.insert("sha256".to_string(), json!(digest));
    lines.push(serde_json::to_string(&Value::Object(entry)).unwrap_or_default());
    if lines.len() > AUDIT_LIMIT {
        let keep_from = lines.len() - AUDIT_LIMIT;
        lines = lines.split_off(keep_from);
    }
    let _ = atomic_write(&ap, &(lines.join("\n") + "\n"));
}

fn handle_stop(payload: &Map<String, Value>) -> Value {
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    let sf = session_file(conv_id);
    let Some(state) = load_json_map(&sf) else {
        return json!({"decision": "stop"});
    };
    let turn_id = state
        .get("turn_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let status = state
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("no_match");
    let selected = state
        .get("selected")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let loaded: Vec<Value> = state
        .get("loaded_skills")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let observed: Vec<Value> = state
        .get("observed_tools")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let err_count = state
        .get("tool_errors")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let required = state
        .get("required")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let selected_loaded = !selected.is_empty()
        && loaded.iter().any(|v| v.as_str() == Some(selected));
    let missed_load = !selected.is_empty() && required && !selected_loaded;
    let ignored_nudge = !selected.is_empty() && !selected_loaded;
    let unmatched_load = selected.is_empty() && !loaded.is_empty();

    let mut receipt = Map::new();
    receipt.insert("turn_id".to_string(), json!(turn_id));
    receipt.insert("decision".to_string(), json!({"status": status}));
    receipt.insert("evidence".to_string(), json!({"observed_tools": observed}));
    receipt.insert(
        "compliance".to_string(),
        json!(if missed_load { "failed" } else { "passed" }),
    );
    receipt.insert(
        "compliance_reasons".to_string(),
        if missed_load {
            json!(["selected_skill_not_loaded"])
        } else {
            json!([])
        },
    );
    if !selected.is_empty() {
        receipt.insert("selected".to_string(), json!({"name": selected}));
    }

    let cpath = candidates_path();
    let now = now_unix_secs();
    let signals: Vec<_> = extract_signals_from_receipt(&receipt, None)
        .into_iter()
        .filter(|sig| !is_generic_no_match_noise(sig))
        .collect();
    let recorded_signals = signals.len();
    for sig in signals {
        let _ = record_signal(&cpath, sig, now);
    }

    let mut audit = Map::new();
    audit.insert("surface".to_string(), json!("agy-rs"));
    audit.insert("turn_id".to_string(), json!(turn_id));
    audit.insert(
        "query_sha256".to_string(),
        state.get("query_sha256").cloned().unwrap_or(json!("")),
    );
    audit.insert("status".to_string(), json!(status));
    audit.insert(
        "reason".to_string(),
        state.get("reason").cloned().unwrap_or(json!("")),
    );
    audit.insert("selected".to_string(), json!(selected));
    audit.insert(
        "score".to_string(),
        state.get("score").cloned().unwrap_or(Value::Null),
    );
    audit.insert("loaded_count".to_string(), json!(loaded.len()));
    audit.insert("observed_tool_count".to_string(), json!(observed.len()));
    audit.insert("tool_error_count".to_string(), json!(err_count));
    audit.insert("missed_load".to_string(), json!(missed_load));
    audit.insert("ignored_nudge".to_string(), json!(ignored_nudge));
    audit.insert("unmatched_load".to_string(), json!(unmatched_load));
    audit.insert("recorded_signals".to_string(), json!(recorded_signals));
    audit.insert(
        "termination".to_string(),
        payload
            .get("terminationReason")
            .cloned()
            .unwrap_or(json!("")),
    );
    append_audit(audit);

    let _ = fs::remove_file(&sf);
    json!({"decision": "stop"})
}

#[cfg(test)]
mod tests {
    use super::*;
    use skill_proof_core::candidates::SignalInput;

    #[test]
    fn generic_agy_no_match_noise_is_filtered() {
        let noise = SignalInput {
            action: "create".to_string(),
            skill: "workflow:edit_file+read_file+run_command".to_string(),
            kind: "repeated_no_match".to_string(),
            signature: "edit_file+read_file+run_command".to_string(),
            severity: "signal".to_string(),
            summary: "noise".to_string(),
            evidence: "t1".to_string(),
        };
        assert!(is_generic_no_match_noise(&noise));

        let non_generic = SignalInput {
            signature: "call_mcp_tool+read_file+run_command".to_string(),
            ..noise.clone()
        };
        assert!(!is_generic_no_match_noise(&non_generic));

        let compliance = SignalInput {
            kind: "compliance_failed".to_string(),
            ..noise
        };
        assert!(!is_generic_no_match_noise(&compliance));
    }

    #[test]
    fn pending_candidates_count_respects_min_recurrence_and_blockers() {
        let dir = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("..")
                    .join("..")
                    .join("target")
                    .join("tmp")
            })
            .join(format!("agy-hook-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let ledger = dir.join("candidates.jsonl");
        let _ = fs::remove_file(&ledger);

        let sig = SignalInput {
            action: "edit".to_string(),
            skill: "code-craft".to_string(),
            kind: "compliance_failed".to_string(),
            signature: "missing_test".to_string(),
            severity: "signal".to_string(),
            summary: "s".to_string(),
            evidence: "t1".to_string(),
        };
        record_signal(&ledger, sig.clone(), 100);
        assert_eq!(pending_candidates_count(&ledger, 2), 0);

        record_signal(&ledger, sig, 110);
        assert_eq!(pending_candidates_count(&ledger, 2), 1);

        let blocker = SignalInput {
            action: "edit".to_string(),
            skill: "code-craft".to_string(),
            kind: "claim_contradiction".to_string(),
            signature: "bad_claim".to_string(),
            severity: "blocker".to_string(),
            summary: "b".to_string(),
            evidence: "t2".to_string(),
        };
        record_signal(&ledger, blocker, 120);
        assert_eq!(pending_candidates_count(&ledger, 2), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
