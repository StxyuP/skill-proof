//! Standalone health diagnostics (`doctor --json`).
//!
//! Port of the kept checks in `skill_proof/doctor.py` (lean v3 scope, see
//! `docs/rust-port/PLAN.md`):
//!
//! - `vault_integrity` (read-only inspection, re-implemented here; `vault.py`
//!   is not ported)
//! - `stub_corruption`
//! - `cross_root_drift`
//! - `contract_parse`
//! - `description_quality`
//! - `security_scan`
//! - `audit_chain`
//! - `hermes_integration`
//!
//! Cut: `vector_index` (depends on the cut `_vector.py` embedding index) and
//! all vault reconcile/lock/patch mutations. Check ids, statuses, detail
//! strings, ordering and the top-level JSON shape mirror the Python oracle.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    canonical_vault_root, default_hermes_home, detect_agent_roots, expanduser, find_stub_markers,
    home_dir, is_reparse_point, scan_catalog, sha256_hex,
};
use crate::compliance::read_audit_records;
use crate::pycompat::{casefold, py_splitlines};
use crate::security::{apply_allowlist, load_allowlist, scan_skill_text};

/// Package version sourced from Cargo workspace metadata.
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Skill-craft static budget thresholds.
pub const DESCRIPTION_MAX_CHARS: usize = 60;
pub const SKILL_MD_MAX_LINES: usize = 200;
pub const REF_MD_WARN_LINES: usize = 260;
pub const REF_MD_HARD_LINES: usize = 400;

static REF_POINTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"references/([A-Za-z0-9._-]+\.md)").expect("ref pointer regex must compile")
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub status: String,
    pub detail: String,
    pub fix_hint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorMetrics {
    pub vault_skills_count: usize,
    pub catalog_skills_count: usize,
    pub roots_count: usize,
    pub drifted_count: usize,
    pub shadowed_count: usize,
    pub stub_corrupted_count: usize,
    pub broken_links_count: usize,
    pub audit_turns: usize,
    pub corrupt_audit_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub tool: String,
    pub version: String,
    pub status: String,
    pub checks: Vec<DoctorCheck>,
    pub metrics: DoctorMetrics,
}

fn make_check(check_id: &str, status: &str, detail: String, fix_hint: &str) -> DoctorCheck {
    DoctorCheck {
        id: check_id.to_string(),
        status: status.to_string(),
        detail,
        fix_hint: fix_hint.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Path helpers (Python pathlib semantics)
// ---------------------------------------------------------------------------

fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

fn lexical_normalize(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `pathlib.Path.resolve()` (non-strict): canonicalize when possible, strip the
/// Windows verbatim prefix, otherwise absolutize and lexically normalize.
fn py_resolve(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(resolved) => strip_verbatim(resolved),
        Err(_) => {
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(path)
            };
            lexical_normalize(absolute)
        }
    }
}

/// Python `str(Path)` on this host (Windows paths use backslashes).
fn py_path_str(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text
    }
}

