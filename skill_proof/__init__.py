"""Skill Proof v3 shim: Python plugin adapter talks to the Rust engine.

Hermes plugin hooks are Python callables, so the adapter at the repo root stays
Python. Everything it needs is proxied to the Rust `skill-proof hookd` process
over newline-delimited JSON (one process per engine instance, started once per
Hermes session; ~1-3 ms per call).
"""

from __future__ import annotations

import atexit
import json
import pathlib
import subprocess
import threading
from dataclasses import dataclass, field
from typing import Any, Mapping, Optional

__version__ = "3.0.0"

_REPO = pathlib.Path(__file__).resolve().parents[1]
_EXE_CANDIDATES = (
    _REPO / "target" / "release" / "skill-proof.exe",
    _REPO / "target" / "debug" / "skill-proof.exe",
    _REPO / "target" / "release" / "skill-proof",
    _REPO / "target" / "debug" / "skill-proof",
)
_EXE = next((p for p in _EXE_CANDIDATES if p.is_file()), None)
_PROCESSES: list[subprocess.Popen] = []


def _shutdown() -> None:
    for proc in list(_PROCESSES):
        try:
            proc.terminate()
        except Exception:
            pass


atexit.register(_shutdown)


def _jsonable(value: Any) -> Any:
    """Coerce kwargs to JSON-safe values (paths become strings)."""
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    if isinstance(value, pathlib.Path):
        return str(value)
    if isinstance(value, Mapping):
        return {str(k): _jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_jsonable(v) for v in value]
    return str(value)


# Positional arguments the adapter passes, mapped to the hookd arg names.
_POSITIONAL: dict[str, tuple[str, ...]] = {
    "record_timing": ("turn_id",),
    "record_prompt_reduction": ("turn_id", "chars_removed"),
    "record_claim_check": ("response_text",),
    "forget_session": ("session_id",),
    "close_goal_run_for_turn": ("turn_id",),
    "explain": ("name",),
}


