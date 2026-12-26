<div align="center">

<img src="assets/hero.svg" alt="Skill Proof — Deterministic SKILL.md router, catalog doctor, and proof gate" width="100%" />

<h1>Skill Proof</h1>

<p><strong>Deterministic <code>SKILL.md</code> router, catalog doctor, proof-contract evaluator, and gated Curator self-improvement engine in one 3.93 MB Rust binary.</strong></p>

<p>
  <img alt="Language" src="https://img.shields.io/badge/Rust-2021-orange?style=flat-square&logo=rust" />
  <img alt="Version" src="https://img.shields.io/badge/version-3.0.0-10b981?style=flat-square" />
  <img alt="Binary" src="https://img.shields.io/badge/release_binary-3.93_MB-22d3ee?style=flat-square" />
  <img alt="Tests" src="https://img.shields.io/badge/tests-179_passing-22c55e?style=flat-square" />
  <img alt="License" src="https://img.shields.io/badge/license-MIT-64748b?style=flat-square" />
</p>

<table>
  <tr>
    <td><a href="#what-it-does">What It Does</a></td>
    <td><a href="#architecture">Architecture</a></td>
    <td><a href="#quick-start">Quick Start</a></td>
    <td><a href="#cli">CLI</a></td>
    <td><a href="#hosts">Antigravity &amp; Hermes</a></td>
    <td><a href="#ecosystem">Ecosystem</a></td>
  </tr>
</table>

</div>

<br/>

<a id="what-it-does"></a>
## What It Does

Large `SKILL.md` libraries fail silently: the wrong skill fires, duplicate instructions drift apart, stub files sneak into disk, or an agent claims completion without running a check. **Skill Proof** replaces guesswork with a fast, offline Rust engine:

- **Deterministic Lexical Routing** — Matches queries against `SKILL.md` triggers with exact-name tiebreakers and negation checks (`0` routing LLM calls, no embedding model required).
- **Proof-Contract Gatekeeper** — Evaluates `proof_contract` requirements (including `command_contains` tool-result checks) and logs every routing reason in a hash-chained `audit.jsonl` (`prev_sha256`).
- **Catalog Doctor & Overlap Audit** — Detects missing files, stub corruption, drift, near-duplicate skills across roots, and security policy violations (backed by `security-allowlist.json`).
- **Gated Curator Self-Improve** — Collects usage signals, proposes targeted edits, gates application behind `doctor`, and supports rollback instead of letting agents silently rewrite instructions.
- **Usage & Pruning Evidence** — `audit stats` and `learn-report` surface selection rates and unused candidates without deleting anything automatically.
- **Intentional Trade-Offs (No Vector / Embedding)** — Pure lexical routing keeps the binary at `3.93 MB` with zero RAM/API overhead and repeatable results. Vector/embedding reranking, evolution tickets, golden eval, and the legacy Python oracle were intentionally removed in v3.0.0.

<a id="architecture"></a>
## Architecture

<p align="center">
  <img src="assets/architecture.svg" width="100%" alt="Skill Proof v3.0.0 architecture: skill roots, skill-proof-core, skill-proof-cli (CLI, hookd, agy-hook), and Antigravity/Hermes hosts" />
</p>

### Repository Layout

| Path | Role |
| :--- | :--- |
| `crates/skill-proof-core` | Catalog scanner, lexical router, proof-contract evaluator, security scanner, doctor, compliance/audit math, Curator candidates |
| `crates/skill-proof-cli` | Single `skill-proof` binary: offline CLI, `hookd` NDJSON stdio bridge, and native `agy-hook` lifecycle handler |
| `agy-plugin/` | Antigravity plugin bundle wired to native `agy-hook` |
| `__init__.py` & `skill_proof/__init__.py` | Thin Hermes plugin shim (spawns one `skill-proof hookd` child per session) |
| `plugin.yaml` | Hermes plugin manifest (hooks + config schema) |
| `docs/rust-port/PLAN.md` | Scope and module notes from the Rust rewrite |

<a id="quick-start"></a>
## Quick Start

```bash
git clone https://github.com/StxyuP/skill-proof.git
cd skill-proof
cargo build --release -p skill-proof-cli     # target/release/skill-proof(.exe)
cargo test --workspace                       # 179/179 passing
```

Requires a Rust toolchain. Both the Hermes shim and Antigravity plugin look for the built release binary first (`target/release/skill-proof(.exe)`), falling back to `target/debug/`.

<a id="cli"></a>
## CLI

```text
skill-proof roots                    # Detected skill roots
skill-proof scan [--json]            # Catalog summary and diagnostics
skill-proof read <name>              # Parsed frontmatter and body for one skill
skill-proof select <query>           # Deterministic routing decision + candidates
skill-proof doctor [--json]          # Vault, stub, drift, contract, and security checks
skill-proof overlap [--json]         # Near-duplicate skills across roots
skill-proof audit stats [--json]     # Selection rate, dead-skill candidates, usage evidence
skill-proof learn-report [--json]    # Learning and unused-candidate summary
skill-proof status                   # Version and catalog size
skill-proof hookd                    # NDJSON stdio bridge for Hermes
skill-proof agy-hook <event>         # Native Antigravity lifecycle hook handler
```

Pass `--root <path>` (repeatable) to override auto-detected skill roots.

<a id="hosts"></a>
## Antigravity &amp; Hermes

- **Antigravity (`agy-plugin/`):** Native Rust `agy-hook` lifecycle integration (routing hints + stop audit log with routing reason) and bundled `skill-proof` skill docs.
- **Hermes Agent (`__init__.py` + `plugin.yaml`):** Wires `pre_llm_call`, `pre_tool_call`, `post_tool_call`, `transform_llm_output`, `post_llm_call`, `on_skill_lifecycle`, and `on_session_end`, plus `/skill-proof` (`status`, `explain`, `why <name>`, `proof`, `stats`, `calibrate`, `audit-verify`, `overlap`, `trace`, `refresh`, `health`, `reset`). Audit entries are written to `<hermes home>/plugin-data/skill-proof/audit.jsonl`, hash-chained via `prev_sha256`.

### Verified Footprint

- **Release binary:** `3.93 MB` (LTO, stripped, single native executable)
- **Tests:** `179/179` passing via `cargo test --workspace` across 12 test suites

<a id="ecosystem"></a>
## Ecosystem

Part of the zero-daemon local-first agent trinity:

| Tool | Hub | Role |
| :--- | :--- | :--- |
| **[Skill Proof](https://github.com/StxyuP/skill-proof)** | `~/.agents/skills` | Deterministic Rust `SKILL.md` router, doctor, proof gate, and Curator loop (`v3.0.0`) |
| **[MemCore](https://github.com/StxyuP/memcore)** | `~/.memcore` | Plain Markdown + Git Personal Brain, disposable FTS5 trigram index, 2-way Obsidian wikilinks, 3-tool MCP (`v4.3.1`) |
| **[trimtok](https://github.com/StxyuP/trimtok)** | `~/.trimtok` | In-process context shield, write-safety guard, and lossless `#ref` vault (`v5.15.0`) |

## License

MIT — see `Cargo.toml` and [CHANGELOG.md](CHANGELOG.md).
