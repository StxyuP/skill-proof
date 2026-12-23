//! Long-lived stdio JSON-lines bridge for the Hermes Python plugin shim.
//!
//! One process per Hermes session, one `SkillProofEngine` held in memory.
//! Each line in:  {"id": 1, "op": "begin_turn", "args": {...}}
//! Each line out: {"id": 1, "result": <json>}

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Map, Value};
use skill_proof_core::candidates::{
    apply_proposal, build_proposal_brief, default_candidates_path, dismiss_candidate,
    extract_signals_from_receipt, format_footer_hint, list_candidates, next_notification,
    now_unix_secs, record_signal, rollback_proposal, DEFAULT_COOLDOWN_SECS, DEFAULT_MIN_RECURRENCE,
};
use skill_proof_core::catalog::{
    canonical_vault_root, default_hermes_home, detect_agent_roots, normalize_identifier,
    scan_catalog,
};
use skill_proof_core::compliance::{format_calibrate, read_audit_records};
use skill_proof_core::doctor::run_doctor;
use skill_proof_core::engine::{EngineOptions, SkillProofEngine};
use skill_proof_core::models::SkillInvariants;
use skill_proof_core::proof::format_proof_report;

fn s(args: &Map<String, Value>, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn opt_s(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string())
}

fn opt_map(args: &Map<String, Value>, key: &str) -> Option<Map<String, Value>> {
    args.get(key).and_then(|v| v.as_object()).cloned()
}

fn roots_from(args: &Map<String, Value>) -> BTreeMap<String, PathBuf> {
    let Some(map) = args.get("roots").and_then(|v| v.as_object()) else {
        return detect_agent_roots(None, None, None, None)
            .into_iter()
            .collect();
    };
    map.iter()
        .filter_map(|(id, v)| v.as_str().map(|p| (id.clone(), PathBuf::from(p))))
        .collect()
}

fn options_from(args: &Map<String, Value>) -> EngineOptions {
    let mut options = EngineOptions::default();
    if let Some(mode) = opt_s(args, "mode") {
        options.mode = mode;
    }
    if let Some(v) = args.get("min_score").and_then(|v| v.as_f64()) {
        options.min_score = v;
    }
    if let Some(v) = args.get("min_margin").and_then(|v| v.as_f64()) {
        options.min_margin = v;
    }
    if let Some(v) = args.get("max_candidates").and_then(|v| v.as_u64()) {
        options.max_candidates = v as usize;
    }
    if let Some(v) = args.get("max_skill_bytes").and_then(|v| v.as_u64()) {
        options.max_skill_bytes = v as usize;
    }
    if let Some(v) = args.get("context_budget_bytes").and_then(|v| v.as_u64()) {
        options.context_budget_bytes = v as usize;
    }
    if let Some(v) = args.get("observed_tool_limit").and_then(|v| v.as_u64()) {
        options.observed_tool_limit = v as usize;
    }
    if let Some(v) = args.get("retained_turn_limit").and_then(|v| v.as_u64()) {
        options.retained_turn_limit = v as usize;
    }
    if let Some(v) = args.get("session_memory").and_then(|v| v.as_bool()) {
        options.session_memory = v;
    }
    if let Some(v) = args.get("focus_turns").and_then(|v| v.as_i64()) {
        options.focus_turns = v;
    }
    if let Some(v) = args
        .get("block_modified_hub_skills")
        .and_then(|v| v.as_bool())
    {
        options.block_modified_hub_skills = v;
    }
    if let Some(v) = args.get("catalog_cache_ttl_ms").and_then(|v| v.as_f64()) {
        options.catalog_cache_ttl_ms = v;
    }
    if let Some(v) = args.get("telemetry_enabled").and_then(|v| v.as_bool()) {
        options.telemetry_enabled = v;
    }
    if let Some(v) = args
        .get("hub_lock_path")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
    {
        options.hub_lock_path = Some(PathBuf::from(v));
    }
    if let Some(v) = args
        .get("telemetry_dir")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
    {
        options.telemetry_dir = Some(PathBuf::from(v));
    }
    if let Some(v) = args.get("disabled").and_then(|v| v.as_array()) {
        options.disabled = Some(
            v.iter()
                .filter_map(|item| item.as_str().map(|s| s.to_string()))
                .collect(),
        );
    }
    if let Some(v) = args.get("synonyms").and_then(|v| v.as_object()) {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (name, terms) in v {
            let list: Vec<String> = match terms {
                Value::String(term) => vec![term.clone()],
                Value::Array(items) => items
                    .iter()
                    .filter_map(|t| t.as_str().map(|s| s.to_string()))
                    .collect(),
                _ => continue,
            };
            if !list.is_empty() {
                map.insert(name.clone(), list);
            }
        }
        options.synonyms = Some(map);
    }
    if let Some(v) = args.get("invariants").and_then(|v| v.as_object()) {
        let mut map: HashMap<String, SkillInvariants> = HashMap::new();
        for (name, rules) in v {
            if let Ok(parsed) = serde_json::from_value::<SkillInvariants>(rules.clone()) {
                map.insert(name.clone(), parsed);
            }
        }
        options.invariants = Some(map);
    }
    if let Some(v) = args.get("agent_routing") {
        // The plugin passes a mapping {agent: [terms]}; the array form is accepted too.
        let entries: Vec<(String, Vec<String>)> = match v {
            Value::Object(map) => map
                .iter()
                .filter_map(|(name, terms)| {
                    let list: Vec<String> = match terms {
                        Value::Array(items) => items
                            .iter()
                            .filter_map(|t| t.as_str().map(|s| s.to_string()))
                            .collect(),
                        _ => return None,
                    };
                    Some((name.clone(), list))
                })
                .collect(),
            Value::Array(items) => items
                .iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    let key = obj.get("name")?.as_str()?.to_string();
                    let pats = obj
                        .get("patterns")?
                        .as_array()?
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                    Some((key, pats))
                })
                .collect(),
            _ => Vec::new(),
        };
        if !entries.is_empty() {
            options.agent_routing = Some(entries);
        }
    }
    options
}

