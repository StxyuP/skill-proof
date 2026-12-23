//! Unit tests for the Phase 1 candidate signal ledger and notification gates.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use std::collections::BTreeMap;

use serde_json::json;
use skill_proof_core::candidates::{
    apply_proposal, build_proposal_brief, dismiss_candidate, extract_signals_from_receipt,
    format_footer_hint, list_candidates, next_notification, record_signal, rollback_proposal,
    SignalInput,
};
use skill_proof_core::catalog::scan_catalog;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempLedger {
    dir: PathBuf,
    path: PathBuf,
}

impl TempLedger {
    fn new(label: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let unique = format!(
            "candidates-{}-{}-{}",
            label,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let dir = base.join(unique);
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("candidates.jsonl");
        Self { dir, path }
    }
}

impl Drop for TempLedger {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sample_signal(skill: &str, kind: &str, severity: &str, evidence: &str) -> SignalInput {
    SignalInput {
        action: "edit".to_string(),
        skill: skill.to_string(),
        kind: kind.to_string(),
        signature: "missing_cargo_test".to_string(),
        severity: severity.to_string(),
        summary: "skipped cargo test".to_string(),
        evidence: evidence.to_string(),
    }
}

#[test]
fn non_blocker_requires_recurrence_and_respects_cooldown() {
    let tmp = TempLedger::new("recurrence");
    let first = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "turn-1"),
        1_000,
    );
    assert_eq!(first.recurrence, 1);
    assert_eq!(first.status, "pending");

    // 1st occurrence must stay silent (min_recurrence = 2)
    assert!(next_notification(&tmp.path, 2, 3600, 1_000, true).is_none());

    // 2nd occurrence promotes and notifies once
    let second = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "turn-2"),
        1_100,
    );
    assert_eq!(second.id, first.id);
    assert_eq!(second.recurrence, 2);
    assert_eq!(second.evidence, vec!["turn-1", "turn-2"]);

    let notified = next_notification(&tmp.path, 2, 3600, 1_100, true).expect("should notify");
    assert_eq!(notified.id, first.id);
    assert_eq!(notified.last_notified_ts, Some(1_100));

    // Inside cooldown -> silent
    assert!(next_notification(&tmp.path, 2, 3600, 2_000, true).is_none());

    // Past cooldown -> eligible again
    let again = next_notification(&tmp.path, 2, 3600, 4_700, true).expect("past cooldown");
    assert_eq!(again.id, first.id);
}

#[test]
fn blocker_notifies_immediately_and_takes_priority() {
    let tmp = TempLedger::new("blocker");
    // Regular recurring signal (recurrence 3)
    for t in 1..=3 {
        record_signal(
            &tmp.path,
            sample_signal("writing-craft", "compliance_failed", "signal", &format!("t-{t}")),
            100 + t as u64,
        );
    }
    // Single blocker (recurrence 1)
    let blocker = record_signal(
        &tmp.path,
        sample_signal("code-craft", "claim_contradiction", "blocker", "t-4"),
        200,
    );
    assert_eq!(blocker.recurrence, 1);

    let chosen = next_notification(&tmp.path, 2, 3600, 200, true).expect("blocker wins");
    assert_eq!(chosen.id, blocker.id);
    assert_eq!(chosen.severity, "blocker");
}

#[test]
fn dismiss_by_prefix_silences_future_notifications() {
    let tmp = TempLedger::new("dismiss");
    let e1 = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-1"),
        100,
    );
    record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-2"),
        200,
    );

    let short_prefix = &e1.id[..6];
    let dismissed = dismiss_candidate(&tmp.path, short_prefix).expect("dismiss by prefix");
    assert_eq!(dismissed.status, "dismissed");

    // Pending list is empty; include_all still returns it
    assert!(list_candidates(&tmp.path, false).is_empty());
    assert_eq!(list_candidates(&tmp.path, true).len(), 1);

    // Even if signal recurs, dismissed candidate does not re-notify
    record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-3"),
        300,
    );
    assert!(next_notification(&tmp.path, 2, 0, 400, true).is_none());
}

