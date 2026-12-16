"""Differential parity: Python oracle vs Rust for catalog scanning.

Usage:
    python scripts/parity/catalog_parity.py

Builds the Rust `catalog_dump` example, runs the Python `scan_catalog` oracle
(`skill_proof/_catalog.py`) and the Rust implementation over the two real skill
roots on this host:

    root_id 'agents' -> C:/Users/gugmn/.agents/skills
    root_id 'hermes' -> C:/Users/gugmn/AppData/Local/hermes/skills

Roots are passed in sorted root_id order because the Rust signature takes a
`BTreeMap` (root precedence = sorted root id order); the Python dict is built
in the same order so `_apply_cross_root_precedence` sees identical priority.

Compares skills (all fields except machine-specific root_path/source_path),
diagnostics and catalog_hash. Prints `PARITY OK: N skills, M diagnostics`
(exit 0) or the first differences (exit 1).
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
from dataclasses import asdict

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof._catalog import scan_catalog  # noqa: E402

ROOTS = {
    "agents": pathlib.Path("C:/Users/gugmn/.agents/skills"),
    "hermes": pathlib.Path("C:/Users/gugmn/AppData/Local/hermes/skills"),
}


def skill_dict(skill) -> dict:
    contract = None
    if skill.proof_contract is not None:
        contract = {
            "schema_version": skill.proof_contract.schema_version,
            "skill": skill.proof_contract.skill,
            "requirements": [asdict(req) for req in skill.proof_contract.requirements],
        }
    return {
        "skill_id": skill.skill_id,
        "name": skill.name,
        "normalized_name": skill.normalized_name,
        "description": skill.description,
        "tags": list(skill.tags),
        "root_id": skill.root_id,
        "relative_path": skill.relative_path,
        "source_sha256": skill.source_sha256,
        "source_bytes": skill.source_bytes,
        "invariants": {
            "required_tools": list(skill.invariants.required_tools),
            "forbidden_tools": list(skill.invariants.forbidden_tools),
            "ordered_tools": list(skill.invariants.ordered_tools),
            "required_binaries": list(skill.invariants.required_binaries),
        },
        "aliases": list(skill.aliases),
        "related_skills": list(skill.related_skills),
        "sub_skills": [list(item) for item in skill.sub_skills],
        "proof_contract": contract,
        "proof_contract_error": skill.proof_contract_error,
    }


def python_dump(roots: dict[str, pathlib.Path]) -> dict:
    catalog = scan_catalog(dict(roots))
    return {
        "skills": [skill_dict(skill) for skill in catalog.skills],
        "diagnostics": [
            {
                "code": diag.code,
                "root_id": diag.root_id,
                "relative_path": diag.relative_path,
                "detail": diag.detail,
            }
            for diag in catalog.diagnostics
        ],
        "catalog_hash": catalog.catalog_hash,
    }


def build_rust() -> pathlib.Path | None:
    proc = subprocess.run(
        ["cargo", "build", "-p", "skill-proof-core", "--example", "catalog_dump"],
        cwd=str(REPO),
        capture_output=True,
        text=True,
        timeout=600,
    )
    if proc.returncode != 0:
        print("cargo build failed:")
        print(proc.stderr[-2000:])
        return None
    exe = REPO / "target" / "debug" / "examples" / "catalog_dump.exe"
    if not exe.is_file():
        exe = REPO / "target" / "debug" / "examples" / "catalog_dump"
    if not exe.is_file():
        print(f"built example not found at {exe}")
        return None
    return exe


def first_diff(py: dict, rs: dict) -> str:
    if py["catalog_hash"] != rs["catalog_hash"]:
        return f"catalog_hash differs: py={py['catalog_hash']} rs={rs['catalog_hash']}"
    if len(py["skills"]) != len(rs["skills"]):
        return f"skill count differs: py={len(py['skills'])} rs={len(rs['skills'])}"
    for index, (a, b) in enumerate(zip(py["skills"], rs["skills"])):
        if a != b:
            diffs = []
            for key in a:
                if a.get(key) != b.get(key):
                    diffs.append(
                        f"  {key}:\n    py: {json.dumps(a.get(key), ensure_ascii=False)[:500]}"
                        f"\n    rs: {json.dumps(b.get(key), ensure_ascii=False)[:500]}"
                    )
            return (
                f"skill[{index}] ({a.get('name')!r} in {a.get('root_id')!r}) differs:\n"
                + "\n".join(diffs)
            )
    if len(py["diagnostics"]) != len(rs["diagnostics"]):
        return (
            f"diagnostic count differs: py={len(py['diagnostics'])} "
            f"rs={len(rs['diagnostics'])}"
        )
    for index, (a, b) in enumerate(zip(py["diagnostics"], rs["diagnostics"])):
        if a != b:
            return (
                f"diagnostic[{index}] differs:\n"
                f"  py: {json.dumps(a, ensure_ascii=False)}\n"
                f"  rs: {json.dumps(b, ensure_ascii=False)}"
            )
    return "unknown difference"


def main() -> int:
    for root_id, root in ROOTS.items():
        if not root.is_dir():
            print(f"missing root {root_id!r}: {root}")
            return 1

    exe = build_rust()
    if exe is None:
        return 1

    py = python_dump(ROOTS)
    payload = {
        "roots": {root_id: str(path) for root_id, path in sorted(ROOTS.items())},
    }
    proc = subprocess.run(
        [str(exe)],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=300,
    )
    if proc.returncode != 0:
        print("rust dump failed:", proc.stderr[-1500:])
        return 1
    try:
        rs = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        print(f"rust dump produced invalid JSON: {exc}")
        print(proc.stdout[:500])
        return 1

    if py == rs:
        print(
            f"PARITY OK: {len(py['skills'])} skills, "
            f"{len(py['diagnostics'])} diagnostics"
        )
        return 0

    print("MISMATCH:")
    print(first_diff(py, rs))
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
