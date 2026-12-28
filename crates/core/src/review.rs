//! review 結果のスキーマ・変更ファイル・verdict の整合を検証する。

use crate::secret::scan_text;
use crate::MAX_RESULT_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub const MAX_FINDINGS: usize = 50;
pub const MAX_SUMMARY_CHARS: usize = 4000;
pub const MAX_FINDING_SUMMARY_CHARS: usize = 1000;
pub const MAX_RATIONALE_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    ChangesRequired,
    NeedsHuman,
    Abstain,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::ChangesRequired => "changes_required",
            Verdict::NeedsHuman => "needs_human",
            Verdict::Abstain => "abstain",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pass" => Some(Verdict::Pass),
            "changes_required" => Some(Verdict::ChangesRequired),
            "needs_human" => Some(Verdict::NeedsHuman),
            "abstain" => Some(Verdict::Abstain),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    #[serde(rename = "P0")]
    P0,
    #[serde(rename = "P1")]
    P1,
    #[serde(rename = "P2")]
    P2,
    #[serde(rename = "P3")]
    P3,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::P0 => "P0",
            Severity::P1 => "P1",
            Severity::P2 => "P2",
            Severity::P3 => "P3",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "P0" => Some(Severity::P0),
            "P1" => Some(Severity::P1),
            "P2" => Some(Severity::P2),
            "P3" => Some(Severity::P3),
            _ => None,
        }
    }

    pub fn is_blocking(self) -> bool {
        matches!(self, Severity::P0 | Severity::P1 | Severity::P2)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    pub path: String,
    pub line: u64,
    pub summary: String,
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewResult {
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub status: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationOutcome {
    pub ok: bool,
    pub errors: Vec<String>,
    pub result: Option<ReviewResult>,
    pub secret_hits: Vec<String>,
}

pub fn review_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict", "summary", "findings"],
        "properties": {
            "verdict": {
                "type": "string",
                "enum": ["pass", "changes_required", "needs_human", "abstain"]
            },
            "summary": {"type": "string"},
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["severity", "path", "line", "summary", "rationale"],
                    "properties": {
                        "severity": {"type": "string", "enum": ["P0", "P1", "P2", "P3"]},
                        "path": {"type": "string"},
                        "line": {"type": "integer", "minimum": 1},
                        "summary": {"type": "string"},
                        "rationale": {"type": "string"}
                    }
                }
            }
        }
    })
}

fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(|c| c.is_control())
    {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn valid_text(value: Option<&Value>, max_chars: usize) -> Option<String> {
    let text = value?.as_str()?;
    if text.trim().is_empty()
        || text.chars().count() > max_chars
        || text
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return None;
    }
    Some(text.to_string())
}

