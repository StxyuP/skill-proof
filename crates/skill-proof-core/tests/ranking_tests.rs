//! Port of the ranking/selection assertions in the Python oracle tests:
//! `tests/test_core.py` (SelectionTests), `tests/test_global_hardening.py`
//! (tokenization + Korean routing), `tests/test_plugin.py` (Thai concept
//! bridge + user synonyms), `tests/test_hub_routing_and_eval.py` (deep
//! routing), `tests/test_vector.py` (lexical negation path).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use skill_proof_core::catalog::{
    contains_spaceless_script, extract_explicit_skill_names, identifier_in_query,
    normalize_identifier, scan_catalog_with, DEFAULT_MAX_SKILL_BYTES,
};
use skill_proof_core::dialogue::{query_might_contain_negation, skill_is_negated};
use skill_proof_core::models::Catalog;
use skill_proof_core::ranking::{
    catalog_duplicate_names, load_user_synonyms, normalize_morph, overlap_report, py_round,
    select_skill, skill_spaceless_ngrams, suggest_fleet_agent, tokens, SelectOptions,
};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> TempDir {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let unique = format!(
            "ranking-{}-{}-{}-{}",
            label,
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst),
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

fn skill_bytes(name: &str, description: &str, body: &str) -> Vec<u8> {
    format!(
        "---\nname: {name}\ndescription: {description}\nmetadata:\n  hermes:\n    tags: [testing, workflow]\n---\n\n# {name}\n\n{body}\n"
    )
    .into_bytes()
}

fn write_skill(root: &Path, relative_dir: &str, name: &str, description: &str) -> PathBuf {
    let skill_dir = root.join(relative_dir);
    fs::create_dir_all(&skill_dir).expect("mkdir skill dir");
    let path = skill_dir.join("SKILL.md");
    fs::write(&path, skill_bytes(name, description, "Follow the workflow.")).expect("write skill");
    path
}

fn write_raw(root: &Path, relative_dir: &str, content: &str) -> PathBuf {
    let dir = root.join(relative_dir);
    fs::create_dir_all(&dir).expect("mkdir raw dir");
    let path = dir.join("SKILL.md");
    fs::write(&path, content).expect("write raw skill");
    path
}

fn scan_root(root: &Path) -> Catalog {
    let mut roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    roots.insert("local".to_string(), root.to_path_buf());
    let empty: BTreeSet<String> = BTreeSet::new();
    scan_catalog_with(&roots, DEFAULT_MAX_SKILL_BYTES, Some(&empty))
}

fn catalog(rows: &[(&str, &str)]) -> (Catalog, TempDir) {
    let tmp = TempDir::new("selection");
    for (index, (name, description)) in rows.iter().enumerate() {
        write_skill(&tmp.path, &format!("skill-{index}"), name, description);
    }
    let cat = scan_root(&tmp.path);
    (cat, tmp)
}

fn opts() -> SelectOptions {
    SelectOptions::default()
}

// ---------------------------------------------------------------------------
// test_core.py SelectionTests
// ---------------------------------------------------------------------------

#[test]
fn explicit_unique_name_overrides_lexical_ranking() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Write tests before Python implementation"),
        ("frontend-design", "Design a polished landing page and frontend"),
    ]);
    let mut options = opts();
    options.explicit_names = vec!["python-tdd".to_string()];
    let result = select_skill(
        &cat,
        "Design a landing page but use the requested skill",
        &options,
    );
    assert_eq!(result.status, "selected");
    assert_eq!(result.selected.as_ref().unwrap().skill.name, "python-tdd");
    assert!(result.explicit);
}

#[test]
fn unknown_explicit_name_does_not_fallback() {
    let (cat, _tmp) = catalog(&[("frontend-design", "Design a polished landing page")]);
    let mut options = opts();
    options.explicit_names = vec!["missing-skill".to_string()];
    let result = select_skill(&cat, "Design a landing page", &options);
    assert_eq!(result.status, "blocked");
    assert_eq!(result.reason, "unknown_explicit_skill");
    assert!(result.selected.is_none());
}

