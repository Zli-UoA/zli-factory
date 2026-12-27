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

#[derive(Debug, Clone, Default, Deserialize)]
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
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checks {
    #[serde(default)]
    pub review: ReviewCheck,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCheck {
    #[serde(default)]
    pub require_strong_tier: bool,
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
    #[error("review is disabled by base .agents/factory.json")]
    ReviewDisabled,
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
}
