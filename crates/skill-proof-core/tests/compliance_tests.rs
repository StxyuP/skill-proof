//! Port of the compliance-helper coverage in tests/test_compliance.py and
//! tests/test_bridge.py (policy store seam), plus tests for the audit
//! calibration helpers from `skill_proof/_compliance.py`.

use std::path::PathBuf;

use serde_json::{json, Map, Value};
use skill_proof_core::compliance::{
    calibrate_audit, calibrate_audit_default, default_policy_store, format_calibrate,
    read_audit_records, FilePolicyStore, GuardResult, InMemoryPolicyStore, PolicyStore,
};

fn tmp_dir(name: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("compliance_tests")
        .join(name);
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

#[test]
fn guard_result_fields_and_serialization() {
    let plain = GuardResult::new(true, "no_turn_state");
    assert!(plain.allowed);
    assert_eq!(plain.reason, "no_turn_state");
    assert_eq!(plain.message, "");

    let blocked = GuardResult::with_message(false, "forbidden_tool", "blocked");
    assert!(!blocked.allowed);
    assert_eq!(blocked.message, "blocked");

    let value = serde_json::to_value(&blocked).unwrap();
    assert_eq!(
        value,
        json!({"allowed": false, "reason": "forbidden_tool", "message": "blocked"})
    );
    let back: GuardResult = serde_json::from_value(value).unwrap();
    assert_eq!(back, blocked);

    let missing_message: GuardResult =
        serde_json::from_value(json!({"allowed": true, "reason": "ok"})).unwrap();
    assert_eq!(missing_message.message, "");
}

#[test]
fn in_memory_policy_store_reads_and_writes_copies() {
    let mut store = InMemoryPolicyStore::new();
    assert!(store.read().is_empty());

    let mut state = Map::new();
    state.insert("mode".to_string(), json!("enforce-tools"));
    state.insert("completed".to_string(), json!(["first"]));
    store.write(&state);
    assert_eq!(store.read(), state);

    // read returns a copy: mutating it must not change stored state
    let mut snapshot = store.read();
    snapshot.insert("mode".to_string(), json!("nudge"));
    assert_eq!(store.read()["mode"], "enforce-tools");

    // write replaces state rather than merging
    let mut next = Map::new();
    next.insert("mode".to_string(), json!("nudge"));
    store.write(&next);
    assert_eq!(store.read().len(), 1);
    assert_eq!(store.read()["mode"], "nudge");

    let seeded = InMemoryPolicyStore::with_state(next.clone());
    assert_eq!(seeded.read(), next);
}

#[test]
fn file_policy_store_missing_invalid_and_non_object_read_as_empty() {
    let dir = tmp_dir("file_store_empty");
    let store = FilePolicyStore::new(dir.join("missing.json"));
    assert!(store.read().is_empty());

    let invalid = dir.join("invalid.json");
    std::fs::write(&invalid, "{not json").unwrap();
    assert!(FilePolicyStore::new(&invalid).read().is_empty());

    let array = dir.join("array.json");
    std::fs::write(&array, "[1, 2, 3]").unwrap();
    assert!(FilePolicyStore::new(&array).read().is_empty());

    let string = dir.join("string.json");
    std::fs::write(&string, "\"nope\"").unwrap();
    assert!(FilePolicyStore::new(&string).read().is_empty());
}

#[test]
fn file_policy_store_write_creates_parents_and_roundtrips_unicode() {
    let dir = tmp_dir("file_store_write");
    let path = dir
        .join("plugin-data")
        .join("skill-proof")
        .join("active_turn.json");
    let mut store = FilePolicyStore::new(&path);

    let mut state = Map::new();
    state.insert("mode".to_string(), json!("enforce-tools"));
    state.insert("selected_skill".to_string(), json!("ชื่อไทย"));
    state.insert("completed".to_string(), json!(["first", "second"]));
    state.insert("nested".to_string(), json!({"a": 1}));
    store.write(&state);

    assert!(path.is_file());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("ชื่อไทย"), "unicode must not be ascii-escaped");
    assert_eq!(store.read(), state);

    // overwrite existing state
    let mut next = Map::new();
    next.insert("mode".to_string(), json!("nudge"));
    store.write(&next);
    assert_eq!(store.read(), next);

    // no leftover temp files
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn file_policy_store_write_is_fail_open() {
    let dir = tmp_dir("file_store_fail_open");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "i am a file").unwrap();
    // parent is a file, so create_dir_all fails; write must return quietly
    let mut store = FilePolicyStore::new(blocker.join("active_turn.json"));
    let mut state = Map::new();
    state.insert("mode".to_string(), json!("nudge"));
    store.write(&state);
    assert!(store.read().is_empty());
}

