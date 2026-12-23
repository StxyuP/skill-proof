//! Catalog layer: catalog types, `SKILL.md` scanning, frontmatter parsing,
//! filesystem and text predicates.
//!
//! Faithful port of `skill_proof/_catalog.py` (the Python package on `main` is
//! the behavioral oracle; checked by `scripts/parity/catalog_parity.py`).
//!
//! Deliberate omissions (all optional in Python, documented for parity):
//! - `lru_cache` / module-level caches (`_BUNDLE_SHA_CACHE`,
//!   `_DISABLED_SKILLS_CACHE`, `_identifier_pattern` cache): recomputed on
//!   every call. Correctness is identical; only repeated-call speed differs.
//! - `scan_catalog`'s `cache` / `metrics` fast path and `_tree_fingerprint`:
//!   the tree fingerprint exists solely to short-circuit that cache, so it is
//!   omitted together with it.
//! - `Catalog.__post_init__` / `_build_catalog_index`: the Rust `Catalog`
//!   model has no `index` field; ranking owns its own index.
//! - `load_disabled_skills` YAML fallback: Rust has no YAML parser dependency;
//!   the fast line scanner is ported exactly, and if reading/decoding the file
//!   fails the result is the empty set (Python's fallback also ends up empty
//!   when PyYAML is unavailable or the file is unreadable).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::contract::parse_contract_with_diagnostic;
use crate::models::{Catalog, Diagnostic, SkillInvariants, SkillRecord};
use crate::pycompat::{casefold, collapse_ws, py_splitlines, truncate_chars};

pub const DEFAULT_MAX_SKILL_BYTES: usize = 256 * 1024;

pub const HUB_LOCK_MAX_BYTES: usize = 8 * 1024 * 1024;
const HUB_BUNDLE_FILE_MAX_BYTES: usize = 4 * 1024 * 1024;
const HUB_BUNDLE_TOTAL_MAX_BYTES: usize = 16 * 1024 * 1024;

/// `_NAME_RE`: skill names allow ASCII letters/digits plus `._: -` (not
/// leading/trailing space).
static NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9](?:[A-Za-z0-9._: -]{0,126}[A-Za-z0-9._:-])?\z").unwrap()
});