#[test]
fn ambiguous_explicit_name_is_not_chosen_by_path_order() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "First copy"),
        ("Python-TDD", "Second copy"),
    ]);
    let mut options = opts();
    options.explicit_names = vec!["python-tdd".to_string()];
    let result = select_skill(&cat, "Use tests", &options);
    assert_eq!(result.status, "blocked");
    assert_eq!(result.reason, "ambiguous_explicit_skill");
}

#[test]
fn multiple_explicit_names_fail_closed() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Testing"),
        ("frontend-design", "Frontend"),
    ]);
    let mut options = opts();
    options.explicit_names = vec!["python-tdd".to_string(), "frontend-design".to_string()];
    let result = select_skill(&cat, "Use two skills", &options);
    assert_eq!(result.status, "blocked");
    assert_eq!(result.reason, "multiple_explicit_skills");
}

#[test]
fn exact_name_match_outranks_description_only_match() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Test Python changes"),
        (
            "general-testing",
            "A broad workflow mentioning python-tdd many times",
        ),
    ]);
    let result = select_skill(&cat, "Please use python-tdd for this change", &opts());
    assert_eq!(result.status, "selected");
    assert_eq!(result.selected.as_ref().unwrap().skill.name, "python-tdd");
}

#[test]
fn negated_skill_name_is_not_selected() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Test Python changes"),
        ("frontend-design", "Design a polished landing page"),
    ]);
    let result = select_skill(&cat, "Please do not use python-tdd for this change", &opts());
    assert!(result.selected.is_none());
    assert_eq!(result.status, "no_match");
    assert_eq!(result.reason, "negated_skill");
}

#[test]
fn thai_negation_excludes_skill() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Test Python changes"),
        ("frontend-design", "Design a polished landing page"),
    ]);
    let result = select_skill(&cat, "ไม่เอา python-tdd", &opts());
    assert!(result.selected.is_none());
    assert_eq!(result.status, "no_match");
    assert_eq!(result.reason, "negated_skill");
}

#[test]
fn mixed_spaceless_query_selects_spaced_skill() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Test Python changes with test-driven development tdd"),
        ("frontend-design", "Design a polished landing page and frontend"),
    ]);
    let result = select_skill(&cat, "ช่วยทำ tdd ในโปรเจกต์นี้ให้หน่อย", &opts());
    assert_eq!(result.status, "selected");
    assert_eq!(result.selected.as_ref().unwrap().skill.name, "python-tdd");
}

#[test]
fn negated_explicit_name_falls_back_to_lexical() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Test Python changes"),
        ("frontend-design", "Design a polished landing page"),
    ]);
    let query = "Don't use $python-tdd here";
    let known = vec!["python-tdd".to_string(), "frontend-design".to_string()];
    let names = extract_explicit_skill_names(query, Some(&known));
    assert_eq!(names, vec!["python-tdd".to_string()]);
    let mut options = opts();
    options.explicit_names = names;
    let result = select_skill(&cat, query, &options);
    assert!(result.selected.is_none());
    assert_eq!(result.status, "no_match");
}

#[test]
fn explicit_request_survives_other_skill_negation() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Test Python changes"),
        ("frontend-design", "Design a polished landing page"),
    ]);
    let query = "Use $python-tdd but without frontend-design";
    let names = extract_explicit_skill_names(query, None);
    let mut options = opts();
    options.explicit_names = names;
    let result = select_skill(&cat, query, &options);
    assert_eq!(result.status, "selected");
    assert_eq!(result.selected.as_ref().unwrap().skill.name, "python-tdd");
    assert_eq!(result.reason, "explicit_skill");
}

#[test]
fn short_infix_does_not_trigger_description_phrase() {
    let (cat, _tmp) = catalog(&[("guide", "Build a landing page")]);
    let result = select_skill(&cat, "ui", &opts());
    assert!(result.selected.is_none());
    assert_eq!(result.status, "no_match");
}

#[test]
fn zero_overlap_returns_no_selection() {
    let (cat, _tmp) = catalog(&[("python-tdd", "Test Python changes")]);
    let result = select_skill(&cat, "Book a table for dinner tonight", &opts());
    assert_eq!(result.status, "no_match");
    assert!(result.selected.is_none());
}

