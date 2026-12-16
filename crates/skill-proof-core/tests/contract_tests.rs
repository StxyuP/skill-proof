//! Port of tests/test_proof_contract_diag.py + the parsing tests in
//! tests/test_proof.py (Python oracle on `main`).

use serde_json::{json, Value};
use skill_proof_core::contract::{
    contract_from_data, parse_contract, parse_contract_with_diagnostic, parse_yaml_style_contract,
    ProofContract,
};

fn parse(raw: Value, skill: &str) -> (ProofContract, Option<String>) {
    parse_contract_with_diagnostic(&raw, skill)
}

#[test]
fn yaml_style_contract_parses() {
    let raw = json!("{\n  \"schema_version\": \"x\",\n  \"requirements\": []\n}");
    let (_c, err) = parse(raw, "demo");
    assert!(err.is_none());

    let yaml_raw = json!("schema_version: x\nrequirements: []");
    let (_c2, err2) = parse(yaml_raw, "demo");
    assert!(err2.is_none());
}

#[test]
fn broken_contract_reports_error_not_silent_empty() {
    let (_c, err) = parse(json!("{not json"), "demo");
    let err = err.expect("error expected");
    assert!(err.contains("demo"), "{err}");
}

#[test]
fn indent_eaten_yaml_field_is_not_silent_empty() {
    let (_c, err) = parse(json!("requirements:\n  - id: r1\nverifier: tool_result"), "demo");
    let err = err.expect("error expected");
    assert!(err.contains("demo"), "{err}");
}

#[test]
fn inline_flow_requirements_is_not_silent_empty() {
    let (_c, err) = parse(json!("requirements: [{\"id\":\"r1\",\"verifier\":\"tool_result\"}]"), "demo");
    let err = err.expect("error expected");
    assert!(err.contains("demo"), "{err}");
}

#[test]
fn missing_verifier_yaml_is_not_silent_empty() {
    let (_c, err) = parse(json!("requirements:\n  - id: r1\n    tool: terminal"), "demo");
    let err = err.expect("error expected");
    assert!(err.contains("demo"), "{err}");
}

#[test]
fn missing_verifier_json_is_not_silent_empty() {
    let (_c, err) = parse(json!("{\"requirements\":[{\"id\":\"r1\",\"tool\":\"terminal\"}]}"), "demo");
    let err = err.expect("error expected");
    assert!(err.contains("demo"), "{err}");
}

#[test]
fn expected_first_in_yaml_item_keeps_nested_exit_code() {
    let raw = json!(
        "requirements:\n  - expected:\n      exit_code: 3\n    id: r1\n    verifier: tool_result\n"
    );
    let (contract, err) = parse(raw, "demo");
    assert!(err.is_none(), "{err:?}");
    assert_eq!(contract.requirements.len(), 1);
    assert_eq!(contract.requirements[0].expected_exit_code, Some(3));
}

fn contract_with_expected(expected: Value) -> ProofContract {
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

#[test]
fn parse_reads_command_contains_from_expected() {
    let contract = contract_with_expected(json!({"exit_code": 0, "command_contains": "gh pr view"}));
    assert_eq!(contract.requirements[0].command_contains.as_deref(), Some("gh pr view"));
}

#[test]
fn parse_reads_command_contains_from_top_level() {
    let contract = parse_contract(
        &json!({"requirements": [{
            "id": "A", "verifier": "tool_result", "tool": "terminal", "command_contains": "gh",
        }]}),
        "",
    );
    assert_eq!(contract.requirements[0].command_contains.as_deref(), Some("gh"));
}

#[test]
fn blank_command_contains_is_ignored() {
    let contract = contract_with_expected(json!({"exit_code": 0, "command_contains": "   "}));
    assert_eq!(contract.requirements[0].command_contains, None);
}

#[test]
fn tool_result_defaults_expected_exit_to_zero_and_other_verifiers_to_none() {
    let contract = parse_contract(
        &json!({"requirements": [
            {"id": "a", "verifier": "tool_result"},
            {"id": "b", "verifier": "file_exists"},
            {"id": "c", "verifier": "tool_result", "expected_exit_code": 2},
            {"id": "d", "verifier": "tool_result", "expected": {"exit_code": 7}},
        ]}),
        "",
    );
    assert_eq!(contract.requirements[0].expected_exit_code, Some(0));
    assert_eq!(contract.requirements[1].expected_exit_code, None);
    assert_eq!(contract.requirements[2].expected_exit_code, Some(2));
    assert_eq!(contract.requirements[3].expected_exit_code, Some(7));
}

#[test]
fn yaml_parser_rejects_non_contract_text() {
    assert!(parse_yaml_style_contract("just some prose").is_none());
    assert!(parse_yaml_style_contract("").is_none());
    assert!(parse_yaml_style_contract("# only comments").is_none());
}

#[test]
fn contract_data_error_rejects_non_list_requirements() {
    let data = json!({"requirements": "nope"});
    let err = contract_from_data(data.as_object().unwrap(), "x");
    assert!(err.is_empty());
    let parsed = parse_contract_with_diagnostic(&json!({"requirements": "nope"}), "x");
    assert!(parsed.1.unwrap().contains("requirements must be a list of mappings"));
}
