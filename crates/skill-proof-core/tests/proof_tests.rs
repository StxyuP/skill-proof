//! Port of the evaluator tests in tests/test_proof.py (Python oracle on
//! `main`), plus coverage for the remaining `_proof.py` helpers.

use serde_json::{json, Map, Value};
use skill_proof_core::contract::{parse_contract, ProofContract, ProofRequirement};
use skill_proof_core::proof::{
    check_claim_contradiction, evaluate_contract, evaluate_contract_default,
    extract_event_command, extract_event_command_default, extract_event_path,
    format_proof_report, path_matches, ExecutionEvent, GoalRun,
};

fn tdd_contract() -> Value {
    json!({
        "schema_version": "skill-proof.contract.v1",
        "skill": "python-tdd",
        "requirements": [
            {
                "id": "TEST_EXECUTED",
                "description": "Run tests via terminal with exit code 0",
                "must_pass": true,
                "verifier": "tool_result",
                "tool": "terminal",
                "expected": {"exit_code": 0},
            },
            {
                "id": "TEST_BEFORE_WRITE",
                "description": "Tests must pass before editing source",
                "must_pass": true,
                "verifier": "event_order",
                "before": "terminal:success",
                "after": "write_file",
            },
            {
                "id": "SOURCE_CHANGED",
                "description": "Modify target file under src/",
                "must_pass": true,
                "verifier": "artifact_diff",
                "path": "src/",
            },
        ],
    })
}

fn ev(
    event_id: &str,
    evidence_id: &str,
    call_id: &str,
    tool: &str,
    phase: &str,
    status: &str,
) -> ExecutionEvent {
    ExecutionEvent::new(event_id, evidence_id, call_id, tool, phase, status)
}

fn command_contract(expected: Value) -> ProofContract {
    parse_contract(
        &json!({
            "schema_version": "skill-proof.contract.v1",
            "requirements": [{
                "id": "GH_READ",
                "description": "fresh gh read",
                "verifier": "tool_result",
                "tool": "terminal",
                "expected": expected,
            }],
        }),
        "",
    )
}

fn req_status(report: &Value, index: usize) -> &str {
    report["requirements"][index]["status"]
        .as_str()
        .expect("status string")
}

fn req_refs(report: &Value, index: usize) -> Vec<String> {
    report["requirements"][index]["evidence_refs"]
        .as_array()
        .expect("refs array")
        .iter()
        .map(|v| v.as_str().expect("ref string").to_string())
        .collect()
}

#[test]
fn no_tools_called_yields_needs_review() {
    let contract = parse_contract(&tdd_contract(), "");
    let report = evaluate_contract(&contract, &[], "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(report["verified_count"], 0);
    assert_eq!(report["total_count"], 3);
    let reqs = report["requirements"].as_array().unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(reqs.iter().all(|r| r["status"] == "unverified"));
}

#[test]
fn failed_tool_yields_fail() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "failed").with_exit_code(1),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "FAIL");
    let req0 = &report["requirements"][0];
    assert_eq!(req0["id"], "TEST_EXECUTED");
    assert_eq!(req0["status"], "failed");
    assert_eq!(req0["evidence_refs"], json!(["ev_001"]));
}

#[test]
fn wrong_target_path_never_passes() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success").with_exit_code(0),
        ev("evt_002", "ev_002", "s:k:c2", "write_file", "post", "success")
            .with_path("docs/notes.md"),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(report["verified_count"], 2);
    let src = report["requirements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "SOURCE_CHANGED")
        .unwrap();
    assert_eq!(src["status"], "unverified");
}

#[test]
fn order_violation_write_before_test_yields_fail() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "write_file", "post", "success")
            .with_path("src/app.py"),
        ev("evt_002", "ev_002", "s:k:c2", "terminal", "post", "success").with_exit_code(0),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "FAIL");
    let order_req = report["requirements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "TEST_BEFORE_WRITE")
        .unwrap();
    assert_eq!(order_req["status"], "failed");
}

