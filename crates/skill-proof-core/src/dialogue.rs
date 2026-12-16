//! Dialogue layer: negation veto, contrastive split, and dialogue references.
//!
//! Faithful port of the negation / reference subset of
//! `skill_proof/_dialogue.py` (the Python package on `main` is the behavioral
//! oracle).
//!
//! Deliberate omissions (documented for parity):
//! - `_SessionMemory` (session stack/focus state) belongs to the routing
//!   engine, not this module.
//! - `memcore_skill_vetoes` reads the neutral veto file
//!   (`$SKILL_PROOF_VETO_FILE` or `~/.agents/skill-vetoes.json`) exactly like
//!   Python, but the optional `$SKILL_PROOF_MEMCORE_DB` SQLite integration is
//!   dropped: the Rust crate has no SQLite dependency and that integration is
//!   opt-in (unset on this host). The env var is still accepted and takes part
//!   in the veto cache key, but no database is opened.
//! - Python's `re` lookarounds are rewritten for the linear `regex` crate
//!   (consuming boundary classes plus an explicit post-check on the
//!   post-negation pattern); boolean results match the oracle.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::catalog::{
    extract_explicit_skill_names, identifier_in_query, normalize_identifier, normalize_identifiers,
    phrase_present,
};
use crate::pycompat::casefold;

pub const NEGATION_WORDS: &[&str] = &[
    // Thai vetoes keep the loose window: spaceless text needs back-tracking
    // inside a non-space run ("ไม่ต้องใช้python-tdd").
    "ไม่ต้อง",
    "ไม่ใช้",
    "ไม่เอา",
    "ไม่เลือก",
    "อย่าใช้",
    "ยกเว้น",
    "ห้าม",
    "อย่า",
    "ไม่",
    // Chinese
    "不要用",
    "不要",
    "别用",
    "别",
    "不用",
    "禁止使用",
    "禁止",
    "除了",
    // Hindi
    "मत",
    "नहीं",
    "बिना",
    // Japanese
    "使わないでください",
    "使わないで",
    "使わない",
    "使わず",
    "不要",
    "除外",
    // Korean
    "하지마",
    "사용하지마",
    "쓰지마",
    "금지",
    // Vietnamese
    "đừng",
    "không",
    "tránh",
    "chớ",
    // German
    "nicht",
    "ohne",
    "kein",
    "keine",
    // French
    "sans",
    "sauf",
    "jamais",
    // Spanish
    "sin",
    "excepto",
    "nunca",
    "jamás",
];

pub const SOV_NEGATION_WORDS: &[&str] = &[
    "使わないでください",
    "使わないで",
    "使わない",
    "使わず",
    "不要",
    "除外",
    "하지마",
    "사용하지마",
    "쓰지마",
    "금지",
];

pub const ENGLISH_NEGATION_WORDS: &[&str] = &[
    r"do\s+not",
    "don't",
    "doesn't",
    "never",
    "without",
    "except",
    "not",
    "no",
    // German
    "nicht",
    "ohne",
    "kein",
    "keine",
    // French
    r"ne\s+pas",
    "sans",
    "sauf",
    "jamais",
    // Spanish
    "sin",
    "excepto",
    "nunca",
    "jamás",
    // Vietnamese
    "đừng",
    "không",
];

// Closed vocabulary for veto clauses ("don't use the skill X").
pub const NEGATION_FILLERS: &[&str] = &[
    "ever", "really", "actually", "just", "again", "simply", "even", "want", "wants", "wanted",
    "need", "needs", "needed", "to", "use", "uses", "using", "load", "loads", "loading", "select",
    "selecting", "choose", "choosing", "pick", "picking", "invoke", "call", "run", "running",
    "the", "a", "an", "any", "that", "this", "those", "these", "my", "its", "skill", "skills",
    "สกิล",
    // German
    "bitte", "verwenden", "nutzen", "laden", "den", "dem", "die", "das", "ein", "eine",
    // French
    "utiliser", "charger", "le", "la", "les", "ce", "cette", "de", "d'",
    // Spanish
    "usar", "utilizar", "cargar", "el", "la", "los", "las", "este", "esta", "de",
    // Vietnamese
    "dùng", "sử dụng", "kỹ", "năng", "cho",
    // Japanese / Korean particles & fillers
    "は", "を", "が", "で", "の", "ください",
];