/// `description: >` / `description: |` block-scalar header.
static DESC_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[>|][+-]?(?:\s+#.*)?\z").unwrap());

static STUB_INLINE_BACKTICK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`[^`\n]+`").unwrap());

static PERSISTED_STUB_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\[tt:prose\s+(?:L\d+-L\d+\s+\(\d+L\)|~?\d+w)\b[^\]]*\]",
        r"\[tt:body\s+L\d+-L\d+\s+\(\d+L\s+of\s+[^)\]]+\)(?:\s+#[0-9A-Za-z]+)?[^\]]*\]",
        r"\[tt:folded\s+(?:L\d+-L\d+\s+\(\d+L\)|\d+\s+chars\s+#[0-9A-Za-z]+)[^\]]*\]",
        r"\[tt:(?:file_delta|file_large|file_unchanged|lockfile)\b[^\]]*(?:#[0-9A-Za-z]+|path=)[^\]]*\]",
        r"\[tt:(?:pointer_large|timeout_bounded)\b[^\]]*#[0-9A-Za-z]+[^\]]*\]",
        r"\[tt:stashed\s+\d+\s+chars\b[^\]]*\]",
        r"\[\.\.\.\s*(?:implementation body folded|L\d+-L\d+\s+\(\d+\s+unchanged lines in #[\w]+\)|[\d,]+\s+lines in CCR)[^\]]*\]",
        r"\[@#c[0-9A-Za-z]+(?:x\d+)?\]",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).unwrap())
    .collect()
});

const EXCLUDED_DIRS: &[&str] = &[
    ".archive",
    ".git",
    ".hg",
    ".svn",
    "__pycache__",
    "node_modules",
    ".venv",
    "venv",
];

const CAPABILITY_TOOL_MAP: &[(&str, &[&str])] = &[
    ("fs:read", &["read_file", "view", "readfile", "search_files"]),
    (
        "fs:write",
        &[
            "write_file",
            "patch",
            "edit",
            "write_to_file",
            "replace_file_content",
            "skill_manage",
        ],
    ),
    (
        "shell:exec",
        &["terminal", "bash", "execute_command", "exec", "sh", "zsh"],
    ),
    ("skill:manage", &["skill_manage"]),
];

/// Scripts that do not separate words with spaces (order matters: the first
/// four are the SEA ranges).
pub const SPACELESS_RANGES: &[(u32, u32)] = &[
    (0x0E00, 0x0E7F), // Thai
    (0x0E80, 0x0EFF), // Lao
    (0x1000, 0x109F), // Myanmar
    (0x1780, 0x17FF), // Khmer
    (0x3040, 0x30FF), // Hiragana + Katakana
    (0x3400, 0x4DBF), // CJK Extension A
    (0x4E00, 0x9FFF), // CJK Unified Ideographs
    (0xAC00, 0xD7AF), // Hangul syllables
    (0x1100, 0x11FF), // Hangul Jamo
];

const SEA_RANGE_COUNT: usize = 4;

// ---------------------------------------------------------------------------
// Normalisation
// ---------------------------------------------------------------------------

/// Normalize a human identifier for equality, never for display.
///
/// Python: `unicodedata.normalize("NFKC", str(value or "")).casefold().strip()`.
pub fn normalize_identifier(value: &str) -> String {
    let nfkc: String = value.nfkc().collect();
    casefold(&nfkc).trim().to_string()
}

/// Return the set of non-empty normalized identifiers from an iterable.
pub fn normalize_identifiers<S: AsRef<str>>(
    names: impl IntoIterator<Item = S>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for name in names {
        let norm = normalize_identifier(name.as_ref());
        if !norm.is_empty() {
            out.insert(norm);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Capability expansion
// ---------------------------------------------------------------------------

/// Expand capability names (`fs:read`, `fs:write`, ...) to concrete tool names,
/// keeping order and dropping duplicates (`dict.fromkeys`).
pub fn expand_capabilities_to_tools<S: AsRef<str>>(
    caps_or_tools: impl IntoIterator<Item = S>,
) -> Vec<String> {
    let mut tools: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in caps_or_tools {
        let item = item.as_ref();
        let clean = item.trim().to_lowercase();
        if let Some((_, mapped)) = CAPABILITY_TOOL_MAP
            .iter()
            .find(|(cap, _)| *cap == clean.as_str())
        {
            for tool in mapped.iter() {
                let tool = (*tool).to_string();
                if seen.insert(tool.clone()) {
                    tools.push(tool);
                }
            }
        } else {
            let norm = normalize_identifier(item);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                tools.push(norm);
            }
        }
    }
    tools
}

// ---------------------------------------------------------------------------
// Frontmatter parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontmatterError {
    pub code: String,
    pub detail: String,
}

impl FrontmatterError {
    pub fn new(code: &str, detail: impl Into<String>) -> Self {
        FrontmatterError {
            code: code.to_string(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for FrontmatterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for FrontmatterError {}

fn invalid_frontmatter(detail: impl Into<String>) -> FrontmatterError {
    FrontmatterError::new("invalid_frontmatter", detail)
}

fn parse_scalar(raw: &str, field: &str) -> Result<String, FrontmatterError> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    let first = value.chars().next().unwrap();
    if first == '"' {
        return match serde_json::from_str::<Value>(value) {
            Ok(Value::String(parsed)) => Ok(parsed.trim().to_string()),
            Ok(_) => Err(invalid_frontmatter(format!("{field} must be a scalar"))),
            Err(_) => Err(invalid_frontmatter(format!("invalid quoted {field}"))),
        };
    }
    if first == '\'' {
        if value.len() < 2 || !value.ends_with('\'') {
            return Err(invalid_frontmatter(format!("invalid quoted {field}")));
        }
        let inner = &value[1..value.len() - 1];
        return Ok(inner.replace("''", "'").trim().to_string());
    }
    if "[{|>".contains(first) || value.starts_with('&') || value.starts_with('*') {
        return Err(invalid_frontmatter(format!(
            "unsupported {field} scalar"
        )));
    }
    Ok(value.trim().to_string())
}

fn parse_inline_tags(raw: &str) -> Result<Vec<String>, FrontmatterError> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let pieces: Vec<&str> =
        if value.starts_with('[') && value.ends_with(']') && value.len() >= 2 {
            value[1..value.len() - 1].split(',').collect()
        } else {
            vec![value]
        };
    let mut tags: Vec<String> = Vec::new();
    for piece in pieces {
        let tag = parse_scalar(piece, "tag")?;
        if !tag.is_empty() && !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags.truncate(32);
    Ok(tags)
}

fn parse_list_value(
    lines: &[&str],
    index: usize,
    closing: usize,
    value: &str,
) -> Result<(Vec<String>, usize), FrontmatterError> {
    if !value.trim().is_empty() {
        return Ok((parse_inline_tags(value)?, index + 1));
    }
    let mut cursor = index + 1;
    let mut collected: Vec<String> = Vec::new();
    while cursor < closing {
        let subline = lines[cursor];
        let starts_non_ws = subline
            .chars()
            .next()
            .map(|c| !c.is_whitespace())
            .unwrap_or(false);
        if !subline.trim().is_empty() && starts_non_ws {
            break;
        }
        let stripped = subline.trim();
        if let Some(rest) = stripped.strip_prefix('-') {
            collected.push(rest.trim().to_string());
        }
        cursor += 1;
    }
    if collected.is_empty() {
        return Ok((Vec::new(), cursor));
    }
    let joined = format!("[{}]", collected.join(", "));
    Ok((parse_inline_tags(&joined)?, cursor))
}

fn merge_unique(existing: &mut Vec<String>, extra: impl IntoIterator<Item = String>) {
    for item in extra {
        if !existing.contains(&item) {
            existing.push(item);
        }
    }
}

/// Parse a single `SKILL.md` byte payload into a [`SkillRecord`].
pub fn parse_skill(
    raw: &[u8],
    root_id: &str,
    relative_path: &str,
    root_path: &Path,
    source_path: &Path,
) -> Result<SkillRecord, FrontmatterError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| FrontmatterError::new("invalid_utf8", "SKILL.md is not valid UTF-8"))?;
    let lines = py_splitlines(text);
    if lines.is_empty() || lines[0] != "---" {
        return Err(invalid_frontmatter("frontmatter must start at byte zero"));
    }
    let closing = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| **line == "---")
        .map(|(index, _)| index)
        .ok_or_else(|| invalid_frontmatter("missing closing frontmatter delimiter"))?;
    let body = lines[closing + 1..].join("\n");
    if body.trim().is_empty() {
        return Err(invalid_frontmatter("instruction body is empty"));
    }

    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut tags: Vec<String> = Vec::new();
    let mut aliases: Vec<String> = Vec::new();
    let mut consolidated_from: Vec<String> = Vec::new();
    let mut related_skills: Vec<String> = Vec::new();
    let mut invariants_data: HashMap<String, Vec<String>> = HashMap::new();
    let mut proof_contract_raw: Option<String> = None;
    let mut disable_model_invocation = false;
    let mut skip_until: usize = 0;

    for index in 1..closing {
        if index < skip_until {
            continue;
        }
        let line = lines[index];
        if line.trim().is_empty() || line.trim_start().starts_with('#') || !line.contains(':') {
            continue;
        }
        let (key, value) = line.split_once(':').unwrap();
        let stripped_key = key.trim();
        let is_top_level = key.len() == key.trim_start().len();

        if is_top_level && (stripped_key == "name" || stripped_key == "description") {
            if fields.contains_key(stripped_key) {
                return Err(invalid_frontmatter(format!("duplicate {stripped_key}")));
            }
            if stripped_key == "description" && DESC_BLOCK_RE.is_match(value.trim()) {
                let mut parts: Vec<&str> = Vec::new();
                let mut cursor = index + 1;
                while cursor < closing {
                    let continuation = lines[cursor];
                    if !continuation.trim().is_empty() && !continuation.starts_with(' ') {
                        break;
                    }
                    parts.push(continuation.trim());
                    cursor += 1;
                }
                skip_until = cursor;
                // Description is search metadata: normalize block whitespace
                // rather than promising full YAML folding/chomping semantics.
                let joined = parts.join(" ");
                fields.insert(stripped_key.to_string(), collapse_ws(&joined));
            } else {
                let parsed = parse_scalar(value, stripped_key)?;
                fields.insert(stripped_key.to_string(), parsed);
            }
        } else if matches!(
            stripped_key,
            "tags" | "aliases" | "consolidated_from" | "related_skills" | "related"
        ) {
            let (parsed_list, next_skip) = parse_list_value(&lines, index, closing, value)?;
            skip_until = next_skip;
            match stripped_key {
                "tags" => tags = parsed_list,
                "aliases" => aliases = parsed_list,
                "consolidated_from" => consolidated_from = parsed_list,
                _ => related_skills = parsed_list,
            }
        } else if is_top_level
            && (stripped_key == "forbidden_capabilities" || stripped_key == "forbidden_capability")
        {
            let (parsed_list, next_skip) = parse_list_value(&lines, index, closing, value)?;
            skip_until = next_skip;
            let expanded = expand_capabilities_to_tools(&parsed_list);
            let entry = invariants_data.entry("forbidden_tools".to_string()).or_default();
            merge_unique(entry, expanded);
        } else if is_top_level
            && (stripped_key == "disable-model-invocation"
                || stripped_key == "disable_model_invocation")
        {
            let flag_val = value
                .trim()
                .trim_matches(|c| c == '\'' || c == '"')
                .to_lowercase();
            disable_model_invocation = matches!(flag_val.as_str(), "true" | "yes" | "1");
        } else if is_top_level && stripped_key == "mode" {
            let mode_val = value
                .trim()
                .trim_matches(|c| c == '\'' || c == '"')
                .to_lowercase();
            if mode_val == "readonly" || mode_val == "read-only" {
                let entry = invariants_data.entry("forbidden_tools".to_string()).or_default();
                merge_unique(
                    entry,
                    ["write_file", "patch", "skill_manage"]
                        .into_iter()
                        .map(String::from),
                );
            }
        } else if is_top_level && (stripped_key == "proof_contract" || stripped_key == "contract") {
            let raw_val = value.trim();
            if !raw_val.is_empty() {
                proof_contract_raw = Some(raw_val.to_string());
            } else {
                let mut parts: Vec<&str> = Vec::new();
                let mut cursor = index + 1;
                while cursor < closing {
                    let subline = lines[cursor];
                    if !subline.trim().is_empty() && subline.len() == subline.trim_start().len() {
                        break;
                    }
                    parts.push(subline);
                    cursor += 1;
                }
                skip_until = cursor;
                // Keep indentation: YAML-style contracts need their nesting.
                // Dedent by the first non-blank line's indent so the parser
                // sees a top-level mapping instead of indented fragments.
                if !parts.is_empty() {
                    let first_nonblank = parts
                        .iter()
                        .find(|p| !p.trim().is_empty())
                        .copied()
                        .unwrap_or(parts[0]);
                    let first_indent = first_nonblank.chars().count()
                        - first_nonblank.trim_start().chars().count();
                    let dedented: Vec<String> = parts
                        .iter()
                        .map(|p| {
                            if p.chars().count() >= first_indent {
                                p.chars().skip(first_indent).collect::<String>()
                            } else {
                                p.trim_start().to_string()
                            }
                        })
                        .collect();
                    proof_contract_raw = Some(dedented.join("\n").trim().to_string());
                } else {
                    proof_contract_raw = Some(String::new());
                }
            }
        } else if is_top_level && stripped_key == "invariants" {
            let mut cursor = index + 1;
            let mut inv_lines: Vec<&str> = Vec::new();
            while cursor < closing {
                let subline = lines[cursor];
                if !subline.trim().is_empty() && subline.len() == subline.trim_start().len() {
                    break;
                }
                if !subline.trim().is_empty() && !subline.trim_start().starts_with('#') {
                    inv_lines.push(subline);
                }
                cursor += 1;
            }
            skip_until = cursor;
            for inv_line in inv_lines {
                let Some((ik, iv)) = inv_line.split_once(':') else {
                    continue;
                };
                let ik_norm = normalize_identifier(ik);
                match ik_norm.as_str() {
                    "required_tools" | "forbidden_tools" | "ordered_tools"
                    | "required_binaries" => {
                        let parsed = parse_inline_tags(iv)?;
                        let values: Vec<String> = parsed
                            .into_iter()
                            .map(|x| normalize_identifier(&x))
                            .filter(|x| !x.is_empty())
                            .collect();
                        invariants_data.insert(ik_norm, values);
                    }
                    "forbidden_capabilities" | "forbidden_capability" => {
                        let parsed = parse_inline_tags(iv)?;
                        let expanded = expand_capabilities_to_tools(&parsed);
                        let entry = invariants_data
                            .entry("forbidden_tools".to_string())
                            .or_default();
                        merge_unique(entry, expanded);
                    }
                    _ => {}
                }
            }
        }
    }

    let name = fields.get("name").cloned().unwrap_or_default();
    let description = fields.get("description").cloned().unwrap_or_default();
    if name.is_empty() || description.is_empty() {
        return Err(invalid_frontmatter("name and description are required"));
    }
    if !NAME_RE.is_match(&name) {
        return Err(invalid_frontmatter("name contains unsupported characters"));
    }

    let stable_ref = format!(
        "{root_id}:{relative_path}:{}",
        normalize_identifier(&name)
    );
    let skill_id = format!("skl-{}", &sha256_hex(stable_ref.as_bytes())[..20]);
    let inv_obj = SkillInvariants {
        required_tools: expand_capabilities_to_tools(
            invariants_data
                .get("required_tools")
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ),
        forbidden_tools: expand_capabilities_to_tools(
            invariants_data
                .get("forbidden_tools")
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ),
        ordered_tools: expand_capabilities_to_tools(
            invariants_data
                .get("ordered_tools")
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ),
        required_binaries: invariants_data
            .get("required_binaries")
            .cloned()
            .unwrap_or_default(),
    };

    let mut parsed_contract = None;
    let mut contract_error: Option<String> = None;
    if let Some(raw_contract) = proof_contract_raw.as_ref().filter(|s| !s.is_empty()) {
        let (contract, err) =
            parse_contract_with_diagnostic(&Value::String(raw_contract.clone()), &name);
        contract_error = err;
        if !contract.is_empty() {
            parsed_contract = Some(contract);
        }
    }

    let norm_self = normalize_identifier(&name);

    // Consolidated / sub-skill discovery: `<skill dir>/references/<slug>/SKILL.md`.
    let mut sub_skills_map: Vec<(String, String)> = Vec::new();
    if let Some(parent) = source_path.parent() {
        let refs_dir = parent.join("references");
        if refs_dir.is_dir() {
            if let Ok(read_dir) = fs::read_dir(&refs_dir) {
                let mut children: Vec<(String, PathBuf)> = Vec::new();
                for entry in read_dir.flatten() {
                    let child = entry.path();
                    if child.is_dir() && child.join("SKILL.md").is_file() {
                        let child_name = entry.file_name().to_string_lossy().into_owned();
                        children.push((child_name, child));
                    }
                }
                children.sort_by_key(|(name, _)| name.to_lowercase());
                for (child_name, _) in children {
                    let sub_slug = child_name.trim().to_string();
                    if !sub_slug.is_empty() && normalize_identifier(&sub_slug) != norm_self {
                        sub_skills_map.push((
                            sub_slug.clone(),
                            format!("references/{sub_slug}/SKILL.md"),
                        ));
                    }
                }
            }
        }
    }

    let mut merged_aliases: Vec<String> = Vec::new();
    let mut seen_alias: HashSet<String> = HashSet::new();
    seen_alias.insert(norm_self.clone());
    for candidate_alias in aliases
        .iter()
        .chain(consolidated_from.iter())
        .chain(sub_skills_map.iter().map(|(slug, _)| slug))
    {
        let norm_a = normalize_identifier(candidate_alias);
        if !norm_a.is_empty() && seen_alias.insert(norm_a) {
            merged_aliases.push(candidate_alias.clone());
        }
    }

    Ok(SkillRecord {
        skill_id,
        name,
        normalized_name: norm_self,
        description,
        tags,
        root_id: root_id.to_string(),
        relative_path: relative_path.to_string(),
        source_sha256: sha256_hex(raw),
        source_bytes: raw.len(),
        root_path: root_path.to_path_buf(),
        source_path: source_path.to_path_buf(),
        invariants: inv_obj,
        aliases: merged_aliases,
        related_skills,
        sub_skills: sub_skills_map,
        proof_contract: parsed_contract,
        proof_contract_error: contract_error,
        disable_model_invocation,
    })
}

// ---------------------------------------------------------------------------
// Path predicates
// ---------------------------------------------------------------------------

/// `os.path.commonpath((path, root)) == root` for resolved absolute paths.
pub fn is_within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// True for symlinks, Windows junctions, and other reparse points.
pub fn is_reparse_point(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn is_windows_symlink_reparse_point(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct Win32FindDataW {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        n_file_size_high: u32,
        n_file_size_low: u32,
        dw_reserved0: u32,
        dw_reserved1: u32,
        c_file_name: [u16; 260],
        c_alternate_file_name: [u16; 14],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn FindFirstFileW(
            lp_file_name: *const u16,
            lp_find_file_data: *mut Win32FindDataW,
        ) -> *mut std::ffi::c_void;
        fn FindClose(h_find_file: *mut std::ffi::c_void) -> i32;
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut data: Win32FindDataW = unsafe { std::mem::zeroed() };
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle.is_null() || handle as isize == -1 {
        return false;
    }
    unsafe {
        FindClose(handle);
    }
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    data.dw_reserved0 == IO_REPARSE_TAG_SYMLINK
}

/// Python `Path.is_symlink()`: on Windows this is true only for reparse points
/// with the symlink tag, NOT for directory junctions (Rust's
/// `FileType::is_symlink` also reports junctions, so classify explicitly).
fn is_symlink(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        is_windows_symlink_reparse_point(path)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn as_posix_relative(path: &Path, root: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) => rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

// ---------------------------------------------------------------------------
// Cross-root precedence
// ---------------------------------------------------------------------------

/// Resolve duplicate skill names across roots by configured root order.
///
/// The first configured root that indexes a name wins. Cross-root twins that
/// are byte-identical collapse as `alias_skipped`; divergent copies of the same
/// name are reported as `shadowed_by_root`. Same-name records INSIDE one root
/// remain ambiguous `duplicate_name` (handled later by `scan_catalog`).
///
/// `roots` order is the precedence order; `scan_catalog` passes the BTreeMap
/// order (sorted by root_id).
fn apply_cross_root_precedence(
    found: Vec<SkillRecord>,
    roots: &BTreeMap<String, PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<SkillRecord> {
    let priority: HashMap<&str, usize> = roots
        .keys()
        .enumerate()
        .map(|(index, root_id)| (root_id.as_str(), index))
        .collect();
    let mut same_root_twins: HashSet<String> = HashSet::new();
    let mut seen_per_root: HashMap<String, HashSet<String>> = HashMap::new();
    for skill in &found {
        let names_in_root = seen_per_root.entry(skill.root_id.clone()).or_default();
        if !names_in_root.insert(skill.normalized_name.clone()) {
            same_root_twins.insert(skill.normalized_name.clone());
        }
    }
    let fallback_priority = priority.len();
    let mut ordered = found;
    ordered.sort_by(|a, b| {
        let pa = priority.get(a.root_id.as_str()).copied().unwrap_or(fallback_priority);
        let pb = priority.get(b.root_id.as_str()).copied().unwrap_or(fallback_priority);
        pa.cmp(&pb)
            .then_with(|| a.normalized_name.cmp(&b.normalized_name))
            .then_with(|| a.root_id.cmp(&b.root_id))
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });
    let mut winners: HashMap<String, SkillRecord> = HashMap::new();
    let mut survivors: Vec<SkillRecord> = Vec::new();
    for skill in ordered {
        if same_root_twins.contains(&skill.normalized_name) {
            survivors.push(skill);
            continue;
        }
        match winners.get(&skill.normalized_name) {
            None => {
                winners.insert(skill.normalized_name.clone(), skill.clone());
                survivors.push(skill);
            }
            Some(current) => {
                let identical = skill.source_sha256 == current.source_sha256
                    && skill.source_bytes == current.source_bytes;
                diagnostics.push(Diagnostic::new(
                    if identical {
                        "alias_skipped"
                    } else {
                        "shadowed_by_root"
                    },
                    &skill.root_id,
                    &skill.relative_path,
                    &skill.name,
                ));
            }
        }
    }
    survivors
}

// ---------------------------------------------------------------------------
// Bundle hashing (used by the hub provenance layer)
// ---------------------------------------------------------------------------

/// Split a bundle file name the way `PurePosixPath(clean).parts` does after
/// replacing backslashes with `/`. Returns `None` when the path is unsafe
/// (empty, absolute, or containing `..`).
fn safe_bundle_parts(name: &str) -> Option<Vec<String>> {
    let clean = name.replace('\\', "/");
    if clean.is_empty() || clean.starts_with('/') {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for piece in clean.split('/') {
        if piece.is_empty() || piece == "." {
            continue;
        }
        if piece == ".." {
            return None;
        }
        parts.push(piece.to_string());
    }
    Some(parts)
}

fn bundle_candidate(folder: &Path, parts: &[String]) -> PathBuf {
    let mut candidate = folder.to_path_buf();
    for part in parts {
        candidate.push(part);
    }
    candidate
}

/// Newest mtime (ns since Unix epoch) across the bundle files; `None` when any
/// stat fails or a name is unsafe.
pub fn bundle_mtime_signature(folder: &Path, files: &[String]) -> Option<u64> {
    let mut newest: u64 = 0;
    for name in files {
        let parts = safe_bundle_parts(name)?;
        let candidate = bundle_candidate(folder, &parts);
        if is_symlink(&candidate) || !candidate.is_file() {
            return None;
        }
        let meta = fs::metadata(&candidate).ok()?;
        let modified = meta.modified().ok()?;
        let nanos = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        if nanos > newest {
            newest = nanos;
        }
    }
    Some(newest)
}

/// Hub-compatible bundle hash: sha256 over sorted `name\0content` pairs.
pub fn bundle_sha256(folder: &Path, files: &[String]) -> Option<String> {
    let mut names: Vec<String> = files.iter().map(|f| f.to_string()).collect();
    names.sort();
    let mut digest = Sha256::new();
    let mut total: usize = 0;
    for name in &names {
        let clean = name.replace('\\', "/");
        let parts = safe_bundle_parts(name)?;
        let candidate = bundle_candidate(folder, &parts);
        if is_symlink(&candidate) || !candidate.is_file() {
            return None;
        }
        let meta = fs::metadata(&candidate).ok()?;
        if meta.len() > HUB_BUNDLE_FILE_MAX_BYTES as u64 {
            return None;
        }
        let raw = fs::read(&candidate).ok()?;
        total += raw.len();
        if total > HUB_BUNDLE_TOTAL_MAX_BYTES {
            return None;
        }
        digest.update(clean.as_bytes());
        digest.update([0u8]);
        digest.update(&raw);
    }
    Some(hex_encode(&digest.finalize()))
}

// ---------------------------------------------------------------------------
// Hermes home / disabled skills / roots
// ---------------------------------------------------------------------------

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.trim().is_empty() {
                return PathBuf::from(profile);
            }
        }
        let drive = std::env::var("HOMEDRIVE").unwrap_or_default();
        let path = std::env::var("HOMEPATH").unwrap_or_default();
        if !drive.is_empty() || !path.is_empty() {
            return PathBuf::from(format!("{drive}{path}"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(".")
}

pub fn expanduser(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return home_dir();
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    path.to_path_buf()
}

fn resolve_path(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

/// Canonical path to the Hermes data directory (Python default `base_home=None`).
pub fn default_hermes_home() -> PathBuf {
    default_hermes_home_for(None)
}

/// `default_hermes_home(base_home)`.
pub fn default_hermes_home_for(base_home: Option<&Path>) -> PathBuf {
    if let Ok(configured) = std::env::var("HERMES_HOME") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return expanduser(Path::new(configured));
        }
    }
    if cfg!(windows) {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let local_app_data = local_app_data.trim();
            if !local_app_data.is_empty() {
                return PathBuf::from(local_app_data).join("hermes");
            }
        }
    }
    let home = match base_home {
        Some(base) => base.to_path_buf(),
        None => home_dir(),
    };
    home.join(".hermes")
}

fn trim_quotes(value: &str) -> &str {
    value.trim_matches(|c| c == '"' || c == '\'')
}

/// Normalized disabled skill names from Hermes `config.yaml`.
///
/// Python caches this by file mtime; the Rust port rescans each call
/// (correctness over cache).
pub fn load_disabled_skills(hermes_home: Option<&Path>) -> BTreeSet<String> {
    let h_home = match hermes_home {
        Some(path) => expanduser(path),
        None => default_hermes_home(),
    };
    let cfg_path = h_home.join("config.yaml");
    if !cfg_path.is_file() {
        return BTreeSet::new();
    }
    let Ok(bytes) = fs::read(&cfg_path) else {
        return BTreeSet::new();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return BTreeSet::new();
    };
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut in_skills = false;
    let mut in_disabled = false;
    for line in py_splitlines(&text) {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent == 0 {
            in_skills = line.trim_end() == "skills:";
            in_disabled = false;
            continue;
        }
        if !in_skills {
            continue;
        }
        let stripped = line.trim();
        if in_disabled {
            if let Some(rest) = stripped.strip_prefix('-') {
                let val = trim_quotes(rest.trim());
                if !val.is_empty() {
                    names.insert(normalize_identifier(val));
                }
            } else {
                in_disabled = false;
            }
        } else if let Some(rest) = stripped.strip_prefix("disabled:") {
            in_disabled = true;
            let inline = rest.trim();
            if inline.starts_with('[') && inline.ends_with(']') && inline.len() >= 2 {
                for raw in inline[1..inline.len() - 1].split(',') {
                    let val = trim_quotes(raw.trim());
                    if !val.is_empty() {
                        names.insert(normalize_identifier(val));
                    }
                }
            }
        }
    }
    let excluded = normalize_identifier("hermes-agent");
    names.remove(&excluded);
    names
}

/// One hub for every host: `~/.agents/skills` wins when it exists.
pub fn canonical_vault_root(base_home: Option<&Path>) -> PathBuf {
    let home = match base_home {
        None => {
            if let Ok(configured) = std::env::var("SKILL_PROOF_VAULT") {
                let configured = configured.trim();
                if !configured.is_empty() {
                    return expanduser(Path::new(configured));
                }
            }
            home_dir()
        }
        Some(base) => base.to_path_buf(),
    };
    let agents_root = home.join(".agents").join("skills");
    if agents_root.exists() {
        return agents_root;
    }
    home.join(".skill-proof").join("skills")
}

fn candidate_agent_roots(
    base_home: &Path,
    base_cwd: &Path,
    hermes_home: Option<&Path>,
    profile: Option<&str>,
    include_env_vault: bool,
) -> Vec<(String, PathBuf)> {
    let same_home_cwd = match (resolve_path(base_cwd), resolve_path(base_home)) {
        (Some(cwd), Some(home)) => cwd == home,
        _ => false,
    };
    let mut candidates: Vec<(String, PathBuf)> = if same_home_cwd {
        vec![
            ("agents".to_string(), base_home.join(".agents").join("skills")),
            (
                "project-agents".to_string(),
                base_cwd.join(".agents").join("skills"),
            ),
            (
                "project-claude".to_string(),
                base_cwd.join(".claude").join("skills"),
            ),
        ]
    } else {
        vec![
            (
                "project-agents".to_string(),
                base_cwd.join(".agents").join("skills"),
            ),
            (
                "project-claude".to_string(),
                base_cwd.join(".claude").join("skills"),
            ),
            ("agents".to_string(), base_home.join(".agents").join("skills")),
        ]
    };
    if let Some(profile) = profile.filter(|p| !p.is_empty()) {
        let mut profile_candidates: Vec<PathBuf> = Vec::new();
        match hermes_home {
            Some(hh) => {
                if !hh.to_string_lossy().trim().is_empty() {
                    profile_candidates.push(
                        expanduser(hh)
                            .join("profiles")
                            .join(profile)
                            .join("skills"),
                    );
                }
            }
            None => {
                let default_home = default_hermes_home_for(Some(base_home));
                profile_candidates.push(
                    default_home
                        .join("profiles")
                        .join(profile)
                        .join("skills"),
                );
                if default_home != base_home.join(".hermes") {
                    profile_candidates.push(
                        base_home
                            .join(".hermes")
                            .join("profiles")
                            .join(profile)
                            .join("skills"),
                    );
                }
            }
        }
        for p_cand in profile_candidates {
            candidates.insert(0, (format!("profile-{profile}"), p_cand));
        }
    }
    match hermes_home {
        Some(hh) => {
            if !hh.to_string_lossy().trim().is_empty() {
                candidates.push(("hermes".to_string(), expanduser(hh).join("skills")));
            }
        }
        None => {
            let h_home = default_hermes_home_for(Some(base_home));
            candidates.push(("hermes".to_string(), h_home.join("skills")));
            if h_home != base_home.join(".hermes") {
                candidates.push((
                    "hermes-home".to_string(),
                    base_home.join(".hermes").join("skills"),
                ));
            }
        }
    }
    let fixed: &[(&str, &[&str])] = &[
        ("claude", &[".claude", "skills"]),
        ("codex", &[".codex", "skills"]),
        ("gemini", &[".gemini", "skills"]),
        ("gemini-config", &[".gemini", "config", "skills"]),
        ("antigravity", &[".gemini", "antigravity", "skills"]),
        ("antigravity-cli", &[".gemini", "antigravity-cli", "skills"]),
        ("opencode", &[".config", "opencode", "skills"]),
        ("copilot", &[".copilot", "skills"]),
        ("cursor", &[".cursor", "skills"]),
        ("windsurf", &[".codeium", "windsurf", "skills"]),
        ("kilo", &[".kilo", "skills"]),
        ("qwen", &[".qwen", "skills"]),
        ("trae", &[".trae", "skills"]),
        ("void", &[".void", "skills"]),
        ("continue", &[".continue", "skills"]),
    ];
    for (root_id, parts) in fixed {
        let mut path = base_home.to_path_buf();
        for part in *parts {
            path.push(part);
        }
        candidates.push(((*root_id).to_string(), path));
    }
    candidates.push((
        "vault".to_string(),
        canonical_vault_root(if include_env_vault {
            None
        } else {
            Some(base_home)
        }),
    ));
    candidates
}

/// Existing skill roots across common agent ecosystems (id -> path), in
/// detection/precedence order (mirrors the Python dict's insertion order).
pub fn detect_agent_roots(
    home: Option<&Path>,
    cwd: Option<&Path>,
    hermes_home: Option<&Path>,
    profile: Option<&str>,
) -> Vec<(String, PathBuf)> {
    let base_home = match home {
        Some(path) => expanduser(path),
        None => home_dir(),
    };
    let base_cwd = match cwd {
        Some(path) => expanduser(path),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let candidates = candidate_agent_roots(
        &base_home,
        &base_cwd,
        hermes_home,
        profile,
        home.is_none(),
    );
    let mut detected: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    for (root_id, path) in candidates {
        if !path.is_dir() || is_symlink(&path) {
            continue;
        }
        let Some(resolved) = resolve_path(&path) else {
            continue;
        };
        let key = resolved.to_string_lossy().into_owned();
        if !seen_paths.insert(key) {
            continue;
        }
        detected.push((root_id, path));
    }
    detected
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedAlias {
    pub path: String,
    pub target: String,
    pub primary_root_id: String,
}

/// Client skill roots that resolve to an already-detected primary root (e.g. junctions).
pub fn detect_linked_aliases(
    home: Option<&Path>,
    cwd: Option<&Path>,
    hermes_home: Option<&Path>,
    profile: Option<&str>,
) -> Vec<(String, LinkedAlias)> {
    let base_home = match home {
        Some(path) => expanduser(path),
        None => home_dir(),
    };
    let base_cwd = match cwd {
        Some(path) => expanduser(path),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let candidates = candidate_agent_roots(&base_home, &base_cwd, hermes_home, profile, true);
    let mut seen_paths: HashMap<String, String> = HashMap::new();
    let mut aliases: Vec<(String, LinkedAlias)> = Vec::new();
    for (root_id, path) in candidates {
        if !path.is_dir() {
            continue;
        }
        let Some(resolved) = resolve_path(&path) else {
            continue;
        };
        let key = resolved.to_string_lossy().into_owned();
        match seen_paths.get(&key) {
            None => {
                if !is_symlink(&path) {
                    seen_paths.insert(key, root_id);
                }
            }
            Some(primary) => {
                aliases.push((
                    root_id.clone(),
                    LinkedAlias {
                        path: path.to_string_lossy().into_owned(),
                        target: key,
                        primary_root_id: primary.clone(),
                    },
                ));
            }
        }
    }
    aliases
}

fn is_ignored_dirname(dirname: &str) -> bool {
    EXCLUDED_DIRS.contains(&dirname) || dirname.starts_with('.') || dirname.starts_with('_')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSuggestion {
    pub path: String,
    pub skills: usize,
}

/// Recommend canonical root directories behind reparse-point facades.
pub fn suggest_roots_default(roots: Option<&BTreeMap<String, PathBuf>>) -> Vec<RootSuggestion> {
    suggest_roots(roots, 3)
}

/// `suggest_roots(roots, limit=...)`: read-only walk over the configured roots;
/// junction/symlink directories that directly own a SKILL.md are resolved and
/// their target parents grouped.
pub fn suggest_roots(
    roots: Option<&BTreeMap<String, PathBuf>>,
    limit: usize,
) -> Vec<RootSuggestion> {
    let Some(roots) = roots else {
        return Vec::new();
    };
    if roots.is_empty() {
        return Vec::new();
    }
    let mut configured: HashSet<String> = HashSet::new();
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut count_index: HashMap<String, usize> = HashMap::new();

    for (_root_id, raw_root) in roots {
        let root = expanduser(raw_root);
        let Some(resolved_root) = resolve_path(&root) else {
            continue;
        };
        configured.insert(resolved_root.to_string_lossy().into_owned());
        let mut stack: Vec<PathBuf> = vec![resolved_root.clone()];
        while let Some(current_path) = stack.pop() {
            let Ok(read_dir) = fs::read_dir(&current_path) else {
                continue;
            };
            let mut dirs: Vec<String> = Vec::new();
            let mut has_skill = false;
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(entry.file_name().to_string_lossy().into_owned());
                } else if entry.file_name().to_string_lossy() == "SKILL.md" {
                    has_skill = true;
                }
            }
            dirs.sort();
            let mut keep: Vec<String> = Vec::new();
            for dirname in dirs {
                let child = current_path.join(&dirname);
                if is_ignored_dirname(&dirname) {
                    continue;
                }
                if is_symlink(&child) {
                    continue;
                }
                if is_reparse_point(&child) {
                    let Ok(target) = fs::canonicalize(&child) else {
                        continue;
                    };
                    if target.join("SKILL.md").is_file() {
                        if let Some(parent) = target.parent() {
                            let key = parent.to_string_lossy().into_owned();
                            match count_index.get(&key) {
                                Some(&index) => counts[index].1 += 1,
                                None => {
                                    count_index.insert(key.clone(), counts.len());
                                    counts.push((key, 1));
                                }
                            }
                        }
                    }
                    continue;
                }
                keep.push(dirname);
            }
            if !has_skill {
                for dirname in keep {
                    stack.push(current_path.join(dirname));
                }
            }
        }
    }

    // Python Counter.most_common(): descending count, ties in first-seen order.
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    let mut suggestions: Vec<RootSuggestion> = Vec::new();
    for (parent, count) in counts {
        if configured.contains(&parent) {
            continue;
        }
        suggestions.push(RootSuggestion {
            path: parent,
            skills: count,
        });
        if suggestions.len() >= limit.max(1) {
            break;
        }
    }
    suggestions
}

// ---------------------------------------------------------------------------
// Catalog scan
// ---------------------------------------------------------------------------

/// Discover safe `SKILL.md` files with deterministic ordering.
///
/// Defaults: `max_skill_bytes = 262144`, disabled skills loaded from the Hermes
/// config (`load_disabled_skills(None)`). Root precedence is the `BTreeMap`
/// iteration order (sorted by root id).
pub fn scan_catalog(roots: &BTreeMap<String, PathBuf>) -> Catalog {
    scan_catalog_with(roots, DEFAULT_MAX_SKILL_BYTES, None)
}

/// Full-control `scan_catalog`. `disabled = None` loads disabled names from the
/// Hermes config; `Some(set)` uses (and re-normalizes) the given set.
pub fn scan_catalog_with(
    roots: &BTreeMap<String, PathBuf>,
    max_skill_bytes: usize,
    disabled: Option<&BTreeSet<String>>,
) -> Catalog {
    assert!(
        max_skill_bytes >= 1,
        "max_skill_bytes must be a positive integer"
    );

    let mut found: Vec<SkillRecord> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let disabled_set: BTreeSet<String> = match disabled {
        None => load_disabled_skills(None),
        Some(set) => normalize_identifiers(set.iter()),
    };

    let mut all_resolved_roots: Vec<PathBuf> = Vec::new();
    for raw_root in roots.values() {
        if let Some(resolved) = resolve_path(&expanduser(raw_root)) {
            if resolved.is_dir() {
                all_resolved_roots.push(resolved);
            }
        }
    }

    for (raw_root_id, raw_root) in roots {
        let root_id = raw_root_id.trim();
        assert!(!root_id.is_empty(), "root id must not be empty");
        let root = expanduser(raw_root);
        if is_symlink(&root) {
            diagnostics.push(Diagnostic::new("unsafe_root", root_id, "", ""));
            continue;
        }
        let Some(resolved_root) = resolve_path(&root) else {
            diagnostics.push(Diagnostic::new("missing_root", root_id, "", ""));
            continue;
        };
        if !resolved_root.is_dir() {
            diagnostics.push(Diagnostic::new("invalid_root", root_id, "", ""));
            continue;
        }
        scan_root(
            root_id,
            &resolved_root,
            &resolved_root,
            &all_resolved_roots,
            max_skill_bytes,
            &mut found,
            &mut diagnostics,
        );
    }

    let mut found = apply_cross_root_precedence(found, roots, &mut diagnostics);
    if !disabled_set.is_empty() {
        found.retain(|skill| !disabled_set.contains(&skill.normalized_name));
    }
    found.sort_by(|a, b| {
        a.normalized_name
            .cmp(&b.normalized_name)
            .then_with(|| a.root_id.cmp(&b.root_id))
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for skill in &found {
        *name_counts.entry(skill.normalized_name.clone()).or_insert(0) += 1;
    }
    for skill in &found {
        if name_counts.get(&skill.normalized_name).copied().unwrap_or(0) > 1 {
            diagnostics.push(Diagnostic::new(
                "duplicate_name",
                &skill.root_id,
                &skill.relative_path,
                &skill.name,
            ));
        }
    }
    diagnostics.sort_by(|a, b| {
        a.code
            .cmp(&b.code)
            .then_with(|| a.root_id.cmp(&b.root_id))
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.detail.cmp(&b.detail))
    });

    let mut payload: Vec<Value> = Vec::new();
    for skill in &found {
        let mut obj: BTreeMap<&str, Value> = BTreeMap::new();
        obj.insert("id", Value::String(skill.skill_id.clone()));
        obj.insert("name", Value::String(skill.normalized_name.clone()));
        obj.insert("description", Value::String(skill.description.clone()));
        obj.insert(
            "tags",
            Value::Array(skill.tags.iter().cloned().map(Value::String).collect()),
        );
        obj.insert(
            "aliases",
            Value::Array(skill.aliases.iter().cloned().map(Value::String).collect()),
        );
        obj.insert("root", Value::String(skill.root_id.clone()));
        obj.insert("path", Value::String(skill.relative_path.clone()));
        obj.insert("sha256", Value::String(skill.source_sha256.clone()));
        let map: serde_json::Map<String, Value> = obj
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        payload.push(Value::Object(map));
    }
    let payload_json = serde_json::to_string(&payload).expect("catalog payload serializes");
    let catalog_hash = sha256_hex(payload_json.as_bytes());

    Catalog {
        skills: found,
        diagnostics,
        catalog_hash,
    }
}

fn scan_root(
    root_id: &str,
    current_dir: &Path,
    root_base: &Path,
    all_resolved_roots: &[PathBuf],
    max_skill_bytes: usize,
    found: &mut Vec<SkillRecord>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Ok(read_dir) = fs::read_dir(current_dir) else {
        return;
    };
    let mut dirs: Vec<String> = Vec::new();
    let mut has_skill_file = false;
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            dirs.push(entry.file_name().to_string_lossy().into_owned());
        } else if entry.file_name().to_string_lossy() == "SKILL.md" {
            has_skill_file = true;
        }
    }
    dirs.sort();

    let mut safe_dirs: Vec<String> = Vec::new();
    for dirname in &dirs {
        let child = current_dir.join(dirname);
        let relative = as_posix_relative(&child, root_base);
        if is_ignored_dirname(dirname) {
            continue;
        }
        if is_symlink(&child) {
            diagnostics.push(Diagnostic::new("unsafe_symlink", root_id, &relative, ""));
            continue;
        }
        if is_reparse_point(&child) {
            if let Ok(resolved_child) = fs::canonicalize(&child) {
                if all_resolved_roots
                    .iter()
                    .any(|r| is_within(&resolved_child, r))
                {
                    continue;
                }
            }
            diagnostics.push(Diagnostic::new("unsafe_reparse", root_id, &relative, ""));
            continue;
        }
        safe_dirs.push(dirname.clone());
    }

    if !has_skill_file {
        for dirname in safe_dirs {
            scan_root(
                root_id,
                &current_dir.join(dirname),
                root_base,
                all_resolved_roots,
                max_skill_bytes,
                found,
                diagnostics,
            );
        }
        return;
    }

    // A skill directory owns all nested support files.
    let skill_path = current_dir.join("SKILL.md");
    let relative_path = as_posix_relative(&skill_path, root_base);
    if is_symlink(&skill_path) {
        diagnostics.push(Diagnostic::new(
            "unsafe_symlink",
            root_id,
            &relative_path,
            "",
        ));
        return;
    }
    let Ok(resolved_skill) = fs::canonicalize(&skill_path) else {
        diagnostics.push(Diagnostic::new(
            "unreadable_skill",
            root_id,
            &relative_path,
            "",
        ));
        return;
    };
    if !is_within(&resolved_skill, root_base) || !resolved_skill.is_file() {
        diagnostics.push(Diagnostic::new("unsafe_path", root_id, &relative_path, ""));
        return;
    }
    if fs::metadata(&resolved_skill).is_err() {
        diagnostics.push(Diagnostic::new(
            "unreadable_skill",
            root_id,
            &relative_path,
            "",
        ));
        return;
    }
    let mut raw: Vec<u8> = Vec::new();
    let read_result = fs::File::open(&resolved_skill).and_then(|file| {
        file.take((max_skill_bytes as u64).saturating_add(1))
            .read_to_end(&mut raw)
    });
    if read_result.is_err() {
        diagnostics.push(Diagnostic::new(
            "unreadable_skill",
            root_id,
            &relative_path,
            "",
        ));
        return;
    }
    if raw.len() > max_skill_bytes {
        diagnostics.push(Diagnostic::new(
            "skill_too_large",
            root_id,
            &relative_path,
            "",
        ));
        return;
    }
    match parse_skill(
        &raw,
        root_id,
        &relative_path,
        root_base,
        &skill_path,
    ) {
        Ok(parsed) => {
            if let Some(err) = &parsed.proof_contract_error {
                if !err.is_empty() {
                    diagnostics.push(Diagnostic::new(
                        "contract_parse_failed",
                        &parsed.root_id,
                        &parsed.relative_path,
                        err,
                    ));
                }
            }
            let text = String::from_utf8_lossy(&raw);
            if !find_stub_markers(&text).is_empty() {
                diagnostics.push(Diagnostic::new(
                    "stub_corrupted",
                    root_id,
                    &relative_path,
                    &parsed.name,
                ));
            }
            found.push(parsed);
        }
        Err(exc) => {
            diagnostics.push(Diagnostic::new(
                &exc.code,
                root_id,
                &relative_path,
                &exc.detail,
            ));
        }
    }
}

/// Resolve a consolidated/sub-skill alias to its owning hub skill and optional ref path.
pub fn catalog_by_alias(catalog: &Catalog, name: &str) -> Vec<(SkillRecord, Option<String>)> {
    let wanted = normalize_identifier(name);
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<(SkillRecord, Option<String>)> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for skill in &catalog.skills {
        if seen_ids.contains(&skill.skill_id) {
            continue;
        }
        let mut ref_hit: Option<String> = None;
        let mut matched = false;
        for (sub_slug, rel_ref) in &skill.sub_skills {
            if normalize_identifier(sub_slug) == wanted {
                matched = true;
                ref_hit = Some(rel_ref.clone());
                break;
            }
        }
        if !matched {
            for alias in &skill.aliases {
                if normalize_identifier(alias) == wanted {
                    matched = true;
                    break;
                }
            }
        }
        if matched {
            seen_ids.insert(skill.skill_id.clone());
            matches.push((skill.clone(), ref_hit));
        }
    }
    matches
}

// ---------------------------------------------------------------------------
// Explicit skill names
// ---------------------------------------------------------------------------

/// Extract only unambiguous, explicit skill syntax from a user query.
///
/// `known_names = None` mirrors Python's default (`known_names=None`).
pub fn extract_explicit_skill_names(
    query: &str,
    known_names: Option<&[String]>,
) -> Vec<String> {
    let text: String = query.nfkc().collect();
    let known: Option<BTreeSet<String>> = known_names
        .map(|names| normalize_identifiers(names.iter().map(|s| s.as_str())));
    let identifier = r"([A-Za-z0-9][A-Za-z0-9._:-]{0,127})";
    let patterns_src = [
        format!(r"\${identifier}"),
        format!(
            r#"(?i)\b(?:use|using|load)\s+(?:the\s+)?skills?\s+[`"']?{identifier}"#
        ),
        format!(r#"(?i)(?:ใช้|โหลด)\s*(?:skill|สกิล)\s*[`"']?{identifier}"#),
        format!(r#"(?i)(?:skill|สกิล)\s*[:=]\s*[`"']?{identifier}"#),
    ];
    let patterns: Vec<Regex> = patterns_src
        .iter()
        .map(|src| Regex::new(src).unwrap())
        .collect();
    let continuation = Regex::new(&format!(
        r#"(?i)\s*[`"']?\s*(?:,|\band\b|กับ|และ)\s*(?:skills?\s+|สกิล\s*)?[`"']?{identifier}"#
    ))
    .unwrap();
    let plugin_follow = Regex::new(r"(?i)\A\s+plugin\b").unwrap();

    let mut seen: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    for (index, pattern) in patterns.iter().enumerate() {
        for caps in pattern.captures_iter(&text) {
            let whole = caps.get(0).unwrap();
            let initial = caps.get(1).unwrap();
            if (index == 1 || index == 2)
                && plugin_follow.is_match(&text[whole.end()..])
            {
                continue;
            }
            let mut spans: Vec<(usize, usize)> = vec![(initial.start(), initial.end())];
            let mut tail = whole.end();
            while index != 0 {
                let Some(extra) = continuation.captures_at(&text, tail) else {
                    break;
                };
                let extra_group = extra.get(1).unwrap();
                if let Some(known_set) = &known {
                    let candidate = rstrip_name(extra_group.as_str());
                    if !known_set.contains(&normalize_identifier(candidate)) {
                        break;
                    }
                }
                let extra_whole = extra.get(0).unwrap();
                spans.push((extra_group.start(), extra_group.end()));
                tail = extra_whole.end();
            }
            for (start, end) in spans {
                let name = rstrip_name(&text[start..end]);
                let normalized = normalize_identifier(name);
                if !normalized.is_empty() && seen.insert(normalized) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

fn rstrip_name(value: &str) -> &str {
    value.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'))
}

// ---------------------------------------------------------------------------
// Text predicates shared with ranking / dialogue
// ---------------------------------------------------------------------------

/// True when `character` is Thai/Lao/Myanmar/Khmer.
pub fn is_sea_spaceless_character(character: char) -> bool {
    let code = character as u32;
    SPACELESS_RANGES[..SEA_RANGE_COUNT]
        .iter()
        .any(|&(lo, hi)| lo <= code && code <= hi)
}

/// True when `character` belongs to any spaceless script (Thai, CJK, Hangul, ...).
pub fn is_spaceless_character(character: char) -> bool {
    let code = character as u32;
    SPACELESS_RANGES
        .iter()
        .any(|&(lo, hi)| lo <= code && code <= hi)
}

/// Keep only spaceless-script characters, in order.
pub fn spaceless_only(value: &str) -> String {
    if value.is_ascii() {
        return String::new();
    }
    value
        .chars()
        .filter(|c| is_spaceless_character(*c))
        .collect()
}

/// True when the text contains a Thai/Lao/Myanmar/Khmer character.
pub fn has_sea_spaceless(value: &str) -> bool {
    if value.is_ascii() {
        return false;
    }
    value.chars().any(is_sea_spaceless_character)
}

/// True when the text contains any spaceless-script character.
pub fn contains_spaceless_script(value: &str) -> bool {
    if value.is_ascii() {
        return false;
    }
    value.chars().any(is_spaceless_character)
}

/// Identifier boundary pattern.
///
/// Python uses lookarounds (`(?<![\w-])id(?![\w-])`), which the `regex` crate
/// does not support; this equivalent pattern consumes the boundary characters
/// instead. Use [`identifier_in_query`] for the exact Python boolean semantics
/// (the match span is wider here, but `is_match` is equivalent for searches).
pub fn identifier_pattern(normalized_identifier: &str) -> Regex {
    let escaped = regex::escape(normalized_identifier);
    Regex::new(&format!(
        r"(?:\A|[^\w-]){escaped}(?:\z|[^\w-])"
    ))
    .unwrap()
}

/// True when `identifier` occurs in `query` on word/hyphen boundaries.
pub fn identifier_in_query(identifier: &str, query: &str, norm_query: Option<&str>) -> bool {
    let norm_id = normalize_identifier(identifier);
    let norm_q = match norm_query {
        Some(q) => q.to_string(),
        None => normalize_identifier(query),
    };
    if norm_id.is_empty() || !norm_q.contains(&norm_id) {
        return false;
    }
    identifier_pattern(&norm_id).is_match(&norm_q)
}

/// True when `shorter` occurs in `longer` as a complete token span.
///
/// Spaceless scripts (Thai, CJK, ...) keep raw substring matching; anything
/// else must match on token boundaries so "ui" never fires inside "build".
pub fn phrase_present(shorter: &str, longer: &str) -> bool {
    if shorter.is_empty() || !longer.contains(shorter) {
        return false;
    }
    if !shorter.contains(' ') && !longer.contains(' ') && contains_spaceless_script(longer) {
        return true;
    }
    let escaped = regex::escape(shorter);
    let pattern = Regex::new(&format!(r"(?:\A|[^\w]){escaped}(?:\z|[^\w])")).unwrap();
    pattern.is_match(longer)
}

// ---------------------------------------------------------------------------
// Stub markers
// ---------------------------------------------------------------------------

/// Return concrete persisted compression stub markers outside inline backticks.
pub fn find_stub_markers(text: &str) -> Vec<String> {
    if text.is_empty()
        || (!text.contains("[tt:") && !text.contains("[@#") && !text.contains("[..."))
    {
        return Vec::new();
    }
    let mut hits: Vec<String> = Vec::new();
    for line in py_splitlines(text) {
        if !line.contains("[tt:") && !line.contains("[@#") && !line.contains("[...") {
            continue;
        }
        let cleaned = STUB_INLINE_BACKTICK_RE.replace_all(line, "");
        for pattern in PERSISTED_STUB_PATTERNS.iter() {
            if let Some(m) = pattern.find(&cleaned) {
                hits.push(truncate_chars(m.as_str(), 140));
                break;
            }
        }
    }
    hits
}

// ---------------------------------------------------------------------------
// Prerequisites / diagnostics / plugin config
// ---------------------------------------------------------------------------

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

/// Minimal `shutil.which`: respects PATH and, on Windows, PATHEXT.
fn which(binary: &str) -> Option<PathBuf> {
    if binary.is_empty() {
        return None;
    }
    #[cfg(windows)]
    let names: Vec<String> = {
        let pathext =
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let exts: Vec<String> = pathext
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(|ext| ext.to_string())
            .collect();
        let lower = binary.to_lowercase();
        if exts
            .iter()
            .any(|ext| lower.ends_with(&ext.to_lowercase()))
        {
            vec![binary.to_string()]
        } else {
            exts.iter().map(|ext| format!("{binary}{ext}")).collect()
        }
    };
    #[cfg(not(windows))]
    let names: Vec<String> = vec![binary.to_string()];

    let has_sep = binary.contains('/') || (cfg!(windows) && binary.contains('\\'));
    if has_sep {
        for name in &names {
            let candidate = PathBuf::from(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in &names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Check if all prerequisites (binaries, tools) are satisfied before execution.
pub fn check_prerequisites(
    skill: &SkillRecord,
    available_tools: Option<&[String]>,
) -> (bool, Vec<String>) {
    let mut missing: Vec<String> = Vec::new();
    for binary in &skill.invariants.required_binaries {
        if which(binary).is_none() {
            missing.push(format!("binary:{binary}"));
        }
    }
    if let Some(tools) = available_tools {
        let avail_norm: HashSet<String> = tools
            .iter()
            .map(|t| normalize_identifier(t))
            .collect();
        for tool in &skill.invariants.required_tools {
            if !avail_norm.contains(&normalize_identifier(tool)) {
                missing.push(format!("tool:{tool}"));
            }
        }
    }
    (missing.is_empty(), missing)
}

/// Order diagnostics so critical errors and drift appear before benign aliases.
pub fn prioritize_diagnostics(diagnostics: &[Diagnostic]) -> Vec<Diagnostic> {
    fn rank(item: &Diagnostic) -> (u8, &str, &str, &str) {
        let prio = match item.code.as_str() {
            "stub_corrupted" => 0,
            "shadowed_by_root" => 1,
            "invalid_utf8"
            | "unreadable_file"
            | "unreadable_skill"
            | "invalid_frontmatter"
            | "contract_parse_failed"
            | "unsafe_symlink"
            | "unsafe_reparse"
            | "skill_too_large" => 2,
            "alias_skipped" => 9,
            _ => 5,
        };
        (
            prio,
            item.code.as_str(),
            item.root_id.as_str(),
            item.relative_path.as_str(),
        )
    }
    let mut sorted = diagnostics.to_vec();
    sorted.sort_by(|a, b| rank(a).cmp(&rank(b)));
    sorted
}

fn decode_utf8_ignore(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(err) => {
                let valid = err.valid_up_to();
                out.push_str(std::str::from_utf8(&rest[..valid]).unwrap());
                let skip = err.error_len().unwrap_or(rest.len() - valid);
                rest = &rest[valid + skip..];
                if rest.is_empty() {
                    break;
                }
            }
        }
    }
    out
}

/// Read a scalar key scoped under `plugins -> entries -> <plugin> -> settings`.
pub fn read_hermes_plugin_setting(
    cfg_path: &Path,
    plugin_name: &str,
    key: &str,
) -> Option<String> {
    let path = expanduser(cfg_path);
    if !path.is_file() {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let text = decode_utf8_ignore(&bytes);
    let path_keys = ["plugins", "entries", plugin_name, "settings"];
    let mut depth: usize = 0;
    let mut parent_indents: Vec<i64> = vec![-1];

    for line in py_splitlines(&text) {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let indent = (line.len() - line.trim_start_matches(' ').len()) as i64;
        while depth > 0 && indent <= parent_indents[depth] {
            depth -= 1;
            parent_indents.pop();
        }
        if depth < path_keys.len() {
            let target_prefix = format!("{}:", path_keys[depth]);
            if stripped.starts_with(&target_prefix)
                && (stripped.len() == target_prefix.len()
                    || stripped[target_prefix.len()..]
                        .chars()
                        .next()
                        .map(|c| c.is_whitespace())
                        .unwrap_or(false))
            {
                if indent > *parent_indents.last().unwrap() {
                    depth += 1;
                    parent_indents.push(indent);
                }
            }
            continue;
        }
        if let Some((k_part, v_part)) = stripped.split_once(':') {
            if k_part.trim() == key {
                let val = v_part
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'');
                return Some(val.to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Hashing helpers
// ---------------------------------------------------------------------------

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}