#[test]
fn default_policy_store_points_at_hermes_plugin_data() {
    let store = default_policy_store();
    let path = store.path.to_string_lossy().replace('\\', "/");
    assert!(path.ends_with("plugin-data/skill-proof/active_turn.json"), "{path}");
}

#[test]
fn read_audit_records_filters_schema_and_counts_corrupt_lines() {
    let dir = tmp_dir("audit_records");
    let path = dir.join("audit.jsonl");
    let content = [
        r#"{"schema":"skill-proof.audit.v1","turn":"t1","score":0.5}"#,
        "",
        "{not json",
        r#"{"schema":"other","turn":"t2"}"#,
        "42",
        r#"{"schema":"skill-proof.audit.v1","turn":"t3","score":0.9}"#,
    ]
    .join("\r\n");
    std::fs::write(&path, content).unwrap();

    let (records, corrupt) = read_audit_records(&path);
    assert_eq!(corrupt, 1);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["turn"], "t1");
    assert_eq!(records[1]["turn"], "t3");

    let (missing, missing_corrupt) = read_audit_records(&dir.join("nope.jsonl"));
    assert!(missing.is_empty());
    assert_eq!(missing_corrupt, 0);
}

fn sample_records() -> Vec<Map<String, Value>> {
    let rows = json!([
        {"status": "no_match", "score": 0.40},
        {"status": "no_match", "score": 0.50},
        {"status": "no_match", "score": 0.60},
        {"status": "ambiguous", "score": 0.70},
        {"status": "ambiguous", "score": 0.80},
        {"status": "selected", "score": 0.90, "override_loaded": "beta"},
        {"status": "selected", "score": 0.95, "override_loaded": "beta"},
        {"status": "selected", "score": 1.00, "override_loaded": "alpha"}
    ]);
    rows.as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect()
}

#[test]
fn calibrate_audit_suggests_all_three_thresholds() {
    let records = sample_records();
    let payload = calibrate_audit(&records, 0.42, 0.08, "audit.jsonl", 2);
    assert_eq!(
        payload,
        json!({
            "path": "audit.jsonl",
            "turns": 8,
            "corrupt": 2,
            "by_status": {"ambiguous": 2, "no_match": 3, "selected": 3},
            "median_selected_score": 0.75,
            "overrides": 3,
            "suggestions": [
                {
                    "setting": "min_score",
                    "current": 0.42,
                    "suggested": 0.38,
                    "reason": "38% of audited turns ended no_match; a lower threshold recovers near-threshold hits.",
                },
                {
                    "setting": "min_margin",
                    "current": 0.08,
                    "suggested": 0.06,
                    "reason": "25% of audited turns were ambiguous; a smaller margin lets the lexical winner through after candidate review.",
                },
                {
                    "setting": "synonyms",
                    "current": null,
                    "suggested": ["beta", "alpha"],
                    "reason": "3 turns loaded a different skill than was selected; map those names as synonyms or aliases.",
                },
            ],
        })
    );
}

