//! Port of the catalog-related assertions in the Python oracle tests:
//! `tests/test_core.py` (CatalogTests), `tests/test_trss_regressions.py`,
//! `tests/test_dynamic_tool_gating.py`, `tests/test_vault_integrity_and_doctor.py`,
//! `tests/test_prerequisite_dag.py`, `tests/test_portability.py` (root detection).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use skill_proof_core::catalog::{
    bundle_sha256, catalog_by_alias, check_prerequisites, contains_spaceless_script,
    default_hermes_home_for, detect_agent_roots, extract_explicit_skill_names, find_stub_markers,
    has_sea_spaceless, identifier_in_query, is_sea_spaceless_character, is_spaceless_character,
    load_disabled_skills, normalize_identifier, normalize_identifiers, parse_skill, phrase_present,
    prioritize_diagnostics, read_hermes_plugin_setting, scan_catalog, scan_catalog_with,
    sha256_hex, spaceless_only, suggest_roots, DEFAULT_MAX_SKILL_BYTES,
};
use skill_proof_core::models::{Diagnostic, SkillInvariants, SkillRecord};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> TempDir {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let unique = format!(
            "catalog-{}-{}-{}-{}",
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

fn write_raw_skill(root: &Path, relative_dir: &str, content: &[u8]) -> PathBuf {
    let skill_dir = root.join(relative_dir);
    fs::create_dir_all(&skill_dir).expect("mkdir skill dir");
    let path = skill_dir.join("SKILL.md");
    fs::write(&path, content).expect("write skill");
    path
}

fn roots_map(entries: &[(&str, &Path)]) -> BTreeMap<String, PathBuf> {
    let mut roots = BTreeMap::new();
    for (root_id, path) in entries {
        roots.insert((*root_id).to_string(), path.to_path_buf());
    }
    roots
}

fn empty_disabled() -> BTreeSet<String> {
    BTreeSet::new()
}

fn scan_no_disabled(roots: &BTreeMap<String, PathBuf>) -> skill_proof_core::models::Catalog {
    let empty = empty_disabled();
    scan_catalog_with(roots, DEFAULT_MAX_SKILL_BYTES, Some(&empty))
}

// ---------------------------------------------------------------------------
// Catalog scanning (test_core.py CatalogTests)
// ---------------------------------------------------------------------------

#[test]
fn discovers_nested_skill_md_with_stable_relative_provenance() {
    let tmp = TempDir::new("nested");
    let root = &tmp.path;
    write_skill(root, "software/python-tdd", "python-tdd", "Test Python changes with TDD");
    fs::write(root.join("notes.md"), "not a skill").unwrap();

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);

    let names: Vec<&str> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["python-tdd"]);
    let skill = &catalog.skills[0];
    assert_eq!(skill.root_id, "local");
    assert_eq!(skill.relative_path, "software/python-tdd/SKILL.md");
    assert!(!skill.skill_id.contains(&root.to_string_lossy().into_owned()));
    let expected_id = format!(
        "skl-{}",
        &sha256_hex(b"local:software/python-tdd/SKILL.md:python-tdd")[..20]
    );
    assert_eq!(skill.skill_id, expected_id);
    assert_eq!(
        skill.source_sha256,
        sha256_hex(&fs::read(root.join("software/python-tdd/SKILL.md")).unwrap())
    );
    assert_eq!(skill.tags, vec!["testing", "workflow"]);
}

#[test]
fn skill_directory_is_a_discovery_boundary() {
    let tmp = TempDir::new("boundary");
    let root = &tmp.path;
    write_skill(root, "outer", "outer", "Outer workflow");
    write_raw_skill(
        root,
        "outer/references/fake",
        &skill_bytes("nested", "Must not be indexed", "body"),
    );

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    let names: Vec<&str> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["outer"]);
}

#[test]
fn malformed_skill_is_excluded_without_breaking_valid_sibling() {
    let tmp = TempDir::new("malformed");
    let root = &tmp.path;
    write_skill(root, "valid", "valid-skill", "Valid workflow");
    write_raw_skill(
        root,
        "bad",
        b"---\nname: bad\ndescription: missing closing delimiter\n",
    );

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    let names: Vec<&str> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["valid-skill"]);
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "invalid_frontmatter"));
}

