//! Differential dump: scan every SKILL.md under the given roots and print one
//! JSON array, sorted, for comparison against the Python oracle.
//!
//! Usage: cargo run -p skill-proof-core --example security_dump -- <root> [<root>...]

use std::path::{Path, PathBuf};

use skill_proof_core::security::scan_skill_text;

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            walk(&p, out);
        } else if p.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
            out.push(p);
        }
    }
}

fn main() {
    let roots: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    let mut files: Vec<PathBuf> = Vec::new();
    for root in &roots {
        walk(root, &mut files);
    }
    files.sort();
    let timing = std::env::var_os("SKILL_PROOF_TIMING").is_some();
    let t0 = std::time::Instant::now();
    let mut texts: Vec<(String, String)> = Vec::new();
    for file in &files {
        // Mirrors Python's `read_text(encoding="utf-8", errors="replace")`.
        let Ok(bytes) = std::fs::read(file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let root = roots
            .iter()
            .find(|r| file.starts_with(r))
            .expect("file belongs to a root");
        let rel = file
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        texts.push((rel, text));
    }
    let read_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = std::time::Instant::now();
    let mut all = Vec::new();
    for (rel, text) in &texts {
        all.extend(scan_skill_text(text, rel));
    }
    let scan_ms = t1.elapsed().as_secs_f64() * 1000.0;
    if timing {
        let chars: usize = texts.iter().map(|(_, t)| t.chars().count()).sum();
        eprintln!(
            "files={} chars={} read_ms={:.1} scan_ms={:.1}",
            texts.len(),
            chars,
            read_ms,
            scan_ms
        );
    }
    all.sort_by(|a, b| {
        (a.path.as_str(), a.line, a.rule_id.as_str()).cmp(&(b.path.as_str(), b.line, b.rule_id.as_str()))
    });
    println!("{}", serde_json::to_string(&all).unwrap());
}
