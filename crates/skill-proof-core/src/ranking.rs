//! Ranking layer: tokenizer, morphology, n-grams, IDF scoring, candidate index.
//!
//! Faithful port of `skill_proof/_ranking.py` (the Python package on `main` is
//! the behavioral oracle; checked by `scripts/parity/ranking_parity.py`).
//!
//! Deliberate omissions (documented for parity):
//! - The vector reranking path (`_vector.VectorIndex`, RRF hybrid) is dropped:
//!   the embedding provider is `off` on this host and the Rust crate has no
//!   vector module. `select_skill` is lexical-only, exactly like Python with
//!   `vector_index=None`.
//! - `lru_cache` on `_tokens` / `_skill_tokens_cache` / `_char_ngrams`:
//!   recomputed per call. Correctness is identical; only repeated-call speed
//!   differs. (The compiled negation patterns are cached like Python.)
//! - `fleet.json` / `agents.json` JSON object key order: `serde_json`'s
//!   default map is sorted, Python preserves file order. Only observable when
//!   multiple agents in one manifest match the same query.
//! - Validation errors (`ValueError` in Python) panic with the same message.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::catalog::{
    catalog_by_alias, has_sea_spaceless, identifier_in_query, identifier_pattern,
    normalize_identifier, normalize_identifiers, phrase_present, spaceless_only,
};
use crate::dialogue::{
    contrastive_split, expanduser, home_dir, memcore_skill_vetoes, query_might_contain_negation,
    skill_is_negated,
};
use crate::models::{Catalog, SkillRecord};
use crate::pycompat::{casefold, py_str};

// ---------------------------------------------------------------------------
// Synonym / concept tables
// ---------------------------------------------------------------------------

/// Default synonym bridges for high-frequency natural-language routing.
pub fn default_synonyms() -> &'static HashMap<String, Vec<String>> {
    static DEFAULT_SYNONYMS: LazyLock<HashMap<String, Vec<String>>> = LazyLock::new(|| {
        let rows: &[(&str, &[&str])] = &[
            // Common capability names: natural-language problem statements that carry
            // no literal skill-name tokens (plan 5.2.3 stretch cases).
            ("debugging", &["keeps crashing", "crashing", "failing build"]),
            ("code-review", &["pull request", "pr review", "review my pr"]),
            (
                "performance-optimization",
                &["pages are slow", "slow pages", "speed up"],
            ),
            ("thai-docs", &["สรุปเอกสาร", "เอกสาร ภาษาไทย"]),
            (
                "ui-ux-pro-max",
                &[
                    "dashboard",
                    "หน้าเว็บ",
                    "ออกแบบเว็บ",
                    "frontend",
                    "ui",
                    "ux",
                    "interface",
                    "web design",
                ],
            ),
            (
                "github-pr-workflow",
                &[
                    "pull request",
                    "pr",
                    "review pr",
                    "pull",
                    "merge",
                    "เปิด pr",
                ],
            ),
            (
                "github-code-review",
                &[
                    "รีวิว pull request",
                    "ตรวจ pr",
                    "github review",
                    "code review github",
                    "ตรวจ pull request",
                    "pull request",
                    "pr review",
                    "review my pr",
                ],
            ),
            (
                "hermes-context-budget",
                &[
                    "compress",
                    "context",
                    "token",
                    "budget",
                    "บีบอัด",
                    "ย่อบทสนทนา",
                    "context เต็ม",
                ],
            ),
            (
                "slides",
                &["presentation", "pitch", "สไลด์", "deck", "pitch deck"],
            ),
            (
                "test-driven-development",
                &["tdd", "เขียนเทสต์", "red-green-refactor", "unit test"],
            ),
            (
                "python-debugpy",
                &[
                    "แก้บั๊ก python",
                    "debug python",
                    "pdb",
                    "debugpy",
                    "โค้ดไพธอน",
                    "traceback",
                    "ส่องที",
                ],
            ),
            (
                "systematic-debugging",
                &[
                    "แก้บั๊ก",
                    "debugging",
                    "root cause",
                    "โค้ดพัง",
                    "หาสาเหตุบั๊ก",
                    "keeps crashing",
                    "crashing",
                    "failing build",
                ],
            ),
            ("impeccable", &["ใส่สี", "spacing", "polish ui", "design polish"]),
            (
                "banner-design",
                &["แบนเนอร์", "promotion banner", "social media banner"],
            ),
            ("imagegen", &["สร้าง logo", "โลโก้", "generate logo"]),
            (
                "edge-case-sadist",
                &[
                    "เคสพิสดาร",
                    "boundary โหดๆ",
                    "หาจุดพัง",
                    "stress test",
                    "break the api",
                ],
            ),
            (
                "adversarial-boundary-testing",
                &["boundary testing", "test boundary", "ทดสอบ boundary"],
            ),
            (
                "superpowers-dispatching-parallel-agents",
                &[
                    "กระจายงาน",
                    "subagent ขนาน",
                    "dispatch parallel",
                    "กระจาย subagent",
                    "ขนานกัน",
                ],
            ),
        ];
        rows.iter()
            .map(|(name, terms)| {
                (
                    (*name).to_string(),
                    terms.iter().map(|t| (*t).to_string()).collect(),
                )
            })
            .collect()
    });
    &DEFAULT_SYNONYMS
}

/// Query-side bilingual concept bridge (domain-level, skill-name-agnostic).
static THAI_CONCEPT_BRIDGE: &[(&str, &[&str])] = &[
    ("แคปชัน", &["caption", "instagram"]),
    ("แฮชแท็ก", &["hashtag", "caption"]),
    ("ไอจี", &["instagram", "ig"]),
    ("สไลด์", &["slide", "presentation", "deck"]),
    ("พรีเซนต์", &["presentation", "deck"]),
    ("อินโฟกราฟิก", &["infographic", "visual"]),
    ("ปลั๊กอิน", &["plugin", "extension"]),
    ("ตั้งค่า", &["configure", "config"]),
    ("ธีม", &["theme"]),
    ("รุมคิด", &["multi", "angle", "critique", "panel"]),
    ("ถล่มแผน", &["adversarial", "critique", "stress"]),
    ("หลายมุม", &["multi", "angle", "critique"]),
    ("วิจารณ์", &["critique", "review"]),
    ("ระดมสมอง", &["brainstorm", "design"]),
    ("วางแผน", &["plan", "planning"]),
    ("รีวิวโค้ด", &["code", "review"]),
    ("แก้บั๊ก", &["debug", "debugging", "bug"]),
    ("หาสาเหตุ", &["root", "cause", "debug"]),
    ("เขียนเทสต์", &["test", "tdd"]),
    ("ทดสอบ", &["test", "testing"]),
    ("บีบอัด", &["compress", "compression"]),
    ("ความจำ", &["memory"]),
    ("เมมโมรี", &["memory"]),
    ("เบราว์เซอร์", &["browser"]),
    ("เปิดเว็บ", &["browser", "web"]),
    ("ดึงข้อมูลเว็บ", &["scrape", "browser"]),
    ("หน้าเว็บ", &["frontend", "web", "ui"]),
    ("ออกแบบเว็บ", &["frontend", "ui", "ux", "design"]),
    ("ภาษาคน", &["humanize", "natural"]),
    ("ลบกลิ่น", &["humanize", "slop"]),
    ("ตอบแชท", &["chat", "tone", "voice"]),
    ("น้ำเสียง", &["tone", "voice"]),
    ("อ่านอารมณ์", &["emotional", "tone", "voice"]),
    ("สร้างรูป", &["image", "generate"]),
    ("วิดีโอ", &["video"]),
    ("ยูทูบ", &["youtube", "transcript"]),
    ("สรุปคลิป", &["youtube", "transcript", "summary"]),
    ("ตาราง", &["spreadsheet", "xlsx", "csv"]),
    ("เอกสาร", &["document", "docx", "pdf"]),
    ("ปฏิทิน", &["calendar", "schedule"]),
    ("อีเมล", &["email", "gmail"]),
    ("มือถือ", &["android", "adb"]),
    ("แอนดรอยด์", &["android", "adb"]),
    ("รันบนคอลแลป", &["colab", "gpu"]),
    ("การ์ดจอ", &["gpu", "colab"]),
];

