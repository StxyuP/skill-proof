//! Candidate signal ledger for gated self-improvement (Phase 1).
//!
//! Records observed failure signals (`claim_contradiction`, `compliance_failed`,
//! `proof_failed`, `repeated_no_match`) into an append-safe JSONL ledger
//! (`candidates.jsonl`), tracks recurrence and notification cooldowns, and
//! surfaces at most one concise proposal hint per turn for human confirmation.
//! Never mutates any skill file autonomously.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    default_hermes_home, expanduser, normalize_identifier, scan_catalog, sha256_hex,
};
use crate::doctor::{
    run_doctor, DESCRIPTION_MAX_CHARS, REF_MD_HARD_LINES, REF_MD_WARN_LINES, SKILL_MD_MAX_LINES,
};
use crate::models::Catalog;
use crate::pycompat::{collapse_ws, py_splitlines, truncate_chars};

pub const CANDIDATE_SCHEMA: &str = "skill-proof.candidate.v1";
pub const DEFAULT_MIN_RECURRENCE: u32 = 2;
pub const DEFAULT_COOLDOWN_SECS: u64 = 3600;
const MAX_EVIDENCE_ITEMS: usize = 5;
const MIN_NO_MATCH_TOOLS: usize = 3;
const MAX_PROPOSAL_EXCERPT_CHARS: usize = 6000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateEntry {
    pub schema: String,
    pub id: String,
    /// `"edit"` (update existing skill) or `"create"` (propose new skill).
    pub action: String,
    /// Target skill name (for `"edit"`) or workflow slug (for `"create"`).
    pub skill: String,
    /// Signal kind: `claim_contradiction`, `compliance_failed`, `proof_failed`,
    /// `repeated_no_match`, or `static_gate`.
    pub kind: String,
    /// `"blocker"` (notifies immediately) or `"signal"` (requires recurrence).
    pub severity: String,
    pub summary: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub recurrence: u32,
    pub first_seen_ts: u64,
    pub last_seen_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_notified_ts: Option<u64>,
    /// `"pending"`, `"dismissed"`, or `"applied"`.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalInput {
    pub action: String,
    pub skill: String,
    pub kind: String,
    pub signature: String,
    pub severity: String,
    pub summary: String,
    pub evidence: String,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Default path: `<hermes home>/plugin-data/skill-proof/candidates.jsonl`.
pub fn default_candidates_path() -> PathBuf {
    if let Ok(env_path) = std::env::var("SKILL_PROOF_CANDIDATES_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return expanduser(Path::new(trimmed));
        }
    }
    default_hermes_home()
        .join("plugin-data")
        .join("skill-proof")
        .join("candidates.jsonl")
}

fn candidate_id(action: &str, skill: &str, kind: &str, signature: &str) -> String {
    let key = format!(
        "{}|{}|{}|{}",
        normalize_identifier(action),
        normalize_identifier(skill),
        normalize_identifier(kind),
        normalize_identifier(signature),
    );
    format!("c-{}", &sha256_hex(key.as_bytes())[..8])
}

pub fn read_candidates(path: &Path) -> Vec<CandidateEntry> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<CandidateEntry> = Vec::new();
    for line in py_splitlines(&text) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<CandidateEntry>(trimmed) {
            if entry.schema == CANDIDATE_SCHEMA && !entry.id.is_empty() {
                entries.push(entry);
            }
        }
    }
    entries
}

fn write_candidates(path: &Path, entries: &[CandidateEntry]) {
    let mut buf = String::new();
    for entry in entries {
        if let Ok(line) = serde_json::to_string(entry) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "candidates.jsonl".to_string()),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    if fs::write(&tmp_path, &buf).is_err() {
        return;
    }
    for attempt in 0..5 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                if attempt == 4 {
                    let _ = fs::write(path, &buf);
                    let _ = fs::remove_file(&tmp_path);
                    return;
                }
                std::thread::sleep(Duration::from_millis(20 * (1u64 << attempt)));
            }
            Err(_) => {
                let _ = fs::remove_file(&tmp_path);
                return;
            }
        }
    }
}