/// 結果 JSON を検証する。Secret を検出した場合は値をエラーに含めない。
pub fn validate_review_result(
    raw: &[u8],
    changed_paths: &BTreeSet<String>,
    secrets: &[String],
) -> ValidationOutcome {
    if raw.len() > MAX_RESULT_BYTES {
        return ValidationOutcome {
            ok: false,
            errors: vec!["result is too large".to_string()],
            result: None,
            secret_hits: Vec::new(),
        };
    }
    let text = match std::str::from_utf8(raw) {
        Ok(text) => text,
        Err(_) => {
            return ValidationOutcome {
                ok: false,
                errors: vec!["result is not valid UTF-8".to_string()],
                result: None,
                secret_hits: Vec::new(),
            };
        }
    };

    let mut secret_hits: BTreeSet<String> = scan_text(text, secrets).into_iter().collect();
    let mut errors: Vec<String> = Vec::new();
    let data: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => {
            return ValidationOutcome {
                ok: false,
                errors: vec![format!(
                    "invalid JSON: line {} column {}",
                    err.line(),
                    err.column()
                )],
                result: None,
                secret_hits: secret_hits.into_iter().collect(),
            };
        }
    };
    collect_secret_hits(&data, secrets, &mut secret_hits);

    let Some(object) = data.as_object() else {
        return ValidationOutcome {
            ok: false,
            errors: vec!["result must be an object".to_string()],
            result: None,
            secret_hits: secret_hits.into_iter().collect(),
        };
    };

    let required = ["verdict", "summary", "findings"];
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|key| !object.contains_key(*key))
        .collect();
    let extra_count = object
        .keys()
        .filter(|key| !required.contains(&key.as_str()))
        .count();
    if !missing.is_empty() {
        errors.push(format!("missing keys: {missing:?}"));
    }
    if extra_count > 0 {
        // エージェント由来のキー名をエラーへ反射させない（Secret を含み得るため）。
        errors.push(format!("unexpected keys: {extra_count}"));
    }

    let verdict = match object.get("verdict").and_then(Value::as_str) {
        Some(text) => match Verdict::parse(text) {
            Some(verdict) => Some(verdict),
            None => {
                errors.push("invalid verdict".to_string());
                None
            }
        },
        None => {
            errors.push("verdict must be a string".to_string());
            None
        }
    };

    let summary = match valid_text(object.get("summary"), MAX_SUMMARY_CHARS) {
        Some(text) => Some(text),
        None => {
            errors.push(format!(
                "summary must be a non-empty string (max {MAX_SUMMARY_CHARS} chars)"
            ));
            None
        }
    };

    let mut findings: Vec<Finding> = Vec::new();
    let findings_value = object.get("findings");
    match findings_value.and_then(Value::as_array) {
        Some(items) if items.len() <= MAX_FINDINGS => {
            for (index, item) in items.iter().enumerate() {
                let prefix = format!("findings[{index}]");
                let Some(finding_obj) = item.as_object() else {
                    errors.push(format!("{prefix} must be an object"));
                    continue;
                };
                let expected = ["severity", "path", "line", "summary", "rationale"];
                if finding_obj.len() != expected.len()
                    || !expected.iter().all(|key| finding_obj.contains_key(*key))
                {
                    errors.push(format!("{prefix} has wrong keys"));
                    continue;
                }

                let severity = finding_obj
                    .get("severity")
                    .and_then(Value::as_str)
                    .and_then(Severity::parse);
                if severity.is_none() {
                    errors.push(format!("{prefix}.severity invalid"));
                }

                let path = finding_obj.get("path").and_then(Value::as_str);
                match path {
                    None => errors.push(format!("{prefix}.path invalid")),
                    Some(path) => {
                        if !is_safe_relative_path(path) {
                            errors.push(format!("{prefix}.path must be a safe relative path"));
                        } else if !changed_paths.contains(path) {
                            errors.push(format!("{prefix}.path is not in changed files"));
                        }
                    }
                }

                let line = finding_obj.get("line").and_then(Value::as_u64);
                if line.is_none() || line == Some(0) {
                    errors.push(format!("{prefix}.line must be a positive integer"));
                }

                let finding_summary =
                    valid_text(finding_obj.get("summary"), MAX_FINDING_SUMMARY_CHARS);
                if finding_summary.is_none() {
                    errors.push(format!("{prefix}.summary invalid"));
                }
                let rationale = valid_text(finding_obj.get("rationale"), MAX_RATIONALE_CHARS);
                if rationale.is_none() {
                    errors.push(format!("{prefix}.rationale invalid"));
                }

                if let (Some(severity), Some(path), Some(line), Some(summary), Some(rationale)) =
                    (severity, path, line, finding_summary, rationale)
                {
                    findings.push(Finding {
                        severity,
                        path: path.to_string(),
                        line,
                        summary,
                        rationale,
                    });
                }
            }
        }
        Some(_) => {
            errors.push(format!(
                "findings must be an array (max {MAX_FINDINGS} items)"
            ));
        }
        None => {
            errors.push(format!(
                "findings must be an array (max {MAX_FINDINGS} items)"
            ));
        }
    }

    if !secret_hits.is_empty() {
        errors.push(format!(
            "secret detected in result: {}",
            secret_hits.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }

    if errors.is_empty() {
        if let Some(verdict) = verdict {
            let blocking = findings
                .iter()
                .any(|finding| finding.severity.is_blocking());
            match verdict {
                Verdict::Pass if blocking => {
                    errors.push("verdict pass conflicts with P0/P1/P2 findings".to_string());
                }
                Verdict::ChangesRequired if !blocking => {
                    errors.push("verdict changes_required needs a P0/P1/P2 finding".to_string());
                }
                Verdict::Abstain if !findings.is_empty() => {
                    errors.push("verdict abstain must not include findings".to_string());
                }
                _ => {}
            }
        }
    }

    let result = if errors.is_empty() {
        match (verdict, summary) {
            (Some(verdict), Some(summary)) => Some(ReviewResult {
                verdict,
                summary,
                findings,
            }),
            _ => None,
        }
    } else {
        None
    };

    ValidationOutcome {
        ok: errors.is_empty() && result.is_some(),
        errors,
        result,
        secret_hits: secret_hits.into_iter().collect(),
    }
}

fn collect_secret_hits(value: &Value, secrets: &[String], hits: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => {
            hits.extend(scan_text(text, secrets));
        }
        Value::Array(items) => {
            for item in items {
                collect_secret_hits(item, secrets, hits);
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                hits.extend(scan_text(key, secrets));
                collect_secret_hits(child, secrets, hits);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_finding() -> Value {
        json!({
            "severity": "P2",
            "path": "src/app.js",
            "line": 2,
            "summary": "条件が代入になっています",
            "rationale": "比較のつもりが代入になっており、常に true になります。"
        })
    }

    fn changed() -> BTreeSet<String> {
        BTreeSet::from(["src/app.js".to_string()])
    }

    #[test]
    fn accepts_pass_and_changes_required() {
        let pass = r#"{"verdict":"pass","summary":"問題なし","findings":[]}"#;
        assert!(validate_review_result(pass.as_bytes(), &changed(), &[]).ok);

        let changes = json!({
            "verdict": "changes_required",
            "summary": "要修正",
            "findings": [valid_finding()]
        });
        let outcome = validate_review_result(changes.to_string().as_bytes(), &changed(), &[]);
        assert!(outcome.ok, "{:?}", outcome.errors);
    }

    #[test]
    fn rejects_invalid_payloads() {
        let cases: Vec<(&str, String)> = vec![
            ("invalid json", "{".to_string()),
            ("not object", "[]".to_string()),
            (
                "missing keys",
                json!({"verdict": "pass", "summary": "ok"}).to_string(),
            ),
            (
                "extra keys",
                json!({"verdict": "pass", "summary": "ok", "findings": [], "other": 1}).to_string(),
            ),
            (
                "bad verdict",
                json!({"verdict": "approve", "summary": "ok", "findings": []}).to_string(),
            ),
            (
                "bad severity",
                json!({"verdict": "changes_required", "summary": "x", "findings": [{
                    "severity": "high", "path": "src/app.js", "line": 1,
                    "summary": "x", "rationale": "y"
                }]})
                .to_string(),
            ),
            (
                "path not changed",
                json!({"verdict": "changes_required", "summary": "x", "findings": [{
                    "severity": "P2", "path": "other.js", "line": 1,
                    "summary": "x", "rationale": "y"
                }]})
                .to_string(),
            ),
            (
                "traversal path",
                json!({"verdict": "changes_required", "summary": "x", "findings": [{
                    "severity": "P2", "path": "../src/app.js", "line": 1,
                    "summary": "x", "rationale": "y"
                }]})
                .to_string(),
            ),
            (
                "zero line",
                json!({"verdict": "changes_required", "summary": "x", "findings": [{
                    "severity": "P2", "path": "src/app.js", "line": 0,
                    "summary": "x", "rationale": "y"
                }]})
                .to_string(),
            ),
            (
                "pass with blocking finding",
                json!({"verdict": "pass", "summary": "x", "findings": [valid_finding()]})
                    .to_string(),
            ),
            (
                "changes_required without finding",
                json!({"verdict": "changes_required", "summary": "x", "findings": []}).to_string(),
            ),
            (
                "abstain with finding",
                json!({"verdict": "abstain", "summary": "x", "findings": [valid_finding()]})
                    .to_string(),
            ),
        ];
        for (name, raw) in cases {
            let outcome = validate_review_result(raw.as_bytes(), &changed(), &[]);
            assert!(!outcome.ok, "{name} unexpectedly accepted");
            assert!(!outcome.errors.is_empty(), "{name} has no error");
        }
    }

    #[test]
    fn rejects_known_secret_without_echoing_value() {
        let token = "poc-fake-auth-token-value";
        let raw = json!({
            "verdict": "changes_required",
            "summary": format!("token is {token}"),
            "findings": [valid_finding()]
        })
        .to_string();
        let outcome = validate_review_result(raw.as_bytes(), &changed(), &[token.to_string()]);
        assert!(!outcome.ok);
        assert!(outcome
            .secret_hits
            .contains(&"known-auth-secret".to_string()));
        let joined = outcome.errors.join(" ");
        assert!(joined.contains("secret detected"));
        assert!(!joined.contains(token));
        assert!(outcome.result.is_none());
    }

    #[test]
    fn rejects_secret_in_extra_key_without_echoing_key() {
        let fake_token = format!("ghp_{}", "A".repeat(36));
        let raw = json!({
            "verdict": "pass",
            "summary": "ok",
            "findings": [],
            (fake_token.clone()): true
        })
        .to_string();
        let outcome = validate_review_result(raw.as_bytes(), &changed(), &[]);
        assert!(!outcome.ok);
        assert!(outcome.secret_hits.contains(&"github-token".to_string()));
        assert!(!outcome.errors.join(" ").contains(&fake_token));
    }

    #[test]
    fn rejects_terminal_control_characters_in_text_fields() {
        let raw = json!({
            "verdict": "pass",
            "summary": "ok\u{1b}[31m",
            "findings": []
        })
        .to_string();
        assert!(!validate_review_result(raw.as_bytes(), &changed(), &[]).ok);
    }

    #[test]
    fn rejects_oversize_and_non_utf8() {
        let oversize = vec![b'x'; MAX_RESULT_BYTES + 1];
        assert!(!validate_review_result(&oversize, &changed(), &[]).ok);
        assert!(!validate_review_result(&[0xff, 0xfe], &changed(), &[]).ok);
    }
}