/// Expand Thai concept substrings into English tokens in-place.
///
/// When a spaceless Thai token contains a bridged concept, the raw unsegmented
/// Thai token is replaced by the bridged English tokens so it does not dilute
/// IDF coverage weights against English skill descriptions (while Thai
/// character n-grams remain intact on the original query for Thai skills).
pub fn expand_query_concepts(query: &str, query_tokens: &mut HashSet<String>) -> bool {
    if query.is_empty() || !has_sea_spaceless(query) {
        return false;
    }
    let nfkc: String = query.nfkc().collect();
    let folded = casefold(&nfkc);
    let mut matched_phrases: Vec<&str> = Vec::new();
    let mut added_tokens: HashSet<String> = HashSet::new();
    for (phrase, eng_terms) in THAI_CONCEPT_BRIDGE.iter() {
        if folded.contains(phrase) {
            matched_phrases.push(phrase);
            for term in *eng_terms {
                added_tokens.insert((*term).to_string());
            }
        }
    }
    if added_tokens.is_empty() {
        return false;
    }
    // Drop raw unsegmented Thai tokens that carried the bridged concepts so
    // they don't inflate query_weight denominator for English descriptions.
    let to_remove: Vec<String> = query_tokens
        .iter()
        .filter(|tok| {
            has_sea_spaceless(tok) && matched_phrases.iter().any(|phrase| tok.contains(*phrase))
        })
        .cloned()
        .collect();
    for token in to_remove {
        query_tokens.remove(&token);
    }
    for token in added_tokens {
        query_tokens.insert(token);
    }
    true
}

/// Default user-editable synonym map path (`~/.agents/skill-synonyms.json`).
pub fn default_synonyms_path() -> PathBuf {
    if let Ok(configured) = std::env::var("SKILL_PROOF_SYNONYMS_FILE") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return expanduser(Path::new(configured));
        }
    }
    home_dir().join(".agents").join("skill-synonyms.json")
}

/// Load optional user synonym overrides from JSON without failing open turns.
pub fn load_user_synonyms(path: Option<&Path>) -> HashMap<String, Vec<String>> {
    let target = match path {
        Some(path) => expanduser(path),
        None => default_synonyms_path(),
    };
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    if !target.is_file() {
        return out;
    }
    let Ok(text) = std::fs::read_to_string(&target) else {
        return out;
    };
    let Ok(raw) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    let Some(map) = raw.as_object() else {
        return out;
    };
    for (sname, terms) in map {
        let term_values: Vec<Value> = match terms {
            Value::String(single) => vec![Value::String(single.clone())],
            Value::Array(items) => items.clone(),
            _ => continue,
        };
        let mut cleaned: Vec<String> = Vec::new();
        for term in term_values {
            let stripped = py_str(&term).trim().to_string();
            if !stripped.is_empty() && !cleaned.contains(&stripped) {
                cleaned.push(stripped);
            }
        }
        cleaned.truncate(32);
        if !cleaned.is_empty() {
            out.insert(normalize_identifier(sname), cleaned);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tokenizer / morphology / n-grams
// ---------------------------------------------------------------------------

static STOPWORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        // English
        "a", "an", "and", "for", "in", "of", "on", "please", "the", "this", "to", "use", "using",
        "with", "skill", "skills",
        // Thai
        "ช่วย", "ด้วย", "ทำ", "นี้", "สกิล", "ใช้", "ให้", "ใน", "ของ", "หน่อย",
        // Chinese (Standard conversational fillers & common particles)
        "请", "帮", "我", "进行", "和", "与", "或", "在", "的", "了", "是", "把", "用", "使用",
        "一个", "请帮我", "帮我", "请使用", "帮我做", "技能",
        // Hindi
        "का", "के", "की", "है", "में", "से", "को", "पर", "और", "तो", "भी", "कर", "करें", "हो",
        "लिए", "कृपया",
        // Korean
        "의", "가", "이", "은", "들", "는", "좀", "잘", "과", "도", "를", "으로", "에", "와", "하다",
        "해주세요", "스킬", "사용",
        // Japanese
        "の", "に", "は", "を", "た", "が", "で", "て", "と", "し", "ある", "いる", "も", "する",
        "から", "スキル", "使って", "使いたい", "お願いします",
        // German
        "der", "die", "das", "und", "für", "mit", "von", "zu", "eine", "einen", "ein", "bitte",
        "verwenden", "nutzen",
        // French
        "le", "la", "les", "de", "pour", "dans", "avec", "un", "une", "des", "sur", "utiliser",
        "compétence",
        // Spanish
        "el", "para", "por", "en", "con", "una", "los", "las", "usar", "usando", "habilidad",
        // Vietnamese
        "của", "cho", "trong", "với", "một", "dùng", "sử dụng", "kỹ năng", "giúp",
    ]
    .into_iter()
    .collect()
});

/// Python `_STOPWORDS` as a lookup set.
pub fn stopwords() -> &'static HashSet<&'static str> {
    &STOPWORDS
}

/// Unicode letters/marks/numbers: Python `unicodedata.category(ch)[0] in "LMN"`.
static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{M}\p{N}]+").expect("token regex"));

/// Tokenize like Python `_tokens`: NFKC + casefold, split on non L/M/N chars,
/// drop single-character tokens, stopwords and SEA spaceless-script tokens.
pub fn tokens(value: &str) -> Vec<String> {
    let nfkc: String = value.nfkc().collect();
    let normalized = casefold(&nfkc);
    let mut out: Vec<String> = Vec::new();
    for matched in TOKEN_RE.find_iter(&normalized) {
        let token = matched.as_str();
        if token.chars().count() > 1 && !STOPWORDS.contains(token) && !has_sea_spaceless(token) {
            out.push(token.to_string());
        }
    }
    out
}

