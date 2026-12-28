//! リポジトリの base ポリシー設定（`.agents/factory.json`）の読み取り。

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactoryConfig {
    pub version: u32,
    #[serde(default)]
    pub agents: Agents,
    #[serde(default)]
    pub workers: Workers,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub auto_merge: AutoMerge,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub checks: Checks,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agents {
    #[serde(default)]
    pub review: bool,
    #[serde(default)]
    pub sweep: bool,
    #[serde(default)]
    pub triage: bool,
    #[serde(default)]
    pub plan: bool,
    #[serde(default)]
    pub build: bool,
    #[serde(default)]
    pub fix: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workers {
    #[serde(default)]
    pub allowed_owners: Vec<String>,
    #[serde(default)]
    pub allowed_agents: Vec<String>,
    #[serde(default)]
    pub allowed_tiers: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoMerge {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allow_paths: Vec<String>,
    #[serde(default)]
    pub allowed_task_types: Vec<String>,
    #[serde(default)]
    pub required_checks: Vec<String>,
}

const fn default_max_changed_files() -> u64 {
    20
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default)]
    pub task_timeout_minutes: u64,
    #[serde(default)]
    pub max_attempts: u64,
    #[serde(default)]
    pub max_fix_rounds: u64,
    #[serde(default)]
    pub max_tasks_per_worker_per_day: u64,
    #[serde(default)]
    pub max_concurrent_tasks_per_worker: u64,
    #[serde(default = "default_max_changed_files")]
    pub max_changed_files: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            task_timeout_minutes: 0,
            max_attempts: 0,
            max_fix_rounds: 0,
            max_tasks_per_worker_per_day: 0,
            max_concurrent_tasks_per_worker: 0,
            max_changed_files: default_max_changed_files(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checks {
    #[serde(default)]
    pub review: ReviewCheck,
    #[serde(default)]
    pub verify: VerifyCheck,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCheck {
    #[serde(default)]
    pub require_strong_tier: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyCheck {
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyStatus {
    /// base に `.agents/factory.json` がない。ローカルの明示実行では許可する。
    Absent,
    /// base のポリシーで review が有効。
    Enabled,
}

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("invalid .agents/factory.json: {0}")]
    Invalid(String),
    #[error("unsupported .agents/factory.json version: {0}")]
    UnsupportedVersion(u32),
    #[error(".agents/factory.json is required")]
    ConfigMissing,
    #[error("review is disabled by base .agents/factory.json")]
    ReviewDisabled,
    #[error("build is disabled by base .agents/factory.json")]
    BuildDisabled,
    #[error("plan is disabled by base .agents/factory.json")]
    PlanDisabled,
    #[error("auto_merge is disabled by base .agents/factory.json")]
    AutoMergeDisabled,
}

impl FactoryConfig {
    pub fn from_slice(raw: &[u8]) -> Result<Self, PolicyError> {
        let config: FactoryConfig =
            serde_json::from_slice(raw).map_err(|err| PolicyError::Invalid(err.to_string()))?;
        if config.version != 1 {
            return Err(PolicyError::UnsupportedVersion(config.version));
        }
        Ok(config)
    }
}

/// base から取得した設定を検証し、review を実行してよいか返す。
///
/// 設定があるのに不正・未知フィールド・型違い・review 無効なら fail closed。
pub fn validate_review_config(raw: Option<&[u8]>) -> Result<PolicyStatus, PolicyError> {
    let Some(raw) = raw else {
        return Ok(PolicyStatus::Absent);
    };
    let config = FactoryConfig::from_slice(raw)?;
    if !config.agents.review {
        return Err(PolicyError::ReviewDisabled);
    }
    Ok(PolicyStatus::Enabled)
}

/// base から取得した設定を検証し、build を実行してよいか返す。
///
/// 設定が必須。不正・未知フィールド・バージョン違い・build 無効なら fail closed。
pub fn validate_build_config(raw: Option<&[u8]>) -> Result<FactoryConfig, PolicyError> {
    let Some(raw) = raw else {
        return Err(PolicyError::ConfigMissing);
    };
    let config = FactoryConfig::from_slice(raw)?;
    if !config.agents.build {
        return Err(PolicyError::BuildDisabled);
    }
    Ok(config)
}

/// base から取得した設定を検証し、plan を実行してよいか返す。
///
/// 設定が必須。不正・未知フィールド・バージョン違い・plan 無効なら fail closed。
pub fn validate_plan_config(raw: Option<&[u8]>) -> Result<FactoryConfig, PolicyError> {
    let Some(raw) = raw else {
        return Err(PolicyError::ConfigMissing);
    };
    let config = FactoryConfig::from_slice(raw)?;
    if !config.agents.plan {
        return Err(PolicyError::PlanDisabled);
    }
    Ok(config)
}

/// base から取得した設定を検証し、auto-merge を実行してよいか返す。
///
/// 設定が必須。不正・未知フィールド・バージョン違い・auto_merge 無効なら fail closed。
pub fn validate_auto_merge_config(raw: Option<&[u8]>) -> Result<FactoryConfig, PolicyError> {
    let Some(raw) = raw else {
        return Err(PolicyError::ConfigMissing);
    };
    let config = FactoryConfig::from_slice(raw)?;
    if !config.auto_merge.enabled {
        return Err(PolicyError::AutoMergeDisabled);
    }
    Ok(config)
}

const BUILTIN_PROTECTED_PATHS: &[&str] = &[
    ".agents/factory.json",
    ".agents/**",
    ".github/**",
    "AGENTS.md",
    "docs/code-review-policy.md",
    "automerge-gate",
    "automerge-gate/**",
    "plugins/**",
];

/// パスが glob パターンに一致するか判定する。
///
/// パスを `/` 区切りとして扱い、`**` は `/` を含む任意の文字列、`*` は `/` 以外の
/// 任意文字列、`?` は `/` 以外の 1 文字にマッチする。それ以外はリテラル。
pub fn path_matches_glob(path: &str, pattern: &str) -> bool {
    let path: Vec<char> = path.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let mut memo = vec![vec![None; path.len() + 1]; pattern.len() + 1];
    glob_match(&path, &pattern, 0, 0, &mut memo)
}

fn glob_match(
    path: &[char],
    pattern: &[char],
    pi: usize,
    si: usize,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(cached) = memo[pi][si] {
        return cached;
    }
    let matched = if pi == pattern.len() {
        si == path.len()
    } else if pattern[pi] == '*' {
        if pi + 1 < pattern.len() && pattern[pi + 1] == '*' {
            glob_match(path, pattern, pi + 2, si, memo)
                || (si < path.len() && glob_match(path, pattern, pi, si + 1, memo))
        } else {
            glob_match(path, pattern, pi + 1, si, memo)
                || (si < path.len()
                    && path[si] != '/'
                    && glob_match(path, pattern, pi, si + 1, memo))
        }
    } else if pattern[pi] == '?' {
        si < path.len() && path[si] != '/' && glob_match(path, pattern, pi + 1, si + 1, memo)
    } else {
        si < path.len()
            && path[si] == pattern[pi]
            && glob_match(path, pattern, pi + 1, si + 1, memo)
    };
    memo[pi][si] = Some(matched);
    matched
}

fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.split('/').any(|segment| segment == "..")
}

/// パスが保護パス（組み込み + 追加設定）に一致するか判定する。
pub fn is_protected_path(path: &str, extra_protected: &[String]) -> bool {
    if !is_safe_relative_path(path) {
        return false;
    }
    BUILTIN_PROTECTED_PATHS
        .iter()
        .any(|pattern| path_matches_glob(path, pattern))
        || extra_protected
            .iter()
            .any(|pattern| path_matches_glob(path, pattern))
}

/// パスが auto-merge の許可パスに一致するか判定する。
///
/// 許可パターンが空なら常に false。
pub fn is_allowed_path(path: &str, allow_paths: &[String]) -> bool {
    if !is_safe_relative_path(path) || allow_paths.is_empty() {
        return false;
    }
    allow_paths
        .iter()
        .any(|pattern| path_matches_glob(path, pattern))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRAFT: &str = include_str!("../../../drafts/zoo2/.agents/factory.json");

    #[test]
    fn draft_policy_is_valid_and_enables_review() {
        assert_eq!(
            validate_review_config(Some(DRAFT.as_bytes())).unwrap(),
            PolicyStatus::Enabled
        );
    }

    #[test]
    fn absent_config_is_allowed_for_explicit_local_review() {
        assert_eq!(validate_review_config(None).unwrap(), PolicyStatus::Absent);
    }

    #[test]
    fn invalid_unknown_or_disabled_config_fails_closed() {
        assert!(matches!(
            validate_review_config(Some(b"{")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_review_config(Some(br#"{"version":1,"agents":{"review":true},"extra":1}"#)),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_review_config(Some(
                br#"{"version":1,"agents":{"review":true,"other":true}}"#
            )),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_review_config(Some(br#"{"version":1,"agents":{"review":"yes"}}"#)),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_review_config(Some(br#"{"version":2,"agents":{"review":true}}"#)),
            Err(PolicyError::UnsupportedVersion(2))
        ));
        assert!(matches!(
            validate_review_config(Some(br#"{"version":1,"agents":{"review":false}}"#)),
            Err(PolicyError::ReviewDisabled)
        ));
        assert!(matches!(
            validate_review_config(Some(br#"{"version":1}"#)),
            Err(PolicyError::ReviewDisabled)
        ));
    }

    #[test]
    fn draft_policy_validates_and_limits_default_to_20_changed_files() {
        let config = FactoryConfig::from_slice(DRAFT.as_bytes()).unwrap();
        assert_eq!(config.limits.max_changed_files, 20);
        assert!(matches!(
            validate_build_config(Some(DRAFT.as_bytes())),
            Err(PolicyError::BuildDisabled)
        ));
    }

    #[test]
    fn validate_build_config_fails_closed() {
        assert!(matches!(
            validate_build_config(None),
            Err(PolicyError::ConfigMissing)
        ));
        assert!(matches!(
            validate_build_config(Some(b"{")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_build_config(Some(br#"{"version":1,"unknown":true}"#)),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_build_config(Some(br#"{"version":2,"agents":{"build":true}}"#)),
            Err(PolicyError::UnsupportedVersion(2))
        ));
        assert!(matches!(
            validate_build_config(Some(br#"{"version":1}"#)),
            Err(PolicyError::BuildDisabled)
        ));
        assert!(matches!(
            validate_build_config(Some(br#"{"version":1,"agents":{"build":false}}"#)),
            Err(PolicyError::BuildDisabled)
        ));
    }

    #[test]
    fn validate_build_config_returns_config_when_enabled() {
        let config =
            validate_build_config(Some(br#"{"version":1,"agents":{"build":true}}"#)).unwrap();
        assert!(config.agents.build);
        assert_eq!(config.limits.max_changed_files, 20);
    }

    #[test]
    fn validate_plan_config_fails_closed() {
        assert!(matches!(
            validate_plan_config(None),
            Err(PolicyError::ConfigMissing)
        ));
        assert!(matches!(
            validate_plan_config(Some(b"{")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            validate_plan_config(Some(br#"{"version":1}"#)),
            Err(PolicyError::PlanDisabled)
        ));
        assert!(matches!(
            validate_plan_config(Some(br#"{"version":1,"agents":{"plan":false}}"#)),
            Err(PolicyError::PlanDisabled)
        ));
        let config =
            validate_plan_config(Some(br#"{"version":1,"agents":{"plan":true}}"#)).unwrap();
        assert!(config.agents.plan);
    }

    #[test]
    fn validate_auto_merge_config_fails_closed() {
        assert!(matches!(
            validate_auto_merge_config(None),
            Err(PolicyError::ConfigMissing)
        ));
        assert!(matches!(
            validate_auto_merge_config(Some(br#"{"version":1}"#)),
            Err(PolicyError::AutoMergeDisabled)
        ));
        let config = validate_auto_merge_config(Some(
            br#"{"version":1,"auto_merge":{"enabled":true,"allow_paths":["docs/**"]}}"#,
        ))
        .unwrap();
        assert!(config.auto_merge.enabled);
    }

    #[test]
    fn limits_default_and_explicit_max_changed_files() {
        assert_eq!(Limits::default().max_changed_files, 20);
        let default_config = FactoryConfig::from_slice(br#"{"version":1}"#).unwrap();
        assert_eq!(default_config.limits.max_changed_files, 20);
        let explicit = FactoryConfig::from_slice(
            br#"{"version":1,"limits":{"max_changed_files":7,"max_attempts":3}}"#,
        )
        .unwrap();
        assert_eq!(explicit.limits.max_changed_files, 7);
        assert_eq!(explicit.limits.max_attempts, 3);
    }

    #[test]
    fn checks_verify_defaults_to_false_and_can_be_enabled() {
        let default_config = FactoryConfig::from_slice(br#"{"version":1}"#).unwrap();
        assert!(!default_config.checks.verify.required);

        let enabled =
            FactoryConfig::from_slice(br#"{"version":1,"checks":{"verify":{"required":true}}}"#)
                .unwrap();
        assert!(enabled.checks.verify.required);

        assert!(matches!(
            FactoryConfig::from_slice(br#"{"version":1,"checks":{"verify":{"required":"yes"}}}"#),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            FactoryConfig::from_slice(br#"{"version":1,"checks":{"verify":{"other":true}}}"#),
            Err(PolicyError::Invalid(_))
        ));
    }

    #[test]
    fn glob_matches_double_star_star_question_and_literals() {
        assert!(path_matches_glob("docs/a.md", "docs/**"));
        assert!(path_matches_glob("docs/x/y.md", "docs/**"));
        assert!(path_matches_glob("docs/a.md", "docs/*"));
        assert!(!path_matches_glob("docs/x/y.md", "docs/*"));
        assert!(path_matches_glob("crates/a.rs", "crates/*.rs"));
        assert!(!path_matches_glob("crates/sub/a.rs", "crates/*.rs"));
        assert!(path_matches_glob("README.md", "README.md"));
        assert!(!path_matches_glob("README.md.bak", "README.md"));
        assert!(path_matches_glob("a1.rs", "a?.rs"));
        assert!(!path_matches_glob("a/.rs", "a?.rs"));
        assert!(!path_matches_glob("a.rs", "a?.rs"));
        assert!(!path_matches_glob("docs/a.md", "docs/*.rs"));
        assert!(path_matches_glob("a/b/c", "a/**/c"));
        assert!(path_matches_glob("a/x/y/c", "a/**/c"));
    }

    #[test]
    fn protected_paths_cover_builtin_and_extra_patterns() {
        let extras = vec!["docs/query-design.md".to_string(), "infra/**".to_string()];
        for path in [
            ".agents/factory.json",
            ".agents/sub/config.json",
            ".github/workflows/ci.yml",
            "AGENTS.md",
            "docs/code-review-policy.md",
            "automerge-gate",
            "automerge-gate/check.sh",
            "plugins/example/main.rs",
            "docs/query-design.md",
            "infra/prod/main.tf",
        ] {
            assert!(
                is_protected_path(path, &extras),
                "{path} should be protected"
            );
        }
        for path in ["docs/guide.md", "README.md", "crates/core/src/lib.rs"] {
            assert!(
                !is_protected_path(path, &extras),
                "{path} should not be protected"
            );
        }
        assert!(!is_protected_path("", &extras));
        assert!(!is_protected_path("/AGENTS.md", &extras));
        assert!(!is_protected_path("docs/../AGENTS.md", &extras));
    }

    #[test]
    fn allowed_paths_require_non_empty_allow_list_and_match_any_pattern() {
        assert!(!is_allowed_path("docs/a.md", &[]));
        let allow = vec!["docs/**".to_string(), "crates/core/tests/*.rs".to_string()];
        assert!(is_allowed_path("docs/a.md", &allow));
        assert!(is_allowed_path("docs/x/y.md", &allow));
        assert!(is_allowed_path("crates/core/tests/foo.rs", &allow));
        assert!(!is_allowed_path("crates/core/tests/sub/foo.rs", &allow));
        assert!(!is_allowed_path("crates/core/src/lib.rs", &allow));
        assert!(!is_allowed_path("", &allow));
        assert!(!is_allowed_path("/docs/a.md", &allow));
        assert!(!is_allowed_path("docs/../secret.md", &allow));
    }
}
