//! Proof contract schema and parsing.
//!
//! Port of the parsing half of `skill_proof/_proof.py` (`parse_contract`,
//! `parse_contract_with_diagnostic`, the tiny YAML-subset parser and the
//! `ProofRequirement` / `ProofContract` records). The execution-evidence
//! evaluator (`evaluate_contract`) lands in `proof.rs`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pycompat::{casefold, collapse_ws, py_str, py_splitlines, py_truthy, str_or_empty, truncate_chars};

pub const DEFAULT_SCHEMA_VERSION: &str = "skill-proof.contract.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRequirement {
    pub id: String,
    pub description: String,
    pub verifier: String,
    pub must_pass: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_contains: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofContract {
    pub schema_version: String,
    pub skill: String,
    pub requirements: Vec<ProofRequirement>,
}

impl ProofContract {
    pub fn empty(skill: &str) -> ProofContract {
        ProofContract {
            schema_version: DEFAULT_SCHEMA_VERSION.to_string(),
            skill: skill.to_string(),
            requirements: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.requirements.is_empty()
    }
}

fn norm_id(value: Option<&Value>) -> String {
    casefold(str_or_empty(value).trim())
}

fn non_empty(v: String) -> Option<String> {
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// `_contract_from_data`: lenient extraction of a contract from a mapping.
pub fn contract_from_data(data: &Map<String, Value>, skill: &str) -> ProofContract {
    let schema_version = match data.get("schema_version") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => DEFAULT_SCHEMA_VERSION.to_string(),
    };
    let skill_name = match data.get("skill") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => skill.to_string(),
    };
    let raw_reqs = match data.get("requirements") {
        Some(Value::Array(items)) => items,
        _ => {
            return ProofContract {
                schema_version,
                skill: skill_name,
                requirements: Vec::new(),
            }
        }
    };

    let mut reqs: Vec<ProofRequirement> = Vec::new();
    for item in raw_reqs.iter().take(32) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let req_id = str_or_empty(obj.get("id")).trim().to_string();
        let verifier = norm_id(obj.get("verifier"));
        if req_id.is_empty() || verifier.is_empty() {
            continue;
        }
        let expected = obj.get("expected").and_then(|v| v.as_object());
        let mut expected_exit: Option<i64> = if verifier == "tool_result" { Some(0) } else { None };
        let mut command_contains: Option<String> = None;

        if let Some(exp) = expected {
            if let Some(ec) = exp.get("exit_code") {
                // Python: isinstance(ec, int) and not isinstance(ec, bool)
                expected_exit = ec.as_i64();
            } else if let Some(ec) = obj.get("expected_exit_code") {
                expected_exit = ec.as_i64();
            }
        } else if let Some(ec) = obj.get("expected_exit_code") {
            expected_exit = ec.as_i64();
        }

        for source in [expected, Some(obj)].into_iter().flatten() {
            if command_contains.is_some() {
                break;
            }
            if let Some(Value::String(raw_cmd)) = source.get("command_contains") {
                if !raw_cmd.trim().is_empty() {
                    command_contains = Some(truncate_chars(&collapse_ws(raw_cmd), 200));
                }
            }
        }

        let description_src = match obj.get("description") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => req_id.clone(),
        };
        reqs.push(ProofRequirement {
            id: req_id.clone(),
            description: truncate_chars(&description_src, 200),
            verifier,
            must_pass: obj.get("must_pass").map(py_truthy).unwrap_or(true),
            tool: non_empty(norm_id(obj.get("tool"))),
            expected_exit_code: expected_exit,
            before: non_empty(norm_id(obj.get("before"))),
            after: non_empty(norm_id(obj.get("after"))),
            path: non_empty(str_or_empty(obj.get("path")).trim().to_string()),
            command_contains,
        });
    }

    ProofContract {
        schema_version,
        skill: skill_name,
        requirements: reqs,
    }
}

