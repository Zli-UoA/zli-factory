use serde::{Deserialize, Serialize};

/// PR head の CI 状態の要約。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Success,
    Failure,
    Pending,
    None,
    #[default]
    Unknown,
}

impl CiState {
    pub fn as_str(self) -> &'static str {
        match self {
            CiState::Success => "success",
            CiState::Failure => "failure",
            CiState::Pending => "pending",
            CiState::None => "none",
            CiState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiCheck {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

/// GitHub の check run などから作る CI 状態。スイープと review で共用する。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiStatus {
    pub state: CiState,
    pub checks: Vec<CiCheck>,
}

impl Default for CiStatus {
    fn default() -> Self {
        Self::unknown()
    }
}

impl CiStatus {
    pub fn unknown() -> Self {
        Self {
            state: CiState::Unknown,
            checks: Vec::new(),
        }
    }

    pub fn from_checks(checks: Vec<CiCheck>) -> Self {
        let state = if checks.is_empty() {
            CiState::None
        } else if checks.iter().any(|check| check_failed(check)) {
            CiState::Failure
        } else if checks.iter().any(|check| check.status != "completed") {
            CiState::Pending
        } else {
            CiState::Success
        };
        Self { state, checks }
    }
}

fn check_failed(check: &CiCheck) -> bool {
    check.status == "completed"
        && matches!(
            check.conclusion.as_deref(),
            Some(
                "failure"
                    | "timed_out"
                    | "cancelled"
                    | "action_required"
                    | "startup_failure"
                    | "stale"
            )
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(status: &str, conclusion: Option<&str>) -> CiCheck {
        CiCheck {
            name: "ci".to_string(),
            status: status.to_string(),
            conclusion: conclusion.map(str::to_string),
        }
    }

    #[test]
    fn summarizes_ci_state_with_failure_taking_priority() {
        assert_eq!(CiStatus::from_checks(Vec::new()).state, CiState::None);
        assert_eq!(
            CiStatus::from_checks(vec![check("completed", Some("success"))]).state,
            CiState::Success
        );
        assert_eq!(
            CiStatus::from_checks(vec![check("completed", Some("skipped"))]).state,
            CiState::Success
        );
        assert_eq!(
            CiStatus::from_checks(vec![check("in_progress", None)]).state,
            CiState::Pending
        );
        assert_eq!(
            CiStatus::from_checks(vec![
                check("in_progress", None),
                check("completed", Some("failure")),
            ])
            .state,
            CiState::Failure
        );
        assert_eq!(
            CiStatus::from_checks(vec![check("completed", Some("cancelled"))]).state,
            CiState::Failure
        );
    }
}
