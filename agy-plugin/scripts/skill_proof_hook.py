"""Antigravity lifecycle hook adapter for Skill Proof v3 native hookd bridge."""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from typing import Any

AUDIT_LIMIT = 500
MAX_OBSERVED_TOOLS = 24
SKILL_PATH_RE = re.compile(r"[\\/]([^\\/]+)[\\/]SKILL\.md$", re.IGNORECASE)


def resolve_bin() -> str | None:
    """Locate skill-proof binary via env override, plugin bin/, repo target, or PATH."""
    override = os.environ.get("SKILL_PROOF_BIN", "").strip()
    if override and pathlib.Path(override).is_file():
        return override
    exe = "skill-proof.exe" if os.name == "nt" else "skill-proof"
    plugin_root = pathlib.Path(os.environ.get("PLUGIN_ROOT") or pathlib.Path(__file__).resolve().parent.parent)
    for cand in (
        plugin_root / "bin" / exe,
        plugin_root.parent / "target" / "release" / exe,
        pathlib.Path.home() / "Workspace" / "skill-proof" / "target" / "release" / exe,
    ):
        if cand.is_file():
            return str(cand)
    return shutil.which("skill-proof")


def data_dir() -> pathlib.Path:
    """Return persistent AGY plugin data directory isolated from Hermes."""
    raw = os.environ.get("SKILL_PROOF_DATA_DIR") or os.environ.get("PLUGIN_DATA")
    if raw and raw.strip():
        p = pathlib.Path(raw.strip())
    else:
        p = pathlib.Path.home() / ".gemini" / "antigravity" / "plugin_data" / "skill-proof"
    p.mkdir(parents=True, exist_ok=True)
    return p


def candidates_path() -> pathlib.Path:
    """Return the AGY-scoped Curator candidates JSON path."""
    return data_dir() / "candidates.json"


def audit_path() -> pathlib.Path:
    """Return the AGY-scoped hash-chained audit JSONL path."""
    return data_dir() / "audit.jsonl"


def session_file(conversation_id: str) -> pathlib.Path:
    """Return sanitized per-conversation active turn state file path."""
    safe = re.sub(r"[^A-Za-z0-9._-]", "_", conversation_id or "default")[:96]
    sdir = data_dir() / "sessions"
    sdir.mkdir(parents=True, exist_ok=True)
    return sdir / f"{safe}.json"


