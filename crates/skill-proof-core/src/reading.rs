//! Progressive, deterministic reads for Markdown skill documents.
//!
//! Port of `skill_proof/reading.py`. `markdown_outline` returns Markdown
//! headings and top-level list items, excluding prose and fenced code;
//! `read_skill` resolves one catalog entry and returns its full text or its
//! outline.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::catalog::{
    normalize_identifier, scan_catalog_with, DEFAULT_MAX_SKILL_BYTES,
};
use crate::pycompat::py_splitlines;

static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#{1,6}\s+\S").expect("heading regex"));
static LIST_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\d+[.)]|[-*+])\s+\S").expect("list item regex"));

/// Return Markdown headings and top-level list items, excluding prose/code.
pub fn markdown_outline(text: &str, max_line_chars: usize) -> Vec<String> {
    let mut lines: Vec<&str> = py_splitlines(text);
    if lines.first().map(|line| line.trim() == "---").unwrap_or(false) {
        for index in 1..lines.len() {
            let trimmed = lines[index].trim();
            if trimmed == "---" || trimmed == "..." {
                lines = lines[index + 1..].to_vec();
                break;
            }
        }
    }

    let mut outline: Vec<String> = Vec::new();
    let mut fence: Option<String> = None;
    let mut fallback = String::new();
    for raw in lines {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(active) = fence.as_ref() {
            if line.starts_with(active.as_str()) {
                fence = None;
            }
            continue;
        }
        if line.starts_with("```") || line.starts_with("~~~") {
            fence = Some(line.chars().take(3).collect());
            continue;
        }
        if fallback.is_empty() {
            fallback = line.to_string();
        }
        if HEADING.is_match(line) || LIST_ITEM.is_match(line) {
            let mut item = line.to_string();
            if item.chars().count() > max_line_chars {
                let keep = max_line_chars.saturating_sub(3);
                let head: String = item.chars().take(keep).collect();
                item = format!("{}...", head.trim_end());
            }
            outline.push(item);
        }
    }
    if !outline.is_empty() {
        return outline;
    }
    if !fallback.is_empty() {
        return vec![fallback.chars().take(max_line_chars).collect()];
    }
    Vec::new()
}

/// `markdown_outline(text)` with the Python default `max_line_chars=160`.
pub fn markdown_outline_default(text: &str) -> Vec<String> {
    markdown_outline(text, 160)
}

/// Read a skill document by name at `level` (`"full"` or `"outline"`).
///
/// Error strings mirror the Python `ValueError` messages.
pub fn read_skill(
    name: &str,
    roots: &BTreeMap<String, PathBuf>,
    level: &str,
) -> Result<Map<String, Value>, String> {
    if name.trim().is_empty() {
        return Err("name must be a non-empty string".to_string());
    }
    if level != "full" && level != "outline" {
        return Err("level must be 'full' or 'outline'".to_string());
    }

    let catalog = scan_catalog_with(roots, DEFAULT_MAX_SKILL_BYTES, None);
    let matches = catalog.by_name(name.trim(), normalize_identifier);
    if matches.is_empty() {
        return Err(format!("Skill '{}' not found in catalog", name));
    }
    if matches.len() > 1 {
        return Err(format!("Skill '{}' is ambiguous in catalog", name));
    }

    let skill = matches[0];
    // Python's Path.read_text uses universal-newline translation (CRLF/CR -> LF).
    let content = std::fs::read_to_string(&skill.source_path)
        .map_err(|exc| exc.to_string())?
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut result = Map::new();
    result.insert("name".to_string(), json!(skill.name));
    result.insert(
        "source_path".to_string(),
        json!(skill.source_path.to_string_lossy().trim_start_matches(r"\\?\")),
    );
    if level == "outline" {
        result.insert(
            "content".to_string(),
            json!(markdown_outline_default(&content).join("\n")),
        );
        result.insert("level".to_string(), json!("outline"));
    } else {
        result.insert("content".to_string(), json!(content));
    }
    Ok(result)
}
