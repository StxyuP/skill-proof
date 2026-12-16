# Skill Proof → Rust port

**Started:** 2026-12-16 · branch `rust-rewrite` · Hermes plugin `skill-proof` disabled while porting
(`hermes plugins disable skill-proof`).

## Rules of the port

1. `main` (the Python package) is the **oracle**. It is not edited during the port.
2. One module at a time: Rust implementation → Rust tests (ported from `tests/`) → differential
   parity run against the Python oracle (`scripts/parity/<module>_parity.py`) → only then delete
   the Python module in the same commit.
3. Outputs compared to the oracle must match **exactly** (JSON values, ordering, normalisation).
4. `cargo test` and the Python suite (`python -m pytest -q`, 289 passed / 2 skipped on `main`)
   both stay green until the Python side is gone.
5. No Python left at the end except a thin Hermes plugin adapter (hooks are Python callables —
   `plugin.yaml` `provides_hooks` → Hermes imports the directory as a Python package). The adapter
   will call the Rust core (PyO3 `abi3` module or a long-lived stdio child — decided in phase P2).

## Layout

```
Cargo.toml                     workspace
crates/skill-proof-core/       library: catalog, ranking, contracts, security, engine
crates/skill-proof-cli/        (later) `skill-proof` CLI + `skill-proof-mcp` stdio server
scripts/parity/                differential harnesses (Python oracle vs Rust)
```

## Module checklist

| Python (main) | LOC | Rust target | Status |
|---|---:|---|---|
| `_security.py` | 178 | `security.rs` | ✅ ported · 14 tests · parity OK (200 files, 78 findings) |
| `_proof.py` (parse half: contract parsing) | ~230 | `contract.rs` | ✅ ported · 13 tests · parity OK (27 cases, 10 from real vault) |
| `_proof.py` (evaluator) | ~446 | `proof.rs` | pending |
| `models.py` | 516 | `models.rs` | pending |
| `_catalog.py` | 1340 | `catalog.rs` | pending |
| `_ranking.py` | 1083 | `ranking.rs` | pending |
| `_dialogue.py` | 632 | `dialogue.rs` | pending |
| `_vector.py` | 484 | `vector.rs` | pending |
| `_compliance.py` | 206 | `compliance.rs` | pending |
| `core.py` | 2070 | `engine.rs` | pending |
| `doctor.py` | 330 | `doctor.rs` | pending |
| `vault.py` | 870 | `vault.rs` | pending |
| `prune.py` | 394 | `prune.rs` | pending |
| `crystallize.py` | 273 | `crystallize.rs` | pending |
| `evolve.py` | 956 | `evolve.rs` | pending |
| `eval_suite.py` | 248 | `eval.rs` | pending |
| `handoff.py` | 171 | `handoff.rs` | pending |
| `trace_skills.py` | 260 | `trace.rs` | pending |
| `mcp_install.py` | 427 | `mcp_install.rs` | pending |
| `mcp_server.py` | 688 | `mcp_server.rs` | pending |
| `cli.py` | 1574 | `cli.rs` | pending |
| `bridge.py` | 647 | `bridge.rs` | pending |
| `reading.py` | 63 | `reading.rs` | pending |
| `__init__.py` (plugin adapter) | 1417 | Python shim over Rust (P2) | pending |

## Verification commands

```bash
cargo test -p skill-proof-core
cargo build -p skill-proof-core --example security_dump --example contract_dump
python scripts/parity/security_parity.py "C:/Users/gugmn/AppData/Local/hermes/skills" "C:/Users/gugmn/.agents/skills"
python scripts/parity/contract_parity.py "C:/Users/gugmn/AppData/Local/hermes/skills" "C:/Users/gugmn/.agents/skills"
```

## Lessons so far

- **fancy-regex ≈ CPython, not faster.** A first port of `_security.py` with `fancy-regex`
  (to keep `(?!…)` lookaheads verbatim) was parity-exact but scanned 200 SKILL.md files in
  ~1.7 s release / ~33 s debug — same as Python's 0.93 s scan-only. Rewrote with the linear
  `regex` crate: lookaheads became prefix regex + explicit post-check; scan-only dropped to
  **41–59 ms** (≈16–22× faster than CPython's 927 ms). Keep the `regex` crate as the default
  choice; only reach for backtracking engines when nothing else expresses the pattern.
- **`fancy-regex` `RegexBuilder::case_insensitive(true)`** in 0.14 misses matches that inline
  `(?i)` catches (`\bnpx\s+-y\b` vs `"NPX -Y foo"`). Inline flag only.
- **Python `\s+` + lookahead backtracking is observable**: `pip install  -r x` (two spaces)
  matches in Python because `\s+` can back off to one whitespace char. The Rust post-check
  reproduces this (see `pip_install_lookahead_matches_python_backtracking`).
- **`str.splitlines()` ≠ `str.lines()`**: Python splits on `\r`, `\v`, `\f`, `\x1c-\x1e`, `\x85`,
  `\u2028`, `\u2029` too. `security::py_splitlines` mirrors it.
- `std::env::temp_dir()` in tests is poisoned by the git-bash env (`TMP=/tmp`); use
  `env!("CARGO_TARGET_TMPDIR")` for test scratch files.
