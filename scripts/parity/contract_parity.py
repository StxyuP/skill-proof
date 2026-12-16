"""Differential parity: Python oracle vs Rust for proof-contract parsing.

Usage:
    python scripts/parity/contract_parity.py <root> [<root>...]

Collects every `proof_contract` / `contract` frontmatter block found in the
given roots (dedented the same way `_catalog._parse_skill` does it), adds a set
of synthetic edge cases, and compares `parse_contract_with_diagnostic` output
from Python (oracle on `main`) against the Rust `contract_dump` example.

JSONDecodeError wording differs between CPython and serde_json, so that one
message is compared only up to the exception class.
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
from dataclasses import asdict

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof._proof import parse_contract_with_diagnostic  # noqa: E402


def extract_raw_contract(text: str) -> str | None:
    lines = text.splitlines()
    if not lines or lines[0] != "---":
        return None
    try:
        closing = lines.index("---", 1)
    except ValueError:
        return None
    for index, line in enumerate(lines[1:closing], start=1):
        if ":" not in line:
            continue
        key, value = line.split(":", 1)
        if len(key) != len(key.lstrip()):
            continue
        if key.strip() not in {"proof_contract", "contract"}:
            continue
        raw_val = value.strip()
        if raw_val:
            return raw_val
        parts = []
        cursor = index + 1
        while cursor < closing:
            subline = lines[cursor]
            if subline.strip() and len(subline) == len(subline.lstrip()):
                break
            parts.append(subline)
            cursor += 1
        if not parts:
            return ""
        first_nonblank = next((p for p in parts if p.strip()), parts[0])
        first_indent = len(first_nonblank) - len(first_nonblank.lstrip())
        dedented = [p[first_indent:] if len(p) >= first_indent else p.lstrip() for p in parts]
        return "\n".join(dedented).strip()
    return None


def oracle(raw, skill: str) -> dict:
    contract, err = parse_contract_with_diagnostic(raw, skill=skill)
    return {
        "contract": {
            "schema_version": contract.schema_version,
            "skill": contract.skill,
            "requirements": [asdict(r) for r in contract.requirements],
        },
        "error": err,
    }


def norm_error(err):
    if err is None:
        return None
    if "JSONDecodeError" in err:
        return err.split("JSONDecodeError")[0] + "JSONDecodeError"
    return err


def main() -> int:
    roots = [pathlib.Path(a) for a in sys.argv[1:]]
    cases: list[dict] = []

    for root in roots:
        for file in sorted(root.rglob("SKILL.md")):
            if not file.is_file():
                continue
            raw = extract_raw_contract(file.read_text(encoding="utf-8", errors="replace"))
            if raw:
                cases.append({"skill": file.parent.name, "raw": raw})

    synthetic = [
        ("demo", '{\n  "schema_version": "x",\n  "requirements": []\n}'),
        ("demo", "schema_version: x\nrequirements: []"),
        ("demo", "{not json"),
        ("demo", "requirements:\n  - id: r1\nverifier: tool_result"),
        ("demo", 'requirements: [{"id":"r1","verifier":"tool_result"}]'),
        ("demo", "requirements:\n  - id: r1\n    tool: terminal"),
        ("demo", '{"requirements":[{"id":"r1","tool":"terminal"}]}'),
        ("demo", "requirements:\n  - expected:\n      exit_code: 3\n    id: r1\n    verifier: tool_result\n"),
        ("demo", {"requirements": [{"id": "r1", "verifier": "tool_result", "tool": "terminal", "command_contains": "  gh   pr   view  "}]}),
        ("demo", {"requirements": [{"id": "r1", "verifier": "tool_result", "expected": {"exit_code": 0, "command_contains": "gh pr view"}}]}),
        ("demo", {"requirements": [{"id": "r1", "verifier": "tool_result", "expected": {"exit_code": "0"}}]}),
        ("demo", {"requirements": [{"id": "r1", "verifier": "tool_result", "must_pass": False, "before": "A", "after": "B", "path": " x ", "tool": "Terminal"}]}),
        ("demo", {"schema_version": "v9", "skill": "custom", "requirements": []}),
        ("demo", {"requirements": "nope"}),
        ("demo", [1, 2, 3]),
        ("demo", ""),
        ("demo", None),
    ]
    for skill, raw in synthetic:
        cases.append({"skill": skill, "raw": raw})

    expected = [oracle(c["raw"], c["skill"]) for c in cases]

    exe = REPO / "target" / "debug" / "examples" / "contract_dump.exe"
    if not exe.is_file():
        exe = REPO / "target" / "debug" / "examples" / "contract_dump"
    proc = subprocess.run(
        [str(exe)], input=json.dumps(cases), capture_output=True, text=True, timeout=120
    )
    if proc.returncode != 0:
        print("rust dump failed:", proc.stderr[-800:])
        return 1
    actual = json.loads(proc.stdout)

    mismatches = 0
    for i, (exp, act) in enumerate(zip(expected, actual)):
        exp_err = norm_error(exp["error"])
        act_err = norm_error(act["error"])
        if exp["contract"] != act["contract"] or exp_err != act_err:
            mismatches += 1
            if mismatches <= 3:
                print(f"--- case {i} ({cases[i]['skill']}) raw={str(cases[i]['raw'])[:120]!r}")
                print("  py:", json.dumps({"contract": exp["contract"], "error": exp_err}, ensure_ascii=False)[:600])
                print("  rs:", json.dumps({"contract": act["contract"], "error": act_err}, ensure_ascii=False)[:600])
    if mismatches:
        print(f"MISMATCH: {mismatches}/{len(cases)} cases differ")
        return 1
    print(f"PARITY OK: {len(cases)} contract cases identical ({len(cases) - len(synthetic)} from real vault)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
