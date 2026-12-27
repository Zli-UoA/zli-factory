use crate::forge::{
    CreatedSweepComment, CreatedSweepIssue, Forge, ForgeError, ForgeReview, NewSweepIssue,
    PostedReview, SweepIssue, SweepIssueComment, SweepSnapshot,
};
use crate::publication::ReviewPublication;
use std::collections::HashMap;
use std::sync::Mutex;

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

#[derive(Default)]
struct FakeState {
    reviews: HashMap<(String, u64), ForgeReview>,
    posts: Vec<FakePost>,
    next_id: u64,
    fail_posts: bool,
    fail_fetches: bool,
    sweeps: HashMap<String, SweepSnapshot>,
    created_issues: Vec<FakeCreatedIssue>,
    issue_comments: Vec<FakeIssueComment>,
    next_sweep_issue_number: u64,
    next_sweep_comment_id: u64,
    fail_sweep_fetches: bool,
    fail_issue_creates: bool,
    fail_issue_comments: bool,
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

    pub fn posts(&self) -> Vec<FakePost> {
        self.state.lock().unwrap().posts.clone()
    }

    pub fn set_fail_posts(&self, fail: bool) {
        self.state.lock().unwrap().fail_posts = fail;
    }

    pub fn set_fail_fetches(&self, fail: bool) {
        self.state.lock().unwrap().fail_fetches = fail;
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
}

impl Forge for FakeForge {
    fn fetch_review(&self, repo: &str, pull_request: u64) -> Result<ForgeReview, ForgeError> {
        let state = self.state.lock().unwrap();
        if state.fail_fetches {
            return Err(ForgeError("fake fetch failure".to_string()));
        }
        state
            .reviews
            .get(&(repo.to_string(), pull_request))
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
        let snapshot = state
            .sweeps
            .get_mut(repo)
            .ok_or_else(|| ForgeError(format!("sweep snapshot not found: {repo}")))?;
        let issue = snapshot
            .issues
            .iter_mut()
            .find(|issue| issue.number == issue_number)
            .ok_or_else(|| ForgeError(format!("issue not found: {repo}#{issue_number}")))?;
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
        Ok(CreatedSweepComment {
            id,
            author: "zli-factory[bot]".to_string(),
        })
    }
}