/// Record one observed signal into `candidates.jsonl`, deduplicating by deterministic ID.
pub fn record_signal(path: &Path, input: SignalInput, now_ts: u64) -> CandidateEntry {
    let mut entries = read_candidates(path);
    let id = candidate_id(&input.action, &input.skill, &input.kind, &input.signature);
    let clean_summary = truncate_chars(&collapse_ws(&input.summary), 180);
    let clean_evidence = truncate_chars(&collapse_ws(&input.evidence), 160);

    let updated = if let Some(existing) = entries.iter_mut().find(|e| e.id == id) {
        existing.recurrence = existing.recurrence.saturating_add(1);
        existing.last_seen_ts = now_ts;
        if input.severity == "blocker" {
            existing.severity = "blocker".to_string();
        }
        if !clean_summary.is_empty() {
            existing.summary = clean_summary;
        }
        if !clean_evidence.is_empty() && !existing.evidence.contains(&clean_evidence) {
            existing.evidence.push(clean_evidence);
            if existing.evidence.len() > MAX_EVIDENCE_ITEMS {
                let drop_count = existing.evidence.len() - MAX_EVIDENCE_ITEMS;
                existing.evidence.drain(0..drop_count);
            }
        }
        existing.clone()
    } else {
        let mut evidence = Vec::new();
        if !clean_evidence.is_empty() {
            evidence.push(clean_evidence);
        }
        let entry = CandidateEntry {
            schema: CANDIDATE_SCHEMA.to_string(),
            id,
            action: input.action,
            skill: input.skill,
            kind: input.kind,
            severity: if input.severity == "blocker" {
                "blocker".to_string()
            } else {
                "signal".to_string()
            },
            summary: clean_summary,
            evidence,
            recurrence: 1,
            first_seen_ts: now_ts,
            last_seen_ts: now_ts,
            last_notified_ts: None,
            status: "pending".to_string(),
        };
        entries.push(entry.clone());
        entry
    };

    write_candidates(path, &entries);
    updated
}

fn priority_key(entry: &CandidateEntry) -> (u8, std::cmp::Reverse<u32>, std::cmp::Reverse<u64>) {
    let sev_rank = if entry.severity == "blocker" { 0 } else { 1 };
    (
        sev_rank,
        std::cmp::Reverse(entry.recurrence),
        std::cmp::Reverse(entry.last_seen_ts),
    )
}

/// List pending (or all) candidates ordered by priority: blocker -> recurrence -> recency.
pub fn list_candidates(path: &Path, include_all: bool) -> Vec<CandidateEntry> {
    let mut entries = read_candidates(path);
    if !include_all {
        entries.retain(|e| e.status == "pending");
    }
    entries.sort_by_key(priority_key);
    entries
}

/// Pick at most one eligible pending candidate that passes recurrence and cooldown gates.
pub fn next_notification(
    path: &Path,
    min_recurrence: u32,
    cooldown_secs: u64,
    now_ts: u64,
    mark_notified: bool,
) -> Option<CandidateEntry> {
    let threshold = min_recurrence.max(1);
    let mut entries = read_candidates(path);
    let mut best_idx: Option<usize> = None;
    let mut best_key: Option<(u8, std::cmp::Reverse<u32>, std::cmp::Reverse<u64>)> = None;

    for (idx, entry) in entries.iter().enumerate() {
        if entry.status != "pending" {
            continue;
        }
        let meets_threshold = entry.severity == "blocker" || entry.recurrence >= threshold;
        if !meets_threshold {
            continue;
        }
        let cooled_down = match entry.last_notified_ts {
            None => true,
            Some(last) => now_ts.saturating_sub(last) >= cooldown_secs,
        };
        if !cooled_down {
            continue;
        }
        let key = priority_key(entry);
        if best_key.map(|bk| key < bk).unwrap_or(true) {
            best_key = Some(key);
            best_idx = Some(idx);
        }
    }

    let idx = best_idx?;
    if mark_notified {
        entries[idx].last_notified_ts = Some(now_ts);
        let chosen = entries[idx].clone();
        write_candidates(path, &entries);
        Some(chosen)
    } else {
        Some(entries[idx].clone())
    }
}

/// Mark a candidate `"dismissed"` by exact ID or unique prefix (case-insensitive).
pub fn dismiss_candidate(path: &Path, id_or_prefix: &str) -> Option<CandidateEntry> {
    let query = id_or_prefix.trim().trim_start_matches('#').to_lowercase();
    if query.is_empty() {
        return None;
    }
    let mut entries = read_candidates(path);
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            let lid = e.id.to_lowercase();
            lid == query || lid.starts_with(&query)
        })
        .map(|(i, _)| i)
        .collect();
    if matches.len() != 1 {
        return None;
    }
    let idx = matches[0];
    entries[idx].status = "dismissed".to_string();
    let updated = entries[idx].clone();
    write_candidates(path, &entries);
    Some(updated)
}

