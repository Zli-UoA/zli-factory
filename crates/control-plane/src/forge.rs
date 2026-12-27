use crate::publication::ReviewPublication;
use serde::{Deserialize, Serialize};
use std::fmt;
use zli_factory_core::ChangedFile;
use zli_factory_worker::{CiStatus, TaskFile};

#[derive(Debug, Clone)]
pub struct ForgeReview {
    pub repo: String,
    pub pull_request: u64,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub changed_files: Vec<ChangedFile>,
    pub raw_diff: Vec<u8>,
    pub policy_files: Vec<TaskFile>,
    pub repo_files: Vec<TaskFile>,
    pub ci_status: CiStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedReview {
    pub check_run_id: String,
    pub comment_id: Option<String>,
}

/// スイープが判定する CI check の状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepCheck {
    /// GitHub の `name` / `context`。
    pub name: String,
    /// GitHub の `status`（`queued` / `in_progress` / `completed` など）。
    pub status: String,
    /// GitHub の `conclusion`（`success` / `failure` / `timed_out` など）。
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepPullRequest {
    pub number: u64,
    pub title: String,
    pub author: String,
    pub draft: bool,
    /// 最終更新時刻（Unix 秒）。
    pub updated_at: u64,
    pub head_sha: String,
    pub checks: Vec<SweepCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepIssueComment {
    pub id: u64,
    pub author: String,
    pub body: String,
    /// 作成時刻（Unix 秒）。
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    /// `open` / `closed`。
    pub state: String,
    pub author: String,
    pub assignees: Vec<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub comments: Vec<SweepIssueComment>,
}

/// スイープ 1 回分の判定材料。LLM や制御盤の推測を含めず、GitHub から取得した事実だけを持つ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepSnapshot {
    pub repo: String,
    pub default_branch: String,
    pub main_sha: String,
    pub main_checks: Vec<SweepCheck>,
    pub pull_requests: Vec<SweepPullRequest>,
    /// open / closed を問わない issue（PR は含めない）。人間のクローズとコメントを尊重するために使う。
    pub issues: Vec<SweepIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSweepIssue {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedSweepIssue {
    pub number: u64,
    pub author: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedSweepComment {
    pub id: u64,
    pub author: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeError(pub String);

impl fmt::Display for ForgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForgeError {}

pub trait Forge: Send + Sync {
    fn fetch_review(&self, repo: &str, pull_request: u64) -> Result<ForgeReview, ForgeError>;

    fn post_review(
        &self,
        repo: &str,
        pull_request: u64,
        head_sha: &str,
        publication: &ReviewPublication,
    ) -> Result<PostedReview, ForgeError>;

    /// スイープ用に、default branch / open PR / issue（open・closed 両方）を取得する。
    fn fetch_sweep_snapshot(&self, repo: &str) -> Result<SweepSnapshot, ForgeError>;

    /// issue を新規作成する。PR へのコメントやレビューは作らない。
    fn create_issue(
        &self,
        repo: &str,
        issue: &NewSweepIssue,
    ) -> Result<CreatedSweepIssue, ForgeError>;

    /// issue にコメントを追加する。PR へのコメントは作らない。
    fn comment_issue(
        &self,
        repo: &str,
        issue_number: u64,
        body: &str,
    ) -> Result<CreatedSweepComment, ForgeError>;
}
