---
name: skill-proof
description: >-
  Use when routing skills, auditing ~/.agents/skills, running doctor/overlap,
  or managing Curator self-improve proposals and rollbacks.
license: MIT
metadata:
  version: "3.0.0"
---

# Skill Proof v3 — Antigravity Plugin

Native Rust skill router, catalog doctor, hash-chained audit trail, and gated Curator self-improvement loop (`skill-proof.exe` + `hookd`).

## Automatic Lifecycle Hooks

- **`SessionStart`**: Runs `doctor` + checks pending Curator candidates in `PLUGIN_DATA/candidates.json`; emits a short alert only when issues or pending proposals exist.
- **`PreInvocation` (`invocationNum == 0`)**: Runs lexical routing via `skill-proof hookd` (`begin_turn`), stores active turn state in `PLUGIN_DATA/sessions/`, and injects a 1-line hint only when a skill matches confidently.
- **`PostToolUse`**: Observes `SKILL.md` reads (`read_file`/`view_file`) and tool errors without rewriting or blocking tool calls.
- **`Stop`**: Finalizes the turn, feeds the structured receipt into `hookd` (`record_turn_signals` for Curator), and appends a derived-numbers hash-chained record (`prev_sha256`, no raw prompts or skill bodies) to `PLUGIN_DATA/audit.jsonl`.

## CLI Commands (Native Binary)

- `bin\skill-proof.exe roots` — list detected skill roots.
- `bin\skill-proof.exe scan [--json]` — catalog summary + diagnostics.
- `bin\skill-proof.exe read <name>` — parsed frontmatter + body.
- `bin\skill-proof.exe select "<query>" [--json]` — deterministic lexical route.
- `bin\skill-proof.exe doctor [--json]` — vault, drift, size budget, contract, description, and security checks.
- `bin\skill-proof.exe overlap [--json]` — near-duplicate skills across roots.
- `bin\skill-proof.exe status` — version and catalog count.

## Curator Self-Improve Controls

Use `python scripts/skill_proof_ctl.py <cmd>` (targets `PLUGIN_DATA/candidates.json` by default):

- `candidates [--all]` — list pending (or all) Curator proposals.
- `brief <id>` — build a grounded proposal brief from the live catalog.
- `apply <id> <draft_file>` — validate via doctor gate, snapshot, and apply one targeted patch (requires explicit user approval).
- `rollback <id>` — atomically restore the previous snapshot.
- `dismiss <id>` — close a candidate without modifying skills.
- `audit-stats` — summarize AGY `audit.jsonl` selection rate and errors.
- `doctor` — run doctor health check via `hookd`.

## Safety Invariants

- **Never `shutil.rmtree` a Windows junction:** unlink junctions with `os.rmdir` / `cmd /c rmdir` so target vault directories are never deleted.
- **Gated mutations only:** never run `apply` without explicit user approval and keep rollback ready.
- **Privacy:** `audit.jsonl` stores only derived metrics and hashes, never raw user prompts or skill bodies.
