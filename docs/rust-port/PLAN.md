# Skill Proof v3 — Rust, lean

**Started:** 2026-12-16 · branch `rust-rewrite` · Hermes plugin `skill-proof` disabled while porting.

## Scope decision (2026-12-16, พี่โชค): port only what is used daily, cut the rest

Evidence used: `config.yaml` `embedding_provider: "off"`; `embeddings.db` dormant since 21 Nov;
no MCP/bridge registration in any client config; no evolve/crystallize artifacts in
`~/.skill-proof`; audit log (1,280 rows) shows only the Hermes plugin loop running daily.

### KEEP (ported)

| Area | Python source | Rust |
|---|---|---|
| catalog + frontmatter parse + roots | `_catalog.py` | `catalog.rs` |
| lexical ranking (BM25, synonyms, n-grams) | `_ranking.py` | `ranking.rs` |
| negation veto | `_dialogue.py` (negation subset) | `dialogue.rs` |
| proof contract parse | `_proof.py` (parse half) | `contract.rs` ✅ |
| proof evaluator | `_proof.py` (evaluator) | `proof.rs` |
| compliance / turn policy | `_compliance.py` | `compliance.rs` |
| security scanner | `_security.py` | `security.rs` ✅ |
| routing engine, receipts, audit chain | `core.py` | `engine.rs` |
| health checks | `doctor.py` | `doctor.rs` |
| CLI: `select`, `search`, `read`, `scan`, `roots`, `doctor`, `audit stats`, `status`, `overlap` | `cli.py` (trimmed) | `skill-proof-cli` |
| Hermes plugin hooks | `__init__.py` | thin Python shim over the Rust engine |

### CUT (delete, do not port)

| Cut | LOC | Why |
|---|---:|---|
| `models.py` + `_vector.py` + CLI `models/setup/prefetch/remove` | ~1,000 | embedding provider off, cache dormant |
| `evolve.py`, `eval_suite.py`, `crystallize.py`, `trace_skills.py` + CLI `evolve/crystallize/mine/eval` | ~1,740 | no artifacts, never scheduled |
| `bridge.py`, `handoff.py`, `mcp_install.py`, `mcp_server.py` + CLI `bridge/handoff/compile/install/clients/uninstall` | ~1,930 | no MCP/bridge registration on this host |
| `vault.py` reconcile/lock/patch + `prune.py` + CLI `vault *`, `audit prune` | ~1,260 | vault is junction-based and stable; keep only `is_skill_immutable` + `vault status` |
| `_dialogue.py` session memory / dialogue-reference extras | ~400 | keep negation veto only |

Result target: ~14k LOC Python → roughly 5–6k LOC Rust, single binary, no Python runtime for CLI.

## Rules of the port

1. `main` (Python) is the oracle until a module passes parity; then its Python file is deleted.
2. Rust tests mirror the Python tests; differential harnesses live in `scripts/parity/`.
3. Outputs compared to the oracle must match exactly (values, ordering, normalisation).
4. After the port: delete the Python package and the old tests; the repo is Rust + thin plugin shim.

## Layout

```
Cargo.toml                     workspace
crates/skill-proof-core/       library (modules above)
crates/skill-proof-cli/        `skill-proof` binary (CLI + hook daemon for the Hermes shim)
scripts/parity/                differential harnesses (Python oracle vs Rust)
```

## Status

Verified 2026-12-17: `cargo test --workspace` → 164 passed, 0 failed; all 7 parity harnesses green.

| Module | Status |
|---|---|
| `security.rs` | ✅ 10 tests · parity 78 findings across 2 roots |
| `contract.rs` | ✅ 13 tests · parity 17 cases |
| `models.rs` | ✅ shared types |
| `pycompat.rs` | ✅ Python-compat helpers |
| `catalog.rs` | ✅ 38 tests · parity 58 skills / 10 diagnostics |
| `ranking.rs` | ✅ 30 tests · parity 156 queries |
| `dialogue.rs` | ✅ 16 tests (negation veto) |
| `proof.rs` | ✅ 30 tests · parity 28 scenarios |
| `compliance.rs` | ✅ 12 tests |
| `engine.rs` | ✅ parity 8 engine steps |
| `doctor.rs` | ✅ 10 tests · parity 8 checks |
| `reading.rs` | ✅ covered by catalog tests |
| CLI `skill-proof` | ✅ builds; `doctor` runs against the real roots |
| `hookd.rs` + `python_shim/` | ⚠️ written, uncommitted, Hermes plugin still disabled |

Open before the port lands:

- commit `hookd.rs`, `python_shim/skill_proof/__init__.py`, the rustfmt pass, and the `walkdir` removal (working tree is dirty)
- prove shim → `skill-proof hookd` end-to-end, then re-enable the Hermes plugin
- delete the Python oracle (`skill_proof/`, ~14.2k LOC) and old tests; run the full Python suite one last time before that
- clear the 2 warnings: unused `TurnState.context` (`engine.rs:150`), unneeded `mut` (`main.rs:112`)

## Lessons so far

- **fancy-regex ≈ CPython, not faster.** Lookahead port was parity-exact but 1.7 s vs CPython 0.93 s
  scan-only. Linear `regex` crate + explicit post-checks: 41–59 ms (≈16–22×). Default to `regex`.
- `fancy-regex` `RegexBuilder::case_insensitive(true)` (0.14) misses matches inline `(?i)` catches.
- Python `\s+` + lookahead backtracking is observable (`pip install  -r x` matches). Mirror it.
- `str.splitlines()` ≠ `str.lines()` → `pycompat::py_splitlines`.
- `std::env::temp_dir()` is poisoned by git-bash `TMP=/tmp`; tests use `CARGO_TARGET_TMPDIR`.
- Hermes plugin hooks are Python callables (`plugin.yaml` `provides_hooks`) — the shim must stay
  Python; it will talk to the Rust engine over a long-lived stdio child (spawn once, ~1–3 ms/call).