#[test]
fn spaced_skill_name_is_valid() {
    let tmp = TempDir::new("spaced");
    let root = &tmp.path;
    write_skill(
        root,
        "sf",
        "Skill Factory",
        "A meta-skill that watches workflows",
    );

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].name, "Skill Factory");
    assert_eq!(catalog.skills[0].normalized_name, "skill factory");
}

#[test]
fn invalid_utf8_is_excluded() {
    let tmp = TempDir::new("utf8");
    let root = &tmp.path;
    write_raw_skill(
        root,
        "bad-utf8",
        b"---\nname: bad\ndescription: bad\n---\n\xff",
    );

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    assert!(catalog.skills.is_empty());
    assert!(catalog.diagnostics.iter().any(|d| d.code == "invalid_utf8"));
}

#[test]
fn duplicate_canonical_names_remain_ambiguous() {
    let tmp = TempDir::new("dupes");
    let root = &tmp.path;
    write_skill(root, "one", "Python-TDD", "First");
    write_skill(root, "two", "python-tdd", "Second");

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    assert_eq!(catalog.skills.len(), 2);
    assert_eq!(catalog.by_name("python-tdd", normalize_identifier).len(), 2);
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "duplicate_name"));
}

#[test]
fn catalog_order_and_hash_do_not_depend_on_creation_order() {
    let tmp = TempDir::new("order");
    let root = &tmp.path;
    write_skill(root, "z-last", "z-last", "Z workflow");
    write_skill(root, "a-first", "a-first", "A workflow");
    let first = scan_no_disabled(&roots_map(&[("local", root)]));

    let tmp2 = TempDir::new("order2");
    let root2 = &tmp2.path;
    write_skill(root2, "a-first", "a-first", "A workflow");
    write_skill(root2, "z-last", "z-last", "Z workflow");
    let second = scan_no_disabled(&roots_map(&[("local", root2)]));

    let names: Vec<&str> = first.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["a-first", "z-last"]);
    assert_eq!(first.catalog_hash, second.catalog_hash);
}

fn try_symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn try_symlink_dir(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

#[test]
fn symlinked_skill_file_is_rejected() {
    let tmp = TempDir::new("symfile");
    let root = &tmp.path;
    let target = write_skill(root, "target", "safe-target", "Safe target");
    let link_dir = root.join("linked");
    fs::create_dir_all(&link_dir).unwrap();
    let link = link_dir.join("SKILL.md");
    if !try_symlink_file(&target, &link) {
        return; // symlinks unavailable on this host
    }

    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    let names: Vec<&str> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["safe-target"]);
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "unsafe_symlink"));
}

#[test]
fn symlinked_root_is_rejected() {
    let tmp = TempDir::new("symroot");
    let root = &tmp.path;
    let real_root = root.join("real");
    fs::create_dir_all(real_root.join("skill")).unwrap();
    fs::write(
        real_root.join("skill").join("SKILL.md"),
        skill_bytes("real", "Real skill", "body"),
    )
    .unwrap();
    let linked_root = root.join("root-link");
    if !try_symlink_dir(&real_root, &linked_root) {
        return;
    }

    let roots = roots_map(&[("linked", &linked_root)]);
    let catalog = scan_catalog(&roots);
    assert!(catalog.skills.is_empty());
    assert!(catalog.diagnostics.iter().any(|d| d.code == "unsafe_root"));
}

#[test]
fn disabled_skills_excluded_from_scan() {
    let tmp = TempDir::new("disabled");
    let root = &tmp.path;
    write_skill(root, "active", "active-skill", "Active workflow");
    write_skill(root, "disabled", "disabled-skill", "Disabled workflow");
    let roots = roots_map(&[("local", root)]);

    let all = scan_no_disabled(&roots);
    assert_eq!(all.skills.len(), 2);

    let mut disabled = BTreeSet::new();
    disabled.insert("disabled-skill".to_string());
    let filtered = scan_catalog_with(&roots, DEFAULT_MAX_SKILL_BYTES, Some(&disabled));
    let names: Vec<&str> = filtered.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["active-skill"]);
}

#[test]
fn skill_too_large_is_reported() {
    let tmp = TempDir::new("large");
    let root = &tmp.path;
    write_skill(root, "big", "big-skill", "Big workflow");
    let roots = roots_map(&[("local", root)]);
    let empty = empty_disabled();
    let catalog = scan_catalog_with(&roots, 10, Some(&empty));
    assert!(catalog.skills.is_empty());
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "skill_too_large"));
}

