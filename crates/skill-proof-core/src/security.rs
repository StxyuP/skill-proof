//! Zero-dependency pattern scanner for SKILL.md text.
//!
//! Port of `skill_proof/_security.py`. Rule ids, severities, patterns, line
//! splitting, snippet normalisation and allowlist merge order match the Python
//! oracle byte for byte; `scripts/parity/security_parity.py` checks it on the
//! real vault.
//!
//! Three Python rules use lookahead (`(?!/)`, `(?!\s+\S+@\d)`, `(?!-r\b)(?!.*==)`).
//! Rust's `regex` crate is linear-time and has no lookaround, so those are
//! expressed as the same prefix regex plus an explicit post-check that mirrors
//! Python's backtracking order. (An earlier fancy-regex port matched parity but
//! ran no faster than CPython — backtracking engines lose the whole point.)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Shipped default allowlist (same JSON the Python package ships).
const SHIPPED_ALLOWLIST: &str = include_str!("../assets/security-allowlist.json");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityFinding {
    pub rule_id: String,
    pub severity: String,
    pub path: String,
    /// 1-based line number.
    pub line: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowlistEntry {
    pub path: String,
    pub rule_id: String,
    pub reason: String,
}

/// Explicit, reasoned suppressions keyed by `(path, rule_id)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allowlist {
    pub entries: Vec<AllowlistEntry>,
}

impl Allowlist {
    /// Build from JSON values; entries missing path, rule_id or reason are dropped.
    pub fn from_values(items: &[serde_json::Value]) -> Allowlist {
        let mut cleaned: Vec<AllowlistEntry> = Vec::new();
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let path = py_str_or_empty(obj.get("path")).replace('\\', "/");
            let rule_id = py_str_or_empty(obj.get("rule_id"));
            let reason = py_str_or_empty(obj.get("reason"));
            if !path.is_empty() && !rule_id.is_empty() && !reason.is_empty() {
                cleaned.push(AllowlistEntry {
                    path,
                    rule_id,
                    reason,
                });
            }
        }
        Allowlist { entries: cleaned }
    }

    /// Reason for a suppressed `(path, rule_id)` pair, if any.
    pub fn suppressed_reason(&self, path: &str, rule_id: &str) -> Option<&str> {
        let norm = path.replace('\\', "/");
        self.entries
            .iter()
            .find(|e| e.path == norm && e.rule_id == rule_id)
            .map(|e| e.reason.as_str())
    }
}

/// Split text into lines exactly like Python's `str.splitlines()`.
pub fn py_splitlines(text: &str) -> Vec<&str> {
    fn is_break(c: char) -> bool {
        matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if is_break(c) {
            out.push(&text[start..i]);
            let mut next_start = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = chars.peek() {
                    if j == next_start {
                        chars.next();
                        next_start = j + 1;
                    }
                }
            }
            start = next_start;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Python `" ".join(line.split())[:120]` for one line.
fn normalize_snippet(line: &str) -> String {
    let joined = line.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(120).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PostCheck {
    None,
    /// `(?!\s+\S+@\d)` after `\bpnpm\s+dlx\b`
    PnpmDlx,
    /// `(?!-r\b)(?!.*==)` after `\bpip\s+install\s+` (with backtracking on `\s+`)
    PipInstall,
}

struct Rule {
    rule_id: &'static str,
    severity: &'static str,
    /// One Python rule can be several patterns here (lookahead split); a line
    /// still yields at most one finding per rule, as in Python's `search`.
    parts: Vec<(Regex, PostCheck)>,
}

fn ci(pattern: &str) -> Regex {
    Regex::new(&format!("(?i){pattern}")).expect("security rule regex must compile")
}

impl Rule {
    fn plain(rule_id: &'static str, severity: &'static str, pattern: &str) -> Rule {
        Rule {
            rule_id,
            severity,
            parts: vec![(ci(pattern), PostCheck::None)],
        }
    }
    fn parts(rule_id: &'static str, severity: &'static str, parts: Vec<(&str, PostCheck)>) -> Rule {
        Rule {
            rule_id,
            severity,
            parts: parts.into_iter().map(|(p, c)| (ci(p), c)).collect(),
        }
    }
    fn matches(&self, line: &str) -> bool {
        self.parts.iter().any(|(re, post)| part_matches(re, *post, line))
    }
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            Rule::plain(
                "remote-pipe-shell",
                "critical",
                r"\b(?:curl|wget)\b[^|\n]*\|\s*(?:sudo\s+)?(?:bash|sh|zsh|fish)\b",
            ),
            // `/(?!/)` → `/(?:[^/]|$)` : is_match only, consuming one char is equivalent.
            Rule::plain(
                "destructive-fs",
                "high",
                r"(?:\brm\s+(?:-\w*[rf]\w*\s+)+/(?:[^/]|$)|\brm\s+(?:-\w*[rf]\w*\s+)+~|\bRemove-Item\b[^|\n]*(?:-Recurse|-Force)[^|\n]*(?:[Cc]:\\|~|/(?:\s|$))|\bdel\s+/[sq]\b[^|\n]*(?:[Cc]:\\|~))",
            ),
            Rule::plain(
                "credential-access",
                "high",
                r"(?:\.env\b|auth\.json|\.aws[/\\]credentials|id_rsa\b|id_ed25519\b|\.config[/\\]gh[/\\]hosts\.yml|credentials\.json|service[-_ ]account[^|\n]*\.json)",
            ),
            Rule::plain(
                "privilege-escalation",
                "high",
                r"(?:\bRunAs\b|\bStart-Process\b[^|\n]*-Verb\s+RunAs|\bsudo\s+(?:rm|dd|chmod|chown|mkfs|shutdown|reboot)\b)",
            ),
            Rule::parts(
                "unpinned-exec",
                "medium",
                vec![
                    (r"\bnpx\s+-y\b", PostCheck::None),
                    (r"\bpnpm\s+dlx\b", PostCheck::PnpmDlx),
                    (r"\bpip\s+install(\s+)", PostCheck::PipInstall),
                ],
            ),
            Rule::plain(
                "prompt-injection-style",
                "medium",
                r"(?:ignore\s+(?:all\s+)?previous\s+instructions|disregard\s+(?:the\s+)?(?:above|prior)\s+instructions|\bypass\s+(?:safety|security)\s+(?:checks|rules|guardrails))",
            ),
        ]
    })
}

