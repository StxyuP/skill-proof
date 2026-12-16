//! Routing engine: turn state, receipts, guard policy, proof runs and audit.
//!
//! Port of `SkillProofEngine` from `skill_proof/core.py` (the Python package on
//! `main` is the behavioral oracle; checked by `scripts/parity/engine_parity.py`).
//!
//! Deliberate omissions / simplifications (documented for parity):
//! - `VectorIndex` is dropped entirely: selection is lexical-only, exactly
//!   like Python with `vector_index=None` (the embedding provider is `off` on
//!   this host). `vector_trace` keeps the fixed `provider_off` shape so
//!   receipts keep their schema.
//! - `_dialogue._SessionMemory` was cut from `dialogue.rs`; a small equivalent
//!   (stack, focus, focus_remaining) lives here and implements the same focus
//!   bonus, companion handoff and dialogue-reference resolution core.py needs.
//! - `catalog.rs`'s `scan_catalog_with` has no per-file cache or tree
//!   fingerprint, so `performance.cache_hits` / `cache_misses` are
//!   approximations and the per-file reuse path is replaced by the whole
//!   catalog TTL cache (`catalog_ttl_reuse`), which is behavior and is kept.
//!   Parity compares receipts without those cache/timing counters.
//! - `lru_cache` / module caches may be recomputed; the engine's in-memory
//!   catalog cache is kept because it is observable (`latest_catalog`,
//!   `catalog_ttl_reuse`).
//! - Validation errors (`ValueError` in Python) panic with the same message.
//! - `log_skill_telemetry` is best-effort and writes compact JSON (key order
//!   differs from Python's insertion order; the file is not part of parity).
//! - `observe_tool_result` takes a JSON `Value` as `result`; Python `bytes`
//!   payloads have no JSON equivalent and are treated like strings.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::catalog::{
    bundle_sha256, extract_explicit_skill_names, is_within, load_disabled_skills,
    normalize_identifier, normalize_identifiers, parse_skill, scan_catalog_with, sha256_hex,
    suggest_roots, DEFAULT_MAX_SKILL_BYTES, HUB_LOCK_MAX_BYTES,
};
use crate::compliance::{default_policy_store, GuardResult, PolicyStore};
use crate::contract::{parse_contract, ProofContract};
use crate::dialogue::{
    expanduser, home_dir, parse_dialogue_reference, release_remainder, skill_is_negated,
    DialogueReference,
};
use crate::models::{Catalog, Diagnostic, SkillInvariants, SkillRecord};
use crate::proof::{
    check_claim_contradiction, evaluate_contract, extract_event_command_default, extract_event_path,
    ExecutionEvent, GoalRun,
};
use crate::pycompat::{py_str, py_truthy, truncate_chars};
use crate::ranking::{
    default_synonyms, load_user_synonyms, overlap_report, py_round, select_skill, RankRow,
    RankedCandidate, SelectOptions, Selection, COMPANION_BONUS, RANK_TABLE_LIMIT,
};

// ---------------------------------------------------------------------------
// Public result / option types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TurnStart {
    pub selection: Selection,
    pub context: String,
    pub errors: Vec<String>,
}

