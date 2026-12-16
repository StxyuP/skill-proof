//! Compliance layer: guard results and the turn-policy store.
//!
//! Port of `skill_proof/_compliance.py`. `default_hermes_home` is a small
//! private copy of `_catalog.default_hermes_home` until `catalog.rs` exposes
//! the shared helper.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::pycompat::{py_splitlines, py_truthy, str_or_empty};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardResult {
    pub allowed: bool,
    pub reason: String,
    #[serde(default)]
    pub message: String,
}

impl GuardResult {
    pub fn new(allowed: bool, reason: &str) -> GuardResult {
        GuardResult {
            allowed,
            reason: reason.to_string(),
            message: String::new(),
        }
    }

    pub fn with_message(allowed: bool, reason: &str, message: &str) -> GuardResult {
        GuardResult {
            allowed,
            reason: reason.to_string(),
            message: message.to_string(),
        }
    }
}

/// Structural seam for reading/writing the active turn state.
pub trait PolicyStore {
    fn read(&self) -> Map<String, Value>;
    fn write(&mut self, state: &Map<String, Value>);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePolicyStore {
    pub path: PathBuf,
}

impl FilePolicyStore {
    pub fn new(path: impl Into<PathBuf>) -> FilePolicyStore {
        FilePolicyStore { path: path.into() }
    }
}

fn random_hex8() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{:08x}", (mixed & 0xFFFF_FFFF) as u32)
}

/// Atomic-ish write with a temp sibling and retry-on-PermissionDenied,
/// fail-open like the Python implementation (advisory state must never break
/// a turn).
fn write_policy_file(path: &Path, payload: &str) {
    let mut tmp: Option<PathBuf> = None;
    let result: std::io::Result<()> = (|| {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let suffix = format!(".{}.{}.tmp", std::process::id(), random_hex8());
        let mut name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(&suffix);
        let tmp_path = path.with_file_name(name);
        tmp = Some(tmp_path.clone());
        std::fs::write(&tmp_path, payload)?;
        for attempt in 0..5 {
            match std::fs::rename(&tmp_path, path) {
                Ok(()) => {
                    tmp = None;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    if attempt == 4 {
                        let _ = std::fs::write(path, payload);
                        break;
                    }
                    let secs = 0.02 * 2f64.powi(attempt);
                    std::thread::sleep(Duration::from_secs_f64(secs));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    })();
    if result.is_err() {
        // fail-open: advisory state must never break a turn
    }
    if let Some(tmp_path) = tmp {
        let _ = std::fs::remove_file(tmp_path);
    }
}

impl PolicyStore for FilePolicyStore {
    fn read(&self) -> Map<String, Value> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }

    fn write(&mut self, state: &Map<String, Value>) {
        let Ok(payload) = serde_json::to_string(state) else {
            return;
        };
        write_policy_file(&self.path, &payload);
    }
}

/// In-memory seam implementation for tests and embedders.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InMemoryPolicyStore {
    pub state: Map<String, Value>,
}

impl InMemoryPolicyStore {
    pub fn new() -> InMemoryPolicyStore {
        InMemoryPolicyStore::default()
    }

    pub fn with_state(state: Map<String, Value>) -> InMemoryPolicyStore {
        InMemoryPolicyStore { state }
    }
}

impl PolicyStore for InMemoryPolicyStore {
    fn read(&self) -> Map<String, Value> {
        self.state.clone()
    }

    fn write(&mut self, state: &Map<String, Value>) {
        self.state = state.clone();
    }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(v) = std::env::var_os("USERPROFILE") {
            if !v.is_empty() {
                return Some(PathBuf::from(v));
            }
        }
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn expanduser(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\"))
    {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
        return PathBuf::from(path);
    }
    PathBuf::from(path)
}

/// Private copy of `_catalog.default_hermes_home` until `catalog.rs` exports it.
fn default_hermes_home() -> PathBuf {
    if let Ok(configured) = std::env::var("HERMES_HOME") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            return expanduser(trimmed);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let trimmed = local.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("hermes");
            }
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".hermes")
}