#[test]
fn unicode_thai_description_can_match_without_claiming_stemming() {
    let (cat, _tmp) = catalog(&[
        ("thai-docs", "สร้างและตรวจเอกสารภาษาไทย"),
        ("python-tdd", "Test Python changes"),
    ]);
    let result = select_skill(&cat, "ช่วยสร้างและตรวจเอกสารภาษาไทย", &opts());
    assert_eq!(result.status, "selected");
    assert_eq!(result.selected.as_ref().unwrap().skill.name, "thai-docs");
}

#[test]
/// Verify exact_name_in_query breaks clamped 1.0 ties against token-only matches.
fn exact_name_in_query_breaks_clamped_tie() {
    let (cat, _tmp) = catalog(&[
        ("agent-guide", "audit skills agent doctor guide"),
        ("skill-proof", "Deterministic skill router and doctor"),
    ]);
    let result = select_skill(&cat, "audit ~/.agents/skills with skill-proof doctor", &opts());
    assert_eq!(result.status, "selected", "got {:?}", result.candidates.iter().map(|c| (&c.skill.name, c.score, &c.reasons)).collect::<Vec<_>>());
    assert_eq!(result.selected.as_ref().unwrap().skill.name, "skill-proof");
}

#[test]
fn configured_synonyms_bridge_natural_language_queries_without_hardcoded_defaults() {
    assert!(skill_proof_core::ranking::default_synonyms().is_empty());

    let (cat, _tmp) = catalog(&[
        ("visual-craft", "UI/UX design intelligence"),
        ("code-craft", "GitHub PR lifecycle"),
    ]);
    let mut syns = HashMap::new();
    syns.insert("visual-craft".to_string(), vec!["dashboard".to_string()]);
    syns.insert("code-craft".to_string(), vec!["pull request".to_string()]);
    let mut o = opts();
    o.synonyms = Some(syns);

    let res = select_skill(&cat, "ช่วยทำ dashboard สวยๆ", &o);
    assert_eq!(res.status, "selected");
    assert_eq!(res.selected.as_ref().unwrap().skill.name, "visual-craft");

    let res_pr = select_skill(&cat, "please review my pull request", &o);
    assert_eq!(res_pr.status, "selected");
    assert_eq!(res_pr.selected.as_ref().unwrap().skill.name, "code-craft");
}

#[test]
fn negation_vetoes_skill_via_alias() {
    let (cat, _tmp) = catalog(&[
        ("test-driven-development", "TDD tests before code"),
        ("python-debugpy", "Debug Python code and bugs"),
    ]);
    let res = select_skill(
        &cat,
        "ช่วยดูโค้ด Python ให้หน่อย ไม่เอา TDD ขอแค่หาจุดบั๊ก",
        &opts(),
    );
    if let Some(selected) = &res.selected {
        assert_ne!(selected.skill.name, "test-driven-development");
        assert_eq!(selected.skill.name, "python-debugpy");
    }
}

#[test]
fn select_skill_and_negation_handle_empty_query_safely() {
    let (cat, _tmp) = catalog(&[("sample-skill", "Sample description")]);
    let res_empty = select_skill(&cat, "", &opts());
    assert_eq!(res_empty.status, "no_match");
    assert!(!query_might_contain_negation(""));
    assert!(!skill_is_negated("sample-skill", "", &[], None));
}

#[test]
fn duplicate_names_and_spaceless_ngrams_helpers() {
    let dupes = catalog_duplicate_names(&[]);
    assert!(dupes.is_empty());
    let ngrams = skill_spaceless_ngrams(
        "ทดสอบการใช้งาน",
        &["แท็ก".to_string()],
        &["ชื่ออื่น".to_string()],
    );
    assert!(!ngrams.is_empty());
}

#[test]
fn spaceless_and_identifier_helpers() {
    assert!(contains_spaceless_script("ทดสอบระบบ"));
    assert!(!contains_spaceless_script("pure english query"));
    assert!(!contains_spaceless_script(""));

    let q = "please use python-tdd for testing";
    let norm_q = normalize_identifier(q);
    assert!(identifier_in_query("python-tdd", q, Some(&norm_q)));
    assert!(!identifier_in_query(
        "systematic-debugging",
        q,
        Some(&norm_q)
    ));

    let neg_q = "อย่าใช้ python-tdd นะ";
    let norm_neg = normalize_identifier(neg_q);
    assert!(skill_is_negated("python-tdd", neg_q, &[], Some(&norm_neg)));
    assert!(!skill_is_negated(
        "systematic-debugging",
        neg_q,
        &[],
        Some(&norm_neg)
    ));
}

