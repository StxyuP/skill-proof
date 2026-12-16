"""Differential parity: Python oracle vs Rust for the doctor report.

Usage:
    python scripts/parity/doctor_parity.py

Runs Python `doctor.run_doctor()` (the oracle on `main`) over the real roots on
this host and the Rust `doctor_dump` example with the same defaults, then
compares the JSON payloads for the KEPT checks only:

    vault_integrity, stub_corruption, cross_root_drift, contract_parse,
    description_quality, security_scan, audit_chain, hermes_integration

The cut `vector_index` check (depends on `_vector.py` / embedding state) is
filtered out of the Python output before comparing, and the overall status is
recomputed from the kept checks so the Rust status (which never sees the cut
check) is compared apples-to-apples.

Prints `PARITY OK: N checks` (exit 0) or the first differences (exit 1).
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof import doctor  # noqa: E402

KEPT_CHECKS = [
    "vault_integrity",
    "stub_corruption",
    "cross_root_drift",
    "contract_parse",
    "description_quality",
    "security_scan",
    "audit_chain",
    "hermes_integration",
]
CUT_CHECKS = {"vector_index"}


def build_rust() -> pathlib.Path | None:
    proc = subprocess.run(
        ["cargo", "build", "-p", "skill-proof-core", "--example", "doctor_dump"],
        cwd=str(REPO),
        capture_output=True,
        text=True,
        timeout=600,
    )
    if proc.returncode != 0:
        print("cargo build failed:")
        print(proc.stderr[-2000:])
        return None
    exe = REPO / "target" / "debug" / "examples" / "doctor_dump.exe"
    if not exe.is_file():
        exe = REPO / "target" / "debug" / "examples" / "doctor_dump"
    if not exe.is_file():
        print(f"built example not found at {exe}")
        return None
    return exe


def python_payload() -> dict:
    payload = doctor.run_doctor()
    kept = []
    for check in payload.get("checks", []):
        if check.get("id") in CUT_CHECKS:
            continue
        kept.append(check)
    statuses = {check.get("status") for check in kept}
    payload["checks"] = kept
    payload["status"] = "fail" if "fail" in statuses else ("warn" if "warn" in statuses else "ok")
    return payload


def first_diffs(py: dict, rs: dict) -> list[str]:
    diffs: list[str] = []
    for key in ("tool", "version", "status"):
        if py.get(key) != rs.get(key):
            diffs.append(f"{key}: py={py.get(key)!r} rs={rs.get(key)!r}")

    py_metrics = py.get("metrics", {})
    rs_metrics = rs.get("metrics", {})
    for key in sorted(set(py_metrics) | set(rs_metrics)):
        if py_metrics.get(key) != rs_metrics.get(key):
            diffs.append(
                f"metrics.{key}: py={py_metrics.get(key)!r} rs={rs_metrics.get(key)!r}"
            )

    py_checks = py.get("checks", [])
    rs_checks = rs.get("checks", [])
    py_ids = [c.get("id") for c in py_checks]
    rs_ids = [c.get("id") for c in rs_checks]
    if py_ids != rs_ids:
        diffs.append(f"check ids/order: py={py_ids} rs={rs_ids}")
    for index, (a, b) in enumerate(zip(py_checks, rs_checks)):
        if a != b:
            for field in ("id", "status", "detail", "fix_hint"):
                if a.get(field) != b.get(field):
                    diffs.append(
                        f"check[{index}] {a.get('id')}.{field}:\n"
                        f"  py: {a.get(field)!r}\n"
                        f"  rs: {b.get(field)!r}"
                    )
    return diffs


def main() -> int:
    py = python_payload()
    missing = [check_id for check_id in KEPT_CHECKS if check_id not in {c["id"] for c in py["checks"]}]
    if missing:
        print(f"python doctor output missing expected kept checks: {missing}")
        return 1

    exe = build_rust()
    if exe is None:
        return 1
    proc = subprocess.run(
        [str(exe)],
        input="{}",
        cwd=str(REPO),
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
        print(f"rust dump was not JSON: {exc}\n{proc.stdout[:1000]}")
        return 1

    diffs = first_diffs(py, rs)
    if diffs:
        print("PARITY FAILED:")
        for diff in diffs[:10]:
            print(diff)
        return 1
    print(f"PARITY OK: {len(py['checks'])} checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
