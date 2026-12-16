"""Differential parity: Python oracle vs Rust for proof-contract evaluation.

Usage:
    python scripts/parity/proof_parity.py

Runs `evaluate_contract` from `skill_proof/_proof.py` (the oracle on `main`)
over a list of `{contract, events}` scenarios and compares the JSON payloads
against the Rust `proof_dump` example. Exit code 0 = identical.
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof._proof import ExecutionEvent, evaluate_contract, parse_contract  # noqa: E402


TDD_CONTRACT = {
    "schema_version": "skill-proof.contract.v1",
    "skill": "python-tdd",
    "requirements": [
        {
            "id": "TEST_EXECUTED",
            "description": "Run tests via terminal with exit code 0",
            "must_pass": True,
            "verifier": "tool_result",
            "tool": "terminal",
            "expected": {"exit_code": 0},
        },
        {
            "id": "TEST_BEFORE_WRITE",
            "description": "Tests must pass before editing source",
            "must_pass": True,
            "verifier": "event_order",
            "before": "terminal:success",
            "after": "write_file",
        },
        {
            "id": "SOURCE_CHANGED",
            "description": "Modify target file under src/",
            "must_pass": True,
            "verifier": "artifact_diff",
            "path": "src/",
        },
    ],
}


def ev(
    event_id: str,
    evidence_id: str,
    call_id: str,
    tool: str,
    phase: str,
    status: str,
    **extra,
) -> dict:
    item = {
        "event_id": event_id,
        "evidence_id": evidence_id,
        "call_id": call_id,
        "tool": tool,
        "phase": phase,
        "status": status,
    }
    item.update(extra)
    return item


def command_contract(expected: dict) -> dict:
    return {
        "schema_version": "skill-proof.contract.v1",
        "requirements": [
            {
                "id": "GH_READ",
                "description": "fresh gh read",
                "verifier": "tool_result",
                "tool": "terminal",
                "expected": expected,
            }
        ],
    }


def single_req(verifier: str, **fields) -> dict:
    req = {"id": "R", "description": "single requirement", "verifier": verifier}
    req.update(fields)
    return {"schema_version": "skill-proof.contract.v1", "requirements": [req]}


SCENARIOS = [
    {
        "name": "tdd_no_events",
        "contract": TDD_CONTRACT,
        "events": [],
    },
    {
        "name": "tdd_failed_tool",
        "contract": TDD_CONTRACT,
        "events": [
            ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "failed", exit_code=1)
        ],
    },
    {
        "name": "tdd_wrong_path",
        "contract": TDD_CONTRACT,
        "events": [
            ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success", exit_code=0),
            ev(
                "evt_002",
                "ev_002",
                "s:k:c2",
                "write_file",
                "post",
                "success",
                path="docs/notes.md",
            ),
        ],
    },
    {
        "name": "tdd_order_violation",
        "contract": TDD_CONTRACT,
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "s:k:c1",
                "write_file",
                "post",
                "success",
                path="src/app.py",
            ),
            ev("evt_002", "ev_002", "s:k:c2", "terminal", "post", "success", exit_code=0),
        ],
    },
    {
        "name": "tdd_partial",
        "contract": TDD_CONTRACT,
        "events": [
            ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success", exit_code=0)
        ],
    },
    {
        "name": "tdd_pass",
        "contract": TDD_CONTRACT,
        "events": [
            ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success", exit_code=0),
            ev(
                "evt_002",
                "ev_002",
                "s:k:c2",
                "write_file",
                "post",
                "success",
                path="src/auth.py",
            ),
        ],
    },
    {
        "name": "stale_run_id_ignored",
        "contract": TDD_CONTRACT,
        "run_id": "run_new",
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "terminal",
                "post",
                "success",
                exit_code=0,
                run_id="run_old",
            ),
            ev(
                "evt_002",
                "ev_002",
                "c2",
                "write_file",
                "post",
                "success",
                path="src/app.py",
                run_id="run_new",
            ),
        ],
    },
    {
        "name": "command_only_matching_verifies",
        "contract": command_contract({"exit_code": 0, "command_contains": "gh pr view"}),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "terminal",
                "post",
                "success",
                exit_code=0,
                command="ls -la",
            ),
            ev(
                "evt_002",
                "ev_002",
                "c2",
                "terminal",
                "post",
                "success",
                exit_code=0,
                command="gh pr view 12 --json state",
            ),
        ],
    },
    {
        "name": "command_non_matching_unverified",
        "contract": command_contract({"exit_code": 0, "command_contains": "gh pr view"}),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "terminal",
                "post",
                "success",
                exit_code=0,
                command="rm -rf build",
            )
        ],
    },
    {
        "name": "command_bad_exit_fails",
        "contract": command_contract({"exit_code": 0, "command_contains": "gh pr view"}),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "terminal",
                "post",
                "failed",
                exit_code=1,
                command="gh pr view 12",
            )
        ],
    },
    {
        "name": "command_case_insensitive",
        "contract": command_contract({"exit_code": 0, "command_contains": "gh pr view"}),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "terminal",
                "post",
                "success",
                exit_code=0,
                command="GH PR VIEW 12",
            )
        ],
    },
    {
        "name": "exit_code_expected_nonzero",
        "contract": command_contract({"exit_code": 2}),
        "events": [
            ev("evt_001", "ev_001", "c1", "terminal", "post", "success", exit_code=2)
        ],
    },
    {
        "name": "exit_code_mismatch",
        "contract": command_contract({"exit_code": 2}),
        "events": [
            ev("evt_001", "ev_001", "c1", "terminal", "post", "success", exit_code=0)
        ],
    },
    {
        "name": "success_without_exit_code",
        "contract": command_contract({"exit_code": 0}),
        "events": [ev("evt_001", "ev_001", "c1", "terminal", "post", "success")],
    },
    {
        "name": "wrong_tool",
        "contract": single_req("tool_result", tool="terminal"),
        "events": [
            ev("evt_001", "ev_001", "c1", "shell", "post", "success", exit_code=0)
        ],
    },
    {
        "name": "must_pass_false_failure",
        "contract": single_req(
            "tool_result",
            tool="terminal",
            must_pass=False,
            expected={"exit_code": 0},
        ),
        "events": [
            ev("evt_001", "ev_001", "c1", "terminal", "post", "failed", exit_code=1)
        ],
    },
    {
        "name": "must_pass_false_verified",
        "contract": single_req(
            "tool_result",
            tool="terminal",
            must_pass=False,
            expected={"exit_code": 0},
        ),
        "events": [
            ev("evt_001", "ev_001", "c1", "terminal", "post", "success", exit_code=0)
        ],
    },
    {
        "name": "unsupported_verifier",
        "contract": single_req("file_exists", path="src/a.py"),
        "events": [],
    },
    {
        "name": "event_order_neither",
        "contract": single_req(
            "event_order", before="terminal:success", after="write_file"
        ),
        "events": [],
    },
    {
        "name": "event_order_after_only",
        "contract": single_req(
            "event_order", before="terminal:success", after="write_file"
        ),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "write_file",
                "post",
                "success",
                path="src/a.py",
            )
        ],
    },
    {
        "name": "event_order_waiting",
        "contract": single_req(
            "event_order", before="terminal:success", after="write_file"
        ),
        "events": [
            ev("evt_001", "ev_001", "c1", "terminal", "post", "success", exit_code=0)
        ],
    },
    {
        "name": "event_order_spec_casefold",
        "contract": single_req(
            "event_order", before="TERMINAL:SUCCESS", after="Write_File"
        ),
        "events": [
            ev("evt_001", "ev_001", "c1", "terminal", "post", "success", exit_code=0),
            ev(
                "evt_002",
                "ev_002",
                "c2",
                "write_file",
                "post",
                "success",
                path="src/a.py",
            ),
        ],
    },
    {
        "name": "artifact_diff_failed",
        "contract": single_req("artifact_diff", path="src/"),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "write_file",
                "post",
                "failed",
                path="src/a.py",
            )
        ],
    },
    {
        "name": "artifact_diff_missing",
        "contract": single_req("artifact_diff", path="src/"),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "write_file",
                "post",
                "success",
                path="docs/a.md",
            )
        ],
    },
    {
        "name": "artifact_diff_path_variant",
        "contract": single_req("artifact_diff", path="src/auth.py"),
        "events": [
            ev(
                "evt_001",
                "ev_001",
                "c1",
                "patch",
                "post",
                "success",
                path="./SRC/Auth.py",
            )
        ],
    },
    {
        "name": "unmatched_calls_needs_review",
        "contract": TDD_CONTRACT,
        "unmatched_calls": ["unmatched_concurrent:terminal", ""],
        "events": [
            ev("evt_001", "ev_001", "s:k:c1", "terminal", "post", "success", exit_code=0),
            ev(
                "evt_002",
                "ev_002",
                "s:k:c2",
                "write_file",
                "post",
                "success",
                path="src/auth.py",
            ),
        ],
    },
    {
        "name": "empty_contract",
        "contract": {"requirements": []},
        "events": [],
    },
    {
        "name": "blocked_post_event",
        "contract": command_contract({"exit_code": 0}),
        "events": [ev("evt_001", "ev_001", "c1", "terminal", "post", "blocked")],
    },
]


def oracle(scenario: dict) -> dict:
    contract = parse_contract(scenario["contract"])
    events = [ExecutionEvent(**item) for item in scenario.get("events", [])]
    return evaluate_contract(
        contract,
        events,
        run_id=scenario.get("run_id", ""),
        unmatched_calls=scenario.get("unmatched_calls", ()),
    )


def find_example() -> pathlib.Path:
    for name in ("proof_dump.exe", "proof_dump"):
        candidate = REPO / "target" / "debug" / "examples" / name
        if candidate.is_file():
            return candidate
    build = subprocess.run(
        ["cargo", "build", "-p", "skill-proof-core", "--example", "proof_dump"],
        cwd=REPO,
        capture_output=True,
        text=True,
        timeout=300,
    )
    if build.returncode != 0:
        print("cargo build failed:", build.stderr[-800:])
        raise SystemExit(1)
    for name in ("proof_dump.exe", "proof_dump"):
        candidate = REPO / "target" / "debug" / "examples" / name
        if candidate.is_file():
            return candidate
    print("proof_dump example not found after build")
    raise SystemExit(1)


def main() -> int:
    exe = find_example()
    py_results = [oracle(scenario) for scenario in SCENARIOS]
    proc = subprocess.run(
        [str(exe)],
        input=json.dumps(SCENARIOS, ensure_ascii=False),
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=120,
    )
    if proc.returncode != 0:
        print("rust dump failed:", proc.stderr[-800:])
        return 1
    rs_results = json.loads(proc.stdout)
    if len(py_results) != len(rs_results):
        print(f"MISMATCH: python={len(py_results)} rust={len(rs_results)}")
        return 1
    for index, (py, rs) in enumerate(zip(py_results, rs_results)):
        if py != rs:
            name = SCENARIOS[index].get("name", str(index))
            print(f"MISMATCH at scenario {index} ({name})")
            print("  py:", json.dumps(py, ensure_ascii=False, sort_keys=True))
            print("  rs:", json.dumps(rs, ensure_ascii=False, sort_keys=True))
            return 1
    print(f"PARITY OK: {len(SCENARIOS)} scenarios")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