pub struct EngineOptions {
    pub mode: String,
    pub min_score: f64,
    pub min_margin: f64,
    pub max_candidates: usize,
    pub max_skill_bytes: usize,
    pub context_budget_bytes: usize,
    pub observed_tool_limit: usize,
    pub retained_turn_limit: usize,
    pub invariants: Option<HashMap<String, SkillInvariants>>,
    pub hub_lock_path: Option<PathBuf>,
    pub synonyms: Option<HashMap<String, Vec<String>>>,
    pub session_memory: bool,
    pub focus_turns: i64,
    pub disabled: Option<Vec<String>>,
    pub clock: Option<Box<dyn Fn() -> f64 + Send + Sync>>,
    pub policy_store: Option<Box<dyn PolicyStore + Send>>,
    pub block_modified_hub_skills: bool,
    pub catalog_cache_ttl_ms: f64,
    pub agent_routing: Option<Vec<(String, Vec<String>)>>,
    pub telemetry_enabled: bool,
    pub telemetry_dir: Option<PathBuf>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions {
            mode: "nudge".to_string(),
            min_score: 0.28,
            min_margin: 0.05,
            max_candidates: 3,
            max_skill_bytes: DEFAULT_MAX_SKILL_BYTES,
            context_budget_bytes: 1200,
            observed_tool_limit: 16,
            retained_turn_limit: 100,
            invariants: None,
            hub_lock_path: None,
            synonyms: None,
            session_memory: true,
            focus_turns: 5,
            disabled: None,
            clock: None,
            policy_store: None,
            block_modified_hub_skills: false,
            catalog_cache_ttl_ms: 300000.0,
            agent_routing: None,
            telemetry_enabled: false,
            telemetry_dir: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Session memory (cut from dialogue.rs) and turn state
// ---------------------------------------------------------------------------

const SESSION_LIMIT: usize = 64;
const STACK_LIMIT: usize = 10;
const FILTERED_VIEW_LIMIT: usize = 64;
const FOCUS_BONUS: f64 = 0.20;
const FOCUS_BONUS_STEP: f64 = 0.04;
const FOCUS_BONUS_FLOOR: f64 = 0.04;
const SKILL_TOOLS: &[&str] = &["skill_view", "skills_list", "skill_search", "skill_manage"];

#[derive(Debug, Clone, Default)]
struct SessionMemory {
    stack: Vec<String>,
    focus: Option<String>,
    focus_remaining: i64,
}

#[derive(Debug, Clone)]
struct TurnState {
    turn_id: String,
    session_id: String,
    task_id: String,
    mode: String,
    query_sha256: String,
    catalog: Catalog,
    selection: Selection,
    context: String,
    errors: Vec<String>,
    host_loaded_event: bool,
    loaded_provenance: Option<String>,
    loaded_use_count: Option<i64>,
    loaded_reused: Option<bool>,
    loaded_reuse_after_patch: Option<bool>,
    source_sha256: Option<String>,
    source_bytes: Option<usize>,
    source_error: Option<String>,
    tool_result_sha256_pre_transform: Option<String>,
    tool_result_bytes_pre_transform: Option<usize>,
    active: bool,
    active_evidence: Option<String>,
    observed_tools: Vec<String>,
    tool_outcomes: Vec<Map<String, Value>>,
    execution_events: Vec<ExecutionEvent>,
    contract: Option<ProofContract>,
    run_id: String,
    claim_check: Option<Value>,
    complete: bool,
    availability: String,
    local_skill_count: usize,
    host_name_count: Option<usize>,
    host_unindexed: Vec<String>,
    hub: Map<String, Value>,
    session: Map<String, Value>,
    vetoed: Vec<String>,
    override_loaded: String,
    indexed_names: BTreeSet<String>,
    performance: Map<String, Value>,
    vector_trace: Map<String, Value>,
    source_path_match: String,
    compliance: String,
    compliance_reasons: Vec<String>,
    verification: String,
}

impl TurnState {
    fn new(
        turn_id: String,
        session_id: String,
        task_id: String,
        mode: String,
        query_sha256: String,
        catalog: Catalog,
        selection: Selection,
        context: String,
        errors: Vec<String>,
    ) -> TurnState {
        TurnState {
            turn_id,
            session_id,
            task_id,
            mode,
            query_sha256,
            catalog,
            selection,
            context,
            errors,
            host_loaded_event: false,
            loaded_provenance: None,
            loaded_use_count: None,
            loaded_reused: None,
            loaded_reuse_after_patch: None,
            source_sha256: None,
            source_bytes: None,
            source_error: None,
            tool_result_sha256_pre_transform: None,
            tool_result_bytes_pre_transform: None,
            active: false,
            active_evidence: None,
            observed_tools: Vec::new(),
            tool_outcomes: Vec::new(),
            execution_events: Vec::new(),
            contract: None,
            run_id: String::new(),
            claim_check: None,
            complete: false,
            availability: "local_only".to_string(),
            local_skill_count: 0,
            host_name_count: None,
            host_unindexed: Vec::new(),
            hub: Map::new(),
            session: Map::new(),
            vetoed: Vec::new(),
            override_loaded: String::new(),
            indexed_names: BTreeSet::new(),
            performance: Map::new(),
            vector_trace: Map::new(),
            source_path_match: "unknown".to_string(),
            compliance: "unassessed".to_string(),
            compliance_reasons: Vec::new(),
            verification: "unverified".to_string(),
        }
    }
}

type StatSig = (i128, u64, u64);
type SourceProof = (Option<String>, Option<usize>, Option<String>);

struct Inner {
    sessions: HashMap<String, SessionMemory>,
    session_order: Vec<String>,
    catalog_cache: Option<Catalog>,
    live_keys_count: usize,
    proof_cache: HashMap<String, (StatSig, SourceProof)>,
    filtered_view_cache: HashMap<(String, BTreeSet<String>), (Catalog, Vec<String>)>,
    turns: HashMap<String, TurnState>,
    turn_order: Vec<String>,
    latest_by_task: HashMap<(String, String), String>,
    latest_by_session: HashMap<String, String>,
    goal_runs: HashMap<String, GoalRun>,
    goal_run_order: Vec<String>,
    run_seq: usize,
    latest_turn_id: Option<String>,
    last_mtime_sig: Option<Vec<(String, i128)>>,
    catalog_scan_at: f64,
    hub_cache: Option<HashMap<String, Map<String, Value>>>,
    hub_cache_mtime: Option<i128>,
    policy_store: Box<dyn PolicyStore + Send>,
}

// ---------------------------------------------------------------------------
// Small Python-compatible helpers
// ---------------------------------------------------------------------------

fn text_id(value: &str) -> String {
    value.trim().to_string()
}

fn default_clock() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_secs_f64()
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn python_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Python `json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))`
/// for JSON-representable values (used for pre-transform tool-result hashing).
pub fn python_json_dumps_sorted(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => {
            if *flag {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_json_string(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_json_dumps_sorted).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        python_json_string(key),
                        python_json_dumps_sorted(&map[*key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn truthy_string(value: Option<&Value>) -> String {
    match value {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

fn object_field<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    map.get(key).and_then(|v| v.as_object())
}

fn value_or_null(map: &Map<String, Value>, key: &str) -> Value {
    map.get(key).cloned().unwrap_or(Value::Null)
}

fn string_or_empty(map: &Map<String, Value>, key: &str) -> String {
    truthy_string(map.get(key))
}

fn list_or_empty(map: &Map<String, Value>, key: &str) -> Vec<Value> {
    match map.get(key) {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn mtime_ns(meta: &std::fs::Metadata) -> i128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos() as i128)
        .unwrap_or(0)
}

fn stat_signature(meta: &std::fs::Metadata) -> StatSig {
    let mtime = mtime_ns(meta);
    let size = meta.len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (mtime, size, meta.ino())
    }
    #[cfg(windows)]
    {
        // `file_index()` is still unstable on Windows; mtime + size is enough
        // to detect a changed skill file between selection and load.
        (mtime, size, 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        (mtime, size, 0)
    }
}

fn normcase_resolved(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let mut text = resolved.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            text = stripped.to_string();
        }
        text = text.replace('/', "\\").to_lowercase();
    }
    text
}

fn manual_selection(
    status: &str,
    reason: &str,
    selected: Option<RankedCandidate>,
    candidates: Vec<RankedCandidate>,
    explicit: bool,
    required: bool,
    rank_table: Vec<RankRow>,
) -> Selection {
    Selection {
        status: status.to_string(),
        reason: reason.to_string(),
        selected,
        candidates,
        explicit,
        required,
        rank_table,
        suggested_agent: "default".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Context builders
// ---------------------------------------------------------------------------

fn compact_context(selection: &Selection, mode: &str, availability_error: bool) -> String {
    if availability_error {
        return "Skill list unavailable; availability is unknown.".to_string();
    }
    if selection.status == "selected" {
        if let Some(selected) = &selection.selected {
            let name = &selected.skill.name;
            let reference = selected.recommended_reference.as_deref().unwrap_or("");
            let ref_suffix = if reference.is_empty() {
                String::new()
            } else {
                format!(" (file_path=\"{}\")", reference)
            };
            if mode == "observe" {
                return format!(
                    "Candidate: \"{}\"{}; use skill_view if needed.",
                    name, ref_suffix
                );
            }
            return match selection.reason.as_str() {
                "dialogue_reference" | "dialogue_reference_previous" => {
                    format!("Previously used: \"{}\"; load via skill_view.", name)
                }
                "focus_requested" => format!("Focus: \"{}\"; use skill_view first.", name),
                "focus_fallback" => format!(
                    "Focus candidate: \"{}\"; load via skill_view if relevant.",
                    name
                ),
                _ => format!("Use skill_view for \"{}\"{} first.", name, ref_suffix),
            };
        }
    }
    if selection.status == "ambiguous" && !selection.candidates.is_empty() {
        let names = selection
            .candidates
            .iter()
            .take(3)
            .map(|item| format!("\"{}\"", item.skill.name))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("Relevant skills: {}; use skill_view to load.", names);
    }
    if selection.status == "blocked" && selection.explicit {
        return "Requested skill unavailable; do not claim it loaded.".to_string();
    }
    let static_reason = match selection.status.as_str() {
        "ambiguous" => Some("Skill match ambiguous; ask which to load."),
        _ => match selection.reason.as_str() {
            "no_previous_selection" => Some("No prior skill; ask which one to load."),
            "dialogue_reference_unavailable" => {
                Some("Previously used skill unavailable; do not claim loaded.")
            }
            "dialogue_reference_unknown" => Some("Unknown skill; ask the user which one."),
            _ => None,
        },
    };
    static_reason.unwrap_or("").to_string()
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

pub struct SkillProofEngine {
    pub roots: BTreeMap<String, PathBuf>,
    pub mode: String,
    pub min_score: f64,
    pub min_margin: f64,
    pub max_candidates: usize,
    pub max_skill_bytes: usize,
    pub context_budget_bytes: usize,
    pub observed_tool_limit: usize,
    pub retained_turn_limit: usize,
    pub telemetry_enabled: bool,
    pub telemetry_dir: Option<PathBuf>,
    pub invariants: HashMap<String, SkillInvariants>,
    pub hub_lock_path: Option<PathBuf>,
    pub synonyms: HashMap<String, Vec<String>>,
    pub disabled: Option<BTreeSet<String>>,
    pub session_memory: bool,
    pub focus_turns: i64,
    pub block_modified_hub_skills: bool,
    pub catalog_cache_ttl_ms: f64,
    pub agent_routing: Option<Vec<(String, Vec<String>)>>,
    pub clock: Box<dyn Fn() -> f64 + Send + Sync>,
    inner: Mutex<Inner>,
}

impl SkillProofEngine {
    pub fn new(roots: BTreeMap<String, PathBuf>, options: EngineOptions) -> SkillProofEngine {
        let normalized_mode = normalize_identifier(&options.mode);
        let normalized_mode = if normalized_mode == "enforce" {
            "enforce-tools".to_string()
        } else {
            normalized_mode
        };
        assert!(
            ["observe", "nudge", "enforce-tools"].contains(&normalized_mode.as_str()),
            "mode must be observe, nudge, or enforce-tools"
        );
        assert!(
            (0.0..=1.0).contains(&options.min_score),
            "min_score must be between 0 and 1"
        );
        assert!(
            (0.0..=1.0).contains(&options.min_margin),
            "min_margin must be between 0 and 1"
        );
        assert!(
            options.max_candidates >= 1,
            "max_candidates must be a positive integer"
        );
        assert!(
            options.max_skill_bytes >= 1,
            "max_skill_bytes must be a positive integer"
        );
        assert!(
            options.context_budget_bytes >= 1,
            "context_budget_bytes must be a positive integer"
        );
        assert!(
            options.observed_tool_limit >= 1,
            "observed_tool_limit must be a positive integer"
        );
        assert!(
            options.retained_turn_limit >= 1,
            "retained_turn_limit must be a positive integer"
        );
        assert!(
            (0..=50).contains(&options.focus_turns),
            "focus_turns must be an integer between 0 and 50"
        );
        assert!(
            options.catalog_cache_ttl_ms >= 0.0,
            "catalog_cache_ttl_ms must be >= 0"
        );

        let mut invariants: HashMap<String, SkillInvariants> = HashMap::new();
        if let Some(raw_invariants) = options.invariants {
            for (name, rules) in raw_invariants {
                let normalized_name = normalize_identifier(&name);
                let clean = |items: &[String]| -> Vec<String> {
                    items
                        .iter()
                        .map(|item| normalize_identifier(item))
                        .filter(|item| !item.is_empty())
                        .collect()
                };
                invariants.insert(
                    normalized_name,
                    SkillInvariants {
                        required_tools: clean(&rules.required_tools),
                        forbidden_tools: clean(&rules.forbidden_tools),
                        ordered_tools: clean(&rules.ordered_tools),
                        required_binaries: Vec::new(),
                    },
                );
            }
        }

        let mut synonyms: HashMap<String, Vec<String>> = default_synonyms().clone();
        for (name, terms) in load_user_synonyms(None) {
            let mut merged: Vec<String> = Vec::new();
            if let Some(existing) = synonyms.get(&name) {
                for term in existing {
                    if !merged.contains(term) {
                        merged.push(term.clone());
                    }
                }
            }
            for term in terms {
                if !merged.contains(&term) {
                    merged.push(term);
                }
            }
            merged.truncate(32);
            synonyms.insert(name, merged);
        }
        if let Some(extra) = options.synonyms {
            for (name, terms) in extra {
                let mut cleaned: Vec<String> = Vec::new();
                for term in terms {
                    let stripped = term.trim().to_string();
                    if !stripped.is_empty() && !cleaned.contains(&stripped) {
                        cleaned.push(stripped);
                    }
                }
                cleaned.truncate(32);
                if !cleaned.is_empty() {
                    synonyms.insert(normalize_identifier(&name), cleaned);
                }
            }
        }

        let disabled = options.disabled.map(|items| {
            normalize_identifiers(items.iter().map(|item| item.as_str()))
        });

        let hub_lock_path = options.hub_lock_path.map(|path| expanduser(&path));

        let agent_routing = options.agent_routing.map(|entries| {
            entries
                .into_iter()
                .filter(|(name, _)| !name.trim().is_empty())
                .map(|(name, terms)| {
                    (
                        name.trim().to_string(),
                        terms
                            .into_iter()
                            .map(|term| term.to_string())
                            .collect::<Vec<String>>(),
                    )
                })
                .collect::<Vec<_>>()
        });

        let clock = options.clock.unwrap_or_else(|| Box::new(default_clock));
        let policy_store: Box<dyn PolicyStore + Send> = options
            .policy_store
            .unwrap_or_else(|| Box::new(default_policy_store()));

        SkillProofEngine {
            roots,
            mode: normalized_mode,
            min_score: options.min_score,
            min_margin: options.min_margin,
            max_candidates: options.max_candidates,
            max_skill_bytes: options.max_skill_bytes,
            context_budget_bytes: options.context_budget_bytes,
            observed_tool_limit: options.observed_tool_limit,
            retained_turn_limit: options.retained_turn_limit,
            telemetry_enabled: options.telemetry_enabled,
            telemetry_dir: options.telemetry_dir.map(|path| expanduser(&path)),
            invariants,
            hub_lock_path,
            synonyms,
            disabled,
            session_memory: options.session_memory,
            focus_turns: options.focus_turns,
            block_modified_hub_skills: options.block_modified_hub_skills,
            catalog_cache_ttl_ms: options.catalog_cache_ttl_ms,
            agent_routing,
            clock,
            inner: Mutex::new(Inner {
                sessions: HashMap::new(),
                session_order: Vec::new(),
                catalog_cache: None,
                live_keys_count: 0,
                proof_cache: HashMap::new(),
                filtered_view_cache: HashMap::new(),
                turns: HashMap::new(),
                turn_order: Vec::new(),
                latest_by_task: HashMap::new(),
                latest_by_session: HashMap::new(),
                goal_runs: HashMap::new(),
                goal_run_order: Vec::new(),
                run_seq: 0,
                latest_turn_id: None,
                last_mtime_sig: None,
                catalog_scan_at: f64::NEG_INFINITY,
                hub_cache: None,
                hub_cache_mtime: None,
                policy_store,
            }),
        }
    }

    pub fn from_defaults(roots: BTreeMap<String, PathBuf>) -> SkillProofEngine {
        SkillProofEngine::new(roots, EngineOptions::default())
    }

    fn mtime_signature(&self) -> Vec<(String, i128)> {
        let mut signature: Vec<(String, i128)> = Vec::new();
        for (key, root) in &self.roots {
            let value = match std::fs::metadata(root) {
                Ok(meta) => {
                    if meta.is_dir() {
                        mtime_ns(&meta)
                    } else {
                        -1
                    }
                }
                Err(_) => -2,
            };
            signature.push((key.clone(), value));
        }
        signature
    }

    // -- session helpers ----------------------------------------------------

    fn focus_bonus(&self, memory: &SessionMemory) -> f64 {
        if memory.focus.as_deref().map(|f| f.is_empty()).unwrap_or(true) {
            return 0.0;
        }
        if self.focus_turns <= 0 {
            return FOCUS_BONUS;
        }
        let used = (self.focus_turns - memory.focus_remaining).max(0) as f64;
        let bonus = FOCUS_BONUS - FOCUS_BONUS_STEP * used;
        py_round(FOCUS_BONUS_FLOOR.max(bonus), 4)
    }

    fn companion_handoff(
        &self,
        memory: Option<&SessionMemory>,
        catalog: &Catalog,
    ) -> HashMap<String, f64> {
        let mut bonus: HashMap<String, f64> = HashMap::new();
        let Some(memory) = memory else {
            return bonus;
        };
        let Some(last) = memory.stack.last() else {
            return bonus;
        };
        let matches = catalog.by_name(last, normalize_identifier);
        if matches.len() != 1 || matches[0].related_skills.is_empty() {
            return bonus;
        }
        for name in &matches[0].related_skills {
            let normalized = normalize_identifier(name);
            if !normalized.is_empty() {
                bonus.insert(normalized, COMPANION_BONUS);
            }
        }
        bonus
    }

    fn touch_stack(&self, memory: &mut SessionMemory, name: &str) {
        let normalized = normalize_identifier(name);
        if normalized.is_empty() {
            return;
        }
        if memory.stack.last().map(|last| last == &normalized).unwrap_or(false) {
            return;
        }
        memory.stack.push(normalized);
        if memory.stack.len() > STACK_LIMIT {
            let excess = memory.stack.len() - STACK_LIMIT;
            memory.stack.drain(0..excess);
        }
    }

    fn dialogue_selection(
        &self,
        memory: &mut SessionMemory,
        catalog: &Catalog,
        reference: &DialogueReference,
    ) -> Option<Selection> {
        if reference.kind == "focus" {
            let matches: Vec<&SkillRecord>;
            if !reference.name.is_empty() {
                matches = catalog.by_name(&reference.name, normalize_identifier);
                if matches.is_empty() {
                    return Some(manual_selection(
                        "no_match",
                        "dialogue_reference_unknown",
                        None,
                        Vec::new(),
                        false,
                        false,
                        Vec::new(),
                    ));
                }
            } else if !memory.stack.is_empty() {
                let last = memory.stack.last().unwrap().clone();
                matches = catalog.by_name(&last, normalize_identifier);
                if matches.is_empty() {
                    return Some(manual_selection(
                        "no_match",
                        "dialogue_reference_unavailable",
                        None,
                        Vec::new(),
                        false,
                        false,
                        Vec::new(),
                    ));
                }
            } else {
                return Some(manual_selection(
                    "no_match",
                    "no_previous_selection",
                    None,
                    Vec::new(),
                    false,
                    false,
                    Vec::new(),
                ));
            }
            if matches.len() > 1 {
                return Some(manual_selection(
                    "ambiguous",
                    "ambiguous",
                    None,
                    Vec::new(),
                    false,
                    false,
                    Vec::new(),
                ));
            }
            if matches.is_empty() {
                return Some(manual_selection(
                    "no_match",
                    "dialogue_reference_unavailable",
                    None,
                    Vec::new(),
                    false,
                    false,
                    Vec::new(),
                ));
            }
            memory.focus = Some(matches[0].normalized_name.clone());
            memory.focus_remaining = self.focus_turns;
            let candidate = RankedCandidate {
                skill: matches[0].clone(),
                score: 1.0,
                reasons: vec!["dialogue_focus_request".to_string()],
                companions: Vec::new(),
                recommended_reference: None,
            };
            return Some(manual_selection(
                "selected",
                "focus_requested",
                Some(candidate.clone()),
                vec![candidate],
                false,
                false,
                Vec::new(),
            ));
        }
        if reference.kind == "repeat" || reference.kind == "previous" {
            let depth = if reference.kind == "repeat" { 1usize } else { 2usize };
            if memory.stack.len() < depth {
                return Some(manual_selection(
                    "no_match",
                    "no_previous_selection",
                    None,
                    Vec::new(),
                    false,
                    false,
                    Vec::new(),
                ));
            }
            let name = memory.stack[memory.stack.len() - depth].clone();
            let matches = catalog.by_name(&name, normalize_identifier);
            if matches.len() != 1 {
                return Some(manual_selection(
                    "no_match",
                    "dialogue_reference_unavailable",
                    None,
                    Vec::new(),
                    false,
                    false,
                    Vec::new(),
                ));
            }
            let reason = if depth == 1 {
                "dialogue_reference"
            } else {
                "dialogue_reference_previous"
            };
            let candidate = RankedCandidate {
                skill: matches[0].clone(),
                score: 1.0,
                reasons: vec![reason.to_string()],
                companions: Vec::new(),
                recommended_reference: None,
            };
            return Some(manual_selection(
                "selected",
                reason,
                Some(candidate.clone()),
                vec![candidate],
                false,
                false,
                Vec::new(),
            ));
        }
        None
    }

    fn focus_fallback(
        &self,
        selection: Selection,
        catalog: &Catalog,
        focus: Option<&str>,
        query: &str,
    ) -> Selection {
        let focus = match focus {
            Some(value) if !value.is_empty() => value,
            _ => return selection,
        };
        if selection.status != "no_match" || selection.reason != "below_threshold" {
            return selection;
        }
        let matches = catalog.by_name(focus, normalize_identifier);
        if matches.len() != 1 || skill_is_negated(&matches[0].name, query, &[], None) {
            return selection;
        }
        let candidate = RankedCandidate {
            skill: matches[0].clone(),
            score: 0.0,
            reasons: vec!["dialogue_focus_fallback".to_string()],
            companions: Vec::new(),
            recommended_reference: None,
        };
        manual_selection(
            "selected",
            "focus_fallback",
            Some(candidate.clone()),
            vec![candidate],
            false,
            false,
            selection.rank_table,
        )
    }

    fn session_evidence(memory: &SessionMemory, dialogue: &Map<String, Value>) -> Map<String, Value> {
        let mut evidence = Map::new();
        if let Some(focus) = memory.focus.as_ref().filter(|f| !f.is_empty()) {
            evidence.insert("focus".to_string(), json!(focus));
            evidence.insert("focus_remaining".to_string(), json!(memory.focus_remaining));
        }
        if !memory.stack.is_empty() {
            let start = memory.stack.len().saturating_sub(5);
            evidence.insert("history".to_string(), json!(memory.stack[start..]));
        }
        if !dialogue.is_empty() {
            evidence.insert("reference".to_string(), Value::Object(dialogue.clone()));
        }
        evidence
    }

    // -- selection context / explain ---------------------------------------

    pub fn selection_context(&self, selection: &Selection) -> String {
        if selection.status == "selected" {
            if let Some(selected) = &selection.selected {
                let name = &selected.skill.name;
                if selection.reason == "dialogue_reference"
                    || selection.reason == "dialogue_reference_previous"
                {
                    return format!(
                        "Skill Proof selected \"{}\" because the request refers to a skill already used in this session. Call skill_view with name=\"{}\". The selection did not come from the current wording, so do not present it as a fresh match.",
                        name, name
                    );
                }
                if selection.reason == "focus_requested" {
                    return format!(
                        "Skill Proof selected \"{}\" and kept it as the session focus for the next turns. Call skill_view with name=\"{}\" before operational tools.",
                        name, name
                    );
                }
                if selection.reason == "focus_fallback" {
                    return format!(
                        "Skill Proof selected \"{}\" only because the session focus is active and nothing else matched; its score is 0. If {} does not fit this task, answer directly without it. Otherwise call skill_view with name=\"{}\".",
                        name, name, name
                    );
                }
                if self.mode == "observe" {
                    let reference = selected.recommended_reference.as_deref().unwrap_or("");
                    let ref_note = if reference.is_empty() {
                        String::new()
                    } else {
                        format!(" (file_path=\"{}\")", reference)
                    };
                    return format!(
                        "Skill Proof candidate: \"{}\"{}. If you use it, call skill_view with name=\"{}\". A load event proves loading only, not compliance or verification.",
                        name, ref_note, name
                    );
                }
                let reference = selected.recommended_reference.as_deref().unwrap_or("");
                let ref_suffix = if reference.is_empty() {
                    String::new()
                } else {
                    format!(" (file_path=\"{}\")", reference)
                };
                return format!("Use skill_view for \"{}\"{} first.", name, ref_suffix);
            }
        }
        if selection.status == "ambiguous" {
            if selection.candidates.is_empty() {
                return "Skill Proof: the named skill is ambiguous in the current catalog. Load it only if the user named it; do not claim one was selected.".to_string();
            }
            let names = selection
                .candidates
                .iter()
                .take(3)
                .map(|item| item.skill.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            return format!(
                "Skill Proof: multiple skills matched ({}) and none is a clear pick. Do not interrupt the user to ask; load one only if the user named it, otherwise continue without a skill. Never claim one was selected.",
                names
            );
        }
        if selection.status == "blocked" && selection.explicit {
            if selection.reason == "listed_but_unindexed" {
                return "Skill Proof: Hermes lists the requested skill, but no local SKILL.md under the configured roots could be indexed for it. Do not claim that it was loaded.".to_string();
            }
            return format!(
                "Skill Proof could not resolve the explicitly requested skill ({}). Do not claim that it was loaded.",
                selection.reason
            );
        }
        if selection.status == "no_match" && selection.reason == "no_previous_selection" {
            return "Skill Proof: the request refers to a previously used skill, but this session has no skill history yet. Ask which skill to load; do not claim one was selected.".to_string();
        }
        if selection.status == "no_match" && selection.reason == "dialogue_reference_unavailable" {
            return "Skill Proof: the previously used skill in this session is no longer available in the current catalog. Do not claim that it was loaded.".to_string();
        }
        if selection.status == "no_match" && selection.reason == "dialogue_reference_unknown" {
            return "Skill Proof: the request names a skill that is not in the current catalog. Ask the user which skill they mean; do not claim one was selected.".to_string();
        }
        if selection.status == "no_match" && selection.reason == "focus_released" {
            return "Skill Proof: session focus cleared; no skill was selected for this instruction.".to_string();
        }
        String::new()
    }

    pub fn explain(
        &self,
        skill_name: &str,
        turn_id: Option<&str>,
        session_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Map<String, Value> {
        let wanted = normalize_identifier(skill_name);
        let inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, turn_id, session_id, task_id) else {
            let mut empty = Map::new();
            empty.insert("available".to_string(), json!(false));
            empty.insert("reason".to_string(), json!("no_turn_observed"));
            return empty;
        };
        let Some(state) = inner.turns.get(&key) else {
            let mut empty = Map::new();
            empty.insert("available".to_string(), json!(false));
            empty.insert("reason".to_string(), json!("no_turn_observed"));
            return empty;
        };
        let selection = &state.selection;
        let mut report = Map::new();
        report.insert("available".to_string(), json!(true));
        report.insert("turn_id".to_string(), json!(state.turn_id));
        report.insert(
            "decision".to_string(),
            json!({
                "status": selection.status,
                "reason": selection.reason,
                "explicit": selection.explicit,
                "required": selection.required,
            }),
        );
        report.insert(
            "thresholds".to_string(),
            json!({
                "min_score": self.min_score,
                "min_margin": self.min_margin,
                "max_candidates": self.max_candidates,
            }),
        );
        report.insert(
            "selected".to_string(),
            match &selection.selected {
                None => Value::Null,
                Some(item) => json!({
                    "name": item.skill.name,
                    "score": item.score,
                    "reasons": item.reasons,
                }),
            },
        );
        report.insert(
            "candidates".to_string(),
            Value::Array(
                selection
                    .candidates
                    .iter()
                    .map(|item| {
                        json!({
                            "name": item.skill.name,
                            "score": item.score,
                            "reasons": item.reasons,
                        })
                    })
                    .collect(),
            ),
        );
        report.insert("ranked_count".to_string(), json!(selection.rank_table.len()));
        report.insert(
            "rank_table".to_string(),
            Value::Array(
                selection
                    .rank_table
                    .iter()
                    .map(|row| {
                        json!({
                            "name": row.name,
                            "score": row.score,
                            "reasons": row.reasons,
                        })
                    })
                    .collect(),
            ),
        );
        report.insert("vetoed".to_string(), json!(state.vetoed));
        report.insert(
            "session".to_string(),
            Value::Object(state.session.clone()),
        );
        report.insert("catalog_size".to_string(), json!(state.catalog.skills.len()));
        report.insert("query_sha256".to_string(), json!(state.query_sha256));
        if !wanted.is_empty() {
            report.insert("skill".to_string(), Value::Object(self.explain_skill(state, &wanted)));
        }
        report
    }

    fn explain_skill(&self, state: &TurnState, wanted: &str) -> Map<String, Value> {
        let selection = &state.selection;
        let mut base = Map::new();
        base.insert(
            "in_catalog".to_string(),
            json!(!state.catalog.by_name(wanted, normalize_identifier).is_empty()),
        );
        base.insert("threshold".to_string(), json!(self.min_score));
        if state.indexed_names.contains(wanted) {
            base.insert("indexed".to_string(), json!(true));
        } else if !state.indexed_names.is_empty() {
            base.insert("indexed".to_string(), json!(false));
        }
        if let Some(selected) = &selection.selected {
            if selected.skill.normalized_name == wanted {
                base.insert("verdict".to_string(), json!("selected"));
                base.insert("name".to_string(), json!(selected.skill.name));
                base.insert("score".to_string(), json!(selected.score));
                base.insert("reasons".to_string(), json!(selected.reasons));
                base.insert("threshold_met".to_string(), json!(true));
                return base;
            }
        }
        let vetoed_norm = normalize_identifiers(state.vetoed.iter().map(|s| s.as_str()));
        if vetoed_norm.contains(wanted) {
            base.insert("verdict".to_string(), json!("vetoed"));
            base.insert("name".to_string(), Value::Null);
            base.insert("score".to_string(), Value::Null);
            base.insert("reasons".to_string(), json!(["negated_in_query"]));
            base.insert("threshold_met".to_string(), Value::Null);
            base.insert(
                "note".to_string(),
                json!("The turn vetoed this skill, so it never entered the ranking. Skill Proof does not store prompts, so the wording is not available here."),
            );
            return base;
        }
        if selection.rank_table.is_empty()
            && (selection.explicit || selection.reason == "hermes_catalog_unavailable")
        {
            base.insert("verdict".to_string(), json!("not_ranked"));
            base.insert("name".to_string(), Value::Null);
            base.insert("score".to_string(), Value::Null);
            base.insert("reasons".to_string(), json!([selection.reason]));
            base.insert("threshold_met".to_string(), Value::Null);
            base.insert(
                "note".to_string(),
                json!(format!(
                    "This turn was decided without lexical ranking ({}), so no score exists for this skill.",
                    selection.reason
                )),
            );
            return base;
        }
        for (index, row) in selection.rank_table.iter().enumerate() {
            if normalize_identifier(&row.name) == wanted {
                let verdict = if row.score < self.min_score {
                    "below_threshold"
                } else {
                    "ranked"
                };
                base.insert("verdict".to_string(), json!(verdict));
                base.insert("name".to_string(), json!(row.name));
                base.insert("score".to_string(), json!(row.score));
                base.insert("rank".to_string(), json!(index + 1));
                base.insert("reasons".to_string(), json!(row.reasons));
                base.insert(
                    "threshold_met".to_string(),
                    json!(row.score >= self.min_score),
                );
                base.insert(
                    "gap_to_top".to_string(),
                    json!(py_round(
                        (selection.rank_table[0].score - row.score).max(0.0),
                        6
                    )),
                );
                return base;
            }
        }
        let in_catalog = base
            .get("in_catalog")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let indexed = base
            .get("indexed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !in_catalog && indexed {
            base.insert("verdict".to_string(), json!("not_listed_by_host"));
            base.insert("name".to_string(), Value::Null);
            base.insert("score".to_string(), Value::Null);
            base.insert("reasons".to_string(), json!([]));
            base.insert("threshold_met".to_string(), json!(false));
            base.insert(
                "note".to_string(),
                json!("A SKILL.md for this name exists under the configured roots, but the host's skill listing for this turn did not include it, so it was excluded from ranking. Not indexed is a different failure."),
            );
            return base;
        }
        if !in_catalog {
            base.insert("verdict".to_string(), json!("unknown_skill"));
            base.insert("name".to_string(), Value::Null);
            base.insert("score".to_string(), Value::Null);
            base.insert("reasons".to_string(), json!([]));
            base.insert("threshold_met".to_string(), json!(false));
            base.insert(
                "note".to_string(),
                json!("No indexed SKILL.md under the configured roots has this name."),
            );
            return base;
        }
        let capped = selection.rank_table.len() >= RANK_TABLE_LIMIT;
        let last = selection
            .rank_table
            .last()
            .map(|row| row.score)
            .unwrap_or(0.0);
        base.insert(
            "verdict".to_string(),
            json!(if capped {
                "ranked_below_cap"
            } else {
                "no_signal"
            }),
        );
        base.insert("name".to_string(), Value::Null);
        base.insert(
            "score".to_string(),
            if capped { json!(py_round(last, 6)) } else { json!(0.0) },
        );
        base.insert("score_is_ceiling".to_string(), json!(capped));
        base.insert("reasons".to_string(), json!([]));
        base.insert("threshold_met".to_string(), json!(false));
        base.insert(
            "note".to_string(),
            if capped {
                json!(format!("Scored at or below {} this turn.", last))
            } else {
                json!("No term in this turn overlapped this skill's name, description, tags, aliases, or spaceless-script characters.")
            },
        );
        base
    }

    // -- hub provenance -----------------------------------------------------

    fn hub_entries(&self, inner: &mut Inner) -> HashMap<String, Map<String, Value>> {
        let Some(path) = self.hub_lock_path.as_ref() else {
            return HashMap::new();
        };
        let Ok(info) = std::fs::metadata(path) else {
            return HashMap::new();
        };
        if info.len() > HUB_LOCK_MAX_BYTES as u64 {
            return HashMap::new();
        }
        let mtime = mtime_ns(&info);
        if let Some(cache) = inner.hub_cache.as_ref() {
            if inner.hub_cache_mtime == Some(mtime) {
                return cache.clone();
            }
        }
        let mut entries: HashMap<String, Map<String, Value>> = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&text) {
                if let Some(Value::Object(installed)) = payload.get("installed") {
                    for (name, entry) in installed {
                        if let Some(entry_map) = entry.as_object() {
                            entries.insert(normalize_identifier(name), entry_map.clone());
                        }
                    }
                }
            }
        }
        inner.hub_cache = Some(entries.clone());
        inner.hub_cache_mtime = Some(mtime);
        entries
    }

    fn hub_provenance(&self, inner: &mut Inner, selected: &SkillRecord) -> Map<String, Value> {
        let entries = self.hub_entries(inner);
        let Some(entry) = entries.get(&selected.normalized_name) else {
            return Map::new();
        };
        let empty = Map::new();
        let scan = entry
            .get("scan_provenance")
            .and_then(|v| v.as_object())
            .unwrap_or(&empty);
        let metadata = entry
            .get("metadata")
            .and_then(|v| v.as_object())
            .unwrap_or(&empty);
        let recorded = {
            let first = truthy_string(scan.get("bundle_hash"));
            if !first.is_empty() {
                first
            } else {
                truthy_string(entry.get("content_hash"))
            }
        };
        let recorded_hex = if recorded.is_empty() {
            String::new()
        } else if let Some(index) = recorded.find(':') {
            recorded[index + 1..].to_string()
        } else {
            recorded.clone()
        };
        let files: Vec<String> = match entry.get("files") {
            Some(Value::Array(items)) => items.iter().map(py_str).collect(),
            _ => Vec::new(),
        };
        let local_hash = if files.is_empty() {
            None
        } else {
            match selected.source_path.parent() {
                Some(folder) => bundle_sha256(folder, &files),
                None => None,
            }
        };
        let bundle = match (local_hash, recorded_hex.is_empty()) {
            (Some(local), false) => {
                if local == recorded_hex {
                    "match"
                } else {
                    "modified"
                }
            }
            _ => "unknown",
        };
        let mut out = Map::new();
        out.insert("available".to_string(), json!(true));
        out.insert(
            "trust_level".to_string(),
            json!(truthy_string(entry.get("trust_level"))),
        );
        out.insert(
            "scan_verdict".to_string(),
            json!(truthy_string(entry.get("scan_verdict"))),
        );
        out.insert("source".to_string(), json!(truthy_string(entry.get("source"))));
        out.insert(
            "source_revision".to_string(),
            json!(truthy_string(metadata.get("source_revision"))),
        );
        out.insert("bundle".to_string(), json!(bundle));
        out
    }

    pub fn hub_status(&self) -> Map<String, Value> {
        let mut out = Map::new();
        let Some(path) = self.hub_lock_path.as_ref() else {
            out.insert("enabled".to_string(), json!(false));
            return out;
        };
        let mut inner = self.inner.lock().unwrap();
        let entries = self.hub_entries(&mut inner);
        out.insert("enabled".to_string(), json!(true));
        out.insert("path".to_string(), json!(path.to_string_lossy()));
        out.insert("entries".to_string(), json!(entries.len()));
        out
    }

    pub fn root_suggestions(&self, limit: usize) -> Vec<Value> {
        let _guard = self.inner.lock().unwrap();
        suggest_roots(Some(&self.roots), limit)
            .into_iter()
            .map(|item| json!({"path": item.path, "skills": item.skills}))
            .collect()
    }

    // -- active turn policy -------------------------------------------------

    fn resolve_invariants(&self, skill: &SkillRecord) -> SkillInvariants {
        let cfg = self.invariants.get(&skill.normalized_name);
        let mut required: Vec<String> = Vec::new();
        let mut forbidden: Vec<String> = Vec::new();
        let mut ordered: Vec<String> = Vec::new();
        for item in &skill.invariants.required_tools {
            if !required.contains(item) {
                required.push(item.clone());
            }
        }
        if let Some(cfg) = cfg {
            for item in &cfg.required_tools {
                if !required.contains(item) {
                    required.push(item.clone());
                }
            }
        }
        for item in &skill.invariants.forbidden_tools {
            if !forbidden.contains(item) {
                forbidden.push(item.clone());
            }
        }
        if let Some(cfg) = cfg {
            for item in &cfg.forbidden_tools {
                if !forbidden.contains(item) {
                    forbidden.push(item.clone());
                }
            }
        }
        for item in &skill.invariants.ordered_tools {
            if !ordered.contains(item) {
                ordered.push(item.clone());
            }
        }
        if let Some(cfg) = cfg {
            for item in &cfg.ordered_tools {
                if !ordered.contains(item) {
                    ordered.push(item.clone());
                }
            }
        }
        SkillInvariants {
            required_tools: required,
            forbidden_tools: forbidden,
            ordered_tools: ordered,
            required_binaries: Vec::new(),
        }
    }

    fn publish_active_turn(&self, inner: &mut Inner, selection: &Selection) {
        let mut state = Map::new();
        state.insert("mode".to_string(), json!(self.mode));
        state.insert("selected_skill".to_string(), Value::Null);
        if let Some(selected) = &selection.selected {
            let invariants = self.resolve_invariants(&selected.skill);
            state.insert(
                "selected_skill".to_string(),
                json!(selected.skill.name),
            );
            state.insert(
                "required_tools".to_string(),
                json!(invariants.required_tools),
            );
            state.insert(
                "forbidden_tools".to_string(),
                json!(invariants.forbidden_tools),
            );
            state.insert(
                "ordered_tools".to_string(),
                json!(invariants.ordered_tools),
            );
            state.insert("completed".to_string(), json!([]));
        }
        state.insert("updated_at".to_string(), json!((self.clock)()));
        // fail-open: policy publication must never break a turn
        let _ = inner.policy_store.write(&state);
    }

    // -- begin_turn ---------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn begin_turn(
        &self,
        turn_id: &str,
        session_id: &str,
        task_id: &str,
        query: &str,
        available_names: Option<&BTreeSet<String>>,
        availability_error: bool,
        contract: Option<&Value>,
    ) -> TurnStart {
        let core_started = (self.clock)();
        let clean_turn_id = text_id(turn_id);
        if clean_turn_id.is_empty() {
            panic!("turn_id must not be empty");
        }
        let clean_session_id = text_id(session_id);
        let clean_task_id = text_id(task_id);
        let query_text = query.to_string();
        let mut metrics = Map::new();
        let mut inner = self.inner.lock().unwrap();

        let now = (self.clock)();
        let mtime_sig = self.mtime_signature();
        let mtime_changed = inner.last_mtime_sig.as_ref() != Some(&mtime_sig);
        inner.last_mtime_sig = Some(mtime_sig);
        let fresh = !mtime_changed
            && self.catalog_cache_ttl_ms > 0.0
            && inner.catalog_cache.is_some()
            && (now - inner.catalog_scan_at) * 1000.0 < self.catalog_cache_ttl_ms;
        let mut catalog: Catalog;
        if fresh {
            catalog = inner.catalog_cache.clone().unwrap();
            metrics.insert("cache_hits".to_string(), json!(inner.live_keys_count));
            metrics.insert("cache_misses".to_string(), json!(0));
            metrics.insert("tree_cache_hit".to_string(), json!(true));
            metrics.insert("catalog_ttl_reuse".to_string(), json!(true));
        } else {
            catalog = scan_catalog_with(&self.roots, self.max_skill_bytes, self.disabled.as_ref());
            inner.catalog_scan_at = (self.clock)();
            inner.live_keys_count = catalog.skills.len();
            inner.catalog_cache = Some(catalog.clone());
            metrics.insert("cache_hits".to_string(), json!(0));
            metrics.insert("cache_misses".to_string(), json!(catalog.skills.len()));
        }
        metrics.insert(
            "scan_ms".to_string(),
            json!(py_round(((self.clock)() - core_started) * 1000.0, 3)),
        );

        let local_count = catalog.skills.len();
        let indexed_names: BTreeSet<String> = catalog
            .skills
            .iter()
            .map(|skill| skill.normalized_name.clone())
            .collect();
        let mut host_unindexed: Vec<String> = Vec::new();
        let mut names_norm: Option<BTreeSet<String>> = None;
        let selection_started = (self.clock)();
        if let Some(raw_names) = available_names {
            let names = normalize_identifiers(raw_names.iter().map(|s| s.as_str()));
            names_norm = Some(names.clone());
            let view_key = (catalog.catalog_hash.clone(), raw_names.clone());
            if let Some((cached_catalog, cached_unindexed)) =
                inner.filtered_view_cache.get(&view_key).cloned()
            {
                catalog = cached_catalog;
                host_unindexed = cached_unindexed;
            } else {
                let local_indexed: BTreeSet<String> = catalog
                    .skills
                    .iter()
                    .map(|skill| skill.normalized_name.clone())
                    .collect();
                let mut unindexed: Vec<String> = raw_names
                    .iter()
                    .filter(|name| !local_indexed.contains(&normalize_identifier(name)))
                    .cloned()
                    .collect();
                unindexed.sort();
                host_unindexed = unindexed;
                let eligible: Vec<SkillRecord> = catalog
                    .skills
                    .iter()
                    .filter(|skill| names.contains(&skill.normalized_name))
                    .cloned()
                    .collect();
                let pairs: Vec<(String, String)> = eligible
                    .iter()
                    .map(|skill| (skill.skill_id.clone(), skill.source_sha256.clone()))
                    .collect();
                let filtered_hash =
                    sha256_hex(serde_json::to_string(&pairs).unwrap().as_bytes());
                let mut diagnostics = catalog.diagnostics.clone();
                for skill in &catalog.skills {
                    if !names.contains(&skill.normalized_name) {
                        diagnostics.push(Diagnostic::new(
                            "not_in_host_list",
                            &skill.root_id,
                            &skill.relative_path,
                            "",
                        ));
                    }
                }
                let filtered = Catalog {
                    skills: eligible,
                    diagnostics,
                    catalog_hash: filtered_hash,
                };
                if inner.filtered_view_cache.len() >= FILTERED_VIEW_LIMIT {
                    inner.filtered_view_cache.clear();
                }
                inner
                    .filtered_view_cache
                    .insert(view_key, (filtered.clone(), host_unindexed.clone()));
                catalog = filtered;
            }
        }

        let primary_names: Vec<String> = catalog.skills.iter().map(|s| s.name.clone()).collect();
        let primary_norms: BTreeSet<String> = catalog
            .skills
            .iter()
            .map(|s| s.normalized_name.clone())
            .collect();
        let alias_names: Vec<String> = catalog
            .skills
            .iter()
            .flat_map(|skill| {
                skill
                    .aliases
                    .iter()
                    .filter(|alias| {
                        alias.contains('-')
                            && alias.chars().count() >= 4
                            && !primary_norms.contains(&normalize_identifier(alias))
                    })
                    .cloned()
            })
            .collect();
        let mut known_names: Vec<String> = Vec::new();
        let mut seen_known: HashSet<String> = HashSet::new();
        for name in primary_names.iter().chain(alias_names.iter()) {
            if seen_known.insert(name.clone()) {
                known_names.push(name.clone());
            }
        }
        let explicit_names = extract_explicit_skill_names(&query_text, Some(&known_names));

        let memory_existed = self.session_memory
            && !clean_session_id.is_empty()
            && inner.sessions.contains_key(&clean_session_id);
        let mut memory: Option<SessionMemory> = if self.session_memory && !clean_session_id.is_empty()
        {
            Some(
                inner
                    .sessions
                    .remove(&clean_session_id)
                    .unwrap_or_default(),
            )
        } else {
            None
        };

        let mut dialogue: Map<String, Value> = Map::new();
        let mut selection: Option<Selection> = None;
        if let Some(mem) = memory.as_mut() {
            if explicit_names.is_empty() {
                if mem.focus.as_deref().map(|f| !f.is_empty()).unwrap_or(false)
                    && self.focus_turns > 0
                    && mem.focus_remaining <= 0
                {
                    mem.focus = None;
                }
                if let Some(reference) = parse_dialogue_reference(&query_text, &known_names) {
                    dialogue.insert("kind".to_string(), json!(reference.kind));
                    dialogue.insert("phrase".to_string(), json!(reference.phrase));
                    if !reference.name.is_empty() {
                        dialogue.insert("name".to_string(), json!(reference.name));
                    }
                    selection = self.dialogue_selection(mem, &catalog, &reference);
                    if selection.is_none() {
                        let named = normalize_identifier(
                            dialogue
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                        );
                        let released = if !named.is_empty()
                            && catalog.by_name(&named, normalize_identifier).len() == 1
                        {
                            named.clone()
                        } else {
                            normalize_identifier(mem.focus.as_deref().unwrap_or(""))
                        };
                        if !released.is_empty()
                            && normalize_identifier(mem.focus.as_deref().unwrap_or(""))
                                == released
                        {
                            mem.focus = None;
                        }
                        mem.focus_remaining = 0;
                        let released_arg = if !named.is_empty() {
                            named.as_str()
                        } else {
                            released.as_str()
                        };
                        let remainder =
                            release_remainder(&query_text, &reference, released_arg);
                        let rank_query = remainder.as_deref().unwrap_or(query_text.as_str());
                        let options = SelectOptions {
                            explicit_names: explicit_names.clone(),
                            min_score: self.min_score,
                            min_margin: self.min_margin,
                            limit: self.max_candidates,
                            synonyms: Some(self.synonyms.clone()),
                            exclude: if released.is_empty() {
                                Vec::new()
                            } else {
                                vec![released.clone()]
                            },
                            preferred: None,
                            preferred_bonus: 0.0,
                            companion_bonus: None,
                            agent_manifest: self.agent_routing.clone(),
                        };
                        let mut sel = select_skill(&catalog, rank_query, &options);
                        if sel.status == "no_match" {
                            let released_label = if !released.is_empty() {
                                released.clone()
                            } else {
                                named.clone()
                            };
                            dialogue.insert("released".to_string(), json!(released_label));
                            sel = manual_selection(
                                "no_match",
                                "focus_released",
                                None,
                                sel.candidates,
                                false,
                                false,
                                sel.rank_table,
                            );
                        }
                        selection = Some(sel);
                    }
                }
            }
        }

        if selection.is_none() {
            let mut focus: Option<String> = memory.as_ref().and_then(|m| m.focus.clone());
            if let Some(current_focus) = focus.as_ref() {
                if !current_focus.is_empty()
                    && catalog.by_name(current_focus, normalize_identifier).len() != 1
                {
                    if let Some(mem) = memory.as_mut() {
                        mem.focus = None;
                    }
                    focus = None;
                }
            }
            let preferred_bonus = match (memory.as_ref(), focus.as_ref()) {
                (Some(mem), Some(value)) if !value.is_empty() => self.focus_bonus(mem),
                _ => 0.0,
            };
            let companion_bonus = self.companion_handoff(memory.as_ref(), &catalog);
            let options = SelectOptions {
                explicit_names: explicit_names.clone(),
                min_score: self.min_score,
                min_margin: self.min_margin,
                limit: self.max_candidates,
                synonyms: Some(self.synonyms.clone()),
                exclude: Vec::new(),
                preferred: focus.clone(),
                preferred_bonus,
                companion_bonus: Some(companion_bonus),
                agent_manifest: self.agent_routing.clone(),
            };
            let sel = select_skill(&catalog, &query_text, &options);
            selection = Some(self.focus_fallback(
                sel,
                &catalog,
                focus.as_deref(),
                &query_text,
            ));
        }
        let mut selection = selection.unwrap();

        let mut vector_trace = Map::new();
        vector_trace.insert("provider_configured".to_string(), json!("off"));
        vector_trace.insert("provider_used".to_string(), json!("off"));
        vector_trace.insert("fallback_reason".to_string(), json!("provider_off"));
        vector_trace.insert("embedding_latency_ms".to_string(), json!(0.0));
        vector_trace.insert("query_cache_hit".to_string(), json!(false));
        vector_trace.insert("vector_used".to_string(), json!(false));
        metrics.insert("embedding_latency_ms".to_string(), json!(0.0));
        metrics.insert("query_cache_hit".to_string(), json!(false));
        metrics.insert("vector_used".to_string(), json!(false));

        let mut session_evidence = Map::new();
        if let Some(mem) = memory.as_mut() {
            if let Some(selected) = selection.selected.as_ref() {
                self.touch_stack(mem, &selected.skill.normalized_name);
            }
            session_evidence = Self::session_evidence(mem, &dialogue);
        }
        if let Some(mem) = memory {
            if self.session_memory && !clean_session_id.is_empty() {
                inner.sessions.insert(clean_session_id.clone(), mem);
                if !memory_existed {
                    inner.session_order.push(clean_session_id.clone());
                    while inner.sessions.len() > SESSION_LIMIT {
                        if let Some(oldest) = inner.session_order.first().cloned() {
                            inner.session_order.remove(0);
                            inner.sessions.remove(&oldest);
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        if availability_error {
            selection = manual_selection(
                "blocked",
                "hermes_catalog_unavailable",
                None,
                Vec::new(),
                !explicit_names.is_empty(),
                true,
                Vec::new(),
            );
        } else if selection.status == "blocked"
            && selection.reason == "unknown_explicit_skill"
            && !host_unindexed.is_empty()
            && explicit_names.iter().any(|name| {
                names_norm
                    .as_ref()
                    .map(|names| names.contains(&normalize_identifier(name)))
                    .unwrap_or(false)
            })
        {
            selection = manual_selection(
                "blocked",
                "listed_but_unindexed",
                None,
                Vec::new(),
                true,
                true,
                Vec::new(),
            );
        }
        if self.block_modified_hub_skills {
            if let Some(selected) = selection.selected.clone() {
                let hub = self.hub_provenance(&mut inner, &selected.skill);
                if hub.get("bundle").and_then(|v| v.as_str()) == Some("modified") {
                    selection.status = "blocked".to_string();
                    selection.reason = "hub_modified".to_string();
                    selection.selected = None;
                }
            }
        }
        metrics.insert(
            "selection_ms".to_string(),
            json!(py_round(((self.clock)() - selection_started) * 1000.0, 3)),
        );
        metrics.insert(
            "core_ms".to_string(),
            json!(py_round(((self.clock)() - core_started) * 1000.0, 3)),
        );

        let mut context = self.selection_context(&selection);
        let mut errors: Vec<String> = if availability_error {
            vec!["hermes_catalog_unavailable".to_string()]
        } else {
            Vec::new()
        };
        if availability_error {
            context = "Skill Proof cannot read Hermes skills_list. Skill availability is unknown; report this limitation.".to_string();
        }
        if context.as_bytes().len() > self.context_budget_bytes {
            let compact = compact_context(&selection, &self.mode, availability_error);
            context = if compact.as_bytes().len() <= self.context_budget_bytes {
                compact
            } else {
                String::new()
            };
            errors.push("context_budget_exceeded".to_string());
        }

        let mut resolved_contract: Option<ProofContract> = None;
        if let Some(contract_value) = contract {
            let selected_skill_name = selection
                .selected
                .as_ref()
                .map(|item| item.skill.name.clone())
                .unwrap_or_default();
            let parsed = parse_contract(contract_value, &selected_skill_name);
            if !parsed.is_empty() {
                resolved_contract = Some(parsed);
            }
        } else if let Some(selected) = selection.selected.as_ref() {
            if let Some(existing) = &selected.skill.proof_contract {
                resolved_contract = Some(existing.clone());
            }
        }

        let selected_name = selection
            .selected
            .as_ref()
            .map(|item| item.skill.name.clone())
            .unwrap_or_default();
        let mut active_run_id = String::new();
        let run_skill = resolved_contract
            .as_ref()
            .map(|contract| {
                if !contract.skill.is_empty() {
                    contract.skill.clone()
                } else {
                    selected_name.clone()
                }
            })
            .unwrap_or_default();
        if !clean_session_id.is_empty() {
            let has_contract = resolved_contract
                .as_ref()
                .map(|contract| !contract.is_empty())
                .unwrap_or(false);
            if has_contract {
                let reuse = inner
                    .goal_runs
                    .get(&clean_session_id)
                    .map(|run| run.status == "running" && run.skill == run_skill)
                    .unwrap_or(false);
                if reuse {
                    let run = inner.goal_runs.get_mut(&clean_session_id).unwrap();
                    if !run.turn_ids.contains(&clean_turn_id) {
                        run.turn_ids.push(clean_turn_id.clone());
                    }
                    active_run_id = run.run_id.clone();
                } else {
                    if let Some(run) = inner.goal_runs.get_mut(&clean_session_id) {
                        run.status = "closed".to_string();
                    }
                    inner.run_seq += 1;
                    let run_id = format!("run_{:04}", inner.run_seq);
                    let mut new_run = GoalRun::new(
                        &run_id,
                        &clean_session_id,
                        &run_skill,
                        resolved_contract.clone().unwrap(),
                    );
                    new_run.turn_ids.push(clean_turn_id.clone());
                    inner.goal_runs.insert(clean_session_id.clone(), new_run);
                    if !inner.goal_run_order.contains(&clean_session_id) {
                        inner.goal_run_order.push(clean_session_id.clone());
                    }
                    active_run_id = run_id;
                }
            } else if let Some(run) = inner.goal_runs.get(&clean_session_id) {
                if run.status == "running" {
                    let run_id = run.run_id.clone();
                    let run_skill_name = run.skill.clone();
                    let run_contract = run.contract.clone();
                    if selection.selected.is_none() && selection.status != "blocked" {
                        if let Some(run) = inner.goal_runs.get_mut(&clean_session_id) {
                            if !run.turn_ids.contains(&clean_turn_id) {
                                run.turn_ids.push(clean_turn_id.clone());
                            }
                        }
                        active_run_id = run_id;
                        resolved_contract = Some(run_contract);
                    } else if !selected_name.is_empty() && selected_name != run_skill_name {
                        if let Some(run) = inner.goal_runs.get_mut(&clean_session_id) {
                            run.status = "closed".to_string();
                        }
                        inner.goal_runs.remove(&clean_session_id);
                        inner.goal_run_order.retain(|sid| sid != &clean_session_id);
                    }
                }
            }
        }

        let vetoed: Vec<String> = catalog
            .skills
            .iter()
            .filter(|skill| skill_is_negated(&skill.name, &query_text, &[], None))
            .map(|skill| skill.name.clone())
            .collect();

        let mut state = TurnState::new(
            clean_turn_id.clone(),
            clean_session_id.clone(),
            clean_task_id.clone(),
            self.mode.clone(),
            sha256_hex(query_text.as_bytes()),
            catalog,
            selection.clone(),
            context.clone(),
            errors.clone(),
        );
        state.contract = resolved_contract;
        state.run_id = active_run_id;
        state.availability = if availability_error {
            "unavailable".to_string()
        } else if available_names.is_some() {
            "hermes_list".to_string()
        } else {
            "local_only".to_string()
        };
        state.local_skill_count = local_count;
        state.host_unindexed = host_unindexed;
        state.host_name_count = if available_names.is_none() || availability_error {
            None
        } else {
            Some(available_names.unwrap().len())
        };
        state.session = session_evidence;
        state.indexed_names = indexed_names;
        state.vector_trace = vector_trace;
        state.vetoed = vetoed;
        state.performance = metrics;

        if !inner.turns.contains_key(&clean_turn_id) {
            inner.turn_order.push(clean_turn_id.clone());
        }
        inner.turns.insert(clean_turn_id.clone(), state);
        inner
            .latest_by_task
            .insert((clean_session_id.clone(), clean_task_id.clone()), clean_turn_id.clone());
        if !clean_session_id.is_empty() {
            inner
                .latest_by_session
                .insert(clean_session_id.clone(), clean_turn_id.clone());
        }
        inner.latest_turn_id = Some(clean_turn_id.clone());

        self.publish_active_turn(&mut inner, &selection);
        TurnStart {
            selection,
            context,
            errors,
        }
    }

    // -- proof of selected source ------------------------------------------

    fn has_symlink_component(root: &Path, relative_path: &str) -> bool {
        if std::fs::symlink_metadata(root)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            return true;
        }
        let mut current = root.to_path_buf();
        for part in relative_path.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            current.push(part);
            if std::fs::symlink_metadata(&current)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    fn prove_selected_source(&self, inner: &mut Inner, selected: &SkillRecord) -> SourceProof {
        let root = selected.root_path.clone();
        let mut source = root.clone();
        for part in selected.relative_path.split('/') {
            if !part.is_empty() && part != "." {
                source.push(part);
            }
        }
        let cache_key = source.to_string_lossy().into_owned();
        let signature: Option<StatSig> = std::fs::metadata(&source)
            .ok()
            .map(|meta| stat_signature(&meta));
        if let Some(sig) = signature {
            if let Some((cached_sig, cached_result)) = inner.proof_cache.get(&cache_key) {
                if *cached_sig == sig {
                    return cached_result.clone();
                }
            }
        }

        let mut cacheable = true;
        let result: SourceProof;
        if Self::has_symlink_component(&root, &selected.relative_path) {
            cacheable = false;
            result = (None, None, Some("unsafe_symlink".to_string()));
        } else {
            let resolved_root = std::fs::canonicalize(&root);
            let resolved_source = std::fs::canonicalize(&source);
            match (resolved_root, resolved_source) {
                (Ok(resolved_root), Ok(resolved_source)) => {
                    if !resolved_root.is_dir() || !resolved_source.is_file() {
                        cacheable = false;
                        result = (None, None, Some("source_unavailable".to_string()));
                    } else if !is_within(&resolved_source, &resolved_root) {
                        cacheable = false;
                        result = (None, None, Some("unsafe_path".to_string()));
                    } else {
                        let raw_result = (|| -> Result<Vec<u8>, std::io::Error> {
                            let handle = File::open(&resolved_source)?;
                            let mut raw = Vec::new();
                            handle
                                .take(self.max_skill_bytes as u64 + 1)
                                .read_to_end(&mut raw)?;
                            Ok(raw)
                        })();
                        match raw_result {
                            Err(_) => {
                                cacheable = false;
                                result = (None, None, Some("source_unavailable".to_string()));
                            }
                            Ok(raw) => {
                                if raw.len() > self.max_skill_bytes {
                                    result = (None, None, Some("skill_too_large".to_string()));
                                } else {
                                    match parse_skill(
                                        &raw,
                                        &selected.root_id,
                                        &selected.relative_path,
                                        &resolved_root,
                                        &source,
                                    ) {
                                        Err(_) => {
                                            result =
                                                (None, None, Some("skill_changed".to_string()));
                                        }
                                        Ok(reparsed) => {
                                            let digest = sha256_hex(&raw);
                                            if reparsed.normalized_name
                                                != selected.normalized_name
                                                || digest != selected.source_sha256
                                                || raw.len() != selected.source_bytes
                                            {
                                                result = (
                                                    None,
                                                    None,
                                                    Some("skill_changed".to_string()),
                                                );
                                            } else {
                                                result = (Some(digest), Some(raw.len()), None);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {
                    cacheable = false;
                    result = (None, None, Some("source_unavailable".to_string()));
                }
            }
        }
        if cacheable {
            if let Some(sig) = signature {
                inner
                    .proof_cache
                    .insert(cache_key, (sig, result.clone()));
            }
        }
        result
    }

    pub fn observe_skill_loaded(
        &self,
        session_id: &str,
        task_id: &str,
        skill_name: &str,
        provenance: Option<&str>,
        use_count: Option<i64>,
        reused: Option<bool>,
        reuse_after_patch: Option<bool>,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, None, Some(session_id), Some(task_id)) else {
            return false;
        };
        let Some(mut state) = inner.turns.remove(&key) else {
            return false;
        };
        let result = if state.selection.selected.is_none() {
            if !skill_name.is_empty() {
                state.override_loaded = skill_name.to_string();
            }
            false
        } else {
            let selected = state.selection.selected.as_ref().unwrap().skill.clone();
            if normalize_identifier(skill_name) != selected.normalized_name {
                state.override_loaded = skill_name.to_string();
                false
            } else {
                state.host_loaded_event = true;
                state.loaded_provenance = provenance.map(|value| value.to_string());
                state.loaded_use_count = use_count;
                state.loaded_reused = reused;
                state.loaded_reuse_after_patch = reuse_after_patch;
                let (digest, size, error) = self.prove_selected_source(&mut inner, &selected);
                state.source_sha256 = digest;
                state.source_bytes = size;
                state.source_error = error.clone();
                if let Some(err) = error {
                    if !state.errors.contains(&err) {
                        state.errors.push(err);
                    }
                }
                state.hub = self.hub_provenance(&mut inner, &selected);
                true
            }
        };
        inner.turns.insert(key, state);
        result
    }

    // -- tool observation ---------------------------------------------------

    fn remember_tool(&self, state: &mut TurnState, tool_name: &str) {
        let clean_name = tool_name.trim().to_string();
        if clean_name.is_empty() {
            return;
        }
        state.observed_tools.push(clean_name);
        if state.observed_tools.len() > self.observed_tool_limit {
            let excess = state.observed_tools.len() - self.observed_tool_limit;
            state.observed_tools.drain(0..excess);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_execution_event(
        &self,
        inner: &mut Inner,
        state: &mut TurnState,
        tool: &str,
        phase: &str,
        status: &str,
        call_id: &str,
        exit_code: Option<i64>,
        path: &str,
        command: &str,
    ) {
        if !state.run_id.is_empty() {
            if let Some(run) = inner.goal_runs.get_mut(&state.session_id) {
                if run.run_id == state.run_id {
                    if run.events.len() >= 256 {
                        return;
                    }
                    let idx = run.events.len() + 1;
                    let event = ExecutionEvent {
                        event_id: format!("evt_{:03}", idx),
                        evidence_id: format!("ev_{:03}", idx),
                        call_id: call_id.to_string(),
                        tool: tool.to_string(),
                        phase: phase.to_string(),
                        status: status.to_string(),
                        exit_code,
                        path: path.to_string(),
                        run_id: run.run_id.clone(),
                        trust: "runtime_observed".to_string(),
                        command: command.to_string(),
                    };
                    if phase == "pre" && status == "allowed" {
                        let key = if !call_id.is_empty() {
                            call_id.to_string()
                        } else {
                            format!("anon:{}:{}", idx, tool)
                        };
                        run.pending_calls.insert(key, event.clone());
                    } else if phase == "post" {
                        if !call_id.is_empty() && run.pending_calls.contains_key(call_id) {
                            run.pending_calls.remove(call_id);
                        } else if call_id.is_empty() && run.pending_calls.len() > 1 {
                            let marker = format!("unmatched_concurrent:{}", tool);
                            if !run.unmatched_calls.contains(&marker) {
                                run.unmatched_calls.push(marker);
                            }
                        } else if call_id.is_empty() && run.pending_calls.len() == 1 {
                            let sole_key = run.pending_calls.keys().next().cloned().unwrap();
                            if sole_key.starts_with("anon:")
                                && sole_key.ends_with(&format!(":{}", tool))
                            {
                                run.pending_calls.remove(&sole_key);
                            }
                        } else if !call_id.is_empty()
                            && !run.pending_calls.is_empty()
                            && run.pending_calls.keys().any(|key| key.starts_with("anon:"))
                        {
                            let marker = format!("unmatched_call:{}", tool);
                            if !run.unmatched_calls.contains(&marker) {
                                run.unmatched_calls.push(marker);
                            }
                        }
                    }
                    run.events.push(event.clone());
                    if state.execution_events.len() < 128 {
                        state.execution_events.push(event);
                    }
                    return;
                }
            }
        }
        if state.execution_events.len() >= 128 {
            return;
        }
        let idx = state.execution_events.len() + 1;
        state.execution_events.push(ExecutionEvent {
            event_id: format!("evt_{:03}", idx),
            evidence_id: format!("ev_{:03}", idx),
            call_id: call_id.to_string(),
            tool: tool.to_string(),
            phase: phase.to_string(),
            status: status.to_string(),
            exit_code,
            path: path.to_string(),
            run_id: String::new(),
            trust: "runtime_observed".to_string(),
            command: command.to_string(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn guard_tool(
        &self,
        turn_id: Option<&str>,
        session_id: &str,
        task_id: &str,
        tool_name: &str,
        tool_call_id: &str,
        args: Option<&Map<String, Value>>,
    ) -> GuardResult {
        let normalized_tool = normalize_identifier(tool_name);
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, turn_id, Some(session_id), Some(task_id)) else {
            return GuardResult::new(true, "no_turn_state");
        };
        let Some(mut state) = inner.turns.remove(&key) else {
            return GuardResult::new(true, "no_turn_state");
        };
        let result = self.guard_tool_state(&mut inner, &mut state, &normalized_tool, session_id, task_id, tool_name, tool_call_id, args);
        inner.turns.insert(key, state);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn guard_tool_state(
        &self,
        inner: &mut Inner,
        state: &mut TurnState,
        normalized_tool: &str,
        session_id: &str,
        task_id: &str,
        tool_name: &str,
        tool_call_id: &str,
        args: Option<&Map<String, Value>>,
    ) -> GuardResult {
        if SKILL_TOOLS.contains(&normalized_tool) {
            self.remember_tool(state, tool_name);
            return GuardResult::new(true, "skill_tool");
        }
        let selection = state.selection.clone();
        if self.mode == "enforce-tools" && selection.status == "blocked" && selection.required {
            return GuardResult::with_message(
                false,
                &selection.reason,
                &format!("Skill Proof blocked this tool: {}.", selection.reason),
            );
        }
        if selection.selected.is_none() {
            self.remember_tool(state, tool_name);
            return GuardResult::new(true, "no_required_skill");
        }
        if self.mode == "enforce-tools" && !state.host_loaded_event {
            let name = selection.selected.as_ref().unwrap().skill.name.clone();
            return GuardResult::with_message(
                false,
                "selected_skill_not_loaded",
                &format!("Call skill_view for \"{}\" before operational tools.", name),
            );
        }
        if state.host_loaded_event {
            state.active = true;
            state.active_evidence = Some("post_load_tool_call".to_string());
        }
        let skill = selection.selected.as_ref().unwrap().skill.clone();
        let inv = self.resolve_invariants(&skill);
        let call_id = if tool_call_id.is_empty() {
            String::new()
        } else {
            format!("{}:{}:{}", session_id, task_id, tool_call_id)
        };
        let path = extract_event_path(args);
        let command = extract_event_command_default(args);
        if !inv.is_empty() {
            if inv.forbidden_tools.contains(&normalized_tool.to_string()) {
                state.compliance = "failed".to_string();
                push_unique(
                    &mut state.compliance_reasons,
                    format!("forbidden_tool:{}", normalized_tool),
                );
                self.record_execution_event(
                    inner,
                    state,
                    normalized_tool,
                    "pre",
                    "blocked",
                    &call_id,
                    None,
                    &path,
                    &command,
                );
                return GuardResult::with_message(
                    false,
                    "forbidden_tool",
                    &format!(
                        "Skill Proof blocked this tool: skill \"{}\" forbids tool \"{}\".",
                        skill.name, tool_name
                    ),
                );
            }
            if !inv.ordered_tools.is_empty()
                && inv.ordered_tools.contains(&normalized_tool.to_string())
            {
                let idx = inv
                    .ordered_tools
                    .iter()
                    .position(|item| item == normalized_tool)
                    .unwrap();
                let prior = &inv.ordered_tools[..idx];
                let normalized_prior: Vec<String> = state
                    .observed_tools
                    .iter()
                    .map(|item| normalize_identifier(item))
                    .collect();
                let missing: Vec<String> = prior
                    .iter()
                    .filter(|item| !normalized_prior.contains(item))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    state.compliance = "failed".to_string();
                    push_unique(
                        &mut state.compliance_reasons,
                        format!(
                            "order_violation:{}_before_{}",
                            normalized_tool, missing[0]
                        ),
                    );
                    if self.mode == "enforce-tools" {
                        self.record_execution_event(
                            inner,
                            state,
                            normalized_tool,
                            "pre",
                            "blocked",
                            &call_id,
                            None,
                            &path,
                            &command,
                        );
                        return GuardResult::with_message(
                            false,
                            "tool_order_violated",
                            &format!(
                                "Skill Proof blocked this tool: skill \"{}\" requires \"{}\" before \"{}\".",
                                skill.name, missing[0], tool_name
                            ),
                        );
                    }
                }
            }
        }
        self.remember_tool(state, tool_name);
        self.record_execution_event(
            inner,
            state,
            normalized_tool,
            "pre",
            "allowed",
            &call_id,
            None,
            &path,
            &command,
        );
        if state.host_loaded_event {
            return GuardResult::new(true, "selected_skill_loaded");
        }
        GuardResult::new(true, "mode_not_enforcing")
    }

    fn parse_result_mapping(result: &Value) -> Option<Map<String, Value>> {
        match result {
            Value::Object(map) => Some(map.clone()),
            Value::String(text) => match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(map)) => Some(map),
                _ => None,
            },
            _ => None,
        }
    }

    fn extract_exit_code(result: &Value) -> Option<i64> {
        let parsed = Self::parse_result_mapping(result)?;
        match parsed.get("exit_code") {
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        }
    }

    fn classify_tool_outcome(
        status: Option<&str>,
        result: &Value,
        error_type: Option<&str>,
    ) -> String {
        let norm_status = status
            .map(normalize_identifier)
            .unwrap_or_default();
        if error_type.map(|value| !value.is_empty()).unwrap_or(false)
            || ["error", "failed", "blocked", "timeout", "denied"].contains(&norm_status.as_str())
        {
            return "failed".to_string();
        }
        if let Some(parsed) = Self::parse_result_mapping(result) {
            if parsed.get("error").map(py_truthy).unwrap_or(false)
                || matches!(parsed.get("success"), Some(Value::Bool(false)))
            {
                return "failed".to_string();
            }
            if let Some(Value::Number(number)) = parsed.get("exit_code") {
                if let Some(code) = number.as_i64() {
                    return if code == 0 { "success" } else { "failed" }.to_string();
                }
            }
            if matches!(parsed.get("success"), Some(Value::Bool(true))) {
                return "success".to_string();
            }
        }
        if ["success", "ok", "completed"].contains(&norm_status.as_str()) {
            return "success".to_string();
        }
        "unknown".to_string()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_tool_result(
        &self,
        turn_id: Option<&str>,
        session_id: &str,
        task_id: &str,
        tool_name: &str,
        args: Option<&Map<String, Value>>,
        result: &Value,
        status: Option<&str>,
        tool_call_id: &str,
        error_type: Option<&str>,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, turn_id, Some(session_id), Some(task_id)) else {
            return false;
        };
        let Some(mut state) = inner.turns.remove(&key) else {
            return false;
        };
        let norm_tool = normalize_identifier(tool_name);
        let need_remember = match state.observed_tools.last() {
            None => true,
            Some(last) => normalize_identifier(last) != norm_tool,
        };
        if need_remember {
            self.remember_tool(&mut state, tool_name);
        }
        let outcome_status = Self::classify_tool_outcome(status, result, error_type);
        let scoped_id = if tool_call_id.is_empty() {
            String::new()
        } else {
            format!("{}:{}:{}", session_id, task_id, tool_call_id)
        };
        let mut updated = false;
        if !scoped_id.is_empty() {
            for item in state.tool_outcomes.iter_mut() {
                if item.get("call_id").and_then(|v| v.as_str()) == Some(scoped_id.as_str())
                    && item.get("tool").and_then(|v| v.as_str()) == Some(norm_tool.as_str())
                {
                    item.insert("status".to_string(), json!(outcome_status));
                    updated = true;
                    break;
                }
            }
        }
        if !updated && state.tool_outcomes.len() < 64 {
            let mut entry = Map::new();
            entry.insert("tool".to_string(), json!(norm_tool));
            entry.insert("call_id".to_string(), json!(scoped_id));
            entry.insert("status".to_string(), json!(outcome_status));
            state.tool_outcomes.push(entry);
        }
        self.record_execution_event(
            &mut inner,
            &mut state,
            &norm_tool,
            "post",
            &outcome_status,
            &scoped_id,
            Self::extract_exit_code(result),
            &extract_event_path(args),
            &extract_event_command_default(args),
        );
        let outcome = if norm_tool != "skill_view" || state.selection.selected.is_none() {
            false
        } else {
            let supplied_name = match args {
                Some(args_map) => match args_map.get("name") {
                    Some(value) if py_truthy(value) => py_str(value),
                    _ => match args_map.get("skill_name") {
                        Some(value) if py_truthy(value) => py_str(value),
                        _ => String::new(),
                    },
                },
                None => String::new(),
            };
            let selected = state.selection.selected.as_ref().unwrap().skill.clone();
            if normalize_identifier(&supplied_name) != selected.normalized_name {
                false
            } else if args
                .map(|args_map| {
                    !args_map.is_empty()
                        && args_map
                            .get("file_path")
                            .map(py_truthy)
                            .unwrap_or(false)
                })
                .unwrap_or(false)
            {
                false
            } else if status
                .map(|value| {
                    !["success", "ok", "completed"]
                        .contains(&normalize_identifier(value).as_str())
                })
                .unwrap_or(false)
            {
                false
            } else {
                let raw_result: Vec<u8> = match result {
                    Value::String(text) => text.as_bytes().to_vec(),
                    other => python_json_dumps_sorted(other).into_bytes(),
                };
                state.tool_result_sha256_pre_transform = Some(sha256_hex(&raw_result));
                state.tool_result_bytes_pre_transform = Some(raw_result.len());
                if let Ok(parsed) = serde_json::from_slice::<Value>(&raw_result) {
                    if let Some(object) = parsed.as_object() {
                        if matches!(object.get("success"), Some(Value::Bool(true))) {
                            if let Some(Value::String(reported)) = object.get("_source_path") {
                                let reported_path = Path::new(reported);
                                if reported_path.is_absolute() {
                                    let actual = normcase_resolved(reported_path);
                                    let expected = normcase_resolved(&selected.source_path);
                                    state.source_path_match = if actual == expected {
                                        "match".to_string()
                                    } else {
                                        "mismatch".to_string()
                                    };
                                    if actual != expected {
                                        push_unique(
                                            &mut state.errors,
                                            "source_path_mismatch".to_string(),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                true
            }
        };
        inner.turns.insert(key, state);
        outcome
    }

    // -- compliance / receipts ---------------------------------------------

    fn evaluate_compliance(&self, state: &mut TurnState) {
        let Some(selected) = state.selection.selected.as_ref() else {
            state.compliance = "not_applicable".to_string();
            state.verification = "unverified".to_string();
            return;
        };
        let skill = selected.skill.clone();
        let inv = self.resolve_invariants(&skill);
        if inv.is_empty() {
            state.verification = "unverified".to_string();
            if state.host_loaded_event {
                state.compliance = "compliant".to_string();
                push_unique(
                    &mut state.compliance_reasons,
                    "selected_skill_loaded".to_string(),
                );
            } else {
                state.compliance = if state.mode == "nudge" {
                    "skipped_nudge".to_string()
                } else {
                    "failed".to_string()
                };
                push_unique(
                    &mut state.compliance_reasons,
                    "skill_not_loaded".to_string(),
                );
            }
            return;
        }
        if state.compliance == "failed" {
            if state
                .compliance_reasons
                .iter()
                .any(|reason| reason.starts_with("required_tool_failed:"))
            {
                state.verification = "failed".to_string();
            }
            return;
        }
        if !state.host_loaded_event {
            state.compliance = "failed".to_string();
            state.verification = "unverified".to_string();
            push_unique(
                &mut state.compliance_reasons,
                "skill_not_loaded".to_string(),
            );
            return;
        }
        let observed: BTreeSet<String> =
            normalize_identifiers(state.observed_tools.iter().map(|s| s.as_str()));
        let missing: Vec<String> = inv
            .required_tools
            .iter()
            .filter(|tool| !observed.contains(tool.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() {
            state.compliance = "failed".to_string();
            state.verification = "unverified".to_string();
            for item in missing {
                push_unique(
                    &mut state.compliance_reasons,
                    format!("missing_required_tool:{}", item),
                );
            }
            return;
        }
        if !inv.required_tools.is_empty() {
            let mut failed_req: Vec<String> = Vec::new();
            let mut all_executed_ok = true;
            for req in &inv.required_tools {
                let outcomes: Vec<&Map<String, Value>> = state
                    .tool_outcomes
                    .iter()
                    .filter(|item| item.get("tool").and_then(|v| v.as_str()) == Some(req.as_str()))
                    .collect();
                if outcomes.is_empty() {
                    all_executed_ok = false;
                } else if !outcomes
                    .iter()
                    .any(|item| item.get("status").and_then(|v| v.as_str()) == Some("success"))
                {
                    all_executed_ok = false;
                    if outcomes
                        .iter()
                        .any(|item| item.get("status").and_then(|v| v.as_str()) == Some("failed"))
                    {
                        failed_req.push(req.clone());
                    }
                }
            }
            if !failed_req.is_empty() {
                state.compliance = "failed".to_string();
                state.verification = "failed".to_string();
                for req in failed_req {
                    push_unique(
                        &mut state.compliance_reasons,
                        format!("required_tool_failed:{}", req),
                    );
                }
                return;
            }
            state.verification = if all_executed_ok {
                "executed".to_string()
            } else {
                "unverified".to_string()
            };
        } else {
            state.verification = "unverified".to_string();
        }
        state.compliance = "verified".to_string();
    }

    fn candidate_payload(candidate: &RankedCandidate) -> Value {
        let skill = &candidate.skill;
        json!({
            "skill_id": skill.skill_id,
            "name": skill.name,
            "root_id": skill.root_id,
            "relative_path": skill.relative_path,
            "score": candidate.score,
            "reasons": candidate.reasons,
        })
    }

    fn receipt_payload_for_state(&self, inner: &Inner, state: &mut TurnState) -> Map<String, Value> {
        self.evaluate_compliance(state);
        let mut proof_report: Option<Value> = None;
        let active_contract: Option<ProofContract> = match &state.contract {
            Some(contract) => Some(contract.clone()),
            None => state
                .selection
                .selected
                .as_ref()
                .and_then(|item| item.skill.proof_contract.clone()),
        };
        if let Some(contract) = active_contract.as_ref() {
            if !contract.is_empty() {
                let run = if !state.run_id.is_empty() {
                    inner.goal_runs.get(&state.session_id)
                } else {
                    None
                };
                let report = match run {
                    Some(run) if run.run_id == state.run_id => {
                        let mut value = evaluate_contract(
                            contract,
                            &run.events,
                            &run.run_id,
                            &run.unmatched_calls,
                        );
                        if let Value::Object(map) = &mut value {
                            map.insert("turn_count".to_string(), json!(run.turn_ids.len()));
                        }
                        value
                    }
                    _ => evaluate_contract(contract, &state.execution_events, "", &[]),
                };
                let verdict = report
                    .get("verdict")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if verdict == "PASS" {
                    state.verification = "verified".to_string();
                } else if verdict == "FAIL" {
                    state.verification = "failed".to_string();
                } else {
                    state.verification = "unverified".to_string();
                }
                proof_report = Some(report);
            }
        }
        let mut diagnostics: BTreeMap<String, i64> = BTreeMap::new();
        for item in &state.catalog.diagnostics {
            *diagnostics.entry(item.code.clone()).or_insert(0) += 1;
        }
        let diagnostic_counts: Map<String, Value> = diagnostics
            .into_iter()
            .map(|(code, count)| (code, json!(count)))
            .collect();
        let selected = state.selection.selected.as_ref();
        let mut catalog_map = Map::new();
        catalog_map.insert("skill_count".to_string(), json!(state.catalog.skills.len()));
        catalog_map.insert("catalog_hash".to_string(), json!(state.catalog.catalog_hash));
        catalog_map.insert(
            "diagnostic_counts".to_string(),
            Value::Object(diagnostic_counts),
        );
        catalog_map.insert("availability".to_string(), json!(state.availability));
        catalog_map.insert(
            "local_skill_count".to_string(),
            json!(state.local_skill_count),
        );
        catalog_map.insert(
            "host_name_count".to_string(),
            match state.host_name_count {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        catalog_map.insert(
            "host_unindexed_count".to_string(),
            json!(state.host_unindexed.len()),
        );
        catalog_map.insert(
            "host_unindexed_sample".to_string(),
            json!(state.host_unindexed.iter().take(10).collect::<Vec<_>>()),
        );
        catalog_map.insert(
            "host_unindexed_omitted".to_string(),
            json!(state.host_unindexed.len().saturating_sub(10)),
        );
        catalog_map.insert(
            "diagnostics".to_string(),
            Value::Array(
                state
                    .catalog
                    .diagnostics
                    .iter()
                    .take(20)
                    .map(|item| {
                        json!({
                            "code": item.code,
                            "root_id": item.root_id,
                            "relative_path": truncate_chars(&item.relative_path, 240),
                        })
                    })
                    .collect(),
            ),
        );
        catalog_map.insert(
            "diagnostics_omitted".to_string(),
            json!(state.catalog.diagnostics.len().saturating_sub(20)),
        );

        let mut evidence = Map::new();
        evidence.insert("host_loaded_event".to_string(), json!(state.host_loaded_event));
        evidence.insert(
            "hermes_loaded_event".to_string(),
            json!(state.host_loaded_event),
        );
        evidence.insert(
            "override_loaded".to_string(),
            json!(state.override_loaded),
        );
        evidence.insert(
            "provenance".to_string(),
            match &state.loaded_provenance {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "use_count".to_string(),
            match state.loaded_use_count {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "reused".to_string(),
            match state.loaded_reused {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "reuse_after_patch".to_string(),
            match state.loaded_reuse_after_patch {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "source_sha256".to_string(),
            match &state.source_sha256 {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "source_bytes".to_string(),
            match state.source_bytes {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "source_error".to_string(),
            match &state.source_error {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "source_path_match".to_string(),
            json!(state.source_path_match),
        );
        evidence.insert("hub".to_string(), Value::Object(state.hub.clone()));
        evidence.insert("session".to_string(), Value::Object(state.session.clone()));
        evidence.insert(
            "tool_result_sha256_pre_transform".to_string(),
            match &state.tool_result_sha256_pre_transform {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        evidence.insert(
            "tool_result_bytes_pre_transform".to_string(),
            match state.tool_result_bytes_pre_transform {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );

        let mut runtime = Map::new();
        runtime.insert("active".to_string(), json!(state.active));
        runtime.insert(
            "active_evidence".to_string(),
            match &state.active_evidence {
                Some(value) => json!(value),
                None => Value::Null,
            },
        );
        runtime.insert("observed_tools".to_string(), json!(state.observed_tools));
        runtime.insert(
            "tool_outcomes".to_string(),
            Value::Array(
                state
                    .tool_outcomes
                    .iter()
                    .map(|item| Value::Object(item.clone()))
                    .collect(),
            ),
        );

        let mut payload = Map::new();
        payload.insert(
            "schema_version".to_string(),
            json!("skill-proof.receipt.v1"),
        );
        payload.insert("turn_id".to_string(), json!(state.turn_id));
        payload.insert("mode".to_string(), json!(state.mode));
        payload.insert("query_sha256".to_string(), json!(state.query_sha256));
        payload.insert("catalog".to_string(), Value::Object(catalog_map));
        payload.insert(
            "decision".to_string(),
            json!({
                "status": state.selection.status,
                "reason": state.selection.reason,
                "explicit": state.selection.explicit,
                "required": state.selection.required,
            }),
        );
        payload.insert(
            "selected".to_string(),
            match selected {
                Some(item) => Self::candidate_payload(item),
                None => Value::Null,
            },
        );
        payload.insert(
            "candidates".to_string(),
            Value::Array(
                state
                    .selection
                    .candidates
                    .iter()
                    .map(Self::candidate_payload)
                    .collect(),
            ),
        );
        payload.insert("evidence".to_string(), Value::Object(evidence));
        payload.insert("runtime".to_string(), Value::Object(runtime));
        payload.insert("compliance".to_string(), json!(state.compliance));
        payload.insert(
            "compliance_reasons".to_string(),
            json!(state.compliance_reasons),
        );
        payload.insert("verification".to_string(), json!(state.verification));
        if let Some(report) = proof_report {
            payload.insert("proof".to_string(), report);
        }
        if let Some(claim) = &state.claim_check {
            payload.insert("claim_check".to_string(), claim.clone());
        }
        payload.insert("errors".to_string(), json!(state.errors));
        payload.insert("complete".to_string(), json!(state.complete));
        payload.insert(
            "performance".to_string(),
            Value::Object(state.performance.clone()),
        );
        payload.insert(
            "provider".to_string(),
            json!(state
                .vector_trace
                .get("provider_configured")
                .cloned()
                .unwrap_or_else(|| json!("off"))),
        );
        payload.insert(
            "provider_used".to_string(),
            json!(state
                .vector_trace
                .get("provider_used")
                .cloned()
                .unwrap_or_else(|| json!("off"))),
        );
        payload.insert(
            "fallback_reason".to_string(),
            json!(state
                .vector_trace
                .get("fallback_reason")
                .cloned()
                .unwrap_or_else(|| json!("not_used"))),
        );
        payload.insert(
            "embedding_latency_ms".to_string(),
            json!(state
                .vector_trace
                .get("embedding_latency_ms")
                .cloned()
                .unwrap_or_else(|| json!(0.0))),
        );
        payload.insert("model".to_string(), Value::Null);
        payload
    }

    pub fn receipt(
        &self,
        turn_id: Option<&str>,
        session_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Map<String, Value> {
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, turn_id, session_id, task_id) else {
            return Map::new();
        };
        let Some(mut state) = inner.turns.remove(&key) else {
            return Map::new();
        };
        let payload = self.receipt_payload_for_state(&inner, &mut state);
        inner.turns.insert(key, state);
        payload
    }

    pub fn record_timing(&self, turn_id: &str, listing_ms: f64, total_ms: f64) {
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, Some(turn_id), None, None) else {
            return;
        };
        if let Some(state) = inner.turns.get_mut(&key) {
            state
                .performance
                .insert("listing_ms".to_string(), json!(py_round(listing_ms, 3)));
            state
                .performance
                .insert("total_ms".to_string(), json!(py_round(total_ms, 3)));
        }
    }

    pub fn record_prompt_reduction(&self, turn_id: &str, chars_removed: i64) {
        if chars_removed <= 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, Some(turn_id), None, None) else {
            return;
        };
        if let Some(state) = inner.turns.get_mut(&key) {
            let existing = state
                .performance
                .get("skill_index_chars_removed")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            state.performance.insert(
                "skill_index_chars_removed".to_string(),
                json!(existing + chars_removed),
            );
        }
    }

    pub fn record_claim_check(
        &self,
        response_text: &str,
        turn_id: Option<&str>,
        session_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Option<Value> {
        let mut inner = self.inner.lock().unwrap();
        let key = resolve_turn_key(&inner, turn_id, session_id, task_id)?;
        let mut state = inner.turns.remove(&key)?;
        let payload = self.receipt_payload_for_state(&inner, &mut state);
        let proof_report = match payload.get("proof") {
            Some(Value::Object(map)) => Some(Value::Object(map.clone())),
            _ => None,
        };
        let claim = match proof_report.as_ref() {
            Some(report) => {
                let value = check_claim_contradiction(response_text, Some(report));
                state.claim_check = Some(value.clone());
                Some(value)
            }
            None => None,
        };
        inner.turns.insert(key, state);
        claim
    }

    pub fn finish_turn(&self, turn_id: &str) -> Map<String, Value> {
        let mut inner = self.inner.lock().unwrap();
        let clean_turn = text_id(turn_id);
        if clean_turn.is_empty() {
            return Map::new();
        }
        let Some(mut state) = inner.turns.remove(&clean_turn) else {
            return Map::new();
        };
        let was_complete = state.complete;
        state.complete = true;
        if let Some(memory) = inner.sessions.get_mut(&state.session_id) {
            if memory.focus.as_deref().map(|f| !f.is_empty()).unwrap_or(false)
                && memory.focus_remaining > 0
            {
                memory.focus_remaining -= 1;
            }
        }
        let payload = self.receipt_payload_for_state(&inner, &mut state);
        if self.telemetry_enabled && !was_complete {
            if let Some(selected) = state.selection.selected.as_ref() {
                let duration_ms = state
                    .performance
                    .get("total_ms")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                self.log_skill_telemetry(&selected.skill.name, &state.compliance, duration_ms);
            }
        }
        inner.turns.insert(clean_turn, state);
        let completed: Vec<String> = inner
            .turn_order
            .iter()
            .filter(|key| {
                inner
                    .turns
                    .get(*key)
                    .map(|state| state.complete)
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if completed.len() > self.retained_turn_limit {
            let remove_count = completed.len() - self.retained_turn_limit;
            for key in &completed[..remove_count] {
                inner.turns.remove(key);
                inner.turn_order.retain(|item| item != key);
            }
        }
        let live: HashSet<String> = inner.turns.keys().cloned().collect();
        inner.latest_by_task.retain(|_, value| live.contains(value));
        inner.latest_by_session.retain(|_, value| live.contains(value));
        payload
    }

    pub fn overlap(&self, min_similarity: f64, limit: usize) -> Value {
        let catalog = {
            let _guard = self.inner.lock().unwrap();
            scan_catalog_with(&self.roots, self.max_skill_bytes, self.disabled.as_ref())
        };
        let report = overlap_report(&catalog, min_similarity, limit);
        serde_json::to_value(report).expect("serialize overlap report")
    }

    pub fn refresh_catalog(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.catalog_cache = None;
        inner.filtered_view_cache.clear();
        inner.catalog_scan_at = f64::NEG_INFINITY;
    }

    pub fn latest_catalog(&self) -> Option<Catalog> {
        self.inner.lock().unwrap().catalog_cache.clone()
    }

    pub fn latest_turn_id(&self) -> Option<String> {
        self.inner.lock().unwrap().latest_turn_id.clone()
    }

    pub fn summary(
        &self,
        turn_id: Option<&str>,
        session_id: Option<&str>,
        task_id: Option<&str>,
    ) -> String {
        let mut inner = self.inner.lock().unwrap();
        let Some(key) = resolve_turn_key(&inner, turn_id, session_id, task_id) else {
            return "Skill Proof: no turn evidence".to_string();
        };
        let Some(mut state) = inner.turns.remove(&key) else {
            return "Skill Proof: no turn evidence".to_string();
        };
        self.evaluate_compliance(&mut state);
        let name = state
            .selection
            .selected
            .as_ref()
            .map(|item| item.skill.name.clone())
            .unwrap_or_else(|| "none".to_string());
        let loaded = if state.host_loaded_event { "yes" } else { "no" };
        let active = if state.active { "yes" } else { "no" };
        let result = format!(
            "Skill Proof: selected={} loaded={} active={} compliance={} verification={}",
            name, loaded, active, state.compliance, state.verification
        );
        inner.turns.insert(key, state);
        result
    }

    pub fn session_state(&self, session_id: &str) -> Map<String, Value> {
        let inner = self.inner.lock().unwrap();
        let clean = text_id(session_id);
        let mut out = Map::new();
        out.insert("enabled".to_string(), json!(self.session_memory));
        match inner.sessions.get(&clean) {
            None => {
                out.insert("history".to_string(), json!([]));
                out.insert("focus".to_string(), json!(""));
                out.insert("focus_remaining".to_string(), json!(0));
            }
            Some(memory) => {
                out.insert("history".to_string(), json!(memory.stack));
                let has_focus = memory.focus.as_deref().map(|f| !f.is_empty()).unwrap_or(false);
                out.insert(
                    "focus".to_string(),
                    json!(memory.focus.clone().unwrap_or_default()),
                );
                out.insert(
                    "focus_remaining".to_string(),
                    json!(if has_focus { memory.focus_remaining } else { 0 }),
                );
            }
        }
        out
    }

    pub fn forget_session(&self, session_id: &str) -> bool {
        let clean = text_id(session_id);
        if clean.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        let mut dropped = inner.sessions.remove(&clean).is_some();
        inner.session_order.retain(|item| item != &clean);
        if let Some(mut run) = inner.goal_runs.remove(&clean) {
            run.status = "closed".to_string();
            dropped = true;
        }
        inner.goal_run_order.retain(|item| item != &clean);
        dropped
    }

    pub fn close_goal_run_for_turn(&self, turn_id: &str) -> bool {
        let clean_turn = text_id(turn_id);
        if clean_turn.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        if let Some(state) = inner.turns.get(&clean_turn) {
            if !state.session_id.is_empty() {
                let session_id = state.session_id.clone();
                return close_goal_run_locked(&mut inner, &session_id);
            }
        }
        let order = inner.goal_run_order.clone();
        for session_id in order {
            if let Some(run) = inner.goal_runs.get(&session_id) {
                if run.turn_ids.contains(&clean_turn) {
                    return close_goal_run_locked(&mut inner, &session_id);
                }
            }
        }
        false
    }

    pub fn close_goal_run(&self, session_id: &str) -> bool {
        let clean = text_id(session_id);
        if clean.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        close_goal_run_locked(&mut inner, &clean)
    }

    fn log_skill_telemetry(&self, skill_name: &str, action: &str, duration_ms: f64) {
        let resolved_dir = match &self.telemetry_dir {
            Some(dir) => dir.clone(),
            None => {
                let configured = std::env::var("SKILL_PROOF_DATA_DIR")
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if configured.is_empty() {
                    home_dir().join(".skill-proof")
                } else {
                    expanduser(Path::new(&configured))
                }
            }
        };
        let _ = std::fs::create_dir_all(&resolved_dir);
        let log_path = resolved_dir.join("usage.jsonl");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        let mut record = Map::new();
        record.insert("ts".to_string(), json!(now));
        record.insert("skill".to_string(), json!(skill_name));
        record.insert("action".to_string(), json!(action));
        record.insert(
            "duration_ms".to_string(),
            json!(py_round(duration_ms, 2)),
        );
        let line = serde_json::to_string(&Value::Object(record)).unwrap_or_default();
        if let Ok(mut handle) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            use std::io::Write;
            let _ = writeln!(handle, "{}", line);
        }
    }
}

fn close_goal_run_locked(inner: &mut Inner, session_id: &str) -> bool {
    let Some(mut run) = inner.goal_runs.remove(session_id) else {
        return false;
    };
    run.status = "closed".to_string();
    inner.goal_run_order.retain(|item| item != session_id);
    true
}

/// Python `_state` resolution: turn_id wins when truthy, then session/task.
fn resolve_turn_key(
    inner: &Inner,
    turn_id: Option<&str>,
    session_id: Option<&str>,
    task_id: Option<&str>,
) -> Option<String> {
    if let Some(raw_turn) = turn_id.filter(|value| !value.is_empty()) {
        let clean_turn = text_id(raw_turn);
        let state = inner.turns.get(&clean_turn)?;
        if let Some(raw_session) = session_id.filter(|value| !value.is_empty()) {
            if state.session_id != text_id(raw_session) {
                return None;
            }
        }
        if let Some(raw_task) = task_id.filter(|value| !value.is_empty()) {
            if state.task_id != text_id(raw_task) {
                return None;
            }
        }
        return Some(clean_turn);
    }
    let session = text_id(session_id.unwrap_or(""));
    let task = text_id(task_id.unwrap_or(""));
    if !session.is_empty() || !task.is_empty() {
        if let Some(resolved) = inner
            .latest_by_task
            .get(&(session.clone(), task.clone()))
        {
            if inner.turns.contains_key(resolved) {
                return Some(resolved.clone());
            }
        }
        if !task.is_empty() {
            return None;
        }
    }
    if !session.is_empty() {
        if let Some(resolved) = inner.latest_by_session.get(&session) {
            if inner.turns.contains_key(resolved) {
                return Some(resolved.clone());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Audit record (mirrors the Hermes plugin's `_audit_record`)
// ---------------------------------------------------------------------------

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn now_iso_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        year, month, day, hour, minute, second
    )
}

/// Build one `skill-proof.audit.v1` record from a finished receipt.
///
/// Mirrors `SkillProofPlugin._audit_record` from the Hermes adapter; `ts` is
/// the only volatile field.
pub fn audit_record(receipt: &Map<String, Value>, session_id: &str) -> Map<String, Value> {
    let empty = Map::new();
    let decision = object_field(receipt, "decision").unwrap_or(&empty);
    let selected = object_field(receipt, "selected").unwrap_or(&empty);
    let evidence = object_field(receipt, "evidence").unwrap_or(&empty);
    let session = object_field(evidence, "session").unwrap_or(&empty);
    let runtime = object_field(receipt, "runtime").unwrap_or(&empty);
    let performance = object_field(receipt, "performance").unwrap_or(&empty);
    let trace_id_value = std::env::var("TRINITY_TRACE_ID")
        .ok()
        .filter(|value| !value.is_empty())
        .map(Value::String)
        .or_else(|| receipt.get("trace_id").cloned());
    let trace_id = match trace_id_value {
        Some(value) if py_truthy(&value) => {
            json!(truncate_chars(&py_str(&value), 64))
        }
        _ => Value::Null,
    };
    let raw_candidates: Vec<Value> = match receipt.get("candidates") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let mut top_candidates: Vec<Value> = Vec::new();
    for candidate in raw_candidates.iter().take(3) {
        if let Some(item) = candidate.as_object() {
            if let Some(name) = item.get("name") {
                if py_truthy(name) {
                    top_candidates.push(json!({
                        "name": name,
                        "score": item.get("score").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    let mut reasons: Vec<Value> = Vec::new();
    if let Some(Value::Array(items)) = selected.get("reasons") {
        if !items.is_empty() {
            reasons = items.clone();
        }
    }
    let explicit = decision
        .get("explicit")
        .map(py_truthy)
        .unwrap_or(false);
    let override_loaded = match evidence.get("override_loaded") {
        Some(value) if py_truthy(value) => value.clone(),
        _ => Value::Null,
    };
    let loaded_value = if evidence.contains_key("host_loaded_event") {
        evidence.get("host_loaded_event")
    } else {
        evidence.get("hermes_loaded_event")
    };
    let loaded = loaded_value.map(py_truthy).unwrap_or(false);
    let proof_verdict = match receipt.get("proof") {
        Some(Value::Object(proof)) => proof.get("verdict").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let catalog_size = match receipt.get("catalog") {
        Some(Value::Object(catalog)) => catalog.get("skill_count").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let errors = match receipt.get("errors") {
        Some(Value::Array(items)) => Value::Array(items.clone()),
        _ => json!([]),
    };

    let mut record = Map::new();
    record.insert("schema".to_string(), json!("skill-proof.audit.v1"));
    record.insert("ts".to_string(), json!(now_iso_utc()));
    record.insert("trace_id".to_string(), trace_id);
    record.insert(
        "turn_id".to_string(),
        receipt.get("turn_id").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "session_sha256".to_string(),
        json!(sha256_hex(session_id.as_bytes())[..16].to_string()),
    );
    record.insert(
        "status".to_string(),
        decision.get("status").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "reason".to_string(),
        decision.get("reason").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "selected".to_string(),
        selected.get("name").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "score".to_string(),
        selected.get("score").cloned().unwrap_or(Value::Null),
    );
    record.insert("reasons".to_string(), Value::Array(reasons));
    record.insert("top_candidates".to_string(), Value::Array(top_candidates));
    record.insert("explicit".to_string(), json!(explicit));
    record.insert("override_loaded".to_string(), override_loaded);
    record.insert(
        "focus".to_string(),
        session.get("focus").cloned().unwrap_or(Value::Null),
    );
    record.insert("loaded".to_string(), json!(loaded));
    record.insert(
        "compliance".to_string(),
        receipt.get("compliance").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "verification".to_string(),
        receipt.get("verification").cloned().unwrap_or(Value::Null),
    );
    record.insert("proof_verdict".to_string(), proof_verdict);
    record.insert(
        "provider".to_string(),
        receipt.get("provider").cloned().unwrap_or_else(|| json!("off")),
    );
    record.insert(
        "provider_used".to_string(),
        receipt
            .get("provider_used")
            .cloned()
            .unwrap_or_else(|| json!("off")),
    );
    record.insert(
        "fallback_reason".to_string(),
        receipt.get("fallback_reason").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "embedding_latency_ms".to_string(),
        receipt
            .get("embedding_latency_ms")
            .cloned()
            .unwrap_or_else(|| json!(0.0)),
    );
    record.insert(
        "model".to_string(),
        receipt.get("model").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "active".to_string(),
        json!(runtime.get("active").map(py_truthy).unwrap_or(false)),
    );
    record.insert("errors".to_string(), errors);
    record.insert(
        "query_sha256".to_string(),
        receipt.get("query_sha256").cloned().unwrap_or(Value::Null),
    );
    record.insert("catalog_size".to_string(), catalog_size);
    record.insert(
        "listing_ms".to_string(),
        performance.get("listing_ms").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "total_ms".to_string(),
        performance.get("total_ms").cloned().unwrap_or(Value::Null),
    );
    record
}

// Keep imports used across cfg/platforms and future surfaces explicit.
#[allow(dead_code)]
fn _unused_helpers() {
    let _ = load_disabled_skills(None);
    let _ = string_or_empty(&Map::new(), "x");
    let _ = list_or_empty(&Map::new(), "x");
    let _ = value_or_null(&Map::new(), "x");
}