/// Extract deterministic improvement/creation signals from a turn receipt + claim check.
pub fn extract_signals_from_receipt(
    receipt: &Map<String, Value>,
    claim: Option<&Map<String, Value>>,
) -> Vec<SignalInput> {
    let mut out: Vec<SignalInput> = Vec::new();
    let turn_id = receipt
        .get("turn_id")
        .and_then(|v| v.as_str())
        .unwrap_or("turn")
        .to_string();
    let selected_name = receipt
        .get("selected")
        .and_then(|v| v.as_object())
        .and_then(|o| o.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // 1. BLOCKER: claim contradiction on a selected skill
    if let Some(c) = claim {
        if c.get("contradicted").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(ref skill) = selected_name {
                let reason = c
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("claim_contradiction");
                out.push(SignalInput {
                    action: "edit".to_string(),
                    skill: skill.clone(),
                    kind: "claim_contradiction".to_string(),
                    signature: reason.to_string(),
                    severity: "blocker".to_string(),
                    summary: format!("claim contradiction ({reason})"),
                    evidence: format!("{turn_id}: {reason}"),
                });
                return out;
            }
        }
    }

    // 2. Compliance failure on a selected skill
    if receipt.get("compliance").and_then(|v| v.as_str()) == Some("failed") {
        if let Some(ref skill) = selected_name {
            let reasons: Vec<String> = receipt
                .get("compliance_reasons")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let sig = if reasons.is_empty() {
                "compliance_failed".to_string()
            } else {
                reasons.join(",")
            };
            out.push(SignalInput {
                action: "edit".to_string(),
                skill: skill.clone(),
                kind: "compliance_failed".to_string(),
                signature: sig.clone(),
                severity: "signal".to_string(),
                summary: format!("compliance failed ({sig})"),
                evidence: format!("{turn_id}: {sig}"),
            });
        }
    }

    // 3. Proof contract failure on a selected skill
    if let Some(proof) = receipt.get("proof").and_then(|v| v.as_object()) {
        if proof.get("verdict").and_then(|v| v.as_str()) == Some("fail") {
            if let Some(ref skill) = selected_name {
                let failed_ids: Vec<String> = proof
                    .get("requirements")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                let obj = item.as_object()?;
                                if obj.get("status")?.as_str()? == "fail" {
                                    obj.get("id")?.as_str().map(|s| s.to_string())
                                } else {
                                    None
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let sig = if failed_ids.is_empty() {
                    "proof_failed".to_string()
                } else {
                    failed_ids.join(",")
                };
                out.push(SignalInput {
                    action: "edit".to_string(),
                    skill: skill.clone(),
                    kind: "proof_failed".to_string(),
                    signature: sig.clone(),
                    severity: "signal".to_string(),
                    summary: format!("proof contract failed ({sig})"),
                    evidence: format!("{turn_id}: {sig}"),
                });
            }
        }
    }

    // 4. Repeated non-trivial multi-tool workflow with no matching skill -> candidate to create
    let status = receipt
        .get("decision")
        .and_then(|v| v.as_object())
        .and_then(|o| o.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if selected_name.is_none() && status == "no_match" {
        let observed_tools: Vec<String> = receipt
            .get("evidence")
            .and_then(|v| v.as_object())
            .and_then(|e| e.get("observed_tools"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| normalize_identifier(s)))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if observed_tools.len() >= MIN_NO_MATCH_TOOLS {
            let mut unique: Vec<String> = Vec::new();
            for tool in &observed_tools {
                if !unique.contains(tool) {
                    unique.push(tool.clone());
                }
            }
            unique.sort();
            let pattern = unique.join("+");
            out.push(SignalInput {
                action: "create".to_string(),
                skill: format!("workflow:{pattern}"),
                kind: "repeated_no_match".to_string(),
                signature: pattern.clone(),
                severity: "signal".to_string(),
                summary: format!("no skill matched multi-tool workflow ({pattern})"),
                evidence: format!("{turn_id}: tools=[{}]", observed_tools.join(",")),
            });
        }
    }

    out
}

/// Format a concise one-line MemCore-style chat footer hint for a pending proposal.
pub fn format_footer_hint(entry: &CandidateEntry) -> String {
    if entry.action == "create" {
        format!(
            "[Skill Proof 💡: เสนอสร้างสกิลใหม่ ({}, ซ้ำ {}x) — พิมพ์ /skill-proof propose {} หรือ /skill-proof dismiss {}]",
            entry.summary, entry.recurrence, entry.id, entry.id
        )
    } else {
        format!(
            "[Skill Proof 💡: เสนอปรับสกิล {} ({}, ซ้ำ {}x) — พิมพ์ /skill-proof propose {} หรือ /skill-proof dismiss {}]",
            entry.skill, entry.summary, entry.recurrence, entry.id, entry.id
        )
    }
}

/// Structured proposal package passed to the active chat model on `/skill-proof propose <id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalBrief {
    pub candidate: CandidateEntry,
    pub target_path: Option<String>,
    pub current_lines: Option<usize>,
    pub current_excerpt: Option<String>,
    pub prompt_context: String,
}

/// Look up a single candidate by exact ID or unique prefix (matching any status).
pub fn get_candidate(path: &Path, id_prefix: &str) -> Option<CandidateEntry> {
    let needle = id_prefix.trim();
    if needle.is_empty() {
        return None;
    }
    let entries = read_candidates(path);
    if let Some(exact) = entries.iter().find(|e| e.id == needle) {
        return Some(exact.clone());
    }
    let matches: Vec<&CandidateEntry> = entries
        .iter()
        .filter(|e| e.id.starts_with(needle))
        .collect();
    if matches.len() == 1 {
        Some(matches[0].clone())
    } else {
        None
    }
}

/// Derive a clean lowercase kebab-case skill slug from a candidate skill label.
pub fn suggest_slug(skill_label: &str) -> String {
    let stripped = skill_label
        .trim()
        .strip_prefix("workflow:")
        .unwrap_or(skill_label.trim());
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "new-skill".to_string()
    } else {
        truncate_chars(&trimmed, 48)
    }
}