/// Collapse common English plural/past/gerund suffixes without an external stemmer.
///
/// Only ASCII alphabetic tokens longer than four characters are touched; the
/// callers keep both the full token and this base form, so an imperfect base
/// can never remove the original exact match.
pub fn normalize_morph(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 4 || !token.is_ascii() || !token.bytes().all(|b| b.is_ascii_alphabetic()) {
        return token.to_string();
    }
    let len = chars.len();
    let ends_with = |suffix: &str| token.ends_with(suffix);
    if ends_with("ies") && len > 5 {
        let mut base: String = chars[..len - 3].iter().collect();
        base.push('y');
        return base; // categories -> category
    }
    if ends_with("ing") && len > 5 {
        let base: String = chars[..len - 3].iter().collect();
        return if base.chars().count() >= 4 {
            base
        } else {
            token.to_string()
        }; // crashing -> crash
    }
    if ends_with("eed") {
        return token.to_string(); // speed/feed are not past-tense -ed forms
    }
    if ends_with("ed") && len > 4 {
        let base: String = chars[..len - 2].iter().collect();
        return if base.chars().count() >= 4 {
            base
        } else {
            token.to_string()
        }; // failed -> fail
    }
    if ends_with("es") {
        let stem: String = chars[..len - 2].iter().collect();
        if stem.ends_with("sh") || stem.ends_with("ch") || stem.ends_with("ss") || stem.ends_with('x')
        {
            return if stem.chars().count() >= 4 {
                stem
            } else {
                token.to_string()
            }; // crashes -> crash
        }
        let base: String = chars[..len - 1].iter().collect();
        return if base.chars().count() >= 4 {
            base
        } else {
            token.to_string()
        }; // tables -> table
    }
    if ends_with("ss") {
        return token.to_string();
    }
    if ends_with("s") {
        let base: String = chars[..len - 1].iter().collect();
        return if base.chars().count() >= 4 {
            base
        } else {
            token.to_string()
        }; // keeps -> keep
    }
    token.to_string()
}

/// Add the morphological base of every token in the set (single pass).
pub fn add_morph_bases(tokens: &mut HashSet<String>) {
    let snapshot: Vec<String> = tokens.iter().cloned().collect();
    for token in snapshot {
        let base = normalize_morph(&token);
        if base != token {
            tokens.insert(base);
        }
    }
}

pub const NGRAM_SIZE: usize = 2;
pub const NGRAM_MINIMUM_DICE: f64 = 0.25;
pub const NGRAM_WEIGHT: f64 = 0.55;

/// Character n-grams of the spaceless-script part of `value`.
pub fn char_ngrams(value: &str) -> HashSet<String> {
    char_ngrams_with_size(value, NGRAM_SIZE)
}

/// `_char_ngrams(value, size)`.
pub fn char_ngrams_with_size(value: &str, size: usize) -> HashSet<String> {
    let nfkc: String = value.nfkc().collect();
    let folded = casefold(&nfkc);
    let text = spaceless_only(&folded);
    let chars: Vec<char> = text.chars().collect();
    if size == 0 || chars.len() < size {
        return HashSet::new();
    }
    let mut out: HashSet<String> = HashSet::new();
    for index in 0..=chars.len() - size {
        let gram: String = chars[index..index + size].iter().collect();
        out.insert(gram);
    }
    out
}

/// Symmetric overlap of two n-gram sets (0.0 when either side is empty).
pub fn ngram_dice(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let shared = left.intersection(right).count();
    if shared == 0 {
        return 0.0;
    }
    (2.0 * shared as f64) / ((left.len() + right.len()) as f64)
}

/// Python `round(value, digits)` for finite floats (exact decimal rounding,
/// half-to-even like CPython's `float.__round__`).
pub fn py_round(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{:.*}", digits, value)
        .parse::<f64>()
        .unwrap_or(value)
}

// ---------------------------------------------------------------------------
// Result types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct RankedCandidate {
    pub skill: SkillRecord,
    pub score: f64,
    pub reasons: Vec<String>,
    pub companions: Vec<String>,
    pub recommended_reference: Option<String>,
}

/// One row of the full lexical ranking, kept for `/skill-proof why`.
#[derive(Debug, Clone, PartialEq)]
pub struct RankRow {
    pub name: String,
    pub score: f64,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    pub status: String,
    pub reason: String,
    pub selected: Option<RankedCandidate>,
    pub candidates: Vec<RankedCandidate>,
    pub explicit: bool,
    pub required: bool,
    /// Every skill that scored above zero this turn (bounded), so a "why not X"
    /// question can be answered exactly without ever storing the prompt.
    pub rank_table: Vec<RankRow>,
    pub suggested_agent: String,
}

pub const RANK_TABLE_LIMIT: usize = 20;

/// Pilot bonus for `related_skills` companions of the previous turn's skill
/// (plan 3.6). Exposed for callers that build `companion_bonus` maps.
pub const COMPANION_BONUS: f64 = 0.04;

// `_VECTOR_BYPASS_SCORE` / `_VECTOR_BYPASS_MARGIN` are dropped together with
// the vector reranking path (see module docs).

