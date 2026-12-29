"""CLI controller for Skill Proof AGY Curator proposals and audit stats."""

from __future__ import annotations

import argparse
import json
import pathlib
import sys
from typing import Any

from skill_proof_hook import audit_path, call_hookd, candidates_path, resolve_bin


def print_json(obj: Any) -> None:
    """Emit UTF-8 pretty JSON to stdout."""
    sys.stdout.write(json.dumps(obj, indent=2, ensure_ascii=False) + "\n")


def audit_stats(path: pathlib.Path) -> dict[str, Any]:
    """Summarize derived metrics from the AGY hash-chained audit JSONL file."""
    if not path.is_file():
        return {
            "records": 0,
            "selected": 0,
            "no_match": 0,
            "missed_loads": 0,
            "ignored_nudges": 0,
            "unmatched_loads": 0,
            "tool_errors": 0,
            "recorded_signals": 0,
            "path": str(path),
        }
    total = selected = no_match = missed = ignored = unmatched = errors = signals = 0
    for ln in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not ln.strip():
            continue
        try:
            row = json.loads(ln)
        except Exception:
            continue
        total += 1
        st = row.get("status")
        sel_name = str(row.get("selected") or "")
        loaded_count = int(row.get("loaded_count") or 0)
        if st == "selected":
            selected += 1
        elif st == "no_match":
            no_match += 1
        if row.get("missed_load"):
            missed += 1
        if row.get("ignored_nudge") or (st == "selected" and sel_name and loaded_count == 0):
            ignored += 1
        if row.get("unmatched_load") or (st != "selected" and not sel_name and loaded_count > 0):
            unmatched += 1
        errors += int(row.get("tool_error_count") or 0)
        signals += int(row.get("recorded_signals") or 0)
    return {
        "path": str(path),
        "records": total,
        "selected": selected,
        "no_match": no_match,
        "missed_loads": missed,
        "ignored_nudges": ignored,
        "unmatched_loads": unmatched,
        "tool_errors": errors,
        "recorded_signals": signals,
    }


def main() -> int:
    """Parse Curator control subcommand and dispatch via native hookd."""
    parser = argparse.ArgumentParser(description="Skill Proof AGY Curator controller")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_cands = sub.add_parser("candidates", help="List Curator candidates")
    p_cands.add_argument("--all", action="store_true", help="Include closed/dismissed entries")

    p_brief = sub.add_parser("brief", help="Build grounded proposal brief for a candidate id")
    p_brief.add_argument("id")

    p_apply = sub.add_parser("apply", help="Validate and apply a draft SKILL.md patch")
    p_apply.add_argument("id")
    p_apply.add_argument("draft_file")

    p_rb = sub.add_parser("rollback", help="Roll back an applied candidate proposal")
    p_rb.add_argument("id")

    p_dis = sub.add_parser("dismiss", help="Dismiss a candidate without mutating skills")
    p_dis.add_argument("id")

    sub.add_parser("audit-stats", help="Summarize AGY audit.jsonl metrics")
    sub.add_parser("doctor", help="Run skill-proof doctor via hookd")

    args = parser.parse_args()
    if args.cmd == "audit-stats":
        print_json(audit_stats(audit_path()))
        return 0

    exe = resolve_bin()
    if not exe:
        sys.stderr.write("error: skill-proof binary not found\n")
        return 1

    cpath = str(candidates_path())
    if args.cmd == "candidates":
        (res,) = call_hookd(exe, [("list_candidates", {"path": cpath, "include_all": bool(args.all)})])
    elif args.cmd == "brief":
        (res,) = call_hookd(exe, [("build_proposal_brief", {"path": cpath, "id": args.id})])
    elif args.cmd == "apply":
        draft = pathlib.Path(args.draft_file).read_text(encoding="utf-8")
        (res,) = call_hookd(exe, [("apply_proposal", {"path": cpath, "id": args.id, "draft": draft})], timeout=15.0)
    elif args.cmd == "rollback":
        (res,) = call_hookd(exe, [("rollback_proposal", {"path": cpath, "id": args.id})])
    elif args.cmd == "dismiss":
        (res,) = call_hookd(exe, [("dismiss_candidate", {"path": cpath, "id": args.id})])
    elif args.cmd == "doctor":
        (res,) = call_hookd(exe, [("doctor", {})], timeout=10.0)
    else:
        return 2

    print_json(res)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