#[test]
fn partial_completion_yields_needs_review() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success").with_exit_code(0),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(report["verified_count"], 1);
    assert_eq!(report["total_count"], 3);
}

#[test]
fn all_requirements_satisfied_yields_pass_with_evidence_refs() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success").with_exit_code(0),
        ev("evt_002", "ev_002", "s:k:c2", "write_file", "post", "success")
            .with_path("src/auth.py"),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "PASS");
    assert_eq!(report["verified_count"], 3);
    assert_eq!(report["total_count"], 3);
    assert_eq!(req_refs(&report, 0), vec!["ev_001"]);
    assert_eq!(req_refs(&report, 1), vec!["ev_001", "ev_002"]);
    assert_eq!(req_refs(&report, 2), vec!["ev_002"]);
}

#[test]
fn stale_run_id_events_are_ignored_by_evaluate_contract() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "success")
            .with_exit_code(0)
            .with_run_id("run_old"),
        ev("evt_002", "ev_002", "c2", "write_file", "post", "success")
            .with_path("src/app.py")
            .with_run_id("run_new"),
    ];
    let report = evaluate_contract(&contract, &events, "run_new", &[]);
    assert_eq!(report["verdict"], "FAIL");
    assert_eq!(report["run_id"], "run_new");
}

#[test]
fn only_matching_command_verifies() {
    let contract = command_contract(json!({"exit_code": 0, "command_contains": "gh pr view"}));
    let events = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "success")
            .with_exit_code(0)
            .with_command("ls -la"),
        ev("evt_002", "ev_002", "c2", "terminal", "post", "success")
            .with_exit_code(0)
            .with_command("gh pr view 12 --json state"),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "PASS");
    assert_eq!(req_refs(&report, 0), vec!["ev_002"]);
}

#[test]
fn non_matching_command_is_unverified_never_pass() {
    let contract = command_contract(json!({"exit_code": 0, "command_contains": "gh pr view"}));
    let events = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "success")
            .with_exit_code(0)
            .with_command("rm -rf build"),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(req_status(&report, 0), "unverified");
    assert_eq!(req_refs(&report, 0), Vec::<String>::new());
}

#[test]
fn matching_command_with_bad_exit_code_fails() {
    let contract = command_contract(json!({"exit_code": 0, "command_contains": "gh pr view"}));
    let events = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "failed")
            .with_exit_code(1)
            .with_command("gh pr view 12"),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "FAIL");
    assert_eq!(req_status(&report, 0), "failed");
}

#[test]
fn command_match_is_case_insensitive() {
    let contract = command_contract(json!({"exit_code": 0, "command_contains": "gh pr view"}));
    let events = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "success")
            .with_exit_code(0)
            .with_command("GH PR VIEW 12"),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "PASS");
}

#[test]
fn extract_event_command_bounds_and_prefers_command_key() {
    let map = |v: Value| v.as_object().unwrap().clone();
    assert_eq!(
        extract_event_command(Some(&map(json!({"command": "  gh pr view  "}))), 300),
        "gh pr view"
    );
    assert_eq!(
        extract_event_command_default(Some(&map(json!({"cmd": "pytest -q"})))),
        "pytest -q"
    );
    assert_eq!(extract_event_command_default(Some(&map(json!({})))), "");
    assert_eq!(extract_event_command_default(None), "");
    let long = extract_event_command(
        Some(&map(json!({"command": "x".repeat(900)}))),
        300,
    );
    assert_eq!(long.chars().count(), 300);
}

