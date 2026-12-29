//! Lean Rust CLI for Skill Proof (v3).
//!
//! Commands kept from the Python CLI: roots, scan, read, select, doctor,
//! overlap, audit stats, status. Vector/evolution/MCP/bridge commands were
//! cut — see docs/rust-port/PLAN.md.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use skill_proof_core::catalog::{
    canonical_vault_root, default_hermes_home, detect_agent_roots, extract_explicit_skill_names,
    prioritize_diagnostics, scan_catalog, suggest_roots_default,
};
use skill_proof_core::compliance::read_audit_records;
use skill_proof_core::doctor::run_doctor;
use skill_proof_core::engine::{EngineOptions, SkillProofEngine};
use skill_proof_core::ranking::{overlap_report, RankedCandidate, Selection};
use skill_proof_core::reading::read_skill;

mod agy_hook;
mod hookd;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn root_map(roots: &BTreeMap<String, PathBuf>) -> Value {
    json!(roots
        .iter()
        .map(|(id, path)| (id.clone(), path.to_string_lossy().to_string()))
        .collect::<BTreeMap<_, _>>())
}

fn collect_roots(paths: &[String]) -> BTreeMap<String, PathBuf> {
    if !paths.is_empty() {
        paths
            .iter()
            .enumerate()
            .map(|(i, p)| (format!("root-{}", i + 1), expand_home(PathBuf::from(p))))
            .collect()
    } else {
        detect_agent_roots(None, None, None, None)
            .into_iter()
            .collect()
    }
}

fn expand_home(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if text.starts_with("~/") || text.starts_with("~\\") {
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            return PathBuf::from(home).join(&text[2..]);
        }
    }
    path
}

fn candidate_json(c: &RankedCandidate) -> Value {
    let mut m = json!({
        "name": c.skill.name,
        "score": c.score,
        "reasons": c.reasons,
        "root_id": c.skill.root_id,
        "relative_path": c.skill.relative_path,
        "companions": c.companions,
    });
    if let Some(reference) = &c.recommended_reference {
        m["recommended_reference"] = json!(reference);
    }
    m
}

fn selection_decision(selection: &Selection) -> Value {
    json!({
        "status": selection.status,
        "reason": selection.reason,
        "explicit": selection.explicit,
        "suggested_agent": selection.suggested_agent,
    })
}

fn scan_payload(roots: &BTreeMap<String, PathBuf>) -> Value {
    let catalog = scan_catalog(roots);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for d in &catalog.diagnostics {
        *counts.entry(d.code.clone()).or_default() += 1;
    }
    let prioritized = prioritize_diagnostics(&catalog.diagnostics);
    let diagnostics: Vec<Value> = prioritized
        .iter()
        .take(20)
        .map(|d| json!({"code": d.code, "root_id": d.root_id, "relative_path": d.relative_path}))
        .collect();
    json!({
        "version": VERSION,
        "roots": root_map(roots),
        "skill_count": catalog.skills.len(),
        "catalog_hash": catalog.catalog_hash,
        "diagnostic_counts": counts,
        "diagnostics": diagnostics,
        "diagnostics_omitted": prioritized.len().saturating_sub(20),
        "root_suggestions": suggest_roots_default(Some(roots)).iter().map(|s| json!({
            "path": s.path, "skills": s.skills,
        })).collect::<Vec<_>>(),
    })
}

fn select_payload(
    roots: &BTreeMap<String, PathBuf>,
    query: &str,
    options: EngineOptions,
    limit: usize,
) -> Value {
    let engine = SkillProofEngine::new(roots.clone(), options);
    let selection = engine
        .begin_turn("cli", "cli", "cli", query, None, false, None)
        .selection;
    let catalog = engine.latest_catalog().unwrap_or_default();
    let names: Vec<String> = catalog.skills.iter().map(|s| s.name.clone()).collect();
    let explicit = extract_explicit_skill_names(query, Some(&names));
    json!({
        "version": VERSION,
        "roots": root_map(roots),
        "skill_count": catalog.skills.len(),
        "explicit_names": explicit,
        "decision": selection_decision(&selection),
        "selected": selection.selected.as_ref().map(candidate_json),
        "candidates": selection.candidates.iter().take(limit).map(candidate_json).collect::<Vec<_>>(),
    })
}

fn vault_skill_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir() && e.path().join("SKILL.md").is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

