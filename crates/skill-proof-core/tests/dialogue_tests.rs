//! Port of the negation / dialogue assertions in the Python oracle tests:
//! `tests/test_multilingual_expansion.py`, `tests/test_global_hardening.py`
//! (multilingual negation), `tests/test_memcore_synergy.py` (trigger regex +
//! neutral veto file), `tests/test_core.py` (negation helper assertions).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use skill_proof_core::catalog::scan_catalog_with;
use skill_proof_core::dialogue::{
    clear_memcore_veto_cache, contrastive_split, memcore_skill_vetoes, normalize_veto_name,
    parse_dialogue_reference, query_might_contain_negation, release_remainder, skill_is_negated,
    DialogueReference, MEMCORE_TRIGGER_RE,
};
use skill_proof_core::ranking::{select_skill, SelectOptions};

/// Env vars and the persistent-veto cache are process-global; serialize the
/// tests that touch them (mirrors Python's per-test `_MEMCORE_VETO_CACHE` reset).
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> TempDir {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let unique = format!(
            "dialogue-{}-{}-{}-{}",
            label,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let path = base.join(unique);
        fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct EnvRestore {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: &Path) -> EnvRestore {
        let old = std::env::var_os(key);
        std::env::set_var(key, value);
        EnvRestore { key, old }
    }

    fn set_str(key: &'static str, value: &str) -> EnvRestore {
        let old = std::env::var_os(key);
        std::env::set_var(key, value);
        EnvRestore { key, old }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.old {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

// ---------------------------------------------------------------------------
// test_multilingual_expansion.py
// ---------------------------------------------------------------------------

#[test]
fn german_negation_veto() {
    let _guard = lock_env();
    assert!(skill_is_negated(
        "python-tdd",
        "Bitte nicht python-tdd verwenden",
        &[],
        None
    ));
    assert!(skill_is_negated(
        "python-tdd",
        "Ohne python-tdd entwickeln",
        &[],
        None
    ));
}

#[test]
fn french_negation_veto() {
    let _guard = lock_env();
    assert!(skill_is_negated(
        "python-tdd",
        "Ne pas utiliser python-tdd ici",
        &[],
        None
    ));
    assert!(skill_is_negated("python-tdd", "Sans python-tdd", &[], None));
}

#[test]
fn spanish_negation_veto() {
    let _guard = lock_env();
    assert!(skill_is_negated(
        "python-tdd",
        "No usar python-tdd en este proyecto",
        &[],
        None
    ));
    assert!(skill_is_negated("python-tdd", "Sin python-tdd", &[], None));
}

#[test]
fn japanese_negation_veto() {
    let _guard = lock_env();
    assert!(skill_is_negated(
        "python-tdd",
        "python-tddは使わないでください",
        &[],
        None
    ));
    assert!(skill_is_negated(
        "python-tdd",
        "python-tddは不要です",
        &[],
        None
    ));
}

#[test]
fn vietnamese_negation_veto() {
    let _guard = lock_env();
    assert!(skill_is_negated(
        "python-tdd",
        "Đừng dùng python-tdd",
        &[],
        None
    ));
    assert!(skill_is_negated(
        "python-tdd",
        "Không dùng python-tdd",
        &[],
        None
    ));
}

#[test]
fn japanese_dialogue_repeat() {
    let reference = parse_dialogue_reference("さっきと同じスキルでお願い", &[]).expect("reference");
    assert_eq!(reference.kind, "repeat");
}

#[test]
fn german_dialogue_release() {
    let reference = parse_dialogue_reference("aufhören mit python-tdd", &[]).expect("reference");
    assert_eq!(reference.kind, "release");
}

// ---------------------------------------------------------------------------
// test_global_hardening.py
// ---------------------------------------------------------------------------

#[test]
fn multilingual_negation() {
    let _guard = lock_env();
    // Chinese: 不要用 / 别用
    assert!(skill_is_negated(
        "python-tdd",
        "不要用 python-tdd 做这个任务",
        &[],
        None
    ));
    // Thai: ห้ามใช้ / อย่าใช้
    assert!(skill_is_negated(
        "python-tdd",
        "ห้ามใช้ python-tdd ในงานนี้",
        &[],
        None
    ));
    // English: don't use
    assert!(skill_is_negated(
        "python-tdd",
        "don't use python-tdd for this",
        &[],
        None
    ));
}

// ---------------------------------------------------------------------------
// test_memcore_synergy.py
// ---------------------------------------------------------------------------

#[test]
fn memcore_regex_triggers() {
    let triggered = |text: &str| -> Vec<String> {
        MEMCORE_TRIGGER_RE
            .captures_iter(text)
            .map(|caps| caps[1].to_lowercase())
            .collect()
    };
    assert!(triggered("ห้ามใช้ test-driven-development")
        .contains(&"test-driven-development".to_string()));
    assert!(triggered("don't use tdd").contains(&"tdd".to_string()));
    assert!(triggered("อย่าใช้ code-review").contains(&"code-review".to_string()));
}

#[test]
fn neutral_veto_file_blocks_non_negated_select_skill() {
    let _guard = lock_env();
    let tmp = TempDir::new("veto");
    let veto_file = tmp.path.join("skill-vetoes.json");
    fs::write(&veto_file, "[\"tdd\"]").unwrap();

    let skills_root = tmp.path.join("skills");
    for (name, description) in [
        ("tdd", "Write tests before writing application code workflow"),
        ("code-review", "Inspect pull requests for quality"),
    ] {
        let dir = skills_root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nSteps.\n"),
        )
        .unwrap();
    }

    let _veto_env = EnvRestore::set("SKILL_PROOF_VETO_FILE", &veto_file);
    let _db_env = EnvRestore::set_str("SKILL_PROOF_MEMCORE_DB", "");
    clear_memcore_veto_cache();

    let mut roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    roots.insert("local".to_string(), skills_root.clone());
    let empty: BTreeSet<String> = BTreeSet::new();
    let catalog = scan_catalog_with(&roots, 262144, Some(&empty));

    let options = SelectOptions::default();
    let sel_tdd = select_skill(&catalog, "apply tdd workflow for this module", &options);
    let sel_unrelated = select_skill(&catalog, "completely unrelated astrology query", &options);
    let sel_other = select_skill(&catalog, "code-review my pull request", &options);

    drop(_veto_env);
    drop(_db_env);
    clear_memcore_veto_cache();

    assert_eq!(sel_tdd.status, "no_match");
    assert_eq!(sel_tdd.reason, "negated_skill");
    assert_eq!(sel_unrelated.status, "no_match");
    assert_eq!(sel_unrelated.reason, "below_threshold");
    assert_eq!(sel_other.status, "selected");
    assert_eq!(
        sel_other.selected.as_ref().unwrap().skill.name,
        "code-review"
    );
}

#[test]
fn veto_file_object_payload_and_trigger_extraction() {
    let _guard = lock_env();
    let tmp = TempDir::new("veto-object");
    let veto_file = tmp.path.join("skill-vetoes.json");
    fs::write(
        &veto_file,
        "{\"vetoes\": [\"don't use my_skill\"], \"blocked\": [\"plain-name\"], \"skills\": [\"   \"]}",
    )
    .unwrap();
    let _veto_env = EnvRestore::set("SKILL_PROOF_VETO_FILE", &veto_file);
    let _db_env = EnvRestore::set_str("SKILL_PROOF_MEMCORE_DB", "");
    clear_memcore_veto_cache();

    let vetoes = memcore_skill_vetoes();
    drop(_veto_env);
    drop(_db_env);
    clear_memcore_veto_cache();

    assert!(vetoes.contains("my-skill"));
    assert!(vetoes.contains("plain-name"));
    assert_eq!(vetoes.len(), 2);
}

#[test]
fn missing_veto_file_yields_empty_set() {
    let _guard = lock_env();
    let tmp = TempDir::new("no-veto");
    let missing = tmp.path.join("missing-vetoes.json");
    let _veto_env = EnvRestore::set("SKILL_PROOF_VETO_FILE", &missing);
    let _db_env = EnvRestore::set_str("SKILL_PROOF_MEMCORE_DB", "");
    clear_memcore_veto_cache();
    let vetoes = memcore_skill_vetoes();
    drop(_veto_env);
    drop(_db_env);
    clear_memcore_veto_cache();
    assert!(vetoes.is_empty());
}

// ---------------------------------------------------------------------------
// Negation helpers / boundaries
// ---------------------------------------------------------------------------

#[test]
fn normalize_veto_name_replaces_underscores() {
    assert_eq!(normalize_veto_name("My_Skill"), "my-skill");
    assert_eq!(normalize_veto_name("  Python-TDD  "), "python-tdd");
}

#[test]
fn negation_probe_and_boundary() {
    let _guard = lock_env();
    assert!(!query_might_contain_negation(""));
    assert!(!query_might_contain_negation("please use python-tdd"));
    assert!(query_might_contain_negation("do not use python-tdd"));
    assert!(query_might_contain_negation("ไม่เอา python-tdd"));

    // The name boundary refuses "python-tddx" after a veto clause.
    assert!(!skill_is_negated(
        "python-tdd",
        "don't use python-tddx",
        &[],
        None
    ));
    // Thai loose window reaches across spaceless runs.
    assert!(skill_is_negated(
        "python-tdd",
        "ไม่ต้องใช้python-tdd",
        &[],
        None
    ));
    // Alias veto: "ไม่เอา TDD" vetoes a skill whose alias is TDD.
    let aliases = vec!["TDD".to_string()];
    assert!(skill_is_negated(
        "test-driven-development",
        "ไม่เอา TDD",
        &aliases,
        None
    ));
}

#[test]
fn contrastive_split_directions() {
    let named_python = |side: &str| side.contains("python-tdd");
    let named_frontend = |side: &str| side.contains("frontend-design");

    // "instead of": left is the requested side; rejected side must name a skill
    let split = contrastive_split(
        "use python-tdd instead of frontend-design",
        |side| named_python(side) || named_frontend(side),
    )
    .unwrap();
    assert_eq!(split.0, "use python-tdd");
    assert_eq!(split.1, "frontend-design");

    // "but" auto: the negated side is rejected
    let split = contrastive_split(
        "Use $python-tdd but without frontend-design",
        |side| named_python(side) || named_frontend(side),
    )
    .unwrap();
    assert_eq!(split.0, "Use $python-tdd");
    assert_eq!(split.1, "without frontend-design");

    // Thai "แต่ให้": right side is requested
    let split = contrastive_split(
        "อย่าใช้ python-tdd แต่ให้ใช้ frontend-design",
        |side| named_python(side) || named_frontend(side),
    )
    .unwrap();
    assert_eq!(split.0, "ใช้ frontend-design");
    assert_eq!(split.1, "อย่าใช้ python-tdd");

    // No known skill in the rejected clause -> unchanged path
    assert!(contrastive_split("I like tea but coffee is fine", |_| false).is_none());
}

#[test]
fn dialogue_reference_named_skill_and_release_remainder() {
    let known = vec!["python-tdd".to_string(), "frontend-design".to_string()];
    let reference = parse_dialogue_reference("stop using python-tdd and design a landing page", &known)
        .expect("reference");
    assert_eq!(reference.kind, "release");
    assert_eq!(reference.name, "python-tdd");

    let remainder = release_remainder(
        "stop using python-tdd and design a landing page",
        &reference,
        "python-tdd",
    )
    .unwrap();
    assert_eq!(remainder, "and design a landing page");

    let keep = parse_dialogue_reference("keep using python-tdd", &known).expect("reference");
    assert_eq!(keep.kind, "focus");
    assert_eq!(keep.name, "python-tdd");

    let unknown_name = parse_dialogue_reference("keep using mystery-skill", &known).expect("reference");
    assert_eq!(unknown_name.kind, "focus");
    assert_eq!(unknown_name.name, "mystery-skill");

    let previous = parse_dialogue_reference("use the previous skill", &known).expect("reference");
    assert_eq!(previous.kind, "previous");

    let manual = DialogueReference {
        kind: "release".to_string(),
        phrase: "stop using".to_string(),
        name: String::new(),
    };
    let cut = release_remainder("stop using and do something", &manual, "").unwrap();
    assert_eq!(cut, "and do something");
}