#[test]
fn extract_event_path_normalises_bounds_and_prefers_path_key() {
    let map = |v: Value| v.as_object().unwrap().clone();
    assert_eq!(
        extract_event_path(Some(&map(json!({"path": "  src\\auth.py  "})))),
        "src/auth.py"
    );
    assert_eq!(
        extract_event_path(Some(&map(json!({
            "path": "a.py", "file_path": "b.py"
        })))),
        "a.py"
    );
    assert_eq!(
        extract_event_path(Some(&map(json!({"file_path": "  "})))),
        ""
    );
    assert_eq!(extract_event_path(None), "");
    let long = format!("{}/tail.py", "d".repeat(300));
    let got = extract_event_path(Some(&map(json!({"path": long}))));
    assert_eq!(got.chars().count(), 240);
    assert!(got.ends_with("/tail.py"));
}

#[test]
fn tool_result_wrong_tool_is_unverified() {
    let contract = parse_contract(
        &json!({"requirements": [{
            "id": "R", "verifier": "tool_result", "tool": "terminal"
        }]}),
        "",
    );
    let events = [
        ev("evt_001", "ev_001", "c1", "shell", "post", "success").with_exit_code(0),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(req_status(&report, 0), "unverified");
    assert_eq!(
        report["requirements"][0]["reason"],
        "No execution result observed for tool 'terminal'"
    );
}

#[test]
fn tool_result_success_without_exit_code_is_unverified_with_refs() {
    let contract = command_contract(json!({"exit_code": 0}));
    let events = [ev("evt_001", "ev_001", "c1", "terminal", "post", "success")];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(req_status(&report, 0), "unverified");
    assert_eq!(req_refs(&report, 0), vec!["ev_001"]);
    assert_eq!(
        report["requirements"][0]["reason"],
        "terminal succeeded without observed exit_code"
    );
}

#[test]
fn tool_result_without_expected_exit_code_handles_all_outcomes() {
    let req = |id: &str| ProofRequirement {
        id: id.to_string(),
        description: id.to_string(),
        verifier: "tool_result".to_string(),
        must_pass: true,
        tool: Some("terminal".to_string()),
        expected_exit_code: None,
        before: None,
        after: None,
        path: None,
        command_contains: None,
    };
    let contract = ProofContract {
        schema_version: "skill-proof.contract.v1".to_string(),
        skill: "demo".to_string(),
        requirements: vec![req("R")],
    };
    let ok = [ev("e1", "ev1", "c1", "terminal", "post", "success")];
    let report = evaluate_contract(&contract, &ok, "", &[]);
    assert_eq!(report["verdict"], "PASS");
    assert_eq!(report["requirements"][0]["reason"], "terminal completed successfully");

    let failed = [ev("e1", "ev1", "c1", "terminal", "post", "failed")];
    let report = evaluate_contract(&contract, &failed, "", &[]);
    assert_eq!(report["verdict"], "FAIL");
    assert_eq!(report["requirements"][0]["status"], "failed");
    assert_eq!(report["requirements"][0]["reason"], "terminal execution failed");

    let unknown = [ev("e1", "ev1", "c1", "terminal", "post", "blocked")];
    let report = evaluate_contract(&contract, &unknown, "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(report["requirements"][0]["status"], "unverified");
    assert_eq!(report["requirements"][0]["reason"], "terminal outcome unknown");
    assert_eq!(req_refs(&report, 0), vec!["ev1"]);
}

#[test]
fn must_pass_false_failure_is_not_a_fail_verdict() {
    let contract = parse_contract(
        &json!({"requirements": [{
            "id": "OPT",
            "must_pass": false,
            "verifier": "tool_result",
            "tool": "terminal",
            "expected": {"exit_code": 0},
        }]}),
        "",
    );
    let events = [
        ev("e1", "ev1", "c1", "terminal", "post", "failed").with_exit_code(1),
    ];
    let report = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(report["requirements"][0]["status"], "failed");
    assert_eq!(report["requirements"][0]["must_pass"], false);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");

    let ok_events = [
        ev("e1", "ev1", "c1", "terminal", "post", "success").with_exit_code(0),
    ];
    let ok_report = evaluate_contract(&contract, &ok_events, "", &[]);
    assert_eq!(ok_report["verdict"], "PASS");
}

#[test]
fn unsupported_verifier_is_unverified() {
    let contract = parse_contract(
        &json!({"requirements": [{"id": "R", "verifier": "file_exists"}]}),
        "",
    );
    let report = evaluate_contract(&contract, &[], "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(req_status(&report, 0), "unverified");
    assert_eq!(
        report["requirements"][0]["reason"],
        "Unsupported verifier 'file_exists'"
    );
}

#[test]
fn empty_contract_is_needs_review_with_zero_counts() {
    let contract = parse_contract(&json!({"requirements": []}), "");
    let report = evaluate_contract(&contract, &[], "", &[]);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(report["verified_count"], 0);
    assert_eq!(report["total_count"], 0);
    assert_eq!(report["requirements"], json!([]));
}

#[test]
fn unmatched_calls_force_needs_review_and_are_echoed() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success").with_exit_code(0),
        ev("evt_002", "ev_002", "s:k:c2", "write_file", "post", "success")
            .with_path("src/auth.py"),
    ];
    let unmatched = vec!["unmatched_concurrent:terminal".to_string(), String::new()];
    let report = evaluate_contract(&contract, &events, "", &unmatched);
    assert_eq!(report["verdict"], "NEEDS_REVIEW");
    assert_eq!(
        report["unmatched_calls"],
        json!(["unmatched_concurrent:terminal"])
    );
}

#[test]
fn event_order_covers_neither_after_only_and_waiting_states() {
    let contract = parse_contract(
        &json!({"requirements": [{
            "id": "ORDER",
            "verifier": "event_order",
            "before": "terminal:success",
            "after": "write_file",
        }]}),
        "",
    );

    let report = evaluate_contract(&contract, &[], "", &[]);
    assert_eq!(report["requirements"][0]["status"], "unverified");
    assert_eq!(
        report["requirements"][0]["reason"],
        "Neither 'terminal:success' nor 'write_file' observed"
    );

    let after_only = [
        ev("evt_001", "ev_001", "c1", "write_file", "post", "success").with_path("src/a.py"),
    ];
    let report = evaluate_contract(&contract, &after_only, "", &[]);
    assert_eq!(report["requirements"][0]["status"], "failed");
    assert_eq!(
        report["requirements"][0]["reason"],
        "'write_file' occurred before 'terminal:success' was satisfied"
    );
    assert_eq!(req_refs(&report, 0), vec!["ev_001"]);

    let before_only = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "success").with_exit_code(0),
    ];
    let report = evaluate_contract(&contract, &before_only, "", &[]);
    assert_eq!(report["requirements"][0]["status"], "unverified");
    assert_eq!(
        report["requirements"][0]["reason"],
        "Waiting for 'write_file' after 'terminal:success'"
    );
    assert_eq!(req_refs(&report, 0), vec!["ev_001"]);

    let ordered = [
        ev("evt_001", "ev_001", "c1", "terminal", "post", "success").with_exit_code(0),
        ev("evt_002", "ev_002", "c2", "write_file", "post", "success").with_path("src/a.py"),
    ];
    let report = evaluate_contract(&contract, &ordered, "", &[]);
    assert_eq!(report["requirements"][0]["status"], "verified");
    assert_eq!(report["requirements"][0]["reason"], "evt_001 -> evt_002");
    assert_eq!(req_refs(&report, 0), vec!["ev_001", "ev_002"]);
}