fn selection_summary(engine: &SkillProofEngine, args: &Map<String, Value>) -> Value {
    let turn = engine.begin_turn(
        &s(args, "turn_id"),
        &s(args, "session_id"),
        &s(args, "task_id"),
        &s(args, "query"),
        args.get("available_names")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .as_ref(),
        args.get("availability_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        args.get("contract"),
    );
    let sel = &turn.selection;
    json!({
        "context": turn.context,
        "status": sel.status,
        "reason": sel.reason,
        "selected": sel.selected.as_ref().map(|c| &c.skill.name),
        "score": sel.selected.as_ref().map(|c| c.score),
        "explicit": sel.explicit,
        "required": sel.required,
    })
}

fn handle(engine: &mut Option<SkillProofEngine>, op: &str, args: &Map<String, Value>) -> Value {
    match op {
        "new" => {
            *engine = Some(SkillProofEngine::new(roots_from(args), options_from(args)));
            json!(true)
        }
        "mode" => json!(engine
            .as_ref()
            .map(|e| e.mode.clone())
            .unwrap_or_else(|| "nudge".to_string())),
        "min_score" => json!(engine.as_ref().map(|e| e.min_score).unwrap_or(0.28)),
        "min_margin" => json!(engine.as_ref().map(|e| e.min_margin).unwrap_or(0.05)),
        "roots" => {
            let map: BTreeMap<String, String> = engine
                .as_ref()
                .map(|e| {
                    e.roots
                        .iter()
                        .map(|(id, p)| (id.clone(), p.to_string_lossy().to_string()))
                        .collect()
                })
                .unwrap_or_default();
            json!(map)
        }
        "begin_turn" => engine
            .as_ref()
            .map(|e| selection_summary(e, args))
            .unwrap_or_else(|| json!({"context": "", "status": "no_engine"})),
        "receipt" => engine
            .as_ref()
            .map(|e| {
                Value::Object(e.receipt(
                    opt_s(args, "turn_id").as_deref(),
                    opt_s(args, "session_id").as_deref(),
                    opt_s(args, "task_id").as_deref(),
                ))
            })
            .unwrap_or_else(|| json!({})),
        "guard_tool" => engine
            .as_ref()
            .map(|e| {
                let g = e.guard_tool(
                    opt_s(args, "turn_id").as_deref(),
                    &s(args, "session_id"),
                    &s(args, "task_id"),
                    &s(args, "tool_name"),
                    &s(args, "tool_call_id"),
                    opt_map(args, "args").as_ref(),
                );
                json!({"allowed": g.allowed, "reason": g.reason, "message": g.message})
            })
            .unwrap_or_else(|| json!({"allowed": true, "reason": "no_engine", "message": ""})),
        "observe_skill_loaded" => json!(engine
            .as_ref()
            .map(|e| e.observe_skill_loaded(
                &s(args, "session_id"),
                &s(args, "task_id"),
                &s(args, "skill_name"),
                opt_s(args, "provenance").as_deref(),
                args.get("use_count").and_then(|v| v.as_i64()),
                args.get("reused").and_then(|v| v.as_bool()),
                args.get("reuse_after_patch").and_then(|v| v.as_bool()),
            ))
            .unwrap_or(false)),
        "observe_tool_result" => json!(engine
            .as_ref()
            .map(|e| e.observe_tool_result(
                opt_s(args, "turn_id").as_deref(),
                &s(args, "session_id"),
                &s(args, "task_id"),
                &s(args, "tool_name"),
                opt_map(args, "args").as_ref(),
                args.get("result").unwrap_or(&Value::Null),
                opt_s(args, "status").as_deref(),
                &s(args, "tool_call_id"),
                opt_s(args, "error_type").as_deref(),
            ))
            .unwrap_or(false)),
        "finish_turn" => {
            let Some(e) = engine.as_ref() else { return json!({}); };
            let tid = s(args, "turn_id");
            json!(e.finish_turn(&tid))
        }
        "record_timing" => {
            if let Some(e) = engine {
                e.record_timing(
                    &s(args, "turn_id"),
                    args.get("listing_ms")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0),
                    args.get("total_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
                );
            }
            json!(true)
        }
        "record_prompt_reduction" => {
            if let Some(e) = engine {
                e.record_prompt_reduction(
                    &s(args, "turn_id"),
                    args.get("chars_removed")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0),
                );
            }
            json!(true)
        }
        "record_claim_check" => engine
            .as_ref()
            .and_then(|e| {
                e.record_claim_check(
                    &s(args, "response_text"),
                    opt_s(args, "turn_id").as_deref(),
                    opt_s(args, "session_id").as_deref(),
                    opt_s(args, "task_id").as_deref(),
                )
            })
            .unwrap_or_else(|| json!({})),
        "summary" => json!(engine
            .as_ref()
            .map(|e| e.summary(
                opt_s(args, "turn_id").as_deref(),
                opt_s(args, "session_id").as_deref(),
                opt_s(args, "task_id").as_deref(),
            ))
            .unwrap_or_else(|| "Skill Proof: no turn evidence".to_string())),
        "explain" => engine
            .as_ref()
            .map(|e| {
                Value::Object(e.explain(
                    &s(args, "name"),
                    opt_s(args, "turn_id").as_deref(),
                    opt_s(args, "session_id").as_deref(),
                    opt_s(args, "task_id").as_deref(),
                ))
            })
            .unwrap_or_else(|| json!({})),
        "overlap" => engine
            .as_ref()
            .map(|e| {
                e.overlap(
                    args.get("min_similarity")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.4),
                    args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize,
                )
            })
            .unwrap_or_else(|| json!({})),
        "hub_status" => engine
            .as_ref()
            .map(|e| Value::Object(e.hub_status()))
            .unwrap_or_else(|| json!({})),
        "root_suggestions" => engine
            .as_ref()
            .map(|e| {
                Value::Array(e.root_suggestions(
                    args.get("limit").and_then(|v| v.as_u64()).unwrap_or(3) as usize,
                ))
            })
            .unwrap_or_else(|| json!([])),
        "session_state" => engine
            .as_ref()
            .map(|e| Value::Object(e.session_state(&s(args, "session_id"))))
            .unwrap_or_else(|| json!({})),
        "forget_session" => json!(engine
            .as_ref()
            .map(|e| e.forget_session(&s(args, "session_id")))
            .unwrap_or(false)),
        "close_goal_run_for_turn" => json!(engine
            .as_ref()
            .map(|e| e.close_goal_run_for_turn(&s(args, "turn_id")))
            .unwrap_or(false)),
        "refresh_catalog" => {
            if let Some(e) = engine {
                e.refresh_catalog();
            }
            json!(true)
        }
        "latest_turn_id" => json!(engine.as_ref().and_then(|e| e.latest_turn_id())),
        "normalize_identifier" => json!(normalize_identifier(&s(args, "value"))),
        "default_hermes_home" => json!(default_hermes_home().to_string_lossy().to_string()),
        "detect_agent_roots" => json!(detect_agent_roots(None, None, None, None)
            .into_iter()
            .map(|(id, p)| (id, p.to_string_lossy().to_string()))
            .collect::<BTreeMap<_, _>>()),
        "read_audit_records" => {
            let (records, corrupt) = read_audit_records(&PathBuf::from(s(args, "path")));
            json!({"records": records, "corrupt": corrupt})
        }
        "calibrate_audit" => {
            let records: Vec<Map<String, Value>> = args
                .get("records")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_object().cloned())
                        .collect()
                })
                .unwrap_or_default();
            let payload = skill_proof_core::compliance::calibrate_audit(
                &records,
                args.get("min_score")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.28),
                args.get("min_margin")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.05),
                &s(args, "path"),
                args.get("corrupt").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            );
            json!({"payload": payload, "text": format_calibrate(payload.as_object().unwrap_or(&Map::new()))})
        }
        "format_calibrate" => json!(format_calibrate(
            &opt_map(args, "payload").unwrap_or_default()
        )),
        "format_proof_report" => json!(format_proof_report(
            &opt_map(args, "receipt").unwrap_or_default()
        )),
        "doctor" => {
            let report = run_doctor(None, None, None);
            serde_json::to_value(report).unwrap_or_else(|_| json!({}))
        }
        "default_candidates_path" => {
            json!(default_candidates_path().to_string_lossy().to_string())
        }
        "record_turn_signals" => {
            let path = opt_s(args, "path")
                .map(PathBuf::from)
                .unwrap_or_else(default_candidates_path);
            let receipt = opt_map(args, "receipt").unwrap_or_default();
            let claim = opt_map(args, "claim");
            let now_ts = args
                .get("now_ts")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(now_unix_secs);
            let min_recurrence = args
                .get("min_recurrence")
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_MIN_RECURRENCE as u64) as u32;
            let cooldown_secs = args
                .get("cooldown_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_COOLDOWN_SECS);
            let mark_notified = args
                .get("mark_notified")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let signals = extract_signals_from_receipt(&receipt, claim.as_ref());
            let recorded: Vec<Value> = signals
                .into_iter()
                .filter_map(|sig| serde_json::to_value(record_signal(&path, sig, now_ts)).ok())
                .collect();
            let notify = next_notification(&path, min_recurrence, cooldown_secs, now_ts, mark_notified);
            let footer = notify.as_ref().map(format_footer_hint).unwrap_or_default();
            json!({
                "recorded": recorded,
                "notify": notify,
                "footer": footer,
            })
        }
        "list_candidates" => {
            let path = opt_s(args, "path")
                .map(PathBuf::from)
                .unwrap_or_else(default_candidates_path);
            let include_all = args
                .get("include_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let entries = list_candidates(&path, include_all);
            json!({"candidates": entries})
        }
        "dismiss_candidate" => {
            let path = opt_s(args, "path")
                .map(PathBuf::from)
                .unwrap_or_else(default_candidates_path);
            let target = s(args, "id");
            let dismissed = dismiss_candidate(&path, &target);
            json!({"dismissed": dismissed})
        }
        "build_proposal_brief" => {
            let path = opt_s(args, "path")
                .map(PathBuf::from)
                .unwrap_or_else(default_candidates_path);
            let target = s(args, "id");
            let catalog = engine
                .as_ref()
                .and_then(|e| e.latest_catalog())
                .unwrap_or_else(|| {
                    let roots = engine
                        .as_ref()
                        .map(|e| e.roots.clone())
                        .unwrap_or_else(|| {
                            detect_agent_roots(None, None, None, None)
                                .into_iter()
                                .collect()
                        });
                    scan_catalog(&roots)
                });
            let vault_root = canonical_vault_root(None);
            let brief = build_proposal_brief(&path, &target, &catalog, &vault_root);
            json!({"brief": brief})
        }
        "apply_proposal" => {
            let path = opt_s(args, "path")
                .map(PathBuf::from)
                .unwrap_or_else(default_candidates_path);
            let target = s(args, "id");
            let draft = s(args, "draft");
            let now_ts = args
                .get("now_ts")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(now_unix_secs);
            let catalog = engine
                .as_ref()
                .and_then(|e| e.latest_catalog())
                .unwrap_or_else(|| {
                    let roots = engine
                        .as_ref()
                        .map(|e| e.roots.clone())
                        .unwrap_or_else(|| {
                            detect_agent_roots(None, None, None, None)
                                .into_iter()
                                .collect()
                        });
                    scan_catalog(&roots)
                });
            let vault_root = canonical_vault_root(None);
            let res = apply_proposal(&path, &target, &draft, &catalog, &vault_root, now_ts);
            if res.ok {
                if let Some(e) = engine.as_mut() {
                    e.refresh_catalog();
                }
            }
            serde_json::to_value(res).unwrap_or_else(|_| json!({"ok": false}))
        }
        "rollback_proposal" => {
            let path = opt_s(args, "path")
                .map(PathBuf::from)
                .unwrap_or_else(default_candidates_path);
            let target = s(args, "id");
            let res = rollback_proposal(&path, &target);
            if res.ok {
                if let Some(e) = engine.as_mut() {
                    e.refresh_catalog();
                }
            }
            serde_json::to_value(res).unwrap_or_else(|_| json!({"ok": false}))
        }
        other => json!({"error": format!("unknown op {other}")}),
    }
}

pub fn run() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut engine: Option<SkillProofEngine> = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let op = request.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let args = request
            .get("args")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let result = handle(&mut engine, op, &args);
        let response = json!({"id": id, "result": result});
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string(&response).expect("serialize")
        );
        let _ = out.flush();
    }
}