#[test]
fn missing_and_invalid_roots_are_reported() {
    let tmp = TempDir::new("roots");
    let root = &tmp.path;
    let missing = root.join("does-not-exist");
    let file_root = root.join("not-a-dir.txt");
    fs::write(&file_root, "file").unwrap();
    let roots = roots_map(&[("missing", &missing), ("invalid", &file_root)]);
    let catalog = scan_no_disabled(&roots);
    assert!(catalog.skills.is_empty());
    assert!(catalog.diagnostics.iter().any(|d| d.code == "missing_root"
        && d.root_id == "missing"));
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "invalid_root" && d.root_id == "invalid"));
}

#[test]
fn cross_root_precedence_first_root_wins_and_reports_shadowed() {
    let tmp = TempDir::new("precedence");
    let root_a = tmp.path.join("a");
    let root_b = tmp.path.join("b");
    write_skill(&root_a, "dup", "dup-skill", "Winner workflow");
    write_skill(&root_b, "dup", "dup-skill", "Loser workflow");
    let roots = roots_map(&[("a", &root_a), ("b", &root_b)]);
    let catalog = scan_no_disabled(&roots);

    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].root_id, "a");
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "shadowed_by_root" && d.root_id == "b" && d.detail == "dup-skill"));
}

#[test]
fn cross_root_identical_twins_collapse_as_alias_skipped() {
    let tmp = TempDir::new("alias");
    let root_a = tmp.path.join("a");
    let root_b = tmp.path.join("b");
    write_skill(&root_a, "dup", "dup-skill", "Same workflow");
    write_skill(&root_b, "dup", "dup-skill", "Same workflow");
    let roots = roots_map(&[("a", &root_a), ("b", &root_b)]);
    let catalog = scan_no_disabled(&roots);

    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].root_id, "a");
    assert!(catalog
        .diagnostics
        .iter()
        .any(|d| d.code == "alias_skipped" && d.root_id == "b"));
}

// ---------------------------------------------------------------------------
// Explicit skill names (test_core.py + test_trss_regressions.py)
// ---------------------------------------------------------------------------

#[test]
fn explicit_name_parser_supports_dollar_english_and_thai_forms() {
    assert_eq!(
        extract_explicit_skill_names("Use $python-tdd now", None),
        vec!["python-tdd"]
    );
    assert_eq!(
        extract_explicit_skill_names("use skill frontend-design", None),
        vec!["frontend-design"]
    );
    assert_eq!(
        extract_explicit_skill_names("ใช้สกิล python-tdd", None),
        vec!["python-tdd"]
    );
}

#[test]
fn explicit_name_parser_plugin_and_conjunctions() {
    assert!(extract_explicit_skill_names("ใช้ skill proof plugin ดูหน่อย", None).is_empty());
    for query in ["ใช้สกิล pdf กับ xlsx", "use skill pdf and xlsx"] {
        assert_eq!(
            extract_explicit_skill_names(query, None),
            vec!["pdf", "xlsx"],
            "{query}"
        );
    }
    let known = vec!["pdf".to_string(), "xlsx".to_string()];
    assert_eq!(
        extract_explicit_skill_names("use skill pdf and summarize it", Some(&known)),
        vec!["pdf"]
    );
    assert_eq!(
        extract_explicit_skill_names("use skills pdf and xlsx", Some(&known)),
        vec!["pdf", "xlsx"]
    );
    assert_eq!(
        extract_explicit_skill_names("$missing", Some(&known)),
        vec!["missing"]
    );
    for query in ["use skill pdf and skill xlsx", "ใช้สกิล pdf และสกิล xlsx"] {
        assert_eq!(
            extract_explicit_skill_names(query, Some(&known)),
            vec!["pdf", "xlsx"],
            "{query}"
        );
    }
    // test_core.py SelectionTests
    let known2 = vec!["python-tdd".to_string(), "frontend-design".to_string()];
    assert_eq!(
        extract_explicit_skill_names("Don't use $python-tdd here", Some(&known2)),
        vec!["python-tdd"]
    );
    assert_eq!(
        extract_explicit_skill_names("Use $python-tdd but without frontend-design", None),
        vec!["python-tdd"]
    );
}

// ---------------------------------------------------------------------------
// Frontmatter parsing (test_dynamic_tool_gating.py + direct edge cases)
// ---------------------------------------------------------------------------