#[test]
fn extract_signals_covers_blocker_compliance_proof_and_multi_tool_no_match() {
    // 1. Claim contradiction -> blocker
    let r_claim = json!({
        "turn_id": "t-claim",
        "selected": {"name": "code-craft"},
        "decision": {"status": "selected"}
    });
    let claim = json!({"contradicted": true, "reason": "claimed_pass_without_test"});
    let sigs = extract_signals_from_receipt(r_claim.as_object().unwrap(), claim.as_object());
    assert_eq!(sigs.len(), 1);
    assert_eq!(sigs[0].kind, "claim_contradiction");
    assert_eq!(sigs[0].severity, "blocker");
    assert_eq!(sigs[0].action, "edit");

    // 2. Compliance failed
    let r_comp = json!({
        "turn_id": "t-comp",
        "selected": {"name": "skill-craft"},
        "compliance": "failed",
        "compliance_reasons": ["missing_required_tool:terminal"]
    });
    let sigs_comp = extract_signals_from_receipt(r_comp.as_object().unwrap(), None);
    assert_eq!(sigs_comp.len(), 1);
    assert_eq!(sigs_comp[0].kind, "compliance_failed");
    assert_eq!(sigs_comp[0].severity, "signal");

    // 3. Proof failed
    let r_proof = json!({
        "turn_id": "t-proof",
        "selected": {"name": "code-craft"},
        "proof": {
            "verdict": "fail",
            "requirements": [{"id": "run_tests", "status": "fail"}]
        }
    });
    let sigs_proof = extract_signals_from_receipt(r_proof.as_object().unwrap(), None);
    assert_eq!(sigs_proof.len(), 1);
    assert_eq!(sigs_proof[0].kind, "proof_failed");

    // 4. Trivial no_match (<3 tools) -> ignored
    let r_trivial = json!({
        "turn_id": "t-triv",
        "decision": {"status": "no_match"},
        "evidence": {"observed_tools": ["read_file", "search_files"]}
    });
    assert!(extract_signals_from_receipt(r_trivial.as_object().unwrap(), None).is_empty());

    // 5. Multi-tool no_match (>=3 tools) -> create candidate
    let r_multi = json!({
        "turn_id": "t-multi",
        "decision": {"status": "no_match"},
        "evidence": {"observed_tools": ["terminal", "write_file", "read_file"]}
    });
    let sigs_multi = extract_signals_from_receipt(r_multi.as_object().unwrap(), None);
    assert_eq!(sigs_multi.len(), 1);
    assert_eq!(sigs_multi[0].action, "create");
    assert_eq!(sigs_multi[0].kind, "repeated_no_match");
}

#[test]
fn format_footer_hint_renders_edit_and_create_messages() {
    let tmp = TempLedger::new("footer");
    let edit_entry = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-1"),
        100,
    );
    let edit_line = format_footer_hint(&edit_entry);
    assert!(edit_line.contains("เสนอปรับสกิล code-craft"), "{edit_line}");
    assert!(edit_line.contains(&format!("/skill-proof propose {}", edit_entry.id)), "{edit_line}");

    let create_entry = record_signal(
        &tmp.path,
        SignalInput {
            action: "create".to_string(),
            skill: "workflow:read_file+terminal+write_file".to_string(),
            kind: "repeated_no_match".to_string(),
            signature: "read_file+terminal+write_file".to_string(),
            severity: "signal".to_string(),
            summary: "no skill matched multi-tool workflow".to_string(),
            evidence: "t-2".to_string(),
        },
        200,
    );
    let create_line = format_footer_hint(&create_entry);
    assert!(create_line.contains("เสนอสร้างสกิลใหม่"), "{create_line}");
    assert!(create_line.contains(&format!("/skill-proof propose {}", create_entry.id)), "{create_line}");
}

