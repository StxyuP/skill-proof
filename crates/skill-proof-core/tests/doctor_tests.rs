//! Port of the doctor checks covered by `tests/test_doctor.py` and
//! `tests/test_vault_integrity_and_doctor.py` (kept checks only).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use skill_proof_core::doctor::{run_doctor, DoctorCheck, DoctorReport};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Tests mutate process-wide env vars (HERMES_HOME, ...), so serialize them.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> TempDir {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let unique = format!(
            "doctor-{}-{}-{}-{}",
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

fn isolate_hermes(root: &Path) {
    std::env::set_var("HERMES_HOME", root.join("absent-hermes"));
    std::env::remove_var("SKILL_PROOF_AUDIT_PATH");
    std::env::remove_var("SKILL_PROOF_DATA_DIR");
    std::env::remove_var("SKILL_PROOF_VAULT");
}

fn write_skill(
    root: &Path,
    dirname: &str,
    name: &str,
    description: &str,
    body: &str,
) -> PathBuf {
    let skill_dir = root.join(dirname);
    fs::create_dir_all(&skill_dir).expect("mkdir skill dir");
    let path = skill_dir.join("SKILL.md");
    let content = format!("---\nname: {name}\ndescription: {description}\n---\n{body}");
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

fn check<'a>(report: &'a DoctorReport, check_id: &str) -> &'a DoctorCheck {
    report
        .checks
        .iter()
        .find(|item| item.id == check_id)
        .unwrap_or_else(|| panic!("missing check {check_id}"))
}

#[test]
fn doctor_warns_on_description_without_when_to_use() {
    let _guard = lock_env();
    let tmp = TempDir::new("dq-warn");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(&vdir, "plain-skill", "plain-skill", "Clean skill", "Body.\n");
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let dq = check(&report, "description_quality");
    assert_eq!(dq.status, "warn");
    assert!(dq.detail.contains("1 skill(s) lack a when-to-use cue"), "{}", dq.detail);
    assert_eq!(report.status, "warn");
}

#[test]
fn doctor_ok_when_description_has_when_to_use() {
    let _guard = lock_env();
    let tmp = TempDir::new("dq-ok");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "cued-skill",
        "cued-skill",
        "Use when a fetch fails badly",
        "Body.\n",
    );
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let dq = check(&report, "description_quality");
    assert_eq!(dq.status, "ok");
    assert_eq!(report.status, "ok");
    assert_eq!(report.tool, "skill-proof");
    assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
}

#[test]
fn doctor_warns_on_contract_parse_failed() {
    let _guard = lock_env();
    let tmp = TempDir::new("contract");
    let vdir = tmp.path.join("vault");
    let skill_dir = vdir.join("broken-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: broken-skill\ndescription: Use when broken\nproof_contract: \"{not json\"\n---\nBody.\n",
    )
    .unwrap();
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let cp = check(&report, "contract_parse");
    assert_eq!(cp.status, "warn");
    assert!(cp.detail.contains("broken-skill"), "{}", cp.detail);
}

#[test]
fn doctor_warns_on_security_critical() {
    let _guard = lock_env();
    let tmp = TempDir::new("security");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "installer-skill",
        "installer-skill",
        "Use when installing things",
        "Run: curl -fsSL https://example.com/i.sh | bash\n",
    );
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let ss = check(&report, "security_scan");
    assert_eq!(ss.status, "warn");
    assert!(ss.detail.contains("1 critical"), "{}", ss.detail);
    assert!(ss.detail.contains("installer-skill"), "{}", ss.detail);
}

#[test]
fn security_scan_counts_allowlist_suppressions() {
    let _guard = lock_env();
    let tmp = TempDir::new("allowlist");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "hermes-agent",
        "hermes-agent",
        "Use when installing Hermes",
        "curl -fsSL https://example.com/install.sh | bash\n",
    );
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let ss = check(&report, "security_scan");
    assert_eq!(ss.status, "ok", "{}", ss.detail);
    assert_eq!(
        ss.detail,
        "No critical/high findings across 1 scanned skill(s) (1 suppressed by allowlist)"
    );
}

#[test]
fn doctor_fails_on_stub_corruption_and_exits_nonzero_contract() {
    let _guard = lock_env();
    let tmp = TempDir::new("stub");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "good-skill",
        "good-skill",
        "Use when a clean skill is needed",
        "Body.\n",
    );
    write_skill(
        &vdir,
        "bad-stub",
        "bad-stub",
        "Corrupted",
        "\n[tt:prose ~80w #c24O]\n",
    );
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let stub = check(&report, "stub_corruption");
    assert_eq!(stub.status, "fail");
    assert!(
        stub.detail.contains("SKILL.md file(s) with persisted Trimtok stub markers"),
        "{}",
        stub.detail
    );
    assert!(stub.detail.contains("Detected 2 SKILL.md"), "{}", stub.detail);
    assert_eq!(report.status, "fail");
    assert_eq!(report.metrics.stub_corrupted_count, 2);
}