/// `<hermes home>/plugin-data/skill-proof/active_turn.json`.
pub fn default_policy_store() -> FilePolicyStore {
    FilePolicyStore::new(
        default_hermes_home()
            .join("plugin-data")
            .join("skill-proof")
            .join("active_turn.json"),
    )
}

/// Read a `skill-proof.audit.v1` JSONL file: (records, corrupt_line_count).
pub fn read_audit_records(path: &Path) -> (Vec<Map<String, Value>>, usize) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (Vec::new(), 0);
    };
    let mut records: Vec<Map<String, Value>> = Vec::new();
    let mut corrupt = 0usize;
    for line in py_splitlines(&text) {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(item)) => {
                if item.get("schema").and_then(|v| v.as_str()) == Some("skill-proof.audit.v1")
                {
                    records.push(item);
                }
            }
            Ok(_) => {}
            Err(_) => corrupt += 1,
        }
    }
    (records, corrupt)
}

fn round_py(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{:.*}", digits, value)
        .parse::<f64>()
        .unwrap_or(value)
}

/// Python `str(value)` including list/dict repr for nested containers.
fn py_display(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        py_repr(&Value::String(k.clone())),
                        py_repr(v)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => {
            if s.contains('\'') && !s.contains('"') {
                format!(
                    "\"{}\"",
                    s.replace('\\', "\\\\").replace('\n', "\\n")
                )
            } else {
                format!(
                    "'{}'",
                    s.replace('\\', "\\\\")
                        .replace('\'', "\\'")
                        .replace('\n', "\\n")
                )
            }
        }
        other => py_display(other),
    }
}

/// Deterministic threshold/synonym suggestions from audit records.
///
/// Advisory only: it never mutates config and never writes the log.
pub fn calibrate_audit(
    records: &[Map<String, Value>],
    min_score: f64,
    min_margin: f64,
    path: &str,
    corrupt: usize,
) -> Value {
    let total = records.len();
    let mut status_counts: HashMap<String, usize> = HashMap::new();
    for row in records {
        let raw = str_or_empty(row.get("status"));
        let key = if raw.is_empty() {
            "unknown".to_string()
        } else {
            raw
        };
        *status_counts.entry(key).or_insert(0) += 1;
    }
    let overrides: Vec<&Map<String, Value>> = records
        .iter()
        .filter(|row| row.get("override_loaded").map(py_truthy).unwrap_or(false))
        .collect();
    let mut scores: Vec<f64> = Vec::new();
    for row in records {
        if let Some(Value::Number(n)) = row.get("score") {
            if let Some(f) = n.as_f64() {
                scores.push(f);
            }
        }
    }

    let no_match = *status_counts.get("no_match").unwrap_or(&0);
    let ambiguous = *status_counts.get("ambiguous").unwrap_or(&0);
    let miss_ratio = if total > 0 {
        no_match as f64 / total as f64
    } else {
        0.0
    };
    let ambiguous_ratio = if total > 0 {
        ambiguous as f64 / total as f64
    } else {
        0.0
    };

    let mut suggestions: Vec<Value> = Vec::new();
    if miss_ratio >= 0.35 && min_score > 0.10 {
        let suggested = round_py((min_score - 0.04).max(0.10), 2);
        suggestions.push(json!({
            "setting": "min_score",
            "current": min_score,
            "suggested": suggested,
            "reason": format!(
                "{:.0}% of audited turns ended no_match; a lower threshold recovers near-threshold hits.",
                miss_ratio * 100.0
            ),
        }));
    }
    if ambiguous_ratio >= 0.20 && min_margin > 0.0 {
        let suggested = round_py((min_margin - 0.02).max(0.0), 2);
        suggestions.push(json!({
            "setting": "min_margin",
            "current": min_margin,
            "suggested": suggested,
            "reason": format!(
                "{:.0}% of audited turns were ambiguous; a smaller margin lets the lexical winner through after candidate review.",
                ambiguous_ratio * 100.0
            ),
        }));
    }
    if overrides.len() >= 3 {
        let mut order: Vec<String> = Vec::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for row in &overrides {
            let name = match row.get("override_loaded") {
                Some(v) => py_display(v),
                None => "None".to_string(),
            };
            if !counts.contains_key(&name) {
                order.push(name.clone());
            }
            *counts.entry(name).or_insert(0) += 1;
        }
        let mut pairs: Vec<(String, usize)> = order
            .into_iter()
            .map(|name| {
                let count = *counts.get(&name).unwrap_or(&0);
                (name, count)
            })
            .collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1));
        let top: Vec<Value> = pairs
            .into_iter()
            .take(5)
            .map(|(name, _)| Value::String(name))
            .collect();
        suggestions.push(json!({
            "setting": "synonyms",
            "current": Value::Null,
            "suggested": top,
            "reason": format!(
                "{} turns loaded a different skill than was selected; map those names as synonyms or aliases.",
                overrides.len()
            ),
        }));
    }

    let median_selected_score = if scores.is_empty() {
        Value::Null
    } else {
        let mut sorted = scores.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = sorted.len();
        let med = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        };
        json!(round_py(med, 3))
    };

    let mut status_pairs: Vec<(String, usize)> = status_counts.into_iter().collect();
    status_pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut by_status = Map::new();
    for (key, count) in status_pairs {
        by_status.insert(key, json!(count));
    }

    let mut payload = Map::new();
    payload.insert("path".to_string(), Value::String(path.to_string()));
    payload.insert("turns".to_string(), json!(total));
    payload.insert("corrupt".to_string(), json!(corrupt));
    payload.insert("by_status".to_string(), Value::Object(by_status));
    payload.insert("median_selected_score".to_string(), median_selected_score);
    payload.insert("overrides".to_string(), json!(overrides.len()));
    payload.insert("suggestions".to_string(), Value::Array(suggestions));
    Value::Object(payload)
}

