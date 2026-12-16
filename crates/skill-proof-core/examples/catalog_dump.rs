//! Differential dump for the catalog layer.
//!
//! Reads JSON from stdin:
//!   {"roots": {"agents": "C:/...", "hermes": "C:/..."},
//!    "max_skill_bytes": 262144,          // optional
//!    "disabled": ["name", ...]}          // optional; absent/null = Hermes config
//! and writes the scanned catalog as JSON to stdout. `proof_contract`
//! requirements include every field (nulls included) so the output compares
//! directly against Python's dataclass `asdict` output. `root_path` /
//! `source_path` are omitted (machine-specific absolute paths).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{json, Value};
use skill_proof_core::catalog::{scan_catalog_with, DEFAULT_MAX_SKILL_BYTES};
use skill_proof_core::contract::ProofRequirement;

fn requirement_json(req: &ProofRequirement) -> Value {
    json!({
        "id": req.id,
        "description": req.description,
        "verifier": req.verifier,
        "must_pass": req.must_pass,
        "tool": req.tool,
        "expected_exit_code": req.expected_exit_code,
        "before": req.before,
        "after": req.after,
        "path": req.path,
        "command_contains": req.command_contains,
    })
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
    let max_skill_bytes = request
        .get("max_skill_bytes")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_MAX_SKILL_BYTES);
    let disabled: Option<BTreeSet<String>> = match request.get("disabled") {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
        ),
        _ => None,
    };

    let t0 = std::time::Instant::now();
    let catalog = scan_catalog_with(&roots, max_skill_bytes, disabled.as_ref());
    if std::env::var_os("SKILL_PROOF_TIMING").is_some() {
        eprintln!(
            "scan_ms={:.1} skills={} diagnostics={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            catalog.skills.len(),
            catalog.diagnostics.len()
        );
    }

    let skills: Vec<Value> = catalog
        .skills
        .iter()
        .map(|skill| {
            let contract = skill.proof_contract.as_ref().map(|contract| {
                json!({
                    "schema_version": contract.schema_version,
                    "skill": contract.skill,
                    "requirements": contract
                        .requirements
                        .iter()
                        .map(requirement_json)
                        .collect::<Vec<_>>(),
                })
            });
            json!({
                "skill_id": skill.skill_id,
                "name": skill.name,
                "normalized_name": skill.normalized_name,
                "description": skill.description,
                "tags": skill.tags,
                "root_id": skill.root_id,
                "relative_path": skill.relative_path,
                "source_sha256": skill.source_sha256,
                "source_bytes": skill.source_bytes,
                "invariants": {
                    "required_tools": skill.invariants.required_tools,
                    "forbidden_tools": skill.invariants.forbidden_tools,
                    "ordered_tools": skill.invariants.ordered_tools,
                    "required_binaries": skill.invariants.required_binaries,
                },
                "aliases": skill.aliases,
                "related_skills": skill.related_skills,
                "sub_skills": skill
                    .sub_skills
                    .iter()
                    .map(|(slug, rel)| json!([slug, rel]))
                    .collect::<Vec<_>>(),
                "proof_contract": contract,
                "proof_contract_error": skill.proof_contract_error,
            })
        })
        .collect();

    let diagnostics: Vec<Value> = catalog
        .diagnostics
        .iter()
        .map(|d| {
            json!({
                "code": d.code,
                "root_id": d.root_id,
                "relative_path": d.relative_path,
                "detail": d.detail,
            })
        })
        .collect();

    let output = json!({
        "skills": skills,
        "diagnostics": diagnostics,
        "catalog_hash": catalog.catalog_hash,
    });
    println!("{}", serde_json::to_string(&output).expect("serialize"));
}