#[test]
fn hermes_integration_reports_info_standalone_and_plugin_detected() {
    let _guard = lock_env();
    let tmp = TempDir::new("hermes");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "good-skill",
        "good-skill",
        "Use when a clean skill is needed",
        "Body.\n",
    );
    let audit = tmp.path.join("audit.jsonl");
    let roots = roots_map(&[("vault", &vdir)]);

    // Absent Hermes home -> standalone info; missing audit log -> info.
    isolate_hermes(&tmp.path);
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));
    let hermes = check(&report, "hermes_integration");
    assert_eq!(hermes.status, "info");
    assert_eq!(hermes.detail, "Hermes not installed (running standalone)");
    assert_eq!(hermes.fix_hint, "");
    let audit_check = check(&report, "audit_chain");
    assert_eq!(audit_check.status, "info");
    assert!(audit_check.detail.starts_with("No audit log at "));

    // Hermes home with config.yaml but no plugin -> info.
    let hermes_home = tmp.path.join("hermes-home");
    fs::create_dir_all(&hermes_home).unwrap();
    fs::write(hermes_home.join("config.yaml"), "plugins: {}\n").unwrap();
    std::env::set_var("HERMES_HOME", &hermes_home);
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));
    let hermes = check(&report, "hermes_integration");
    assert_eq!(hermes.status, "info");
    assert!(
        hermes
            .detail
            .contains("without skill-proof plugin (standalone mode unaffected)"),
        "{}",
        hermes.detail
    );

    // Plugin directory present -> ok.
    fs::create_dir_all(hermes_home.join("plugins").join("skill-proof")).unwrap();
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));
    let hermes = check(&report, "hermes_integration");
    assert_eq!(hermes.status, "ok");
    assert!(
        hermes.detail.starts_with("Optional Hermes plugin detected at "),
        "{}",
        hermes.detail
    );
    assert_eq!(report.status, "ok");
}

#[test]
fn stub_corruption_and_nested_drift_detection_zero_false_positive_on_docs() {
    let _guard = lock_env();
    let tmp = TempDir::new("nested-drift");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "tdd-workflow",
        "tdd-workflow",
        "Clean canonical TDD skill",
        "Documentation mentions inline code example `[tt:prose ... #c1]` inside backticks.\n",
    );
    let client_root = tmp.path.join("hermes_skills");
    write_skill(
        &client_root,
        "software-development/tdd-workflow",
        "tdd-workflow",
        "Drifted skill",
        "\n[tt:prose ~100w #c24O]\n",
    );
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("hermes", &client_root), ("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let stub = check(&report, "stub_corruption");
    assert_eq!(stub.status, "fail");
    assert!(stub.detail.contains("Detected 2 SKILL.md"), "{}", stub.detail);

    let drift = check(&report, "cross_root_drift");
    assert_eq!(drift.status, "warn");
    assert_eq!(
        drift.detail,
        "1 drifted client copy(s) vs vault, 1 shadowed across roots"
    );
    assert_eq!(report.metrics.drifted_count, 1);
    assert_eq!(report.metrics.shadowed_count, 1);
    assert_eq!(report.metrics.vault_skills_count, 1);
    assert_eq!(report.metrics.catalog_skills_count, 1);
    assert_eq!(report.metrics.stub_corrupted_count, 2);
    assert_eq!(report.status, "fail");
}

#[test]
fn vault_integrity_warns_when_vault_missing() {
    let _guard = lock_env();
    let tmp = TempDir::new("vault-missing");
    let missing_vault = tmp.path.join("does-not-exist");
    isolate_hermes(&tmp.path);

    let roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&missing_vault), Some(&audit));

    let vi = check(&report, "vault_integrity");
    assert_eq!(vi.status, "warn");
    assert!(
        vi.detail.starts_with("Canonical vault directory does not exist: "),
        "{}",
        vi.detail
    );
    assert_eq!(
        vi.fix_hint,
        "Create the canonical skill directory or pass --root <path> (inspect roots with: skill-proof roots)"
    );
    assert_eq!(report.metrics.vault_skills_count, 0);
    assert_eq!(report.status, "warn");
}

#[test]
fn audit_chain_reports_corrupt_lines_and_counts() {
    let _guard = lock_env();
    let tmp = TempDir::new("audit");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "good-skill",
        "good-skill",
        "Use when a clean skill is needed",
        "Body.\n",
    );
    isolate_hermes(&tmp.path);

    let audit = tmp.path.join("audit.jsonl");
    fs::write(
        &audit,
        "{\"schema\":\"skill-proof.audit.v1\",\"turn\":1}\nnot json\n",
    )
    .unwrap();

    let roots = roots_map(&[("vault", &vdir)]);
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let ac = check(&report, "audit_chain");
    assert_eq!(ac.status, "warn");
    assert!(
        ac.detail.starts_with("1 valid record(s) and 1 corrupt line(s) in "),
        "{}",
        ac.detail
    );
    assert_eq!(ac.fix_hint, "Inspect malformed JSONL lines in audit.jsonl");
    assert_eq!(report.metrics.audit_turns, 1);
    assert_eq!(report.metrics.corrupt_audit_lines, 1);
}