/// Build a self-contained proposal brief (evidence + current SKILL.md + skill-craft gates)
/// so the active chat model can draft a 3-line summary and unified diff for human confirmation.
/// Never writes or modifies any skill file on disk.
pub fn build_proposal_brief(
    path: &Path,
    id_prefix: &str,
    catalog: &Catalog,
    vault_root: &Path,
) -> Option<ProposalBrief> {
    let candidate = get_candidate(path, id_prefix)?;
    let is_create = candidate.action == "create";

    let (target_path, current_lines, current_excerpt) = if is_create {
        let slug = suggest_slug(&candidate.skill);
        let dest = vault_root.join(&slug).join("SKILL.md");
        (Some(dest.to_string_lossy().to_string()), None, None)
    } else {
        let norm_target = normalize_identifier(&candidate.skill);
        let record = catalog.skills.iter().find(|rec| {
            rec.name == candidate.skill
                || rec.normalized_name == norm_target
                || normalize_identifier(&rec.name) == norm_target
        });
        if let Some(rec) = record {
            let content = fs::read_to_string(&rec.source_path).ok();
            let lines = content.as_ref().map(|text| py_splitlines(text).len());
            let excerpt = content
                .as_ref()
                .map(|text| truncate_chars(text, MAX_PROPOSAL_EXCERPT_CHARS));
            (
                Some(rec.source_path.to_string_lossy().to_string()),
                lines,
                excerpt,
            )
        } else {
            (None, None, None)
        }
    };

    let evidence_lines = if candidate.evidence.is_empty() {
        "  - (none recorded)".to_string()
    } else {
        candidate
            .evidence
            .iter()
            .map(|e| format!("  - {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let target_display = target_path.as_deref().unwrap_or("(unresolved target path)");
    let task_directive = if is_create {
        format!(
            "Task: Draft a new skill at `{target_display}` covering this repeated workflow.\n\
             Output format:\n\
             1) A 3-line summary (Problem, Proposed new skill, Expected impact).\n\
             2) A complete proposed `SKILL.md` draft in a fenced block.\n\
             3) Ask the user to confirm before applying."
        )
    } else {
        format!(
            "Task: Propose a minimal, targeted edit to `{}` (`{target_display}`).\n\
             Output format:\n\
             1) A 3-line summary (Problem, Proposed change, Expected impact).\n\
             2) A unified diff (`---`/`+++`/`@@`) showing the exact changes.\n\
             3) Ask the user to confirm before applying.",
            candidate.skill
        )
    };

    let current_section = match (&current_excerpt, current_lines) {
        (Some(excerpt), Some(lines)) => format!(
            "\nCurrent SKILL.md ({lines} lines):\n```markdown\n{excerpt}\n```\n"
        ),
        _ => String::new(),
    };

    let prompt_context = format!(
        "[Skill Proof Proposal Brief — id: {id}]\n\
         GUARDRAIL: Do NOT write or modify any file on disk yet. Present the proposal for explicit human confirmation first.\n\n\
         Candidate: action={action}, skill={skill}, kind={kind}, severity={severity}, recurrence={recurrence}x, status={status}\n\
         Summary: {summary}\n\
         Target: {target_display}\n\
         Evidence:\n{evidence_lines}\n\
         {current_section}\n\
         Mandatory skill-craft quality gates:\n\
         - Frontmatter `description` must be a crisp trigger-focused summary within {desc_max} chars (or set `disable-model-invocation: true` for manual-only skills).\n\
         - Keep `SKILL.md` <= {skill_max} lines; move heavy reference details into `references/*.md` (warn at {ref_warn} lines, hard cap {ref_hard} lines) with zero dead pointers.\n\
         - Keep instructions portable across agents (no host-specific paths or hardcoded personal secrets).\n\n\
         {task_directive}",
        id = candidate.id,
        action = candidate.action,
        skill = candidate.skill,
        kind = candidate.kind,
        severity = candidate.severity,
        recurrence = candidate.recurrence,
        status = candidate.status,
        summary = candidate.summary,
        desc_max = DESCRIPTION_MAX_CHARS,
        skill_max = SKILL_MD_MAX_LINES,
        ref_warn = REF_MD_WARN_LINES,
        ref_hard = REF_MD_HARD_LINES,
    );

    Some(ProposalBrief {
        candidate,
        target_path,
        current_lines,
        current_excerpt,
        prompt_context,
    })
}

/// Backup snapshot written before applying a proposal so `/skill-proof rollback <id>` is single-command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackSnapshot {
    pub candidate_id: String,
    pub action: String,
    pub skill: String,
    pub target_path: String,
    pub existed: bool,
    pub previous_content: Option<String>,
    pub applied_sha256: String,
    pub applied_ts: u64,
}

/// Result of `/skill-proof apply <id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyResult {
    pub ok: bool,
    pub candidate_id: String,
    pub action: String,
    pub skill: String,
    pub target_path: Option<String>,
    pub backup_path: Option<String>,
    pub applied_sha256: Option<String>,
    #[serde(default)]
    pub gate_failures: Vec<String>,
    #[serde(default)]
    pub gate_warnings: Vec<String>,
    pub error: Option<String>,
}

/// Result of `/skill-proof rollback <id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackResult {
    pub ok: bool,
    pub candidate_id: String,
    pub action: String,
    pub skill: String,
    pub target_path: Option<String>,
    pub restored: String,
    pub error: Option<String>,
}