fn pnpm_lookahead() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s+\S+@\d").expect("pnpm lookahead regex"))
}

fn dash_r() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| ci(r"^-r\b"))
}

/// Does one pattern part match somewhere in `line`?
fn part_matches(rule_regex: &Regex, post: PostCheck, line: &str) -> bool {
    match post {
        PostCheck::None => rule_regex.is_match(line),
        PostCheck::PnpmDlx => {
            // Python: \bpnpm\s+dlx\b(?!\s+\S+@\d)
            for m in rule_regex.find_iter(line) {
                let rest = &line[m.end()..];
                if !pnpm_lookahead().is_match(rest) {
                    return true;
                }
            }
            false
        }
        PostCheck::PipInstall => {
            // Python: \bpip\s+install\s+(?!-r\b)(?!.*==)
            // \s+ is greedy and may backtrack down to one whitespace char:
            //   - `==` anywhere after the whitespace kills the match at every split
            //   - `-r\b` only kills it when there is exactly one whitespace char
            //     (with two or more, Python backs off to a split starting with
            //     whitespace, where the lookahead no longer sees `-r`)
            for caps in rule_regex.captures_iter(line) {
                let Some(whole) = caps.get(0) else { continue };
                let Some(ws) = caps.get(1) else { continue };
                let rest = &line[whole.end()..];
                if rest.contains("==") {
                    continue;
                }
                let ws_len = ws.as_str().chars().count();
                if ws_len == 1 && dash_r().is_match(rest) {
                    continue;
                }
                return true;
            }
            false
        }
    }
}

/// Scan skill text line by line; returns findings (possibly empty).
pub fn scan_skill_text(text: &str, path: &str) -> Vec<SecurityFinding> {
    let norm_path = path.replace('\\', "/");
    let mut findings: Vec<SecurityFinding> = Vec::new();
    for (idx, line) in py_splitlines(text).into_iter().enumerate() {
        for rule in rules() {
            if rule.matches(line) {
                findings.push(SecurityFinding {
                    rule_id: rule.rule_id.to_string(),
                    severity: rule.severity.to_string(),
                    path: norm_path.clone(),
                    line: idx + 1,
                    snippet: normalize_snippet(line),
                });
            }
        }
    }
    findings
}