class _Bridge:
    def __init__(self) -> None:
        if _EXE is None:
            raise RuntimeError(
                "skill-proof Rust binary not built — run `cargo build --release -p skill-proof-cli`"
            )
        self._proc = subprocess.Popen(
            [str(_EXE), "hookd"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
        )
        _PROCESSES.append(self._proc)
        self._lock = threading.Lock()
        self._seq = 0

    def call(self, op: str, **kwargs: Any) -> Any:
        with self._lock:
            self._seq += 1
            args = {k: _jsonable(v) for k, v in kwargs.items()}
            request = {"id": self._seq, "op": op, "args": args}
            assert self._proc.stdin is not None and self._proc.stdout is not None
            self._proc.stdin.write(json.dumps(request, ensure_ascii=False) + "\n")
            self._proc.stdin.flush()
            line = self._proc.stdout.readline()
            if not line:
                return None
            try:
                return json.loads(line).get("result")
            except ValueError:
                return None

    def close(self) -> None:
        try:
            self._proc.terminate()
        except Exception:
            pass
        if self._proc in _PROCESSES:
            _PROCESSES.remove(self._proc)


_SINGLETON: Optional[_Bridge] = None


def _stateless(op: str, **kwargs: Any) -> Any:
    global _SINGLETON
    if _SINGLETON is None:
        _SINGLETON = _Bridge()
    return _SINGLETON.call(op, **kwargs)


@dataclass(frozen=True)
class GuardResult:
    allowed: bool
    reason: str
    message: str = ""


@dataclass
class TurnStart:
    context: str = ""
    selection: Any = None
    errors: list[str] = field(default_factory=list)


class VectorIndex:
    """No-op stub: the lean v3 engine is lexical-only (vector provider off)."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        self.provider = str(kwargs.get("provider") or "off")

    def provider_status(self) -> dict[str, Any]:
        return {"provider": self.provider, "active": False}

    def is_available(self) -> bool:
        return False

    def reset_trace(self) -> None:
        pass


class SkillProofEngine:
    _DROP = ("vector_index", "clock", "policy_store")

    def __init__(self, roots: Mapping[str, Any], **kwargs: Any) -> None:
        self._bridge = _Bridge()
        self._roots = {str(k): str(v) for k, v in roots.items()}
        self.roots = self._roots
        payload = {
            k: v for k, v in kwargs.items() if v is not None and k not in self._DROP
        }
        result = self._bridge.call("new", roots=self._roots, **payload)
        self._handle = result
        self.mode = str(self._bridge.call("mode") or "nudge")
        self.min_score = float(self._bridge.call("min_score") or 0.28)
        self.min_margin = float(self._bridge.call("min_margin") or 0.05)

    @property
    def latest_turn_id(self) -> Optional[str]:
        value = self._bridge.call("latest_turn_id")
        return str(value) if value else None

    def _call(self, op: str, **kwargs: Any) -> Any:
        return self._bridge.call(op, **kwargs)

    def __getattr__(self, name: str) -> Any:
        # Every other method is a transparent Rust op.
        if name.startswith("_"):
            raise AttributeError(name)

        def proxy(*args: Any, **kwargs: Any) -> Any:
            if args:
                names = _POSITIONAL.get(name)
                if names is None or len(args) > len(names):
                    raise TypeError(f"{name}() got unexpected positional arguments")
                for key, value in zip(names, args):
                    kwargs.setdefault(key, value)
            result = self._bridge.call(
                name,
                **{k: v for k, v in kwargs.items() if v is not None},
            )
            if name == "guard_tool" and isinstance(result, dict):
                return GuardResult(**result)
            if name == "begin_turn" and isinstance(result, dict):
                return TurnStart(
                    context=str(result.get("context") or ""),
                    selection=SimpleSelection(result),
                )
            return result

        return proxy

    def close(self) -> None:
        self._bridge.close()


class SimpleSelection:
    def __init__(self, data: Mapping[str, Any]) -> None:
        self.status = data.get("status", "no_match")
        self.reason = data.get("reason", "")
        self.selected = data.get("selected")
        self.score = data.get("score")
        self.explicit = bool(data.get("explicit"))
        self.required = bool(data.get("required"))


def normalize_identifier(value: Any) -> str:
    result = _stateless("normalize_identifier", value=str(value or ""))
    return str(result or "")


def default_hermes_home() -> pathlib.Path:
    return pathlib.Path(str(_stateless("default_hermes_home") or ""))


def detect_agent_roots(*args: Any, **kwargs: Any) -> dict[str, pathlib.Path]:
    result = _stateless("detect_agent_roots") or {}
    return {k: pathlib.Path(v) for k, v in result.items()}


def read_audit_records(path: Any) -> tuple[list[dict], int]:
    result = _stateless("read_audit_records", path=str(path)) or {}
    return list(result.get("records") or []), int(result.get("corrupt") or 0)


def calibrate_audit(
    records: Any, *, min_score: float = 0.28, min_margin: float = 0.05,
    path: str = "", corrupt: int = 0,
) -> dict[str, Any]:
    result = _stateless(
        "calibrate_audit", records=list(records), min_score=min_score,
        min_margin=min_margin, path=path, corrupt=corrupt,
    )
    return dict((result or {}).get("payload") or {})


def format_calibrate(payload: Mapping[str, Any]) -> str:
    return str(_stateless("format_calibrate", payload=dict(payload)) or "")


def format_proof_report(payload: Mapping[str, Any]) -> str:
    return str(_stateless("format_proof_report", receipt=dict(payload)) or "")


def record_turn_signals(
    receipt: Mapping[str, Any],
    *,
    claim: Optional[Mapping[str, Any]] = None,
    path: Optional[Any] = None,
    min_recurrence: int = 2,
    cooldown_secs: int = 3600,
    mark_notified: bool = True,
) -> dict[str, Any]:
    kwargs: dict[str, Any] = {
        "receipt": dict(receipt),
        "min_recurrence": int(min_recurrence),
        "cooldown_secs": int(cooldown_secs),
        "mark_notified": bool(mark_notified),
    }
    if claim is not None:
        kwargs["claim"] = dict(claim)
    if path:
        kwargs["path"] = str(path)
    result = _stateless("record_turn_signals", **kwargs)
    return dict(result) if isinstance(result, Mapping) else {"recorded": [], "notify": None, "footer": ""}


def list_candidates(*, path: Optional[Any] = None, include_all: bool = False) -> list[dict[str, Any]]:
    kwargs: dict[str, Any] = {"include_all": bool(include_all)}
    if path:
        kwargs["path"] = str(path)
    result = _stateless("list_candidates", **kwargs) or {}
    return list(result.get("candidates") or [])


def dismiss_candidate(candidate_id: str, *, path: Optional[Any] = None) -> Optional[dict[str, Any]]:
    kwargs: dict[str, Any] = {"id": str(candidate_id or "")}
    if path:
        kwargs["path"] = str(path)
    result = _stateless("dismiss_candidate", **kwargs) or {}
    dismissed = result.get("dismissed")
    return dict(dismissed) if isinstance(dismissed, Mapping) else None


def is_skill_immutable(skill_path: Any) -> bool:
    """Read-only frontmatter check (vault.py reconcile/lock/patch were cut)."""
    p = pathlib.Path(skill_path)
    md = p if p.is_file() else p / "SKILL.md"
    if not md.is_file():
        return False
    try:
        lines = md.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return False
    if not lines or lines[0].strip() != "---":
        return False
    for line in lines[1:50]:
        stripped = line.strip().lower()
        if stripped == "---":
            break
        if stripped.startswith("immutable:") and "true" in stripped:
            return True
    return False