fn backups_dir(candidates_path: &Path) -> PathBuf {
    candidates_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("backups")
}

fn update_candidate_status(path: &Path, candidate_id: &str, new_status: &str) {
    let mut entries = read_candidates(path);
    let mut changed = false;
    for entry in &mut entries {
        if entry.id == candidate_id {
            entry.status = new_status.to_string();
            changed = true;
        }
    }
    if changed {
        let _ = write_candidates(path, &entries);
    }
}

fn extract_fenced_blocks(text: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut lang = String::new();
    let mut buf: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if !in_block {
            if let Some(rest) = trimmed.strip_prefix("```") {
                in_block = true;
                lang = rest.trim().to_ascii_lowercase();
                buf.clear();
            }
        } else if trimmed.starts_with("```") {
            blocks.push((lang.clone(), buf.join("\n")));
            in_block = false;
            lang.clear();
            buf.clear();
        } else {
            buf.push(raw_line.trim_end_matches('\r').to_string());
        }
    }
    blocks
}

fn parse_hunk_old_start(header: &str) -> Option<usize> {
    // Format: @@ -<start>[,<count>] +<start>[,<count>] @@
    let rest = header.strip_prefix("@@ -")?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse::<usize>().ok()
}

/// Apply a standard unified diff cleanly against `original`. Fails without mutating if any hunk mismatches.
pub fn apply_unified_diff(original: &str, diff_text: &str) -> Result<String, String> {
    let orig_lines: Vec<String> = original
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    let diff_lines: Vec<&str> = diff_text.lines().map(|l| l.trim_end_matches('\r')).collect();

    let mut out: Vec<String> = Vec::new();
    let mut orig_idx: usize = 0;
    let mut i: usize = 0;
    let mut saw_hunk = false;

    while i < diff_lines.len() {
        let line = diff_lines[i];
        if !line.starts_with("@@ ") {
            i += 1;
            continue;
        }
        saw_hunk = true;
        let old_start = parse_hunk_old_start(line)
            .ok_or_else(|| format!("malformed unified diff hunk header: {line}"))?;
        let target_idx = old_start.saturating_sub(1);
        if target_idx < orig_idx || target_idx > orig_lines.len() {
            return Err(format!(
                "diff hunk start line {old_start} out of range (cursor at {}, file has {} lines)",
                orig_idx + 1,
                orig_lines.len()
            ));
        }
        while orig_idx < target_idx {
            out.push(orig_lines[orig_idx].clone());
            orig_idx += 1;
        }
        i += 1;
        while i < diff_lines.len() {
            let hline = diff_lines[i];
            if hline.starts_with("@@ ")
                || hline.starts_with("--- ")
                || hline.starts_with("+++ ")
                || hline.starts_with("diff --git ")
            {
                break;
            }
            if hline.starts_with("\\ No newline") {
                i += 1;
                continue;
            }
            if let Some(rest) = hline.strip_prefix(' ') {
                if orig_idx >= orig_lines.len() || orig_lines[orig_idx] != rest {
                    return Err(format!(
                        "diff context mismatch at line {}: expected {:?}",
                        orig_idx + 1,
                        rest
                    ));
                }
                out.push(orig_lines[orig_idx].clone());
                orig_idx += 1;
            } else if let Some(rest) = hline.strip_prefix('-') {
                if orig_idx >= orig_lines.len() || orig_lines[orig_idx] != rest {
                    return Err(format!(
                        "diff removal mismatch at line {}: expected {:?}",
                        orig_idx + 1,
                        rest
                    ));
                }
                orig_idx += 1;
            } else if let Some(rest) = hline.strip_prefix('+') {
                out.push(rest.to_string());
            } else if hline.is_empty() && orig_idx < orig_lines.len() && orig_lines[orig_idx].is_empty() {
                out.push(String::new());
                orig_idx += 1;
            } else {
                break;
            }
            i += 1;
        }
    }

    if !saw_hunk {
        return Err("no unified diff hunks (@@ ... @@) found".to_string());
    }
    while orig_idx < orig_lines.len() {
        out.push(orig_lines[orig_idx].clone());
        orig_idx += 1;
    }
    let mut joined = out.join("\n");
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    Ok(joined)
}

