"""Differential parity: Python SkillProofEngine vs Rust engine_dump.

Both sides run the same scripted steps on the two real roots. Volatile timing
fields are stripped before comparison.
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
from dataclasses import asdict

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof.core import SkillProofEngine  # noqa: E402
from skill_proof._compliance import InMemoryPolicyStore  # noqa: E402

VOLATILE = {
    "ts", "timestamp", "updated_at", "started_at", "finished_at", "created_at",
    "total_ms", "listing_ms", "core_ms", "duration_ms", "embedding_latency_ms",
    "performance", "trace_id",
}

ROOTS = {
    "agents": pathlib.Path(r"C:/Users/gugmn/.agents/skills"),
    "hermes": pathlib.Path(r"C:/Users/gugmn/AppData/Local/hermes/skills"),
}


def scenario() -> list[dict]:
    return [
        {"op": "begin_turn", "turn_id": "t1", "session_id": "s1", "task_id": "k1",
         "query": "Use skill-library-maintenance to check skill-proof doctor"},
        {"op": "receipt", "turn_id": "t1"},
        {"op": "guard_tool", "turn_id": "t1", "session_id": "s1", "task_id": "k1",
         "tool_name": "terminal", "tool_call_id": "c1", "args": {"command": "skill-proof doctor"}},
        {"op": "observe_tool_result", "turn_id": "t1", "session_id": "s1", "task_id": "k1",
         "tool_name": "terminal", "tool_call_id": "c1", "args": {"command": "skill-proof doctor"},
         "result": {"exit_code": 0}, "status": "success"},
        {"op": "finish_turn", "turn_id": "t1"},
        {"op": "begin_turn", "turn_id": "t2", "session_id": "s1", "task_id": "k1",
         "query": "hello there, nothing about any skill"},
        {"op": "receipt", "turn_id": "t2"},
        {"op": "finish_turn", "turn_id": "t2"},
    ]


def norm(value):
    if isinstance(value, dict):
        return {k: norm(v) for k, v in value.items() if k not in VOLATILE}
    if isinstance(value, list):
        return [norm(v) for v in value]
    return value


def python_run(steps: list[dict]) -> list[object]:
    engine = SkillProofEngine(ROOTS, vector_index=None, policy_store=InMemoryPolicyStore())
    out = []
    for step in steps:
        op = step["op"]
        if op == "begin_turn":
            turn = engine.begin_turn(
                turn_id=step["turn_id"], session_id=step["session_id"],
                task_id=step["task_id"], query=step["query"],
                available_names=set(step["available_names"]) if "available_names" in step else None,
                availability_error=step.get("availability_error", False),
                contract=step.get("contract"),
            )
            sel = turn.selection
            out.append({
                "status": sel.status, "reason": sel.reason,
                "selected": sel.selected.skill.name if sel.selected else None,
                "score": sel.selected.score if sel.selected else None,
                "explicit": sel.explicit, "required": sel.required,
                "context": turn.context,
            })
        elif op == "receipt":
            out.append(engine.receipt(turn_id=step["turn_id"]))
        elif op == "guard_tool":
            out.append(asdict(engine.guard_tool(
                turn_id=step["turn_id"], session_id=step["session_id"],
                task_id=step["task_id"], tool_name=step["tool_name"],
                tool_call_id=step.get("tool_call_id", ""), args=step.get("args"),
            )))
        elif op == "observe_tool_result":
            out.append(engine.observe_tool_result(
                turn_id=step["turn_id"], session_id=step["session_id"],
                task_id=step["task_id"], tool_name=step["tool_name"],
                args=step.get("args"), result=step.get("result"),
                status=step.get("status"), tool_call_id=step.get("tool_call_id", ""),
                error_type=step.get("error_type"),
            ))
        elif op == "finish_turn":
            out.append(engine.finish_turn(turn_id=step["turn_id"]))
    return out


def main() -> int:
    steps = scenario()
    payload = {"roots": {k: str(v) for k, v in ROOTS.items()}, "steps": steps}
    exe = REPO / "target/debug/examples/engine_dump.exe"
    proc = subprocess.run([str(exe)], input=json.dumps(payload), capture_output=True, text=True, timeout=180)
    if proc.returncode != 0:
        print("rust dump failed:", proc.stderr[-800:])
        return 1
    py = norm(python_run(steps))
    rs = norm(json.loads(proc.stdout))
    bad = 0
    for i, (a, b) in enumerate(zip(py, rs)):
        if a != b:
            bad += 1
            if bad <= 2:
                print(f"--- step {i} ({steps[i]['op']})")
                print("  py:", json.dumps(a, ensure_ascii=False)[:900])
                print("  rs:", json.dumps(b, ensure_ascii=False)[:900])
    if bad or len(py) != len(rs):
        print(f"MISMATCH: {bad}/{len(py)} steps differ (py={len(py)} rs={len(rs)})")
        return 1
    print(f"PARITY OK: {len(steps)} engine steps")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