pub const NEGATION_SUBSTRINGS: &[&str] = &[
    "not",
    "don't",
    "dont",
    "never",
    "without",
    "except",
    "no",
    "doesn't",
    "doesnt",
    "ไม่",
    "อย่า",
    "ห้าม",
    "ยกเว้น",
    "不",
    "别",
    "禁止",
    "除了",
    "मत",
    "नहीं",
    "बिना",
    "하지마",
    "사용하지마",
    "금지",
    "쓰지마",
    "使わない",
    "不要",
    "除外",
    "使わず",
    // German
    "nicht",
    "ohne",
    "kein",
    "keine",
    // French
    "sans",
    "sauf",
    "jamais",
    "pas",
    // Spanish
    "sin",
    "excepto",
    "nunca",
    "jamás",
    // Vietnamese
    "đừng",
    "không",
    "tránh",
    "chớ",
];

pub static MEMCORE_TRIGGER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:do not use|don't use|never use|ห้ามใช้|อย่าใช้|ไม่เอา)\s+([a-zA-Z0-9_-]+)")
        .expect("memcore trigger regex")
});

// ---------------------------------------------------------------------------
// Home / path helpers (shared with ranking)
// ---------------------------------------------------------------------------

/// Python `Path.home()` equivalent for this host.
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

/// Python `pathlib.Path.expanduser()` for `~` / `~/...`.
pub fn expanduser(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return home_dir();
    }
    if let Some(rest) = text
        .strip_prefix("~/")
        .or_else(|| text.strip_prefix("~\\"))
    {
        return home_dir().join(rest);
    }
    path.to_path_buf()
}

// ---------------------------------------------------------------------------
// Negation
// ---------------------------------------------------------------------------

struct NegationPatterns {
    loose: Regex,
    structured: Regex,
    post_negation: Regex,
}

/// True when the character right after the skill name satisfies Python's
/// `(?![a-z0-9_-])` lookahead.
fn name_boundary_ok(query: &str, end: usize) -> bool {
    match query[end..].chars().next() {
        None => true,
        Some(ch) => !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'),
    }
}

static NEGATION_PATTERN_CACHE: LazyLock<Mutex<HashMap<String, Arc<NegationPatterns>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn negation_patterns(normalized_name: &str) -> Arc<NegationPatterns> {
    {
        let guard = NEGATION_PATTERN_CACHE.lock().unwrap();
        if let Some(found) = guard.get(normalized_name) {
            return Arc::clone(found);
        }
    }
    let compiled = Arc::new(build_negation_patterns(normalized_name));
    let mut guard = NEGATION_PATTERN_CACHE.lock().unwrap();
    // Python `lru_cache(maxsize=1024)`: bounded cache, cleared wholesale.
    if guard.len() >= 1024 {
        guard.clear();
    }
    guard.insert(normalized_name.to_string(), Arc::clone(&compiled));
    compiled
}