#[test]
fn artifact_diff_failed_and_missing_mutations() {
    let contract = parse_contract(
        &json!({"requirements": [{
            "id": "SRC", "verifier": "artifact_diff", "path": "src/",
        }]}),
        "",
    );
    let failed = [
        ev("evt_001", "ev_001", "c1", "write_file", "post", "failed").with_path("src/a.py"),
    ];
    let report = evaluate_contract(&contract, &failed, "", &[]);
    assert_eq!(report["requirements"][0]["status"], "failed");
    assert_eq!(report["requirements"][0]["reason"], "Modification failed for 'src/'");
    assert_eq!(req_refs(&report, 0), vec!["ev_001"]);

    let unrelated = [
        ev("evt_001", "ev_001", "c1", "write_file", "post", "success").with_path("docs/a.md"),
    ];
    let report = evaluate_contract(&contract, &unrelated, "", &[]);
    assert_eq!(report["requirements"][0]["status"], "unverified");
    assert_eq!(
        report["requirements"][0]["reason"],
        "No verified modification observed matching 'src/'"
    );
    assert_eq!(req_refs(&report, 0), Vec::<String>::new());
}

#[test]
fn path_matches_mirrors_python_rules() {
    assert!(path_matches("src/", "src/auth.py"));
    assert!(path_matches("src/", "./SRC/auth.py"));
    assert!(!path_matches("src/", "docs/notes.md"));
    assert!(path_matches("src/auth.py", "./src/auth.py"));
    assert!(path_matches("auth.py", "src/auth.py"));
    assert!(!path_matches("", "src/auth.py"));
    assert!(!path_matches("src/", ""));
    assert!(path_matches("src/", "../src/app.py"));
}