fn yaml_scalar(value: &str) -> Value {
    let v = value.trim();
    if v == "[]" {
        return Value::Array(Vec::new());
    }
    if matches!(v, "~" | "null" | "None") {
        return Value::Null;
    }
    let lower = v.to_lowercase();
    if lower == "true" {
        return Value::Bool(true);
    }
    if lower == "false" {
        return Value::Bool(false);
    }
    let chars: Vec<char> = v.chars().collect();
    if chars.len() >= 2 {
        let first = chars[0];
        let last = chars[chars.len() - 1];
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            let inner: String = chars[1..chars.len() - 1].iter().collect();
            return Value::String(inner);
        }
    } else if chars.len() == 1 && (chars[0] == '"' || chars[0] == '\'') {
        // Python: '"'[1:-1] == ""
        return Value::String(String::new());
    }
    if let Ok(i) = v.parse::<i64>() {
        return Value::Number(i.into());
    }
    Value::String(v.to_string())
}

fn split_once_colon(s: &str) -> (&str, &str) {
    match s.find(':') {
        Some(idx) => (&s[..idx], &s[idx + 1..]),
        None => (s, ""),
    }
}

fn has_whitespace(s: &str) -> bool {
    s.chars().any(|c| c.is_whitespace())
}

/// Deliberately tiny YAML subset for `proof_contract` blocks.
///
/// Supports top-level `key: value` pairs and a `requirements:` block list of
/// flat mappings (one nested `expected:` mapping allowed). Returns None when
/// the text is not recognizably a contract mapping.
pub fn parse_yaml_style_contract(text: &str) -> Option<Map<String, Value>> {
    let lines: Vec<&str> = py_splitlines(text)
        .into_iter()
        .take(300)
        .filter(|ln| !ln.trim().is_empty() && !ln.trim_start().starts_with('#'))
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut data: Map<String, Value> = Map::new();
    let mut i = 0usize;
    let mut saw_key = false;

    while i < lines.len() {
        let line = lines[i];
        if line.starts_with(' ') || line.starts_with('\t') || !line.contains(':') {
            return None;
        }
        let (key, rest) = split_once_colon(line);
        let key = key.trim().to_string();
        let rest = rest.trim().to_string();
        if key.is_empty() {
            return None;
        }
        saw_key = true;

        if key == "requirements" && rest.is_empty() {
            let mut reqs: Vec<Map<String, Value>> = Vec::new();
            let mut nested_key: Option<String> = None;
            i += 1;
            while i < lines.len() {
                let sub = lines[i];
                let stripped = sub.trim_start();
                if !(sub.starts_with(' ') || sub.starts_with('\t')) {
                    break;
                }
                if stripped.starts_with("- ") || stripped == "-" {
                    reqs.push(Map::new());
                    nested_key = None;
                    let tail = stripped[1..].trim();
                    if tail.contains(':') {
                        let (k, v) = split_once_colon(tail);
                        let k = k.trim().to_string();
                        let v = v.trim().to_string();
                        let cur = reqs.last_mut().expect("just pushed");
                        if v.is_empty() && !has_whitespace(&k) {
                            cur.insert(k.clone(), Value::Object(Map::new()));
                            nested_key = Some(k);
                        } else {
                            cur.insert(k, yaml_scalar(&v));
                        }
                    }
                    i += 1;
                    continue;
                }
                if reqs.is_empty() || !stripped.contains(':') {
                    return None;
                }
                let (k, v) = split_once_colon(stripped);
                let k = k.trim().to_string();
                let v = v.trim().to_string();
                let cur = reqs.last_mut().expect("non-empty");
                if v.is_empty() && !has_whitespace(&k) {
                    cur.insert(k.clone(), Value::Object(Map::new()));
                    nested_key = Some(k);
                } else if let Some(nk) = nested_key.clone() {
                    let indent = sub.chars().count() - sub.trim_start().chars().count();
                    if indent > 4 {
                        if let Some(Value::Object(block)) = cur.get_mut(&nk) {
                            block.insert(k, yaml_scalar(&v));
                        }
                    } else {
                        nested_key = None;
                        cur.insert(k, yaml_scalar(&v));
                    }
                } else {
                    nested_key = None;
                    cur.insert(k, yaml_scalar(&v));
                }
                i += 1;
            }
            data.insert(
                "requirements".to_string(),
                Value::Array(reqs.into_iter().map(Value::Object).collect()),
            );
            continue;
        }

        data.insert(
            key,
            if rest.is_empty() {
                Value::String(String::new())
            } else {
                yaml_scalar(&rest)
            },
        );
        i += 1;
    }

    if !saw_key
        || !(data.contains_key("requirements")
            || data.contains_key("schema_version")
            || data.contains_key("skill"))
    {
        return None;
    }
    Some(data)
}

