"""Differential parity: Python oracle vs Rust for `select_skill` (ranking).

Usage:
    python scripts/parity/ranking_parity.py

Builds the Rust `ranking_dump` example, scans the two real skill roots with the
Python `scan_catalog` oracle (`skill_proof/_catalog.py`) and compares
`skill_proof._ranking.select_skill` against the Rust implementation for:

- every query in `~/.skill-proof/golden_queries.json`
- the `select_skill` / negation queries from `tests/test_core.py`,
  `tests/test_multilingual_expansion.py`, `tests/test_trss_regressions.py`
  (plus the related routing tests)
- a few option-coverage cases (exclude / preferred / companion bonus /
  agent manifest / custom synonyms / limit)

Compares status, reason, selected candidate, ordered candidate list (name,
score, reasons, companions, recommended_reference), explicit/required flags,
suggested agent and the rank table exactly. Prints `PARITY OK: N queries`
(exit 0) or the first differences (exit 1).
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
import tempfile

REPO = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

from skill_proof._catalog import extract_explicit_skill_names, scan_catalog  # noqa: E402
from skill_proof._ranking import select_skill  # noqa: E402

ROOTS = {
    "agents": pathlib.Path("C:/Users/gugmn/.agents/skills"),
    "hermes": pathlib.Path("C:/Users/gugmn/AppData/Local/hermes/skills"),
}

GOLDEN_PATH = pathlib.Path.home() / ".skill-proof" / "golden_queries.json"


def golden_specs() -> list[dict]:
    specs: list[dict] = []
    if GOLDEN_PATH.is_file():
        golden = json.loads(GOLDEN_PATH.read_text(encoding="utf-8"))
        for case in golden.get("cases", []):
            specs.append({"query": case["query"]})
    return specs


def test_specs() -> list[dict]:
    specs: list[dict] = []

    def add(query: str, **options) -> None:
        spec = {"query": query}
        spec.update(options)
        specs.append(spec)

    # tests/test_core.py — SelectionTests
    add("Design a landing page but use the requested skill", explicit_names=["python-tdd"])
    add("Design a landing page", explicit_names=["missing-skill"])
    add("Use tests", explicit_names=["python-tdd"])
    add("Use two skills", explicit_names=["python-tdd", "frontend-design"])
    add("Please use python-tdd for this change")
    add("Please do not use python-tdd for this change")
    add("ไม่เอา python-tdd")
    add("ช่วยทำ tdd ในโปรเจกต์นี้ให้หน่อย")
    add("Don't use $python-tdd here", explicit_names=["python-tdd"])
    add("Use $python-tdd but without frontend-design", explicit_names=["python-tdd"])
    add("ui")
    add("Book a table for dinner tonight")
    add("ช่วยสร้างและตรวจเอกสารภาษาไทย")
    add("Use $python-tdd now", explicit_names=["python-tdd"])
    add("use skill frontend-design", explicit_names=["frontend-design"])
    add("ใช้สกิล python-tdd", explicit_names=["python-tdd"])
    add("ช่วยทำ dashboard สวยๆ")
    add("please review my pull request")
    add("ช่วยดูโค้ด Python ให้หน่อย ไม่เอา TDD ขอแค่หาจุดบั๊ก")
    add("")

    # tests/test_multilingual_expansion.py
    for query in (
        "Bitte nicht python-tdd verwenden",
        "Ohne python-tdd entwickeln",
        "Ne pas utiliser python-tdd ici",
        "Sans python-tdd",
        "No usar python-tdd en este proyecto",
        "Sin python-tdd",
        "python-tddは使わないでください",
        "python-tddは不要です",
        "Đừng dùng python-tdd",
        "Không dùng python-tdd",
        "さっきと同じスキルでお願い",
        "aufhören mit python-tdd",
    ):
        add(query)

    # tests/test_trss_regressions.py — explicit-name queries (parser exercised
    # through the explicit_names option)
    trss_cases: list[tuple[str, tuple[str, ...] | None]] = [
        ("ใช้ skill proof plugin ดูหน่อย", None),
        ("ใช้สกิล pdf กับ xlsx", None),
        ("use skill pdf and xlsx", None),
        ("use skill pdf and summarize it", ("pdf", "xlsx")),
        ("use skills pdf and xlsx", ("pdf", "xlsx")),
        ("$missing", ("pdf",)),
        ("use skill pdf and skill xlsx", ("pdf", "xlsx")),
        ("ใช้สกิล pdf และสกิล xlsx", ("pdf", "xlsx")),
    ]
    for query, known in trss_cases:
        names = list(extract_explicit_skill_names(query, known_names=known))
        add(query, explicit_names=names)

    # tests/test_global_hardening.py
    for query in (
        "कोड की समीक्षा करें और बग ठीक करें",
        "请帮我 进行 代码审查 和 单元测试",
        "코드리뷰 부탁드립니다",
        "不要用 python-tdd 做这个任务",
        "ห้ามใช้ python-tdd ในงานนี้",
        "don't use python-tdd for this",
    ):
        add(query)

    # tests/test_memcore_synergy.py
    for query in (
        "apply tdd workflow for this module",
        "completely unrelated astrology query",
        "code-review my pull request",
    ):
        add(query)

    # tests/test_plugin.py — Thai concept bridge with empty synonyms
    add("ช่วยเขียนแคปชันไอจีให้หน่อย", synonyms={})

    # tests/test_hub_routing_and_eval.py
    for query in (
        "use $ig-caption",
        "use $legacy-ig-alias",
        "find viral reels with ig-viral",
    ):
        add(query)

    # tests/test_vector.py — lexical queries (vector reranking dropped in Rust)
    add("help me make a landing page")
    add("do not use skill-a")

    # Option coverage (not in Python tests, exercises the remaining branches)
    add("ทำให้บทความนี้เป็นภาษาคน ลบความเป็น AI ออกหน่อย", exclude=["humanizer"])
    add(
        "ทำให้บทความนี้เป็นภาษาคน ลบความเป็น AI ออกหน่อย",
        preferred="humanizer",
        preferred_bonus=0.05,
    )
    add(
        "open a GitHub PR and check CI with gh CLI",
        companion_bonus={"github": 0.04, "code-craft": 0.02},
    )
    add(
        "open a GitHub PR",
        agent_manifest=[["alpha", ["github"]], ["beta", ["pull request"]]],
    )
    add(
        "ช่วยเขียนแคปชันไอจีให้หน่อย",
        synonyms={"ig-growth": ["แคปชัน"]},
    )
    add("python", limit=1)
    add(
        "write an IG caption with ig-caption",
        limit=5,
        min_score=0.1,
        min_margin=0.01,
    )
    add("review pull request", exclude=["github-code-review"])
    return specs


def build_queries() -> list[dict]:
    return golden_specs() + test_specs()


FIXTURE_SKILLS = [
    ("python-tdd", "Write tests before Python implementation"),
    ("frontend-design", "Design a polished landing page and frontend"),
    ("test-driven-development", "TDD tests before code"),
    ("python-debugpy", "Debug Python code and bugs"),
    ("ui-ux-pro-max", "UI/UX design intelligence"),
    ("github-pr-workflow", "GitHub PR lifecycle"),
    ("thai-docs", "สร้างและตรวจเอกสารภาษาไทย"),
    ("ig-caption", "Write Instagram caption and hashtags."),
    ("code-review", "Code review and inspection"),
]


def fixture_skill_bytes(name: str, description: str) -> bytes:
    return (
        "---\n"
        f"name: {name}\n"
        f"description: {description}\n"
        "metadata:\n"
        "  hermes:\n"
        "    tags: [testing, workflow]\n"
        "---\n\n"
        f"# {name}\n\n"
        "Follow the workflow.\n"
    ).encode("utf-8")


def build_fixture_root() -> tuple[pathlib.Path, tempfile.TemporaryDirectory]:
    tmp = tempfile.TemporaryDirectory(prefix="skill_proof_ranking_parity_")
    root = pathlib.Path(tmp.name)
    for index, (name, description) in enumerate(FIXTURE_SKILLS):
        directory = root / f"skill-{index}"
        directory.mkdir(parents=True)
        (directory / "SKILL.md").write_bytes(fixture_skill_bytes(name, description))
    return root, tmp


def candidate_dict(candidate) -> dict:
    return {
        "name": candidate.skill.name,
        "skill_id": candidate.skill.skill_id,
        "score": candidate.score,
        "reasons": list(candidate.reasons),
        "companions": list(candidate.companions),
        "recommended_reference": candidate.recommended_reference,
    }


def selection_dict(selection) -> dict:
    return {
        "status": selection.status,
        "reason": selection.reason,
        "explicit": bool(selection.explicit),
        "required": bool(selection.required),
        "suggested_agent": selection.suggested_agent,
        "selected": candidate_dict(selection.selected) if selection.selected else None,
        "candidates": [candidate_dict(c) for c in selection.candidates],
        "rank_table": [
            {"name": row.name, "score": row.score, "reasons": list(row.reasons)}
            for row in selection.rank_table
        ],
    }


def python_results(catalog, specs: list[dict]) -> list[dict]:
    results: list[dict] = []
    for spec in specs:
        kwargs: dict = {}
        if "explicit_names" in spec:
            kwargs["explicit_names"] = tuple(spec["explicit_names"])
        if "synonyms" in spec:
            raw = spec["synonyms"]
            kwargs["synonyms"] = (
                None if raw is None else {k: tuple(v) for k, v in raw.items()}
            )
        if "exclude" in spec:
            kwargs["exclude"] = tuple(spec["exclude"])
        if "preferred" in spec:
            kwargs["preferred"] = spec["preferred"]
        if "preferred_bonus" in spec:
            kwargs["preferred_bonus"] = spec["preferred_bonus"]
        if "companion_bonus" in spec:
            kwargs["companion_bonus"] = dict(spec["companion_bonus"])
        if "agent_manifest" in spec:
            kwargs["agent_manifest"] = {
                agent: tuple(keywords) for agent, keywords in spec["agent_manifest"]
            }
        if "min_score" in spec:
            kwargs["min_score"] = spec["min_score"]
        if "min_margin" in spec:
            kwargs["min_margin"] = spec["min_margin"]
        if "limit" in spec:
            kwargs["limit"] = spec["limit"]
        selection = select_skill(catalog, spec["query"], **kwargs)
        results.append(selection_dict(selection))
    return results


def build_rust() -> pathlib.Path | None:
    proc = subprocess.run(
        ["cargo", "build", "-p", "skill-proof-core", "--example", "ranking_dump"],
        cwd=str(REPO),
        capture_output=True,
        text=True,
        timeout=600,
    )
    if proc.returncode != 0:
        print("cargo build failed:")
        print(proc.stderr[-2000:])
        return None
    exe = REPO / "target" / "debug" / "examples" / "ranking_dump.exe"
    if not exe.is_file():
        exe = REPO / "target" / "debug" / "examples" / "ranking_dump"
    if not exe.is_file():
        print(f"built example not found at {exe}")
        return None
    return exe


def first_diff(specs: list[dict], py: list[dict], rs: list[dict]) -> str:
    if len(py) != len(rs):
        return f"result count differs: py={len(py)} rs={len(rs)}"
    for index, (a, b) in enumerate(zip(py, rs)):
        if a == b:
            continue
        query = specs[index].get("query")
        lines = [f"query[{index}] {query!r} differs"]
        for key in a:
            if a.get(key) != b.get(key):
                lines.append(
                    f"  {key}:\n"
                    f"    py: {json.dumps(a.get(key), ensure_ascii=False)[:1200]}\n"
                    f"    rs: {json.dumps(b.get(key), ensure_ascii=False)[:1200]}"
                )
        return "\n".join(lines)
    return "unknown difference"


def run_rust(
    exe: pathlib.Path,
    roots: dict[str, pathlib.Path],
    specs: list[dict],
    disabled: list[str] | None = None,
) -> list[dict] | None:
    payload: dict = {
        "roots": {root_id: str(path) for root_id, path in sorted(roots.items())},
        "queries": specs,
    }
    if disabled is not None:
        payload["disabled"] = disabled
    proc = subprocess.run(
        [str(exe)],
        input=json.dumps(payload, ensure_ascii=False),
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=300,
    )
    if proc.returncode != 0:
        print("rust dump failed:", proc.stderr[-1500:])
        return None
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        print(f"rust dump produced invalid JSON: {exc}")
        print(proc.stdout[:500])
        return None


def main() -> int:
    for root_id, root in ROOTS.items():
        if not root.is_dir():
            print(f"missing root {root_id!r}: {root}")
            return 1
    if not GOLDEN_PATH.is_file():
        print(f"missing golden queries: {GOLDEN_PATH}")
        return 1

    specs = build_queries()
    exe = build_rust()
    if exe is None:
        return 1

    catalog = scan_catalog(dict(sorted(ROOTS.items())))
    py = python_results(catalog, specs)
    rs = run_rust(exe, ROOTS, specs)
    if rs is None:
        return 1
    if py != rs:
        print("MISMATCH (real roots):")
        print(first_diff(specs, py, rs))
        return 1

    # Synthetic fixture root mirroring the Python unit-test catalogs so the
    # negated / explicit branches are exercised against identical inputs too.
    fixture_specs = test_specs()
    fixture_root, fixture_tmp = build_fixture_root()
    try:
        fixture_roots = {"local": fixture_root}
        fixture_catalog = scan_catalog({"local": fixture_root}, disabled=[])
        py_fixture = python_results(fixture_catalog, fixture_specs)
        rs_fixture = run_rust(exe, fixture_roots, fixture_specs, disabled=[])
        if rs_fixture is None:
            return 1
        if py_fixture != rs_fixture:
            print("MISMATCH (fixture root):")
            print(first_diff(fixture_specs, py_fixture, rs_fixture))
            return 1
    finally:
        fixture_tmp.cleanup()

    print(f"PARITY OK: {len(specs) + len(fixture_specs)} queries")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