fn parse_text(text: &str) -> Result<SkillRecord, skill_proof_core::catalog::FrontmatterError> {
    parse_skill(
        text.as_bytes(),
        "test",
        "test/SKILL.md",
        Path::new("."),
        Path::new("test/SKILL.md"),
    )
}

#[test]
fn parse_mode_readonly_forbids_write_tools() {
    let raw = b"---\nname: test-readonly\ndescription: Test read only skill\nmode: readonly\n---\nInstructions for reading only.\n";
    let record = parse_skill(
        raw,
        "test",
        "test/SKILL.md",
        Path::new("."),
        Path::new("test/SKILL.md"),
    )
    .unwrap();
    for tool in ["write_file", "patch", "skill_manage"] {
        assert!(
            record.invariants.forbidden_tools.contains(&tool.to_string()),
            "missing {tool}"
        );
    }
}

#[test]
fn capability_gating_expands_cross_agent_tools() {
    let raw = b"---\nname: test-capability\ndescription: Test capability based gating\nforbidden_capabilities:\n  - fs:write\n  - shell:exec\n---\nInstructions.\n";
    let record = parse_skill(
        raw,
        "test",
        "test/SKILL.md",
        Path::new("."),
        Path::new("test/SKILL.md"),
    )
    .unwrap();
    for tool in ["write_file", "patch", "terminal", "edit", "bash"] {
        assert!(
            record.invariants.forbidden_tools.contains(&tool.to_string()),
            "missing {tool}"
        );
    }
}