#[test]
fn calibrate_audit_defaults_and_no_suggestions() {
    let records = vec![json!({"status": "selected", "score": 0.5})
        .as_object()
        .unwrap()
        .clone()];
    let payload = calibrate_audit_default(&records, 0.2, 0.05);
    assert_eq!(payload["path"], "");
    assert_eq!(payload["corrupt"], 0);
    assert_eq!(payload["turns"], 1);
    assert_eq!(payload["median_selected_score"], 0.5);
    assert_eq!(payload["overrides"], 0);
    assert_eq!(payload["suggestions"], json!([]));

    let empty = calibrate_audit_default(&[], 0.2, 0.05);
    assert_eq!(
        empty,
        json!({
            "path": "",
            "turns": 0,
            "corrupt": 0,
            "by_status": {},
            "median_selected_score": null,
            "overrides": 0,
            "suggestions": [],
        })
    );
}

#[test]
fn calibrate_audit_handles_unknown_status_bool_scores_and_override_ties() {
    let rows = json!([
        {"status": "", "score": true},
        {"score": 0.25},
        {"status": "selected", "score": false, "override_loaded": "zeta"},
        {"status": "selected", "score": 0.75, "override_loaded": "eta"},
        {"status": "selected", "override_loaded": "zeta"},
        {"status": "selected", "score": "0.9", "override_loaded": "theta"}
    ]);
    let records: Vec<Map<String, Value>> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();
    let payload = calibrate_audit(&records, 0.5, 0.1, "p", 0);
    assert_eq!(payload["turns"], 6);
    assert_eq!(payload["by_status"], json!({"selected": 4, "unknown": 2}));
    // only the two real numeric scores count: 0.25 and 0.75 -> median 0.5
    assert_eq!(payload["median_selected_score"], 0.5);
    assert_eq!(payload["overrides"], 4);
    // zeta appears twice, eta and theta once; ties keep first-seen order
    assert_eq!(
        payload["suggestions"][0]["suggested"],
        json!(["zeta", "eta", "theta"])
    );
    assert_eq!(payload["suggestions"][0]["current"], Value::Null);
}

#[test]
fn format_calibrate_renders_suggestions_and_no_suggestion_state() {
    let payload = calibrate_audit(&sample_records(), 0.42, 0.08, "audit.jsonl", 2);
    let text = format_calibrate(payload.as_object().unwrap());
    let expected = [
        "Skill Proof calibration over 8 audited turns",
        "  status: ambiguous=2, no_match=3, selected=3",
        "  median selected score: 0.75",
        "  host loaded something else: 3 turns",
        "  -> min_score: 0.38 (current 0.42): 38% of audited turns ended no_match; a lower threshold recovers near-threshold hits.",
        "  -> min_margin: 0.06 (current 0.08): 25% of audited turns were ambiguous; a smaller margin lets the lexical winner through after candidate review.",
        "  -> synonyms: ['beta', 'alpha']: 3 turns loaded a different skill than was selected; map those names as synonyms or aliases.",
    ]
    .join("\n");
    assert_eq!(text, expected);

    let empty = calibrate_audit_default(&[], 0.2, 0.05);
    let text = format_calibrate(empty.as_object().unwrap());
    let expected = [
        "Skill Proof calibration over 0 audited turns",
        "  host loaded something else: 0 turns",
        "  no threshold changes suggested - settings match the recorded outcomes.",
    ]
    .join("\n");
    assert_eq!(text, expected);
}

#[test]
fn format_calibrate_omits_median_when_absent_or_null() {
    let payload = json!({
        "turns": 1,
        "by_status": {},
        "median_selected_score": null,
        "overrides": 0,
        "suggestions": [],
    });
    let text = format_calibrate(payload.as_object().unwrap());
    assert_eq!(
        text,
        "Skill Proof calibration over 1 audited turns\n  host loaded something else: 0 turns\n  no threshold changes suggested - settings match the recorded outcomes."
    );
}