#[test]
fn build_proposal_brief_for_edit_and_create_enforces_skill_craft_gates() {
    let tmp = TempLedger::new("brief");
    let vault = tmp.dir.join("vault");
    let skill_dir = vault.join("code-craft");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: code-craft\ndescription: Use when writing or auditing code\n---\n# code-craft\nRun tests.\n",
    )
    .unwrap();
    let mut roots = BTreeMap::new();
    roots.insert("vault".to_string(), vault.clone());
    let cat = scan_catalog(&roots);

    // Edit candidate loads current SKILL.md and line count
    let edit_entry = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-10"),
        500,
    );
    let brief = build_proposal_brief(&tmp.path, &edit_entry.id[..6], &cat, &vault)
        .expect("edit brief");
    assert_eq!(brief.candidate.id, edit_entry.id);
    assert_eq!(brief.current_lines, Some(6));
    assert!(brief.current_excerpt.as_deref().unwrap().contains("# code-craft"));
    assert!(brief.prompt_context.contains("Do NOT write or modify any file on disk yet"));
    assert!(brief.prompt_context.contains("within 60 chars"));
    assert!(brief.prompt_context.contains("<= 200 lines"));

    // Create candidate targets canonical vault slug with no current_excerpt
    let create_entry = record_signal(
        &tmp.path,
        SignalInput {
            action: "create".to_string(),
            skill: "workflow:read_file+terminal+write_file".to_string(),
            kind: "repeated_no_match".to_string(),
            signature: "read_file+terminal+write_file".to_string(),
            severity: "signal".to_string(),
            summary: "no skill matched multi-tool workflow".to_string(),
            evidence: "t-11".to_string(),
        },
        600,
    );
    let c_brief = build_proposal_brief(&tmp.path, &create_entry.id, &cat, &vault)
        .expect("create brief");
    assert!(c_brief.current_excerpt.is_none());
    assert!(c_brief
        .target_path
        .as_deref()
        .unwrap()
        .ends_with("read-file-terminal-write-file\\SKILL.md")
        || c_brief
            .target_path
            .as_deref()
            .unwrap()
            .ends_with("read-file-terminal-write-file/SKILL.md"));
    assert!(c_brief.prompt_context.contains("Draft a new skill"));
}

#[test]
fn apply_proposal_blocks_when_doctor_static_gates_fail() {
    let tmp = TempLedger::new("apply_block");
    let vault = tmp.dir.join("vault");
    let skill_dir = vault.join("code-craft");
    fs::create_dir_all(&skill_dir).unwrap();
    let original = "---\nname: code-craft\ndescription: Use when writing or auditing code\n---\n# code-craft\nRun tests.\n";
    fs::write(skill_dir.join("SKILL.md"), original).unwrap();
    let mut roots = BTreeMap::new();
    roots.insert("vault".to_string(), vault.clone());
    let cat = scan_catalog(&roots);

    let entry = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-gate"),
        700,
    );

    // 1. Over-budget description (> 60 chars) must be blocked without touching disk
    let long_desc = "---\nname: code-craft\ndescription: Use when writing, auditing, refactoring, reviewing, or debugging any code in any repository everywhere\n---\n# code-craft\nRun tests.\n";
    let r1 = apply_proposal(&tmp.path, &entry.id, long_desc, &cat, &vault, 710);
    assert!(!r1.ok);
    assert!(r1.gate_failures.iter().any(|f| f.contains("description_quality")), "{:?}", r1.gate_failures);
    assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), original);

    // 2. Over-budget SKILL.md (> 200 lines) must be blocked
    let mut huge = String::from("---\nname: code-craft\ndescription: Use when writing code\n---\n");
    for idx in 0..210 {
        huge.push_str(&format!("line {idx}\n"));
    }
    let r2 = apply_proposal(&tmp.path, &entry.id, &huge, &cat, &vault, 720);
    assert!(!r2.ok);
    assert!(r2.gate_failures.iter().any(|f| f.contains("skill_size_budget")), "{:?}", r2.gate_failures);
    assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), original);

    // 3. Dead reference pointer must be blocked
    let dead_ref = "---\nname: code-craft\ndescription: Use when writing code\n---\nSee references/missing.md\n";
    let r3 = apply_proposal(&tmp.path, &entry.id, dead_ref, &cat, &vault, 730);
    assert!(!r3.ok);
    assert!(r3.gate_failures.iter().any(|f| f.contains("reference_pointers")), "{:?}", r3.gate_failures);
    assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), original);
}

