"""Skill Proof Hermes plugin adapter.

The adapter uses only the public ``PluginContext`` surface.  Selection and
evidence logic live in :mod:`core`, which can be tested without importing
Hermes Agent internals.
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
import pathlib
import re
import time
import threading
from collections import Counter
from datetime import datetime, timezone
from statistics import median
from functools import wraps
from typing import Any, Callable, Mapping, Optional, Sequence

try:  # Hermes loads directory plugins as packages; direct unit tests do not.
    from .skill_proof import (
        SkillProofEngine,
        VectorIndex,
        __version__ as CORE_VERSION,
        calibrate_audit,
        default_hermes_home,
        detect_agent_roots,
        dismiss_candidate,
        format_calibrate,
        format_proof_report,
        is_skill_immutable,
        list_candidates,
        normalize_identifier,
        read_audit_records,
        record_turn_signals,
    )
except ImportError:  # pragma: no cover - exercised by direct adapter tests
    from skill_proof import (
        SkillProofEngine,
        VectorIndex,
        __version__ as CORE_VERSION,
        calibrate_audit,
        default_hermes_home,
        detect_agent_roots,
        dismiss_candidate,
        format_calibrate,
        format_proof_report,
        is_skill_immutable,
        list_candidates,
        normalize_identifier,
        read_audit_records,
        record_turn_signals,
    )



logger = logging.getLogger(__name__)

_HELP = """\
/skill-proof — inspect auditable skill-selection evidence

Usage:
  /skill-proof status          Compact state for the latest turn
  /skill-proof explain         Selection decision and ranked candidates
  /skill-proof why <name>      Why this skill won, lost, or was vetoed
  /skill-proof stats           Hit rate, misses, and overrides from the audit log
  /skill-proof overlap         Near-duplicate skills worth pruning
  /skill-proof proof           Proof contract verdict and evidence references
  /skill-proof proposals       Pending skill-improvement/creation proposals
  /skill-proof propose <id>    Arm proposal brief for the model to draft a diff
  /skill-proof apply <id>      Apply drafted diff/SKILL.md after doctor gates
  /skill-proof rollback <id>   Restore previous SKILL.md from backup snapshot
  /skill-proof dismiss <id>    Dismiss a proposal so it stops notifying
  /skill-proof reset           Close current multi-turn GoalRun and start fresh
  /skill-proof trace           Full bounded JSON receipt
  /skill-proof refresh         Reread local skill content on the next turn
  /skill-proof health          Hook activity, catalog diagnostics, and timing

