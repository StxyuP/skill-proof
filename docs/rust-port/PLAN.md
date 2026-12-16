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

| Module | Status |
|---|---|
| `security.rs` | ✅ 14 tests · parity 200 files / 78 findings |
| `contract.rs` | ✅ 13 tests · parity 27 cases |
| `models.rs` | ✅ shared types |
| `catalog.rs` | in progress |
| `ranking.rs`, `dialogue.rs` | pending |
| `proof.rs`, `compliance.rs` | pending |
| `engine.rs`, `doctor.rs` | pending |
| CLI + plugin shim | pending |

## Lessons so far

- **fancy-regex ≈ CPython, not faster.** Lookahead port was parity-exact but 1.7 s vs CPython 0.93 s
  scan-only. Linear `regex` crate + explicit post-checks: 41–59 ms (≈16–22×). Default to `regex`.
- `fancy-regex` `RegexBuilder::case_insensitive(true)` (0.14) misses matches inline `(?i)` catches.
- Python `\s+` + lookahead backtracking is observable (`pip install  -r x` matches). Mirror it.
- `str.splitlines()` ≠ `str.lines()` → `pycompat::py_splitlines`.
- `std::env::temp_dir()` is poisoned by git-bash `TMP=/tmp`; tests use `CARGO_TARGET_TMPDIR`.
- Hermes plugin hooks are Python callables (`plugin.yaml` `provides_hooks`) — the shim must stay
  Python; it will talk to the Rust engine over a long-lived stdio child (spawn once, ~1–3 ms/call).