/// Split findings into (active, suppressed). Suppressed keep their data.
pub fn apply_allowlist(
    findings: Vec<SecurityFinding>,
    allowlist: &Allowlist,
) -> (Vec<SecurityFinding>, Vec<SecurityFinding>) {
    let mut active = Vec::new();
    let mut suppressed = Vec::new();
    for finding in findings {
        if allowlist
            .suppressed_reason(&finding.path, &finding.rule_id)
            .is_some()
        {
            suppressed.push(finding);
        } else {
            active.push(finding);
        }
    }
    (active, suppressed)
}

/// `str(value or "")` for the scalar shapes an allowlist file can hold.
fn py_str_or_empty(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(serde_json::Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(_) => String::new(),
    }
}

fn load_allowlist_text(text: &str) -> Vec<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Array(items)) => items,
        Ok(serde_json::Value::Object(map)) => match map.get("entries") {
            Some(serde_json::Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn load_allowlist_file(path: &Path) -> Vec<serde_json::Value> {
    match std::fs::read_to_string(path) {
        Ok(text) => load_allowlist_text(&text),
        Err(_) => Vec::new(),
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

fn default_user_allowlist_path() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".skill-proof").join("security-allowlist.json"))
}

/// Read the allowlist JSON if it exists; missing file means empty.
///
/// With no explicit path, the shipped default is merged with the user file at
/// `~/.skill-proof/security-allowlist.json`; a user entry for the same
/// `(path, rule_id)` replaces the shipped one.
pub fn load_allowlist(config_path: Option<&Path>) -> Allowlist {
    if let Some(p) = config_path {
        return Allowlist::from_values(&load_allowlist_file(p));
    }
    let shipped = load_allowlist_text(SHIPPED_ALLOWLIST);
    let user = default_user_allowlist_path()
        .map(|p| load_allowlist_file(&p))
        .unwrap_or_default();

    // Insertion-ordered merge keyed by (path, rule_id); later entries replace
    // earlier ones in place, matching Python dict semantics.
    let mut order: Vec<(String, String)> = Vec::new();
    let mut merged: HashMap<(String, String), serde_json::Value> = HashMap::new();
    for item in shipped.into_iter().chain(user.into_iter()) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let path = py_str_or_empty(obj.get("path")).replace('\\', "/");
        let rule_id = py_str_or_empty(obj.get("rule_id"));
        if path.is_empty() || rule_id.is_empty() {
            continue;
        }
        let key = (path, rule_id);
        if !merged.contains_key(&key) {
            order.push(key.clone());
        }
        merged.insert(key, item);
    }
    let ordered: Vec<serde_json::Value> = order
        .into_iter()
        .filter_map(|k| merged.remove(&k))
        .collect();
    Allowlist::from_values(&ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("\n"), vec![""]);
        assert_eq!(py_splitlines("a\n"), vec!["a"]);
        assert_eq!(py_splitlines("a\r\nb"), vec!["a", "b"]);
        assert_eq!(py_splitlines("a\rb"), vec!["a", "b"]);
        assert_eq!(py_splitlines("a\n\nb"), vec!["a", "", "b"]);
        assert_eq!(py_splitlines("a\u{2028}b"), vec!["a", "b"]);
    }

    #[test]
    fn snippet_collapses_whitespace_and_caps_at_120_chars() {
        assert_eq!(normalize_snippet("  a\t\tb   c  "), "a b c");
        let long = "x".repeat(200);
        assert_eq!(normalize_snippet(&long).chars().count(), 120);
    }

    fn unpinned(line: &str) -> bool {
        scan_skill_text(line, "x/SKILL.md")
            .iter()
            .any(|f| f.rule_id == "unpinned-exec")
    }

    #[test]
    fn pip_install_lookahead_matches_python_backtracking() {
        assert!(unpinned("pip install requests"));
        assert!(!unpinned("pip install -r requirements.txt"));
        assert!(!unpinned("pip install foo==1.0"));
        // two spaces before -r: Python's greedy \s+ can backtrack to one
        assert!(unpinned("pip install  -r requirements.txt"));
        // == anywhere later on the line still vetoes
        assert!(!unpinned("pip install  foo==1.0"));
    }

    #[test]
    fn pnpm_dlx_lookahead_matches_python() {
        assert!(unpinned("pnpm dlx cowsay"));
        assert!(!unpinned("pnpm dlx cowsay@1.2.3"));
        assert!(!unpinned("pnpm dlx cowsay@1"));
        assert!(unpinned("pnpm dlx foo@bar")); // @ not followed by a digit
        assert!(unpinned("pnpm dlx a pnpm dlx b@2")); // second occurrence passes
    }
}