#[test]
fn lexical_negation_without_vector_index() {
    let (cat, _tmp) = catalog(&[("skill-a", "database ops")]);
    let res = select_skill(&cat, "do not use skill-a", &opts());
    assert_eq!(res.status, "no_match");
    assert!(res.selected.is_none());
}

// ---------------------------------------------------------------------------
// test_global_hardening.py tokenization
// ---------------------------------------------------------------------------

#[test]
fn hindi_devanagari_tokenization_preserves_matras() {
    let toks = tokens("कोड की समीक्षा करें और बग ठीक करें");
    assert!(toks.contains(&"कोड".to_string()));
    assert!(toks.contains(&"समीक्षा".to_string()));
    assert!(toks.contains(&"बग".to_string()));
    assert!(toks.contains(&"ठीक".to_string()));
    assert!(!toks.contains(&"की".to_string()));
    assert!(!toks.contains(&"और".to_string()));
}

#[test]
fn chinese_stopword_filtering() {
    let toks = tokens("请帮我 进行 代码审查 和 单元测试");
    assert!(toks.contains(&"代码审查".to_string()));
    assert!(toks.contains(&"单元测试".to_string()));
    assert!(!toks.contains(&"请".to_string()));
    assert!(!toks.contains(&"帮".to_string()));
    assert!(!toks.contains(&"和".to_string()));
}

#[test]
fn korean_routing() {
    let tmp = TempDir::new("korean");
    write_raw(
        &tmp.path,
        "code-review",
        "---\nname: code-review\ndescription: Code review and inspection\naliases: [코드리뷰, 코드검토]\n---\n\nInstruction body text.\n",
    );
    let cat = scan_root(&tmp.path);
    let selection = select_skill(&cat, "코드리뷰 부탁드립니다", &opts());
    assert_eq!(selection.status, "selected");
    assert_eq!(
        selection.selected.as_ref().unwrap().skill.name,
        "code-review"
    );
}

// ---------------------------------------------------------------------------
// test_plugin.py
// ---------------------------------------------------------------------------

#[test]
fn thai_concept_bridge_matches_english_only_skills_without_synonyms() {
    let tmp = TempDir::new("concept");
    write_raw(
        &tmp.path,
        "ig-caption",
        "---\nname: ig-caption\ndescription: Write Instagram caption and hashtags.\n---\n\n# IG Caption\nWrite a concise caption.\n",
    );
    let cat = scan_root(&tmp.path);
    let mut options = opts();
    options.synonyms = Some(HashMap::new());
    let sel = select_skill(&cat, "ช่วยเขียนแคปชันไอจีให้หน่อย", &options);
    assert_eq!(sel.status, "selected");
    assert_eq!(sel.selected.as_ref().unwrap().skill.name, "ig-caption");
}

#[test]
fn user_synonyms_load_from_json() {
    let tmp = TempDir::new("synonyms");
    let syn_path = tmp.path.join("skill-synonyms.json");
    fs::write(&syn_path, "{\"war-room\": [\"รุมคิด\", \"ถล่มแผน\"]}").unwrap();
    let loaded = load_user_synonyms(Some(&syn_path));
    assert_eq!(
        loaded.get("war-room").unwrap(),
        &vec!["รุมคิด".to_string(), "ถล่มแผน".to_string()]
    );
}

// ---------------------------------------------------------------------------
// test_hub_routing_and_eval.py
// ---------------------------------------------------------------------------

const HUB_SKILL: &str = "---\nname: ig-growth\ndescription: Instagram growth and content hub for reels, carousels, captions, and viral research.\nmetadata:\n  consolidated_from:\n    - ig-caption\n    - ig-viral\n    - legacy-ig-alias\n---\n\n# IG Growth Hub\n\n| Task | Read First |\n| :--- | :--- |\n| Captions | `references/ig-caption/SKILL.md` |\n| Viral research | `references/ig-viral/SKILL.md` |\n";