fn looks_like_skill_md(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("---\n") || trimmed.starts_with("---\r\n")
}

/// Extract proposed `SKILL.md` text from either a raw `SKILL.md`, a fenced markdown block,
/// or a unified diff applied to `current_content`.
pub fn extract_proposed_skill_md(
    current_content: Option<&str>,
    draft_text: &str,
) -> Result<String, String> {
    let blocks = extract_fenced_blocks(draft_text);

    // 1. Prefer an explicit diff block when editing an existing skill
    if let Some(orig) = current_content {
        for (lang, body) in &blocks {
            if (lang == "diff" || lang == "patch" || body.contains("@@ -")) && body.contains("@@ -") {
                return apply_unified_diff(orig, body);
            }
        }
    }

    // 2. Otherwise check for a fenced block containing SKILL.md YAML frontmatter
    for (_, body) in &blocks {
        if looks_like_skill_md(body) {
            let mut out = body.trim_start().to_string();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            return Ok(out);
        }
    }

    // 3. Raw unified diff without code fences
    if let Some(orig) = current_content {
        if draft_text.contains("@@ -") {
            return apply_unified_diff(orig, draft_text);
        }
    }

    // 4. Raw SKILL.md text directly (e.g. from --file)
    if looks_like_skill_md(draft_text) {
        let mut out = draft_text.trim_start().to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        return Ok(out);
    }

    Err("could not extract a unified diff or SKILL.md frontmatter block from draft".to_string())
}

fn copy_dir_files(src: &Path, dst: &Path) {
    if !src.is_dir() {
        return;
    }
    if fs::create_dir_all(dst).is_err() {
        return;
    }
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let p = entry.path();
            let dest = dst.join(entry.file_name());
            if p.is_file() {
                let _ = fs::copy(&p, &dest);
            } else if p.is_dir() {
                copy_dir_files(&p, &dest);
            }
        }
    }
}

/// Run `skill-proof doctor` static gates against a staged copy of the proposed `SKILL.md`.
/// Returns `(gate_failures, gate_warnings)`.
pub fn validate_skill_md_gates(
    skill_dir_name: &str,
    proposed_content: &str,
    existing_skill_dir: Option<&Path>,
) -> (Vec<String>, Vec<String>) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging_root = std::env::temp_dir().join(format!(
        "skill-proof-gate-{}-{}",
        std::process::id(),
        stamp
    ));
    let staged_skill_dir = staging_root.join(skill_dir_name);
    if let Err(err) = fs::create_dir_all(&staged_skill_dir) {
        return (vec![format!("staging_error: {err}")], Vec::new());
    }
    if let Some(orig_dir) = existing_skill_dir {
        let orig_refs = orig_dir.join("references");
        if orig_refs.is_dir() {
            copy_dir_files(&orig_refs, &staged_skill_dir.join("references"));
        }
    }
    if let Err(err) = fs::write(staged_skill_dir.join("SKILL.md"), proposed_content) {
        let _ = fs::remove_dir_all(&staging_root);
        return (vec![format!("staging_write_error: {err}")], Vec::new());
    }

    let mut roots = BTreeMap::new();
    roots.insert("staging".to_string(), staging_root.clone());
    let cat = scan_catalog(&roots);
    let mut failures: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if cat.skills.is_empty() {
        let diag_detail = cat
            .diagnostics
            .iter()
            .map(|d| format!("{}: {}", d.code, d.detail))
            .collect::<Vec<_>>()
            .join("; ");
        failures.push(if diag_detail.is_empty() {
            "frontmatter: SKILL.md did not parse as a valid skill".to_string()
        } else {
            format!("frontmatter: {diag_detail}")
        });
    }

    let report = run_doctor(Some(&roots), None, Some(&staging_root));
    const STRICT_GATES: &[&str] = &[
        "stub_corruption",
        "contract_parse",
        "description_quality",
        "skill_size_budget",
        "security_scan",
    ];
    for check in &report.checks {
        if STRICT_GATES.contains(&check.id.as_str()) {
            if check.status != "ok" {
                failures.push(format!("{}: {}", check.id, check.detail));
            }
        } else if check.id == "reference_pointers" {
            if check.status == "fail" {
                failures.push(format!("{}: {}", check.id, check.detail));
            } else if check.status == "warn" {
                warnings.push(format!("{}: {}", check.id, check.detail));
            }
        }
    }

    let _ = fs::remove_dir_all(&staging_root);
    (failures, warnings)
}