/// `calibrate_audit` with the Python defaults `path=""` and `corrupt=0`.
pub fn calibrate_audit_default(
    records: &[Map<String, Value>],
    min_score: f64,
    min_margin: f64,
) -> Value {
    calibrate_audit(records, min_score, min_margin, "", 0)
}

/// Human-readable rendering of `calibrate_audit` output.
pub fn format_calibrate(payload: &Map<String, Value>) -> String {
    let turns = match payload.get("turns") {
        Some(v) => py_display(v),
        None => "0".to_string(),
    };
    let mut lines = vec![format!("Skill Proof calibration over {turns} audited turns")];
    if let Some(Value::Object(by_status)) = payload.get("by_status") {
        if !by_status.is_empty() {
            let parts: Vec<String> = by_status
                .iter()
                .map(|(key, value)| format!("{key}={}", py_display(value)))
                .collect();
            lines.push(format!("  status: {}", parts.join(", ")));
        }
    }
    if let Some(median) = payload.get("median_selected_score") {
        if !median.is_null() {
            lines.push(format!(
                "  median selected score: {}",
                py_display(median)
            ));
        }
    }
    let overrides = match payload.get("overrides") {
        Some(v) => py_display(v),
        None => "0".to_string(),
    };
    lines.push(format!("  host loaded something else: {overrides} turns"));
    let suggestions: &[Value] = match payload.get("suggestions") {
        Some(Value::Array(items)) => items.as_slice(),
        _ => &[],
    };
    if suggestions.is_empty() {
        lines.push(
            "  no threshold changes suggested - settings match the recorded outcomes.".to_string(),
        );
    }
    for item in suggestions {
        let Some(item) = item.as_object() else {
            continue;
        };
        let setting = match item.get("setting") {
            Some(v) => py_display(v),
            None => "None".to_string(),
        };
        let suggested = match item.get("suggested") {
            Some(v) => py_display(v),
            None => "None".to_string(),
        };
        let current_text = match item.get("current") {
            None | Some(Value::Null) => String::new(),
            Some(v) => format!(" (current {})", py_display(v)),
        };
        let reason = match item.get("reason") {
            Some(v) => py_display(v),
            None => "None".to_string(),
        };
        lines.push(format!("  -> {setting}: {suggested}{current_text}: {reason}"));
    }
    lines.join("\n")
}