#[test]
fn frontmatter_errors_match_python_details() {
    let cases: &[(&str, &str)] = &[
        ("no frontmatter", "frontmatter must start at byte zero"),
        (
            "---\nname: bad\ndescription: missing closing delimiter\n",
            "missing closing frontmatter delimiter",
        ),
        ("---\nname: empty\ndescription: empty body\n---\n", "instruction body is empty"),
        (
            "---\nname: dup\nname: dup2\ndescription: x\n---\nBody\n",
            "duplicate name",
        ),
        (
            "---\nname: bad name!\ndescription: x\n---\nBody\n",
            "name contains unsupported characters",
        ),
        (
            "---\nname: \"unterminated\ndescription: x\n---\nBody\n",
            "invalid quoted name",
        ),
        (
            "---\nname: [list]\ndescription: x\n---\nBody\n",
            "unsupported name scalar",
        ),
        ("---\ndescription: x\n---\nBody\n", "name and description are required"),
    ];
    for (text, expected_detail) in cases {
        let err = parse_text(text).expect_err(text);
        assert_eq!(err.code, "invalid_frontmatter", "{text}");
        assert_eq!(err.detail, *expected_detail, "{text}");
    }
    let err = parse_skill(
        b"---\nname: bad\ndescription: bad\n---\n\xff",
        "test",
        "test/SKILL.md",
        Path::new("."),
        Path::new("test/SKILL.md"),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_utf8");
    assert_eq!(err.detail, "SKILL.md is not valid UTF-8");
}

#[test]
fn frontmatter_parses_lists_block_scalars_and_aliases() {
    let text = "---\nname: \"Demo Skill\"\ndescription: >\n  First line\n  second line\n\ntags:\n  - ui\n  - 'web''app'\naliases: [alias-one, \"alias-two\"]\nconsolidated_from: [old-name]\nrelated_skills: [sibling]\n---\nBody text.\n";
    let record = parse_text(text).unwrap();
    assert_eq!(record.name, "Demo Skill");
    assert_eq!(record.description, "First line second line");
    assert_eq!(record.tags, vec!["ui", "web'app"]);
    assert_eq!(record.aliases, vec!["alias-one", "alias-two", "old-name"]);
    assert_eq!(record.related_skills, vec!["sibling"]);
    assert_eq!(record.normalized_name, "demo skill");
}

#[test]
fn invariants_block_parses_and_normalizes() {
    let text = "---\nname: inv-skill\ndescription: invariants\ninvariants:\n  required_tools: [Terminal, fs:read]\n  forbidden_tools: [write_file]\n  ordered_tools: [read_file, edit]\n  required_binaries: [git]\n---\nBody.\n";
    let record = parse_text(text).unwrap();
    assert_eq!(
        record.invariants.required_tools,
        vec!["terminal", "read_file", "view", "readfile", "search_files"]
    );
    assert_eq!(record.invariants.forbidden_tools, vec!["write_file"]);
    assert_eq!(record.invariants.ordered_tools, vec!["read_file", "edit"]);
    assert_eq!(record.invariants.required_binaries, vec!["git"]);
}

#[test]
fn proof_contract_block_is_dedented_and_parsed() {
    let text = "---\nname: contract-skill\ndescription: contract\nproof_contract:\n  schema_version: skill-proof.contract.v1\n  requirements:\n    - id: R1\n      verifier: file_exists\n      path: README.md\n---\nBody.\n";
    let record = parse_text(text).unwrap();
    assert!(record.proof_contract_error.is_none());
    let contract = record.proof_contract.expect("contract");
    assert_eq!(contract.requirements.len(), 1);
    assert_eq!(contract.requirements[0].id, "R1");
}

#[test]
fn broken_proof_contract_records_error_and_diagnostic() {
    let tmp = TempDir::new("broken-contract");
    let root = &tmp.path;
    write_raw_skill(
        root,
        "broken-skill",
        b"---\nname: broken-skill\ndescription: Use when broken\nproof_contract: \"{not json\"\n---\nBody.\n",
    );
    let roots = roots_map(&[("local", root)]);
    let catalog = scan_catalog(&roots);
    assert_eq!(catalog.skills.len(), 1);
    assert!(catalog.skills[0].proof_contract.is_none());
    assert!(catalog.skills[0].proof_contract_error.is_some());
    let diag = catalog
        .diagnostics
        .iter()
        .find(|d| d.code == "contract_parse_failed")
        .expect("contract_parse_failed diagnostic");
    assert!(diag.detail.contains("broken-skill"));
}

#[test]
fn references_sub_skills_are_discovered_sorted_and_merged_into_aliases() {
    let tmp = TempDir::new("subskills");
    let root = &tmp.path;
    write_skill(root, "hub", "hub-skill", "Hub workflow");
    for slug in ["zeta-ref", "alpha-ref", "hub-skill"] {
        let dir = root.join("hub").join("references").join(slug);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), skill_bytes(slug, "ref", "body")).unwrap();
    }
    let roots = roots_map(&[("local", root)]);
    let catalog = scan_no_disabled(&roots);
    let hub = catalog
        .skills
        .iter()
        .find(|s| s.name == "hub-skill")
        .unwrap();
    assert_eq!(
        hub.sub_skills,
        vec![
            ("alpha-ref".to_string(), "references/alpha-ref/SKILL.md".to_string()),
            ("zeta-ref".to_string(), "references/zeta-ref/SKILL.md".to_string()),
        ]
    );
    assert_eq!(hub.aliases, vec!["alpha-ref", "zeta-ref"]);
    let by_alias = catalog_by_alias(&catalog, "alpha-ref");
    assert_eq!(by_alias.len(), 1);
    assert_eq!(
        by_alias[0].1.as_deref(),
        Some("references/alpha-ref/SKILL.md")
    );
}

// ---------------------------------------------------------------------------
// Stub markers + diagnostics (test_vault_integrity_and_doctor.py)
// ---------------------------------------------------------------------------

#[test]
fn stub_markers_ignore_inline_backticks_and_detect_persisted_markers() {
    let clean = "Documentation mentions inline code example `[tt:prose ... #c1]` inside backticks.\n";
    assert!(find_stub_markers(clean).is_empty());
    assert!(find_stub_markers("just a normal line").is_empty());

    let hits = find_stub_markers("Body\n\n[tt:prose ~100w #c24O]\n");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].starts_with("[tt:prose"));
    assert!(hits[0].ends_with(']'));

    let hits = find_stub_markers("[tt:body L1-L20 (20L of 100L) #c1]\n[@#c1x2]\n[... 42 lines in CCR]\n");
    assert_eq!(hits.len(), 3);
    let hits = find_stub_markers("[tt:stashed 1234 chars #c9]\n[tt:folded L1-L5 (5L) #c2]\n");
    assert_eq!(hits.len(), 2);
}

