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

/// open な Issue をラベルで取得したときの項目。PR は含めない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    /// `open` / `closed`。
    pub state: String,
    pub labels: Vec<String>,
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

/// クローズ済み PR のうち revert 検出に使う最小限の情報。
/// 取得直後に解析し、タイトルや本文は状態へ保存しない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedPullRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    /// PR がマージ済みか。
    pub merged: bool,
    pub merge_commit_sha: Option<String>,
}

/// revert PR から抽出した照合先（元 PR 番号・元 merge SHA）。本文やタイトルは保持しない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RevertTarget {
    pub pull_request: Option<u64>,
    pub commit_sha: Option<String>,
}

/// Revert タイトルや `This reverts commit <sha>` / `Reverts <owner>/<repo>#<n>` から
/// 元 PR 番号・merge SHA を抽出する。照合先が無い通常 PR は None を返す。
pub(crate) fn parse_revert_target(repo: &str, title: &str, body: &str) -> Option<RevertTarget> {
    let trimmed_title = title.trim();
    let lower_title = trimmed_title.to_ascii_lowercase();
    let title_is_revert = lower_title == "revert"
        || lower_title.starts_with("revert ")
        || lower_title.starts_with("revert:");
    let commit_sha = parse_reverts_commit(body);
    let pull_request = parse_reverts_pr(repo, body);
    if !title_is_revert && commit_sha.is_none() {
        return None;
    }
    if commit_sha.is_none() && pull_request.is_none() {
        return None;
    }
    Some(RevertTarget {
        pull_request,
        commit_sha,
    })
}

fn parse_reverts_commit(body: &str) -> Option<String> {
    const NEEDLE: &str = "this reverts commit ";
    let lower = body.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(relative) = lower[search..].find(NEEDLE) {
        let start = search + relative + NEEDLE.len();
        let rest = body.get(start..)?.trim_start();
        let mut token = String::new();
        for ch in rest.chars() {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                token.push(ch.to_ascii_lowercase());
                if token.len() > 128 {
                    token.clear();
                    break;
                }
            } else {
                break;
            }
        }
        if token.len() >= 4 {
            return Some(token);
        }
        search = start;
    }
    None
}