/// Validate a proposed skill edit/create against `doctor` static gates, snapshot the prior file,
/// and write to the target path (e.g. `~/.agents/skills/<slug>/SKILL.md`).
pub fn apply_proposal(
    candidates_path: &Path,
    id_prefix: &str,
    proposed_input: &str,
    catalog: &Catalog,
    vault_root: &Path,
    now_ts: u64,
) -> ApplyResult {
    let Some(candidate) = get_candidate(candidates_path, id_prefix) else {
        return ApplyResult {
            ok: false,
            candidate_id: id_prefix.to_string(),
            action: String::new(),
            skill: String::new(),
            target_path: None,
            backup_path: None,
            applied_sha256: None,
            gate_failures: Vec::new(),
            gate_warnings: Vec::new(),
            error: Some(format!("no unique candidate matched '{id_prefix}'")),
        };
    };

    let is_create = candidate.action == "create";
    let target_buf: PathBuf = if is_create {
        let slug = suggest_slug(&candidate.skill);
        vault_root.join(&slug).join("SKILL.md")
    } else {
        let norm_target = normalize_identifier(&candidate.skill);
        match catalog.skills.iter().find(|rec| {
            rec.name == candidate.skill
                || rec.normalized_name == norm_target
                || normalize_identifier(&rec.name) == norm_target
        }) {
            Some(rec) => rec.source_path.clone(),
            None => {
                return ApplyResult {
                    ok: false,
                    candidate_id: candidate.id,
                    action: candidate.action,
                    skill: candidate.skill.clone(),
                    target_path: None,
                    backup_path: None,
                    applied_sha256: None,
                    gate_failures: Vec::new(),
                    gate_warnings: Vec::new(),
                    error: Some(format!(
                        "target skill '{}' not found in catalog",
                        candidate.skill
                    )),
                };
            }
        }
    };

    let existed = target_buf.is_file();
    let previous_content = if existed {
        fs::read_to_string(&target_buf).ok()
    } else {
        None
    };

    let proposed_md = match extract_proposed_skill_md(previous_content.as_deref(), proposed_input) {
        Ok(text) => text,
        Err(err) => {
            return ApplyResult {
                ok: false,
                candidate_id: candidate.id,
                action: candidate.action,
                skill: candidate.skill,
                target_path: Some(target_buf.to_string_lossy().to_string()),
                backup_path: None,
                applied_sha256: None,
                gate_failures: Vec::new(),
                gate_warnings: Vec::new(),
                error: Some(err),
            };
        }
    };

    let skill_dir_name = target_buf
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("proposed-skill");
    let existing_dir = if existed { target_buf.parent() } else { None };
    let (gate_failures, gate_warnings) =
        validate_skill_md_gates(skill_dir_name, &proposed_md, existing_dir);

    if !gate_failures.is_empty() {
        return ApplyResult {
            ok: false,
            candidate_id: candidate.id,
            action: candidate.action,
            skill: candidate.skill,
            target_path: Some(target_buf.to_string_lossy().to_string()),
            backup_path: None,
            applied_sha256: None,
            gate_failures,
            gate_warnings,
            error: Some("blocked by skill-craft doctor static gates; no files were modified".to_string()),
        };
    }

    // Write rollback snapshot before mutating target
    let applied_sha = sha256_hex(proposed_md.as_bytes());
    let backup_dir = backups_dir(candidates_path);
    if let Err(err) = fs::create_dir_all(&backup_dir) {
        return ApplyResult {
            ok: false,
            candidate_id: candidate.id,
            action: candidate.action,
            skill: candidate.skill,
            target_path: Some(target_buf.to_string_lossy().to_string()),
            backup_path: None,
            applied_sha256: None,
            gate_failures: Vec::new(),
            gate_warnings,
            error: Some(format!("could not create backups dir: {err}")),
        };
    }
    let backup_file = backup_dir.join(format!("{}.json", candidate.id));
    let snapshot = RollbackSnapshot {
        candidate_id: candidate.id.clone(),
        action: candidate.action.clone(),
        skill: candidate.skill.clone(),
        target_path: target_buf.to_string_lossy().to_string(),
        existed,
        previous_content,
        applied_sha256: applied_sha.clone(),
        applied_ts: now_ts,
    };
    match serde_json::to_string_pretty(&snapshot) {
        Ok(json_str) => {
            if let Err(err) = fs::write(&backup_file, json_str) {
                return ApplyResult {
                    ok: false,
                    candidate_id: candidate.id,
                    action: candidate.action,
                    skill: candidate.skill,
                    target_path: Some(target_buf.to_string_lossy().to_string()),
                    backup_path: None,
                    applied_sha256: None,
                    gate_failures: Vec::new(),
                    gate_warnings,
                    error: Some(format!("could not write rollback snapshot: {err}")),
                };
            }
        }
        Err(err) => {
            return ApplyResult {
                ok: false,
                candidate_id: candidate.id,
                action: candidate.action,
                skill: candidate.skill,
                target_path: Some(target_buf.to_string_lossy().to_string()),
                backup_path: None,
                applied_sha256: None,
                gate_failures: Vec::new(),
                gate_warnings,
                error: Some(format!("could not serialize rollback snapshot: {err}")),
            };
        }
    }

    if let Some(parent) = target_buf.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            return ApplyResult {
                ok: false,
                candidate_id: candidate.id,
                action: candidate.action,
                skill: candidate.skill,
                target_path: Some(target_buf.to_string_lossy().to_string()),
                backup_path: Some(backup_file.to_string_lossy().to_string()),
                applied_sha256: None,
                gate_failures: Vec::new(),
                gate_warnings,
                error: Some(format!("could not create skill directory: {err}")),
            };
        }
    }
    if let Err(err) = fs::write(&target_buf, &proposed_md) {
        return ApplyResult {
            ok: false,
            candidate_id: candidate.id,
            action: candidate.action,
            skill: candidate.skill,
            target_path: Some(target_buf.to_string_lossy().to_string()),
            backup_path: Some(backup_file.to_string_lossy().to_string()),
            applied_sha256: None,
            gate_failures: Vec::new(),
            gate_warnings,
            error: Some(format!("could not write SKILL.md: {err}")),
        };
    }

    update_candidate_status(candidates_path, &candidate.id, "applied");

    ApplyResult {
        ok: true,
        candidate_id: candidate.id,
        action: candidate.action,
        skill: candidate.skill,
        target_path: Some(target_buf.to_string_lossy().to_string()),
        backup_path: Some(backup_file.to_string_lossy().to_string()),
        applied_sha256: Some(applied_sha),
        gate_failures: Vec::new(),
        gate_warnings,
        error: None,
    }
}