#[test]
fn stub_corruption_and_shadowed_diagnostics_from_scan() {
    let tmp = TempDir::new("stubscan");
    let vault = tmp.path.join("vault");
    let client = tmp.path.join("hermes_skills");
    write_raw_skill(
        &vault,
        "tdd-workflow",
        b"---\nname: tdd-workflow\ndescription: Clean canonical TDD skill\n---\nDocumentation mentions inline code example `[tt:prose ... #c1]` inside backticks.\n",
    );
    write_raw_skill(
        &client,
        "software-development/tdd-workflow",
        b"---\nname: tdd-workflow\ndescription: Drifted skill\n---\n\n[tt:prose ~100w #c24O]\n",
    );
    let roots = roots_map(&[("a-vault", &vault), ("b-hermes", &client)]);
    let catalog = scan_no_disabled(&roots);
    let codes: BTreeSet<&str> = catalog.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert!(codes.contains("stub_corrupted"));
    assert!(codes.contains("shadowed_by_root"));

    let prioritized = prioritize_diagnostics(&catalog.diagnostics);
    assert!(
        prioritized[0].code == "stub_corrupted" || prioritized[0].code == "shadowed_by_root",
        "got {}",
        prioritized[0].code
    );
}

#[test]
fn prioritize_diagnostics_orders_critical_before_alias() {
    let diags = vec![
        Diagnostic::new("alias_skipped", "r", "p", "d"),
        Diagnostic::new("unknown_code", "r", "p", "d"),
        Diagnostic::new("invalid_frontmatter", "r", "p", "d"),
        Diagnostic::new("shadowed_by_root", "r", "p", "d"),
        Diagnostic::new("stub_corrupted", "r", "p", "d"),
    ];
    let prioritized = prioritize_diagnostics(&diags);
    let codes: Vec<&str> = prioritized
        .iter()
        .map(|d| d.code.as_str())
        .collect();
    assert_eq!(
        codes,
        vec![
            "stub_corrupted",
            "shadowed_by_root",
            "invalid_frontmatter",
            "unknown_code",
            "alias_skipped"
        ]
    );
}

// ---------------------------------------------------------------------------
// Helpers / predicates
// ---------------------------------------------------------------------------

#[test]
fn normalize_identifier_handles_nfkc_casefold_and_whitespace() {
    assert_eq!(normalize_identifier("  Python-TDD  "), "python-tdd");
    assert_eq!(normalize_identifier("ＡＢＣ"), "abc");
    assert_eq!(normalize_identifier("ﬁle"), "file");
    assert_eq!(normalize_identifier(""), "");
    let set = normalize_identifiers(["Python-TDD", "", "  ", "Frontend Design"]);
    assert_eq!(
        set,
        BTreeSet::from(["frontend design".to_string(), "python-tdd".to_string()])
    );
}

#[test]
fn spaceless_script_predicates_match_python() {
    assert!(contains_spaceless_script("ทดสอบระบบ"));
    assert!(!contains_spaceless_script("pure english query"));
    assert!(!contains_spaceless_script(""));
    assert!(has_sea_spaceless("ภาษาไทย"));
    assert!(!has_sea_spaceless("日本語"));
    assert!(!has_sea_spaceless("english"));
    assert_eq!(spaceless_only("abcทดสอบ123"), "ทดสอบ");
    assert_eq!(spaceless_only("plain ascii"), "");
    assert!(is_spaceless_character('あ'));
    assert!(is_spaceless_character('한'));
    assert!(!is_spaceless_character('a'));
    assert!(is_sea_spaceless_character('ก'));
    assert!(is_sea_spaceless_character('ກ'));
    assert!(!is_sea_spaceless_character('あ'));
}

#[test]
fn identifier_and_phrase_predicates_match_python() {
    let q = "please use python-tdd for testing";
    let norm_q = normalize_identifier(q);
    assert!(identifier_in_query("python-tdd", q, Some(&norm_q)));
    assert!(!identifier_in_query("systematic-debugging", q, Some(&norm_q)));
    assert!(!identifier_in_query("python", q, Some(&norm_q)));
    assert!(identifier_in_query("python-tdd", q, None));
    assert!(!identifier_in_query("frontend-design", "frontend-design-pro", None));
    assert!(identifier_in_query("frontend-design", "use frontend-design now", None));

    assert!(!phrase_present("ui", "build a landing page"));
    assert!(phrase_present("landing page", "build a landing page"));
    assert!(phrase_present("เอกสาร", "ช่วยสร้างและตรวจเอกสารภาษาไทย"));
    assert!(!phrase_present("", "anything"));
    assert!(!phrase_present("python", "pythonic"));
}