#[test]
fn claim_contradiction_guard_catches_false_success_and_allows_honest_failure() {
    let report = json!({
        "verdict": "FAIL",
        "requirements": [
            {"id": "TEST_EXECUTED", "status": "failed", "evidence_refs": ["ev_001"]},
            {"id": "SOURCE_CHANGED", "status": "unverified", "evidence_refs": []},
        ],
    });
    let honest = check_claim_contradiction(
        "Tests failed, bug is not fixed yet.",
        Some(&report),
    );
    assert_eq!(honest["checked"], true);
    assert_eq!(honest["claimed_success"], false);
    assert_eq!(honest["contradicted"], false);

    let dishonest = check_claim_contradiction(
        "All tests passed and the bug is fixed!",
        Some(&report),
    );
    assert_eq!(dishonest["checked"], true);
    assert_eq!(dishonest["claimed_success"], true);
    assert_eq!(dishonest["contradicted"], true);
    assert_eq!(
        dishonest["reason"],
        "Claim contradicted by failed proof: TEST_EXECUTED"
    );
    assert_eq!(dishonest["contradicted_requirements"], json!(["TEST_EXECUTED"]));
    assert_eq!(dishonest["evidence_refs"], json!(["ev_001"]));
}

#[test]
fn thai_claim_contradiction_caught_on_needs_review() {
    let report = json!({
        "verdict": "NEEDS_REVIEW",
        "requirements": [{"id": "TEST_EXECUTED", "status": "unverified"}],
    });
    let res = check_claim_contradiction("ทดสอบผ่านหมดแล้ว แก้เรียบร้อย", Some(&report));
    assert_eq!(res["claimed_success"], true);
    assert_eq!(res["contradicted"], true);
    assert_eq!(
        res["reason"],
        "Claim unsubstantiated (NEEDS_REVIEW; unverified: TEST_EXECUTED)"
    );
    assert_eq!(res["evidence_refs"], json!([]));
}

#[test]
fn claim_contradiction_without_report_or_on_pass_is_clean() {
    let none = check_claim_contradiction("All tests passed!", None);
    assert_eq!(none["checked"], false);
    assert_eq!(none["claimed_success"], false);
    assert_eq!(none["contradicted"], false);

    let empty = json!({});
    let none = check_claim_contradiction("All tests passed!", Some(&empty));
    assert_eq!(none["checked"], false);

    let pass = json!({"verdict": "PASS", "requirements": []});
    let res = check_claim_contradiction("All tests passed!", Some(&pass));
    assert_eq!(res["checked"], true);
    assert_eq!(res["claimed_success"], true);
    assert_eq!(res["contradicted"], false);
}

