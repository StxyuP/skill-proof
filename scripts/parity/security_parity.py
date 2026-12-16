"""Differential parity: Python oracle vs Rust scanner over real skill roots.

Usage:
    python scripts/parity/security_parity.py <root> [<root>...]

Runs the Python implementation from `skill_proof/_security.py` (oracle on
`main`) and the Rust example `security_dump`, then compares the finding lists
exactly. Exit code 0 = identical.
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof._security import scan_skill_text  # noqa: E402


def python_dump(roots: list[pathlib.Path]) -> list[dict]:
    all_findings: list[dict] = []
    for root in roots:
        for file in sorted(root.rglob("SKILL.md")):
            if not file.is_file():
                continue
            text = file.read_text(encoding="utf-8", errors="replace")
            rel = file.relative_to(root).as_posix()
            for f in scan_skill_text(text, path=rel):
                all_findings.append(
                    {
                        "rule_id": f.rule_id,
                        "severity": f.severity,
                        "path": f.path,
                        "line": f.line,
                        "snippet": f.snippet,
                    }
                )
    all_findings.sort(key=lambda f: (f["path"], f["line"], f["rule_id"]))
    return all_findings


def main() -> int:
    roots = [pathlib.Path(a) for a in sys.argv[1:]]
    if not roots:
        print(__doc__)
        return 2
    exe = REPO / "target" / "debug" / "examples" / "security_dump.exe"
    if not exe.is_file():
        exe = REPO / "target" / "debug" / "examples" / "security_dump"
    py = python_dump(roots)
    proc = subprocess.run([str(exe), *map(str, roots)], capture_output=True, text=True, timeout=120)
    if proc.returncode != 0:
        print("rust dump failed:", proc.stderr[-500:])
        return 1
    rs = json.loads(proc.stdout)
    if py == rs:
        print(f"PARITY OK: {len(py)} findings across {len(roots)} root(s)")
        return 0
    print(f"MISMATCH: python={len(py)} rust={len(rs)}")
    for i, (a, b) in enumerate(zip(py, rs)):
        if a != b:
            print(f"first diff at {i}:\n  py: {a}\n  rs: {b}")
            break
    only_py = [f for f in py if f not in rs][:5]
    only_rs = [f for f in rs if f not in py][:5]
    if only_py:
        print("only in python:", json.dumps(only_py, ensure_ascii=False)[:600])
    if only_rs:
        print("only in rust:", json.dumps(only_rs, ensure_ascii=False)[:600])
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
