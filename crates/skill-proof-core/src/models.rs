//! Core catalog types shared by every module.
//!
//! Mirrors the dataclasses at the top of `skill_proof/_catalog.py`
//! (`Diagnostic`, `SkillInvariants`, `SkillRecord`, `Catalog`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::contract::ProofContract;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub root_id: String,
    #[serde(default)]
    pub relative_path: String,
    #[serde(default)]
    pub detail: String,
}

impl Diagnostic {
    pub fn new(code: &str, root_id: &str, relative_path: &str, detail: &str) -> Diagnostic {
        Diagnostic {
            code: code.to_string(),
            root_id: root_id.to_string(),
            relative_path: relative_path.to_string(),
            detail: detail.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInvariants {
    #[serde(default)]
    pub required_tools: Vec<String>,
    #[serde(default)]
    pub forbidden_tools: Vec<String>,
    #[serde(default)]
    pub ordered_tools: Vec<String>,
    #[serde(default)]
    pub required_binaries: Vec<String>,
}

impl SkillInvariants {
    pub fn is_empty(&self) -> bool {
        self.required_tools.is_empty()
            && self.forbidden_tools.is_empty()
            && self.ordered_tools.is_empty()
            && self.required_binaries.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRecord {
    pub skill_id: String,
    pub name: String,
    pub normalized_name: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub root_id: String,
    pub relative_path: String,
    pub source_sha256: String,
    pub source_bytes: usize,
    pub root_path: PathBuf,
    pub source_path: PathBuf,
    #[serde(default)]
    pub invariants: SkillInvariants,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub related_skills: Vec<String>,
    #[serde(default)]
    pub sub_skills: Vec<(String, String)>,
    #[serde(default)]
    pub proof_contract: Option<ProofContract>,
    #[serde(default)]
    pub proof_contract_error: Option<String>,
    #[serde(default)]
    pub disable_model_invocation: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    pub skills: Vec<SkillRecord>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
    #[serde(default)]
    pub catalog_hash: String,
}

impl Catalog {
    pub fn by_name(&self, name: &str, normalize: impl Fn(&str) -> String) -> Vec<&SkillRecord> {
        let wanted = normalize(name);
        self.skills
            .iter()
            .filter(|s| s.normalized_name == wanted)
            .collect()
    }
}
