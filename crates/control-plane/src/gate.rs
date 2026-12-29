use crate::forge::ForgeReview;
use zli_factory_core::{
    is_allowed_path, is_protected_path, is_snapshot_excluded, scan_text, FactoryConfig,
};
use zli_factory_worker::BuildResult;

pub(crate) const MAX_BUILD_FILE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const REVIEW_CHECK_NAME: &str = "zli-factory/review";
pub(crate) const VERIFY_CHECK_NAME: &str = "zli-factory/verify";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CandidateFile {
    pub path: String,
    pub status: String,
    pub content: Option<Vec<u8>>,
    pub base_content: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReviewEvidence<'a> {
    pub worker_id: &'a str,
    pub verdict: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct VerifyEvidence<'a> {
    pub worker_id: &'a str,
    pub verdict: &'a str,
}

/// build 提出時の事前ゲート。空なら通過。
pub(crate) fn validate_candidate(
    config: &FactoryConfig,
    task_type: &str,
    result: &BuildResult,
    files: &[CandidateFile],
    secrets: &[String],
) -> Vec<String> {
    let mut reasons = Vec::new();
    if result.summary.trim().is_empty() {
        reasons.push("build result summary is empty".to_string());
    }
    if result.summary.chars().count() > 4000 {
        reasons.push("build result summary is too long".to_string());
    }
    if files.is_empty() {
        reasons.push("no file changes".to_string());
    }
    if config.auto_merge.allow_paths.is_empty() {
        reasons.push("base policy has no allowed paths".to_string());
    }
    if !config
        .auto_merge
        .allowed_task_types
        .iter()
        .any(|allowed| allowed == task_type)
    {
        reasons.push(format!(
            "task type {task_type:?} is not allowed by base policy"
        ));
    }
    let max_files = config.limits.max_changed_files;
    if files.len() as u64 > max_files {
        reasons.push(format!(
            "too many changed files: {} > {max_files}",
            files.len()
        ));
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut total_bytes = 0usize;
    for file in files {
        if !seen.insert(file.path.clone()) {
            reasons.push(format!("duplicate changed path: {}", file.path));
            continue;
        }
        if !is_safe_repo_path(&file.path) {
            reasons.push(format!("unsafe changed path: {}", file.path));
            continue;
        }
        match file.status.as_str() {
            "A" | "M" => {
                if file.content.is_none() {
                    reasons.push(format!("missing content for changed path: {}", file.path));
                }
            }
            "D" => {
                if file.content.is_some() {
                    reasons.push(format!(
                        "unexpected content for deleted path: {}",
                        file.path
                    ));
                }
            }
            other => {
                reasons.push(format!("invalid change status for {}: {other}", file.path));
                continue;
            }
        }
        if is_protected_path(&file.path, &config.protected_paths) {
            reasons.push(format!("protected path: {}", file.path));
        }
        if !is_allowed_path(&file.path, &config.auto_merge.allow_paths) {
            reasons.push(format!("path is outside allowed paths: {}", file.path));
        }
        if is_snapshot_excluded(&file.path, &config.snapshot.exclude_paths) {
            reasons.push(format!(
                "path is excluded by snapshot policy: {}",
                file.path
            ));
        }
        if let Some(content) = &file.content {
            total_bytes = total_bytes.saturating_add(content.len());
            let exceeds_build_limit = content.len() > MAX_BUILD_FILE_BYTES;
            if exceeds_build_limit {
                reasons.push(format!("file is too large: {}", file.path));
            }
            if content.len() as u64 > config.snapshot.max_file_bytes {
                reasons.push(format!(
                    "file exceeds snapshot max_file_bytes: {}",
                    file.path
                ));
            }
            if exceeds_build_limit {
                continue;
            }
            if let Ok(text) = std::str::from_utf8(content) {
                let hits = if file.status == "M" {
                    match file
                        .base_content
                        .as_deref()
                        .and_then(|base| std::str::from_utf8(base).ok())
                    {
                        Some(base_text) => {
                            let existing: std::collections::BTreeSet<&str> =
                                base_text.lines().collect();
                            let added = text
                                .lines()
                                .filter(|line| !existing.contains(line))
                                .collect::<Vec<_>>()
                                .join("\n");
                            scan_text(&added, secrets)
                        }
                        None => scan_text(text, secrets),
                    }
                } else {
                    scan_text(text, secrets)
                };
                if !hits.is_empty() {
                    reasons.push(format!(
                        "secret detected in {}: {}",
                        file.path,
                        hits.join(",")
                    ));
                }
            } else {
                reasons.push(format!("file is not valid UTF-8: {}", file.path));
            }
        }
    }
    // 合計サイズは補助的な上限。個別上限とファイル数で極端な入力を防ぐ。
    let max_total = MAX_BUILD_FILE_BYTES.saturating_mul(max_files.max(1) as usize);
    if total_bytes > max_total {
        reasons.push(format!("total change size exceeds limit: {total_bytes}"));
    }
    reasons
}

/// auto-merge 適格性の判定。空の理由リストなら適格。
pub(crate) fn evaluate_auto_merge(
    config: &FactoryConfig,
    task_type: &str,
    approved: bool,
    builder_worker_id: &str,
    review: Option<ReviewEvidence<'_>>,
    verify: Option<VerifyEvidence<'_>>,
    snapshot: &ForgeReview,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if !approved {
        reasons.push("task is not approved".to_string());
    }
    if !config.auto_merge.enabled {
        reasons.push("auto_merge is disabled by base policy".to_string());
    }
    if config.auto_merge.allow_paths.is_empty() {
        reasons.push("base policy has no allowed paths".to_string());
    }
    if !config
        .auto_merge
        .allowed_task_types
        .iter()
        .any(|allowed| allowed == task_type)
    {
        reasons.push(format!(
            "task type {task_type:?} is not allowed by base policy"
        ));
    }
    if config.auto_merge.required_checks.is_empty() {
        reasons.push("base policy has no required checks".to_string());
    }

    if snapshot.changed_files.is_empty() {
        reasons.push("pull request has no changed files".to_string());
    }
    let max_files = config.limits.max_changed_files;
    if snapshot.changed_files.len() as u64 > max_files {
        reasons.push(format!(
            "too many changed files: {} > {max_files}",
            snapshot.changed_files.len()
        ));
    }

    for file in &snapshot.changed_files {
        for path in std::iter::once(&file.path).chain(file.old_path.iter()) {
            if is_protected_path(path, &config.protected_paths) {
                reasons.push(format!("protected path: {path}"));
            }
            if !is_allowed_path(path, &config.auto_merge.allow_paths) {
                reasons.push(format!("path is outside allowed paths: {path}"));
            }
            if is_snapshot_excluded(path, &config.snapshot.exclude_paths) {
                reasons.push(format!("path is excluded by snapshot policy: {path}"));
            }
        }
    }

    let repo_file = |path: &str| {
        snapshot
            .repo_files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.content.as_slice())
    };
    for file in &snapshot.changed_files {
        if file.status == "D" {
            continue;
        }
        if let Some(content) = repo_file(&file.path) {
            if let Ok(text) = std::str::from_utf8(content) {
                let hits = scan_text(text, &[]);
                if !hits.is_empty() {
                    reasons.push(format!(
                        "secret detected in {}: {}",
                        file.path,
                        hits.join(",")
                    ));
                }
            }
        }
    }

    let check_success = |name: &str| {
        snapshot.ci_status.checks.iter().any(|check| {
            check.name == name
                && check.status == "completed"
                && check.conclusion.as_deref() == Some("success")
        })
    };
    if !check_success(REVIEW_CHECK_NAME) {
        reasons.push(format!(
            "required check is not successful: {REVIEW_CHECK_NAME}"
        ));
    }
    for required in &config.auto_merge.required_checks {
        if required == REVIEW_CHECK_NAME {
            continue;
        }
        if required == VERIFY_CHECK_NAME && config.checks.verify.required {
            continue;
        }
        if !check_success(required) {
            reasons.push(format!("required check is not successful: {required}"));
        }
    }

    match review {
        None => reasons.push("independent review is not recorded".to_string()),
        Some(evidence) => {
            if evidence.worker_id == builder_worker_id {
                reasons.push("reviewer must be a different worker from builder".to_string());
            }
            if evidence.verdict != "pass" {
                reasons.push(format!("review verdict is {}", evidence.verdict));
            }
        }
    }
    if config.checks.verify.required {
        match verify {
            None => reasons.push("independent verify is not recorded".to_string()),
            Some(evidence) => {
                if evidence.worker_id == builder_worker_id {
                    reasons
                        .push("verify worker must be a different worker from builder".to_string());
                }
                if evidence.verdict != "pass" {
                    reasons.push(format!("verify verdict is {}", evidence.verdict));
                }
            }
        }
    }
    reasons.sort();
    reasons.dedup();
    reasons
}