/// Short reason when recognized contract data drops requirements.
pub fn contract_data_error(data: &Map<String, Value>) -> Option<String> {
    let raw = data.get("requirements")?;
    let Value::Array(items) = raw else {
        return Some("requirements must be a list of mappings".to_string());
    };
    for (index, item) in items.iter().take(32).enumerate() {
        let Some(obj) = item.as_object() else {
            return Some(format!("requirements[{index}] must be a mapping"));
        };
        if str_or_empty(obj.get("id")).trim().is_empty() {
            return Some(format!("requirements[{index}] is missing required 'id'"));
        }
        if norm_id(obj.get("verifier")).is_empty() {
            return Some(format!("requirements[{index}] is missing required 'verifier'"));
        }
    }
    None
}

/// Like `parse_contract` but reports parse failures instead of silently
/// returning an empty contract. Never panics.
pub fn parse_contract_with_diagnostic(raw: &Value, skill: &str) -> (ProofContract, Option<String>) {
    let name = skill.to_string();
    if let Value::Object(data) = raw {
        if let Some(reason) = contract_data_error(data) {
            return (
                ProofContract::empty(&name),
                Some(format!("contract_parse_failed: {name}: {reason}")),
            );
        }
        return (contract_from_data(data, &name), None);
    }
    let Some(text) = raw.as_str() else {
        return (
            ProofContract::empty(&name),
            Some(format!("contract_parse_failed: {name}: unsupported contract payload")),
        );
    };
    if text.trim().is_empty() {
        return (
            ProofContract::empty(&name),
            Some(format!("contract_parse_failed: {name}: unsupported contract payload")),
        );
    }
    match serde_json::from_str::<Value>(text) {
        Err(exc) => {
            if let Some(yaml_data) = parse_yaml_style_contract(text) {
                if let Some(reason) = contract_data_error(&yaml_data) {
                    return (
                        ProofContract::empty(&name),
                        Some(format!("contract_parse_failed: {name}: {reason}")),
                    );
                }
                return (contract_from_data(&yaml_data, &name), None);
            }
            (
                ProofContract::empty(&name),
                Some(format!(
                    "contract_parse_failed: {name}: JSONDecodeError: {}",
                    truncate_chars(&exc.to_string(), 120)
                )),
            )
        }
        Ok(Value::Object(data)) => {
            if let Some(reason) = contract_data_error(&data) {
                return (
                    ProofContract::empty(&name),
                    Some(format!("contract_parse_failed: {name}: {reason}")),
                );
            }
            (contract_from_data(&data, &name), None)
        }
        Ok(_) => (
            ProofContract::empty(&name),
            Some(format!(
                "contract_parse_failed: {name}: contract JSON must be an object"
            )),
        ),
    }
}

/// Parse a bounded proof contract dict or JSON string. Never panics.
pub fn parse_contract(raw: &Value, skill: &str) -> ProofContract {
    let data: Value = match raw {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => return ProofContract::empty(skill),
        },
        other => other.clone(),
    };
    match data.as_object() {
        Some(map) => contract_from_data(map, skill),
        None => ProofContract::empty(skill),
    }
}