Loaded means Hermes emitted a successful skill lifecycle event. It does not
mean the model followed the skill, and it does not verify the task result.
"""

_AVAILABLE_SKILLS_BLOCK = re.compile(r"<available_skills>.*?</available_skills>", re.DOTALL)


def _audit_line_sha(line: str) -> str:
    """First 8 bytes (16 hex chars) of the sha256 of one audit line."""
    return hashlib.sha256(line.encode("utf-8")).hexdigest()[:16]


def verify_audit_chain(path) -> dict[str, Any]:
    """Check adjacent hash links in the retained audit file, not authenticity.

    The first retained line and final line are unanchored; rotation also
    discards older receipts. A trusted external digest is required for tamper
    detection of the log as a whole.
    """
    path = pathlib.Path(path)
    try:
        lines = [line for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
    except OSError:
        return {"ok": False, "error": f"could not read {path}", "path": str(path)}
    checked = 0
    broken = 0
    previous: Optional[str] = None
    for line in lines:
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            return {
                "ok": False,
                "error": "corrupt line",
                "lines_checked": checked,
                "path": str(path),
            }
        link = record.get("prev_sha256") if isinstance(record, dict) else None
        if previous is not None and link != previous:
            broken += 1
        previous = _audit_line_sha(line)
        checked += 1
    return {
        "ok": broken == 0,
        "lines_checked": checked,
        "broken_links": broken,
        "path": str(path),
        "verification_scope": "retained_adjacent_links",
        "authenticity_verified": False,
    }


def _replace_available_skills_text(text: Any, skill_name: str) -> tuple[Any, int]:
    """Keep only a confidently selected skill in a system-prompt index."""
    if not isinstance(text, str):
        return text, 0
    matches = list(_AVAILABLE_SKILLS_BLOCK.finditer(text))
    if len(matches) != 1:
        return text, 0
    replacement = f"<available_skills>\n  - {skill_name}\n</available_skills>"
    rewritten = _AVAILABLE_SKILLS_BLOCK.sub(lambda _match: replacement, text, count=1)
    removed = len(text) - len(rewritten)
    return (rewritten, removed) if removed > 0 else (text, 0)


def _rewrite_prompt_content(content: Any, skill_name: str) -> tuple[Any, int]:
    if isinstance(content, str):
        return _replace_available_skills_text(content, skill_name)
    if not isinstance(content, list):
        return content, 0
    rewritten = list(content)
    removed = 0
    for index, block in enumerate(content):
        if not isinstance(block, Mapping) or not isinstance(block.get("text"), str):
            continue
        text, count = _replace_available_skills_text(block["text"], skill_name)
        if count:
            rewritten[index] = {**block, "text": text}
            removed += count
    return (rewritten if removed else content), removed


def _rewrite_llm_request(request: Any, skill_name: str) -> tuple[Any, int]:
    """Rewrite only the skills index across common Hermes provider request shapes."""
    if not isinstance(request, Mapping):
        return request, 0
    rewritten = dict(request)
    removed = 0
    for key in ("system", "instructions"):
        if key in request:
            value, count = _rewrite_prompt_content(request[key], skill_name)
            if count:
                rewritten[key] = value
                removed += count
    for key in ("messages", "input"):
        items = request.get(key)
        if not isinstance(items, list):
            continue
        updated_items = list(items)
        changed = False
        for index, item in enumerate(items):
            if not isinstance(item, Mapping) or item.get("role") not in {"system", "developer"}:
                continue
            content, count = _rewrite_prompt_content(item.get("content"), skill_name)
            if count:
                updated_items[index] = {**item, "content": content}
                removed += count
                changed = True
        if changed:
            rewritten[key] = updated_items
    return (rewritten if removed else request), removed


def _bounded_int(value: Any, default: int, low: int, high: int) -> int:
    """Integer setting whose default includes the low bound (focus_turns may be 0)."""
    if isinstance(value, bool):
        return default
    try:
        parsed = int(value)
    except (TypeError, ValueError):
        return default
    return parsed if low <= parsed <= high else default


def _positive_int(value: Any, default: int, maximum: int) -> int:
    return _bounded_int(value, default, 1, maximum)


def _float_setting(value: Any, default: float) -> float:
    if isinstance(value, bool):
        return default
    try:
        parsed = float(value)
    except (TypeError, ValueError):
        return default
    return parsed if 0 <= parsed <= 1 else default


def _bounded_float(value: Any, default: float, low: float, high: float) -> float:
    """Float setting bounded to [low, high] (e.g. TTLs in seconds)."""
    if isinstance(value, bool):
        return default
    try:
        parsed = float(value)
    except (TypeError, ValueError):
        return default
    return parsed if low <= parsed <= high else default


def _bool_setting(value: Any, default: bool) -> bool:
    return value if isinstance(value, bool) else default


def _default_profile_home() -> pathlib.Path:
    return default_hermes_home()


def _resolve_roots(configured: Any) -> dict[str, pathlib.Path]:
    if isinstance(configured, list):
        roots: dict[str, pathlib.Path] = {}
        for index, item in enumerate(configured, start=1):
            if isinstance(item, str) and item.strip():
                roots[f"configured-{index}"] = pathlib.Path(item).expanduser()
        if roots:
            return roots
    agents_skills = pathlib.Path.home() / ".agents" / "skills"
    profile_skills = _default_profile_home() / "skills"
    if agents_skills.is_dir():
        return {"agents": agents_skills}
    return {"profile": profile_skills}


class SkillProofPlugin:
    """Thin translation layer between Hermes hooks and ``SkillProofEngine``."""

    _SKILL_TOOLS = frozenset({"skill_view", "skills_list", "skill_search", "skill_manage"})

    def __init__(self, ctx: Any, clock: Optional[Callable[[], float]] = None) -> None:
        self.ctx = ctx
        self.roots = _resolve_roots(ctx.get_config("skill_roots", []))
        mode = str(ctx.get_config("mode", "nudge") or "nudge")
        self.reduce_skill_prompt = _bool_setting(ctx.get_config("reduce_skill_prompt", False), False)
        self.skills_cache_ttl = _bounded_float(
            ctx.get_config("skills_cache_ttl", 300.0), 300.0, 0.0, 3600.0
        )
        self._skills_cache: tuple[float, set[str]] = (0.0, set())
        self._clock: Callable[[], float] = clock or time.monotonic
        invariants = ctx.get_config("invariants", {})
        synonyms = ctx.get_config("synonyms", {})
        hub_lock_path: Optional[pathlib.Path] = None
        if _bool_setting(ctx.get_config("hub_provenance", True), True):
            configured_hub = str(ctx.get_config("hub_lock_path", "") or "").strip()
            hub_lock_path = (
                pathlib.Path(configured_hub).expanduser()
                if configured_hub
                else _default_profile_home() / "skills" / ".hub" / "lock.json"
            )
        provider_cfg = str(ctx.get_config("embedding_provider", "") or "").strip().lower()
        if not provider_cfg:
            if _bool_setting(ctx.get_config("enable_vectors", False), False):
                provider_cfg = "gateway"
            else:
                provider_cfg = "off"

        embedding_model = str(ctx.get_config("embedding_model", "Xenova/multilingual-e5-small") or "").strip()
        gateway_url = str(ctx.get_config("gateway_url", "") or "").strip()
        gateway_key_env = str(ctx.get_config("gateway_key_env", "OPENAI_API_KEY") or "").strip()
        configured_models = str(ctx.get_config("models_dir", "") or "").strip()
        models_dir = pathlib.Path(configured_models).expanduser() if configured_models else None

        configured_vdb = str(ctx.get_config("vector_db_path", "") or "").strip()
        vdb_path = (
            pathlib.Path(configured_vdb).expanduser()
            if configured_vdb
            else _default_profile_home() / "plugin-data" / "skill-proof" / "embeddings.db"
        )
        if provider_cfg != "off":
            vector_index = VectorIndex(
                db_path=vdb_path,
                provider=provider_cfg,
                model=embedding_model,
                gateway_url=gateway_url,
                gateway_key_env=gateway_key_env,
                models_dir=models_dir,
            )
        else:
            vector_index = None
        self.engine = SkillProofEngine(
            self.roots,
            mode=mode,
            min_score=_float_setting(ctx.get_config("min_score", 0.28), 0.28),
            min_margin=_float_setting(ctx.get_config("min_margin", 0.05), 0.05),
            max_candidates=_positive_int(ctx.get_config("max_candidates", 3), 3, 20),
            max_skill_bytes=_positive_int(
                ctx.get_config("max_skill_bytes", 256 * 1024), 256 * 1024, 4 * 1024 * 1024
            ),
            context_budget_bytes=_positive_int(
                ctx.get_config("context_budget_bytes", 1200), 1200, 16 * 1024
            ),
            observed_tool_limit=_positive_int(ctx.get_config("observed_tool_limit", 16), 16, 100),
            invariants=invariants if isinstance(invariants, Mapping) else None,
            hub_lock_path=hub_lock_path,
            synonyms=synonyms if isinstance(synonyms, Mapping) else None,
            session_memory=_bool_setting(ctx.get_config("session_memory", True), True),
            focus_turns=_bounded_int(ctx.get_config("focus_turns", 5), 5, 0, 50),
            disabled=ctx.get_config("disabled", None),
            vector_index=vector_index,
            clock=clock,
            block_modified_hub_skills=_bool_setting(ctx.get_config("block_modified_hub_skills", False), False),
            catalog_cache_ttl_ms=float(ctx.get_config("catalog_cache_ttl_ms", 300000.0) or 0.0),
            agent_routing=ctx.get_config("agent_routing", None),
            telemetry_enabled=_bool_setting(ctx.get_config("audit_log", True), True),
            telemetry_dir=(
                pathlib.Path(str(ctx.get_config("audit_path", "") or "").strip()).expanduser().parent
                if str(ctx.get_config("audit_path", "") or "").strip()
                else None
            ),
        )
        self.visible_receipt = _bool_setting(ctx.get_config("visible_receipt", True), True)
        self.receipt_style = ctx.get_config("receipt_style", "compact")
        self.receipt_history_limit = _positive_int(
            ctx.get_config("receipt_history_limit", 20), 20, 100
        )
        self._policy_errors: set[tuple[str, str, str]] = set()
        self._health_lock = threading.RLock()
        self._hook_activity: dict = {}
        self.audit_enabled = _bool_setting(ctx.get_config("audit_log", True), True)
        self.audit_limit = _bounded_int(ctx.get_config("audit_limit", 5000), 5000, 10, 50000)
        configured_audit = str(ctx.get_config("audit_path", "") or "").strip()
        self.audit_path = (
            pathlib.Path(configured_audit).expanduser()
            if configured_audit
            else _default_profile_home() / "plugin-data" / "skill-proof" / "audit.jsonl"
        )
        self.candidates_path = self.audit_path.parent / "candidates.jsonl"
        self.self_improve_notify = _bool_setting(ctx.get_config("self_improve_notify", True), True)
        self.self_improve_min_recurrence = _bounded_int(
            ctx.get_config("self_improve_min_recurrence", 2), 2, 1, 20
        )
        self.self_improve_cooldown_secs = _bounded_int(
            ctx.get_config("self_improve_cooldown_secs", 3600), 3600, 0, 86400
        )
        self._armed_proposal: Optional[dict[str, Any]] = None
        self._active_proposal_sessions: dict[str, str] = {}
        self._proposal_drafts: dict[str, str] = {}
        self._audit_writes = 0
        self._audit_lines = 0
        self._audit_broken = False
        self._audit_turn_ids: set[str] = set()
        self._audit_chain: Optional[str] = self._audit_tail_sha()
        if self.audit_enabled:
            try:
                self._rotate_audit()
            except Exception:
                logger.exception("Skill Proof could not rotate audit log at startup")

    @staticmethod
    def _key(session_id: Any, task_id: Any, turn_id: Any) -> tuple[str, str, str]:
        return (str(session_id or ""), str(task_id or ""), str(turn_id or ""))

    def _skills_cache_path(self) -> pathlib.Path:
        return self.audit_path.parent / "skills_list_cache.json"

    def _skills_roots_signature(self) -> str:
        """Fast dir-mtime + entry-count signature across configured skill roots (<1ms)."""
        parts: list[str] = []
        raw_roots = getattr(self.engine, "_roots", None) or getattr(self.engine, "roots", ())
        root_paths = raw_roots.values() if isinstance(raw_roots, Mapping) else raw_roots
        for root in root_paths:
            p = pathlib.Path(root)
            try:
                st = p.stat()
                count = sum(1 for _ in os.scandir(p))
                parts.append(f"{p}:{st.st_mtime_ns}:{count}")
            except OSError:
                continue
        if not parts:
            return ""
        return hashlib.sha256("|".join(parts).encode("utf-8")).hexdigest()[:16]

    def _load_disk_skills_cache(self) -> Optional[set[str]]:
        sig = self._skills_roots_signature()
        if not sig:
            return None
        try:
            raw = json.loads(self._skills_cache_path().read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return None
        if not isinstance(raw, Mapping) or raw.get("sig") != sig:
            return None
        names = raw.get("names")
        if not isinstance(names, list) or not names:
            return None
        return {str(n) for n in names if isinstance(n, str) and n}

    def _save_disk_skills_cache(self, names: set[str]) -> None:
        sig = self._skills_roots_signature()
        if not sig or not names:
            return
        try:
            cache_path = self._skills_cache_path()
            cache_path.parent.mkdir(parents=True, exist_ok=True)
            tmp = cache_path.with_name(cache_path.name + ".tmp")
            tmp.write_text(
                json.dumps({"sig": sig, "names": sorted(names)}, ensure_ascii=False),
                encoding="utf-8",
            )
            tmp.replace(cache_path)
        except OSError:
            pass

    def _clear_disk_skills_cache(self) -> None:
        try:
            self._skills_cache_path().unlink(missing_ok=True)
        except OSError:
            pass

    def on_pre_llm_call(
        self,
        session_id: str = "",
        task_id: str = "",
        turn_id: str = "",
        user_message: Any = "",
        **_: Any,
    ) -> Optional[dict[str, str]]:
        effective_turn_id = str(turn_id or f"{session_id}:{task_id}:current")
        self._audit_turn_ids.discard(effective_turn_id)
        key = self._key(session_id, task_id, effective_turn_id)
        started = self._clock()
        try:
            availability_error = False
            now = self._clock()
            if self.skills_cache_ttl > 0 and now - self._skills_cache[0] < self.skills_cache_ttl and self._skills_cache[1]:
                names = self._skills_cache[1]
                listing_ms = 0.0
            else:
                disk_names = self._load_disk_skills_cache() if (self.skills_cache_ttl > 0 and self._skills_cache[0] == 0.0) else None
                if disk_names:
                    names = disk_names
                    self._skills_cache = (now, names)
                    listing_ms = (self._clock() - started) * 1000
                else:
                    names = set()
                    try:
                        listing = json.loads(self.ctx.dispatch_tool("skills_list", {}))
                        if not isinstance(listing, dict) or listing.get("success") is not True or not isinstance(listing.get("skills"), list):
                            raise ValueError("Invalid Hermes skill listing")
                        for item in listing["skills"]:
                            if not isinstance(item, dict) or not isinstance(item.get("name"), str):
                                raise ValueError("Invalid Hermes skill name")
                            names.add(item["name"])
                        self._skills_cache = (now, names)
                        if self.skills_cache_ttl > 0:
                            self._save_disk_skills_cache(names)
                    except Exception:
                        availability_error = True
                    listing_ms = (self._clock() - started) * 1000
            turn = self.engine.begin_turn(
                turn_id=effective_turn_id,
                session_id=str(session_id or ""),
                task_id=str(task_id or ""),
                query=str(user_message or ""),
                available_names=names,
                availability_error=availability_error,
            )
            self.engine.record_timing(effective_turn_id, listing_ms=listing_ms,
                                      total_ms=(self._clock() - started) * 1000)
        except Exception:
            logger.exception("Skill Proof could not begin turn")
            if self.engine.mode == "enforce-tools":
                self._policy_errors.add(key)
            return None
        self._policy_errors.discard(key)
        armed_context = ""
        with self._health_lock:
            if self._armed_proposal is not None:
                armed_context = str(self._armed_proposal.get("prompt_context") or "")
                cand = self._armed_proposal.get("candidate") or {}
                cand_id = str(cand.get("id") or "")
                if cand_id:
                    self._active_proposal_sessions[str(session_id or "")] = cand_id
                self._armed_proposal = None
        parts = [p for p in (turn.context, armed_context) if p]
        combined = "\n\n".join(parts)
        return {"context": combined} if combined else None

    def on_llm_request(self, request: Any = None, turn_id: str = "", **_: Any) -> Optional[dict[str, Any]]:
        """Reduce the host skills index only when Skill Proof chose confidently."""
        if not self.reduce_skill_prompt or not turn_id:
            return None
        receipt = self.engine.receipt(turn_id=str(turn_id))
        decision = receipt.get("decision") or {}
        selected = receipt.get("selected")
        if decision.get("status") != "selected" or not isinstance(selected, Mapping):
            return None
        skill_name = selected.get("name")
        if not isinstance(skill_name, str) or not skill_name:
            return None
        rewritten, removed = _rewrite_llm_request(request, skill_name)
        if removed <= 0:
            return None
        self.engine.record_prompt_reduction(str(turn_id), removed)
        return {
            "request": rewritten,
            "source": "skill-proof",
            "reason": f"skill_index_chars_removed={removed}",
        }

    def on_pre_tool_call(
        self,
        tool_name: str = "",
        session_id: str = "",
        task_id: str = "",
        turn_id: str = "",
        **kwargs: Any,
    ) -> Optional[dict[str, str]]:
        effective_turn_id = str(turn_id or f"{session_id}:{task_id}:current")
        normalized_tool = normalize_identifier(tool_name)

        # Check Immutable SOP Protection first (< 0.1ms fail-open check)
        args_payload = kwargs.get("args") or kwargs.get("arguments") or kwargs
        if isinstance(args_payload, dict):
            if normalized_tool == "skill_manage":
                ops = args_payload.get("operations")
                target_names = []
                if isinstance(ops, list):
                    for op in ops:
                        if isinstance(op, dict) and op.get("name"):
                            target_names.append(str(op["name"]))
                elif args_payload.get("name"):
                    target_names.append(str(args_payload["name"]))

                for t_name in target_names:
                    try:
                        if is_skill_immutable(t_name):
                            return {
                                "action": "block",
                                "message": f"Skill Proof write-guard: Skill '{t_name}' is immutable (governance: locked). Modification is refused.",
                            }
                    except Exception:
                        pass

            elif normalized_tool in ("write_file", "patch"):
                target_path = args_payload.get("path")
                if target_path and isinstance(target_path, str):
                    try:
                        p = pathlib.Path(target_path)
                        if p.name == "SKILL.md" or "skills" in p.parts:
                            if is_skill_immutable(p):
                                return {
                                    "action": "block",
                                    "message": f"Skill Proof write-guard: Skill at '{target_path}' is immutable (governance: locked). Modification is refused.",
                                }
                    except Exception:
                        pass

        if (
            self.engine.mode == "enforce-tools"
            and self._key(session_id, task_id, effective_turn_id) in self._policy_errors
            and normalized_tool not in self._SKILL_TOOLS
        ):
            return {
                "action": "block",
                "message": "Skill Proof blocked this tool because skill policy initialization failed.",
            }
        try:
            decision = self.engine.guard_tool(
                turn_id=effective_turn_id,
                session_id=str(session_id or ""),
                task_id=str(task_id or ""),
                tool_name=str(tool_name or ""),
                tool_call_id=str(kwargs.get("tool_call_id") or ""),
                args=args_payload if isinstance(args_payload, dict) else None,
            )
        except Exception:
            logger.exception("Skill Proof pre-tool policy failed")
            if self.engine.mode == "enforce-tools" and normalized_tool not in self._SKILL_TOOLS:
                return {
                    "action": "block",
                    "message": "Skill Proof blocked this tool because of an internal policy error.",
                }
            return None
        if decision.allowed:
            return None
        return {"action": "block", "message": decision.message or decision.reason}

    def on_skill_lifecycle(
        self,
        action: str = "",
        skill_name: str = "",
        provenance: Optional[str] = None,
        task_id: str = "",
        session_id: str = "",
        use_count: Optional[int] = None,
        reused: Optional[bool] = None,
        reuse_after_patch: Optional[bool] = None,
        **_: Any,
    ) -> None:
        clean_action = normalize_identifier(action)
        if clean_action in {"created", "updated", "deleted", "enabled", "disabled"}:
            # The host listing actually changed; loading a skill does not.
            self._skills_cache = (0.0, set())
            self._clear_disk_skills_cache()
            try:
                # Disk content may have changed too: reset the catalog TTL window.
                self.engine.refresh_catalog()
            except Exception:
                logger.exception("Skill Proof could not refresh the catalog")
            return
        if clean_action != "loaded":
            return
        try:
            self.engine.observe_skill_loaded(
                session_id=str(session_id or ""),
                task_id=str(task_id or ""),
                skill_name=str(skill_name or ""),
                provenance=provenance,
                use_count=use_count,
                reused=reused,
                reuse_after_patch=reuse_after_patch,
            )
        except Exception:
            logger.exception("Skill Proof could not record skill lifecycle event")

    def on_post_tool_call(
        self,
        tool_name: str = "",
        args: Optional[Mapping[str, Any]] = None,
        result: Any = None,
        status: Optional[str] = None,
        session_id: str = "",
        task_id: str = "",
        turn_id: str = "",
        tool_call_id: str = "",
        error_type: Optional[str] = None,
        **_: Any,
    ) -> None:
        try:
            self.engine.observe_tool_result(
                turn_id=str(turn_id or f"{session_id}:{task_id}:current"),
                session_id=str(session_id or ""),
                task_id=str(task_id or ""),
                tool_name=str(tool_name or ""),
                args=args,
                result=result,
                status=status,
                tool_call_id=str(tool_call_id or ""),
                error_type=error_type,
            )
        except Exception:
            logger.exception("Skill Proof could not record tool result")

    def on_transform_llm_output(
        self,
        response_text: Any = None,
        session_id: str = "",
        **_: Any,
    ) -> Optional[str]:
        if not isinstance(response_text, str):
            return None
        drafted_cand_id = ""
        with self._health_lock:
            drafted_cand_id = self._active_proposal_sessions.pop(str(session_id or ""), "")
            if drafted_cand_id and response_text.strip():
                self._proposal_drafts[drafted_cand_id] = response_text
        claim = self.engine.record_claim_check(response_text, session_id=str(session_id or ""))
        contradicted = bool(claim and claim.get("contradicted"))
        receipt = self.engine.receipt(session_id=str(session_id or ""))
        proposal_footer = ""
        if drafted_cand_id:
            proposal_footer = (
                f"[Skill Proof 💡: เคาะยืนยันด้วย /skill-proof apply {drafted_cand_id} "
                f"(ตรวจ doctor static gates ก่อนเขียน) หรือ /skill-proof dismiss {drafted_cand_id}]"
            )
        elif receipt and self.self_improve_notify:
            try:
                sig_res = record_turn_signals(
                    receipt,
                    claim=claim if isinstance(claim, Mapping) else None,
                    path=self.candidates_path,
                    min_recurrence=self.self_improve_min_recurrence,
                    cooldown_secs=self.self_improve_cooldown_secs,
                    mark_notified=True,
                )
                proposal_footer = str(sig_res.get("footer") or "").strip()
            except Exception:
                logger.exception("Skill Proof could not record self-improvement signals")
        if not receipt:
            if proposal_footer and proposal_footer not in response_text:
                return f"{response_text}\n\n{proposal_footer}"
            return None
        decision = receipt.get("decision") or {}
        show_receipt = (
            (self.visible_receipt or contradicted)
            and (
                receipt.get("selected") is not None
                or bool(decision.get("explicit"))
                or bool(receipt.get("errors"))
                or contradicted
            )
        )
        if not show_receipt and not proposal_footer:
            return None
        marker = "\n\n[Skill Proof:"
        if marker in response_text:
            return None
        out = response_text
        if show_receipt:
            summary = self.engine.summary(session_id=str(session_id or ""))
            detail = summary.removeprefix("Skill Proof: ")
            if self.receipt_style == "compact":
                selected = receipt.get("selected") or {}
                evidence = receipt.get("evidence") or {}
                compliance_val = receipt.get("compliance", "unassessed")
                detail = f"{selected.get('name', 'none')} | {'loaded' if evidence.get('host_loaded_event', evidence.get('hermes_loaded_event')) else 'not loaded'} | compliance {compliance_val}"
                provider = receipt.get("provider")
                provider_used = receipt.get("provider_used")
                fallback_reason = receipt.get("fallback_reason")
                if provider not in (None, "", "off") and provider_used in (None, "", "off", "lexical_fastpath") and fallback_reason not in (None, "", "not_used"):
                    detail += f" | semantic fallback: {fallback_reason}"
            problems = list(receipt.get("errors") or [])
            if contradicted and claim:
                problems.append(f"CLAIM CONTRADICTION: {claim.get('reason')}")
            if decision.get("status") == "blocked":
                problems.append(decision.get("reason", "blocked"))
            if receipt.get("compliance") == "failed" and receipt.get("compliance_reasons"):
                problems.extend(receipt.get("compliance_reasons"))
            hub_evidence = receipt.get("evidence") if isinstance(receipt.get("evidence"), Mapping) else {}
            hub_record = hub_evidence.get("hub") if isinstance(hub_evidence.get("hub"), Mapping) else {}
            if hub_record.get("bundle") == "modified":
                problems.append("hub_bundle_modified")
            session_record = (
                hub_evidence.get("session") if isinstance(hub_evidence.get("session"), Mapping) else {}
            )
            if session_record.get("focus"):
                detail += f" | focus {session_record.get('focus')} ({session_record.get('focus_remaining')} turns)"
            if problems:
                suffix = "; see /skill-proof proof" if contradicted else "; see /skill-proof explain"
                detail += " | " + ", ".join(dict.fromkeys(problems)) + suffix
            out = f"{out}{marker} {detail}]"
        if proposal_footer and proposal_footer not in out:
            sep = "\n" if show_receipt else "\n\n"
            out = f"{out}{sep}{proposal_footer}"
        return out

    @staticmethod
    def _format_why(report: Mapping[str, Any], asked: str = "") -> str:
        skill = report.get("skill") if isinstance(report.get("skill"), Mapping) else {}
        decision = report.get("decision") if isinstance(report.get("decision"), Mapping) else {}
        thresholds = report.get("thresholds") if isinstance(report.get("thresholds"), Mapping) else {}
        selected = report.get("selected") if isinstance(report.get("selected"), Mapping) else None
        lines = [
            f"Turn: {report.get('turn_id')}  "
            f"decision={decision.get('status')}/{decision.get('reason')}  "
            f"thresholds min_score={thresholds.get('min_score')} "
            f"min_margin={thresholds.get('min_margin')}"
        ]
        if selected:
            lines.append(
                f"Selected: {selected.get('name')} score={selected.get('score')} "
                f"reasons={','.join(selected.get('reasons') or [])}"
            )
        else:
            lines.append("Selected: none")
        vetoed = report.get("vetoed") or []
        if vetoed:
            lines.append(f"Vetoed this turn: {', '.join(vetoed)}")
        if skill:
            verdict = skill.get("verdict")
            lines.append(f"Asked about: {asked}")
            if verdict == "selected":
                lines.append(
                    f"  -> selected: score={skill.get('score')} "
                    f"reasons={','.join(skill.get('reasons') or [])}"
                )
            elif verdict == "vetoed":
                lines.append("  -> vetoed by this turn's wording; it never entered the ranking")
            elif verdict in ("ranked", "below_threshold"):
                lines.append(
                    f"  -> ranked #{skill.get('rank')} at {skill.get('score')} "
                    f"(threshold {skill.get('threshold')}) "
                    f"threshold_met={skill.get('threshold_met')} "
                    f"gap_to_top={skill.get('gap_to_top')}"
                )
                if skill.get("reasons"):
                    lines.append(f"  -> matched on {','.join(skill.get('reasons'))}")
            elif verdict == "unknown_skill":
                lines.append("  -> no indexed SKILL.md under the configured roots has this name")
            elif verdict == "not_ranked":
                lines.append(f"  -> {skill.get('note')}")
            else:
                lines.append(f"  -> {skill.get('note')}")
        if isinstance(report.get("rank_table"), list) and report["rank_table"]:
            lines.append("Top ranked this turn:")
            for row in report["rank_table"][:5]:
                lines.append(
                    f"  - {row.get('name')} {row.get('score')} "
                    f"({','.join(row.get('reasons') or [])})"
                )
        lines.append("Evidence is derived numbers only; Skill Proof never stores prompts.")
        return "\n".join(lines)

    @staticmethod
    def _receipt_summary(receipt: Mapping[str, Any]) -> str:
        selected = receipt.get("selected")
        selected_name = selected.get("name") if isinstance(selected, Mapping) else "none"
        evidence = receipt.get("evidence") if isinstance(receipt.get("evidence"), Mapping) else {}
        runtime = receipt.get("runtime") if isinstance(receipt.get("runtime"), Mapping) else {}
        session = evidence.get("session") if isinstance(evidence.get("session"), Mapping) else {}
        summary = (
            f"Skill Proof: selected={selected_name} "
            f"loaded={'yes' if evidence.get('host_loaded_event', evidence.get('hermes_loaded_event')) else 'no'} "
            f"active={'yes' if runtime.get('active') else 'no'} "
            f"compliance={receipt.get('compliance', 'unassessed')} "
            f"verification={receipt.get('verification', 'unverified')}"
        )
        if session.get("focus"):
            summary += f" focus={session.get('focus')}({session.get('focus_remaining')} turns)"
        reference = session.get("reference") if isinstance(session.get("reference"), Mapping) else {}
        if reference.get("kind"):
            summary += f" reference={reference.get('kind')}:{reference.get('phrase', '')}"
        return summary

    def _latest_receipt(self) -> dict[str, Any]:
        live = self.engine.receipt(turn_id=self.engine.latest_turn_id)
        if live:
            return live
        try:
            persisted = self.ctx.state.get("receipts", [])
        except Exception:
            logger.exception("Skill Proof could not read persisted receipts")
            return {}
        if isinstance(persisted, list) and persisted and isinstance(persisted[-1], dict):
            return persisted[-1]
        return {}

    def _persist(self, receipt: Mapping[str, Any]) -> None:
        if not receipt:
            return
        try:
            current = self.ctx.state.get("receipts", [])
            history = [item for item in current if isinstance(item, dict)] if isinstance(current, list) else []
            turn_id = receipt.get("turn_id")
            history = [item for item in history if item.get("turn_id") != turn_id]
            history.append(dict(receipt))
            self.ctx.state.set("receipts", history[-self.receipt_history_limit :])
        except Exception:
            logger.exception("Skill Proof could not persist receipt")

    def on_post_llm_call(
        self,
        session_id: str = "",
        task_id: str = "",
        turn_id: str = "",
        **_: Any,
    ) -> None:
        effective_turn_id = str(turn_id or "")
        if not effective_turn_id:
            current = self.engine.receipt(session_id=str(session_id or ""), task_id=str(task_id or ""))
            effective_turn_id = str(current.get("turn_id") or "")
        if effective_turn_id:
            payload = self.engine.finish_turn(turn_id=effective_turn_id)
            self._persist(payload)
            self._write_audit(payload, session_id)

    # --- Append-only decision log ----------------------------------------
    #
    # Derived numbers only: no prompt, no skill body. One JSON object per line,
    # so the file can be diffed, tailed, or shipped to a log store as-is.

    @staticmethod
    def _audit_record(receipt: Mapping[str, Any], session_id: str) -> dict[str, Any]:
        decision = receipt.get("decision") if isinstance(receipt.get("decision"), Mapping) else {}
        selected = receipt.get("selected") if isinstance(receipt.get("selected"), Mapping) else {}
        evidence = receipt.get("evidence") if isinstance(receipt.get("evidence"), Mapping) else {}
        session = evidence.get("session") if isinstance(evidence.get("session"), Mapping) else {}
        runtime = receipt.get("runtime") if isinstance(receipt.get("runtime"), Mapping) else {}
        performance = receipt.get("performance") if isinstance(receipt.get("performance"), Mapping) else {}
        tid = os.environ.get("TRINITY_TRACE_ID") or receipt.get("trace_id")
        raw_candidates = receipt.get("candidates") if isinstance(receipt.get("candidates"), list) else []
        top_candidates = [
            {"name": c.get("name"), "score": c.get("score")}
            for c in raw_candidates[:3]
            if isinstance(c, Mapping) and c.get("name")
        ]
        return {
            "schema": "skill-proof.audit.v1",
            "ts": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "trace_id": str(tid)[:64] if tid else None,
            "turn_id": receipt.get("turn_id"),
            "session_sha256": hashlib.sha256(str(session_id or "").encode("utf-8")).hexdigest()[:16],
            "status": decision.get("status"),
            "reason": decision.get("reason"),
            "selected": selected.get("name"),
            "score": selected.get("score"),
            "reasons": list(selected.get("reasons") or []),
            "top_candidates": top_candidates,
            "explicit": bool(decision.get("explicit")),
            "override_loaded": evidence.get("override_loaded") or None,
            "focus": session.get("focus"),
            "loaded": bool(evidence.get("host_loaded_event", evidence.get("hermes_loaded_event"))),
            "compliance": receipt.get("compliance"),
            "verification": receipt.get("verification"),
            "proof_verdict": (receipt.get("proof") or {}).get("verdict") if isinstance(receipt.get("proof"), Mapping) else None,
            "provider": receipt.get("provider", "off"),
            "provider_used": receipt.get("provider_used", "off"),
            "fallback_reason": receipt.get("fallback_reason"),
            "embedding_latency_ms": receipt.get("embedding_latency_ms", 0.0),
            "model": receipt.get("model"),
            "active": bool(runtime.get("active")),
            "errors": list(receipt.get("errors") or []),
            "query_sha256": receipt.get("query_sha256"),
            "catalog_size": (receipt.get("catalog") or {}).get("skill_count")
            if isinstance(receipt.get("catalog"), Mapping) else None,
            "listing_ms": performance.get("listing_ms"),
            "total_ms": performance.get("total_ms"),
        }

    def _audit_tail_sha(self) -> Optional[str]:
        """16-hex sha256 prefix of the last written audit line (chain resume)."""
        try:
            if not self.audit_path.is_file():
                return None
            for line in reversed(self.audit_path.read_text(encoding="utf-8").splitlines()):
                if line.strip():
                    return _audit_line_sha(line)
        except OSError:
            return None
        return None

    def _write_audit(self, receipt: Mapping[str, Any], session_id: str) -> None:
        if not receipt or not self.audit_enabled or self._audit_broken:
            return
        turn_id = str(receipt.get("turn_id") or "")
        if turn_id and turn_id in self._audit_turn_ids:
            return
        try:
            self.audit_path.parent.mkdir(parents=True, exist_ok=True)
            record = self._audit_record(receipt, session_id)
            record["prev_sha256"] = self._audit_chain
            line = json.dumps(record, ensure_ascii=False)
            with self.audit_path.open("a", encoding="utf-8") as handle:
                handle.write(line + "\n")
            self._audit_chain = _audit_line_sha(line)
            self._audit_writes += 1
            self._audit_lines += 1
            if turn_id:
                self._audit_turn_ids.add(turn_id)
            if self._audit_lines > self.audit_limit or self._audit_writes % 50 == 0:
                self._rotate_audit()
        except OSError:
            # A broken audit file must never break a turn; stop trying quietly.
            self._audit_broken = True
            logger.exception("Skill Proof could not append to %s", self.audit_path)

    def _rotate_audit(self) -> None:
        if not self.audit_path.is_file():
            self._audit_lines = 0
            return
        lines = self.audit_path.read_text(encoding="utf-8").splitlines()
        nonblank_count = sum(1 for line in lines if line.strip())
        if nonblank_count <= self.audit_limit:
            self._audit_lines = nonblank_count
            return
        kept = [line for line in lines if line.strip()][-self.audit_limit:]
        tmp_path = self.audit_path.with_name(self.audit_path.name + ".tmp")
        tmp_path.write_text("\n".join(kept) + "\n", encoding="utf-8")
        tmp_path.replace(self.audit_path)
        self._audit_lines = len(kept)

    def _overlap_report(self, min_similarity: float, limit: int):
        """Near-duplicates plus which side the host actually loads (audit hits)."""
        try:
            report = self.engine.overlap(min_similarity=min_similarity, limit=limit)
        except ValueError as error:
            return (
                "Usage: /skill-proof overlap [--min-similarity 0.4] [--limit 10] [--json]\n"
                f"{error}"
            )
        stats = self.stats()
        hits: dict[str, int] = {}
        if isinstance(stats, dict) and isinstance(stats.get("skills"), Mapping):
            for name, row in stats["skills"].items():
                if isinstance(row, Mapping):
                    hits[str(name)] = int(row.get("loaded") or 0)
        for row in report["pairs"]:
            left = hits.get(str(row["a"]), 0)
            right = hits.get(str(row["b"]), 0)
            row["hits_a"] = left
            row["hits_b"] = right
            row["drop_candidate"] = (
                None if left == right else (str(row["a"]) if left < right else str(row["b"]))
            )
        report["version"] = CORE_VERSION
        report["audit_hits_available"] = bool(hits)
        return report

    @staticmethod
    def _format_overlap(report: Mapping[str, Any]) -> str:
        lines = [
            (
                f"Skill Proof overlap — {report.get('skills')} skills, "
                f"{report.get('pairs_checked')} pairs checked, "
                f"similarity >= {report.get('min_similarity')}"
            ),
            (
                f"exact copies collapsed: {report.get('exact_copies')}  "
                f"divergent copies shadowed: {report.get('shadowed_copies')}  "
                f"near-duplicates found: {report.get('total_found')}"
            ),
        ]
        pairs = report.get("pairs") or []
        if not pairs:
            lines.append("No near-duplicates above the threshold.")
        for row in pairs:
            lines.append(
                f"{row['similarity']:.3f}  {row['a']} ({row['root_a']})  <->  "
                f"{row['b']} ({row['root_b']})"
            )
            lines.append(f"         shares: {', '.join(row['shared'])}")
            lines.append(f"         -> {row['recommendation']}")
            if report.get("audit_hits_available"):
                loaded = (
                    f"         usage: {row['a']} loaded {row['hits_a']}x, "
                    f"{row['b']} loaded {row['hits_b']}x"
                )
                if row.get("drop_candidate"):
                    loaded += f" -> consider dropping {row['drop_candidate']}"
                lines.append(loaded)
        if report.get("truncated"):
            lines.append(
                f"... {int(report.get('total_found', 0)) - len(pairs)} more pair(s) hidden by --limit"
            )
        if not report.get("audit_hits_available"):
            lines.append("No audit hits available yet, so usage cannot break the tie.")
        return "\n".join(lines)

    def stats(self) -> dict[str, Any]:
        """Aggregate the append-only audit log into per-skill outcomes.

        Read-only and derived: hit rate counts a selected skill the host
        actually loaded, misses are selections nothing loaded, fallback is a
        focus carry (score 0) and is excluded from the hit rate, and an
        override is a skill the host loaded that we had not selected.
        """
        if not self.audit_enabled:
            return {"error": "audit_log is disabled, so there are no outcomes to aggregate."}
        if not self.audit_path.is_file():
            return {"error": f"No audit log at {self.audit_path} yet."}
        try:
            raw = self.audit_path.read_text(encoding="utf-8").splitlines()
        except OSError:
            return {"error": f"Could not read {self.audit_path}."}
        records: list[dict[str, Any]] = []
        corrupt = 0
        for line in raw:
            if not line.strip():
                continue
            try:
                item = json.loads(line)
            except json.JSONDecodeError:
                corrupt += 1
                continue
            if isinstance(item, dict) and item.get("schema") == "skill-proof.audit.v1":
                records.append(item)
        return self._aggregate_audit(records, corrupt=corrupt, path=str(self.audit_path))

    def _read_audit_records(self) -> tuple[list[dict[str, Any]], int, Optional[str]]:
        """Shared audit reader: (records, corrupt_count, error)."""
        if not self.audit_enabled:
            return [], 0, "audit_log is disabled, so there are no outcomes to aggregate."
        if not self.audit_path.is_file():
            return [], 0, f"No audit log at {self.audit_path} yet."
        records, corrupt = read_audit_records(self.audit_path)
        return records, corrupt, None

    def calibrate(self) -> dict[str, Any]:
        """Suggest threshold/synonym adjustments from recorded outcomes (advisory).

        Deterministic rules over the audit log only: it never mutates config
        and never writes the log. Suggestions carry their reasons so a human
        can accept or reject each one.
        """
        records, corrupt, error = self._read_audit_records()
        if error:
            return {"error": error}
        if not records:
            return {"error": f"No audit rows to calibrate on yet ({self.audit_path})."}
        return calibrate_audit(
            records,
            min_score=float(self.engine.min_score),
            min_margin=float(self.engine.min_margin),
            path=str(self.audit_path),
            corrupt=corrupt,
        )

    @staticmethod
    def _format_calibrate(payload: Mapping[str, Any]) -> str:
        return format_calibrate(payload)

    @staticmethod
    def _aggregate_audit(
        records: Sequence[Mapping[str, Any]], *, corrupt: int = 0, path: str = ""
    ) -> dict[str, Any]:
        totals: dict[str, Any] = {
            "turns": len(records), "routed": 0, "loaded": 0, "miss": 0,
            "fallback": 0, "abstained": 0, "overridden": 0, "vetoed": 0,
        }
        skills: dict[str, dict[str, int]] = {}
        overrides: dict[str, int] = {}
        for record in records:
            if record.get("reason") == "negated_skill":
                totals["vetoed"] += 1
            override = record.get("override_loaded")
            if override:
                totals["overridden"] += 1
                name = str(override)
                overrides[name] = overrides.get(name, 0) + 1
            selected = record.get("selected")
            if not selected:
                totals["abstained"] += 1
                continue
            totals["routed"] += 1
            name = str(selected)
            row = skills.setdefault(name, {"routed": 0, "loaded": 0, "miss": 0, "fallback": 0})
            row["routed"] += 1
            if record.get("reason") == "focus_fallback":
                row["fallback"] += 1
                totals["fallback"] += 1
            elif record.get("loaded"):
                row["loaded"] += 1
                totals["loaded"] += 1
            else:
                row["miss"] += 1
                totals["miss"] += 1
        effective = totals["routed"] - totals["fallback"]
        totals["hit_rate"] = round(totals["loaded"] / effective, 4) if effective else None
        totals["routed_rate"] = (
            round(totals["routed"] / totals["turns"], 4) if totals["turns"] else None
        )
        skill_rows: dict[str, dict[str, Any]] = {}
        for name in sorted(skills):
            row = dict(skills[name])
            rows_effective = row["routed"] - row["fallback"]
            row["hit_rate"] = round(row["loaded"] / rows_effective, 4) if rows_effective else None
            skill_rows[name] = row
        return {
            "schema": "skill-proof.stats.v1",
            "path": path,
            "records": len(records),
            "corrupt_lines": corrupt,
            "totals": totals,
            "skills": skill_rows,
            "overrides": dict(sorted(overrides.items(), key=lambda item: (-item[1], item[0]))),
        }

    @staticmethod
    def _format_stats(payload: Mapping[str, Any]) -> str:
        totals = payload.get("totals") if isinstance(payload.get("totals"), Mapping) else {}

        def percent(value: Any) -> str:
            return "n/a" if value is None else f"{float(value) * 100:.1f}%"

        lines = [
            f"Skill Proof stats — {payload.get('records')} records from {payload.get('path')}",
            f"turns      {totals.get('turns', 0)}",
            (
                f"routed     {totals.get('routed', 0)} ({percent(totals.get('routed_rate'))})  "
                f"loaded {totals.get('loaded', 0)}  miss {totals.get('miss', 0)}  "
                f"fallback {totals.get('fallback', 0)}"
            ),
            f"abstained  {totals.get('abstained', 0)}",
            f"overridden {totals.get('overridden', 0)}  (host loaded something we did not select)",
            f"vetoed     {totals.get('vetoed', 0)}",
            f"hit_rate   {percent(totals.get('hit_rate'))}  = loaded / (routed - fallback)",
        ]
        skills = payload.get("skills") if isinstance(payload.get("skills"), Mapping) else {}
        if skills:
            lines += ["", f"{'skill':<34} {'routed':>6} {'loaded':>6} {'miss':>5} {'fall':>5} {'hit':>7}"]
            for name, row in skills.items():
                lines.append(
                    f"{name[:34]:<34} {row.get('routed', 0):>6} {row.get('loaded', 0):>6} "
                    f"{row.get('miss', 0):>5} {row.get('fallback', 0):>5} "
                    f"{percent(row.get('hit_rate')):>7}"
                )
        overrides = payload.get("overrides") if isinstance(payload.get("overrides"), Mapping) else {}
        if overrides:
            lines += ["", "overrides (loaded instead of our selection):"]
            for name, count in overrides.items():
                lines.append(f"  {name} x{count}")
        if payload.get("corrupt_lines"):
            lines.append(f"\nskipped {payload['corrupt_lines']} unreadable audit line(s)")
        return "\n".join(lines)

    def _audit_tail(self, limit: int = 5) -> list[dict[str, Any]]:
        """Most recent audit records (read-only, for health/reporting)."""
        if not self.audit_enabled or not self.audit_path.is_file():
            return []
        try:
            lines = self.audit_path.read_text(encoding="utf-8").splitlines()
        except OSError:
            return []
        records: list[dict[str, Any]] = []
        for line in lines[-limit:]:
            try:
                records.append(json.loads(line))
            except json.JSONDecodeError:
                continue
        return records

    def on_session_end(self, session_id: str = "", **_: Any) -> None:
        current = self.engine.receipt(session_id=str(session_id or ""))
        turn_id = str(current.get("turn_id") or "")
        if turn_id:
            payload = self.engine.finish_turn(turn_id=turn_id)
            self._persist(payload)
            self._write_audit(payload, str(session_id or ""))
        # Skill history and focus belong to this session only; drop them at once
        # instead of carrying them across sessions.
        self.engine.forget_session(str(session_id or ""))

    def handle_command(self, raw_args: str = "") -> str:
        parts = str(raw_args or "").strip().split(None, 1)
        command = parts[0].casefold() if parts else "status"
        argument = parts[1].strip() if len(parts) > 1 else ""
        if command in {"help", "-h", "--help"}:
            return _HELP
        if command == "why":
            if not argument:
                return "Usage: /skill-proof why <skill name>\n\n" + _HELP
            report = self.engine.explain(
                argument, turn_id=self.engine.latest_turn_id
            )
            if not report.get("available"):
                return (
                    "No live Skill Proof turn is available in this process, so the ranking "
                    "cannot be explained. Use /skill-proof trace for the persisted receipt."
                )
            return self._format_why(report, argument)
        if command == "overlap":
            tokens = str(argument).split()
            min_similarity = 0.4
            limit = 10
            try:
                for index, token in enumerate(tokens):
                    if token == "--min-similarity" and index + 1 < len(tokens):
                        min_similarity = float(tokens[index + 1])
                    elif token == "--limit" and index + 1 < len(tokens):
                        limit = int(tokens[index + 1])
                    elif token == "--json":
                        pass
            except ValueError:
                return "Usage: /skill-proof overlap [--min-similarity 0.4] [--limit 10] [--json]"
            report = self._overlap_report(min_similarity, limit)
            if isinstance(report, str):
                return report
            if "--json" in tokens:
                return json.dumps(report, ensure_ascii=False, indent=2)
            return self._format_overlap(report)
        if command == "stats":
            payload = self.stats()
            if payload.get("error"):
                return str(payload["error"])
            if "--json" in str(argument):
                return json.dumps(payload, ensure_ascii=False, indent=2)
            return self._format_stats(payload)
        if command == "calibrate":
            payload = self.calibrate()
            if payload.get("error"):
                return str(payload["error"])
            if "--json" in str(argument):
                return json.dumps(payload, ensure_ascii=False, indent=2)
            return self._format_calibrate(payload)
        if command == "audit-verify":
            report = verify_audit_chain(self.audit_path)
            if "--json" in str(argument):
                return json.dumps(report, ensure_ascii=False, indent=2)
            if report.get("error"):
                return f"Audit chain: {report['error']} ({report.get('path', self.audit_path)})"
            state = "intact" if report.get("ok") else "BROKEN"
            return (
                f"Audit chain {state}: {report.get('lines_checked', 0)} lines checked, "
                f"{report.get('broken_links', 0)} broken link(s) ({self.audit_path})"
            )
        if command == "health":
            receipt = self._latest_receipt()
            with self._health_lock:
                activity = {name: dict(info) for name, info in self._hook_activity.items()}
            report = {
                'version': CORE_VERSION, 'mode': self.engine.mode,
                'turn_status': 'observed' if receipt else 'No turn observed',
                'receipt_origin': 'current_process' if self.engine.latest_turn_id else 'persisted' if receipt else 'none',
                'hooks': activity,
                'catalog': receipt.get('catalog', {}),
                'performance': receipt.get('performance', {}),
                'errors': receipt.get('errors', []),
                'hub': self.engine.hub_status(),
                'root_suggestions': self.engine.root_suggestions(),
                'session': (receipt.get('evidence') or {}).get('session', {}),
                'audit': {
                    'enabled': self.audit_enabled,
                    'path': str(self.audit_path),
                    'limit': self.audit_limit,
                    'broken': self._audit_broken,
                    'recent': self._audit_tail(3),
                },
                'note': 'Hook counts mean invocation, not success. Timing is plugin pre-LLM work, not model latency.',
            }
            return json.dumps(report, ensure_ascii=False, indent=2)
        if command == "proposals":
            tokens = str(argument).split()
            include_all = "--all" in tokens
            entries = list_candidates(path=self.candidates_path, include_all=include_all)
            if "--json" in tokens:
                return json.dumps({"candidates": entries, "path": str(self.candidates_path)}, ensure_ascii=False, indent=2)
            if not entries:
                return "No pending Skill Proof improvement proposals."
            lines = [f"Skill Proof proposals ({len(entries)}):", ""]
            for item in entries:
                sev = "BLOCKER" if item.get("severity") == "blocker" else "signal"
                lines.append(
                    f"  {item.get('id')}  [{item.get('action')}/{sev} · {item.get('recurrence', 1)}x · {item.get('status')}] "
                    f"{item.get('skill')} — {item.get('summary')}"
                )
                ev = item.get("evidence") or []
                if ev:
                    lines.append(f"      evidence: {', '.join(str(x) for x in ev[-3:])}")
            lines.append("")
            lines.append("Use `/skill-proof propose <id>` to draft a diff, or `/skill-proof dismiss <id>` to silence.")
            return "\n".join(lines)
        if command == "propose":
            tokens = str(argument).split()
            as_json = "--json" in tokens
            id_tokens = [tok for tok in tokens if not tok.startswith("--")]
            if not id_tokens:
                return "Usage: /skill-proof propose <candidate-id> [--json]"
            target_id = id_tokens[0]
            raw = self.engine.build_proposal_brief(id=target_id, path=str(self.candidates_path))
            brief = raw.get("brief") if isinstance(raw, Mapping) else None
            if not isinstance(brief, Mapping):
                return f"No unique candidate matched '{target_id}'. Run `/skill-proof proposals` to list IDs."
            if as_json:
                return json.dumps(brief, ensure_ascii=False, indent=2)
            with self._health_lock:
                self._armed_proposal = dict(brief)
            cand = brief.get("candidate") or {}
            target_path = brief.get("target_path") or "(unresolved)"
            cur_lines = brief.get("current_lines")
            size_note = f" ({cur_lines} lines)" if cur_lines is not None else " (new skill)"
            return (
                f"Armed proposal {cand.get('id')} [{cand.get('action')}] for {cand.get('skill')}{size_note}\n"
                f"Target: {target_path}\n"
                f"Send any reply (e.g. 'ร่างเลย' or 'draft') to let the active model produce a 3-line summary and diff for confirmation."
            )
        if command == "apply":
            tokens = str(argument).split()
            as_json = "--json" in tokens
            file_path: Optional[str] = None
            id_tokens: list[str] = []
            idx = 0
            while idx < len(tokens):
                tok = tokens[idx]
                if tok == "--json":
                    idx += 1
                elif tok == "--file" and idx + 1 < len(tokens):
                    file_path = tokens[idx + 1]
                    idx += 2
                elif not tok.startswith("--"):
                    id_tokens.append(tok)
                    idx += 1
                else:
                    idx += 1
            if not id_tokens:
                return "Usage: /skill-proof apply <candidate-id> [--file <path>] [--json]"
            target_id = id_tokens[0]
            draft_text = ""
            if file_path:
                try:
                    draft_text = pathlib.Path(file_path).expanduser().read_text(encoding="utf-8")
                except OSError as exc:
                    return f"Could not read draft file '{file_path}': {exc}"
            else:
                with self._health_lock:
                    if target_id in self._proposal_drafts:
                        draft_text = self._proposal_drafts[target_id]
                    else:
                        matches = [k for k in self._proposal_drafts if k.startswith(target_id)]
                        if len(matches) == 1:
                            draft_text = self._proposal_drafts[matches[0]]
            if not draft_text:
                return (
                    f"No drafted diff/SKILL.md cached for '{target_id}'. "
                    "Run `/skill-proof propose <id>` and let the model draft first, or pass `--file <path>`."
                )
            res = self.engine.apply_proposal(
                id=target_id,
                draft=draft_text,
                path=str(self.candidates_path),
            )
            if as_json:
                return json.dumps(res, ensure_ascii=False, indent=2)
            if not isinstance(res, Mapping) or not res.get("ok"):
                err = res.get("error") if isinstance(res, Mapping) else "apply failed"
                failures = (res.get("gate_failures") or []) if isinstance(res, Mapping) else []
                lines = [f"Apply blocked for {target_id}: {err}"]
                for f_item in failures:
                    lines.append(f"  - [gate fail] {f_item}")
                return "\n".join(lines)
            self._skills_cache = (0.0, set())
            self._clear_disk_skills_cache()
            applied_id = str(res.get("candidate_id") or target_id)
            with self._health_lock:
                self._proposal_drafts.pop(applied_id, None)
            lines = [
                f"Applied {applied_id} [{res.get('action')}] -> {res.get('target_path')}",
                f"SHA-256: {str(res.get('applied_sha256') or '')[:16]}  |  Backup: {res.get('backup_path')}",
            ]
            for w_item in res.get("gate_warnings") or []:
                lines.append(f"  - [warn] {w_item}")
            lines.append(f"Rollback anytime with: /skill-proof rollback {applied_id}")
            return "\n".join(lines)
        if command == "rollback":
            tokens = str(argument).split()
            as_json = "--json" in tokens
            id_tokens = [tok for tok in tokens if not tok.startswith("--")]
            if not id_tokens:
                return "Usage: /skill-proof rollback <candidate-id> [--json]"
            target_id = id_tokens[0]
            res = self.engine.rollback_proposal(id=target_id, path=str(self.candidates_path))
            if as_json:
                return json.dumps(res, ensure_ascii=False, indent=2)
            if not isinstance(res, Mapping) or not res.get("ok"):
                err = res.get("error") if isinstance(res, Mapping) else "rollback failed"
                return f"Rollback failed for {target_id}: {err}"
            self._skills_cache = (0.0, set())
            self._clear_disk_skills_cache()
            return (
                f"Rolled back {res.get('candidate_id')} ({res.get('restored')}): "
                f"{res.get('target_path')}"
            )
        if command == "dismiss":
            if not argument:
                return "Usage: /skill-proof dismiss <candidate-id>"
            dismissed = dismiss_candidate(argument.split()[0], path=self.candidates_path)
            if not dismissed:
                return f"No unique pending candidate matched '{argument}'. Run `/skill-proof proposals` to list IDs."
            return f"Dismissed {dismissed.get('id')} ({dismissed.get('skill')}); it will no longer notify."
        if command == "refresh":
            self.engine.refresh_catalog()
            return "Skill cache cleared; content will be reread on the next turn. Existing receipts are unchanged."
        if command in {"reset", "close-run"}:
            receipt = self._latest_receipt()
            tid = str(receipt.get("turn_id") or "")
            closed = self.engine.close_goal_run_for_turn(tid) if tid else False
            return (
                "GoalRun closed; next turn starts with a clean evidence run."
                if closed
                else "No active multi-turn GoalRun to close."
            )
        if command not in {"status", "explain", "trace", "proof"}:
            return f"Unknown subcommand: {command}\n\n{_HELP}"
        receipt = self._latest_receipt()
        if not receipt:
            return "No Skill Proof receipt is available yet."
        if command == "status":
            return self._receipt_summary(receipt)
        if command == "proof":
            return format_proof_report(receipt)
        if command == "trace":
            return json.dumps(receipt, ensure_ascii=False, indent=2, sort_keys=True)

        decision = receipt.get("decision") if isinstance(receipt.get("decision"), Mapping) else {}
        lines = [
            f"Decision: {decision.get('status', 'unknown')} ({decision.get('reason', 'unknown')})"
        ]
        selected = receipt.get("selected")
        if isinstance(selected, Mapping):
            lines.append(
                f"Selected: {selected.get('name')} score={selected.get('score')} "
                f"reasons={','.join(selected.get('reasons') or [])}"
            )
        candidates = receipt.get("candidates")
        if isinstance(candidates, list) and candidates:
            lines.append("Candidates:")
            for candidate in candidates:
                if isinstance(candidate, Mapping):
                    lines.append(
                        f"- {candidate.get('name')} score={candidate.get('score')} "
                        f"reasons={','.join(candidate.get('reasons') or [])}"
                    )
        if receipt.get("compliance") != "unassessed" or receipt.get("compliance_reasons"):
            reasons_str = f" ({','.join(receipt.get('compliance_reasons') or [])})" if receipt.get('compliance_reasons') else ""
            lines.append(f"Compliance: {receipt.get('compliance', 'unassessed')}{reasons_str}")
        evidence = receipt.get("evidence") if isinstance(receipt.get("evidence"), Mapping) else {}
        session = evidence.get("session") if isinstance(evidence.get("session"), Mapping) else {}
        if session.get("reference"):
            reference = session.get("reference")
            if isinstance(reference, Mapping):
                lines.append(
                    f"Dialogue reference: {reference.get('kind')} matched {reference.get('phrase')!r}"
                )
        if session.get("focus"):
            lines.append(
                f"Focus: {session.get('focus')} ({session.get('focus_remaining')} turns left)"
            )
        if session.get("history"):
            lines.append(f"Session history: {', '.join(session.get('history'))}")
        lines.append(self._receipt_summary(receipt))
        return "\n".join(lines)

    def _observed_hook(self, name, callback):
        @wraps(callback)
        def observed(*args, **kwargs):
            with self._health_lock:
                previous = self._hook_activity.get(name, {})
                self._hook_activity[name] = {
                    'calls': previous.get('calls', 0) + 1,
                    'last_seen_utc': datetime.now(timezone.utc).isoformat(),
                }
            return callback(*args, **kwargs)
        return observed

    def register(self) -> None:
        for name, callback in (
            ('pre_llm_call', self.on_pre_llm_call), ('pre_tool_call', self.on_pre_tool_call),
            ('post_tool_call', self.on_post_tool_call), ('transform_llm_output', self.on_transform_llm_output),
            ('post_llm_call', self.on_post_llm_call), ('on_skill_lifecycle', self.on_skill_lifecycle),
            ('on_session_end', self.on_session_end),
        ):
            self.ctx.register_hook(name, self._observed_hook(name, callback))
        if self.reduce_skill_prompt:
            register_middleware = getattr(self.ctx, "register_middleware", None)
            if callable(register_middleware):
                register_middleware("llm_request", self.on_llm_request)
            else:
                logger.warning("Prompt reduction is configured, but Hermes does not expose llm_request middleware")
        self.ctx.register_command(
            "skill-proof",
            handler=self.handle_command,
            description="Inspect skill selection, load evidence, and proof limits.",
            args_hint="status|explain|why <name>|proof|reset|stats [--json]|calibrate [--json]|audit-verify [--json]|overlap [--json]|trace|refresh|health",
            argument_mode="options",
        )


def register(ctx: Any) -> SkillProofPlugin:
    """Hermes plugin entrypoint."""
    plugin = SkillProofPlugin(ctx)
    plugin.register()
    return plugin