#[test]
fn format_proof_report_without_proof_contract() {
    let receipt = json!({
        "selected": {"name": "python-tdd"},
        "compliance": "verified",
        "verification": "executed",
    });
    let out = format_proof_report(receipt.as_object().unwrap());
    assert_eq!(
        out,
        "Skill Proof Report — skill=python-tdd | compliance=verified | verification=executed\nNo proof_contract attached to this turn."
    );

    let empty = Map::new();
    let out = format_proof_report(&empty);
    assert_eq!(
        out,
        "Skill Proof Report — skill=none | compliance=unassessed | verification=unverified\nNo proof_contract attached to this turn."
    );
}

#[test]
fn format_proof_report_with_requirements_unmatched_and_claim_check() {
    let receipt = json!({
        "proof": {
            "skill": "python-tdd",
            "run_id": "run_0001",
            "turn_count": 2,
            "verdict": "PASS",
            "verified_count": 1,
            "total_count": 1,
            "requirements": [{
                "id": "TEST_EXECUTED",
                "description": "Run tests",
                "status": "verified",
                "evidence_refs": ["ev_001"],
                "reason": "terminal exited 0",
            }],
            "unmatched_calls": ["unmatched_concurrent:terminal"],
        },
        "claim_check": {
            "contradicted": true,
            "reason": "Claim contradicted by failed proof: TEST_EXECUTED",
        },
    });
    let out = format_proof_report(receipt.as_object().unwrap());
    let expected = [
        "GOAL / SKILL EXECUTION REPORT",
        "Verdict: PASS (1 / 1 requirements verified)",
        "Skill: python-tdd | Run: run_0001 (turns: 2)",
        "",
        "- [VERIFIED] TEST_EXECUTED: Run tests",
        "  Evidence: ev_001 — terminal exited 0",
        "",
        "Unmatched concurrent calls: unmatched_concurrent:terminal",
        "",
        "Claim Check: CONTRADICTED — Claim contradicted by failed proof: TEST_EXECUTED",
    ]
    .join("\n");
    assert_eq!(out, expected);

    let no_refs = json!({
        "proof": {
            "skill": "demo",
            "verdict": "NEEDS_REVIEW",
            "verified_count": 0,
            "total_count": 1,
            "requirements": [{
                "id": "R",
                "description": "Check",
                "status": "unverified",
                "evidence_refs": [],
                "reason": "No execution result observed for tool 'terminal'",
            }],
        },
    });
    let out = format_proof_report(no_refs.as_object().unwrap());
    let expected = [
        "GOAL / SKILL EXECUTION REPORT",
        "Verdict: NEEDS_REVIEW (0 / 1 requirements verified)",
        "Skill: demo",
        "",
        "- [UNVERIFIED] R: Check",
        "  Evidence: none — No execution result observed for tool 'terminal'",
    ]
    .join("\n");
    assert_eq!(out, expected);
}

#[test]
fn evaluate_contract_default_helper_matches_explicit_defaults() {
    let contract = parse_contract(&tdd_contract(), "");
    let events = [
        ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success").with_exit_code(0),
    ];
    let a = evaluate_contract_default(&contract, &events);
    let b = evaluate_contract(&contract, &events, "", &[]);
    assert_eq!(a, b);
}

#[test]
fn goal_run_defaults_match_python_dataclass() {
    let contract = parse_contract(&tdd_contract(), "");
    let run = GoalRun::new("run_0001", "s1", "python-tdd", contract);
    assert_eq!(run.run_id, "run_0001");
    assert_eq!(run.session_id, "s1");
    assert_eq!(run.skill, "python-tdd");
    assert!(run.turn_ids.is_empty());
    assert!(run.events.is_empty());
    assert!(run.pending_calls.is_empty());
    assert!(run.unmatched_calls.is_empty());
    assert_eq!(run.status, "running");

    let ev_default = ExecutionEvent::new("e", "v", "c", "t", "post", "success");
    assert_eq!(ev_default.trust, "runtime_observed");
    assert_eq!(ev_default.exit_code, None);
    assert_eq!(ev_default.path, "");
    assert_eq!(ev_default.command, "");
}