fn norm_component(component: Component<'_>) -> String {
    let text = component.as_os_str().to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// `PureWindowsPath` equality is case-insensitive on Windows.
fn path_eq(a: &Path, b: &Path) -> bool {
    let ac: Vec<String> = a.components().map(norm_component).collect();
    let bc: Vec<String> = b.components().map(norm_component).collect();
    ac == bc
}

/// `Path.is_relative_to` (case-insensitive on Windows).
fn is_relative_to(child: &Path, base: &Path) -> bool {
    let cc: Vec<String> = child.components().map(norm_component).collect();
    let bc: Vec<String> = base.components().map(norm_component).collect();
    cc.len() >= bc.len() && cc[..bc.len()] == bc[..]
}

fn path_sort_key(path: &Path) -> Vec<String> {
    path.components().map(norm_component).collect()
}

// ---------------------------------------------------------------------------
// Audit path resolution
// ---------------------------------------------------------------------------

/// Resolve the Skill Proof audit log path cleanly for standalone and Hermes hosts.
pub fn resolve_audit_path(audit_path: Option<&Path>) -> PathBuf {
    if let Some(path) = audit_path {
        return expanduser(path);
    }
    if let Ok(env_audit) = std::env::var("SKILL_PROOF_AUDIT_PATH") {
        let trimmed = env_audit.trim();
        if !trimmed.is_empty() {
            return expanduser(Path::new(trimmed));
        }
    }
    if let Ok(env_data) = std::env::var("SKILL_PROOF_DATA_DIR") {
        let trimmed = env_data.trim();
        if !trimmed.is_empty() {
            return expanduser(Path::new(trimmed)).join("audit.jsonl");
        }
    }
    let hermes_audit = default_hermes_home()
        .join("plugin-data")
        .join("skill-proof")
        .join("audit.jsonl");
    if hermes_audit.is_file() {
        return hermes_audit;
    }
    home_dir().join(".skill-proof").join("audit.jsonl")
}

// ---------------------------------------------------------------------------
// Read-only vault status (subset of vault.status needed by doctor)
// ---------------------------------------------------------------------------

struct VaultSkill {
    name: String,
    dir: PathBuf,
}

struct ClientEntry {
    name: String,
    dir: PathBuf,
}

struct ClientStat {
    drifted_count: usize,
    stub_corrupted_paths: Vec<String>,
    broken_links_count: usize,
}

struct VaultStatus {
    vault_exists: bool,
    vault_skills_count: usize,
    vault_stub_corrupted_paths: Vec<String>,
    clients: Vec<ClientStat>,
}

/// `vault._skill_content_info`: (sha256_hex, stub_hits) for `skill_dir/SKILL.md`.
fn skill_content_info(skill_dir: &Path) -> (Option<String>, Vec<String>) {
    let md = skill_dir.join("SKILL.md");
    if !md.is_file() {
        return (None, Vec::new());
    }
    let Ok(raw) = fs::read(&md) else {
        return (None, Vec::new());
    };
    let sha = sha256_hex(&raw);
    let text = String::from_utf8_lossy(&raw);
    let stubs = find_stub_markers(&text);
    (Some(sha), stubs)
}

fn list_vault_skills(vdir: &Path) -> Vec<VaultSkill> {
    if !vdir.is_dir() {
        return Vec::new();
    }
    let Ok(read_dir) = fs::read_dir(vdir) else {
        return Vec::new();
    };
    let mut items: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    items.sort_by_key(|p| path_sort_key(p));
    let mut skills = Vec::new();
    for item in items {
        if !item.is_dir() {
            continue;
        }
        if !item.join("SKILL.md").is_file() {
            continue;
        }
        let Some(name) = item.file_name() else {
            continue;
        };
        skills.push(VaultSkill {
            name: name.to_string_lossy().into_owned(),
            dir: item,
        });
    }
    skills
}

/// Recursively collect `SKILL.md` files like `Path.rglob("SKILL.md")` (does not
/// descend into reparse points; hidden directories are pruned as an
/// equivalent optimization because their results are filtered out anyway).
fn collect_skill_mds(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    children.sort_by_key(|p| path_sort_key(p));
    for child in children {
        let file_name = child
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if child.is_file() && file_name == "SKILL.md" {
            out.push(child.clone());
        }
        if child.is_dir() && !is_reparse_point(&child) {
            if file_name.starts_with('.') {
                continue;
            }
            collect_skill_mds(&child, out);
        }
    }
}

/// `vault._collect_client_skills`: direct skill dirs plus nested `SKILL.md`
/// parents under a client root, and broken reparse-point children.
fn collect_client_skills(root: &Path) -> (Vec<ClientEntry>, Vec<PathBuf>) {
    let mut entries: Vec<ClientEntry> = Vec::new();
    let mut broken_links: Vec<PathBuf> = Vec::new();
    let Ok(read_dir) = fs::read_dir(root) else {
        return (entries, broken_links);
    };
    let mut children: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    children.sort_by_key(|p| path_sort_key(p));
    for child in children {
        let Some(file_name) = child.file_name() else {
            continue;
        };
        let name = file_name.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let is_rep = is_reparse_point(&child);
        if !child.is_dir() {
            if is_rep {
                broken_links.push(child);
            }
            continue;
        }
        if child.join("SKILL.md").is_file() {
            entries.push(ClientEntry {
                name,
                dir: child,
            });
        } else if !is_rep {
            let mut sub_mds: Vec<PathBuf> = Vec::new();
            collect_skill_mds(&child, &mut sub_mds);
            sub_mds.sort_by_key(|p| path_sort_key(p));
            for sub_md in sub_mds {
                let Ok(rel) = sub_md.strip_prefix(root) else {
                    continue;
                };
                let hidden = rel.components().any(|component| {
                    component
                        .as_os_str()
                        .to_string_lossy()
                        .starts_with('.')
                });
                if hidden {
                    continue;
                }
                let Some(parent) = sub_md.parent() else {
                    continue;
                };
                let Some(parent_name) = parent.file_name() else {
                    continue;
                };
                entries.push(ClientEntry {
                    name: parent_name.to_string_lossy().into_owned(),
                    dir: parent.to_path_buf(),
                });
            }
        }
    }
    (entries, broken_links)
}

fn client_status(
    root_path: &Path,
    vdir: &Path,
    vault_hashes: &BTreeMap<String, Option<String>>,
) -> ClientStat {
    let (entries, broken_links) = collect_client_skills(root_path);
    let mut broken_paths: Vec<String> = broken_links
        .iter()
        .map(|path| py_path_str(path))
        .collect();
    let mut drifted_count = 0usize;
    let mut stub_corrupted_paths: Vec<String> = Vec::new();

    for entry in entries {
        let is_rep = is_reparse_point(&entry.dir);
        if is_rep {
            match fs::canonicalize(&entry.dir) {
                Ok(target) => {
                    let target = strip_verbatim(target);
                    if is_relative_to(&target, vdir) {
                        continue;
                    }
                }
                Err(_) => {
                    broken_paths.push(py_path_str(&entry.dir));
                    continue;
                }
            }
        }
        let (sha, stubs) = skill_content_info(&entry.dir);
        if !stubs.is_empty() {
            stub_corrupted_paths.push(py_path_str(&entry.dir.join("SKILL.md")));
        }
        if let Some(Some(vsha)) = vault_hashes.get(&entry.name) {
            if !vsha.is_empty() {
                if let Some(csha) = &sha {
                    if !csha.is_empty() && csha != vsha {
                        drifted_count += 1;
                    }
                }
            }
        }
    }

    ClientStat {
        drifted_count,
        stub_corrupted_paths,
        broken_links_count: broken_paths.len(),
    }
}

fn vault_status(vault_dir: &Path, roots: &BTreeMap<String, PathBuf>) -> VaultStatus {
    let vault_exists = vault_dir.is_dir();
    let skills = if vault_exists {
        list_vault_skills(vault_dir)
    } else {
        Vec::new()
    };
    let mut vault_hashes: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut vault_stub_corrupted_paths: Vec<String> = Vec::new();
    for skill in &skills {
        let (sha, stubs) = skill_content_info(&skill.dir);
        vault_hashes.insert(skill.name.clone(), sha);
        if !stubs.is_empty() {
            vault_stub_corrupted_paths.push(py_path_str(&skill.dir.join("SKILL.md")));
        }
    }

    let mut clients: Vec<ClientStat> = Vec::new();
    for root_path in roots.values() {
        let rp = expanduser(root_path);
        if !rp.is_dir() {
            continue;
        }
        let resolved = py_resolve(&rp);
        if path_eq(&resolved, vault_dir) {
            continue;
        }
        clients.push(client_status(&rp, vault_dir, &vault_hashes));
    }

    VaultStatus {
        vault_exists,
        vault_skills_count: skills.len(),
        vault_stub_corrupted_paths,
        clients,
    }
}

// ---------------------------------------------------------------------------
// Doctor
// ---------------------------------------------------------------------------

/// Run all kept Skill Proof integrity, stub-corruption, drift, and audit checks.
///
/// Mirrors `skill_proof.doctor.run_doctor(roots=..., vault_dir=..., audit_path=...)`
/// minus the cut `vector_index` check.
pub fn run_doctor(
    roots: Option<&BTreeMap<String, PathBuf>>,
    vault_dir: Option<&Path>,
    audit_path: Option<&Path>,
) -> DoctorReport {
    let resolved_vault = match vault_dir {
        Some(path) => py_resolve(&expanduser(path)),
        None => py_resolve(&canonical_vault_root(None)),
    };
    let owned_roots: BTreeMap<String, PathBuf>;
    let resolved_roots: &BTreeMap<String, PathBuf> = match roots {
        Some(roots) => roots,
        None => {
            owned_roots = detect_agent_roots(None, None, None, None)
                .into_iter()
                .collect();
            &owned_roots
        }
    };

    let vstat = vault_status(&resolved_vault, resolved_roots);
    let catalog = scan_catalog(resolved_roots);

    let mut checks: Vec<DoctorCheck> = Vec::new();

    // 1. vault_integrity (read-only)
    let mut vault_broken_children = 0usize;
    if resolved_vault.is_dir() {
        if let Ok(read_dir) = fs::read_dir(&resolved_vault) {
            for entry in read_dir.flatten() {
                let item = entry.path();
                if is_reparse_point(&item) && !item.exists() {
                    vault_broken_children += 1;
                }
            }
        }
    }
    let client_broken: usize = vstat
        .clients
        .iter()
        .map(|client| client.broken_links_count)
        .sum();
    let broken_total = vault_broken_children + client_broken;
    if !vstat.vault_exists {
        checks.push(make_check(
            "vault_integrity",
            "warn",
            format!(
                "Canonical vault directory does not exist: {}",
                py_path_str(&resolved_vault)
            ),
            "Create the canonical skill directory or pass --root <path> (inspect roots with: skill-proof roots)",
        ));
    } else if broken_total > 0 {
        checks.push(make_check(
            "vault_integrity",
            "warn",
            format!(
                "Detected {broken_total} broken skill junction(s)/symlink(s) across vault or client roots"
            ),
            "Repair or remove broken skill junctions/symlinks, then re-run: skill-proof doctor",
        ));
    } else {
        checks.push(make_check(
            "vault_integrity",
            "ok",
            format!(
                "Canonical vault ready at {} ({} skill(s))",
                py_path_str(&resolved_vault),
                vstat.vault_skills_count
            ),
            "",
        ));
    }

    // 2. stub_corruption
    let mut stub_paths: BTreeSet<String> = BTreeSet::new();
    for path in &vstat.vault_stub_corrupted_paths {
        stub_paths.insert(path.clone());
    }
    for client in &vstat.clients {
        for path in &client.stub_corrupted_paths {
            stub_paths.insert(path.clone());
        }
    }
    for diag in &catalog.diagnostics {
        if diag.code == "stub_corrupted" {
            stub_paths.insert(diag.relative_path.clone());
        }
    }
    let stub_count = stub_paths.len();
    if stub_count > 0 {
        let sample: Vec<&str> = stub_paths.iter().take(3).map(|s| s.as_str()).collect();
        checks.push(make_check(
            "stub_corruption",
            "fail",
            format!(
                "Detected {stub_count} SKILL.md file(s) with persisted Trimtok stub markers ({})",
                sample.join(", ")
            ),
            "Restore corrupted SKILL.md file(s) from clean source, then re-run: skill-proof doctor",
        ));
    } else {
        checks.push(make_check(
            "stub_corruption",
            "ok",
            format!(
                "0 stub-corrupted SKILL.md files across {} scanned skill(s)",
                catalog.skills.len()
            ),
            "",
        ));
    }

    // 3. cross_root_drift
    let drifted_count: usize = vstat.clients.iter().map(|client| client.drifted_count).sum();
    let shadowed_count = catalog
        .diagnostics
        .iter()
        .filter(|diag| diag.code == "shadowed_by_root")
        .count();
    if drifted_count > 0 || shadowed_count > 0 {
        checks.push(make_check(
            "cross_root_drift",
            "warn",
            format!(
                "{drifted_count} drifted client copy(s) vs vault, {shadowed_count} shadowed across roots"
            ),
            "Run: skill-proof overlap --json to inspect duplicates and align copies with the canonical root",
        ));
    } else {
        checks.push(make_check(
            "cross_root_drift",
            "ok",
            format!(
                "No cross-root drift or shadowing detected across {} root(s)",
                resolved_roots.len()
            ),
            "",
        ));
    }

    // 3b. contract_parse — broken proof_contract JSON must not vanish silently
    let contract_failures: Vec<_> = catalog
        .diagnostics
        .iter()
        .filter(|diag| diag.code == "contract_parse_failed")
        .collect();
    if !contract_failures.is_empty() {
        let sample: Vec<String> = contract_failures
            .iter()
            .take(3)
            .map(|diag| {
                if !diag.detail.is_empty() {
                    diag.detail.clone()
                } else {
                    diag.relative_path.clone()
                }
            })
            .collect();
        checks.push(make_check(
            "contract_parse",
            "warn",
            format!(
                "{} skill(s) have an unparseable proof_contract ({})",
                contract_failures.len(),
                sample.join(", ")
            ),
            "Fix the proof_contract JSON in the listed SKILL.md frontmatter",
        ));
    } else {
        checks.push(make_check(
            "contract_parse",
            "ok",
            format!(
                "All proof_contract blocks parse across {} scanned skill(s)",
                catalog.skills.len()
            ),
            "",
        ));
    }

    // 3c. description_quality — routing cue ("Use when ...") + <= 60-char trigger budget
    //     (skips user-invoked-only skills with `disable-model-invocation: true`).
    let model_invoked_count = catalog
        .skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .count();
    let missing_cue: Vec<&str> = catalog
        .skills
        .iter()
        .filter(|skill| {
            !skill.disable_model_invocation && !casefold(&skill.description).contains("use when")
        })
        .map(|skill| skill.name.as_str())
        .collect();
    let over_budget: Vec<String> = catalog
        .skills
        .iter()
        .filter(|skill| {
            !skill.disable_model_invocation
                && skill.description.chars().count() > DESCRIPTION_MAX_CHARS
        })
        .map(|skill| format!("{} ({}c)", skill.name, skill.description.chars().count()))
        .collect();
    if !missing_cue.is_empty() || !over_budget.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        if !missing_cue.is_empty() {
            let sample = missing_cue.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} skill(s) lack a when-to-use cue in description ({sample})",
                missing_cue.len()
            ));
        }
        if !over_budget.is_empty() {
            let sample = over_budget.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} skill(s) exceed {DESCRIPTION_MAX_CHARS}-char description budget ({sample})",
                over_budget.len()
            ));
        }
        checks.push(make_check(
            "description_quality",
            "warn",
            parts.join("; "),
            "Front-load a 'Use when ...' trigger within 60 chars, or set disable-model-invocation: true for user-invoked skills",
        ));
    } else {
        checks.push(make_check(
            "description_quality",
            "ok",
            format!(
                "Every description carries a when-to-use cue within {DESCRIPTION_MAX_CHARS} chars across {model_invoked_count} model-invoked skill(s)"
            ),
            "",
        ));
    }

    // 3c2. skill_size_budget — SKILL.md <= 200 lines; references/*.md soft 260 / hard 400
    let mut over_skill_cap: Vec<String> = Vec::new();
    let mut over_ref_warn: Vec<String> = Vec::new();
    let mut over_ref_hard: Vec<String> = Vec::new();
    let mut dead_pointers: Vec<String> = Vec::new();
    let mut orphan_refs: Vec<String> = Vec::new();

    for skill in &catalog.skills {
        let Ok(bytes) = fs::read(&skill.source_path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let skill_lines = py_splitlines(&text).len();
        if skill_lines > SKILL_MD_MAX_LINES {
            over_skill_cap.push(format!("{} ({skill_lines}L)", skill.name));
        }

        let mut referenced: BTreeSet<String> = BTreeSet::new();
        for caps in REF_POINTER_RE.captures_iter(&text) {
            if let Some(m) = caps.get(1) {
                referenced.insert(m.as_str().to_string());
            }
        }

        let refs_dir = skill.source_path.parent().map(|p| p.join("references"));
        let mut on_disk: BTreeSet<String> = BTreeSet::new();
        if let Some(ref dir) = refs_dir {
            if dir.is_dir() {
                if let Ok(entries) = fs::read_dir(dir) {
                    let mut md_files: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_file()
                                && p.extension()
                                    .and_then(|e| e.to_str())
                                    .map(|e| e.eq_ignore_ascii_case("md"))
                                    .unwrap_or(false)
                        })
                        .collect();
                    md_files.sort_by_key(|p| path_sort_key(p));
                    for md in md_files {
                        if let Some(fname) = md.file_name().and_then(|n| n.to_str()) {
                            on_disk.insert(fname.to_string());
                            if let Ok(ref_bytes) = fs::read(&md) {
                                let ref_text = String::from_utf8_lossy(&ref_bytes);
                                let ref_lines = py_splitlines(&ref_text).len();
                                if ref_lines > REF_MD_HARD_LINES {
                                    over_ref_hard.push(format!(
                                        "{}/references/{fname} ({ref_lines}L)",
                                        skill.name
                                    ));
                                } else if ref_lines > REF_MD_WARN_LINES {
                                    over_ref_warn.push(format!(
                                        "{}/references/{fname} ({ref_lines}L)",
                                        skill.name
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }

        for ref_name in &referenced {
            let exists = refs_dir
                .as_ref()
                .map(|dir| dir.join(ref_name).is_file())
                .unwrap_or(false);
            if !exists {
                dead_pointers.push(format!("{} -> references/{ref_name}", skill.name));
            }
        }
        for disk_name in &on_disk {
            if !referenced.contains(disk_name) {
                orphan_refs.push(format!("{}/references/{disk_name}", skill.name));
            }
        }
    }

    if !over_ref_hard.is_empty() || !over_skill_cap.is_empty() || !over_ref_warn.is_empty() {
        let status = if !over_ref_hard.is_empty() {
            "fail"
        } else {
            "warn"
        };
        let mut parts: Vec<String> = Vec::new();
        if !over_skill_cap.is_empty() {
            let sample = over_skill_cap.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} SKILL.md file(s) exceed {SKILL_MD_MAX_LINES} lines ({sample})",
                over_skill_cap.len()
            ));
        }
        if !over_ref_hard.is_empty() {
            let sample = over_ref_hard.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} reference file(s) exceed hard {REF_MD_HARD_LINES}-line cap ({sample})",
                over_ref_hard.len()
            ));
        }
        if !over_ref_warn.is_empty() {
            let sample = over_ref_warn.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} reference file(s) in {}-{REF_MD_HARD_LINES} warn zone ({sample})",
                over_ref_warn.len(),
                REF_MD_WARN_LINES + 1
            ));
        }
        checks.push(make_check(
            "skill_size_budget",
            status,
            parts.join("; "),
            "Trim SKILL.md to <= 200 lines and split references/*.md near the 400-line ceiling",
        ));
    } else {
        checks.push(make_check(
            "skill_size_budget",
            "ok",
            format!(
                "All SKILL.md (<= {SKILL_MD_MAX_LINES}L) and references/*.md (<= {REF_MD_WARN_LINES}L) within budget across {} skill(s)",
                catalog.skills.len()
            ),
            "",
        ));
    }

    // 3c3. reference_pointers — dead pointers (fail) and unreferenced orphan files (warn)
    if !dead_pointers.is_empty() || !orphan_refs.is_empty() {
        let status = if !dead_pointers.is_empty() {
            "fail"
        } else {
            "warn"
        };
        let mut parts: Vec<String> = Vec::new();
        if !dead_pointers.is_empty() {
            let sample = dead_pointers.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} dead reference pointer(s) ({sample})",
                dead_pointers.len()
            ));
        }
        if !orphan_refs.is_empty() {
            let sample = orphan_refs.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!(
                "{} unreferenced orphan file(s) in references/ ({sample})",
                orphan_refs.len()
            ));
        }
        checks.push(make_check(
            "reference_pointers",
            status,
            parts.join("; "),
            "Ensure every references/*.md link in SKILL.md exists on disk and every file in references/ has a routing row",
        ));
    } else {
        checks.push(make_check(
            "reference_pointers",
            "ok",
            format!(
                "0 dead reference pointers and 0 orphan references/*.md files across {} skill(s)",
                catalog.skills.len()
            ),
            "",
        ));
    }

    // 3d. security_scan — pattern scan of skill text; critical/high gate to warn
    let allowlist = load_allowlist(None);
    let mut critical_files: Vec<String> = Vec::new();
    let mut high_files: Vec<String> = Vec::new();
    let mut critical_count = 0usize;
    let mut high_count = 0usize;
    let mut suppressed_count = 0usize;
    for skill in &catalog.skills {
        let Ok(bytes) = fs::read(&skill.source_path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let findings = scan_skill_text(&text, &skill.relative_path);
        let (active, suppressed) = apply_allowlist(findings, &allowlist);
        suppressed_count += suppressed.len();
        for finding in active {
            if finding.severity == "critical" {
                critical_count += 1;
                if !critical_files.contains(&finding.path) {
                    critical_files.push(finding.path);
                }
            } else if finding.severity == "high" {
                high_count += 1;
                if !high_files.contains(&finding.path) {
                    high_files.push(finding.path);
                }
            }
        }
    }
    if critical_count > 0 || high_count > 0 {
        let mut files = critical_files.clone();
        files.extend(high_files.iter().cloned());
        let sample = files.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        checks.push(make_check(
            "security_scan",
            "warn",
            format!(
                "{critical_count} critical, {high_count} high finding(s) in: {sample} ({suppressed_count} suppressed by allowlist)"
            ),
            "Review flagged patterns or record a reasoned entry in ~/.skill-proof/security-allowlist.json",
        ));
    } else {
        checks.push(make_check(
            "security_scan",
            "ok",
            format!(
                "No critical/high findings across {} scanned skill(s) ({suppressed_count} suppressed by allowlist)",
                catalog.skills.len()
            ),
            "",
        ));
    }

    // 4. audit_chain
    let resolved_audit = resolve_audit_path(audit_path);
    let mut audit_turns = 0usize;
    let mut corrupt_audit_lines = 0usize;
    if !resolved_audit.is_file() {
        checks.push(make_check(
            "audit_chain",
            "info",
            format!("No audit log at {} yet", py_path_str(&resolved_audit)),
            "",
        ));
    } else {
        let (records, corrupt) = read_audit_records(&resolved_audit);
        audit_turns = records.len();
        corrupt_audit_lines = corrupt;
        if corrupt_audit_lines > 0 {
            checks.push(make_check(
                "audit_chain",
                "warn",
                format!(
                    "{audit_turns} valid record(s) and {corrupt_audit_lines} corrupt line(s) in {}",
                    py_path_str(&resolved_audit)
                ),
                "Inspect malformed JSONL lines in audit.jsonl",
            ));
        } else {
            checks.push(make_check(
                "audit_chain",
                "ok",
                format!(
                    "{audit_turns} valid audit record(s) at {}",
                    py_path_str(&resolved_audit)
                ),
                "",
            ));
        }
    }

    // 5. hermes_integration (strictly optional on standalone installs)
    let hermes_home = default_hermes_home();
    let hermes_plugin = hermes_home.join("plugins").join("skill-proof");
    let hermes_cfg = hermes_home.join("config.yaml");
    if hermes_plugin.is_dir() {
        checks.push(make_check(
            "hermes_integration",
            "ok",
            format!(
                "Optional Hermes plugin detected at {}",
                py_path_str(&hermes_plugin)
            ),
            "",
        ));
    } else if hermes_cfg.is_file() {
        checks.push(make_check(
            "hermes_integration",
            "info",
            format!(
                "Hermes home found at {} without skill-proof plugin (standalone mode unaffected)",
                py_path_str(&hermes_home)
            ),
            "",
        ));
    } else {
        checks.push(make_check(
            "hermes_integration",
            "info",
            "Hermes not installed (running standalone)".to_string(),
            "",
        ));
    }

    let overall = if checks.iter().any(|check| check.status == "fail") {
        "fail"
    } else if checks.iter().any(|check| check.status == "warn") {
        "warn"
    } else {
        "ok"
    };

    DoctorReport {
        tool: "skill-proof".to_string(),
        version: PACKAGE_VERSION.to_string(),
        status: overall.to_string(),
        checks,
        metrics: DoctorMetrics {
            vault_skills_count: vstat.vault_skills_count,
            catalog_skills_count: catalog.skills.len(),
            roots_count: resolved_roots.len(),
            drifted_count,
            shadowed_count,
            stub_corrupted_count: stub_count,
            broken_links_count: broken_total,
            audit_turns,
            corrupt_audit_lines,
        },
    }
}