const SUB_CAPTION: &str = "---\nname: ig-caption\ndescription: Write IG captions.\n---\n# IG Caption\n";
const SUB_VIRAL: &str = "---\nname: ig-viral\ndescription: Find viral reels.\n---\n# IG Viral\n";

#[test]
fn hub_consolidated_from_and_sub_skills_route_to_hub_with_recommended_ref() {
    let tmp = TempDir::new("hub");
    write_raw(&tmp.path, "ig-growth", HUB_SKILL);
    write_raw(&tmp.path, "ig-growth/references/ig-caption", SUB_CAPTION);
    write_raw(&tmp.path, "ig-growth/references/ig-viral", SUB_VIRAL);
    let cat = scan_root(&tmp.path);

    // Explicit consolidated alias resolves to hub + deep reference
    let query1 = "use $ig-caption";
    let names1 = extract_explicit_skill_names(query1, None);
    let mut options1 = opts();
    options1.explicit_names = names1;
    let sel1 = select_skill(&cat, query1, &options1);
    assert_eq!(sel1.status, "selected");
    assert_eq!(sel1.reason, "explicit_skill_alias");
    let selected1 = sel1.selected.as_ref().unwrap();
    assert_eq!(selected1.skill.name, "ig-growth");
    assert_eq!(
        selected1.recommended_reference.as_deref(),
        Some("references/ig-caption/SKILL.md")
    );

    // Explicit consolidated_from alias without subfolder still resolves to hub
    let query2 = "use $legacy-ig-alias";
    let names2 = extract_explicit_skill_names(query2, None);
    let mut options2 = opts();
    options2.explicit_names = names2;
    let sel2 = select_skill(&cat, query2, &options2);
    assert_eq!(sel2.status, "selected");
    let selected2 = sel2.selected.as_ref().unwrap();
    assert_eq!(selected2.skill.name, "ig-growth");
    assert!(selected2.recommended_reference.is_none());

    // Natural language mentioning sub-skill slug routes to hub + exact deep reference
    let sel3 = select_skill(&cat, "find viral reels with ig-viral", &opts());
    assert_eq!(sel3.status, "selected");
    let selected3 = sel3.selected.as_ref().unwrap();
    assert_eq!(selected3.skill.name, "ig-growth");
    assert_eq!(
        selected3.recommended_reference.as_deref(),
        Some("references/ig-viral/SKILL.md")
    );
}

// ---------------------------------------------------------------------------
// Helper / option coverage
// ---------------------------------------------------------------------------

#[test]
fn python_round_matches_oracle() {
    assert_eq!(py_round(0.1234565, 6), 0.123456);
    assert_eq!(py_round(2.675, 2), 2.67);
    assert_eq!(py_round(0.0000005, 6), 0.0);
    assert_eq!(py_round(1.0000005, 6), 1.000001);
    assert_eq!(py_round(-0.1234565, 6), -0.123456);
    assert_eq!(py_round(1.0 / 3.0, 4), 0.3333);
    assert_eq!(py_round(2.0 / 3.0, 4), 0.6667);
}

#[test]
fn normalize_morph_bases() {
    assert_eq!(normalize_morph("crashing"), "crash");
    assert_eq!(normalize_morph("categories"), "category");
    assert_eq!(normalize_morph("failed"), "fail");
    assert_eq!(normalize_morph("crashes"), "crash");
    assert_eq!(normalize_morph("tables"), "table");
    assert_eq!(normalize_morph("keeps"), "keep");
    assert_eq!(normalize_morph("speed"), "speed");
    assert_eq!(normalize_morph("boxes"), "boxes");
    assert_eq!(normalize_morph("running"), "runn");
    assert_eq!(normalize_morph("test"), "test");
    assert_eq!(normalize_morph("тест"), "тест");
}