def atomic_write_json(path: pathlib.Path, obj: Any) -> None:
    """Atomically write JSON to path via temp file and os.replace."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=str(path.parent), suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(obj, fh, ensure_ascii=False)
        os.replace(tmp, path)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def load_json(path: pathlib.Path, default: Any) -> Any:
    """Read JSON from path, returning default if missing or unreadable."""
    try:
        if path.is_file():
            return json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        pass
    return default


def call_hookd(exe: str, requests: list[tuple[str, dict[str, Any]]], timeout: float = 6.0) -> list[Any]:
    """Run one short-lived skill-proof hookd batch over stdio JSON lines."""
    lines = [
        json.dumps({"id": i + 1, "op": op, "args": args}, ensure_ascii=False)
        for i, (op, args) in enumerate(requests)
    ]
    payload = "\n".join(lines) + "\n"
    proc = subprocess.run(
        [exe, "hookd"],
        input=payload,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
        check=False,
    )
    results: dict[int, Any] = {}
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            resp = json.loads(line)
            rid = int(resp.get("id"))
            results[rid] = resp.get("result")
        except Exception:
            continue
    return [results.get(i + 1) for i in range(len(requests))]


def append_audit_record(record: dict[str, Any]) -> None:
    """Append a hash-chained derived-numbers record and rotate to AUDIT_LIMIT lines."""
    ap = audit_path()
    lines: list[str] = []
    prev_sha = ""
    if ap.is_file():
        try:
            lines = [ln for ln in ap.read_text(encoding="utf-8", errors="replace").splitlines() if ln.strip()]
            if lines:
                last = json.loads(lines[-1])
                prev_sha = str(last.get("sha256") or "")
        except Exception:
            lines = []
            prev_sha = ""
    entry = dict(record)
    entry["ts"] = int(time.time())
    entry["prev_sha256"] = prev_sha
    canonical = json.dumps(entry, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
    entry["sha256"] = hashlib.sha256(canonical.encode("utf-8")).hexdigest()
    lines.append(json.dumps(entry, ensure_ascii=False, separators=(",", ":")))
    if len(lines) > AUDIT_LIMIT:
        lines = lines[-AUDIT_LIMIT:]
    fd, tmp = tempfile.mkstemp(dir=str(ap.parent), suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")
        os.replace(tmp, ap)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass


def emit_json(obj: dict[str, Any]) -> int:
    """Write strict JSON response to stdout and exit 0."""
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    return 0


def read_payload() -> dict[str, Any]:
    """Read AGY hook payload JSON from stdin, failing open to empty dict."""
    try:
        raw = sys.stdin.read()
        obj = json.loads(raw) if raw.strip() else {}
        return obj if isinstance(obj, dict) else {}
    except Exception:
        return {}


def extract_skill_from_tool_args(args: Any) -> str:
    """Extract skill directory name when a read tool opens a SKILL.md file."""
    if not isinstance(args, dict):
        return ""
    for key in ("Path", "AbsolutePath", "TargetFile", "path"):
        val = args.get(key)
        if isinstance(val, str):
            m = SKILL_PATH_RE.search(val)
            if m:
                return m.group(1)
    return ""


def handle_session_start(exe: str, _payload: dict[str, Any]) -> int:
    """Report doctor failures/warnings and pending Curator candidates once at session start."""
    cpath = str(candidates_path())
    doctor_res, cand_res = call_hookd(
        exe,
        [
            ("doctor", {}),
            ("list_candidates", {"path": cpath, "include_all": False}),
        ],
        timeout=8.0,
    )
    lines: list[str] = []
    if isinstance(doctor_res, dict):
        status = str(doctor_res.get("status") or "")
        checks = doctor_res.get("checks") or []
        fails = [str(c.get("id") or "") for c in checks if c.get("status") == "fail"]
        warns = [str(c.get("id") or "") for c in checks if c.get("status") == "warn"]
        if status == "fail" or fails:
            lines.append(
                f"[Skill Proof] doctor={status}: fail=[{', '.join(fails)}]"
                + (f" warn=[{', '.join(warns)}]" if warns else "")
                + " — run `skill-proof doctor` to inspect."
            )
    cands = (cand_res or {}).get("candidates") if isinstance(cand_res, dict) else []
    if isinstance(cands, list) and cands:
        lines.append(
            f"[Skill Proof] {len(cands)} pending Curator proposal(s) — use `skill_proof_ctl.py candidates` to review."
        )
    if not lines:
        return emit_json({})
    return emit_json({"injectSteps": [{"systemMessage": {"systemMessage": "\n".join(lines)}}]})


def handle_pre_invocation(exe: str, payload: dict[str, Any]) -> int:
    """Route the initial turn prompt via hookd when invocationNum == 0."""
    if int(payload.get("invocationNum") or 0) != 0:
        return emit_json({})
    query = str(payload.get("lastUserInput") or "").strip()
    if len(query) < 6:
        return emit_json({})

    conv_id = str(payload.get("conversationId") or "default")
    turn_id = f"agy-{uuid.uuid4().hex[:12]}"
    _, sel = call_hookd(
        exe,
        [
            (
                "new",
                {
                    "mode": os.environ.get("SKILL_PROOF_MODE", "nudge"),
                    "telemetry_enabled": False,
                },
            ),
            (
                "begin_turn",
                {
                    "turn_id": turn_id,
                    "session_id": conv_id,
                    "task_id": conv_id,
                    "query": query,
                },
            ),
        ],
        timeout=6.0,
    )
    if not isinstance(sel, dict):
        return emit_json({})

    status = str(sel.get("status") or "no_match")
    selected = str(sel.get("selected") or "")
    score = sel.get("score")
    state = {
        "turn_id": turn_id,
        "conversation_id": conv_id,
        "query_sha256": hashlib.sha256(query.encode("utf-8")).hexdigest()[:16],
        "status": status,
        "selected": selected,
        "score": score,
        "reason": str(sel.get("reason") or ""),
        "required": bool(sel.get("required")),
        "loaded_skills": [],
        "observed_tools": [],
        "tool_errors": [],
        "started_at": int(time.time()),
    }
    atomic_write_json(session_file(conv_id), state)

    if status == "selected" and selected:
        score_str = f"{float(score):.2f}" if isinstance(score, (int, float)) else "?"
        msg = (
            f"[Skill Proof] Matched skill `{selected}` (score={score_str}). "
            f"Read its SKILL.md before executing if relevant."
        )
        return emit_json({"injectSteps": [{"systemMessage": {"systemMessage": msg}}]})
    return emit_json({})


def handle_post_tool_use(_exe: str, payload: dict[str, Any]) -> int:
    """Record loaded SKILL.md files and tool outcomes into active turn state."""
    conv_id = str(payload.get("conversationId") or "default")
    sf = session_file(conv_id)
    state = load_json(sf, None)
    if not isinstance(state, dict):
        return emit_json({})

    tc = payload.get("toolCall") if isinstance(payload.get("toolCall"), dict) else {}
    tname = str(tc.get("name") or "")
    targs = tc.get("args")
    err = str(payload.get("error") or "").strip()

    changed = False
    if tname:
        tools = list(state.get("observed_tools") or [])
        if tname not in tools and len(tools) < MAX_OBSERVED_TOOLS:
            tools.append(tname)
            state["observed_tools"] = tools
            changed = True
    if tname in {"read_file", "view_file"}:
        loaded = extract_skill_from_tool_args(targs)
        if loaded:
            cur = list(state.get("loaded_skills") or [])
            if loaded not in cur:
                cur.append(loaded)
                state["loaded_skills"] = cur
                changed = True
    if err:
        errs = list(state.get("tool_errors") or [])
        if len(errs) < 10:
            errs.append({"tool": tname, "error": err[:160]})
            state["tool_errors"] = errs
            changed = True

    if changed:
        atomic_write_json(sf, state)
    return emit_json({})


def handle_stop(exe: str, payload: dict[str, Any]) -> int:
    """Finalize turn receipt, emit Curator signals, and append hash-chained audit row."""
    conv_id = str(payload.get("conversationId") or "default")
    sf = session_file(conv_id)
    state = load_json(sf, None)
    if not isinstance(state, dict):
        return emit_json({"decision": "stop"})

    turn_id = str(state.get("turn_id") or "")
    status = str(state.get("status") or "no_match")
    selected = str(state.get("selected") or "")
    loaded = list(state.get("loaded_skills") or [])
    observed_tools = list(state.get("observed_tools") or [])
    tool_errors = list(state.get("tool_errors") or [])
    missed_load = bool(selected and selected not in loaded and state.get("required"))

    receipt: dict[str, Any] = {
        "turn_id": turn_id,
        "decision": {"status": status},
        "evidence": {"observed_tools": observed_tools},
        "compliance": "failed" if missed_load else "passed",
        "compliance_reasons": ["selected_skill_not_loaded"] if missed_load else [],
    }
    if selected:
        receipt["selected"] = {"name": selected}

    cpath = str(candidates_path())
    reqs: list[tuple[str, dict[str, Any]]] = [
        (
            "record_turn_signals",
            {
                "path": cpath,
                "receipt": receipt,
                "min_recurrence": int(os.environ.get("SKILL_PROOF_MIN_RECURRENCE", "2")),
                "cooldown_secs": int(os.environ.get("SKILL_PROOF_COOLDOWN_SECS", "3600")),
                "mark_notified": True,
            },
        )
    ]
    res_list = call_hookd(exe, reqs, timeout=6.0)
    sig_res = res_list[0] if res_list and isinstance(res_list[0], dict) else {}

    append_audit_record(
        {
            "surface": "agy",
            "turn_id": turn_id,
            "query_sha256": str(state.get("query_sha256") or ""),
            "status": status,
            "selected": selected,
            "score": state.get("score"),
            "loaded_count": len(loaded),
            "observed_tool_count": len(observed_tools),
            "tool_error_count": len(tool_errors),
            "missed_load": missed_load,
            "recorded_signals": len(sig_res.get("recorded") or []),
            "termination": str(payload.get("terminationReason") or ""),
        }
    )

    try:
        sf.unlink(missing_ok=True)
    except OSError:
        pass
    return emit_json({"decision": "stop"})


def main() -> int:
    """Dispatch AGY lifecycle event to the matching Skill Proof handler (fail-open)."""
    if os.environ.get("SKILL_PROOF_AGY_DISABLE", "").strip() == "1":
        return emit_json({"decision": "stop"} if sys.argv[1:2] == ["stop"] else {})
    event = sys.argv[1] if len(sys.argv) > 1 else ""
    payload = read_payload()
    exe = resolve_bin()
    if not exe:
        return emit_json({"decision": "stop"} if event == "stop" else {})
    try:
        if event == "session-start":
            return handle_session_start(exe, payload)
        if event == "pre-invocation":
            return handle_pre_invocation(exe, payload)
        if event == "post-tool-use":
            return handle_post_tool_use(exe, payload)
        if event == "stop":
            return handle_stop(exe, payload)
    except Exception:
        pass
    return emit_json({"decision": "stop"} if event == "stop" else {})


if __name__ == "__main__":
    raise SystemExit(main())