fn usage_ledger() -> BTreeMap<String, i64> {
    let path = std::env::var("SKILL_PROOF_USAGE_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| expand_home(PathBuf::from(v)))
        .unwrap_or_else(|| default_hermes_home().join("skills").join(".usage.json"));
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    map.into_iter()
        .filter_map(|(name, record)| {
            let count = record.get("use_count")?.as_i64()?;
            Some((name, count))
        })
        .collect()
}

fn audit_stats_payload() -> Value {
    let audit_path = default_hermes_home()
        .join("plugin-data")
        .join("skill-proof")
        .join("audit.jsonl");
    let (records, corrupt) = read_audit_records(&audit_path);
    let usable = ["selected", "no_match", "ambiguous", "blocked"];
    let unusable = records
        .iter()
        .filter(|r| !usable.contains(&r.get("status").and_then(|v| v.as_str()).unwrap_or("")))
        .count();
    let records: Vec<&Map<String, Value>> = records
        .iter()
        .filter(|r| usable.contains(&r.get("status").and_then(|v| v.as_str()).unwrap_or("")))
        .collect();
    let block_reason = if !audit_path.is_file() {
        Some("audit_log_missing")
    } else if corrupt > 0 {
        Some("audit_log_corrupt")
    } else if unusable > 0 {
        Some("audit_log_has_unusable_records")
    } else if records.is_empty() {
        Some("audit_log_has_no_usable_records")
    } else {
        None
    };
    let mut status_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut skill_counts: Vec<(String, usize)> = Vec::new();
    let mut bump_skill = |name: String| {
        if let Some(entry) = skill_counts.iter_mut().find(|(k, _)| *k == name) {
            entry.1 += 1;
        } else {
            skill_counts.push((name, 1));
        }
    };
    for r in &records {
        if let Some(status) = r.get("status").and_then(|v| v.as_str()) {
            *status_counts.entry(status.to_string()).or_default() += 1;
        }
        let mut used: Vec<String> = Vec::new();
        if let Some(name) = r.get("selected").and_then(|v| v.as_str()) {
            used.push(name.to_string());
        }
        match r.get("override_loaded") {
            Some(Value::String(name)) => used.push(name.clone()),
            Some(Value::Array(names)) => used.extend(
                names
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string())),
            ),
            _ => {}
        }
        for name in used {
            bump_skill(name);
        }
    }
    let total = records.len();
    let selected = status_counts.get("selected").copied().unwrap_or(0);
    let selection_rate = if total > 0 {
        selected as f64 / total as f64
    } else {
        0.0
    };
    let vault_dir = canonical_vault_root(None);
    let vault_skills = vault_skill_names(&vault_dir);
    let ledger = if block_reason.is_none() {
        usage_ledger()
    } else {
        BTreeMap::new()
    };
    let folded: BTreeMap<String, String> = ledger
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let host_use = |name: &str| -> i64 {
        ledger
            .get(name)
            .copied()
            .or_else(|| {
                folded
                    .get(&name.to_lowercase())
                    .and_then(|k| ledger.get(k).copied())
            })
            .unwrap_or(0)
    };
    let router_silent: Vec<String> = vault_skills
        .iter()
        .filter(|s| !skill_counts.iter().any(|(name, _)| name == *s))
        .cloned()
        .collect();
    let saved: Vec<String> = router_silent
        .iter()
        .filter(|s| host_use(s) > 0)
        .cloned()
        .collect();
    let saved_set: std::collections::BTreeSet<&str> = saved.iter().map(|s| s.as_str()).collect();
    let dead: Vec<String> = router_silent
        .iter()
        .filter(|s| !saved_set.contains(s.as_str()))
        .cloned()
        .collect();
    let mut top: Vec<(String, usize)> = skill_counts;
    top.sort_by(|a, b| b.1.cmp(&a.1));
    top.truncate(15);
    json!({
        "audit_path": audit_path.to_string_lossy(),
        "vault_dir": vault_dir.to_string_lossy(),
        "usage_file": default_hermes_home().join("skills").join(".usage.json").to_string_lossy(),
        "usage_evidence": if ledger.is_empty() { "unavailable" } else { "host_usage_ledger" },
        "usage_records": ledger.len(),
        "saved_by_usage_count": saved.len(),
        "saved_by_usage": saved,
        "router_silent_count": router_silent.len(),
        "total_turns": total,
        "first_record_ts": records.first().and_then(|r| r.get("ts")),
        "last_record_ts": records.last().and_then(|r| r.get("ts")),
        "corrupt_records": corrupt,
        "unusable_records": unusable,
        "prune_safe": block_reason.is_none(),
        "prune_block_reason": block_reason,
        "selection_rate": selection_rate,
        "status_counts": status_counts,
        "top_skills": top,
        "vault_skills_count": vault_skills.len(),
        "used_skills_count": if block_reason.is_none() { Some(vault_skills.len() - dead.len()) } else { None },
        "dead_skills_count": if block_reason.is_none() { Some(dead.len()) } else { None },
        "dead_skills": dead,
        "stale_after_days": Value::Null,
        "stale_by_age_count": Value::Null,
        "stale_by_age": [],
        "stale_last_seen": {},
    })
}