/// Python `_rank_table`: bounded rank rows for "why not X".
pub fn rank_table(ranked: &[RankedCandidate]) -> Vec<RankRow> {
    ranked
        .iter()
        .take(RANK_TABLE_LIMIT)
        .map(|item| RankRow {
            name: item.skill.name.clone(),
            score: item.score,
            reasons: item.reasons.clone(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Overlap report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlapPair {
    pub a: String,
    pub b: String,
    pub root_a: String,
    pub root_b: String,
    pub similarity: f64,
    pub dice: f64,
    pub shared: Vec<String>,
    pub shared_count: usize,
    pub recommendation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlapReport {
    pub skills: usize,
    pub pairs_checked: usize,
    pub min_similarity: f64,
    pub limit: usize,
    pub total_found: usize,
    pub truncated: bool,
    pub exact_copies: usize,
    pub shadowed_copies: usize,
    pub pairs: Vec<OverlapPair>,
}

/// Python `_overlap_recommendation`.
pub fn overlap_recommendation(
    first: &SkillRecord,
    second: &SkillRecord,
    similarity: f64,
) -> String {
    if casefold(first.description.trim()) == casefold(second.description.trim()) {
        return "identical description: pick one name, point aliases at it, delete the other"
            .to_string();
    }
    if similarity >= 0.95 {
        return "same content in practice: keep one name and delete the other".to_string();
    }
    if first.root_id == second.root_id {
        return "same root: merge the descriptions or delete the weaker one".to_string();
    }
    "near-duplicate: merge, or differentiate the descriptions before both stay indexed".to_string()
}

/// Near-duplicate skills, so a library can be pruned with evidence.
///
/// Similarity is the Jaccard index over the union of name, description, tag,
/// and alias tokens: pure vocabulary overlap, no embeddings, no network.
pub fn overlap_report(catalog: &Catalog, min_similarity: f64, limit: usize) -> OverlapReport {
    assert!(
        (0.0..=1.0).contains(&min_similarity),
        "min_similarity must be between 0 and 1"
    );
    assert!(limit >= 1, "limit must be a positive integer");

    let threshold = min_similarity;
    let mut bags: Vec<HashSet<String>> = Vec::with_capacity(catalog.skills.len());
    for skill in &catalog.skills {
        let joined = format!(
            "{} {} {} {}",
            skill.name.replace('-', " ").replace('_', " "),
            skill.description,
            skill.tags.join(" "),
            skill.aliases.join(" ")
        );
        bags.push(tokens(&joined).into_iter().collect());
    }
    let mut diagnostics: HashMap<String, usize> = HashMap::new();
    for item in &catalog.diagnostics {
        *diagnostics.entry(item.code.clone()).or_insert(0) += 1;
    }
    let mut rows: Vec<OverlapPair> = Vec::new();
    let mut checked = 0usize;
    for left in 0..catalog.skills.len() {
        if bags[left].is_empty() {
            continue;
        }
        for right in (left + 1)..catalog.skills.len() {
            if bags[right].is_empty() {
                continue;
            }
            checked += 1;
            let shared_set: BTreeSet<&String> = bags[left].intersection(&bags[right]).collect();
            let shared: Vec<String> = shared_set.into_iter().cloned().collect();
            if shared.is_empty() {
                continue;
            }
            let shared_count = shared.len();
            let union_len = bags[left].len() + bags[right].len() - shared_count;
            let similarity = if union_len > 0 {
                shared_count as f64 / union_len as f64
            } else {
                0.0
            };
            if similarity < threshold {
                continue;
            }
            let first = &catalog.skills[left];
            let second = &catalog.skills[right];
            let mut shared_preview = shared;
            shared_preview.truncate(12);
            rows.push(OverlapPair {
                a: first.name.clone(),
                b: second.name.clone(),
                root_a: first.root_id.clone(),
                root_b: second.root_id.clone(),
                similarity: py_round(similarity, 4),
                dice: py_round(
                    (2.0 * shared_count as f64)
                        / ((bags[left].len() + bags[right].len()) as f64),
                    4,
                ),
                shared: shared_preview,
                shared_count,
                recommendation: overlap_recommendation(first, second, similarity),
            });
        }
    }
    rows.sort_by(|x, y| {
        y.similarity
            .partial_cmp(&x.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| x.a.cmp(&y.a))
            .then_with(|| x.b.cmp(&y.b))
    });
    let total = rows.len();
    let pairs: Vec<OverlapPair> = rows.into_iter().take(limit).collect();
    OverlapReport {
        skills: catalog.skills.len(),
        pairs_checked: checked,
        min_similarity: threshold,
        limit,
        total_found: total,
        truncated: total > limit,
        exact_copies: diagnostics.get("alias_skipped").copied().unwrap_or(0),
        shadowed_copies: diagnostics.get("shadowed_by_root").copied().unwrap_or(0),
        pairs,
    }
}

// ---------------------------------------------------------------------------
// Fleet agent suggestion
// ---------------------------------------------------------------------------

const FLEET_AGENT_PATTERNS: &[(&str, &[&str])] = &[];

fn parse_fleet_mapping(data: &Value) -> Option<Vec<(String, Vec<String>)>> {
    let map = data.as_object()?;
    let mut parsed: Vec<(String, Vec<String>)> = Vec::new();
    for (key, value) in map {
        if let Some(items) = value.as_array() {
            let mut keywords: Vec<String> = Vec::new();
            for item in items {
                let text = py_str(item);
                if !text.trim().is_empty() {
                    keywords.push(text.to_lowercase());
                }
            }
            parsed.push((key.clone(), keywords));
        }
    }
    Some(parsed)
}

/// Python `_load_fleet_manifest`.
pub fn load_fleet_manifest() -> Option<Vec<(String, Vec<String>)>> {
    if let Ok(env_spec) = std::env::var("SKILL_PROOF_FLEET_PROFILES") {
        let env_spec = env_spec.trim().to_string();
        if !env_spec.is_empty() {
            if env_spec.starts_with('{') {
                if let Ok(value) = serde_json::from_str::<Value>(&env_spec) {
                    return parse_fleet_mapping(&value);
                }
            } else {
                let env_path = expanduser(Path::new(&env_spec));
                if env_path.is_file() {
                    if let Ok(text) = std::fs::read_to_string(&env_path) {
                        if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            return parse_fleet_mapping(&value);
                        }
                    }
                }
            }
        }
    }
    for name in ["fleet.json", "agents.json"] {
        let path = Path::new(name);
        if path.is_file() {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if let Some(parsed) = parse_fleet_mapping(&value) {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

/// Recommend an agent based on profile root ownership, custom manifest, or query intent.
pub fn suggest_fleet_agent(
    query: &str,
    selected_skill: Option<&SkillRecord>,
    manifest: Option<&[(String, Vec<String>)]>,
    default_agent: Option<&str>,
) -> String {
    let resolved_default = match default_agent {
        Some(agent) => agent.to_string(),
        None => std::env::var("SKILL_PROOF_DEFAULT_AGENT")
            .unwrap_or_else(|_| "default".to_string()),
    };
    // 1. Profile root ownership takes precedence: the agent holding the skill owns execution
    if let Some(skill) = selected_skill {
        if skill.root_id.starts_with("profile-") {
            return skill.root_id["profile-".len()..].to_string();
        }
    }

    // 2. Configured manifest, optional env/file fleet profile, or neutral default
    let loaded: Vec<(String, Vec<String>)>;
    let patterns: &[(String, Vec<String>)] = match manifest {
        Some(manifest) => manifest,
        None => {
            loaded = load_fleet_manifest().unwrap_or_else(|| {
                FLEET_AGENT_PATTERNS
                    .iter()
                    .map(|(agent, keywords)| {
                        (
                            (*agent).to_string(),
                            keywords.iter().map(|k| (*k).to_string()).collect(),
                        )
                    })
                    .collect()
            });
            &loaded
        }
    };

    let mut tokens_set: HashSet<String> = tokens(query).into_iter().collect();
    let query_lower = query.to_lowercase();
    let skill_name = selected_skill.map(|s| s.name.as_str()).unwrap_or("");
    let skill_lower = skill_name.to_lowercase();
    if !skill_lower.is_empty() {
        let cleaned = skill_lower.replace('-', " ").replace('_', " ");
        tokens_set.extend(tokens(&cleaned));
    }
    for (agent, keywords) in patterns {
        for keyword in keywords {
            if tokens_set.contains(keyword)
                || query_lower.contains(keyword.as_str())
                || (!skill_lower.is_empty() && skill_lower.contains(keyword.as_str()))
            {
                return agent.clone();
            }
        }
    }
    resolved_default
}

// ---------------------------------------------------------------------------
// Catalog index
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SkillTokens {
    pub name: HashSet<String>,
    pub tags: HashSet<String>,
    pub description: HashSet<String>,
    pub aliases: HashSet<String>,
}

fn field_tokens(value: &str, morph: bool) -> HashSet<String> {
    let mut set: HashSet<String> = tokens(value).into_iter().collect();
    if morph {
        add_morph_bases(&mut set);
    }
    set
}

/// Parsed token sets per skill field (Python `_skill_tokens_cache`).
pub fn skill_tokens_cache(
    name: &str,
    tags: &[String],
    description: &str,
    aliases: &[String],
) -> SkillTokens {
    SkillTokens {
        // Names stay exact: a base form in a short structured name widens the
        // 0.58-weight field too aggressively (measured false-selection drift).
        name: field_tokens(&name.replace('-', " ").replace('_', " "), false),
        tags: field_tokens(&tags.join(" "), true),
        description: field_tokens(description, true),
        aliases: field_tokens(&aliases.join(" "), true),
    }
}

/// Normalized skill names that occur more than once in the catalog.
pub fn catalog_duplicate_names(skills: &[SkillRecord]) -> HashSet<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for skill in skills {
        *counts.entry(skill.normalized_name.clone()).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, _)| name)
        .collect()
}

/// `_skill_spaceless_ngrams(description, tags, aliases)`.
pub fn skill_spaceless_ngrams(
    description: &str,
    tags: &[String],
    aliases: &[String],
) -> HashSet<String> {
    let joined = format!("{} {} {}", description, tags.join(" "), aliases.join(" "));
    char_ngrams(&joined)
}

/// `_catalog_document_frequency(skills)`: token document frequency + total docs.
pub fn catalog_document_frequency(skills: &[SkillRecord]) -> (HashMap<String, usize>, usize) {
    let mut document_frequency: HashMap<String, usize> = HashMap::new();
    for skill in skills {
        let parsed = skill_tokens_cache(&skill.name, &skill.tags, &skill.description, &skill.aliases);
        let mut seen: HashSet<&String> = HashSet::new();
        for token in parsed
            .name
            .iter()
            .chain(parsed.tags.iter())
            .chain(parsed.description.iter())
        {
            if seen.insert(token) {
                *document_frequency.entry(token.clone()).or_insert(0) += 1;
            }
        }
    }
    (document_frequency, skills.len().max(1))
}

#[derive(Debug, Clone)]
pub struct CatalogIndex {
    pub token_postings: HashMap<String, Vec<usize>>,
    pub ngram_postings: HashMap<String, Vec<usize>>,
    pub alias_phrases: Vec<Vec<String>>,
    pub name_norms: Vec<String>,
    pub desc_norms: Vec<String>,
    pub name_to_index: HashMap<String, usize>,
    pub synonym_terms: HashMap<String, Vec<String>>,
}

fn dedup_preserve(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

/// Immutable lookup tables derived from a catalog's skills (built per call;
/// Python builds it once on `Catalog.__post_init__`).
pub fn build_catalog_index(skills: &[SkillRecord]) -> CatalogIndex {
    let mut token_postings: HashMap<String, Vec<usize>> = HashMap::new();
    let mut ngram_postings: HashMap<String, Vec<usize>> = HashMap::new();
    let mut alias_phrases: Vec<Vec<String>> = Vec::with_capacity(skills.len());
    let mut name_norms: Vec<String> = Vec::with_capacity(skills.len());
    let mut desc_norms: Vec<String> = Vec::with_capacity(skills.len());
    let mut name_to_index: HashMap<String, usize> = HashMap::new();
    let mut synonym_terms: HashMap<String, Vec<String>> = HashMap::new();
    let default_syns = default_synonyms();

    for (position, skill) in skills.iter().enumerate() {
        let norm_name = normalize_identifier(&skill.name);
        name_norms.push(norm_name.clone());
        name_to_index.entry(norm_name).or_insert(position);
        desc_norms.push(normalize_identifier(&skill.description));
        let parsed = skill_tokens_cache(&skill.name, &skill.tags, &skill.description, &skill.aliases);
        let extra: Vec<String> = default_syns
            .get(&skill.normalized_name)
            .cloned()
            .unwrap_or_default();
        if !extra.is_empty() {
            synonym_terms.insert(skill.normalized_name.clone(), extra.clone());
        }
        let merged_terms: Vec<String> = dedup_preserve(
            skill
                .aliases
                .iter()
                .cloned()
                .chain(extra.iter().cloned()),
        );
        alias_phrases.push(dedup_preserve(
            merged_terms
                .iter()
                .map(|alias| normalize_identifier(alias))
                .filter(|norm| !norm.is_empty()),
        ));
        let mut alias_tokens = parsed.aliases.clone();
        if !extra.is_empty() {
            let mut merged_tokens: HashSet<String> =
                tokens(&merged_terms.join(" ")).into_iter().collect();
            add_morph_bases(&mut merged_tokens);
            alias_tokens.extend(merged_tokens);
        }
        for token in parsed
            .name
            .iter()
            .chain(parsed.tags.iter())
            .chain(parsed.description.iter())
            .chain(alias_tokens.iter())
        {
            token_postings
                .entry(token.clone())
                .or_default()
                .push(position);
        }
        for gram in skill_spaceless_ngrams(&skill.description, &skill.tags, &merged_terms) {
            ngram_postings
                .entry(gram)
                .or_default()
                .push(position);
        }
    }
    CatalogIndex {
        token_postings,
        ngram_postings,
        alias_phrases,
        name_norms,
        desc_norms,
        name_to_index,
        synonym_terms,
    }
}

/// Skill positions that could score above zero for this query.
///
/// Keep this in lockstep with the scoring body in [`rank`]: every signal that
/// can add score needs a candidate source here, or a matching skill is pruned.
pub fn candidate_indices(
    index: &CatalogIndex,
    query_tokens: &HashSet<String>,
    query_ngrams: &HashSet<String>,
    normalized_query: &str,
    synonyms: &HashMap<String, Vec<String>>,
) -> HashSet<usize> {
    let mut candidates: HashSet<usize> = HashSet::new();
    for token in query_tokens {
        if let Some(hit) = index.token_postings.get(token) {
            candidates.extend(hit.iter().copied());
        }
    }
    if !query_ngrams.is_empty() {
        for gram in query_ngrams {
            if let Some(hit) = index.ngram_postings.get(gram) {
                candidates.extend(hit.iter().copied());
            }
        }
    }
    if !synonyms.is_empty() {
        let empty: Vec<String> = Vec::new();
        for (name, terms) in synonyms {
            let norm = normalize_identifier(name);
            let Some(&position) = index.name_to_index.get(&norm) else {
                continue;
            };
            let known = index.synonym_terms.get(&norm).unwrap_or(&empty);
            if terms.as_slice() != known.as_slice() {
                candidates.insert(position);
            }
        }
    }
    if normalized_query.is_empty() {
        return candidates;
    }
    if candidates.len() == index.name_norms.len() {
        // Everything already matched on tokens: no substring pass can add value.
        return candidates;
    }
    for (position, norm_name) in index.name_norms.iter().enumerate() {
        if candidates.contains(&position) {
            continue;
        }
        if !norm_name.is_empty() && normalized_query.contains(norm_name.as_str()) {
            candidates.insert(position);
            continue;
        }
        let norm_desc = &index.desc_norms[position];
        if !norm_desc.is_empty()
            && (normalized_query.contains(norm_desc.as_str())
                || norm_desc.contains(normalized_query))
        {
            candidates.insert(position);
            continue;
        }
        for phrase in &index.alias_phrases[position] {
            if normalized_query.contains(phrase.as_str()) || phrase.contains(normalized_query) {
                candidates.insert(position);
                break;
            }
        }
    }
    candidates
}

// ---------------------------------------------------------------------------
// Ranking
// ---------------------------------------------------------------------------

/// `_match_sub_skill_ref(skill, query, normalized_query)`.
pub fn match_sub_skill_ref(
    skill: &SkillRecord,
    query: &str,
    normalized_query: &str,
) -> Option<String> {
    if skill.sub_skills.is_empty() {
        return None;
    }
    // Pass 1: exact sub-skill slug match in query (longest slug wins).
    let mut sorted_subs: Vec<&(String, String)> = skill.sub_skills.iter().collect();
    sorted_subs.sort_by_key(|(slug, _)| std::cmp::Reverse(slug.chars().count()));
    for (sub_slug, rel_ref) in sorted_subs {
        let norm_sub = normalize_identifier(sub_slug);
        if !norm_sub.is_empty() && identifier_in_query(&norm_sub, normalized_query, None) {
            return Some(rel_ref.clone());
        }
    }
    // Pass 2: token overlap against distinctive sub-skill slug tokens.
    let q_tokens: HashSet<String> = tokens(query).into_iter().collect();
    if q_tokens.is_empty() {
        return None;
    }
    let hub_name = skill.name.replace('-', " ").replace('_', " ");
    let hub_tokens: HashSet<String> = tokens(&hub_name).into_iter().collect();
    let mut best_ref: Option<String> = None;
    let mut best_score = 0.0f64;
    for (sub_slug, rel_ref) in &skill.sub_skills {
        let slug_clean = sub_slug.replace('-', " ").replace('_', " ");
        let sub_tokens: Vec<String> = tokens(&slug_clean)
            .into_iter()
            .filter(|token| !hub_tokens.contains(token) && token.chars().count() >= 3)
            .collect();
        if sub_tokens.is_empty() {
            continue;
        }
        let hits = sub_tokens
            .iter()
            .filter(|token| q_tokens.contains(*token))
            .count();
        if hits == 0 {
            continue;
        }
        // Require either all distinctive tokens matched (for 1-token sub-slugs)
        // or >= 2 distinctive tokens matched for multi-word sub-slugs.
        if hits == sub_tokens.len() || hits >= 2 {
            let ratio = hits as f64 / sub_tokens.len() as f64;
            let score = hits as f64 + ratio;
            if score > best_score {
                best_score = score;
                best_ref = Some(rel_ref.clone());
            }
        }
    }
    best_ref
}

/// `_resolve_companions(skill, catalog)`.
pub fn resolve_companions(skill: &SkillRecord, catalog: &Catalog) -> Vec<String> {
    if skill.related_skills.is_empty() {
        return Vec::new();
    }
    let known_names: HashSet<&str> = catalog
        .skills
        .iter()
        .map(|s| s.normalized_name.as_str())
        .collect();
    let mut valid: Vec<String> = Vec::new();
    for rel in &skill.related_skills {
        let norm = normalize_identifier(rel);
        if known_names.contains(norm.as_str()) && norm != skill.normalized_name {
            valid.push(rel.clone());
        }
    }
    valid
}

/// True when some catalog skill name or alias appears verbatim in `text`.
pub fn text_names_skill(catalog: &Catalog, text: &str) -> bool {
    for skill in &catalog.skills {
        if identifier_in_query(&skill.name, text, None) {
            return true;
        }
        if skill
            .aliases
            .iter()
            .any(|alias| identifier_in_query(alias, text, None))
        {
            return true;
        }
    }
    false
}

/// True when the skill's name or one of its aliases appears in `text`.
pub fn skill_mentioned(skill: &SkillRecord, text: &str) -> bool {
    identifier_in_query(&skill.name, text, None)
        || skill
            .aliases
            .iter()
            .any(|alias| identifier_in_query(alias, text, None))
}

fn sort_ranked(ranked: &mut [RankedCandidate]) {
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.skill.skill_id.cmp(&b.skill.skill_id))
            .then_with(|| a.skill.relative_path.cmp(&b.skill.relative_path))
    });
}

/// Precomputed catalog tables for repeated ranking calls.
///
/// Python builds `CatalogIndex` once on `Catalog.__post_init__` and caches
/// document frequencies; Rust's `Catalog` is a plain data struct, so callers
/// that run more than one query (CLI, engine, benchmarks) build this once and
/// call [`select_skill_with_context`] / [`rank_with_context`].
#[derive(Debug, Clone)]
pub struct RankContext {
    pub index: CatalogIndex,
    pub duplicate_names: HashSet<String>,
    pub document_frequency: HashMap<String, usize>,
    pub total_documents: usize,
    /// Tokenised fields per skill, index-aligned with `catalog.skills`
    /// (Python's `_skill_tokens_cache` lru_cache).
    pub skill_tokens: Vec<SkillTokens>,
}

pub fn build_rank_context(catalog: &Catalog) -> RankContext {
    let (document_frequency, total_documents) = catalog_document_frequency(&catalog.skills);
    let skill_tokens = catalog
        .skills
        .iter()
        .map(|s| skill_tokens_cache(&s.name, &s.tags, &s.description, &s.aliases))
        .collect();
    RankContext {
        index: build_catalog_index(&catalog.skills),
        duplicate_names: catalog_duplicate_names(&catalog.skills),
        document_frequency,
        total_documents,
        skill_tokens,
    }
}

/// Full lexical ranking (`_rank`). `synonyms = None` means "no synonym map",
/// exactly like Python `_rank(..., synonyms=None)` (which coerces to `{}`);
/// `select_skill` is what substitutes [`default_synonyms`].
pub fn rank(
    catalog: &Catalog,
    query: &str,
    synonyms: Option<&HashMap<String, Vec<String>>>,
    exclude: &[String],
    preferred: Option<&str>,
    preferred_bonus: f64,
) -> Vec<RankedCandidate> {
    let ctx = build_rank_context(catalog);
    rank_with_context(catalog, &ctx, query, synonyms, exclude, preferred, preferred_bonus)
}

/// [`rank`] with precomputed catalog tables.
pub fn rank_with_context(
    catalog: &Catalog,
    ctx: &RankContext,
    query: &str,
    synonyms: Option<&HashMap<String, Vec<String>>>,
    exclude: &[String],
    preferred: Option<&str>,
    preferred_bonus: f64,
) -> Vec<RankedCandidate> {
    let empty_synonyms: HashMap<String, Vec<String>> = HashMap::new();
    let synonyms: &HashMap<String, Vec<String>> = match synonyms {
        Some(map) => map,
        None => &empty_synonyms,
    };
    let excluded: HashSet<String> = normalize_identifiers(exclude.iter()).into_iter().collect();
    let preferred_normalized = match preferred {
        Some(value) if !value.is_empty() => normalize_identifier(value),
        _ => String::new(),
    };
    let bonus = preferred_bonus.max(0.0);
    let mut query_tokens: HashSet<String> = tokens(query).into_iter().collect();
    expand_query_concepts(query, &mut query_tokens);
    add_morph_bases(&mut query_tokens);
    let query_ngrams = char_ngrams(query);
    let normalized_query = normalize_identifier(query);
    let duplicate_names = &ctx.duplicate_names;
    let (document_frequency, total_documents) = (&ctx.document_frequency, ctx.total_documents);
    let mut token_weights: HashMap<String, f64> = HashMap::new();
    for token in &query_tokens {
        let df = document_frequency.get(token).copied().unwrap_or(0) as f64;
        let weight = ((total_documents as f64 + 1.0) / (df + 1.0)).ln() + 1.0;
        token_weights.insert(token.clone(), weight);
    }
    let query_weight: f64 = if query_tokens.is_empty() {
        0.0
    } else {
        token_weights.values().sum()
    };

    let index = &ctx.index;
    let candidates = candidate_indices(
        index,
        &query_tokens,
        &query_ngrams,
        &normalized_query,
        synonyms,
    );

    let has_negation = query_might_contain_negation(query);
    let persistent_vetoes = memcore_skill_vetoes();
    let mut ranked: Vec<RankedCandidate> = Vec::new();

    let calc_coverage = |field: &HashSet<String>| -> f64 {
        let mut matched_weight = 0.0f64;
        for token in &query_tokens {
            if field.contains(token) {
                matched_weight += token_weights.get(token).copied().unwrap_or(0.0);
            }
        }
        if matched_weight > 0.0 {
            matched_weight / query_weight
        } else {
            0.0
        }
    };

    let mut positions: Vec<usize> = candidates.into_iter().collect();
    positions.sort_unstable();
    for position in positions {
        let skill = &catalog.skills[position];
        if duplicate_names.contains(&skill.normalized_name)
            || excluded.contains(&skill.normalized_name)
        {
            continue;
        }
        let parsed = &ctx.skill_tokens[position];
        let (alias_terms, alias_tokens): (Vec<String>, HashSet<String>) = if synonyms.is_empty() {
            (skill.aliases.clone(), parsed.aliases.clone())
        } else {
            let mut extra_parts: Vec<String> = synonyms
                .get(&skill.normalized_name)
                .cloned()
                .unwrap_or_default();
            for sub_alias in &skill.aliases {
                let sub_norm = normalize_identifier(sub_alias);
                if !sub_norm.is_empty() {
                    if let Some(extra) = synonyms.get(&sub_norm) {
                        extra_parts.extend(extra.iter().cloned());
                    }
                }
            }
            if extra_parts.is_empty() {
                (skill.aliases.clone(), parsed.aliases.clone())
            } else {
                let merged: Vec<String> = dedup_preserve(
                    skill
                        .aliases
                        .iter()
                        .cloned()
                        .chain(extra_parts.iter().cloned()),
                );
                let toks: HashSet<String> = tokens(&merged.join(" ")).into_iter().collect();
                (merged, toks)
            }
        };
        if (has_negation || !persistent_vetoes.is_empty())
            && skill_is_negated(
                &skill.name,
                query,
                &alias_terms,
                Some(normalized_query.as_str()),
            )
        {
            continue;
        }
        let mut reasons: Vec<String> = Vec::new();
        let mut score = 0.0f64;

        // Only computed when the query itself contains a spaceless script, so
        // spaced-language turns pay nothing for this path.
        if !query_ngrams.is_empty() {
            let field_ngrams =
                skill_spaceless_ngrams(&skill.description, &skill.tags, &alias_terms);
            let dice = ngram_dice(&query_ngrams, &field_ngrams);
            if dice >= NGRAM_MINIMUM_DICE {
                score += NGRAM_WEIGHT * dice;
                reasons.push("spaceless_script_overlap".to_string());
            }
        }

        let norm_name = &index.name_norms[position];
        if !norm_name.is_empty()
            && normalized_query.contains(norm_name.as_str())
            && identifier_pattern(norm_name).is_match(&normalized_query)
        {
            score += 0.92;
            reasons.push("exact_name_in_query".to_string());
        }

        let normalized_description = &index.desc_norms[position];
        if phrase_present(normalized_description, &normalized_query)
            || phrase_present(&normalized_query, normalized_description)
        {
            score += 0.76;
            reasons.push("description_phrase".to_string());
        }

        for alias in &alias_terms {
            let normalized_alias = normalize_identifier(alias);
            if !normalized_alias.is_empty()
                && (phrase_present(&normalized_alias, &normalized_query)
                    || phrase_present(&normalized_query, &normalized_alias))
            {
                score += 0.74;
                reasons.push("alias_phrase".to_string());
                break;
            }
        }

        if !query_tokens.is_empty() && query_weight != 0.0 {
            let name_coverage = calc_coverage(&parsed.name);
            let tag_coverage = calc_coverage(&parsed.tags);
            let description_coverage = calc_coverage(&parsed.description);
            let alias_coverage = if !alias_terms.is_empty() {
                calc_coverage(&alias_tokens)
            } else {
                0.0
            };
            if name_coverage > 0.0 {
                score += 0.58 * name_coverage;
                reasons.push("name_terms".to_string());
            }
            if tag_coverage > 0.0 {
                score += 0.22 * tag_coverage;
                reasons.push("tag_terms".to_string());
            }
            if alias_coverage > 0.0 {
                score += 0.22 * alias_coverage;
                reasons.push("alias_terms".to_string());
            }
            if description_coverage > 0.0 {
                score += 0.34 * description_coverage;
                reasons.push("description_terms".to_string());
            }
        }

        // A focused skill only wins when it is already a plausible candidate:
        // focus nudges the ranking, it never hijacks an unrelated turn.
        if bonus > 0.0 && score > 0.0 && skill.normalized_name == preferred_normalized {
            score += bonus;
            reasons.push("dialogue_focus".to_string());
        }

        if score > 0.0 {
            let rec_ref = match_sub_skill_ref(skill, query, &normalized_query);
            if rec_ref.is_some() {
                reasons.push("sub_skill_ref".to_string());
            }
            ranked.push(RankedCandidate {
                skill: skill.clone(),
                score: py_round(score.min(1.0), 6),
                reasons,
                companions: Vec::new(),
                recommended_reference: rec_ref,
            });
        }
    }
    sort_ranked(&mut ranked);
    ranked
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SelectOptions {
    pub explicit_names: Vec<String>,
    pub min_score: f64,
    pub min_margin: f64,
    pub limit: usize,
    /// `None` = [`default_synonyms`]; `Some(empty)` = no synonyms (Python `{}`).
    pub synonyms: Option<HashMap<String, Vec<String>>>,
    pub exclude: Vec<String>,
    pub preferred: Option<String>,
    pub preferred_bonus: f64,
    pub companion_bonus: Option<HashMap<String, f64>>,
    pub agent_manifest: Option<Vec<(String, Vec<String>)>>,
}

impl Default for SelectOptions {
    fn default() -> Self {
        SelectOptions {
            explicit_names: Vec::new(),
            min_score: 0.28,
            min_margin: 0.05,
            limit: 3,
            synonyms: None,
            exclude: Vec::new(),
            preferred: None,
            preferred_bonus: 0.0,
            companion_bonus: None,
            agent_manifest: None,
        }
    }
}

impl SelectOptions {
    pub fn new() -> SelectOptions {
        SelectOptions::default()
    }
}

fn blocked_selection(
    reason: &str,
    query: &str,
    manifest: Option<&[(String, Vec<String>)]>,
) -> Selection {
    Selection {
        status: "blocked".to_string(),
        reason: reason.to_string(),
        selected: None,
        candidates: Vec::new(),
        explicit: true,
        required: true,
        rank_table: Vec::new(),
        suggested_agent: suggest_fleet_agent(query, None, manifest, None),
    }
}

/// Choose one skill conservatively or return a reason for not choosing.
///
/// Lexical-only: the Python `vector_index` parameter and RRF hybrid path are
/// dropped (see module docs).
pub fn select_skill(catalog: &Catalog, query: &str, options: &SelectOptions) -> Selection {
    select_skill_inner(catalog, None, query, options)
}

/// [`select_skill`] with precomputed catalog tables (build once with [`build_rank_context`]).
pub fn select_skill_with_context(
    catalog: &Catalog,
    ctx: &RankContext,
    query: &str,
    options: &SelectOptions,
) -> Selection {
    select_skill_inner(catalog, Some(ctx), query, options)
}

fn select_skill_inner(
    catalog: &Catalog,
    ctx: Option<&RankContext>,
    query: &str,
    options: &SelectOptions,
) -> Selection {
    assert!(
        (0.0..=1.0).contains(&options.min_score),
        "min_score must be between 0 and 1"
    );
    assert!(
        (0.0..=1.0).contains(&options.min_margin),
        "min_margin must be between 0 and 1"
    );
    assert!(options.limit >= 1, "limit must be a positive integer");

    let contrastive = contrastive_split(query, |side| text_names_skill(catalog, side));
    let (scoring_query, negative_text): (&str, &str) = match &contrastive {
        Some((positive, negative)) => (positive.as_str(), negative.as_str()),
        None => (query, ""),
    };
    let mut unique_explicit: Vec<String> = Vec::new();
    let mut seen_explicit: HashSet<String> = HashSet::new();
    for name in &options.explicit_names {
        let normalized = normalize_identifier(name);
        if !normalized.is_empty() && seen_explicit.insert(normalized) {
            unique_explicit.push(name.clone());
        }
    }
    let effective_synonyms: &HashMap<String, Vec<String>> = match &options.synonyms {
        Some(map) => map,
        None => default_synonyms(),
    };
    let manifest = options.agent_manifest.as_deref();

    // A vetoed explicit name ("don't use $X") is not a request: drop it and
    // fall through to lexical ranking instead of selecting it.
    let mut requested: Vec<String> = unique_explicit
        .iter()
        .filter(|name| !skill_is_negated(name, query, &[], None))
        .cloned()
        .collect();
    if contrastive.is_some() {
        // A name mentioned only in the rejected clause is not a request.
        requested.retain(|name| identifier_in_query(name, scoring_query, None));
    }
    if requested.len() > 1 {
        return blocked_selection("multiple_explicit_skills", query, manifest);
    }
    if let Some(name) = requested.first() {
        let matches = catalog.by_name(name, normalize_identifier);
        if !matches.is_empty() {
            if matches.len() > 1 {
                return blocked_selection("ambiguous_explicit_skill", query, manifest);
            }
            let skill: SkillRecord = (*matches[0]).clone();
            let companions = resolve_companions(&skill, catalog);
            let rec_ref = match_sub_skill_ref(&skill, query, &normalize_identifier(query));
            let candidate = RankedCandidate {
                skill: skill.clone(),
                score: 1.0,
                reasons: vec!["explicit_name".to_string()],
                companions,
                recommended_reference: rec_ref,
            };
            return Selection {
                status: "selected".to_string(),
                reason: "explicit_skill".to_string(),
                selected: Some(candidate.clone()),
                candidates: vec![candidate],
                explicit: true,
                required: true,
                rank_table: Vec::new(),
                suggested_agent: suggest_fleet_agent(query, Some(&skill), manifest, None),
            };
        }
        let alias_matches = catalog_by_alias(catalog, name);
        if alias_matches.is_empty() {
            return blocked_selection("unknown_explicit_skill", query, manifest);
        }
        if alias_matches.len() > 1 {
            return blocked_selection("ambiguous_explicit_skill", query, manifest);
        }
        let (hub_skill, ref_path) = alias_matches[0].clone();
        let companions = resolve_companions(&hub_skill, catalog);
        let candidate = RankedCandidate {
            skill: hub_skill.clone(),
            score: 1.0,
            reasons: vec![
                "explicit_alias".to_string(),
                format!("alias:{name}"),
            ],
            companions,
            recommended_reference: ref_path,
        };
        return Selection {
            status: "selected".to_string(),
            reason: "explicit_skill_alias".to_string(),
            selected: Some(candidate.clone()),
            candidates: vec![candidate],
            explicit: true,
            required: true,
            rank_table: Vec::new(),
            suggested_agent: suggest_fleet_agent(query, Some(&hub_skill), manifest, None),
        };
    }
    let owned_ctx: RankContext;
    let ctx: &RankContext = match ctx {
        Some(c) => c,
        None => {
            owned_ctx = build_rank_context(catalog);
            &owned_ctx
        }
    };
    if !unique_explicit.is_empty() && requested.is_empty() {
        // Every explicit name was vetoed: lexical ranking (which also skips
        // vetoed skills) decides; an explicit-only veto must not select.
        let ranked_vetoed = rank_with_context(
            catalog,
            ctx,
            scoring_query,
            Some(effective_synonyms),
            &options.exclude,
            options.preferred.as_deref(),
            options.preferred_bonus,
        );
        let table = rank_table(&ranked_vetoed);
        let candidates: Vec<RankedCandidate> = ranked_vetoed
            .iter()
            .take(options.limit)
            .cloned()
            .collect();
        return Selection {
            status: "no_match".to_string(),
            reason: "negated_skill".to_string(),
            selected: None,
            candidates,
            explicit: false,
            required: false,
            rank_table: table,
            suggested_agent: suggest_fleet_agent(query, None, manifest, None),
        };
    }

    let mut ranked = rank_with_context(
        catalog,
        ctx,
        scoring_query,
        Some(effective_synonyms),
        &options.exclude,
        options.preferred.as_deref(),
        options.preferred_bonus,
    );

    if !negative_text.is_empty() {
        // Plan 3.2: skills named only in the rejected clause never win the turn.
        ranked.retain(|candidate| {
            !(skill_mentioned(&candidate.skill, negative_text)
                && !skill_mentioned(&candidate.skill, scoring_query))
        });
    }
    if let Some(companion_bonus) = &options.companion_bonus {
        if !companion_bonus.is_empty() {
            let mut boosted: Vec<RankedCandidate> = Vec::with_capacity(ranked.len());
            for candidate in ranked {
                let bonus = companion_bonus
                    .get(&candidate.skill.normalized_name)
                    .copied()
                    .unwrap_or(0.0)
                    .max(0.0);
                if bonus > 0.0 && candidate.score > 0.0 {
                    let mut updated = candidate;
                    updated.score = py_round(updated.score + bonus, 4);
                    updated.reasons.push("companion_handoff".to_string());
                    boosted.push(updated);
                } else {
                    boosted.push(candidate);
                }
            }
            sort_ranked(&mut boosted);
            ranked = boosted;
        }
    }
    let table = rank_table(&ranked);
    let persistent_vetoes = memcore_skill_vetoes();
    if ranked.is_empty() || ranked[0].score < options.min_score {
        let negated_in_query = query_might_contain_negation(query)
            && catalog.skills.iter().any(|skill| {
                let mut aliases: Vec<String> = skill.aliases.clone();
                if let Some(extra) = effective_synonyms.get(&skill.normalized_name) {
                    aliases.extend(extra.iter().cloned());
                }
                skill_is_negated(&skill.name, query, &aliases, None)
            });
        let persistent_blocked_match = !persistent_vetoes.is_empty()
            && catalog.skills.iter().any(|skill| {
                persistent_vetoes.contains(&normalize_identifier(&skill.name).replace('_', "-"))
                    && skill_mentioned(skill, query)
            });
        let reason = if negated_in_query || persistent_blocked_match {
            "negated_skill"
        } else {
            "below_threshold"
        };
        return Selection {
            status: "no_match".to_string(),
            reason: reason.to_string(),
            selected: None,
            candidates: ranked.iter().take(options.limit).cloned().collect(),
            explicit: false,
            required: false,
            rank_table: table,
            suggested_agent: suggest_fleet_agent(query, None, manifest, None),
        };
    }
    if ranked.len() > 1 && ranked[0].score - ranked[1].score < options.min_margin {
        return Selection {
            status: "ambiguous".to_string(),
            reason: "insufficient_margin".to_string(),
            selected: None,
            candidates: ranked.iter().take(options.limit).cloned().collect(),
            explicit: false,
            required: false,
            rank_table: table,
            suggested_agent: suggest_fleet_agent(query, None, manifest, None),
        };
    }
    let top = ranked[0].clone();
    let companions = resolve_companions(&top.skill, catalog);
    let mut top_with_companions = top.clone();
    top_with_companions.companions = companions;
    let mut candidates: Vec<RankedCandidate> = vec![top_with_companions.clone()];
    candidates.extend(
        ranked
            .iter()
            .skip(1)
            .take(options.limit.saturating_sub(1))
            .cloned(),
    );
    Selection {
        status: "selected".to_string(),
        reason: "lexical_match".to_string(),
        selected: Some(top_with_companions),
        candidates,
        explicit: false,
        required: false,
        rank_table: table,
        suggested_agent: suggest_fleet_agent(query, Some(&top.skill), manifest, None),
    }
}

/// Convenience wrapper: `select_skill(catalog, query)` with Python defaults.
pub fn select_skill_default(catalog: &Catalog, query: &str) -> Selection {
    select_skill(catalog, query, &SelectOptions::default())
}