/// Restore a previously applied skill edit or remove a newly created skill from its snapshot.
pub fn rollback_proposal(candidates_path: &Path, id_prefix: &str) -> RollbackResult {
    let resolved_id = get_candidate(candidates_path, id_prefix)
        .map(|c| c.id)
        .unwrap_or_else(|| id_prefix.trim().to_string());
    let backup_dir = backups_dir(candidates_path);
    let mut backup_file = backup_dir.join(format!("{resolved_id}.json"));
    if !backup_file.is_file() && backup_dir.is_dir() {
        let needle = id_prefix.trim();
        let matches: Vec<PathBuf> = fs::read_dir(&backup_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.starts_with(needle))
                    .unwrap_or(false)
            })
            .collect();
        if matches.len() == 1 {
            backup_file = matches[0].clone();
        }
    }
    let Ok(raw) = fs::read_to_string(&backup_file) else {
        return RollbackResult {
            ok: false,
            candidate_id: resolved_id,
            action: String::new(),
            skill: String::new(),
            target_path: None,
            restored: "none".to_string(),
            error: Some(format!("no rollback snapshot found for '{id_prefix}'")),
        };
    };
    let Ok(snapshot) = serde_json::from_str::<RollbackSnapshot>(&raw) else {
        return RollbackResult {
            ok: false,
            candidate_id: resolved_id,
            action: String::new(),
            skill: String::new(),
            target_path: None,
            restored: "none".to_string(),
            error: Some("rollback snapshot JSON is corrupt".to_string()),
        };
    };

    let target = PathBuf::from(&snapshot.target_path);
    let restored = if snapshot.existed {
        let prev = snapshot.previous_content.unwrap_or_default();
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(err) = fs::write(&target, prev) {
            return RollbackResult {
                ok: false,
                candidate_id: snapshot.candidate_id,
                action: snapshot.action,
                skill: snapshot.skill,
                target_path: Some(snapshot.target_path),
                restored: "none".to_string(),
                error: Some(format!("could not restore previous SKILL.md: {err}")),
            };
        }
        "restored_previous".to_string()
    } else {
        if target.is_file() {
            if let Err(err) = fs::remove_file(&target) {
                return RollbackResult {
                    ok: false,
                    candidate_id: snapshot.candidate_id,
                    action: snapshot.action,
                    skill: snapshot.skill,
                    target_path: Some(snapshot.target_path),
                    restored: "none".to_string(),
                    error: Some(format!("could not remove created SKILL.md: {err}")),
                };
            }
        }
        if let Some(parent) = target.parent() {
            let _ = fs::remove_dir(parent);
        }
        "removed_created".to_string()
    };

    update_candidate_status(candidates_path, &snapshot.candidate_id, "rolled_back");

    RollbackResult {
        ok: true,
        candidate_id: snapshot.candidate_id,
        action: snapshot.action,
        skill: snapshot.skill,
        target_path: Some(snapshot.target_path),
        restored,
        error: None,
    }
}