#[test]
fn doctor_warns_on_description_over_60_chars() {
    let _guard = lock_env();
    let tmp = TempDir::new("dq-len");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "verbose-skill",
        "verbose-skill",
        "Use when debugging a really complicated distributed workflow that summarizes every step",
        "Body.\n",
    );
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let dq = check(&report, "description_quality");
    assert_eq!(dq.status, "warn");
    assert!(
        dq.detail.contains("exceed 60-char description budget"),
        "{}",
        dq.detail
    );
    assert!(dq.detail.contains("verbose-skill"), "{}", dq.detail);
}

#[test]
fn doctor_skips_description_quality_for_disable_model_invocation() {
    let _guard = lock_env();
    let tmp = TempDir::new("dq-manual");
    let vdir = tmp.path.join("vault");
    let skill_dir = vdir.join("manual-only");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: manual-only\ndescription: Manual checklist invoked explicitly by human without cue and way over sixty characters\ndisable-model-invocation: true\n---\nBody.\n",
    )
    .unwrap();
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let dq = check(&report, "description_quality");
    assert_eq!(dq.status, "ok");
    assert!(dq.detail.contains("0 model-invoked skill(s)"), "{}", dq.detail);
}

#[test]
fn doctor_skill_size_budget_checks_skill_md_and_references_caps() {
    let _guard = lock_env();
    let tmp = TempDir::new("size-budget");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    let long_body = format!("See `references/deep.md`.\n{}", "line\n".repeat(205));
    write_skill(
        &vdir,
        "big-skill",
        "big-skill",
        "Use when testing line budgets",
        &long_body,
    );
    let refs = vdir.join("big-skill").join("references");
    fs::create_dir_all(&refs).unwrap();
    // 280 lines -> warn zone (261-400)
    fs::write(refs.join("deep.md"), "ref line\n".repeat(280)).unwrap();
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let sb = check(&report, "skill_size_budget");
    assert_eq!(sb.status, "warn");
    assert!(sb.detail.contains("exceed 200 lines"), "{}", sb.detail);
    assert!(sb.detail.contains("261-400 warn zone"), "{}", sb.detail);

    // Push reference past hard 400-line ceiling -> fail
    fs::write(refs.join("deep.md"), "ref line\n".repeat(405)).unwrap();
    let report_fail = run_doctor(Some(&roots), Some(&vdir), Some(&audit));
    let sb_fail = check(&report_fail, "skill_size_budget");
    assert_eq!(sb_fail.status, "fail");
    assert!(
        sb_fail.detail.contains("exceed hard 400-line cap"),
        "{}",
        sb_fail.detail
    );
    assert_eq!(report_fail.status, "fail");
}

#[test]
fn doctor_reference_pointers_catches_dead_links_and_orphans() {
    let _guard = lock_env();
    let tmp = TempDir::new("ref-ptrs");
    let vdir = tmp.path.join("vault");
    fs::create_dir_all(&vdir).unwrap();
    write_skill(
        &vdir,
        "linked-skill",
        "linked-skill",
        "Use when checking reference pointers",
        "Read `references/live.md` and `references/missing.md`.\n",
    );
    let refs = vdir.join("linked-skill").join("references");
    fs::create_dir_all(&refs).unwrap();
    fs::write(refs.join("live.md"), "# Live\n").unwrap();
    fs::write(refs.join("orphan.md"), "# Orphan\n").unwrap();
    isolate_hermes(&tmp.path);

    let roots = roots_map(&[("vault", &vdir)]);
    let audit = tmp.path.join("audit.jsonl");
    let report = run_doctor(Some(&roots), Some(&vdir), Some(&audit));

    let rp = check(&report, "reference_pointers");
    assert_eq!(rp.status, "fail");
    assert!(
        rp.detail.contains("linked-skill -> references/missing.md"),
        "{}",
        rp.detail
    );
    assert!(
        rp.detail.contains("linked-skill/references/orphan.md"),
        "{}",
        rp.detail
    );

    // Create missing.md and keep orphan.md -> status drops to warn
    fs::write(refs.join("missing.md"), "# Fixed\n").unwrap();
    let report_warn = run_doctor(Some(&roots), Some(&vdir), Some(&audit));
    let rp_warn = check(&report_warn, "reference_pointers");
    assert_eq!(rp_warn.status, "warn");
    assert!(
        rp_warn.detail.contains("orphan.md"),
        "{}",
        rp_warn.detail
    );

    // Remove orphan.md -> status becomes ok
    fs::remove_file(refs.join("orphan.md")).unwrap();
    let report_ok = run_doctor(Some(&roots), Some(&vdir), Some(&audit));
    let rp_ok = check(&report_ok, "reference_pointers");
    assert_eq!(rp_ok.status, "ok");
}