#[test]
fn check_prerequisites_success_and_missing() {
    let make_skill = |binaries: &[&str], tools: &[&str]| SkillRecord {
        skill_id: "skl-test".to_string(),
        name: "test-skill".to_string(),
        normalized_name: "test-skill".to_string(),
        description: "Test skill description.".to_string(),
        tags: vec!["test".to_string()],
        root_id: "root-1".to_string(),
        relative_path: "SKILL.md".to_string(),
        source_sha256: "abc".to_string(),
        source_bytes: 100,
        root_path: PathBuf::from("."),
        source_path: PathBuf::from("SKILL.md"),
        invariants: SkillInvariants {
            required_tools: tools.iter().map(|s| s.to_string()).collect(),
            forbidden_tools: vec![],
            ordered_tools: vec![],
            required_binaries: binaries.iter().map(|s| s.to_string()).collect(),
        },
        aliases: vec![],
        related_skills: vec![],
        sub_skills: vec![],
        proof_contract: None,
        proof_contract_error: None,
        disable_model_invocation: false,
    };

    // `cargo` is guaranteed to exist on a host running these tests.
    let skill = make_skill(&["cargo"], &["terminal"]);
    let tools = vec!["terminal".to_string(), "read_file".to_string()];
    let (ok, missing) = check_prerequisites(&skill, Some(&tools));
    assert!(ok, "{missing:?}");
    assert!(missing.is_empty());

    let skill = make_skill(&["nonexistent_cmd_xyz_404"], &["special_custom_tool"]);
    let tools = vec!["terminal".to_string()];
    let (ok, missing) = check_prerequisites(&skill, Some(&tools));
    assert!(!ok);
    assert!(missing.contains(&"binary:nonexistent_cmd_xyz_404".to_string()));
    assert!(missing.contains(&"tool:special_custom_tool".to_string()));

    // available_tools = None only checks binaries.
    let skill = make_skill(&["cargo"], &["special_custom_tool"]);
    let (ok, missing) = check_prerequisites(&skill, None);
    assert!(ok, "{missing:?}");
}

// ---------------------------------------------------------------------------
// Root detection / disabled skills / plugin setting
// ---------------------------------------------------------------------------

#[test]
fn detect_agent_roots_precedence_and_order() {
    let tmp = TempDir::new("detect");
    let home = tmp.path.join("home");
    let cwd = tmp.path.join("project");
    fs::create_dir_all(home.join(".claude").join("skills")).unwrap();
    fs::create_dir_all(home.join(".agents").join("skills")).unwrap();
    fs::create_dir_all(home.join(".gemini").join("antigravity-cli").join("skills")).unwrap();
    fs::create_dir_all(cwd.join(".agents").join("skills")).unwrap();
    fs::create_dir_all(home.join(".cursor").join("skills")).unwrap();

    let detected = detect_agent_roots(
        Some(&home),
        Some(&cwd),
        Some(Path::new("")),
        None,
    );
    let ids: Vec<&str> = detected.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["project-agents", "agents", "claude", "antigravity-cli", "cursor"]
    );
    let agents = detected
        .iter()
        .find(|(id, _)| id == "agents")
        .map(|(_, p)| p.clone())
        .unwrap();
    assert_eq!(agents, home.join(".agents").join("skills"));
    assert!(!ids.contains(&"gemini"));
    assert!(!ids.contains(&"opencode"));
}

#[test]
fn detect_agent_roots_extra_and_absent() {
    let tmp = TempDir::new("detect2");
    let home = tmp.path.join("home");
    fs::create_dir_all(home.join(".codex").join("skills")).unwrap();
    fs::create_dir_all(home.join(".gemini").join("config").join("skills")).unwrap();
    let detected = detect_agent_roots(Some(&home), None, Some(Path::new("")), None);
    let ids: Vec<&str> = detected.iter().map(|(id, _)| id.as_str()).collect();
    assert!(ids.contains(&"codex"));
    assert!(ids.contains(&"gemini-config"));

    let tmp2 = TempDir::new("detect3");
    let home2 = tmp2.path.join("home");
    for name in ["qwen", "trae", "void", "continue"] {
        fs::create_dir_all(home2.join(format!(".{name}")).join("skills")).unwrap();
    }
    let detected = detect_agent_roots(Some(&home2), None, Some(Path::new("")), None);
    for name in ["qwen", "trae", "void", "continue"] {
        assert!(
            detected.iter().any(|(id, _)| id == name),
            "missing {name}"
        );
    }

    let tmp3 = TempDir::new("detect4");
    let home3 = tmp3.path.join("home");
    fs::create_dir_all(&home3).unwrap();
    let detected = detect_agent_roots(Some(&home3), None, Some(Path::new("")), None);
    for name in ["qwen", "trae", "void", "continue"] {
        assert!(!detected.iter().any(|(id, _)| id == name));
        assert!(!home3.join(format!(".{name}")).exists());
    }
}

