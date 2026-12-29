use crate::forge::{
    BuildBase, ClosedPullRequest, CreatedPullRequest, CreatedSweepComment, CreatedSweepIssue,
    Forge, ForgeError, ForgeFileChange, ForgeIssue, ForgeReview, MergeOutcome, NewPullRequest,
    NewSweepIssue, PostedReview, SweepIssue, SweepIssueComment, SweepSnapshot, UpdatePullRequest,
};
use crate::publication::ReviewPublication;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use zli_factory_core::ChangedFile;
use zli_factory_worker::{CiStatus, TaskFile};

#[derive(Debug, Clone)]
pub struct FakePost {
    pub repo: String,
    pub pull_request: u64,
    pub head_sha: String,
    pub publication: ReviewPublication,
    pub posted: PostedReview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCreatedIssue {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeIssueComment {
    pub repo: String,
    pub issue_number: u64,
    pub id: u64,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCreatedPullRequest {
    pub repo: String,
    pub request: NewPullRequest,
    pub created: CreatedPullRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeUpdatedPullRequest {
    pub repo: String,
    pub request: UpdatePullRequest,
    pub updated: CreatedPullRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeRemovedIssueLabel {
    pub repo: String,
    pub issue_number: u64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeMergedPullRequest {
    pub repo: String,
    pub pull_request: u64,
    pub head_sha: String,
}

#[derive(Clone)]
struct StoredIssue {
    issue: ForgeIssue,
    is_pull_request: bool,
}

#[derive(Default)]
struct FakeState {
    reviews: HashMap<(String, u64), ForgeReview>,
    stale_reviews: HashMap<(String, u64), VecDeque<ForgeReview>>,
    posts: Vec<FakePost>,
    next_id: u64,
    fail_posts: bool,
    fail_fetches: bool,
    issues: HashMap<String, Vec<StoredIssue>>,
    hidden_open_issues: HashSet<(String, u64)>,
    fail_issue_fetch: bool,
    fail_issue_label_removal: bool,
    removed_issue_labels: Vec<FakeRemovedIssueLabel>,
    sweeps: HashMap<String, SweepSnapshot>,
    closed_pull_requests: HashMap<String, Vec<ClosedPullRequest>>,
    fail_closed_pr_fetches: bool,
    created_issues: Vec<FakeCreatedIssue>,
    issue_comments: Vec<FakeIssueComment>,
    next_sweep_issue_number: u64,
    next_sweep_comment_id: u64,
    fail_sweep_fetches: bool,
    fail_issue_creates: bool,
    fail_issue_comments: bool,
    build_bases: HashMap<(String, String), BuildBase>,
    default_branches: HashMap<String, String>,
    fail_build_base: bool,
    fail_create_pr: bool,
    fail_update_pr: bool,
    fail_merge: bool,
    fail_merge_pull_request: Option<u64>,
    merge_conflict_pull_request: Option<u64>,
    created_pull_requests: Vec<FakeCreatedPullRequest>,
    updated_pull_requests: Vec<FakeUpdatedPullRequest>,
    merged_pull_requests: Vec<FakeMergedPullRequest>,
    next_pull_request_number: u64,
    next_update_number: u64,
}

#[derive(Default)]
pub struct FakeForge {
    state: Mutex<FakeState>,
}

impl FakeForge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put_review(&self, review: ForgeReview) {
        let key = (review.repo.clone(), review.pull_request);
        self.state.lock().unwrap().reviews.insert(key, review);
    }

    pub fn replace_review(&self, review: ForgeReview) {
        self.put_review(review);
    }

    /// 次の `fetch_review` 呼び出しから順に、実際のレビューより先に古いスナップショットを返す。
    /// キューが尽きると通常のレビューを返すため、一時的に古い head が見える状況を再現できる。
    pub fn queue_stale_review(&self, review: ForgeReview) {
        let key = (review.repo.clone(), review.pull_request);
        self.state
            .lock()
            .unwrap()
            .stale_reviews
            .entry(key)
            .or_default()
            .push_back(review);
    }

    pub fn posts(&self) -> Vec<FakePost> {
        self.state.lock().unwrap().posts.clone()
    }

    pub fn set_fail_posts(&self, fail: bool) {
        self.state.lock().unwrap().fail_posts = fail;
    }

    pub fn set_fail_fetches(&self, fail: bool) {
        self.state.lock().unwrap().fail_fetches = fail;
    }

    pub fn put_issue(&self, repo: &str, issue: ForgeIssue) {
        let mut state = self.state.lock().unwrap();
        let issues = state.issues.entry(repo.to_string()).or_default();
        if let Some(existing) = issues
            .iter_mut()
            .find(|stored| !stored.is_pull_request && stored.issue.number == issue.number)
        {
            existing.issue = issue;
        } else {
            issues.push(StoredIssue {
                issue,
                is_pull_request: false,
            });
        }
    }

    pub fn put_pull_request_issue(&self, repo: &str, issue: ForgeIssue) {
        self.state
            .lock()
            .unwrap()
            .issues
            .entry(repo.to_string())
            .or_default()
            .push(StoredIssue {
                issue,
                is_pull_request: true,
            });
    }

    pub fn set_issue_labels(&self, repo: &str, issue_number: u64, labels: Vec<String>) {
        let mut state = self.state.lock().unwrap();
        if let Some(issues) = state.issues.get_mut(repo) {
            if let Some(stored) = issues
                .iter_mut()
                .find(|stored| stored.issue.number == issue_number)
            {
                stored.issue.labels = labels;
            }
        }
    }

    pub fn set_fail_issue_fetch(&self, fail: bool) {
        self.state.lock().unwrap().fail_issue_fetch = fail;
    }

    /// open Issue 一覧に一時的に現れない状態を再現する（GitHub の一覧の遅延用）。
    pub fn set_issue_hidden_from_open_list(&self, repo: &str, issue_number: u64, hidden: bool) {
        let mut state = self.state.lock().unwrap();
        let key = (repo.to_string(), issue_number);
        if hidden {
            state.hidden_open_issues.insert(key);
        } else {
            state.hidden_open_issues.remove(&key);
        }
    }

    pub fn set_fail_issue_label_removal(&self, fail: bool) {
        self.state.lock().unwrap().fail_issue_label_removal = fail;
    }

    pub fn removed_issue_labels(&self) -> Vec<FakeRemovedIssueLabel> {
        self.state.lock().unwrap().removed_issue_labels.clone()
    }

    /// `removed_issue_labels` の短い別名。
    pub fn removed_labels(&self) -> Vec<FakeRemovedIssueLabel> {
        self.removed_issue_labels()
    }

    pub fn put_sweep_snapshot(&self, snapshot: SweepSnapshot) {
        self.state
            .lock()
            .unwrap()
            .sweeps
            .insert(snapshot.repo.clone(), snapshot);
    }

    pub fn sweep_snapshot(&self, repo: &str) -> Option<SweepSnapshot> {
        self.state.lock().unwrap().sweeps.get(repo).cloned()
    }

    /// スイープの revert 検出用に closed / merged PR を登録する。
    pub fn put_closed_pull_request(&self, repo: &str, pull_request: ClosedPullRequest) {
        self.state
            .lock()
            .unwrap()
            .closed_pull_requests
            .entry(repo.to_string())
            .or_default()
            .push(pull_request);
    }

    /// マージ済みの revert PR を登録する簡易ヘルパー。
    pub fn put_revert_pull_request(&self, repo: &str, number: u64, title: &str, body: &str) {
        self.put_closed_pull_request(
            repo,
            ClosedPullRequest {
                number,
                title: title.to_string(),
                body: body.to_string(),
                merged: true,
                merge_commit_sha: None,
            },
        );
    }

    pub fn set_fail_closed_pr_fetches(&self, fail: bool) {
        self.state.lock().unwrap().fail_closed_pr_fetches = fail;
    }

    pub fn created_issues(&self) -> Vec<FakeCreatedIssue> {
        self.state.lock().unwrap().created_issues.clone()
    }

    pub fn issue_comments(&self) -> Vec<FakeIssueComment> {
        self.state.lock().unwrap().issue_comments.clone()
    }

    pub fn set_fail_sweep_fetches(&self, fail: bool) {
        self.state.lock().unwrap().fail_sweep_fetches = fail;
    }

    pub fn set_fail_issue_creates(&self, fail: bool) {
        self.state.lock().unwrap().fail_issue_creates = fail;
    }

    pub fn set_fail_issue_comments(&self, fail: bool) {
        self.state.lock().unwrap().fail_issue_comments = fail;
    }

    pub fn put_build_base(&self, base: BuildBase) {
        let key = (base.repo.clone(), base.base_branch.clone());
        self.state.lock().unwrap().build_bases.insert(key, base);
    }

    pub fn put_default_branch(&self, repo: &str, branch: &str) {
        self.state
            .lock()
            .unwrap()
            .default_branches
            .insert(repo.to_string(), branch.to_string());
    }

    pub fn set_fail_build_base(&self, fail: bool) {
        self.state.lock().unwrap().fail_build_base = fail;
    }

    pub fn set_fail_create_pr(&self, fail: bool) {
        self.state.lock().unwrap().fail_create_pr = fail;
    }

    pub fn set_fail_update_pr(&self, fail: bool) {
        self.state.lock().unwrap().fail_update_pr = fail;
    }

    pub fn set_fail_merge(&self, fail: bool) {
        self.state.lock().unwrap().fail_merge = fail;
    }

    pub fn set_fail_merge_pull_request(&self, pull_request: Option<u64>) {
        self.state.lock().unwrap().fail_merge_pull_request = pull_request;
    }

    /// 指定した PR のマージをコンフリクトエラーで失敗させる。
    pub fn set_merge_conflict_pull_request(&self, pull_request: Option<u64>) {
        self.state.lock().unwrap().merge_conflict_pull_request = pull_request;
    }

    pub fn created_pull_requests(&self) -> Vec<FakeCreatedPullRequest> {
        self.state.lock().unwrap().created_pull_requests.clone()
    }

    pub fn updated_pull_requests(&self) -> Vec<FakeUpdatedPullRequest> {
        self.state.lock().unwrap().updated_pull_requests.clone()
    }

    pub fn merged_pull_requests(&self) -> Vec<FakeMergedPullRequest> {
        self.state.lock().unwrap().merged_pull_requests.clone()
    }
}

fn apply_changes_to_files(files: &mut Vec<TaskFile>, changes: &[ForgeFileChange], add_new: bool) {
    for change in changes {
        match change.status.as_str() {
            "D" => files.retain(|file| file.path != change.path),
            "A" | "M" => {
                let content = change.content.clone().unwrap_or_default();
                if let Some(existing) = files.iter_mut().find(|file| file.path == change.path) {
                    existing.content = content;
                } else if add_new {
                    files.push(TaskFile {
                        path: change.path.clone(),
                        content,
                    });
                }
            }
            _ => {}
        }
    }
}

fn apply_changes_to_changed_files(files: &mut Vec<ChangedFile>, changes: &[ForgeFileChange]) {
    for change in changes {
        match change.status.as_str() {
            "D" => {
                if let Some(index) = files.iter().position(|file| file.path == change.path) {
                    if files[index].status == "A" {
                        files.remove(index);
                    } else {
                        files[index].status = "D".to_string();
                        files[index].old_path = None;
                    }
                } else {
                    files.push(ChangedFile {
                        status: "D".to_string(),
                        path: change.path.clone(),
                        old_path: None,
                    });
                }
            }
            "A" | "M" => {
                if let Some(existing) = files.iter_mut().find(|file| file.path == change.path) {
                    if existing.status == "D" {
                        existing.status = "M".to_string();
                    }
                } else {
                    files.push(ChangedFile {
                        status: "A".to_string(),
                        path: change.path.clone(),
                        old_path: None,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Forge for FakeForge {
    fn fetch_review(&self, repo: &str, pull_request: u64) -> Result<ForgeReview, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_fetches {
            return Err(ForgeError("fake fetch failure".to_string()));
        }
        let key = (repo.to_string(), pull_request);
        if let Some(stale) = state
            .stale_reviews
            .get_mut(&key)
            .and_then(|queue| queue.pop_front())
        {
            return Ok(stale);
        }
        state
            .reviews
            .get(&key)
            .cloned()
            .ok_or_else(|| ForgeError(format!("review not found: {repo}#{pull_request}")))
    }

    fn post_review(
        &self,
        repo: &str,
        pull_request: u64,
        head_sha: &str,
        publication: &ReviewPublication,
    ) -> Result<PostedReview, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_posts {
            return Err(ForgeError("fake post failure".to_string()));
        }
        state.next_id += 1;
        let id = state.next_id;
        let posted = PostedReview {
            check_run_id: format!("check-{id}"),
            comment_id: publication
                .comment_body
                .as_ref()
                .map(|_| format!("comment-{id}")),
        };
        state.posts.push(FakePost {
            repo: repo.to_string(),
            pull_request,
            head_sha: head_sha.to_string(),
            publication: publication.clone(),
            posted: posted.clone(),
        });
        Ok(posted)
    }

    fn fetch_sweep_snapshot(&self, repo: &str) -> Result<SweepSnapshot, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_sweep_fetches {
            return Err(ForgeError("fake sweep fetch failure".to_string()));
        }
        state
            .sweeps
            .get(repo)
            .cloned()
            .ok_or_else(|| ForgeError(format!("sweep snapshot not found: {repo}")))
    }

    fn fetch_closed_pull_requests(&self, repo: &str) -> Result<Vec<ClosedPullRequest>, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_closed_pr_fetches {
            return Err(ForgeError(
                "fake closed pull request fetch failure".to_string(),
            ));
        }
        let mut items = state
            .closed_pull_requests
            .get(repo)
            .cloned()
            .unwrap_or_default();
        items.sort_by_key(|pull_request| pull_request.number);
        Ok(items)
    }

    fn create_issue(
        &self,
        repo: &str,
        issue: &NewSweepIssue,
    ) -> Result<CreatedSweepIssue, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_issue_creates {
            return Err(ForgeError("fake issue create failure".to_string()));
        }
        if state.next_sweep_issue_number == 0 {
            state.next_sweep_issue_number = 1000;
        }
        state.next_sweep_issue_number += 1;
        let number = state.next_sweep_issue_number;
        state.created_issues.push(FakeCreatedIssue {
            repo: repo.to_string(),
            number,
            title: issue.title.clone(),
            body: issue.body.clone(),
        });
        state
            .issues
            .entry(repo.to_string())
            .or_default()
            .push(StoredIssue {
                issue: ForgeIssue {
                    number,
                    title: issue.title.clone(),
                    body: issue.body.clone(),
                    state: "open".to_string(),
                    labels: Vec::new(),
                },
                is_pull_request: false,
            });
        if let Some(snapshot) = state.sweeps.get_mut(repo) {
            snapshot.issues.push(SweepIssue {
                number,
                title: issue.title.clone(),
                body: issue.body.clone(),
                state: "open".to_string(),
                author: "zli-factory[bot]".to_string(),
                assignees: Vec::new(),
                created_at: 0,
                updated_at: 0,
                comments: Vec::new(),
            });
        }
        Ok(CreatedSweepIssue {
            number,
            author: "zli-factory[bot]".to_string(),
        })
    }

    fn comment_issue(
        &self,
        repo: &str,
        issue_number: u64,
        body: &str,
    ) -> Result<CreatedSweepComment, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_issue_comments {
            return Err(ForgeError("fake issue comment failure".to_string()));
        }
        if state.next_sweep_comment_id == 0 {
            state.next_sweep_comment_id = 9000;
        }
        state.next_sweep_comment_id += 1;
        let id = state.next_sweep_comment_id;
        if let Some(snapshot) = state.sweeps.get_mut(repo) {
            if let Some(issue) = snapshot
                .issues
                .iter_mut()
                .find(|issue| issue.number == issue_number)
            {
                issue.comments.push(SweepIssueComment {
                    id,
                    author: "zli-factory[bot]".to_string(),
                    body: body.to_string(),
                    created_at: 0,
                });
                state.issue_comments.push(FakeIssueComment {
                    repo: repo.to_string(),
                    issue_number,
                    id,
                    body: body.to_string(),
                });
                return Ok(CreatedSweepComment {
                    id,
                    author: "zli-factory[bot]".to_string(),
                });
            }
        }
        let exists = state.issues.get(repo).is_some_and(|issues| {
            issues
                .iter()
                .any(|stored| stored.issue.number == issue_number)
        });
        if !exists {
            return Err(ForgeError(format!(
                "issue not found: {repo}#{issue_number}"
            )));
        }
        state.issue_comments.push(FakeIssueComment {
            repo: repo.to_string(),
            issue_number,
            id,
            body: body.to_string(),
        });
        Ok(CreatedSweepComment {
            id,
            author: "zli-factory[bot]".to_string(),
        })
    }

    fn fetch_open_issues(&self, repo: &str) -> Result<Vec<ForgeIssue>, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_issue_fetch {
            return Err(ForgeError("fake issue fetch failure".to_string()));
        }
        Ok(state
            .issues
            .get(repo)
            .map(|issues| {
                issues
                    .iter()
                    .filter(|stored| {
                        !stored.is_pull_request
                            && stored.issue.state == "open"
                            && !state
                                .hidden_open_issues
                                .contains(&(repo.to_string(), stored.issue.number))
                    })
                    .map(|stored| stored.issue.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    fn fetch_issue(&self, repo: &str, issue_number: u64) -> Result<ForgeIssue, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_issue_fetch {
            return Err(ForgeError("fake issue fetch failure".to_string()));
        }
        state
            .issues
            .get(repo)
            .and_then(|issues| {
                issues
                    .iter()
                    .find(|stored| !stored.is_pull_request && stored.issue.number == issue_number)
            })
            .map(|stored| stored.issue.clone())
            .ok_or_else(|| ForgeError(format!("fake issue not found: {repo}#{issue_number}")))
    }

    fn fetch_open_issues_with_label(
        &self,
        repo: &str,
        label: &str,
    ) -> Result<Vec<ForgeIssue>, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_issue_fetch {
            return Err(ForgeError("fake issue fetch failure".to_string()));
        }
        Ok(state
            .issues
            .get(repo)
            .map(|issues| {
                issues
                    .iter()
                    .filter(|stored| {
                        !stored.is_pull_request
                            && stored.issue.state == "open"
                            && stored.issue.labels.iter().any(|name| name == label)
                    })
                    .map(|stored| stored.issue.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    fn remove_issue_label(
        &self,
        repo: &str,
        issue_number: u64,
        label: &str,
    ) -> Result<(), ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_issue_label_removal {
            return Err(ForgeError("fake issue label removal failure".to_string()));
        }
        let mut found = false;
        if let Some(issues) = state.issues.get_mut(repo) {
            if let Some(stored) = issues
                .iter_mut()
                .find(|stored| !stored.is_pull_request && stored.issue.number == issue_number)
            {
                stored.issue.labels.retain(|name| name != label);
                found = true;
            }
        }
        if !found {
            return Err(ForgeError(format!(
                "issue not found: {repo}#{issue_number}"
            )));
        }
        state.removed_issue_labels.push(FakeRemovedIssueLabel {
            repo: repo.to_string(),
            issue_number,
            label: label.to_string(),
        });
        Ok(())
    }

    fn fetch_default_branch(&self, repo: &str) -> Result<String, ForgeError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .default_branches
            .get(repo)
            .cloned()
            .unwrap_or_else(|| "main".to_string()))
    }

    fn fetch_base_policy(
        &self,
        repo: &str,
        base_branch: &str,
    ) -> Result<Vec<TaskFile>, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_build_base {
            return Err(ForgeError("fake build base failure".to_string()));
        }
        state
            .build_bases
            .get(&(repo.to_string(), base_branch.to_string()))
            .map(|base| base.policy_files.clone())
            .ok_or_else(|| ForgeError(format!("build base not found: {repo}@{base_branch}")))
    }

    fn fetch_build_base(&self, repo: &str, base_branch: &str) -> Result<BuildBase, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_build_base {
            return Err(ForgeError("fake build base failure".to_string()));
        }
        state
            .build_bases
            .get(&(repo.to_string(), base_branch.to_string()))
            .cloned()
            .ok_or_else(|| ForgeError(format!("build base not found: {repo}@{base_branch}")))
    }

    fn create_pull_request(
        &self,
        request: &NewPullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_create_pr {
            return Err(ForgeError("fake create pull request failure".to_string()));
        }
        if state.next_pull_request_number == 0 {
            state.next_pull_request_number = 100;
        } else {
            state.next_pull_request_number += 1;
        }
        let number = state.next_pull_request_number;
        let head_sha = format!("{:040x}", 9000 + number);
        let created = CreatedPullRequest {
            number,
            node_id: format!("PR_node_{number}"),
            head_sha: head_sha.clone(),
            branch: request.branch.clone(),
            html_url: format!("https://github.com/{}/pull/{number}", request.repo),
        };

        let base = state
            .build_bases
            .get(&(request.repo.clone(), request.base_branch.clone()))
            .cloned();

        state.created_pull_requests.push(FakeCreatedPullRequest {
            repo: request.repo.clone(),
            request: request.clone(),
            created: created.clone(),
        });

        if let Some(base) = base {
            let changed_files = request
                .changes
                .iter()
                .map(|change| ChangedFile {
                    status: change.status.clone(),
                    path: change.path.clone(),
                    old_path: None,
                })
                .collect();
            let raw_diff = request
                .changes
                .iter()
                .map(|change| format!("diff --git a/{0} b/{0}\n", change.path))
                .collect::<String>()
                .into_bytes();
            let mut repo_files = base.repo_files.clone();
            for change in &request.changes {
                match change.status.as_str() {
                    "D" => repo_files.retain(|file| file.path != change.path),
                    "A" | "M" => {
                        let content = change.content.clone().unwrap_or_default();
                        if let Some(existing) =
                            repo_files.iter_mut().find(|file| file.path == change.path)
                        {
                            existing.content = content;
                        } else {
                            repo_files.push(TaskFile {
                                path: change.path.clone(),
                                content,
                            });
                        }
                    }
                    _ => {}
                }
            }
            state.reviews.insert(
                (request.repo.clone(), number),
                ForgeReview {
                    repo: request.repo.clone(),
                    pull_request: number,
                    base_sha: base.base_sha.clone(),
                    head_sha,
                    merge_base_sha: base.base_sha,
                    changed_files,
                    raw_diff,
                    policy_files: base.policy_files,
                    repo_files,
                    ci_status: CiStatus::default(),
                },
            );
        }

        Ok(created)
    }

    fn update_pull_request(
        &self,
        request: &UpdatePullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_update_pr {
            return Err(ForgeError("fake update pull request failure".to_string()));
        }
        if request.repo.trim().is_empty()
            || request.pull_request == 0
            || request.parent_sha.trim().is_empty()
            || request.branch.trim().is_empty()
            || request.commit_message.trim().is_empty()
            || request.changes.is_empty()
        {
            return Err(ForgeError("invalid update pull request".to_string()));
        }
        let mut seen = std::collections::BTreeSet::new();
        for change in &request.changes {
            if change.path.trim().is_empty() || !seen.insert(change.path.clone()) {
                return Err(ForgeError(
                    "invalid update pull request changes".to_string(),
                ));
            }
            match change.status.as_str() {
                "A" | "M" if change.content.is_none() => {
                    return Err(ForgeError(
                        "invalid update pull request changes".to_string(),
                    ));
                }
                "D" if change.content.is_some() => {
                    return Err(ForgeError(
                        "invalid update pull request changes".to_string(),
                    ));
                }
                "A" | "M" | "D" => {}
                _ => {
                    return Err(ForgeError(
                        "invalid update pull request changes".to_string(),
                    ));
                }
            }
        }
        let key = (request.repo.clone(), request.pull_request);
        let current_head = state
            .reviews
            .get(&key)
            .map(|review| review.head_sha.clone())
            .ok_or_else(|| {
                ForgeError(format!(
                    "review not found: {}#{}",
                    request.repo, request.pull_request
                ))
            })?;
        if current_head != request.parent_sha {
            return Err(ForgeError(
                "PR の head SHA が parent_sha と一致しません".to_string(),
            ));
        }
        let tree_base = if let Some(tree_base_sha) = request.tree_base_sha.as_deref() {
            let base = state
                .build_bases
                .values()
                .find(|base| base.repo == request.repo && base.base_sha == tree_base_sha)
                .cloned()
                .ok_or_else(|| {
                    ForgeError(format!("tree base が見つかりません: {tree_base_sha}"))
                })?;
            Some(base)
        } else {
            None
        };
        let created_info = state
            .created_pull_requests
            .iter()
            .find(|item| item.repo == request.repo && item.created.number == request.pull_request)
            .map(|item| {
                (
                    item.created.node_id.clone(),
                    item.created.html_url.clone(),
                    item.request.branch.clone(),
                )
            });
        if let Some((_, _, branch)) = &created_info {
            if *branch != request.branch {
                return Err(ForgeError(
                    "PR の head branch が branch と一致しません".to_string(),
                ));
            }
        }
        let (node_id, html_url) = created_info
            .map(|(node_id, html_url, _)| (node_id, html_url))
            .unwrap_or_else(|| {
                (
                    format!("PR_node_{}", request.pull_request),
                    format!(
                        "https://github.com/{}/pull/{}",
                        request.repo, request.pull_request
                    ),
                )
            });
        state.next_update_number += 1;
        let head_sha = format!("{:040x}", 700_000 + state.next_update_number);
        let review = state.reviews.get_mut(&key).unwrap();
        if let Some(base) = tree_base {
            review.base_sha = base.base_sha.clone();
            review.repo_files = base.repo_files;
            review.policy_files = base.policy_files;
            review.changed_files.clear();
        }
        apply_changes_to_changed_files(&mut review.changed_files, &request.changes);
        apply_changes_to_files(&mut review.repo_files, &request.changes, true);
        apply_changes_to_files(&mut review.policy_files, &request.changes, false);
        for change in &request.changes {
            review
                .raw_diff
                .extend_from_slice(format!("diff --git a/{0} b/{0}\n", change.path).as_bytes());
        }
        review.head_sha = head_sha.clone();
        let updated = CreatedPullRequest {
            number: request.pull_request,
            node_id,
            head_sha,
            branch: request.branch.clone(),
            html_url,
        };
        state.updated_pull_requests.push(FakeUpdatedPullRequest {
            repo: request.repo.clone(),
            request: request.clone(),
            updated: updated.clone(),
        });
        Ok(updated)
    }

    fn merge_pull_request(
        &self,
        repo: &str,
        pull_request: u64,
        head_sha: &str,
    ) -> Result<MergeOutcome, ForgeError> {
        let mut state = self.state.lock().unwrap();
        if state.merge_conflict_pull_request == Some(pull_request) {
            return Err(ForgeError(
                "PR が base ブランチとコンフリクトしているためマージできません".to_string(),
            ));
        }
        if state.fail_merge || state.fail_merge_pull_request == Some(pull_request) {
            return Err(ForgeError("fake merge failure".to_string()));
        }
        state.merged_pull_requests.push(FakeMergedPullRequest {
            repo: repo.to_string(),
            pull_request,
            head_sha: head_sha.to_string(),
        });
        Ok(MergeOutcome {
            merged: true,
            sha: Some(format!("merge-{pull_request}")),
        })
    }
}