fn is_safe_repo_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ForgeReview;
    use zli_factory_core::ChangedFile;
    use zli_factory_worker::{CiCheck, CiState, CiStatus, TaskFile};

    fn config() -> FactoryConfig {
        FactoryConfig::from_slice(
            br#"{
                "version": 1,
                "agents": {"review": true, "build": true},
                "auto_merge": {
                    "enabled": true,
                    "allow_paths": ["crates/**", "docs/**", "README.md"],
                    "allowed_task_types": ["code", "docs", "tests"],
                    "required_checks": ["ci"]
                },
                "limits": {"max_changed_files": 2}
            }"#,
        )
        .unwrap()
    }

    fn result() -> BuildResult {
        BuildResult {
            summary: "implemented".to_string(),
        }
    }

    fn candidate(path: &str, content: &str) -> CandidateFile {
        CandidateFile {
            path: path.to_string(),
            status: "M".to_string(),
            content: Some(content.as_bytes().to_vec()),
            base_content: None,
        }
    }

    fn snapshot() -> ForgeReview {
        ForgeReview {
            repo: "Zli-UoA/zli-factory".to_string(),
            pull_request: 10,
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            merge_base_sha: "a".repeat(40),
            changed_files: vec![ChangedFile {
                status: "M".to_string(),
                path: "crates/control-plane/src/lib.rs".to_string(),
                old_path: None,
            }],
            raw_diff: Vec::new(),
            policy_files: Vec::new(),
            repo_files: vec![TaskFile {
                path: "crates/control-plane/src/lib.rs".to_string(),
                content: b"pub fn ok() {}\n".to_vec(),
            }],
            ci_status: CiStatus {
                state: CiState::Success,
                checks: vec![
                    CiCheck {
                        name: "ci".to_string(),
                        status: "completed".to_string(),
                        conclusion: Some("success".to_string()),
                    },
                    CiCheck {
                        name: "zli-factory/review".to_string(),
                        status: "completed".to_string(),
                        conclusion: Some("success".to_string()),
                    },
                ],
            },
        }
    }

    #[test]
    fn candidate_gate_accepts_allowed_changes_and_rejects_unsafe_ones() {
        let ok = validate_candidate(
            &config(),
            "code",
            &result(),
            &[candidate(
                "crates/control-plane/src/lib.rs",
                "pub fn ok() {}\n",
            )],
            &[],
        );
        assert!(ok.is_empty(), "{ok:?}");

        let protected = validate_candidate(
            &config(),
            "code",
            &result(),
            &[candidate("AGENTS.md", "changed\n")],
            &[],
        );
        assert!(protected
            .iter()
            .any(|reason| reason.contains("protected path")));
        assert!(protected
            .iter()
            .any(|reason| reason.contains("outside allowed paths")));

        let outside = validate_candidate(
            &config(),
            "code",
            &result(),
            &[
                candidate("crates/foo.rs", "pub fn x() {}\n"),
                candidate("crates/bar.rs", "x"),
                candidate("crates/baz.rs", "y"),
            ],
            &[],
        );
        assert!(outside
            .iter()
            .any(|reason| reason.contains("too many changed files")));

        let secret_value = format!("ghp_{}", "A".repeat(36));
        let secret = validate_candidate(
            &config(),
            "code",
            &result(),
            &[candidate(
                "crates/foo.rs",
                &format!("token {secret_value}\n"),
            )],
            &[],
        );
        assert!(secret
            .iter()
            .any(|reason| reason.contains("secret detected")));
        assert!(!secret.join(";").contains(&secret_value));
        assert!(!secret.join(";").contains("ghp_"));

        // 既存のテストフィクスチャに含まれる Secret 風文字列は、変更行でなければ検出しない。
        let fixture_line = format!("const FAKE: &str = \"ghp_{}\";\n", "A".repeat(36));
        let mut existing = candidate(
            "crates/foo.rs",
            &format!("{fixture_line}pub fn ok() {{}}\n"),
        );
        existing.base_content = Some(fixture_line.clone().into_bytes());
        assert!(validate_candidate(&config(), "code", &result(), &[existing], &[]).is_empty());

        let mut introduced = candidate(
            "crates/foo.rs",
            &format!("pub fn ok() {{}}\n{fixture_line}"),
        );
        introduced.base_content = Some(b"pub fn ok() {}\n".to_vec());
        assert!(
            validate_candidate(&config(), "code", &result(), &[introduced], &[])
                .iter()
                .any(|reason| reason.contains("secret detected"))
        );

        let task_type = validate_candidate(
            &config(),
            "refactor",
            &result(),
            &[candidate("crates/foo.rs", "x\n")],
            &[],
        );
        assert!(task_type
            .iter()
            .any(|reason| reason.contains("not allowed")));

        let worker_token = "poc-worker-token-value";
        let known = validate_candidate(
            &config(),
            "code",
            &result(),
            &[candidate(
                "crates/foo.rs",
                &format!("const TOKEN: &str = \"{worker_token}\";\n"),
            )],
            &[worker_token.to_string()],
        );
        assert!(known
            .iter()
            .any(|reason| reason.contains("secret detected")));
        assert!(!known.join(";").contains(worker_token));
    }

    #[test]
    fn candidate_gate_rejects_snapshot_excluded_paths_and_oversized_files() {
        let cfg = FactoryConfig::from_slice(
            br#"{
                "version": 1,
                "agents": {"review": true, "build": true},
                "auto_merge": {
                    "enabled": true,
                    "allow_paths": ["crates/**", "docs/**"],
                    "allowed_task_types": ["code"],
                    "required_checks": ["ci"]
                },
                "limits": {"max_changed_files": 2},
                "snapshot": {
                    "exclude_paths": ["docs/images/**"],
                    "max_file_bytes": 16
                }
            }"#,
        )
        .unwrap();

        let excluded = validate_candidate(
            &cfg,
            "code",
            &result(),
            &[candidate("docs/images/photo.png", "x")],
            &[],
        );
        assert!(excluded
            .iter()
            .any(|reason| reason.contains("excluded by snapshot policy")
                && reason.contains("docs/images/photo.png")));

        let oversized = validate_candidate(
            &cfg,
            "code",
            &result(),
            &[candidate("crates/foo.rs", &"x".repeat(17))],
            &[],
        );
        assert!(oversized
            .iter()
            .any(|reason| reason.contains("max_file_bytes")));

        let within = validate_candidate(
            &cfg,
            "code",
            &result(),
            &[candidate("crates/foo.rs", &"x".repeat(16))],
            &[],
        );
        assert!(within.is_empty(), "{within:?}");

        let mut snap = snapshot();
        snap.changed_files = vec![ChangedFile {
            status: "M".to_string(),
            path: "docs/images/photo.png".to_string(),
            old_path: None,
        }];
        let reasons = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(ReviewEvidence {
                worker_id: "reviewer",
                verdict: "pass",
            }),
            None,
            &snap,
        );
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("excluded by snapshot policy")));
    }

    #[test]
    fn auto_merge_gate_requires_all_conditions() {
        let cfg = config();
        let snap = snapshot();
        let evidence = ReviewEvidence {
            worker_id: "reviewer",
            verdict: "pass",
        };
        let ok = evaluate_auto_merge(&cfg, "code", true, "builder", Some(evidence), None, &snap);
        assert!(ok.is_empty(), "{ok:?}");

        let same_owner = ReviewEvidence {
            worker_id: "builder",
            verdict: "pass",
        };
        let reasons =
            evaluate_auto_merge(&cfg, "code", true, "builder", Some(same_owner), None, &snap);
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("different worker")));

        let failed_review = ReviewEvidence {
            worker_id: "reviewer",
            verdict: "changes_required",
        };
        let reasons = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(failed_review),
            None,
            &snap,
        );
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("changes_required")));

        let unapproved =
            evaluate_auto_merge(&cfg, "code", false, "builder", Some(evidence), None, &snap);
        assert!(unapproved
            .iter()
            .any(|reason| reason.contains("not approved")));

        let mut failed_check = snapshot();
        failed_check.ci_status.checks[0].conclusion = Some("failure".to_string());
        let reasons = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(ReviewEvidence {
                worker_id: "reviewer",
                verdict: "pass",
            }),
            None,
            &failed_check,
        );
        assert!(reasons.iter().any(|reason| reason.contains("ci")));

        let mut protected = snapshot();
        protected.changed_files.push(ChangedFile {
            status: "M".to_string(),
            path: ".agents/factory.json".to_string(),
            old_path: None,
        });
        let reasons = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(ReviewEvidence {
                worker_id: "reviewer",
                verdict: "pass",
            }),
            None,
            &protected,
        );
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("protected path")));

        let mut disabled = config();
        disabled.auto_merge.enabled = false;
        let reasons = evaluate_auto_merge(
            &disabled,
            "code",
            true,
            "builder",
            Some(ReviewEvidence {
                worker_id: "reviewer",
                verdict: "pass",
            }),
            None,
            &snap,
        );
        assert!(reasons.iter().any(|reason| reason.contains("disabled")));
    }

    #[test]
    fn auto_merge_gate_requires_verify_only_when_policy_requires_it() {
        let cfg = FactoryConfig::from_slice(
            br#"{
                "version": 1,
                "agents": {"review": true, "build": true},
                "auto_merge": {
                    "enabled": true,
                    "allow_paths": ["crates/**"],
                    "allowed_task_types": ["code"],
                    "required_checks": ["ci", "zli-factory/verify"]
                },
                "checks": {"verify": {"required": true}}
            }"#,
        )
        .unwrap();
        let snap = snapshot();
        let review = ReviewEvidence {
            worker_id: "reviewer",
            verdict: "pass",
        };

        let missing = evaluate_auto_merge(&cfg, "code", true, "builder", Some(review), None, &snap);
        assert!(missing
            .iter()
            .any(|reason| reason.contains("verify") && reason.contains("not recorded")));

        let same_worker = VerifyEvidence {
            worker_id: "builder",
            verdict: "pass",
        };
        let reasons = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(review),
            Some(same_worker),
            &snap,
        );
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("verify") && reason.contains("different worker")));

        let changes = VerifyEvidence {
            worker_id: "verifier",
            verdict: "changes_required",
        };
        let reasons = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(review),
            Some(changes),
            &snap,
        );
        assert!(reasons
            .iter()
            .any(|reason| reason.contains("verify verdict is changes_required")));

        let pass = VerifyEvidence {
            worker_id: "verifier",
            verdict: "pass",
        };
        let ok = evaluate_auto_merge(
            &cfg,
            "code",
            true,
            "builder",
            Some(review),
            Some(pass),
            &snap,
        );
        assert!(ok.is_empty(), "{ok:?}");

        // required=false なら verify が未記録でも理由にならない
        let not_required = config();
        let reasons = evaluate_auto_merge(
            &not_required,
            "code",
            true,
            "builder",
            Some(review),
            None,
            &snap,
        );
        assert!(reasons.is_empty(), "{reasons:?}");
    }
}