#[test]
fn apply_proposal_via_unified_diff_and_rollback_restores_previous() {
    let tmp = TempLedger::new("apply_edit_rb");
    let vault = tmp.dir.join("vault");
    let skill_dir = vault.join("code-craft");
    fs::create_dir_all(&skill_dir).unwrap();
    let original = "---\nname: code-craft\ndescription: Use when writing or auditing code\n---\n# code-craft\nRun tests.\n";
    fs::write(skill_dir.join("SKILL.md"), original).unwrap();
    let mut roots = BTreeMap::new();
    roots.insert("vault".to_string(), vault.clone());
    let cat = scan_catalog(&roots);

    let entry = record_signal(
        &tmp.path,
        sample_signal("code-craft", "compliance_failed", "signal", "t-edit"),
        800,
    );

    let llm_reply = "Summary:\n1. Problem: missed test check\n2. Change: require cargo test\n3. Impact: fewer false passes\n\n```diff\n--- a/SKILL.md\n+++ b/SKILL.md\n@@ -4,3 +4,4 @@\n ---\n # code-craft\n Run tests.\n+Always verify with cargo test before claiming pass.\n```\n";
    let applied = apply_proposal(&tmp.path, &entry.id[..6], llm_reply, &cat, &vault, 810);
    assert!(applied.ok, "apply failed: {:?} gates={:?}", applied.error, applied.gate_failures);
    assert!(applied.backup_path.is_some());
    let updated = fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
    assert!(updated.contains("Always verify with cargo test before claiming pass."));

    // Candidate status updated to applied (no longer pending)
    assert!(list_candidates(&tmp.path, false).is_empty());
    let all = list_candidates(&tmp.path, true);
    assert_eq!(all[0].status, "applied");

    // Single-command rollback restores exact original file
    let rb = rollback_proposal(&tmp.path, &entry.id[..6]);
    assert!(rb.ok, "rollback failed: {:?}", rb.error);
    assert_eq!(rb.restored, "restored_previous");
    assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), original);
    assert_eq!(list_candidates(&tmp.path, true)[0].status, "rolled_back");
}

#[test]
fn apply_proposal_create_and_rollback_removes_created_skill() {
    let tmp = TempLedger::new("apply_create_rb");
    let vault = tmp.dir.join("vault");
    fs::create_dir_all(&vault).unwrap();
    let mut roots = BTreeMap::new();
    roots.insert("vault".to_string(), vault.clone());
    let cat = scan_catalog(&roots);

    let entry = record_signal(
        &tmp.path,
        SignalInput {
            action: "create".to_string(),
            skill: "workflow:cargo+git+pytest".to_string(),
            kind: "repeated_no_match".to_string(),
            signature: "cargo+git+pytest".to_string(),
            severity: "signal".to_string(),
            summary: "repeated release check".to_string(),
            evidence: "t-create".to_string(),
        },
        900,
    );

    let llm_reply = "Draft:\n```markdown\n---\nname: cargo-git-pytest\ndescription: Use when running release checks across cargo and pytest\n---\n# cargo-git-pytest\nRun cargo test, pytest, and git status.\n```\n";
    let applied = apply_proposal(&tmp.path, &entry.id, llm_reply, &cat, &vault, 910);
    assert!(applied.ok, "create apply failed: {:?} gates={:?}", applied.error, applied.gate_failures);
    let created_path = vault.join("cargo-git-pytest").join("SKILL.md");
    assert!(created_path.is_file());

    let rb = rollback_proposal(&tmp.path, &entry.id);
    assert!(rb.ok, "create rollback failed: {:?}", rb.error);
    assert_eq!(rb.restored, "removed_created");
    assert!(!created_path.exists());
    assert!(!vault.join("cargo-git-pytest").exists());
    assert_eq!(list_candidates(&tmp.path, true)[0].status, "rolled_back");
}
