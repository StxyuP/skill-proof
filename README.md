# Skill Proof

Deterministic skill router, catalog auditor, and proof-contract gatekeeper for Hermes Agent skill libraries.

The engine is Rust (`crates/skill-proof-core`, `crates/skill-proof-cli`). A two-file Python adapter (`__init__.py` + `skill_proof/__init__.py`) exists only because Hermes plugin hooks must be Python callables: it starts one `skill-proof hookd` child process per Hermes session and proxies every hook over newline-delimited JSON.

## Layout

| Path | Role |
| :--- | :--- |
| `crates/skill-proof-core` | Router, catalog scanner, contract evaluator, security scan, doctor, compliance/audit math |
| `crates/skill-proof-cli` | `skill-proof` binary: offline CLI plus the `hookd` stdio bridge |
| `__init__.py` | Hermes plugin adapter (hook wiring, prompt rewrite, audit chain, `/skill-proof` command) |
| `skill_proof/__init__.py` | Thin Python shim: spawns `hookd` and proxies calls to it |
| `plugin.yaml` | Hermes plugin manifest (hooks + config schema) |

## Build

```bash
cargo build --release -p skill-proof-cli     # target/release/skill-proof.exe
cargo test --workspace
```

The shim looks for the binary at `target/release/skill-proof(.exe)`, then `target/debug/`.

## CLI

```text
skill-proof roots                    detected skill roots
skill-proof scan [--json]            catalog summary + diagnostics
skill-proof read <name>              one skill's parsed frontmatter and body
skill-proof select <query>           lexical routing decision with candidates
skill-proof doctor [--json]          health checks (vault, stub corruption, drift, contracts, security)
skill-proof overlap [--json]         near-duplicate skills across roots
skill-proof audit stats [--json]     selection rate, dead-skill candidates, usage evidence
skill-proof status                   version + catalog size
```

`--root <path>` (repeatable) overrides auto-detected roots.

## Hermes plugin

Hooks: `pre_llm_call`, `pre_tool_call`, `post_tool_call`, `transform_llm_output`, `post_llm_call`, `on_skill_lifecycle`, `on_session_end`. The plugin also registers the `/skill-proof` command (`status`, `explain`, `why <name>`, `proof`, `stats`, `calibrate`, `audit-verify`, `overlap`, `trace`, `refresh`, `health`, `reset`).

Config keys and defaults live in `plugin.yaml`. Audit records are written to `<hermes home>/plugin-data/skill-proof/audit.jsonl`, hash-chained (`prev_sha256`) and rotated to `audit_limit` lines.

## Port notes

The Rust rewrite replaced the Python oracle; the parity scripts that compared the two are gone with it. `docs/rust-port/PLAN.md` records what each module covers. Vector/embedding reranking, evolution tickets, golden eval, MCP server and vault reconcile/lock were cut in the lean v3 engine — `embedding_provider` stays in the schema only so existing configs keep parsing (the engine is lexical-only).