/// Build a deterministic learning evidence packet from audit.jsonl, usage ledger, and doctor.
fn learn_report_payload() -> Value {
    let stats = audit_stats_payload();
    let audit_path = default_hermes_home()
        .join("plugin-data")
        .join("skill-proof")
        .join("audit.jsonl");
    let (records, _) = read_audit_records(&audit_path);
    let mut override_misses: BTreeMap<String, usize> = BTreeMap::new();
    let recent_start = records.len().saturating_sub(50);
    let mut blind_turns_recent: usize = 0;
    for (idx, r) in records.iter().enumerate() {
        if idx >= recent_start && r.get("catalog_size").and_then(|v| v.as_u64()) == Some(0) {
            blind_turns_recent += 1;
        }
        let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if status != "selected" {
            match r.get("override_loaded") {
                Some(Value::String(name)) if !name.trim().is_empty() => {
                    *override_misses.entry(name.clone()).or_default() += 1;
                }
                Some(Value::Array(names)) => {
                    for name in names.iter().filter_map(|v| v.as_str()) {
                        if !name.trim().is_empty() {
                            *override_misses.entry(name.to_string()).or_default() += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut trigger_gaps: Vec<(String, usize)> = override_misses.into_iter().collect();
    trigger_gaps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    trigger_gaps.truncate(15);

    let doctor = run_doctor(None, None, None);
    let health_warnings: Vec<Value> = doctor
        .checks
        .iter()
        .filter(|c| c.status != "ok" && c.status != "info")
        .map(|c| json!({"id": c.id, "status": c.status, "detail": c.detail, "fix_hint": c.fix_hint}))
        .collect();

    json!({
        "version": VERSION,
        "total_turns": stats["total_turns"],
        "selection_rate": stats["selection_rate"],
        "blind_turns_last_50": blind_turns_recent,
        "trigger_gaps": trigger_gaps.iter().map(|(name, misses)| json!({"skill": name, "manual_overrides": misses})).collect::<Vec<_>>(),
        "dead_candidates": stats["dead_skills"],
        "health_warnings": health_warnings,
    })
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn print_json(value: &Value, pretty: bool) {
    if pretty {
        println!(
            "{}",
            serde_json::to_string_pretty(value).expect("serialize")
        );
    } else {
        println!("{}", value);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || has_flag(&args, "--help") || has_flag(&args, "-h") || args[0] == "help" {
        println!(
            "skill-proof (Rust v3) — roots | scan | read <name> | select <query> | doctor | overlap | audit stats | learn-report | status | --version"
        );
        return;
    }
    if has_flag(&args, "--version") || has_flag(&args, "-V") {
        println!("skill-proof {VERSION}");
        return;
    }
    let command = args[0].as_str();
    if command == "hookd" {
        hookd::run();
        return;
    }
    if command == "agy-hook" {
        let event = args.get(1).map(|s| s.as_str()).unwrap_or("");
        agy_hook::run(event);
        return;
    }
    let json = has_flag(&args, "--json");
    let roots = collect_roots(
        &args
            .iter()
            .enumerate()
            .filter(|(i, a)| *i > 0 && a.as_str() == "--root")
            .filter_map(|(i, _)| args.get(i + 1).cloned())
            .collect::<Vec<_>>(),
    );
    match command {
        "roots" => {
            let payload = json!({"version": VERSION, "roots": root_map(&roots)});
            if json {
                print_json(&payload, true);
            } else if roots.is_empty() {
                println!("No skill roots detected.");
            } else {
                for (id, path) in &roots {
                    println!("{}\t{}", id, path.to_string_lossy());
                }
            }
        }
        "scan" => {
            let payload = scan_payload(&roots);
            print_json(&payload, json);
            if !json {
                println!(
                    "{} skills, {} diagnostics, hash {}",
                    payload["skill_count"],
                    payload["diagnostics"]
                        .as_array()
                        .map(|a| a.len())
                        .unwrap_or(0),
                    payload["catalog_hash"]
                );
            }
        }
        "read" => {
            let name = args
                .iter()
                .enumerate()
                .find(|(i, a)| {
                    *i > 0
                        && !a.starts_with('-')
                        && args.get(i.wrapping_sub(1)).map(|p| p.as_str()) != Some("--root")
                        && args.get(i.wrapping_sub(1)).map(|p| p.as_str()) != Some("--level")
                })
                .map(|(_, a)| a.clone())
                .unwrap_or_default();
            let level = flag_value(&args, "--level").unwrap_or_else(|| "full".to_string());
            match read_skill(&name, &roots, &level) {
                Ok(mut payload) => {
                    payload.insert("level".to_string(), json!(level));
                    if json {
                        print_json(&Value::Object(payload), true);
                    } else {
                        println!("skill: {}", payload["name"]);
                        println!("source: {}", payload["source_path"]);
                        println!();
                        println!("{}", payload["content"].as_str().unwrap_or(""));
                    }
                }
                Err(exc) => {
                    eprintln!("error: {exc}");
                    std::process::exit(2);
                }
            }
        }
        "select" => {
            let query = args
                .iter()
                .enumerate()
                .find(|(i, a)| {
                    *i > 0
                        && !a.starts_with('-')
                        && args.get(i.wrapping_sub(1)).map(|p| p.as_str()) != Some("--root")
                })
                .map(|(_, a)| a.clone())
                .unwrap_or_default();
            let min_score = flag_value(&args, "--min-score")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.28);
            let min_margin = flag_value(&args, "--min-margin")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.05);
            let limit = flag_value(&args, "--limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3);
            let mut options = EngineOptions::default();
            options.min_score = min_score;
            options.min_margin = min_margin;
            options.max_candidates = limit;
            let payload = select_payload(&roots, &query, options, limit);
            print_json(&payload, json);
            if !json {
                println!(
                    "{}: {} ({})",
                    payload["decision"]["status"],
                    payload["decision"]["reason"],
                    payload["selected"]["name"].as_str().unwrap_or("-")
                );
            }
        }
        "doctor" => {
            let report = run_doctor(Some(&roots), None, None);
            let payload = serde_json::to_value(&report).expect("serialize doctor");
            print_json(&payload, json);
            if !json {
                println!("Doctor: {}", report.status);
                for check in &report.checks {
                    println!("  {}: {} — {}", check.id, check.status, check.detail);
                }
            }
        }
        "overlap" => {
            let min_sim = flag_value(&args, "--min-similarity")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.85);
            let limit = flag_value(&args, "--limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20);
            let catalog = scan_catalog(&roots);
            let report = overlap_report(&catalog, min_sim, limit);
            print_json(
                &serde_json::to_value(report).expect("serialize overlap"),
                json,
            );
        }
        "audit" if args.get(1).map(|s| s.as_str()) == Some("stats") => {
            let payload = audit_stats_payload();
            print_json(&payload, json);
            if !json {
                println!(
                    "Skill Proof Telemetry Statistics ({} turns audited):",
                    payload["total_turns"]
                );
                println!(
                    "  Selection rate: {:.1}%",
                    payload["selection_rate"].as_f64().unwrap_or(0.0) * 100.0
                );
                println!("  Vault skills: {}", payload["vault_skills_count"]);
                if let Some(dead) = payload["dead_skills"].as_array() {
                    println!("  Unused candidates: {}", dead.len());
                }
            }
        }
        "learn-report" => {
            let payload = learn_report_payload();
            if json {
                print_json(&payload, true);
            } else {
                println!(
                    "Skill Proof Learn Report ({} turns, {:.1}% selection rate, {} blind in last 50):",
                    payload["total_turns"],
                    payload["selection_rate"].as_f64().unwrap_or(0.0) * 100.0,
                    payload["blind_turns_last_50"]
                );
                if let Some(gaps) = payload["trigger_gaps"].as_array() {
                    println!("  Trigger gaps (manual overrides when router missed): {}", gaps.len());
                    for g in gaps.iter().take(8) {
                        println!("    - {} ({}x)", g["skill"].as_str().unwrap_or("?"), g["manual_overrides"]);
                    }
                }
                if let Some(dead) = payload["dead_candidates"].as_array() {
                    println!("  Dead/unused archive candidates: {}", dead.len());
                    for d in dead.iter().take(10) {
                        println!("    - {}", d.as_str().unwrap_or("?"));
                    }
                }
                if let Some(warns) = payload["health_warnings"].as_array() {
                    println!("  Doctor warnings: {}", warns.len());
                    for w in warns {
                        println!("    - {}: {}", w["id"].as_str().unwrap_or("?"), w["detail"].as_str().unwrap_or(""));
                    }
                }
            }
        }
        "status" => {
            let catalog = scan_catalog(&roots);
            let payload = json!({"version": VERSION, "catalog_skills": catalog.skills.len()});
            print_json(&payload, json);
            if !json {
                println!("Skill Proof Status v{VERSION}");
                println!("  Catalog Skills:     {}", catalog.skills.len());
            }
        }
        other => {
            eprintln!("unknown command: {other}");
            std::process::exit(2);
        }
    }
}