fn parse_reverts_pr(repo: &str, body: &str) -> Option<u64> {
    const NEEDLE: &str = "reverts ";
    let lower = body.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(relative) = lower[search..].find(NEEDLE) {
        let start = search + relative + NEEDLE.len();
        let rest = body.get(start..)?.trim_start();
        let token: String = rest.chars().take_while(|ch| !ch.is_whitespace()).collect();
        let token = token.trim_end_matches(['.', ',', ';', ')', ']']);
        if let Some((repo_part, number_part)) = token.rsplit_once('#') {
            let digits: String = number_part
                .chars()
                .take_while(|ch| ch.is_ascii_digit())
                .collect();
            if let Ok(number) = digits.parse::<u64>() {
                if number > 0 {
                    let repo_part = repo_part.trim();
                    if repo_part.is_empty() || repo_part.eq_ignore_ascii_case(repo) {
                        return Some(number);
                    }
                }
            }
        }
        search = start;
    }
    None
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
pub struct ForgeFileChange {
    pub path: String,
    /// "A" (追加), "M" (変更), "D" (削除)
    pub status: String,
    /// A/M は Some(ファイル内容)、D は None
    pub content: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct BuildBase {
    pub repo: String,
    pub base_branch: String,
    pub base_sha: String,
    pub policy_files: Vec<TaskFile>,
    pub repo_files: Vec<TaskFile>,
}

impl PartialEq for BuildBase {
    fn eq(&self, other: &Self) -> bool {
        self.repo == other.repo
            && self.base_branch == other.base_branch
            && self.base_sha == other.base_sha
            && task_files_equal(&self.policy_files, &other.policy_files)
            && task_files_equal(&self.repo_files, &other.repo_files)
    }
}

impl Eq for BuildBase {}

fn task_files_equal(left: &[TaskFile], right: &[TaskFile]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(left, right)| left.path == right.path && left.content == right.content)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPullRequest {
    pub repo: String,
    pub base_sha: String,
    pub base_branch: String,
    pub branch: String,
    /// 変更ファイル（A/M/D）
    pub changes: Vec<ForgeFileChange>,
    pub title: String,
    pub body: String,
    pub commit_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPullRequest {
    pub number: u64,
    pub node_id: String,
    pub head_sha: String,
    pub branch: String,
    pub html_url: String,
}

/// 既存の PR の head ブランチに新しいコミットを積むための入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePullRequest {
    pub repo: String,
    pub pull_request: u64,
    /// 更新前の PR head SHA。この SHA と現在の PR head が一致するときだけ更新する。
    pub parent_sha: String,
    /// tree の基準にするコミット SHA。None の場合は `parent_sha` の tree に変更を適用する。
    /// コンフリクト解消では最新の base ブランチの SHA を指定し、現在の PR head を親とする
    /// fast-forward 可能なコミットを作る。
    pub tree_base_sha: Option<String>,
    pub branch: String,
    /// 今回追加する変更ファイル（A/M/D）
    pub changes: Vec<ForgeFileChange>,
    pub commit_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    pub merged: bool,
    pub sha: Option<String>,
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

    /// revert 検出用に、最近の closed / merged PR を取得する。
    /// 未対応の Forge や取得失敗時は空・エラーを返してスイープ本体を止めない。
    fn fetch_closed_pull_requests(&self, repo: &str) -> Result<Vec<ClosedPullRequest>, ForgeError> {
        let _ = repo;
        Ok(Vec::new())
    }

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

    /// open な Issue をすべて取得する。pull request は含めない。
    fn fetch_open_issues(&self, repo: &str) -> Result<Vec<ForgeIssue>, ForgeError> {
        let _ = repo;
        Err(ForgeError(
            "fetch_open_issues はこの Forge では利用できません".to_string(),
        ))
    }

    /// Issue を番号で取得する。open / closed の状態を含む。
    fn fetch_issue(&self, repo: &str, issue_number: u64) -> Result<ForgeIssue, ForgeError> {
        let _ = (repo, issue_number);
        Err(ForgeError(
            "fetch_issue はこの Forge では利用できません".to_string(),
        ))
    }

    /// 指定ラベルが付いた open な Issue を取得する。pull request は含めない。
    fn fetch_open_issues_with_label(
        &self,
        repo: &str,
        label: &str,
    ) -> Result<Vec<ForgeIssue>, ForgeError> {
        let _ = (repo, label);
        Err(ForgeError(
            "fetch_open_issues_with_label はこの Forge では利用できません".to_string(),
        ))
    }

    /// Issue から指定ラベルを外す。ラベルが付いていない場合の挙動は実装依存とする。
    fn remove_issue_label(
        &self,
        repo: &str,
        issue_number: u64,
        label: &str,
    ) -> Result<(), ForgeError> {
        let _ = (repo, issue_number, label);
        Err(ForgeError(
            "remove_issue_label はこの Forge では利用できません".to_string(),
        ))
    }

    /// リポジトリの既定ブランチ名を取得する。
    fn fetch_default_branch(&self, repo: &str) -> Result<String, ForgeError> {
        let _ = repo;
        Err(ForgeError(
            "fetch_default_branch はこの Forge では利用できません".to_string(),
        ))
    }

    /// plan の有効判定に使う base ブランチのポリシーファイルだけを取得する。
    fn fetch_base_policy(
        &self,
        repo: &str,
        base_branch: &str,
    ) -> Result<Vec<TaskFile>, ForgeError> {
        let _ = (repo, base_branch);
        Err(ForgeError(
            "fetch_base_policy はこの Forge では利用できません".to_string(),
        ))
    }

    /// build の起点になる base ブランチとそのスナップショットを取得する。
    fn fetch_build_base(&self, repo: &str, base_branch: &str) -> Result<BuildBase, ForgeError> {
        let _ = (repo, base_branch);
        Err(ForgeError(
            "fetch_build_base はこの Forge では利用できません".to_string(),
        ))
    }

    /// 変更を積んだ PR を作成する。
    fn create_pull_request(
        &self,
        request: &NewPullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        let _ = request;
        Err(ForgeError(
            "create_pull_request はこの Forge では利用できません".to_string(),
        ))
    }

    /// 既存の PR の head ブランチに、現在の PR head を親とするコミットを追加して更新する。
    /// PR を新規作成せず、既存の PR を更新する。
    fn update_pull_request(
        &self,
        request: &UpdatePullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        let _ = request;
        Err(ForgeError(
            "update_pull_request はこの Forge では利用できません".to_string(),
        ))
    }

    /// 互換用の別名。`create_pull_request` に委譲する。
    fn create_draft_pull_request(
        &self,
        request: &NewPullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        self.create_pull_request(request)
    }

    /// 互換用の別名。`update_pull_request` に委譲する。
    fn update_draft_pull_request(
        &self,
        request: &UpdatePullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        self.update_pull_request(request)
    }

    /// 指定した head SHA の PR を squash merge する。
    fn merge_pull_request(
        &self,
        repo: &str,
        pull_request: u64,
        head_sha: &str,
    ) -> Result<MergeOutcome, ForgeError> {
        let _ = (repo, pull_request, head_sha);
        Err(ForgeError(
            "merge_pull_request はこの Forge では利用できません".to_string(),
        ))
    }
}