#[test]
fn overlap_report_finds_near_duplicates() {
    let (cat, _tmp) = catalog(&[
        ("alpha-skill", "Write tests before code"),
        ("beta-skill", "Write tests before code"),
        ("gamma", "Completely different workflow"),
    ]);
    let report = overlap_report(&cat, 0.4, 20);
    assert_eq!(report.skills, 3);
    assert_eq!(report.pairs_checked, 3);
    assert_eq!(report.total_found, 1);
    assert!(!report.truncated);
    assert_eq!(report.pairs.len(), 1);
    let pair = &report.pairs[0];
    assert_eq!(pair.a, "alpha-skill");
    assert_eq!(pair.b, "beta-skill");
    assert_eq!(pair.similarity, 0.75);
    assert_eq!(pair.dice, 0.8571);
    assert_eq!(pair.shared_count, 6);
    assert_eq!(
        pair.recommendation,
        "identical description: pick one name, point aliases at it, delete the other"
    );
    // limit truncation
    let limited = overlap_report(&cat, 0.4, 1);
    assert_eq!(limited.pairs.len(), 1);
    assert!(!limited.truncated);
    let zero = overlap_report(&cat, 0.99, 20);
    assert_eq!(zero.total_found, 0);
}

#[test]
fn fleet_agent_suggestion_profile_and_manifest() {
    let tmp = TempDir::new("fleet");
    write_skill(&tmp.path, "s", "demo-skill", "Demo workflow");
    let mut roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    roots.insert("profile-research".to_string(), tmp.path.clone());
    let empty: BTreeSet<String> = BTreeSet::new();
    let cat = scan_catalog_with(&roots, DEFAULT_MAX_SKILL_BYTES, Some(&empty));
    let skill = &cat.skills[0];
    assert_eq!(
        suggest_fleet_agent("anything", Some(skill), None, None),
        "research"
    );

    let manifest = vec![
        ("alpha".to_string(), vec!["github".to_string()]),
        ("beta".to_string(), vec!["pull".to_string()]),
    ];
    assert_eq!(
        suggest_fleet_agent("open github pr", None, Some(&manifest), None),
        "alpha"
    );
    assert_eq!(
        suggest_fleet_agent("unrelated words", None, Some(&manifest), Some("fallback")),
        "fallback"
    );
}

#[test]
fn preferred_bonus_and_companion_bonus_apply() {
    let (cat, _tmp) = catalog(&[
        ("python-tdd", "Write tests before Python implementation"),
        ("frontend-design", "Design a polished landing page and frontend"),
    ]);
    let mut preferred = opts();
    preferred.preferred = Some("python-tdd".to_string());
    preferred.preferred_bonus = 0.05;
    let res = select_skill(&cat, "Please use python-tdd for this change", &preferred);
    assert_eq!(res.status, "selected");
    let selected = res.selected.as_ref().unwrap();
    assert_eq!(selected.skill.name, "python-tdd");
    assert!(selected.reasons.iter().any(|r| r == "dialogue_focus"));

    let mut companion = opts();
    let mut bonus: HashMap<String, f64> = HashMap::new();
    bonus.insert("python-tdd".to_string(), 0.04);
    companion.companion_bonus = Some(bonus);
    let res2 = select_skill(&cat, "Please use python-tdd for this change", &companion);
    assert_eq!(res2.status, "selected");
    let selected2 = res2.selected.as_ref().unwrap();
    assert_eq!(selected2.skill.name, "python-tdd");
    assert!(selected2.reasons.iter().any(|r| r == "companion_handoff"));
}

#[test]
fn disable_model_invocation_blocks_lexical_but_allows_explicit() {
    let tmp = TempDir::new("manual-only");
    write_raw(
        &tmp.path,
        "deploy-prod",
        "---\nname: deploy-prod\ndescription: Use when deploying production releases\ndisable-model-invocation: true\n---\nBody.\n",
    );
    let mut roots = BTreeMap::new();
    roots.insert("root".to_string(), tmp.path.clone());
    let cat = skill_proof_core::catalog::scan_catalog(&roots);
    assert!(cat.skills[0].disable_model_invocation);

    // Autonomous lexical query must NOT auto-select a user-invoked-only skill.
    let auto = select_skill(&cat, "deploying production releases now", &opts());
    assert_eq!(auto.status, "no_match");
    assert!(auto.selected.is_none());

    // Explicit user invocation by name MUST still work.
    let mut explicit_opts = opts();
    explicit_opts.explicit_names = vec!["deploy-prod".to_string()];
    let manual = select_skill(&cat, "use $deploy-prod", &explicit_opts);
    assert_eq!(manual.status, "selected");
    assert_eq!(manual.selected.as_ref().unwrap().skill.name, "deploy-prod");
}
