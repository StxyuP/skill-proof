---
name: skill-proof
description: >-
  Skill Proof deterministic SKILL.md router, vault reconcile, doctor diagnostics, and overlap audit.
  Use when routing skills, checking cross-root drift, or managing `~/.agents/skills`.
license: MIT
metadata:
  version: "2.1.0"
proof_contract:
  {
    "schema_version": "skill-proof.contract.v1",
    "skill": "skill-proof",
    "requirements": [
      {
        "id": "DOCTOR_CLEAN",
        "description": "Vault restructure closes with skill-proof doctor exit 0",
        "verifier": "tool_result",
        "tool": "terminal",
        "expected": {
          "exit_code": 0,
          "command_contains": "skill-proof doctor"
        },
        "must_pass": true
      }
    ]
  }
---

# Skill Proof — Deterministic Skill Router & Global Vault Hub

Use `skill_select` (optional `include_content: true`), `skill_search`, `skill_read`, `skill_scan`, `skill_doctor`, `skill_vault_status`, `skill_overlap`, and `skill_roots` to route and audit skills across the Global Skill Vault (`~/.agents/skills`).

For governed offline self-improvement (replacing external auto-mutators), use `skill_evolve_queue` (inspect misses, hygiene defects, execution failures, and MemCore lessons), `skill_apply_patch` (single-writer validation gate + optional golden eval regression auto-rollback + ledger + snapshot), `skill_eval_suite`, `skill_evolve_digest`, `skill_ledger`, and `skill_rollback` (junction-safe atomic undo) — or CLI `skill-proof evolve queue|patch|eval|digest|ledger|rollback`.

**Surface note:** Those are the **MCP server** tools (Antigravity, Claude Code, Codex, OpenCode). Inside **Hermes**, `skill-proof` runs as a native plugin — follow the injected routing hint and call `skill_view` rather than `skill_select`.

## Reference Routing

| Task | Read First |
| :--- | :--- |
| Windows/Hermes NTFS junction drift & recovery gotchas | `references/junction-drift-gotchas.md` |

## Shared Invariants

- **Never `shutil.rmtree` a Windows junction:** Unlink junctions with `os.rmdir` / `cmd /c rmdir` so target vault directories are never deleted.
- **Dry-run before reconcile or prune:** Always run `skill-proof vault reconcile --dry-run` before writing; never run non-dry `prune` when audit telemetry is missing or unreadable.
- **Gated self-improvement:** queue one-off findings via `skill_evolve_queue`; call `skill_apply_patch` only when a failure recurs (`>= 2` tasks) or is a `BLOCKER`, with explicit user approval, at most one targeted patch per skill per cycle, and `skill_eval_suite` / `skill_rollback` ready.

## Verification

- Close every vault restructure by running `skill_doctor` and confirming 0 broken links, 0 stub-corrupted `SKILL.md` files, and clean drift status.