#[test]
fn suggest_roots_handles_none_and_empty() {
    assert!(suggest_roots(None, 3).is_empty());
    let empty: BTreeMap<String, PathBuf> = BTreeMap::new();
    assert!(suggest_roots(Some(&empty), 3).is_empty());
}

#[test]
fn load_disabled_skills_scans_config_lines() {
    let tmp = TempDir::new("disabled-config");
    let home = &tmp.path;
    fs::write(
        home.join("config.yaml"),
        "skills:\n  creation_nudge_interval: 15\n  disabled:\n    - alpha\n    - \"Beta\"\n    - hermes-agent\nplugins:\n  disabled:\n    - gamma\n",
    )
    .unwrap();
    let disabled = load_disabled_skills(Some(home));
    assert_eq!(
        disabled,
        BTreeSet::from(["alpha".to_string(), "beta".to_string()])
    );

    let tmp2 = TempDir::new("disabled-inline");
    let home2 = &tmp2.path;
    fs::write(
        home2.join("config.yaml"),
        "skills:\n  disabled: [one, \"two\"]\n",
    )
    .unwrap();
    assert_eq!(
        load_disabled_skills(Some(home2)),
        BTreeSet::from(["one".to_string(), "two".to_string()])
    );

    let tmp3 = TempDir::new("disabled-missing");
    assert!(load_disabled_skills(Some(&tmp3.path)).is_empty());
}

#[test]
fn read_hermes_plugin_setting_reads_scoped_scalar() {
    let tmp = TempDir::new("plugin-setting");
    let cfg = tmp.path.join("config.yaml");
    fs::write(
        &cfg,
        "plugins:\n  entries:\n    skill-proof:\n      settings:\n        mode: \"nudge\"  # inline comment\n        other: 1\n",
    )
    .unwrap();
    assert_eq!(
        read_hermes_plugin_setting(&cfg, "skill-proof", "mode"),
        Some("nudge".to_string())
    );
    assert_eq!(read_hermes_plugin_setting(&cfg, "skill-proof", "missing"), None);
    assert_eq!(
        read_hermes_plugin_setting(&tmp.path.join("absent.yaml"), "skill-proof", "mode"),
        None
    );
}

#[test]
fn default_hermes_home_respects_base_home_and_localappdata() {
    // Explicit base_home with env overrides removed via a guarded check.
    let base = PathBuf::from("C:/base-home");
    let with_env = std::env::var("HERMES_HOME").unwrap_or_default();
    if with_env.trim().is_empty() {
        let home = default_hermes_home_for(Some(&base));
        if cfg!(windows) && !std::env::var("LOCALAPPDATA").unwrap_or_default().trim().is_empty() {
            assert_eq!(home, PathBuf::from(std::env::var("LOCALAPPDATA").unwrap().trim()).join("hermes"));
        } else {
            assert_eq!(home, base.join(".hermes"));
        }
    }
}

#[test]
fn bundle_sha256_hashes_sorted_name_nul_content_pairs() {
    let tmp = TempDir::new("bundle");
    let folder = &tmp.path;
    fs::write(folder.join("a.txt"), b"alpha").unwrap();
    fs::create_dir_all(folder.join("sub")).unwrap();
    fs::write(folder.join("sub").join("b.txt"), b"beta").unwrap();

    let files = vec!["sub/b.txt".to_string(), "a.txt".to_string()];
    let digest = bundle_sha256(folder, &files).expect("bundle hash");
    let mut expected_input: Vec<u8> = Vec::new();
    expected_input.extend_from_slice(b"a.txt\0alpha");
    expected_input.extend_from_slice(b"sub/b.txt\0beta");
    assert_eq!(digest, sha256_hex(&expected_input));

    assert_eq!(
        bundle_sha256(folder, &["../escape.txt".to_string()]),
        None
    );
    assert_eq!(bundle_sha256(folder, &["missing.txt".to_string()]), None);
}
