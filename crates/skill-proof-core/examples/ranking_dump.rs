//! Differential dump for the ranking layer (`select_skill`).
//!
//! Reads JSON from stdin:
//!   {
//!     "roots": {"agents": "C:/...", "hermes": "C:/..."},
//!     "disabled": [...] | null,          // optional; absent/null = Hermes config
//!     "queries": [
//!        "plain query",
//!        {"query": "...", "explicit_names": [...], "synonyms": null | {...},
//!         "exclude": [...], "preferred": "...", "preferred_bonus": 0.0,
//!         "companion_bonus": {...}, "agent_manifest": [["agent", ["kw"]], ...],
//!         "min_score": 0.28, "min_margin": 0.05, "limit": 3}
//!     ]
//!   }
//! and writes a JSON array with one result per query: selection status/reason,
//! selected candidate, ordered candidates and the bounded rank table.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use serde_json::{json, Value};
use skill_proof_core::catalog::{scan_catalog_with, DEFAULT_MAX_SKILL_BYTES};
use skill_proof_core::ranking::{
    build_rank_context, select_skill_with_context, RankRow, RankedCandidate, SelectOptions,
    Selection,
};

fn candidate_json(candidate: &RankedCandidate) -> Value {
    json!({
        "name": candidate.skill.name,
        "skill_id": candidate.skill.skill_id,
        "score": candidate.score,
        "reasons": candidate.reasons,
        "companions": candidate.companions,
        "recommended_reference": candidate.recommended_reference,
    })
}

fn row_json(row: &RankRow) -> Value {
    json!({
        "name": row.name,
        "score": row.score,
        "reasons": row.reasons,
    })
}

fn selection_json(selection: &Selection) -> Value {
    json!({
        "status": selection.status,
        "reason": selection.reason,
        "explicit": selection.explicit,
        "required": selection.required,
        "suggested_agent": selection.suggested_agent,
        "selected": selection.selected.as_ref().map(candidate_json),
        "candidates": selection.candidates.iter().map(candidate_json).collect::<Vec<_>>(),
        "rank_table": selection.rank_table.iter().map(row_json).collect::<Vec<_>>(),
    })
}

fn parse_synonyms(value: &Value) -> Option<HashMap<String, Vec<String>>> {
    match value {
        Value::Null => None,
        Value::Object(map) => {
            let mut out: HashMap<String, Vec<String>> = HashMap::new();
            for (name, terms) in map {
                let list: Vec<String> = match terms {
                    Value::String(single) => vec![single.clone()],
                    Value::Array(items) => items
                        .iter()
                        .map(|item| match item {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                out.insert(name.clone(), list);
            }
            Some(out)
        }
        _ => None,
    }
}

fn parse_manifest(value: &Value) -> Option<Vec<(String, Vec<String>)>> {
    match value {
        Value::Null => None,
        Value::Array(entries) => {
            let mut out: Vec<(String, Vec<String>)> = Vec::new();
            for entry in entries {
                let Some(pair) = entry.as_array() else { continue };
                if pair.len() != 2 {
                    continue;
                }
                let Some(agent) = pair[0].as_str() else { continue };
                let keywords: Vec<String> = match &pair[1] {
                    Value::Array(items) => items
                        .iter()
                        .filter_map(|item| item.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => Vec::new(),
                };
                out.push((agent.to_string(), keywords));
            }
            Some(out)
        }
        Value::Object(map) => Some(
            map.iter()
                .map(|(agent, keywords)| {
                    let list = match keywords {
                        Value::Array(items) => items
                            .iter()
                            .filter_map(|item| item.as_str().map(|s| s.to_string()))
                            .collect(),
                        _ => Vec::new(),
                    };
                    (agent.clone(), list)
                })
                .collect(),
        ),
        _ => None,
    }
}

fn parse_options(entry: &Value) -> (String, SelectOptions) {
    if let Some(query) = entry.as_str() {
        return (query.to_string(), SelectOptions::default());
    }
    let query = entry
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut options = SelectOptions::default();
    if let Some(names) = entry.get("explicit_names").and_then(|v| v.as_array()) {
        options.explicit_names = names
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Some(value) = entry.get("synonyms") {
        options.synonyms = parse_synonyms(value);
    }
    if let Some(exclude) = entry.get("exclude").and_then(|v| v.as_array()) {
        options.exclude = exclude
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Some(preferred) = entry.get("preferred").and_then(|v| v.as_str()) {
        options.preferred = Some(preferred.to_string());
    }
    if let Some(bonus) = entry.get("preferred_bonus").and_then(|v| v.as_f64()) {
        options.preferred_bonus = bonus;
    }
    if let Some(bonus) = entry.get("companion_bonus").and_then(|v| v.as_object()) {
        let mut map: HashMap<String, f64> = HashMap::new();
        for (name, value) in bonus {
            if let Some(number) = value.as_f64() {
                map.insert(name.clone(), number);
            }
        }
        options.companion_bonus = Some(map);
    }
    if let Some(value) = entry.get("agent_manifest") {
        options.agent_manifest = parse_manifest(value);
    }
    if let Some(min_score) = entry.get("min_score").and_then(|v| v.as_f64()) {
        options.min_score = min_score;
    }
    if let Some(min_margin) = entry.get("min_margin").and_then(|v| v.as_f64()) {
        options.min_margin = min_margin;
    }
    if let Some(limit) = entry.get("limit").and_then(|v| v.as_u64()) {
        options.limit = limit as usize;
    }
    (query, options)
}

fn main() {
    let input = std::io::read_to_string(std::io::stdin()).expect("stdin");
    let request: Value = serde_json::from_str(&input).expect("json object on stdin");
    let roots_json = request
        .get("roots")
        .and_then(|v| v.as_object())
        .expect("request.roots object");
    let mut roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (root_id, path) in roots_json {
        let path = path.as_str().expect("root path string");
        roots.insert(root_id.clone(), PathBuf::from(path));
    }
    let disabled: Option<BTreeSet<String>> = match request.get("disabled") {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
        ),
        _ => None,
    };
    let catalog = scan_catalog_with(&roots, DEFAULT_MAX_SKILL_BYTES, disabled.as_ref());

    let queries = request
        .get("queries")
        .and_then(|v| v.as_array())
        .expect("request.queries array");
    let ctx = build_rank_context(&catalog);
    let t0 = std::time::Instant::now();
    let results: Vec<Value> = queries
        .iter()
        .map(|entry| {
            let (query, options) = parse_options(entry);
            let selection = select_skill_with_context(&catalog, &ctx, &query, &options);
            selection_json(&selection)
        })
        .collect();
    if std::env::var_os("SKILL_PROOF_TIMING").is_some() {
        eprintln!(
            "select_ms={:.1} queries={} skills={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            queries.len(),
            catalog.skills.len()
        );
    }
    println!(
        "{}",
        serde_json::to_string(&results).expect("serialize results")
    );
}