fn build_negation_patterns(normalized_name: &str) -> NegationPatterns {
    let escaped = regex::escape(normalized_name);
    // `tail` ends the loose/structured patterns, so the Python lookahead
    // `(?![a-z0-9_-])` can be expressed as a consuming end boundary.
    let tail_end = format!(r#"[`"']?\$?{escaped}(?:\z|[^a-z0-9_-])"#);

    let neg_words = NEGATION_WORDS.join("|");
    let loose_src = format!(
        r#"(?:\A|[^\w]|[\u{{0e00}}-\u{{0e7f}}\u{{4e00}}-\u{{9fff}}])(?:{neg_words})(?:\s*\S+){{0,2}}\s*{tail_end}"#
    );

    let mut all_negations: Vec<&str> = NEGATION_WORDS.to_vec();
    all_negations.extend_from_slice(ENGLISH_NEGATION_WORDS);
    let negations = all_negations.join("|");
    let fillers = NEGATION_FILLERS.join("|");
    let structured_src =
        format!(r#"(?:\A|[^\w])(?:{negations})(?:\s+(?:{fillers}))*\s*{tail_end}"#);

    // Post-negation keeps the name in a capture group so the lookahead after
    // the name can be checked explicitly (the rest of the pattern starts at
    // that exact position).
    let tail_start = format!(r#"[`"']?\$?(?P<name>{escaped})"#);
    let sov = SOV_NEGATION_WORDS.join("|");
    let post_src = format!(r#"{tail_start}(?:[はをがでの는을를에]?\s*(?:{fillers}\s*)*)(?:{sov})"#);

    NegationPatterns {
        loose: Regex::new(&loose_src).expect("loose negation pattern"),
        structured: Regex::new(&structured_src).expect("structured negation pattern"),
        post_negation: Regex::new(&post_src).expect("post negation pattern"),
    }
}

impl NegationPatterns {
    fn matches(&self, normalized_query: &str) -> bool {
        if self.loose.is_match(normalized_query) || self.structured.is_match(normalized_query) {
            return true;
        }
        let mut pos = 0usize;
        while pos < normalized_query.len() {
            let Some(caps) = self.post_negation.captures_at(normalized_query, pos) else {
                return false;
            };
            let whole = caps.get(0).expect("whole match");
            let name_match = caps.name("name").expect("name capture");
            if name_boundary_ok(normalized_query, name_match.end()) {
                return true;
            }
            let mut next = whole.start() + 1;
            while next < normalized_query.len() && !normalized_query.is_char_boundary(next) {
                next += 1;
            }
            if next <= pos {
                next = pos + 1;
                while next < normalized_query.len() && !normalized_query.is_char_boundary(next) {
                    next += 1;
                }
            }
            pos = next;
        }
        false
    }
}

/// Fast substring probe: true when the query might contain a negation.
pub fn query_might_contain_negation(query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let folded = casefold(query);
    NEGATION_SUBSTRINGS.iter().any(|stem| folded.contains(stem))
}

static MEMCORE_VETO_CACHE: LazyLock<Mutex<Option<(Instant, (String, String), HashSet<String>)>>> =
    LazyLock::new(|| Mutex::new(None));

/// Reset the persistent-veto cache (Python tests assign `_MEMCORE_VETO_CACHE = (0.0, set())`).
pub fn clear_memcore_veto_cache() {
    let mut guard = MEMCORE_VETO_CACHE.lock().unwrap();
    *guard = None;
}

/// Python `normalize_identifier(raw).replace("_", "-")`.
pub fn normalize_veto_name(raw: &str) -> String {
    normalize_identifier(raw).replace('_', "-")
}

fn load_vetoes(veto_file_env: &str) -> HashSet<String> {
    let mut vetoes: HashSet<String> = HashSet::new();
    let veto_path = if !veto_file_env.is_empty() {
        expanduser(Path::new(veto_file_env))
    } else {
        home_dir().join(".agents").join("skill-vetoes.json")
    };
    if !veto_path.is_file() {
        return vetoes;
    }
    let Ok(text) = std::fs::read_to_string(&veto_path) else {
        return vetoes;
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return vetoes;
    };
    let mut raw_items: Vec<Value> = Vec::new();
    match &payload {
        Value::Array(items) => raw_items.extend(items.iter().cloned()),
        Value::Object(map) => {
            for key in ["vetoes", "skills", "blocked"] {
                if let Some(Value::Array(items)) = map.get(key) {
                    raw_items.extend(items.iter().cloned());
                }
            }
        }
        _ => return vetoes,
    }
    for item in raw_items {
        let Some(item_text) = item.as_str() else {
            continue;
        };
        if item_text.trim().is_empty() {
            continue;
        }
        let matches: Vec<String> = MEMCORE_TRIGGER_RE
            .captures_iter(item_text)
            .map(|caps| caps[1].to_string())
            .collect();
        if !matches.is_empty() {
            for matched in matches {
                vetoes.insert(normalize_veto_name(&matched));
            }
        } else {
            let norm = normalize_veto_name(item_text);
            if !norm.is_empty() {
                vetoes.insert(norm);
            }
        }
    }
    vetoes
}

/// Load persistent negative skill vetoes from the neutral veto file.
///
/// The optional MemCore SQLite integration (`$SKILL_PROOF_MEMCORE_DB`) is
/// intentionally not read in Rust (no SQLite dependency; opt-in and unset on
/// this host) — see the module docs.
pub fn memcore_skill_vetoes() -> HashSet<String> {
    let veto_file_env = std::env::var("SKILL_PROOF_VETO_FILE")
        .unwrap_or_default()
        .trim()
        .to_string();
    let memcore_db_env = std::env::var("SKILL_PROOF_MEMCORE_DB")
        .unwrap_or_default()
        .trim()
        .to_string();
    let cache_key = (veto_file_env.clone(), memcore_db_env);
    {
        let guard = MEMCORE_VETO_CACHE.lock().unwrap();
        if let Some((stamp, key, vetoes)) = guard.as_ref() {
            if *key == cache_key && stamp.elapsed() < Duration::from_secs(30) {
                return vetoes.clone();
            }
        }
    }
    let vetoes = load_vetoes(&veto_file_env);
    let mut guard = MEMCORE_VETO_CACHE.lock().unwrap();
    *guard = Some((Instant::now(), cache_key, vetoes.clone()));
    vetoes
}

/// True when the query vetoes `name` or any of its `aliases`
/// ("don't use X", "ไม่เอา X", "Xは使わないで").
pub fn skill_is_negated(
    name: &str,
    query: &str,
    aliases: &[String],
    norm_query: Option<&str>,
) -> bool {
    // Persistent vetoes are checked before the query probe, like Python.
    let clean_norm_name = normalize_identifier(name).replace('_', "-");
    if memcore_skill_vetoes().contains(&clean_norm_name) {
        return true;
    }
    if !query_might_contain_negation(query) {
        return false;
    }
    let normalized_query = match norm_query {
        Some(value) => value.to_string(),
        None => normalize_identifier(query),
    };
    let mut raw_candidates: Vec<String> = vec![name.to_string()];
    raw_candidates.extend(aliases.iter().cloned());
    let mut candidates: Vec<String> = raw_candidates.clone();
    for cand in &raw_candidates {
        if cand.contains('-') {
            candidates.push(cand.replace('-', " "));
        }
        if cand.contains('_') {
            candidates.push(cand.replace('_', " "));
        }
    }
    for cand in &candidates {
        let norm = normalize_identifier(cand);
        if norm.is_empty() || !normalized_query.contains(&norm) {
            continue;
        }
        let patterns = negation_patterns(&norm);
        if patterns.matches(&normalized_query) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Contrastive split
// ---------------------------------------------------------------------------

// "X instead of Y" keeps X; Thai "อย่าใช้ A แต่ให้ใช้ B" keeps B.
static CONTRASTIVE_PATTERNS: LazyLock<Vec<(Regex, &'static str, bool)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"(?i)\binstead\s+of\b").unwrap(), "left", false),
        (Regex::new(r"(?i)\brather\s+than\b").unwrap(), "left", false),
        (Regex::new(r"(?i)\binstead\b").unwrap(), "auto", false),
        (Regex::new(r"(?i)\bbut\b").unwrap(), "auto", false),
        (Regex::new("แต่ให้").unwrap(), "right", false),
        (Regex::new("แทนที่จะ").unwrap(), "right", true),
        (Regex::new("เปลี่ยนไปใช้").unwrap(), "right", false),
    ]
});

/// Split `"<rejected clause> <connective> <requested clause>"` queries.
///
/// Returns `(positive_text, negative_text)` only when the rejected clause
/// actually names a known skill (`is_named`).
pub fn contrastive_split<F: Fn(&str) -> bool>(
    query: &str,
    is_named: F,
) -> Option<(String, String)> {
    if query.is_empty() {
        return None;
    }
    for (pattern, direction, require_rejected_negation) in CONTRASTIVE_PATTERNS.iter() {
        let Some(matched) = pattern.find(query) else {
            continue;
        };
        let left = query[..matched.start()].trim().to_string();
        let right = query[matched.end()..].trim().to_string();
        let (positive, negative) = if *direction == "auto" {
            let left_neg = query_might_contain_negation(&left);
            let right_neg = query_might_contain_negation(&right);
            if left_neg && !right_neg {
                (right, left)
            } else if right_neg && !left_neg {
                (left, right)
            } else {
                continue;
            }
        } else if *direction == "left" {
            (left, right)
        } else {
            (right, left)
        };
        if positive.is_empty() || negative.is_empty() {
            continue;
        }
        if *require_rejected_negation && !query_might_contain_negation(&negative) {
            continue;
        }
        if is_named(&negative) {
            return Some((positive, negative));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Dialogue references
// ---------------------------------------------------------------------------

const DIALOGUE_RELEASE_PHRASES: &[&str] = &[
    "stop using",
    "stop focusing",
    "stop with",
    "unfocus",
    "no longer use",
    "forget the skill",
    "เลิกใช้",
    "หยุดใช้",
    "เลิกโฟกัส",
    "เลิกทำ",
    // German
    "aufhören mit",
    "nicht mehr verwenden",
    // French
    "arrêter d'utiliser",
    // Spanish
    "dejar de usar",
    // Japanese
    "使うのをやめて",
    "使用中止",
    // Korean
    "그만 써",
    // Vietnamese
    "ngừng dùng",
];

const DIALOGUE_FOCUS_PHRASES: &[&str] = &[
    "keep using",
    "keep working with",
    "keep going with",
    "stick with",
    "stay on",
    "from now on use",
    "continue with",
    "carry on with",
    "ใช้ต่อ",
    "ใช้ตัวนี้ต่อ",
    "ทำต่อด้วย",
    "ใช้ต่อไป",
    // German
    "weiterhin verwenden",
    "weitermachen mit",
    // French
    "continuer avec",
    // Spanish
    "seguir usando",
    // Japanese
    "使い続けて",
    // Korean
    "계속 써",
    // Vietnamese
    "tiếp tục dùng",
];

const DIALOGUE_REPEAT_PHRASES: &[&str] = &[
    "same skill",
    "the same one",
    "same one",
    "same as before",
    "like before",
    "that skill again",
    "that one again",
    "do the same",
    "same as last time",
    "ใช้ตัวเดิม",
    "ตัวเดิม",
    "อันเดิม",
    "เหมือนเดิม",
    "แบบเดิม",
    "อย่างเมื่อกี้",
    "เมื่อกี้",
    // German
    "gleicher skill",
    "wie vorher",
    // French
    "même compétence",
    "comme avant",
    // Spanish
    "misma habilidad",
    "igual que antes",
    // Japanese
    "同じスキル",
    "さっきの",
    "さっきと同じ",
    // Korean
    "같은 스킬",
    "방금 전",
    // Vietnamese
    "kỹ năng cũ",
    "như trước",
];

const DIALOGUE_PREVIOUS_PHRASES: &[&str] = &[
    "previous skill",
    "the one before",
    "skill before",
    "ครั้งก่อน",
    "ก่อนหน้า",
    "อันที่แล้ว",
    "ตัวที่แล้ว",
    "อันก่อน",
    // German
    "vorheriger skill",
    "vorherige",
    // French
    "compétence précédente",
    "précédent",
    // Spanish
    "habilidad anterior",
    "anterior",
    // Japanese
    "前のスキル",
    "前回の",
    // Korean
    "이전 스킬",
    // Vietnamese
    "kỹ năng trước",
];

/// Phrases are normalized the same way queries are: NFKC rewrites Thai SARA AM
/// (U+0E33) into NIKHANIT + SARA AA, so an unnormalized phrase silently never
/// matches.
static DIALOGUE_FAMILIES: LazyLock<Vec<(&'static str, Vec<String>)>> = LazyLock::new(|| {
    let families: [(&'static str, &[&str]); 4] = [
        ("release", DIALOGUE_RELEASE_PHRASES),
        ("focus", DIALOGUE_FOCUS_PHRASES),
        ("repeat", DIALOGUE_REPEAT_PHRASES),
        ("previous", DIALOGUE_PREVIOUS_PHRASES),
    ];
    families
        .iter()
        .map(|(kind, phrases)| {
            let normalized = phrases
                .iter()
                .map(|phrase| {
                    let nfkc: String = phrase.nfkc().collect();
                    casefold(&nfkc)
                })
                .collect();
            (*kind, normalized)
        })
        .collect()
});

/// A request that refers to the session's skill history instead of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogueReference {
    pub kind: String,
    pub phrase: String,
    pub name: String,
}

/// Python `_named_skill_in_query`: the known skill the request names, or "".
pub fn named_skill_in_query(query: &str, known_names: &[String]) -> String {
    let known: Vec<String> = known_names
        .iter()
        .filter(|name| !name.is_empty())
        .map(|name| name.to_string())
        .collect();
    let known_ids: Vec<String> = normalize_identifiers(known.iter()).into_iter().collect();
    for candidate in extract_explicit_skill_names(query, Some(&known_ids)) {
        if known_ids.contains(&normalize_identifier(&candidate)) {
            return candidate;
        }
    }
    for name in &known {
        if identifier_in_query(name, query, None) {
            return name.clone();
        }
    }
    String::new()
}

static DIALOGUE_FILLER: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the", "a", "an", "skill", "skills", "my", "this", "that", "current", "สกิล", "ตัว", "อัน",
        "ตัวนี้", "อันนี้", "ของ",
    ]
    .into_iter()
    .collect()
});

static IDENTIFIER_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}").unwrap());

fn trim_dialogue_lead(value: &str) -> &str {
    value.trim_start_matches(|c: char| {
        matches!(c, ' ' | '\t' | ',' | '.' | ';' | ':' | '!' | '?' | '—' | '–' | '-')
    })
}

/// Python `_skill_named_after`: first identifier-shaped token after `phrase`.
pub fn skill_named_after(query: &str, phrase: &str) -> String {
    let folded = casefold(query);
    let Some(at) = folded.find(phrase) else {
        return String::new();
    };
    let mut tail: String = trim_dialogue_lead(&folded[at + phrase.len()..]).to_string();
    for _ in 0..4 {
        let Some(matched) = IDENTIFIER_TOKEN.find(&tail) else {
            return String::new();
        };
        let token = matched
            .as_str()
            .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'));
        if !token.is_empty() && !DIALOGUE_FILLER.contains(casefold(token).as_str()) {
            return token.to_string();
        }
        tail = trim_dialogue_lead(&tail[matched.end()..]).to_string();
    }
    String::new()
}

/// Detect "use the same skill", "keep using X", "stop using X", "อันที่แล้ว"...
pub fn parse_dialogue_reference(query: &str, known_names: &[String]) -> Option<DialogueReference> {
    let nfkc: String = query.nfkc().collect();
    let text = casefold(&nfkc).trim().to_string();
    if text.is_empty() {
        return None;
    }
    for (kind, phrases) in DIALOGUE_FAMILIES.iter() {
        for phrase in phrases {
            if phrase_present(phrase, &text) {
                let mut name = named_skill_in_query(&text, known_names);
                if name.is_empty() && (*kind == "focus" || *kind == "release") {
                    name = skill_named_after(&text, phrase);
                }
                return Some(DialogueReference {
                    kind: (*kind).to_string(),
                    phrase: phrase.clone(),
                    name,
                });
            }
        }
    }
    None
}

/// Text that follows the release clause, or `None` when nothing was cut.
pub fn release_remainder(
    query: &str,
    reference: &DialogueReference,
    released: &str,
) -> Option<String> {
    if query.trim().is_empty() {
        return Some(String::new());
    }
    let nfkc: String = query.nfkc().collect();
    let folded = casefold(&nfkc);
    let released_nfkc: String = released.nfkc().collect();
    let anchor = casefold(&released_nfkc).trim().to_string();
    let rest: &str = if !anchor.is_empty() && folded.contains(&anchor) {
        let index = folded.find(&anchor).unwrap();
        &folded[index + anchor.len()..]
    } else {
        let phrase = reference.phrase.as_str();
        let at = folded.find(phrase)?;
        &folded[at + phrase.len()..]
    };
    Some(trim_dialogue_lead(rest).to_string())
}
