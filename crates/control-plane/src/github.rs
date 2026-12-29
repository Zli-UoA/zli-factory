//! GitHub App を使った `Forge` の実装。

use crate::forge::{
    BuildBase, ClosedPullRequest, CreatedPullRequest, CreatedSweepComment, CreatedSweepIssue,
    Forge, ForgeError, ForgeFileChange, ForgeIssue, ForgeReview, MergeOutcome, NewPullRequest,
    NewSweepIssue, PostedReview, SweepCheck, SweepIssue, SweepIssueComment, SweepPullRequest,
    SweepSnapshot, UpdatePullRequest,
};
use crate::publication::ReviewPublication;
use base64::Engine;
use flate2::read::GzDecoder;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use reqwest::blocking::{Client, Response};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tar::Archive;
use zli_factory_core::{
    is_snapshot_excluded, ChangedFile, FactoryConfig, Snapshot, MAX_POLICY_FILE_BYTES,
};
use zli_factory_worker::{CiCheck, CiStatus, TaskFile};

const DEFAULT_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_JSON_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_DIFF_ACCEPT: &str = "application/vnd.github.v3.diff";
const GITHUB_API_VERSION: &str = "2022-11-28";
const USER_AGENT_VALUE: &str = "zli-factory-control-plane";
const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;
const MAX_PAGE_COUNT: u64 = 1000;
const MAX_SWEEP_ISSUE_PAGES: u64 = 10;
/// revert 検出で取得する closed / merged PR の最大ページ数（1 ページ 100 件）。
const MAX_SWEEP_CLOSED_PR_PAGES: u64 = 5;
const SWEEP_ISSUE_MARKER: &str = "<!-- zli-factory-sweep:";
/// 一時的な失敗に対して試す最大リクエスト回数（初回 + 3 回の再試行）。
const MAX_REQUEST_ATTEMPTS: usize = 4;
/// 指数バックオフの初回待ち時間。
const RETRY_BASE_DELAY: Duration = Duration::from_millis(100);
/// 指数バックオフの待ち時間上限。
const RETRY_MAX_DELAY: Duration = Duration::from_secs(2);
/// `Retry-After` ヘッダを尊重するときの待ち時間上限。
const RETRY_AFTER_MAX_DELAY: Duration = Duration::from_secs(10);
/// リポジトリの tarball としてダウンロードする最大バイト数。
const MAX_TARBALL_BYTES: u64 = 256 * 1024 * 1024;
/// ストリームを読み取るときのチャンクサイズ。
const STREAM_READ_CHUNK_BYTES: usize = 64 * 1024;

type RetrySleeper = Arc<dyn Fn(Duration) + Send + Sync>;

/// リクエストを再試行してよいかを呼び出し側で明示する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryPolicy {
    /// GET / PATCH / PUT / DELETE や、内容が同一なら同一結果になる冪等な POST。
    Retryable,
    /// 重複作成を避けたい非冪等な POST。
    NoRetry,
}

/// GitHub App の接続設定。
#[derive(Clone)]
pub struct GitHubAppConfig {
    /// 既定は `https://api.github.com`。テストではローカルの URL を指定する。
    pub api_base_url: String,
    pub app_id: u64,
    pub installation_id: u64,
    /// PKCS#1 または PKCS#8 の RSA 秘密鍵 PEM。
    pub private_key_pem: String,
    pub timeout_secs: u64,
}

impl fmt::Debug for GitHubAppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubAppConfig")
            .field("api_base_url", &self.api_base_url)
            .field("app_id", &self.app_id)
            .field("installation_id", &self.installation_id)
            .field("private_key_pem", &"<redacted>")
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

impl GitHubAppConfig {
    pub fn with_defaults(app_id: u64, installation_id: u64, private_key_pem: String) -> Self {
        Self {
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            app_id,
            installation_id,
            private_key_pem,
            timeout_secs: 30,
        }
    }
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: i64,
}

pub struct GitHubForge {
    config: GitHubAppConfig,
    client: Client,
    signing_key: EncodingKey,
    token_cache: Mutex<Option<CachedToken>>,
    retry_base_delay: Duration,
    retry_sleeper: RetrySleeper,
    tarball_max_bytes: u64,
}

impl GitHubForge {
    pub fn new(config: GitHubAppConfig) -> Result<Self, ForgeError> {
        let api_base_url = config.api_base_url.trim().trim_end_matches('/').to_string();
        if api_base_url.is_empty()
            || !(api_base_url.starts_with("http://") || api_base_url.starts_with("https://"))
        {
            return Err(ForgeError(
                "api_base_url は http:// または https:// で始まる必要があります".to_string(),
            ));
        }
        let signing_key = EncodingKey::from_rsa_pem(config.private_key_pem.as_bytes())
            .map_err(|_| ForgeError("GitHub App の秘密鍵を読み込めませんでした".to_string()))?;
        let timeout_secs = if config.timeout_secs == 0 {
            30
        } else {
            config.timeout_secs
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|_| {
                ForgeError("GitHub API クライアントを初期化できませんでした".to_string())
            })?;
        Ok(Self {
            config: GitHubAppConfig {
                api_base_url,
                ..config
            },
            client,
            signing_key,
            token_cache: Mutex::new(None),
            retry_base_delay: RETRY_BASE_DELAY,
            retry_sleeper: Arc::new(|duration: Duration| std::thread::sleep(duration)),
            tarball_max_bytes: MAX_TARBALL_BYTES,
        })
    }

    #[cfg(test)]
    fn with_test_retry<F>(mut self, sleeper: F) -> Self
    where
        F: Fn(Duration) + Send + Sync + 'static,
    {
        self.retry_base_delay = Duration::from_millis(1);
        self.retry_sleeper = Arc::new(sleeper);
        self
    }

    #[cfg(test)]
    fn with_tarball_max_bytes(mut self, limit: u64) -> Self {
        self.tarball_max_bytes = limit;
        self
    }

    fn app_jwt(&self) -> Result<String, ForgeError> {
        let now = unix_now();
        let claims = AppClaims {
            iss: self.config.app_id,
            iat: now - 60,
            exp: now + 540,
        };
        let header = Header::new(Algorithm::RS256);
        encode(&header, &claims, &self.signing_key)
            .map_err(|_| ForgeError("GitHub App JWT を生成できませんでした".to_string()))
    }

    fn send_request(
        &self,
        method: Method,
        url: &str,
        accept: &str,
        token: Option<&str>,
        body: Option<&serde_json::Value>,
        retry: RetryPolicy,
    ) -> Result<Response, ForgeError> {
        let max_attempts = match retry {
            RetryPolicy::Retryable => MAX_REQUEST_ATTEMPTS,
            RetryPolicy::NoRetry => 1,
        };
        let mut last_error: Option<ForgeError> = None;
        for attempt in 0..max_attempts {
            let mut request = self
                .client
                .request(method.clone(), url)
                .header("Accept", accept)
                .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
                .header("User-Agent", USER_AGENT_VALUE);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = match request.send() {
                Ok(response) => response,
                Err(err) => {
                    let reason = if err.is_timeout() {
                        "タイムアウト"
                    } else if err.is_connect() {
                        "接続失敗"
                    } else {
                        "送信失敗"
                    };
                    let message =
                        format!("GitHub API {method} リクエストに失敗しました ({reason})");
                    if retry == RetryPolicy::Retryable && attempt + 1 < max_attempts {
                        last_error = Some(ForgeError(message));
                        self.wait_before_retry(attempt, None);
                        continue;
                    }
                    return Err(ForgeError(message));
                }
            };
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            let retryable_status = status.as_u16() == 429 || status.is_server_error();
            let retry_after = parse_retry_after(response.headers());
            let message = format!(
                "GitHub API {method} が HTTP {} を返しました",
                status.as_u16()
            );
            if retry == RetryPolicy::Retryable && retryable_status && attempt + 1 < max_attempts {
                drop(response);
                last_error = Some(ForgeError(message));
                self.wait_before_retry(attempt, retry_after);
                continue;
            }
            return Err(ForgeError(message));
        }
        Err(last_error
            .unwrap_or_else(|| ForgeError(format!("GitHub API {method} リクエストに失敗しました"))))
    }

    fn wait_before_retry(&self, attempt: usize, retry_after: Option<Duration>) {
        let delay = match retry_after {
            Some(delay) => delay.min(RETRY_AFTER_MAX_DELAY),
            None => {
                let multiplier = 1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX);
                self.retry_base_delay
                    .saturating_mul(multiplier)
                    .min(RETRY_MAX_DELAY)
            }
        };
        (self.retry_sleeper)(delay);
    }

    fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        accept: &str,
        token: &str,
    ) -> Result<T, ForgeError> {
        let response = self.send_request(
            Method::GET,
            url,
            accept,
            Some(token),
            None,
            RetryPolicy::Retryable,
        )?;
        let bytes = response
            .bytes()
            .map_err(|_| ForgeError("GitHub API のレスポンスを読み取れませんでした".to_string()))?;
        serde_json::from_slice(&bytes).map_err(|_| {
            ForgeError("GitHub API の JSON レスポンスを解釈できませんでした".to_string())
        })
    }

    fn get_bytes(&self, url: &str, accept: &str, token: &str) -> Result<Vec<u8>, ForgeError> {
        let response = self.send_request(
            Method::GET,
            url,
            accept,
            Some(token),
            None,
            RetryPolicy::Retryable,
        )?;
        let bytes = response
            .bytes()
            .map_err(|_| ForgeError("GitHub API のレスポンスを読み取れませんでした".to_string()))?;
        Ok(bytes.to_vec())
    }

    fn get_tarball(&self, url: &str, token: &str) -> Result<Vec<u8>, ForgeError> {
        let response = self.send_request(
            Method::GET,
            url,
            GITHUB_JSON_ACCEPT,
            Some(token),
            None,
            RetryPolicy::Retryable,
        )?;
        let limit = self.tarball_max_bytes;
        if let Some(length) = response.content_length() {
            if length > limit {
                return Err(ForgeError(format!(
                    "GitHub の tarball サイズが上限 ({limit} バイト) を超えています"
                )));
            }
        }
        read_stream_limited(response, limit, "GitHub の tarball")
    }

    fn post_json<T: DeserializeOwned>(
        &self,
        url: &str,
        token: &str,
        body: &serde_json::Value,
        label: &str,
        retry: RetryPolicy,
    ) -> Result<T, ForgeError> {
        let response = self.send_request(
            Method::POST,
            url,
            GITHUB_JSON_ACCEPT,
            Some(token),
            Some(body),
            retry,
        )?;
        parse_json_response(response, label)
    }

    fn installation_token(&self) -> Result<String, ForgeError> {
        let mut cache = self
            .token_cache
            .lock()
            .map_err(|_| ForgeError("トークンキャッシュを処理できませんでした".to_string()))?;
        let now = unix_now();
        if let Some(cached) = cache.as_ref() {
            if now.saturating_add(TOKEN_REFRESH_MARGIN_SECS) < cached.expires_at {
                return Ok(cached.token.clone());
            }
        }

        let jwt = self.app_jwt()?;
        let url = format!(
            "{}/app/installations/{}/access_tokens",
            self.config.api_base_url, self.config.installation_id
        );
        let response = self.send_request(
            Method::POST,
            &url,
            GITHUB_JSON_ACCEPT,
            Some(&jwt),
            None,
            RetryPolicy::Retryable,
        )?;
        let bytes = response.bytes().map_err(|_| {
            ForgeError("GitHub access token レスポンスを読み取れませんでした".to_string())
        })?;
        let parsed: AccessTokenResponse = serde_json::from_slice(&bytes).map_err(|_| {
            ForgeError("GitHub access token レスポンスを解釈できませんでした".to_string())
        })?;
        if parsed.token.is_empty() {
            return Err(ForgeError("GitHub access token が空でした".to_string()));
        }
        let expires_at = parse_rfc3339_unix(&parsed.expires_at).ok_or_else(|| {
            ForgeError("GitHub access token の expires_at を解釈できませんでした".to_string())
        })?;
        *cache = Some(CachedToken {
            token: parsed.token.clone(),
            expires_at,
        });
        Ok(parsed.token)
    }

    fn fetch_changed_files(
        &self,
        repo: &str,
        pull_request: u64,
        token: &str,
    ) -> Result<Vec<ChangedFile>, ForgeError> {
        let mut changed_files = Vec::new();
        for page in 1..=MAX_PAGE_COUNT {
            let url = format!(
                "{}/repos/{repo}/pulls/{pull_request}/files?per_page=100&page={page}",
                self.config.api_base_url
            );
            let items: Vec<PullFileResponse> = self.get_json(&url, GITHUB_JSON_ACCEPT, token)?;
            let count = items.len();
            for item in items {
                changed_files.push(convert_pull_file(item)?);
            }
            if count < 100 {
                return Ok(changed_files);
            }
        }
        Err(ForgeError(
            "GitHub PR files のページ数が上限を超えました".to_string(),
        ))
    }

    fn fetch_policy_files(
        &self,
        repo: &str,
        base_sha: &str,
        token: &str,
    ) -> Result<Vec<TaskFile>, ForgeError> {
        let tree_url = format!(
            "{}/repos/{repo}/git/trees/{base_sha}?recursive=1",
            self.config.api_base_url
        );
        let tree: GitTreeResponse = self.get_json(&tree_url, GITHUB_JSON_ACCEPT, token)?;
        if tree.truncated {
            return Err(ForgeError(
                "GitHub の tree が truncated のため base ポリシーを取得できません".to_string(),
            ));
        }
        let mut entries: Vec<TreeEntry> = tree
            .tree
            .into_iter()
            .filter(|entry| {
                entry.kind == "blob"
                    && matches!(entry.mode.as_str(), "100644" | "100755")
                    && is_policy_path(&entry.path)
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));

        let mut files = Vec::new();
        for entry in entries {
            validate_repo_relative_path(&entry.path)?;
            if entry
                .size
                .map(|size| size > MAX_POLICY_FILE_BYTES as u64)
                .unwrap_or(false)
            {
                continue;
            }
            validate_sha(&entry.sha, "tree entry sha")?;
            let blob_url = format!(
                "{}/repos/{repo}/git/blobs/{}",
                self.config.api_base_url, entry.sha
            );
            let blob: GitBlobResponse = self.get_json(&blob_url, GITHUB_JSON_ACCEPT, token)?;
            if blob.encoding != "base64" {
                return Err(ForgeError(
                    "GitHub blob の encoding が base64 ではありません".to_string(),
                ));
            }
            let cleaned: String = blob
                .content
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            let content = base64::engine::general_purpose::STANDARD
                .decode(cleaned.as_bytes())
                .map_err(|_| {
                    ForgeError("GitHub blob の base64 をデコードできませんでした".to_string())
                })?;
            if content.len() > MAX_POLICY_FILE_BYTES {
                continue;
            }
            files.push(TaskFile {
                path: entry.path,
                content,
            });
        }
        Ok(files)
    }

    fn fetch_check_runs(
        &self,
        repo: &str,
        sha: &str,
        token: &str,
    ) -> Result<Vec<SweepCheck>, ForgeError> {
        let sha = validate_sha(sha, "check-runs の sha")?;
        let mut checks = Vec::new();
        for page in 1..=MAX_PAGE_COUNT {
            let url = format!(
                "{}/repos/{repo}/commits/{sha}/check-runs?per_page=100&page={page}",
                self.config.api_base_url
            );
            let response: CheckRunsResponse = self.get_json(&url, GITHUB_JSON_ACCEPT, token)?;
            let count = response.check_runs.len();
            let reached_total = response
                .total_count
                .map(|total| checks.len() as u64 + count as u64 >= total)
                .unwrap_or(false);
            for run in response.check_runs {
                checks.push(SweepCheck {
                    name: run.name,
                    status: run.status,
                    conclusion: run.conclusion,
                });
            }
            if count < 100 || reached_total {
                return Ok(checks);
            }
        }
        Err(ForgeError(
            "GitHub check-runs のページ数が上限を超えました".to_string(),
        ))
    }

    fn fetch_issue_comments(
        &self,
        repo: &str,
        issue_number: u64,
        expected_count: u64,
        token: &str,
    ) -> Result<Vec<SweepIssueComment>, ForgeError> {
        let mut comments = Vec::new();
        for page in 1..=MAX_PAGE_COUNT {
            let url = format!(
                "{}/repos/{repo}/issues/{issue_number}/comments?per_page=100&page={page}",
                self.config.api_base_url
            );
            let items: Vec<SweepCommentResponse> =
                self.get_json(&url, GITHUB_JSON_ACCEPT, token)?;
            let count = items.len();
            for item in items {
                comments.push(convert_issue_comment(item)?);
            }
            if count < 100 || comments.len() as u64 >= expected_count {
                return Ok(comments);
            }
        }
        Err(ForgeError(
            "GitHub issue comments のページ数が上限を超えました".to_string(),
        ))
    }
    fn fetch_open_issues_pages(
        &self,
        repo: &str,
        label: Option<&str>,
    ) -> Result<Vec<ForgeIssue>, ForgeError> {
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;
        let label_query = label
            .map(|label| format!("&labels={}", encode_path_segment(label)))
            .unwrap_or_default();
        let mut issues = Vec::new();
        for page in 1..=MAX_PAGE_COUNT {
            let url = format!(
                "{api_base}/repos/{repo}/issues?state=open{label_query}&per_page=100&page={page}"
            );
            let items: Vec<OpenIssueResponse> = self.get_json(&url, GITHUB_JSON_ACCEPT, &token)?;
            let count = items.len();
            for item in items {
                if item.pull_request.is_some() {
                    continue;
                }
                let labels = item
                    .labels
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|label| label.name)
                    .filter(|name| !name.is_empty())
                    .collect();
                issues.push(ForgeIssue {
                    number: item.number,
                    title: item.title,
                    body: item.body.unwrap_or_default(),
                    state: item.state,
                    labels,
                });
            }
            if count < 100 {
                return Ok(issues);
            }
        }
        Err(ForgeError(
            "GitHub open issues のページ数が上限を超えました".to_string(),
        ))
    }
}

impl Forge for GitHubForge {
    fn fetch_review(&self, repo: &str, pull_request: u64) -> Result<ForgeReview, ForgeError> {
        validate_repo(repo)?;
        if pull_request == 0 {
            return Err(ForgeError(
                "pull_request は 1 以上でなければなりません".to_string(),
            ));
        }
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;

        let pull_url = format!("{api_base}/repos/{repo}/pulls/{pull_request}");
        let pull: PullRequestResponse = self.get_json(&pull_url, GITHUB_JSON_ACCEPT, &token)?;
        let head_sha = validate_sha(&pull.head.sha, "head.sha")?.to_string();
        let base_sha = validate_sha(&pull.base.sha, "base.sha")?.to_string();

        let compare_url = format!("{api_base}/repos/{repo}/compare/{base_sha}...{head_sha}");
        let compare: CompareResponse = self.get_json(&compare_url, GITHUB_JSON_ACCEPT, &token)?;
        let merge_base_sha =
            validate_sha(&compare.merge_base_commit.sha, "merge_base_commit.sha")?.to_string();

        let changed_files = self.fetch_changed_files(repo, pull_request, &token)?;

        let diff_url = format!("{api_base}/repos/{repo}/compare/{merge_base_sha}...{head_sha}");
        let raw_diff = self.get_bytes(&diff_url, GITHUB_DIFF_ACCEPT, &token)?;

        let policy_files = self.fetch_policy_files(repo, &base_sha, &token)?;
        let snapshot = snapshot_config_from_files(&policy_files);

        let tarball_url = format!("{api_base}/repos/{repo}/tarball/{head_sha}");
        let tarball = self.get_tarball(&tarball_url, &token)?;
        let mut force_include = HashSet::new();
        for file in &policy_files {
            force_include.insert(file.path.clone());
        }
        for file in &changed_files {
            force_include.insert(file.path.clone());
            if let Some(old_path) = &file.old_path {
                force_include.insert(old_path.clone());
            }
        }
        let repo_files = extract_head_snapshot(&tarball, &snapshot, &force_include)?;
        let ci_status = CiStatus::from_checks(
            self.fetch_check_runs(repo, &head_sha, &token)?
                .into_iter()
                .map(|check| CiCheck {
                    name: check.name,
                    status: check.status,
                    conclusion: check.conclusion,
                })
                .collect(),
        );

        Ok(ForgeReview {
            repo: repo.to_string(),
            pull_request,
            base_sha,
            head_sha,
            merge_base_sha,
            changed_files,
            raw_diff,
            policy_files,
            repo_files,
            ci_status,
        })
    }

    fn post_review(
        &self,
        repo: &str,
        pull_request: u64,
        head_sha: &str,
        publication: &ReviewPublication,
    ) -> Result<PostedReview, ForgeError> {
        validate_repo(repo)?;
        if pull_request == 0 {
            return Err(ForgeError(
                "pull_request は 1 以上でなければなりません".to_string(),
            ));
        }
        let head_sha = validate_sha(head_sha, "head_sha")?.to_string();
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;

        let check_url = format!("{api_base}/repos/{repo}/check-runs");
        let check_body = serde_json::json!({
            "name": publication.check_name,
            "head_sha": head_sha,
            "status": "completed",
            "conclusion": publication.check_conclusion,
            "output": {
                "title": publication.check_title,
                "summary": publication.body,
            },
        });
        let check_response = self.send_request(
            Method::POST,
            &check_url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            Some(&check_body),
            RetryPolicy::NoRetry,
        )?;
        let check_run_id = parse_id_response(check_response, "check-run")?;

        let comment_id = if let Some(comment_body) = &publication.comment_body {
            let review_url = format!("{api_base}/repos/{repo}/pulls/{pull_request}/reviews");
            let review_body = serde_json::json!({
                "commit_id": head_sha,
                "body": comment_body,
                "event": "COMMENT",
            });
            let review_response = self.send_request(
                Method::POST,
                &review_url,
                GITHUB_JSON_ACCEPT,
                Some(&token),
                Some(&review_body),
                RetryPolicy::NoRetry,
            )?;
            Some(parse_id_response(review_response, "review")?)
        } else {
            None
        };

        Ok(PostedReview {
            check_run_id,
            comment_id,
        })
    }

    fn fetch_sweep_snapshot(&self, repo: &str) -> Result<SweepSnapshot, ForgeError> {
        validate_repo(repo)?;
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;

        let repo_url = format!("{api_base}/repos/{repo}");
        let repo_info: RepoResponse = self.get_json(&repo_url, GITHUB_JSON_ACCEPT, &token)?;
        let default_branch = repo_info.default_branch;
        if default_branch.trim().is_empty() {
            return Err(ForgeError(
                "GitHub リポジトリの default_branch が空でした".to_string(),
            ));
        }
        let encoded_branch = encode_path_segment(&default_branch);
        let branch_url = format!("{api_base}/repos/{repo}/commits/{encoded_branch}");
        let branch_commit: CommitResponse =
            self.get_json(&branch_url, GITHUB_JSON_ACCEPT, &token)?;
        let main_sha = validate_sha(&branch_commit.sha, "default branch の sha")?.to_string();
        let main_checks = self.fetch_check_runs(repo, &main_sha, &token)?;

        let mut pull_requests = Vec::new();
        let mut prs_done = false;
        for page in 1..=MAX_PAGE_COUNT {
            let url = format!("{api_base}/repos/{repo}/pulls?state=open&per_page=100&page={page}");
            let items: Vec<SweepPullResponse> = self.get_json(&url, GITHUB_JSON_ACCEPT, &token)?;
            let count = items.len();
            for item in items {
                let head_sha = validate_sha(&item.head.sha, "PR head.sha")?.to_string();
                let updated_at = parse_timestamp(&item.updated_at, "PR の updated_at")?;
                let checks = self.fetch_check_runs(repo, &head_sha, &token)?;
                pull_requests.push(SweepPullRequest {
                    number: item.number,
                    title: item.title,
                    author: actor_login(item.user),
                    draft: item.draft,
                    updated_at,
                    head_sha,
                    checks,
                });
            }
            if count < 100 {
                prs_done = true;
                break;
            }
        }
        if !prs_done {
            return Err(ForgeError(
                "GitHub open PRs のページ数が上限を超えました".to_string(),
            ));
        }
        pull_requests.sort_by_key(|pull_request| pull_request.number);

        let mut issues = Vec::new();
        for page in 1..=MAX_SWEEP_ISSUE_PAGES {
            let url = format!(
                "{api_base}/repos/{repo}/issues?state=all&per_page=100&page={page}&sort=updated&direction=desc"
            );
            let items: Vec<SweepIssueResponse> = self.get_json(&url, GITHUB_JSON_ACCEPT, &token)?;
            let count = items.len();
            for item in items {
                let SweepIssueResponse {
                    number,
                    title,
                    body,
                    state,
                    user,
                    assignees,
                    created_at,
                    updated_at,
                    comments: comment_count,
                    pull_request,
                } = item;
                if pull_request.is_some() {
                    continue;
                }
                let body = body.unwrap_or_default();
                let comments = if body.contains(SWEEP_ISSUE_MARKER) && comment_count > 0 {
                    self.fetch_issue_comments(repo, number, comment_count, &token)?
                } else {
                    Vec::new()
                };
                let assignees = assignees
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|actor| actor.login)
                    .filter(|login| !login.is_empty())
                    .collect();
                let created_at = parse_timestamp(&created_at, "issue の created_at")?;
                let updated_at = parse_timestamp(&updated_at, "issue の updated_at")?;
                issues.push(SweepIssue {
                    number,
                    title,
                    body,
                    state,
                    author: actor_login(user),
                    assignees,
                    created_at,
                    updated_at,
                    comments,
                });
            }
            if count < 100 {
                break;
            }
        }

        Ok(SweepSnapshot {
            repo: repo.to_string(),
            default_branch,
            main_sha,
            main_checks,
            pull_requests,
            issues,
        })
    }

    fn fetch_closed_pull_requests(&self, repo: &str) -> Result<Vec<ClosedPullRequest>, ForgeError> {
        validate_repo(repo)?;
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;
        let mut closed = Vec::new();
        let mut done = false;
        for page in 1..=MAX_SWEEP_CLOSED_PR_PAGES {
            let url = format!(
                "{api_base}/repos/{repo}/pulls?state=closed&per_page=100&sort=updated&direction=desc&page={page}"
            );
            let items: Vec<ClosedPullResponse> = self.get_json(&url, GITHUB_JSON_ACCEPT, &token)?;
            let count = items.len();
            for item in items {
                let merged = match item.merged_at.as_deref() {
                    Some(value) if !value.trim().is_empty() => {
                        parse_timestamp(value, "closed PR の merged_at")?;
                        true
                    }
                    _ => false,
                };
                let merge_commit_sha = item
                    .merge_commit_sha
                    .map(|sha| sha.trim().to_string())
                    .filter(|sha| !sha.is_empty());
                closed.push(ClosedPullRequest {
                    number: item.number,
                    title: item.title,
                    body: item.body.unwrap_or_default(),
                    merged,
                    merge_commit_sha,
                });
            }
            if count < 100 {
                done = true;
                break;
            }
        }
        if !done {
            return Err(ForgeError(
                "GitHub closed PRs のページ数が上限を超えました".to_string(),
            ));
        }
        closed.sort_by_key(|pull_request| pull_request.number);
        Ok(closed)
    }

    fn create_issue(
        &self,
        repo: &str,
        issue: &NewSweepIssue,
    ) -> Result<CreatedSweepIssue, ForgeError> {
        validate_repo(repo)?;
        let trimmed_title = issue.title.trim();
        if trimmed_title.is_empty() {
            return Err(ForgeError("issue の title は空にできません".to_string()));
        }
        if trimmed_title.chars().count() > 256 {
            return Err(ForgeError(
                "issue の title は 256 文字以内にしてください".to_string(),
            ));
        }
        if issue.body.trim().is_empty() {
            return Err(ForgeError("issue の body は空にできません".to_string()));
        }
        let token = self.installation_token()?;
        let url = format!("{}/repos/{repo}/issues", self.config.api_base_url);
        let body = serde_json::json!({
            "title": issue.title,
            "body": issue.body,
        });
        let response = self.send_request(
            Method::POST,
            &url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            Some(&body),
            RetryPolicy::NoRetry,
        )?;
        let parsed: CreatedIssueResponse = parse_json_response(response, "issue 作成")?;
        if parsed.number == 0 {
            return Err(ForgeError(
                "GitHub issue 作成レスポンスの number が 0 でした".to_string(),
            ));
        }
        Ok(CreatedSweepIssue {
            number: parsed.number,
            author: actor_login(parsed.user),
        })
    }

    fn comment_issue(
        &self,
        repo: &str,
        issue_number: u64,
        body: &str,
    ) -> Result<CreatedSweepComment, ForgeError> {
        validate_repo(repo)?;
        if issue_number == 0 {
            return Err(ForgeError(
                "issue_number は 1 以上でなければなりません".to_string(),
            ));
        }
        if body.trim().is_empty() {
            return Err(ForgeError(
                "issue コメントの body は空にできません".to_string(),
            ));
        }
        let token = self.installation_token()?;
        let url = format!(
            "{}/repos/{repo}/issues/{issue_number}/comments",
            self.config.api_base_url
        );
        let request_body = serde_json::json!({ "body": body });
        let response = self.send_request(
            Method::POST,
            &url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            Some(&request_body),
            RetryPolicy::NoRetry,
        )?;
        let parsed: CreatedCommentResponse = parse_json_response(response, "issue コメント作成")?;
        Ok(CreatedSweepComment {
            id: parsed.id,
            author: actor_login(parsed.user),
        })
    }

    fn fetch_open_issues(&self, repo: &str) -> Result<Vec<ForgeIssue>, ForgeError> {
        validate_repo(repo)?;
        self.fetch_open_issues_pages(repo, None)
    }

    fn fetch_issue(&self, repo: &str, issue_number: u64) -> Result<ForgeIssue, ForgeError> {
        validate_repo(repo)?;
        if issue_number == 0 {
            return Err(ForgeError(
                "issue_number は 1 以上でなければなりません".to_string(),
            ));
        }
        let token = self.installation_token()?;
        let url = format!(
            "{}/repos/{repo}/issues/{issue_number}",
            self.config.api_base_url
        );
        let item: OpenIssueResponse = self.get_json(&url, GITHUB_JSON_ACCEPT, &token)?;
        let labels = item
            .labels
            .unwrap_or_default()
            .into_iter()
            .filter_map(|label| label.name)
            .filter(|name| !name.is_empty())
            .collect();
        Ok(ForgeIssue {
            number: item.number,
            title: item.title,
            body: item.body.unwrap_or_default(),
            state: item.state,
            labels,
        })
    }

    fn fetch_open_issues_with_label(
        &self,
        repo: &str,
        label: &str,
    ) -> Result<Vec<ForgeIssue>, ForgeError> {
        validate_repo(repo)?;
        validate_issue_label(label)?;
        self.fetch_open_issues_pages(repo, Some(label))
    }

    fn remove_issue_label(
        &self,
        repo: &str,
        issue_number: u64,
        label: &str,
    ) -> Result<(), ForgeError> {
        validate_repo(repo)?;
        if issue_number == 0 {
            return Err(ForgeError(
                "issue_number は 1 以上でなければなりません".to_string(),
            ));
        }
        validate_issue_label(label)?;
        let token = self.installation_token()?;
        let url = format!(
            "{}/repos/{repo}/issues/{issue_number}/labels/{}",
            self.config.api_base_url,
            encode_path_segment(label)
        );
        self.send_request(
            Method::DELETE,
            &url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            None,
            RetryPolicy::Retryable,
        )?;
        Ok(())
    }

    fn fetch_default_branch(&self, repo: &str) -> Result<String, ForgeError> {
        validate_repo(repo)?;
        let token = self.installation_token()?;
        let repo_url = format!("{}/repos/{repo}", self.config.api_base_url);
        let repo_info: RepoResponse = self.get_json(&repo_url, GITHUB_JSON_ACCEPT, &token)?;
        let default_branch = repo_info.default_branch;
        validate_base_branch(&default_branch)?;
        Ok(default_branch)
    }

    fn fetch_base_policy(
        &self,
        repo: &str,
        base_branch: &str,
    ) -> Result<Vec<TaskFile>, ForgeError> {
        validate_repo(repo)?;
        validate_base_branch(base_branch)?;
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;
        let encoded_branch = encode_path_segment(base_branch);
        let commit_url = format!("{api_base}/repos/{repo}/commits/{encoded_branch}");
        let commit: CommitResponse = self.get_json(&commit_url, GITHUB_JSON_ACCEPT, &token)?;
        let base_sha = validate_sha(&commit.sha, "base branch の sha")?.to_string();
        self.fetch_policy_files(repo, &base_sha, &token)
    }

    fn fetch_build_base(&self, repo: &str, base_branch: &str) -> Result<BuildBase, ForgeError> {
        validate_repo(repo)?;
        validate_base_branch(base_branch)?;
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;

        let encoded_branch = encode_path_segment(base_branch);
        let commit_url = format!("{api_base}/repos/{repo}/commits/{encoded_branch}");
        let commit: CommitResponse = self.get_json(&commit_url, GITHUB_JSON_ACCEPT, &token)?;
        let base_sha = validate_sha(&commit.sha, "base branch の sha")?.to_string();

        let policy_files = self.fetch_policy_files(repo, &base_sha, &token)?;
        let snapshot = snapshot_config_from_files(&policy_files);
        let tarball_url = format!("{api_base}/repos/{repo}/tarball/{base_sha}");
        let tarball = self.get_tarball(&tarball_url, &token)?;
        let force_include: HashSet<String> =
            policy_files.iter().map(|file| file.path.clone()).collect();
        let repo_files = extract_head_snapshot(&tarball, &snapshot, &force_include)?;

        Ok(BuildBase {
            repo: repo.to_string(),
            base_branch: base_branch.to_string(),
            base_sha,
            policy_files,
            repo_files,
        })
    }

    fn create_pull_request(
        &self,
        request: &NewPullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        validate_repo(&request.repo)?;
        let base_sha = validate_sha(&request.base_sha, "base_sha")?.to_string();
        validate_pull_request_branch(&request.base_branch)?;
        validate_pull_request_branch(&request.branch)?;
        if request.title.trim().is_empty() {
            return Err(ForgeError("PR の title は空にできません".to_string()));
        }
        if request.title.chars().count() > 256 {
            return Err(ForgeError(
                "PR の title は 256 文字以内にしてください".to_string(),
            ));
        }
        if request.body.trim().is_empty() {
            return Err(ForgeError("PR の body は空にできません".to_string()));
        }
        if request.commit_message.trim().is_empty() {
            return Err(ForgeError("commit_message は空にできません".to_string()));
        }
        validate_pull_request_changes(&request.changes)?;

        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;
        let repo = request.repo.as_str();

        let mut blob_shas: HashMap<&str, String> = HashMap::new();
        let blob_url = format!("{api_base}/repos/{repo}/git/blobs");
        for change in &request.changes {
            if matches!(change.status.as_str(), "A" | "M") {
                let encoded_content = base64::engine::general_purpose::STANDARD
                    .encode(change.content.as_deref().unwrap_or_default());
                let body = serde_json::json!({
                    "content": encoded_content,
                    "encoding": "base64",
                });
                let response: GitObjectShaResponse = self.post_json(
                    &blob_url,
                    &token,
                    &body,
                    "blob 作成",
                    RetryPolicy::Retryable,
                )?;
                let blob_sha = validate_sha(&response.sha, "blob sha")?.to_string();
                blob_shas.insert(change.path.as_str(), blob_sha);
            }
        }

        let base_commit_url = format!("{api_base}/repos/{repo}/git/commits/{base_sha}");
        let base_commit: GitCommitTreeResponse =
            self.get_json(&base_commit_url, GITHUB_JSON_ACCEPT, &token)?;
        let base_tree_sha =
            validate_sha(&base_commit.tree.sha, "base commit tree.sha")?.to_string();

        let mut tree_entries = Vec::with_capacity(request.changes.len());
        for change in &request.changes {
            let entry_sha = if change.status == "D" {
                serde_json::Value::Null
            } else {
                let blob_sha = blob_shas
                    .get(change.path.as_str())
                    .ok_or_else(|| ForgeError("blob sha が見つかりません".to_string()))?;
                serde_json::Value::String(blob_sha.clone())
            };
            tree_entries.push(serde_json::json!({
                "path": change.path,
                "mode": "100644",
                "type": "blob",
                "sha": entry_sha,
            }));
        }
        let tree_url = format!("{api_base}/repos/{repo}/git/trees");
        let tree_body = serde_json::json!({
            "base_tree": base_tree_sha,
            "tree": tree_entries,
        });
        let tree_response: GitObjectShaResponse = self.post_json(
            &tree_url,
            &token,
            &tree_body,
            "tree 作成",
            RetryPolicy::Retryable,
        )?;
        let new_tree_sha = validate_sha(&tree_response.sha, "tree sha")?.to_string();

        let create_commit_url = format!("{api_base}/repos/{repo}/git/commits");
        let commit_body = serde_json::json!({
            "message": request.commit_message,
            "tree": new_tree_sha,
            "parents": [base_sha.as_str()],
        });
        let commit_response: GitObjectShaResponse = self.post_json(
            &create_commit_url,
            &token,
            &commit_body,
            "commit 作成",
            RetryPolicy::Retryable,
        )?;
        let new_commit_sha = validate_sha(&commit_response.sha, "commit sha")?.to_string();

        let refs_url = format!("{api_base}/repos/{repo}/git/refs");
        let refs_body = serde_json::json!({
            "ref": format!("refs/heads/{}", request.branch),
            "sha": new_commit_sha.as_str(),
        });
        let refs_response = self.send_request(
            Method::POST,
            &refs_url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            Some(&refs_body),
            RetryPolicy::NoRetry,
        )?;
        let _ = refs_response.bytes();

        let pull_url = format!("{api_base}/repos/{repo}/pulls");
        let pull_body = serde_json::json!({
            "title": request.title,
            "body": request.body,
            "head": request.branch,
            "base": request.base_branch,
            "draft": false,
        });
        let pull_response: CreatedPullResponse = self.post_json(
            &pull_url,
            &token,
            &pull_body,
            "PR 作成",
            RetryPolicy::NoRetry,
        )?;
        if pull_response.number == 0 {
            return Err(ForgeError(
                "GitHub PR 作成レスポンスの number が 0 でした".to_string(),
            ));
        }
        if pull_response.node_id.is_empty() {
            return Err(ForgeError(
                "GitHub PR 作成レスポンスの node_id が空でした".to_string(),
            ));
        }
        if pull_response.html_url.is_empty() {
            return Err(ForgeError(
                "GitHub PR 作成レスポンスの html_url が空でした".to_string(),
            ));
        }
        Ok(CreatedPullRequest {
            number: pull_response.number,
            node_id: pull_response.node_id,
            head_sha: new_commit_sha,
            branch: request.branch.clone(),
            html_url: pull_response.html_url,
        })
    }

    fn update_pull_request(
        &self,
        request: &UpdatePullRequest,
    ) -> Result<CreatedPullRequest, ForgeError> {
        validate_repo(&request.repo)?;
        if request.pull_request == 0 {
            return Err(ForgeError(
                "pull_request は 1 以上でなければなりません".to_string(),
            ));
        }
        let parent_sha = validate_sha(&request.parent_sha, "parent_sha")?.to_string();
        let tree_base_sha = match request.tree_base_sha.as_deref() {
            Some(sha) => Some(validate_sha(sha, "tree_base_sha")?.to_string()),
            None => None,
        };
        validate_pull_request_branch(&request.branch)?;
        if request.commit_message.trim().is_empty() {
            return Err(ForgeError("commit_message は空にできません".to_string()));
        }
        validate_pull_request_changes(&request.changes)?;

        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;
        let repo = request.repo.as_str();

        let pull_url = format!("{api_base}/repos/{repo}/pulls/{}", request.pull_request);
        let pull: UpdatePullResponse = self.get_json(&pull_url, GITHUB_JSON_ACCEPT, &token)?;
        let current_head = validate_sha(&pull.head.sha, "PR head.sha")?;
        if current_head != parent_sha.as_str() {
            return Err(ForgeError(
                "PR の head SHA が parent_sha と一致しません".to_string(),
            ));
        }
        if let Some(head_ref) = pull.head.ref_name.as_deref() {
            if head_ref != request.branch {
                return Err(ForgeError(
                    "PR の head branch が branch と一致しません".to_string(),
                ));
            }
        }
        if pull.node_id.is_empty() {
            return Err(ForgeError(
                "GitHub PR レスポンスの node_id が空でした".to_string(),
            ));
        }
        if pull.html_url.is_empty() {
            return Err(ForgeError(
                "GitHub PR レスポンスの html_url が空でした".to_string(),
            ));
        }

        let mut blob_shas: HashMap<&str, String> = HashMap::new();
        let blob_url = format!("{api_base}/repos/{repo}/git/blobs");
        for change in &request.changes {
            if matches!(change.status.as_str(), "A" | "M") {
                let encoded_content = base64::engine::general_purpose::STANDARD
                    .encode(change.content.as_deref().unwrap_or_default());
                let body = serde_json::json!({
                    "content": encoded_content,
                    "encoding": "base64",
                });
                let response: GitObjectShaResponse = self.post_json(
                    &blob_url,
                    &token,
                    &body,
                    "blob 作成",
                    RetryPolicy::Retryable,
                )?;
                let blob_sha = validate_sha(&response.sha, "blob sha")?.to_string();
                blob_shas.insert(change.path.as_str(), blob_sha);
            }
        }

        let tree_base_commit_sha = tree_base_sha.as_deref().unwrap_or(parent_sha.as_str());
        let base_commit_url = format!("{api_base}/repos/{repo}/git/commits/{tree_base_commit_sha}");
        let base_commit: GitCommitTreeResponse =
            self.get_json(&base_commit_url, GITHUB_JSON_ACCEPT, &token)?;
        let base_tree_sha =
            validate_sha(&base_commit.tree.sha, "base commit tree.sha")?.to_string();

        let mut tree_entries = Vec::with_capacity(request.changes.len());
        for change in &request.changes {
            let entry_sha = if change.status == "D" {
                serde_json::Value::Null
            } else {
                let blob_sha = blob_shas
                    .get(change.path.as_str())
                    .ok_or_else(|| ForgeError("blob sha が見つかりません".to_string()))?;
                serde_json::Value::String(blob_sha.clone())
            };
            tree_entries.push(serde_json::json!({
                "path": change.path,
                "mode": "100644",
                "type": "blob",
                "sha": entry_sha,
            }));
        }
        let tree_url = format!("{api_base}/repos/{repo}/git/trees");
        let tree_body = serde_json::json!({
            "base_tree": base_tree_sha,
            "tree": tree_entries,
        });
        let tree_response: GitObjectShaResponse = self.post_json(
            &tree_url,
            &token,
            &tree_body,
            "tree 作成",
            RetryPolicy::Retryable,
        )?;
        let new_tree_sha = validate_sha(&tree_response.sha, "tree sha")?.to_string();

        let create_commit_url = format!("{api_base}/repos/{repo}/git/commits");
        let parents: Vec<&str> = match tree_base_sha.as_deref() {
            Some(base_sha) if base_sha != parent_sha => vec![parent_sha.as_str(), base_sha],
            _ => vec![parent_sha.as_str()],
        };
        let commit_body = serde_json::json!({
            "message": request.commit_message,
            "tree": new_tree_sha,
            "parents": parents,
        });
        let commit_response: GitObjectShaResponse = self.post_json(
            &create_commit_url,
            &token,
            &commit_body,
            "commit 作成",
            RetryPolicy::Retryable,
        )?;
        let new_commit_sha = validate_sha(&commit_response.sha, "commit sha")?.to_string();

        let encoded_branch = request
            .branch
            .split('/')
            .map(encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        let update_ref_url = format!("{api_base}/repos/{repo}/git/refs/heads/{encoded_branch}");
        let update_ref_body = serde_json::json!({
            "sha": new_commit_sha.as_str(),
            "force": false,
        });
        let update_ref_response = self.send_request(
            Method::PATCH,
            &update_ref_url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            Some(&update_ref_body),
            RetryPolicy::Retryable,
        )?;
        let _ = update_ref_response.bytes();

        Ok(CreatedPullRequest {
            number: request.pull_request,
            node_id: pull.node_id,
            head_sha: new_commit_sha,
            branch: request.branch.clone(),
            html_url: pull.html_url,
        })
    }

    fn merge_pull_request(
        &self,
        repo: &str,
        pull_request: u64,
        head_sha: &str,
    ) -> Result<MergeOutcome, ForgeError> {
        validate_repo(repo)?;
        if pull_request == 0 {
            return Err(ForgeError(
                "pull_request は 1 以上でなければなりません".to_string(),
            ));
        }
        let head_sha = validate_sha(head_sha, "head_sha")?.to_string();
        let token = self.installation_token()?;
        let api_base = &self.config.api_base_url;

        let pull_url = format!("{api_base}/repos/{repo}/pulls/{pull_request}");
        let pull: MergePullResponse = self.get_json(&pull_url, GITHUB_JSON_ACCEPT, &token)?;
        let current_head = validate_sha(&pull.head.sha, "PR head.sha")?;
        if current_head != head_sha.as_str() {
            return Err(ForgeError(
                "PR の head SHA が指定した head_sha と一致しません".to_string(),
            ));
        }

        if pull.draft {
            return Err(ForgeError("draft PR はマージできません".to_string()));
        }
        if pull.mergeable == Some(false) {
            return Err(ForgeError(
                "PR が base ブランチとコンフリクトしているためマージできません".to_string(),
            ));
        }

        let merge_url = format!("{api_base}/repos/{repo}/pulls/{pull_request}/merge");
        let merge_body = serde_json::json!({
            "sha": head_sha.as_str(),
            "merge_method": "squash",
        });
        let response = self.send_request(
            Method::PUT,
            &merge_url,
            GITHUB_JSON_ACCEPT,
            Some(&token),
            Some(&merge_body),
            RetryPolicy::Retryable,
        )?;
        let merge: MergeResponse = parse_json_response(response, "PR merge")?;
        if !merge.merged {
            return Err(ForgeError(
                "GitHub が PR をマージしませんでした".to_string(),
            ));
        }
        Ok(MergeOutcome {
            merged: true,
            sha: merge.sha,
        })
    }
}

#[derive(Serialize)]
struct AppClaims {
    iss: u64,
    iat: i64,
    exp: i64,
}

#[derive(Deserialize)]
struct AccessTokenResponse {
    token: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct GitRef {
    sha: String,
}

#[derive(Deserialize)]
struct PullRequestResponse {
    head: GitRef,
    base: GitRef,
}

#[derive(Deserialize)]
struct CompareResponse {
    merge_base_commit: GitRef,
}

#[derive(Deserialize)]
struct RepoResponse {
    default_branch: String,
}

#[derive(Deserialize)]
struct CommitResponse {
    sha: String,
}

#[derive(Deserialize)]
struct GitCommitTreeResponse {
    tree: GitRef,
}

#[derive(Deserialize)]
struct GitObjectShaResponse {
    sha: String,
}

#[derive(Deserialize)]
struct CreatedPullResponse {
    number: u64,
    node_id: String,
    html_url: String,
}

#[derive(Deserialize)]
struct MergePullResponse {
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    mergeable: Option<bool>,
    head: GitRef,
}

#[derive(Deserialize)]
struct UpdatePullResponse {
    node_id: String,
    html_url: String,
    head: UpdatePullHead,
}

#[derive(Deserialize)]
struct UpdatePullHead {
    sha: String,
    #[serde(rename = "ref", default)]
    ref_name: Option<String>,
}

#[derive(Deserialize)]
struct MergeResponse {
    merged: bool,
    #[serde(default)]
    sha: Option<String>,
}

#[derive(Deserialize)]
struct Actor {
    #[serde(default)]
    login: Option<String>,
}

#[derive(Deserialize)]
struct CheckRunsResponse {
    #[serde(default)]
    total_count: Option<u64>,
    #[serde(default)]
    check_runs: Vec<CheckRunResponse>,
}

#[derive(Deserialize)]
struct CheckRunResponse {
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct SweepPullResponse {
    number: u64,
    title: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    user: Option<Actor>,
    updated_at: String,
    head: GitRef,
}

#[derive(Deserialize)]
struct ClosedPullResponse {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
}

#[derive(Deserialize)]
struct OpenIssueResponse {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    state: String,
    #[serde(default)]
    labels: Option<Vec<IssueLabelResponse>>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct IssueLabelResponse {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct SweepIssueResponse {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    state: String,
    #[serde(default)]
    user: Option<Actor>,
    #[serde(default)]
    assignees: Option<Vec<Actor>>,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    comments: u64,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct SweepCommentResponse {
    id: u64,
    #[serde(default)]
    user: Option<Actor>,
    #[serde(default)]
    body: Option<String>,
    created_at: String,
}

#[derive(Deserialize)]
struct CreatedIssueResponse {
    number: u64,
    #[serde(default)]
    user: Option<Actor>,
}

#[derive(Deserialize)]
struct CreatedCommentResponse {
    id: u64,
    #[serde(default)]
    user: Option<Actor>,
}

#[derive(Deserialize)]
struct PullFileResponse {
    filename: String,
    status: String,
    #[serde(default)]
    previous_filename: Option<String>,
}

#[derive(Deserialize)]
struct GitTreeResponse {
    tree: Vec<TreeEntry>,
    truncated: bool,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Deserialize)]
struct GitBlobResponse {
    content: String,
    encoding: String,
}

#[derive(Deserialize)]
struct IdResponse {
    id: IdValue,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IdValue {
    Number(serde_json::Number),
    String(String),
}

impl IdValue {
    fn into_string(self) -> String {
        match self {
            IdValue::Number(number) => number.to_string(),
            IdValue::String(value) => value,
        }
    }
}

fn convert_pull_file(file: PullFileResponse) -> Result<ChangedFile, ForgeError> {
    let status = match file.status.as_str() {
        "added" => "A",
        "removed" => "D",
        "modified" => "M",
        "renamed" => "R",
        "copied" => "C",
        "changed" => "M",
        "unchanged" => "M",
        _ => {
            return Err(ForgeError(
                "GitHub API が未対応の PR ファイルステータスを返しました".to_string(),
            ));
        }
    };
    let old_path = file.previous_filename.filter(|path| !path.is_empty());
    Ok(ChangedFile {
        status: status.to_string(),
        path: file.filename,
        old_path,
    })
}

/// `Retry-After` の秒数表現を解釈する。HTTP-date など解釈できない値は指数バックオフに任せる。
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs = value.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs))
}

fn parse_id_response(response: Response, label: &str) -> Result<String, ForgeError> {
    let bytes = response
        .bytes()
        .map_err(|_| ForgeError(format!("GitHub {label} レスポンスを読み取れませんでした")))?;
    let parsed: IdResponse = serde_json::from_slice(&bytes)
        .map_err(|_| ForgeError(format!("GitHub {label} レスポンスを解釈できませんでした")))?;
    Ok(parsed.id.into_string())
}

fn parse_json_response<T: DeserializeOwned>(
    response: Response,
    label: &str,
) -> Result<T, ForgeError> {
    let bytes = response
        .bytes()
        .map_err(|_| ForgeError(format!("GitHub {label} レスポンスを読み取れませんでした")))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ForgeError(format!("GitHub {label} レスポンスを解釈できませんでした")))
}

fn convert_issue_comment(comment: SweepCommentResponse) -> Result<SweepIssueComment, ForgeError> {
    let created_at = parse_timestamp(&comment.created_at, "issue comment の created_at")?;
    Ok(SweepIssueComment {
        id: comment.id,
        author: actor_login(comment.user),
        body: comment.body.unwrap_or_default(),
        created_at,
    })
}

fn actor_login(actor: Option<Actor>) -> String {
    actor.and_then(|actor| actor.login).unwrap_or_default()
}

fn parse_timestamp(value: &str, field: &str) -> Result<u64, ForgeError> {
    let unix = parse_rfc3339_unix(value)
        .ok_or_else(|| ForgeError(format!("GitHub の {field} を解釈できませんでした")))?;
    u64::try_from(unix).map_err(|_| ForgeError(format!("GitHub の {field} が負の時刻でした")))
}

fn encode_path_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn validate_repo(repo: &str) -> Result<(), ForgeError> {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some() || !is_safe_repo_segment(owner) || !is_safe_repo_segment(name) {
        return Err(ForgeError(
            "repo は owner/name 形式で指定してください".to_string(),
        ));
    }
    Ok(())
}

fn validate_issue_label(label: &str) -> Result<(), ForgeError> {
    if label.trim().is_empty() || label.len() > 256 || label.chars().any(char::is_control) {
        return Err(ForgeError(
            "label は空でなく制御文字を含まない必要があります".to_string(),
        ));
    }
    Ok(())
}

fn validate_base_branch(branch: &str) -> Result<(), ForgeError> {
    if branch.trim().is_empty() || branch.chars().any(char::is_control) {
        return Err(ForgeError(
            "base_branch は空でなく制御文字を含まない必要があります".to_string(),
        ));
    }
    Ok(())
}

fn validate_pull_request_branch(branch: &str) -> Result<(), ForgeError> {
    let allowed_characters = branch
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'/'));
    let safe_segments = branch
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if branch.is_empty()
        || !allowed_characters
        || !safe_segments
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("..")
    {
        return Err(ForgeError(
            "branch は安全な英数字と -._/ で指定してください".to_string(),
        ));
    }
    Ok(())
}

fn validate_pull_request_changes(changes: &[ForgeFileChange]) -> Result<(), ForgeError> {
    if changes.is_empty() {
        return Err(ForgeError("changes は 1 件以上必要です".to_string()));
    }
    let mut seen_paths = HashSet::new();
    for change in changes {
        validate_repo_relative_path(&change.path)?;
        if !seen_paths.insert(change.path.as_str()) {
            return Err(ForgeError(
                "changes に同じ path が重複しています".to_string(),
            ));
        }
        match change.status.as_str() {
            "A" | "M" => {
                if change.content.is_none() {
                    return Err(ForgeError(
                        "status A/M の change には content が必要です".to_string(),
                    ));
                }
            }
            "D" => {
                if change.content.is_some() {
                    return Err(ForgeError(
                        "status D の change に content は指定できません".to_string(),
                    ));
                }
            }
            _ => {
                return Err(ForgeError(
                    "change の status は A/M/D のいずれかです".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn is_safe_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn validate_sha<'a>(sha: &'a str, field: &str) -> Result<&'a str, ForgeError> {
    if sha.is_empty() || sha.len() > 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ForgeError(format!("{field} が 16 進 SHA ではありません")));
    }
    Ok(sha)
}

fn is_policy_path(path: &str) -> bool {
    path == "AGENTS.md" || path == "docs/code-review-policy.md" || path.starts_with(".agents/")
}

fn validate_repo_relative_path(path: &str) -> Result<(), ForgeError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(|character| character.is_control())
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(ForgeError("GitHub のパスが安全ではありません".to_string()));
    }
    Ok(())
}

fn snapshot_config_from_files(policy_files: &[TaskFile]) -> Snapshot {
    policy_files
        .iter()
        .find(|file| file.path == ".agents/factory.json")
        .and_then(|file| FactoryConfig::from_slice(&file.content).ok())
        .map(|config| config.snapshot)
        .unwrap_or_default()
}

fn read_stream_limited<R: Read>(
    mut reader: R,
    limit: u64,
    label: &str,
) -> Result<Vec<u8>, ForgeError> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; STREAM_READ_CHUNK_BYTES];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|_| ForgeError(format!("{label} を読み取れませんでした")))?;
        if read == 0 {
            break;
        }
        if (bytes.len() as u64).saturating_add(read as u64) > limit {
            return Err(ForgeError(format!(
                "{label} のサイズが上限 ({limit} バイト) を超えています"
            )));
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Ok(bytes)
}

fn extract_head_snapshot(
    tarball: &[u8],
    snapshot: &Snapshot,
    force_include_paths: &HashSet<String>,
) -> Result<Vec<TaskFile>, ForgeError> {
    let decoder = GzDecoder::new(tarball);
    let mut archive = Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|_| ForgeError("head の tarball を読み取れませんでした".to_string()))?;
    let mut files = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in entries {
        let mut entry = entry.map_err(|_| {
            ForgeError("head の tarball エントリを読み取れませんでした".to_string())
        })?;
        let kind = entry.header().entry_type();
        if !matches!(kind, tar::EntryType::Regular | tar::EntryType::Continuous) {
            continue;
        }
        let relative = {
            let raw_path = entry.path().map_err(|_| {
                ForgeError("head の tarball のパスを読み取れませんでした".to_string())
            })?;
            let Some(path_str) = raw_path.to_str() else {
                return Err(ForgeError(
                    "head の tarball に UTF-8 ではないパスがあります".to_string(),
                ));
            };
            strip_tarball_prefix(path_str)?
        };
        let Some(relative) = relative else {
            continue;
        };
        let force_include = force_include_paths.contains(&relative);
        if !force_include && is_snapshot_excluded(&relative, &snapshot.exclude_paths) {
            continue;
        }
        if entry.size() > snapshot.max_file_bytes {
            continue;
        }
        let mut content = Vec::new();
        entry.read_to_end(&mut content).map_err(|_| {
            ForgeError("head の tarball ファイルを読み取れませんでした".to_string())
        })?;
        if content.len() as u64 > snapshot.max_file_bytes {
            continue;
        }
        total_bytes = total_bytes.saturating_add(content.len() as u64);
        if total_bytes > snapshot.max_total_bytes {
            return Err(ForgeError(format!(
                "スナップショットの総サイズが上限 ({} バイト) を超えています",
                snapshot.max_total_bytes
            )));
        }
        files.push(TaskFile {
            path: relative,
            content,
        });
    }
    Ok(files)
}

fn strip_tarball_prefix(path: &str) -> Result<Option<String>, ForgeError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(|character| character.is_control())
    {
        return Err(ForgeError(
            "head の tarball に安全でないパスがあります".to_string(),
        ));
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut segments = path.split('/');
    let prefix = segments.next().unwrap_or("");
    if prefix.is_empty() || prefix == "." || prefix == ".." {
        return Err(ForgeError(
            "head の tarball に安全でないパスがあります".to_string(),
        ));
    }
    let mut rest = Vec::new();
    for segment in segments {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ForgeError(
                "head の tarball に安全でないパスがあります".to_string(),
            ));
        }
        rest.push(segment);
    }
    if rest.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rest.join("/")))
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    let separator = value.find(['T', 't'])?;
    let date = &value[..separator];
    let rest = &value[separator + 1..];

    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }

    let (time_part, offset_secs) =
        if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
            (stripped, 0i64)
        } else {
            let index = rest.rfind(['+', '-'])?;
            let (time, offset) = rest.split_at(index);
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let offset = &offset[1..];
            let (hours, minutes) = offset.split_once(':')?;
            let hours: i64 = hours.parse().ok()?;
            let minutes: i64 = minutes.parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            (time, sign * (hours * 3600 + minutes * 60))
        };

    let time_without_fraction = time_part.split('.').next()?;
    let mut time_parts = time_without_fraction.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86400 + hour * 3600 + minute * 60 + second - offset_secs)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = (if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    }) / 400;
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::Forge;
    use crate::publication::build_publication;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::pkcs8::EncodePrivateKey;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use zli_factory_core::{Finding, ReviewResult, Severity, Verdict};
    use zli_factory_worker::CiState;

    const APP_ID: u64 = 4242;
    const INSTALLATION_ID: u64 = 777;
    const TOKEN: &str = "ghs_installation_token_for_tests";

    fn fake_private_key_marker() -> String {
        ["-----BEGIN ", "PRIVATE KEY-----"].concat()
    }

    const BASE_SHA: &str = "1111111111111111111111111111111111111111";
    const HEAD_SHA: &str = "2222222222222222222222222222222222222222";
    const MERGE_BASE_SHA: &str = "3333333333333333333333333333333333333333";

    const SWEEP_MAIN_SHA: &str = "4444444444444444444444444444444444444444";
    const SWEEP_PR_5_SHA: &str = "5555555555555555555555555555555555555555";
    const SWEEP_PR_12_SHA: &str = "6666666666666666666666666666666666666666";
    const SWEEP_DEFAULT_BRANCH: &str = "release/1.0";

    const BLOB_AGENTS: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BLOB_POLICY_DOC: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BLOB_FACTORY_CONFIG: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const BLOB_TOOL_SH: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const BLOB_LINK: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const BLOB_HUGE: &str = "ffffffffffffffffffffffffffffffffffffffff";

    const AGENTS_CONTENT: &str = "# Agents\nbase policy\n";
    const POLICY_DOC_CONTENT: &str = "# Review policy\n";
    const FACTORY_CONFIG_CONTENT: &str = "{\"version\":\"1\"}\n";
    const TOOL_SH_CONTENT: &str = "#!/bin/sh\necho hi\n";
    const RAW_DIFF: &[u8] = b"diff --git a/src/app.js b/src/app.js\n+console.log(1);\n";

    #[derive(Clone)]
    struct MockRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    impl MockRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .get(&name.to_ascii_lowercase())
                .map(String::as_str)
        }

        fn json_body(&self) -> Value {
            serde_json::from_slice(&self.body).expect("request body should be JSON")
        }
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn json(status: u16, value: Value) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: serde_json::to_vec(&value).expect("serialize JSON response"),
            }
        }

        fn bytes(status: u16, body: Vec<u8>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body,
            }
        }

        fn text(status: u16, body: &str) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: body.as_bytes().to_vec(),
            }
        }

        fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }
    }

    struct MockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<MockRequest>>>,
    }

    impl MockServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let address = listener.local_addr().expect("mock server address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_for_thread = Arc::clone(&requests);
            let handler = Arc::new(handler);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    let Ok(clone) = stream.try_clone() else {
                        continue;
                    };
                    let Ok(request) = read_mock_request(clone) else {
                        continue;
                    };
                    let response = handler(&request);
                    requests_for_thread
                        .lock()
                        .expect("lock mock requests")
                        .push(request);
                    write_mock_response(stream, response);
                }
            });
            Self {
                base_url: format!("http://{address}"),
                requests,
            }
        }

        fn requests(&self) -> Vec<MockRequest> {
            self.requests.lock().expect("lock mock requests").clone()
        }

        fn request_count(&self, method: &str, path: &str) -> usize {
            self.requests()
                .iter()
                .filter(|request| request.method == method && request.path == path)
                .count()
        }
    }

    fn read_mock_request(stream: TcpStream) -> std::io::Result<MockRequest> {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty request",
            ));
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }
        Ok(MockRequest {
            method,
            path,
            headers,
            body,
        })
    }

    fn write_mock_response(mut stream: TcpStream, response: MockResponse) {
        let reason = match response.status {
            200 => "OK",
            201 => "Created",
            302 => "Found",
            403 => "Forbidden",
            404 => "Not Found",
            406 => "Not Acceptable",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason);
        for (name, value) in &response.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            response.body.len()
        ));
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&response.body);
        let _ = stream.flush();
    }

    fn test_key_pems() -> (String, String) {
        static PEMS: OnceLock<(String, String)> = OnceLock::new();
        PEMS.get_or_init(|| {
            let mut rng = rand::thread_rng();
            let key = rsa::RsaPrivateKey::new(&mut rng, 2048).expect("generate test RSA key");
            let pkcs8 = key
                .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
                .expect("encode PKCS#8 PEM")
                .to_string();
            let pkcs1 = key
                .to_pkcs1_pem(rsa::pkcs1::LineEnding::LF)
                .expect("encode PKCS#1 PEM")
                .to_string();
            (pkcs8, pkcs1)
        })
        .clone()
    }

    fn test_config(server: &MockServer, private_key_pem: String) -> GitHubAppConfig {
        GitHubAppConfig {
            api_base_url: server.base_url.clone(),
            app_id: APP_ID,
            installation_id: INSTALLATION_ID,
            private_key_pem,
            timeout_secs: 10,
        }
    }

    fn base64_with_newline(bytes: &[u8]) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        if encoded.len() > 12 {
            format!("{}\n{}\n", &encoded[..12], &encoded[12..])
        } else {
            format!("{encoded}\n")
        }
    }

    fn build_tarball_with_files(prefix: &str, files: Vec<(String, Vec<u8>)>) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);

        let mut dir_header = tar::Header::new_gnu();
        dir_header.set_entry_type(tar::EntryType::Directory);
        dir_header.set_mode(0o755);
        dir_header.set_size(0);
        dir_header.set_mtime(0);
        builder
            .append_data(&mut dir_header, format!("{prefix}/"), std::io::empty())
            .expect("append directory");

        for (relative, content) in files {
            let path = format!("{prefix}/{relative}");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            header.set_size(content.len() as u64);
            header.set_mtime(0);
            builder
                .append_data(&mut header, path, content.as_slice())
                .expect("append file");
        }

        let link_path = format!("{prefix}/link-to-readme");
        let mut link_header = tar::Header::new_gnu();
        link_header.set_entry_type(tar::EntryType::Symlink);
        link_header.set_mode(0o777);
        link_header.set_size(0);
        link_header.set_mtime(0);
        builder
            .append_link(&mut link_header, link_path, "README.md")
            .expect("append symlink");

        let encoder = builder.into_inner().expect("finish tar");
        encoder.finish().expect("finish gzip")
    }

    fn build_head_tarball() -> Vec<u8> {
        let prefix = format!("octo-demo-{HEAD_SHA}");
        build_tarball_with_files(
            &prefix,
            vec![
                ("README.md".to_string(), b"hello head\n".to_vec()),
                ("src/app.js".to_string(), b"console.log(1);\n".to_vec()),
                (
                    ".agents/factory.json".to_string(),
                    b"{\"version\":\"1\",\"head\":true}\n".to_vec(),
                ),
            ],
        )
    }

    #[test]
    fn fetch_review_loads_all_inputs_and_caches_token() {
        let (pkcs8_pem, _) = test_key_pems();
        let tarball = build_head_tarball();
        let tarball_for_server = tarball.clone();

        let mut page1_files = vec![
            json!({"filename": "src/new_name.rs", "status": "renamed", "previous_filename": "src/old_name.rs"}),
        ];
        for index in 0..99 {
            page1_files.push(json!({
                "filename": format!("src/file_{index:02}.rs"),
                "status": "modified",
            }));
        }
        let page1_json = Value::Array(page1_files);
        let page2_json = json!([
            {"filename": "docs/removed.md", "status": "removed"},
            {"filename": "docs/added.md", "status": "added"},
            {"filename": "docs/copy.md", "status": "copied", "previous_filename": "docs/orig.md"},
            {"filename": "docs/changed.md", "status": "changed"},
        ]);
        let tree_json = json!({
            "tree": [
                {"path": "AGENTS.md", "mode": "100644", "type": "blob", "sha": BLOB_AGENTS, "size": AGENTS_CONTENT.len()},
                {"path": "docs/code-review-policy.md", "mode": "100644", "type": "blob", "sha": BLOB_POLICY_DOC, "size": POLICY_DOC_CONTENT.len()},
                {"path": ".agents/factory.json", "mode": "100644", "type": "blob", "sha": BLOB_FACTORY_CONFIG, "size": FACTORY_CONFIG_CONTENT.len()},
                {"path": ".agents/tool.sh", "mode": "100755", "type": "blob", "sha": BLOB_TOOL_SH, "size": TOOL_SH_CONTENT.len()},
                {"path": ".agents/link", "mode": "120000", "type": "blob", "sha": BLOB_LINK, "size": 4},
                {"path": ".agents/subdir", "mode": "040000", "type": "tree", "sha": "9999999999999999999999999999999999999999"},
                {"path": ".agents/huge.txt", "mode": "100644", "type": "blob", "sha": BLOB_HUGE, "size": MAX_POLICY_FILE_BYTES as u64 + 1},
                {"path": "src/app.js", "mode": "100644", "type": "blob", "sha": "8888888888888888888888888888888888888888", "size": 10},
            ],
            "truncated": false,
        });
        let blob_agents_json = json!({
            "content": base64_with_newline(AGENTS_CONTENT.as_bytes()),
            "encoding": "base64",
        });
        let blob_policy_json = json!({
            "content": base64_with_newline(POLICY_DOC_CONTENT.as_bytes()),
            "encoding": "base64",
        });
        let blob_factory_json = json!({
            "content": base64_with_newline(FACTORY_CONFIG_CONTENT.as_bytes()),
            "encoding": "base64",
        });
        let blob_tool_json = json!({
            "content": base64_with_newline(TOOL_SH_CONTENT.as_bytes()),
            "encoding": "base64",
        });

        let server = MockServer::start(move |request| {
            let method = request.method.as_str();
            let path = request.path.as_str();
            match (method, path) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/7") => MockResponse::json(
                    200,
                    json!({
                        "head": {"sha": HEAD_SHA},
                        "base": {"sha": BASE_SHA},
                    }),
                ),
                ("GET", p) if p == format!("/repos/octo/demo/compare/{BASE_SHA}...{HEAD_SHA}") => {
                    MockResponse::json(200, json!({"merge_base_commit": {"sha": MERGE_BASE_SHA}}))
                }
                ("GET", p)
                    if p == format!("/repos/octo/demo/compare/{MERGE_BASE_SHA}...{HEAD_SHA}") =>
                {
                    if request.header("accept") == Some(GITHUB_DIFF_ACCEPT) {
                        MockResponse::bytes(200, RAW_DIFF.to_vec())
                    } else {
                        MockResponse::text(406, "diff accept header required")
                    }
                }
                ("GET", "/repos/octo/demo/pulls/7/files?per_page=100&page=1") => {
                    MockResponse::json(200, page1_json.clone())
                }
                ("GET", "/repos/octo/demo/pulls/7/files?per_page=100&page=2") => {
                    MockResponse::json(200, page2_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_AGENTS}") => {
                    MockResponse::json(200, blob_agents_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_POLICY_DOC}") => {
                    MockResponse::json(200, blob_policy_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_FACTORY_CONFIG}") => {
                    MockResponse::json(200, blob_factory_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_TOOL_SH}") => {
                    MockResponse::json(200, blob_tool_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/tarball/{HEAD_SHA}") => {
                    MockResponse::bytes(302, Vec::new())
                        .header("Location", "/codeload/octo-demo.tar.gz")
                }
                ("GET", "/codeload/octo-demo.tar.gz") => {
                    MockResponse::bytes(200, tarball_for_server.clone())
                        .header("Content-Type", "application/gzip")
                }
                ("GET", p)
                    if p == format!(
                        "/repos/octo/demo/commits/{HEAD_SHA}/check-runs?per_page=100&page=1"
                    ) =>
                {
                    MockResponse::json(
                        200,
                        json!({
                            "total_count": 2,
                            "check_runs": [
                                {"name": "ci", "status": "completed", "conclusion": "success"},
                                {"name": "lint", "status": "in_progress", "conclusion": null}
                            ]
                        }),
                    )
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });

        let config = test_config(&server, pkcs8_pem);
        let forge = GitHubForge::new(config).expect("construct forge");
        let review = forge.fetch_review("octo/demo", 7).expect("fetch review");

        assert_eq!(review.repo, "octo/demo");
        assert_eq!(review.pull_request, 7);
        assert_eq!(review.base_sha, BASE_SHA);
        assert_eq!(review.head_sha, HEAD_SHA);
        assert_eq!(review.merge_base_sha, MERGE_BASE_SHA);
        assert_eq!(review.raw_diff, RAW_DIFF);
        assert_eq!(review.ci_status.state, CiState::Pending);
        assert_eq!(review.ci_status.checks.len(), 2);
        assert_eq!(review.ci_status.checks[1].name, "lint");
        assert_eq!(review.changed_files.len(), 104);
        assert_eq!(
            review.changed_files[0],
            ChangedFile {
                status: "R".to_string(),
                path: "src/new_name.rs".to_string(),
                old_path: Some("src/old_name.rs".to_string()),
            }
        );
        assert!(review.changed_files[1..100].iter().all(|file| {
            file.status == "M" && file.old_path.is_none() && file.path.starts_with("src/file_")
        }));
        let tail = &review.changed_files[100..];
        assert!(tail.contains(&ChangedFile {
            status: "D".to_string(),
            path: "docs/removed.md".to_string(),
            old_path: None,
        }));
        assert!(tail.contains(&ChangedFile {
            status: "A".to_string(),
            path: "docs/added.md".to_string(),
            old_path: None,
        }));
        assert!(tail.contains(&ChangedFile {
            status: "C".to_string(),
            path: "docs/copy.md".to_string(),
            old_path: Some("docs/orig.md".to_string()),
        }));
        assert!(tail.contains(&ChangedFile {
            status: "M".to_string(),
            path: "docs/changed.md".to_string(),
            old_path: None,
        }));

        let policy_paths: Vec<&str> = review
            .policy_files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            policy_paths,
            vec![
                ".agents/factory.json",
                ".agents/tool.sh",
                "AGENTS.md",
                "docs/code-review-policy.md",
            ]
        );
        assert_eq!(
            review.policy_files[0].content,
            FACTORY_CONFIG_CONTENT.as_bytes()
        );
        assert_eq!(review.policy_files[1].content, TOOL_SH_CONTENT.as_bytes());
        assert_eq!(review.policy_files[2].content, AGENTS_CONTENT.as_bytes());
        assert_eq!(
            review.policy_files[3].content,
            POLICY_DOC_CONTENT.as_bytes()
        );

        assert_eq!(review.repo_files.len(), 3);
        let repo_file = |path: &str| {
            review
                .repo_files
                .iter()
                .find(|file| file.path == path)
                .unwrap_or_else(|| panic!("missing repo file {path}"))
        };
        assert_eq!(repo_file("README.md").content, b"hello head\n");
        assert_eq!(repo_file("src/app.js").content, b"console.log(1);\n");
        assert_eq!(
            repo_file(".agents/factory.json").content,
            b"{\"version\":\"1\",\"head\":true}\n"
        );
        assert!(review
            .repo_files
            .iter()
            .all(|file| !file.path.starts_with(&format!("octo-demo-{HEAD_SHA}"))));
        assert!(review
            .repo_files
            .iter()
            .all(|file| file.path != "link-to-readme"));

        let requests = server.requests();
        let token_requests: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| request.path == "/app/installations/777/access_tokens")
            .collect();
        assert_eq!(token_requests.len(), 1);
        let token_request = token_requests[0];
        assert_eq!(token_request.method, "POST");
        assert_eq!(
            token_request.header("accept"),
            Some("application/vnd.github+json")
        );
        assert_eq!(
            token_request.header("x-github-api-version"),
            Some("2022-11-28")
        );
        assert_eq!(
            token_request.header("user-agent"),
            Some("zli-factory-control-plane")
        );
        let jwt = token_request
            .header("authorization")
            .expect("app jwt header")
            .strip_prefix("Bearer ")
            .expect("bearer app jwt");
        assert_eq!(jwt.split('.').count(), 3);
        let header_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(jwt.split('.').next().expect("jwt header"))
            .expect("decode jwt header");
        let header_json: Value = serde_json::from_slice(&header_bytes).expect("jwt header json");
        assert_eq!(header_json["alg"], "RS256");
        let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(jwt.split('.').nth(1).expect("jwt payload"))
            .expect("decode jwt payload");
        let payload: Value = serde_json::from_slice(&payload_bytes).expect("jwt payload json");
        assert_eq!(payload["iss"], APP_ID);
        let now = unix_now();
        let issued_at = payload["iat"].as_i64().expect("iat");
        let expires_at = payload["exp"].as_i64().expect("exp");
        assert!((now - 120..=now).contains(&issued_at));
        assert!((now + 480..=now + 600).contains(&expires_at));

        let expected_auth = format!("Bearer {TOKEN}");
        for request in requests
            .iter()
            .filter(|request| request.path != "/app/installations/777/access_tokens")
        {
            assert_eq!(
                request.header("authorization"),
                Some(expected_auth.as_str())
            );
            assert_eq!(request.header("x-github-api-version"), Some("2022-11-28"));
            assert_eq!(
                request.header("user-agent"),
                Some("zli-factory-control-plane")
            );
            assert!(request.header("accept").is_some());
        }
        assert!(requests.iter().any(|request| {
            request.path == format!("/repos/octo/demo/compare/{MERGE_BASE_SHA}...{HEAD_SHA}")
                && request.header("accept") == Some(GITHUB_DIFF_ACCEPT)
        }));
        assert!(!requests
            .iter()
            .any(|request| request.path.contains(BLOB_LINK)));
        assert!(!requests
            .iter()
            .any(|request| request.path.contains(BLOB_HUGE)));
        assert!(!requests
            .iter()
            .any(|request| request.path.contains("page=3")));

        let review_again = forge.fetch_review("octo/demo", 7).expect("second fetch");
        assert_eq!(review_again.head_sha, HEAD_SHA);
        assert_eq!(
            server.request_count("POST", "/app/installations/777/access_tokens"),
            1
        );
    }

    #[test]
    fn post_review_posts_shadow_check_run_and_only_comments_when_requested() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("POST", "/repos/octo/demo/check-runs") => {
                        MockResponse::json(201, json!({"id": 12345}))
                    }
                    ("POST", "/repos/octo/demo/pulls/7/reviews") => {
                        MockResponse::json(200, json!({"id": 67890}))
                    }
                    _ => MockResponse::text(404, "unexpected request"),
                },
            );

        let config = test_config(&server, pkcs8_pem);
        let forge = GitHubForge::new(config).expect("construct forge");

        let result = ReviewResult {
            verdict: Verdict::ChangesRequired,
            summary: "修正が必要".to_string(),
            findings: vec![Finding {
                severity: Severity::P2,
                path: "src/app.js".to_string(),
                line: 2,
                summary: "代入になっています".to_string(),
                rationale: "理由".to_string(),
            }],
        };
        let publication = build_publication(&result, true);
        assert_eq!(publication.check_conclusion, "neutral");
        assert!(publication.check_title.starts_with("[shadow]"));
        assert!(publication.comment_body.is_some());

        let posted = forge
            .post_review("octo/demo", 7, HEAD_SHA, &publication)
            .expect("post review");
        assert_eq!(
            posted,
            PostedReview {
                check_run_id: "12345".to_string(),
                comment_id: Some("67890".to_string()),
            }
        );

        let pass_result = ReviewResult {
            verdict: Verdict::Pass,
            summary: "問題なし".to_string(),
            findings: Vec::new(),
        };
        let pass_publication = build_publication(&pass_result, true);
        assert_eq!(pass_publication.check_conclusion, "neutral");
        assert!(pass_publication.check_title.starts_with("[shadow]"));
        assert!(pass_publication.comment_body.is_none());

        let posted_without_comment = forge
            .post_review("octo/demo", 8, HEAD_SHA, &pass_publication)
            .expect("post review without comment");
        assert_eq!(
            posted_without_comment,
            PostedReview {
                check_run_id: "12345".to_string(),
                comment_id: None,
            }
        );

        let requests = server.requests();
        let check_requests: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| request.path == "/repos/octo/demo/check-runs")
            .collect();
        assert_eq!(check_requests.len(), 2);
        let check_body = check_requests[0].json_body();
        assert_eq!(check_body["name"], "zli-factory/review");
        assert_eq!(check_body["head_sha"], HEAD_SHA);
        assert_eq!(check_body["status"], "completed");
        assert_eq!(check_body["conclusion"], "neutral");
        assert_eq!(check_body["output"]["title"], publication.check_title);
        assert_eq!(check_body["output"]["summary"], publication.body);

        let review_requests: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| request.path.contains("/reviews"))
            .collect();
        assert_eq!(review_requests.len(), 1);
        assert_eq!(review_requests[0].path, "/repos/octo/demo/pulls/7/reviews");
        let review_body = review_requests[0].json_body();
        assert_eq!(review_body["commit_id"], HEAD_SHA);
        assert_eq!(
            review_body["body"],
            publication.comment_body.clone().expect("comment body")
        );
        assert_eq!(review_body["event"], "COMMENT");
        let serialized_review = review_body.to_string();
        assert!(!serialized_review.contains("APPROVE"));
        assert!(!serialized_review.contains("REQUEST_CHANGES"));

        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/app/installations/777/access_tokens")
                .count(),
            1
        );
        let expected_auth = format!("Bearer {TOKEN}");
        for request in requests
            .iter()
            .filter(|request| !request.path.ends_with("/access_tokens"))
        {
            assert_eq!(
                request.header("authorization"),
                Some(expected_auth.as_str())
            );
            assert_eq!(
                request.header("accept"),
                Some("application/vnd.github+json")
            );
            assert_eq!(request.header("x-github-api-version"), Some("2022-11-28"));
            assert_eq!(
                request.header("user-agent"),
                Some("zli-factory-control-plane")
            );
        }
    }

    #[test]
    fn expired_cached_token_is_refreshed() {
        let (pkcs8_pem, _) = test_key_pems();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_server = Arc::clone(&counter);
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => {
                    let count = counter_for_server.fetch_add(1, Ordering::SeqCst) + 1;
                    let expires_at = if count == 1 {
                        "2000-01-01T00:00:00Z"
                    } else {
                        "2099-01-01T00:00:00Z"
                    };
                    MockResponse::json(
                        200,
                        json!({
                            "token": format!("ghs_refreshed_{count}"),
                            "expires_at": expires_at,
                        }),
                    )
                }
                ("POST", "/repos/octo/demo/check-runs") => {
                    MockResponse::json(201, json!({"id": 1}))
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });

        let config = test_config(&server, pkcs8_pem);
        let forge = GitHubForge::new(config).expect("construct forge");
        let publication = ReviewPublication {
            check_name: "zli-factory/review".to_string(),
            check_title: "[shadow] zli-factory/review: pass".to_string(),
            check_conclusion: "neutral".to_string(),
            body: "body".to_string(),
            comment_body: None,
        };
        forge
            .post_review("octo/demo", 7, HEAD_SHA, &publication)
            .expect("first post");
        forge
            .post_review("octo/demo", 7, HEAD_SHA, &publication)
            .expect("second post");

        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/app/installations/777/access_tokens")
                .count(),
            2
        );
        let check_requests: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| request.path == "/repos/octo/demo/check-runs")
            .collect();
        assert_eq!(check_requests.len(), 2);
        assert_eq!(
            check_requests[0].header("authorization"),
            Some("Bearer ghs_refreshed_1")
        );
        assert_eq!(
            check_requests[1].header("authorization"),
            Some("Bearer ghs_refreshed_2")
        );
    }

    #[test]
    fn errors_do_not_leak_tokens_or_private_keys() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({
                            "token": "ghs_super_secret_token_value",
                            "expires_at": "2099-01-01T00:00:00Z",
                        }),
                    ),
                    ("GET", "/repos/octo/demo/pulls/7") => MockResponse::text(
                        403,
                        &format!(
                            "denied ghs_super_secret_token_value {}",
                            fake_private_key_marker()
                        ),
                    ),
                    _ => {
                        MockResponse::text(500, "unexpected body with ghs_super_secret_token_value")
                    }
                },
            );

        let config = test_config(&server, pkcs8_pem.clone());
        let forge = GitHubForge::new(config).expect("construct forge");
        let error = forge
            .fetch_review("octo/demo", 7)
            .expect_err("api error expected");
        let message = error.to_string();
        assert!(message.contains("403"));
        assert!(!message.contains("ghs_super_secret_token_value"));
        assert!(!message.contains("PRIVATE KEY"));
        assert!(!message.contains("ghs_installation_token"));
        let requests = server.requests();
        let token_request = requests
            .iter()
            .find(|request| request.path == "/app/installations/777/access_tokens")
            .expect("token request");
        let jwt = token_request
            .header("authorization")
            .expect("jwt header")
            .strip_prefix("Bearer ")
            .expect("bearer jwt");
        assert!(!jwt.is_empty());
        assert!(!message.contains(jwt));

        let failing_token_server = MockServer::start(|_| {
            MockResponse::text(500, "{\"token\":\"ghs_should_not_leak_from_token_body\"}")
        });
        let failing_forge = GitHubForge::new(test_config(&failing_token_server, pkcs8_pem.clone()))
            .expect("construct forge with failing server");
        let token_error = failing_forge
            .fetch_review("octo/demo", 7)
            .expect_err("token error expected");
        let token_message = token_error.to_string();
        assert!(token_message.contains("500"));
        assert!(!token_message.contains("ghs_should_not_leak_from_token_body"));
        assert!(!token_message.contains("PRIVATE KEY"));

        let marker = format!("{}\nnot-a-real-key-marker\n", fake_private_key_marker());
        let key_error = match GitHubForge::new(test_config(&server, marker.to_string())) {
            Ok(_) => panic!("invalid key should fail"),
            Err(error) => error,
        };
        let key_message = key_error.to_string();
        assert!(!key_message.contains("not-a-real-key-marker"));
        assert!(!key_message.contains("PRIVATE KEY"));

        let debug_config = GitHubAppConfig {
            api_base_url: "https://api.github.com".to_string(),
            app_id: APP_ID,
            installation_id: INSTALLATION_ID,
            private_key_pem: marker.to_string(),
            timeout_secs: 10,
        };
        let debug_output = format!("{debug_config:?}");
        assert!(!debug_output.contains("not-a-real-key-marker"));
        assert!(debug_output.contains("<redacted>"));
    }

    #[test]
    fn accepts_pkcs1_pem_and_validates_inputs() {
        let (_, pkcs1_pem) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("GET", "/repos/octo/demo/pulls/7") => MockResponse::json(
                        200,
                        json!({
                            "head": {"sha": HEAD_SHA},
                            "base": {"sha": BASE_SHA},
                        }),
                    ),
                    _ => MockResponse::text(404, "not found"),
                },
            );

        let config = test_config(&server, pkcs1_pem);
        let forge = GitHubForge::new(config).expect("construct forge with PKCS#1 key");
        let error = forge
            .fetch_review("octo/demo", 7)
            .expect_err("compare is missing");
        assert!(error.to_string().contains("404"));
        assert_eq!(
            server.request_count("POST", "/app/installations/777/access_tokens"),
            1
        );
        let request_count_after_fetch = server.requests().len();
        assert_eq!(request_count_after_fetch, 3);

        assert!(forge.fetch_review("invalid", 7).is_err());
        assert!(forge.fetch_review("octo/demo/extra", 7).is_err());
        assert!(forge.fetch_review("octo/..", 7).is_err());
        assert!(forge.fetch_review("octo/demo", 0).is_err());
        let publication = ReviewPublication {
            check_name: "zli-factory/review".to_string(),
            check_title: "[shadow] zli-factory/review: pass".to_string(),
            check_conclusion: "neutral".to_string(),
            body: "body".to_string(),
            comment_body: None,
        };
        assert!(forge
            .post_review("octo/demo", 7, "not-a-sha", &publication)
            .is_err());
        assert!(forge
            .post_review("octo/demo", 0, HEAD_SHA, &publication)
            .is_err());
        assert_eq!(server.requests().len(), request_count_after_fetch);
    }

    #[test]
    fn missing_api_fields_and_unsafe_tarball_paths_are_errors() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("GET", "/repos/octo/demo/pulls/7") => {
                        MockResponse::json(200, json!({"head": {"sha": HEAD_SHA}}))
                    }
                    _ => MockResponse::text(404, "not found"),
                },
            );
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let error = forge
            .fetch_review("octo/demo", 7)
            .expect_err("missing base field must fail");
        assert!(error.to_string().contains("解釈できません"));

        assert!(strip_tarball_prefix("/etc/passwd").is_err());
        assert!(strip_tarball_prefix("../etc/passwd").is_err());
        assert!(strip_tarball_prefix("prefix/../../evil").is_err());
        assert!(strip_tarball_prefix("prefix/./file").is_err());
        assert!(strip_tarball_prefix("prefix\\file").is_err());
        assert_eq!(
            strip_tarball_prefix("prefix/src/app.js").expect("safe path"),
            Some("src/app.js".to_string())
        );
        assert_eq!(strip_tarball_prefix("prefix/").expect("prefix dir"), None);
    }

    #[test]
    fn parses_rfc3339_timestamps() {
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_unix("2026-12-26T01:02:03Z"),
            Some(1_798_246_923)
        );
        assert_eq!(parse_rfc3339_unix("1970-01-01T09:00:00+09:00"), Some(0));
        assert_eq!(parse_rfc3339_unix("not-a-timestamp"), None);
    }

    #[test]
    fn encodes_path_segments_safely() {
        assert_eq!(encode_path_segment("main"), "main");
        assert_eq!(encode_path_segment("release/1.0"), "release%2F1.0");
        assert_eq!(
            encode_path_segment("feature/a b~c_d-e.f"),
            "feature%2Fa%20b~c_d-e.f"
        );
        assert_eq!(
            encode_path_segment("ブランチ"),
            "%E3%83%96%E3%83%A9%E3%83%B3%E3%83%81"
        );
    }

    #[test]
    fn fetch_sweep_snapshot_fetches_all_sources_with_paging() {
        let (pkcs8_pem, _) = test_key_pems();

        let mut main_checks_page1 = vec![json!({
            "name": "ci/build",
            "status": "completed",
            "conclusion": "failure",
        })];
        for index in 1..100 {
            main_checks_page1.push(json!({
                "name": format!("ci/job-{index}"),
                "status": "completed",
                "conclusion": "success",
            }));
        }
        let main_checks_page2 = vec![json!({
            "name": "ci/lint",
            "status": "in_progress",
            "conclusion": null,
        })];

        let pulls_page1 = json!([
            {
                "number": 12,
                "title": "Fix flaky test",
                "user": null,
                "updated_at": "2026-12-25T00:00:00Z",
                "head": {"sha": SWEEP_PR_12_SHA},
            },
            {
                "number": 5,
                "title": "Add feature",
                "draft": true,
                "user": {"login": "alice"},
                "updated_at": "2026-12-24T12:30:00Z",
                "head": {"sha": SWEEP_PR_5_SHA},
            },
        ]);

        let mut issues_page1 = vec![
            json!({
                "number": 500,
                "title": "Sweep: red main",
                "body": "<!-- zli-factory-sweep:red-main -->\nmain is red",
                "state": "open",
                "user": {"login": "zli-factory[bot]"},
                "assignees": [{"login": "alice"}, {"login": "bob"}],
                "created_at": "2026-12-20T00:00:00Z",
                "updated_at": "2026-12-26T00:00:00Z",
                "comments": 2,
            }),
            json!({
                "number": 401,
                "title": "Normal issue",
                "body": null,
                "state": "open",
                "user": {"login": "carol"},
                "assignees": null,
                "created_at": "2026-12-19T00:00:00Z",
                "updated_at": "2026-12-25T00:00:00Z",
                "comments": 3,
            }),
            json!({
                "number": 77,
                "title": "A pull request in the issues list",
                "body": "pr body",
                "state": "open",
                "user": {"login": "dave"},
                "created_at": "2026-12-18T00:00:00Z",
                "updated_at": "2026-12-24T12:30:00Z",
                "comments": 0,
                "pull_request": {"url": "https://api.github.com/repos/octo/demo/pulls/77"},
            }),
        ];
        for index in 0..97 {
            let number = 600 + index;
            issues_page1.push(json!({
                "number": number,
                "title": format!("Filler {number}"),
                "body": "filler",
                "state": "open",
                "user": {"login": "user"},
                "assignees": [],
                "created_at": "2026-12-17T00:00:00Z",
                "updated_at": "2026-12-17T00:00:00Z",
                "comments": 0,
            }));
        }
        assert_eq!(issues_page1.len(), 100);
        let issues_page2 = json!([
            {
                "number": 502,
                "title": "Sweep: stale PR",
                "body": "<!-- zli-factory-sweep:stale-pr -->\nold",
                "state": "closed",
                "assignees": [{"login": "alice"}],
                "created_at": "2026-12-20T00:00:00Z",
                "updated_at": "2026-12-24T12:30:00Z",
                "comments": 0,
            },
            {
                "number": 402,
                "title": "Closed normal",
                "body": "closed normal",
                "state": "closed",
                "user": {"login": "eve"},
                "created_at": "2026-12-18T00:00:00Z",
                "updated_at": "2026-12-25T00:00:00Z",
                "comments": 1,
            },
        ]);

        let server = MockServer::start(move |request| {
            let method = request.method.as_str();
            let path = request.path.as_str();
            match (method, path) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo") => {
                    MockResponse::json(200, json!({"default_branch": SWEEP_DEFAULT_BRANCH}))
                }
                ("GET", "/repos/octo/demo/commits/release%2F1.0") => {
                    MockResponse::json(200, json!({"sha": SWEEP_MAIN_SHA}))
                }
                ("GET", p)
                    if p == format!(
                        "/repos/octo/demo/commits/{SWEEP_MAIN_SHA}/check-runs?per_page=100&page=1"
                    ) =>
                {
                    MockResponse::json(
                        200,
                        json!({"total_count": 101, "check_runs": main_checks_page1.clone()}),
                    )
                }
                ("GET", p)
                    if p == format!(
                        "/repos/octo/demo/commits/{SWEEP_MAIN_SHA}/check-runs?per_page=100&page=2"
                    ) =>
                {
                    MockResponse::json(
                        200,
                        json!({"total_count": 101, "check_runs": main_checks_page2.clone()}),
                    )
                }
                ("GET", p)
                    if p == format!(
                        "/repos/octo/demo/commits/{SWEEP_PR_5_SHA}/check-runs?per_page=100&page=1"
                    ) || p
                        == format!(
                            "/repos/octo/demo/commits/{SWEEP_PR_12_SHA}/check-runs?per_page=100&page=1"
                        ) =>
                {
                    MockResponse::json(
                        200,
                        json!({
                            "total_count": 2,
                            "check_runs": [
                                {
                                    "name": "ci/test",
                                    "status": "completed",
                                    "conclusion": "success",
                                },
                                {
                                    "name": "zli-factory/review",
                                    "status": "completed",
                                    "conclusion": null,
                                },
                            ],
                        }),
                    )
                }
                ("GET", "/repos/octo/demo/pulls?state=open&per_page=100&page=1") => {
                    MockResponse::json(200, pulls_page1.clone())
                }
                (
                    "GET",
                    "/repos/octo/demo/issues?state=all&per_page=100&page=1&sort=updated&direction=desc",
                ) => MockResponse::json(200, Value::Array(issues_page1.clone())),
                (
                    "GET",
                    "/repos/octo/demo/issues?state=all&per_page=100&page=2&sort=updated&direction=desc",
                ) => MockResponse::json(200, issues_page2.clone()),
                ("GET", "/repos/octo/demo/issues/500/comments?per_page=100&page=1") => {
                    MockResponse::json(
                        200,
                        json!([
                            {
                                "id": 9001,
                                "user": {"login": "alice"},
                                "body": "looking",
                                "created_at": "2026-12-21T00:00:00Z",
                            },
                            {
                                "id": 9002,
                                "user": null,
                                "body": null,
                                "created_at": "2026-12-22T00:00:00Z",
                            },
                        ]),
                    )
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });

        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let snapshot = forge
            .fetch_sweep_snapshot("octo/demo")
            .expect("fetch sweep snapshot");

        assert_eq!(snapshot.repo, "octo/demo");
        assert_eq!(snapshot.default_branch, SWEEP_DEFAULT_BRANCH);
        assert_eq!(snapshot.main_sha, SWEEP_MAIN_SHA);
        assert_eq!(snapshot.main_checks.len(), 101);
        assert_eq!(
            snapshot.main_checks[0],
            SweepCheck {
                name: "ci/build".to_string(),
                status: "completed".to_string(),
                conclusion: Some("failure".to_string()),
            }
        );
        assert_eq!(
            snapshot.main_checks[100],
            SweepCheck {
                name: "ci/lint".to_string(),
                status: "in_progress".to_string(),
                conclusion: None,
            }
        );
        assert!(snapshot.main_checks[1..100].iter().all(|check| {
            check.name.starts_with("ci/job-")
                && check.status == "completed"
                && check.conclusion.as_deref() == Some("success")
        }));

        assert_eq!(snapshot.pull_requests.len(), 2);
        assert_eq!(
            snapshot.pull_requests[0],
            SweepPullRequest {
                number: 5,
                title: "Add feature".to_string(),
                author: "alice".to_string(),
                draft: true,
                updated_at: 1_798_115_400,
                head_sha: SWEEP_PR_5_SHA.to_string(),
                checks: vec![
                    SweepCheck {
                        name: "ci/test".to_string(),
                        status: "completed".to_string(),
                        conclusion: Some("success".to_string()),
                    },
                    SweepCheck {
                        name: "zli-factory/review".to_string(),
                        status: "completed".to_string(),
                        conclusion: None,
                    },
                ],
            }
        );
        assert_eq!(snapshot.pull_requests[1].number, 12);
        assert_eq!(snapshot.pull_requests[1].title, "Fix flaky test");
        assert_eq!(snapshot.pull_requests[1].author, "");
        assert!(!snapshot.pull_requests[1].draft);
        assert_eq!(snapshot.pull_requests[1].updated_at, 1_798_156_800);
        assert_eq!(snapshot.pull_requests[1].head_sha, SWEEP_PR_12_SHA);
        assert_eq!(snapshot.pull_requests[1].checks.len(), 2);
        assert_eq!(
            snapshot.pull_requests[1].checks[1],
            SweepCheck {
                name: "zli-factory/review".to_string(),
                status: "completed".to_string(),
                conclusion: None,
            }
        );

        assert_eq!(snapshot.issues.len(), 101);
        assert!(snapshot.issues.iter().all(|issue| issue.number != 77));
        let issue = |number: u64| {
            snapshot
                .issues
                .iter()
                .find(|issue| issue.number == number)
                .unwrap_or_else(|| panic!("missing issue {number}"))
        };
        let sweep_issue = issue(500);
        assert_eq!(sweep_issue.title, "Sweep: red main");
        assert_eq!(
            sweep_issue.body,
            "<!-- zli-factory-sweep:red-main -->\nmain is red"
        );
        assert_eq!(sweep_issue.state, "open");
        assert_eq!(sweep_issue.author, "zli-factory[bot]");
        assert_eq!(
            sweep_issue.assignees,
            vec!["alice".to_string(), "bob".to_string()]
        );
        assert_eq!(sweep_issue.created_at, 1_797_724_800);
        assert_eq!(sweep_issue.updated_at, 1_798_243_200);
        assert_eq!(sweep_issue.comments.len(), 2);
        assert_eq!(
            sweep_issue.comments[0],
            SweepIssueComment {
                id: 9001,
                author: "alice".to_string(),
                body: "looking".to_string(),
                created_at: 1_797_811_200,
            }
        );
        assert_eq!(
            sweep_issue.comments[1],
            SweepIssueComment {
                id: 9002,
                author: String::new(),
                body: String::new(),
                created_at: 1_797_897_600,
            }
        );

        let normal_open = issue(401);
        assert_eq!(normal_open.body, "");
        assert_eq!(normal_open.author, "carol");
        assert!(normal_open.assignees.is_empty());
        assert!(normal_open.comments.is_empty());
        assert_eq!(normal_open.created_at, 1_797_638_400);
        assert_eq!(normal_open.updated_at, 1_798_156_800);

        let closed_sweep = issue(502);
        assert_eq!(closed_sweep.state, "closed");
        assert_eq!(closed_sweep.author, "");
        assert_eq!(closed_sweep.assignees, vec!["alice".to_string()]);
        assert!(closed_sweep.comments.is_empty());

        let closed_normal = issue(402);
        assert_eq!(closed_normal.state, "closed");
        assert_eq!(closed_normal.author, "eve");
        assert!(closed_normal.assignees.is_empty());
        assert!(closed_normal.comments.is_empty());

        let requests = server.requests();
        let expected_auth = format!("Bearer {TOKEN}");
        for request in requests
            .iter()
            .filter(|request| request.path != "/app/installations/777/access_tokens")
        {
            assert_eq!(
                request.header("authorization"),
                Some(expected_auth.as_str())
            );
            assert_eq!(
                request.header("accept"),
                Some("application/vnd.github+json")
            );
            assert_eq!(request.header("x-github-api-version"), Some("2022-11-28"));
            assert_eq!(
                request.header("user-agent"),
                Some("zli-factory-control-plane")
            );
        }
        assert_eq!(
            server.request_count("POST", "/app/installations/777/access_tokens"),
            1
        );
        assert_eq!(
            server.request_count("GET", "/repos/octo/demo/commits/release%2F1.0"),
            1
        );
        assert_eq!(
            server.request_count(
                "GET",
                &format!(
                    "/repos/octo/demo/commits/{SWEEP_MAIN_SHA}/check-runs?per_page=100&page=2"
                )
            ),
            1
        );
        assert!(!requests.iter().any(|request| {
            request
                .path
                .contains(&format!("/commits/{SWEEP_MAIN_SHA}/check-runs"))
                && request.path.ends_with("page=3")
        }));
        assert_eq!(
            server.request_count(
                "GET",
                "/repos/octo/demo/pulls?state=open&per_page=100&page=1"
            ),
            1
        );
        assert!(!requests.iter().any(|request| {
            request.path.starts_with("/repos/octo/demo/pulls") && request.path.ends_with("page=2")
        }));
        assert!(requests.iter().any(|request| {
            request.path
                == "/repos/octo/demo/issues?state=all&per_page=100&page=2&sort=updated&direction=desc"
        }));
        assert!(!requests.iter().any(|request| {
            request.path.starts_with("/repos/octo/demo/issues?") && request.path.ends_with("page=3")
        }));
        assert_eq!(
            requests
                .iter()
                .filter(|request| {
                    request.path.starts_with("/repos/octo/demo/issues/")
                        && request.path.contains("/comments")
                })
                .count(),
            1
        );
        assert_eq!(
            server.request_count(
                "GET",
                "/repos/octo/demo/issues/500/comments?per_page=100&page=1"
            ),
            1
        );
    }

    #[test]
    fn fetch_issue_returns_closed_issue_by_number() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("GET", "/repos/octo/demo/issues/51") => MockResponse::json(
                        200,
                        json!({
                            "number": 51,
                            "title": "[feedback] 不具合",
                            "body": "本文",
                            "state": "closed",
                            "labels": [{"name": "bug"}],
                        }),
                    ),
                    _ => MockResponse::text(404, "unexpected request"),
                },
            );
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let issue = forge.fetch_issue("octo/demo", 51).expect("fetch issue");
        assert_eq!(issue.number, 51);
        assert_eq!(issue.title, "[feedback] 不具合");
        assert_eq!(issue.body, "本文");
        assert_eq!(issue.state, "closed");
        assert_eq!(issue.labels, vec!["bug"]);
    }

    #[test]
    fn create_issue_and_comment_issue_use_issue_endpoints_only() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("POST", "/repos/octo/demo/issues") => {
                        let body = request.json_body();
                        if body["title"] == "no-author" {
                            MockResponse::json(201, json!({"number": 124, "user": null}))
                        } else {
                            MockResponse::json(
                                201,
                                json!({"number": 123, "user": {"login": "zli-factory[bot]"}}),
                            )
                        }
                    }
                    ("POST", "/repos/octo/demo/issues/123/comments") => MockResponse::json(
                        201,
                        json!({"id": 456, "user": {"login": "zli-factory[bot]"}}),
                    ),
                    _ => MockResponse::text(404, "unexpected request"),
                },
            );
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");

        let created = forge
            .create_issue(
                "octo/demo",
                &NewSweepIssue {
                    title: "Sweep: red main".to_string(),
                    body: "details".to_string(),
                },
            )
            .expect("create issue");
        assert_eq!(
            created,
            CreatedSweepIssue {
                number: 123,
                author: "zli-factory[bot]".to_string(),
            }
        );

        let no_author = forge
            .create_issue(
                "octo/demo",
                &NewSweepIssue {
                    title: "no-author".to_string(),
                    body: "body".to_string(),
                },
            )
            .expect("create issue without author");
        assert_eq!(
            no_author,
            CreatedSweepIssue {
                number: 124,
                author: String::new(),
            }
        );

        let commented = forge
            .comment_issue("octo/demo", 123, "update body")
            .expect("comment issue");
        assert_eq!(
            commented,
            CreatedSweepComment {
                id: 456,
                author: "zli-factory[bot]".to_string(),
            }
        );

        let requests_before_validation = server.requests().len();
        let valid_issue = NewSweepIssue {
            title: "title".to_string(),
            body: "body".to_string(),
        };
        let validation_errors: Vec<ForgeError> = vec![
            forge
                .create_issue("invalid", &valid_issue)
                .expect_err("invalid repo"),
            forge
                .create_issue("octo/demo/extra", &valid_issue)
                .expect_err("extra repo segment"),
            forge
                .create_issue(
                    "octo/demo",
                    &NewSweepIssue {
                        title: "   ".to_string(),
                        body: "body".to_string(),
                    },
                )
                .expect_err("empty title"),
            forge
                .create_issue(
                    "octo/demo",
                    &NewSweepIssue {
                        title: "a".repeat(257),
                        body: "body".to_string(),
                    },
                )
                .expect_err("long title"),
            forge
                .create_issue(
                    "octo/demo",
                    &NewSweepIssue {
                        title: "title".to_string(),
                        body: "   ".to_string(),
                    },
                )
                .expect_err("empty body"),
            forge
                .comment_issue("invalid", 1, "body")
                .expect_err("invalid repo"),
            forge
                .comment_issue("octo/demo", 0, "body")
                .expect_err("zero issue number"),
            forge
                .comment_issue("octo/demo", 123, "   ")
                .expect_err("empty comment body"),
        ];
        assert_eq!(server.requests().len(), requests_before_validation);
        for error in &validation_errors {
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(&pkcs8_pem));
        }

        let requests = server.requests();
        let issue_posts: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| request.method == "POST" && request.path == "/repos/octo/demo/issues")
            .collect();
        assert_eq!(issue_posts.len(), 2);
        assert_eq!(
            issue_posts[0].json_body(),
            json!({"title": "Sweep: red main", "body": "details"})
        );
        assert_eq!(
            issue_posts[1].json_body(),
            json!({"title": "no-author", "body": "body"})
        );

        let comment_posts: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| {
                request.method == "POST" && request.path == "/repos/octo/demo/issues/123/comments"
            })
            .collect();
        assert_eq!(comment_posts.len(), 1);
        assert_eq!(comment_posts[0].json_body(), json!({"body": "update body"}));

        assert!(
            requests
                .iter()
                .all(|request| !request.path.contains("/pulls/")
                    && !request.path.contains("/reviews"))
        );
        let expected_auth = format!("Bearer {TOKEN}");
        for request in requests
            .iter()
            .filter(|request| request.path != "/app/installations/777/access_tokens")
        {
            assert_eq!(
                request.header("authorization"),
                Some(expected_auth.as_str())
            );
            assert_eq!(
                request.header("accept"),
                Some("application/vnd.github+json")
            );
            assert_eq!(request.header("x-github-api-version"), Some("2022-11-28"));
            assert_eq!(
                request.header("user-agent"),
                Some("zli-factory-control-plane")
            );
        }
    }

    #[test]
    fn sweep_errors_do_not_leak_credentials_and_reject_bad_timestamps() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({
                            "token": "ghs_sweep_super_secret_token",
                            "expires_at": "2099-01-01T00:00:00Z",
                        }),
                    ),
                    ("GET", "/repos/octo/demo") => MockResponse::text(
                        403,
                        &format!(
                            "denied ghs_sweep_super_secret_token {}",
                            fake_private_key_marker()
                        ),
                    ),
                    ("POST", "/repos/octo/demo/issues") => MockResponse::text(
                        500,
                        &format!(
                            "server error ghs_sweep_super_secret_token {}",
                            fake_private_key_marker()
                        ),
                    ),
                    ("POST", "/repos/octo/demo/issues/5/comments") => MockResponse::text(
                        403,
                        &format!(
                            "denied ghs_sweep_super_secret_token {}",
                            fake_private_key_marker()
                        ),
                    ),
                    ("GET", "/repos/octo/malformed") => MockResponse::text(
                        200,
                        "{\"default_branch\": \"ghs_sweep_super_secret_token",
                    ),
                    ("GET", "/repos/octo/timed") => {
                        MockResponse::json(200, json!({"default_branch": "main"}))
                    }
                    ("GET", "/repos/octo/timed/commits/main") => {
                        MockResponse::json(200, json!({"sha": SWEEP_MAIN_SHA}))
                    }
                    ("GET", p)
                        if p == format!(
                        "/repos/octo/timed/commits/{SWEEP_MAIN_SHA}/check-runs?per_page=100&page=1"
                    ) =>
                    {
                        MockResponse::json(200, json!({"total_count": 0, "check_runs": []}))
                    }
                    ("GET", "/repos/octo/timed/pulls?state=open&per_page=100&page=1") => {
                        MockResponse::json(
                            200,
                            json!([{
                                "number": 3,
                                "title": "Bad timestamp",
                                "user": {"login": "alice"},
                                "updated_at": "not-a-timestamp",
                                "head": {"sha": SWEEP_PR_5_SHA},
                            }]),
                        )
                    }
                    _ => MockResponse::text(404, "not found"),
                },
            );
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");

        let fetch_error = forge
            .fetch_sweep_snapshot("octo/demo")
            .expect_err("403 expected");
        let issue_error = forge
            .create_issue(
                "octo/demo",
                &NewSweepIssue {
                    title: "title".to_string(),
                    body: "body".to_string(),
                },
            )
            .expect_err("500 expected");
        let comment_error = forge
            .comment_issue("octo/demo", 5, "body")
            .expect_err("403 expected");
        let malformed_error = forge
            .fetch_sweep_snapshot("octo/malformed")
            .expect_err("malformed JSON expected");
        let timestamp_error = forge
            .fetch_sweep_snapshot("octo/timed")
            .expect_err("bad timestamp expected");

        assert!(fetch_error.to_string().contains("403"));
        assert!(issue_error.to_string().contains("500"));
        assert!(comment_error.to_string().contains("403"));
        assert!(malformed_error.to_string().contains("解釈できません"));
        assert!(timestamp_error.to_string().contains("解釈できません"));

        let requests = server.requests();
        let token_request = requests
            .iter()
            .find(|request| request.path == "/app/installations/777/access_tokens")
            .expect("token request");
        let jwt = token_request
            .header("authorization")
            .expect("jwt header")
            .strip_prefix("Bearer ")
            .expect("bearer jwt");
        assert!(!jwt.is_empty());

        let secret = "ghs_sweep_super_secret_token";
        for error in [
            fetch_error,
            issue_error,
            comment_error,
            malformed_error,
            timestamp_error,
        ] {
            let message = error.to_string();
            assert!(!message.contains(secret));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(jwt));
            assert!(!message.contains(&pkcs8_pem));
        }
    }

    const NEW_TREE_SHA: &str = "7777777777777777777777777777777777777777";
    const NEW_COMMIT_SHA: &str = "8888888888888888888888888888888888888888";
    const BASE_TREE_SHA: &str = "9999999999999999999999999999999999999999";
    const BLOB_ADD_SHA: &str = "abababababababababababababababababababab";
    const BLOB_MOD_SHA: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

    #[test]
    fn fetch_open_issues_with_label_encodes_label_pages_and_excludes_pull_requests() {
        let (pkcs8_pem, _) = test_key_pems();
        let mut page1_items = vec![
            json!({
                "number": 10,
                "title": "Approved without body",
                "body": null,
                "state": "open",
                "labels": [{"name": "plan: approved"}, {"name": "task:code"}],
            }),
            json!({
                "number": 11,
                "title": "Pull request in issues list",
                "body": "pr body",
                "state": "open",
                "labels": [{"name": "plan: approved"}],
                "pull_request": {"url": "https://api.github.com/repos/octo/demo/pulls/11"},
            }),
        ];
        for index in 0..98 {
            let number = 100 + index;
            page1_items.push(json!({
                "number": number,
                "title": format!("Issue {number}"),
                "body": "filler",
                "state": "open",
                "labels": [{"name": "plan: approved"}],
            }));
        }
        assert_eq!(page1_items.len(), 100);
        let page1 = Value::Array(page1_items);
        let page2 = Value::Array(vec![
            json!({
                "number": 20,
                "title": "Approved with body",
                "body": "details",
                "state": "open",
                "labels": [{"name": "plan: approved"}, {"name": "task:docs"}],
            }),
            json!({
                "number": 21,
                "title": "Another pull request",
                "body": null,
                "state": "open",
                "labels": [],
                "pull_request": {"url": "https://api.github.com/repos/octo/demo/pulls/21"},
            }),
        ]);

        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    (
                        "GET",
                        "/repos/octo/demo/issues?state=open&labels=plan%3A%20approved&per_page=100&page=1",
                    ) => MockResponse::json(200, page1.clone()),
                    (
                        "GET",
                        "/repos/octo/demo/issues?state=open&labels=plan%3A%20approved&per_page=100&page=2",
                    ) => MockResponse::json(200, page2.clone()),
                    _ => MockResponse::text(404, "unexpected request"),
                }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let issues = forge
            .fetch_open_issues_with_label("octo/demo", "plan: approved")
            .expect("fetch open issues");
        assert_eq!(issues.len(), 100);
        assert_eq!(
            issues[0],
            ForgeIssue {
                number: 10,
                title: "Approved without body".to_string(),
                body: String::new(),
                state: "open".to_string(),
                labels: vec!["plan: approved".to_string(), "task:code".to_string()],
            }
        );
        assert!(issues.iter().all(|issue| issue.number != 11));
        let last = issues.last().expect("last issue");
        assert_eq!(last.number, 20);
        assert_eq!(last.title, "Approved with body");
        assert_eq!(last.body, "details");
        assert_eq!(
            last.labels,
            vec!["plan: approved".to_string(), "task:docs".to_string()]
        );
        assert!(issues.iter().all(|issue| issue.number != 21));

        let requests = server.requests();
        let paths: Vec<&str> = requests
            .iter()
            .map(|request| request.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "/app/installations/777/access_tokens",
                "/repos/octo/demo/issues?state=open&labels=plan%3A%20approved&per_page=100&page=1",
                "/repos/octo/demo/issues?state=open&labels=plan%3A%20approved&per_page=100&page=2",
            ]
        );

        let requests_before_validation = server.requests().len();
        let long_label = "a".repeat(257);
        let invalid_cases = [
            ("invalid", "plan: approved"),
            ("octo/demo/extra", "plan: approved"),
            ("octo/..", "plan: approved"),
            ("octo/demo", ""),
            ("octo/demo", "   "),
            ("octo/demo", "plan\napproved"),
            ("octo/demo", long_label.as_str()),
        ];
        for (repo, label) in invalid_cases {
            let error = forge
                .fetch_open_issues_with_label(repo, label)
                .expect_err("invalid input must fail");
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(&pkcs8_pem));
        }
        assert_eq!(server.requests().len(), requests_before_validation);
    }

    #[test]
    fn remove_issue_label_sends_delete_with_url_encoded_label() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("DELETE", "/repos/octo/demo/issues/12/labels/plan%3A%20replan") => {
                    MockResponse::json(200, json!([{"name": "task:code"}]))
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        forge
            .remove_issue_label("octo/demo", 12, "plan: replan")
            .expect("remove issue label");
        let requests = server.requests();
        let calls: Vec<(&str, &str)> = requests
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect();
        assert_eq!(
            calls,
            vec![
                ("POST", "/app/installations/777/access_tokens"),
                (
                    "DELETE",
                    "/repos/octo/demo/issues/12/labels/plan%3A%20replan"
                ),
            ]
        );

        let requests_before_validation = server.requests().len();
        let long_label = "a".repeat(257);
        let invalid_cases = [
            ("invalid", 12, "plan: replan"),
            ("octo/demo/extra", 12, "plan: replan"),
            ("octo/..", 12, "plan: replan"),
            ("octo/demo", 0, "plan: replan"),
            ("octo/demo", 12, ""),
            ("octo/demo", 12, "   "),
            ("octo/demo", 12, "plan\nreplan"),
            ("octo/demo", 12, long_label.as_str()),
        ];
        for (repo, issue_number, label) in invalid_cases {
            let error = forge
                .remove_issue_label(repo, issue_number, label)
                .expect_err("invalid input must fail");
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(&pkcs8_pem));
        }
        assert_eq!(server.requests().len(), requests_before_validation);
    }

    #[test]
    fn fetch_open_issues_lists_all_open_issues_and_excludes_pull_requests() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/issues?state=open&per_page=100&page=1") => {
                    MockResponse::json(
                        200,
                        json!([
                            {
                                "number": 10,
                                "title": "Plain issue",
                                "body": null,
                                "state": "open",
                                "labels": [{"name": "task:docs"}]
                            },
                            {
                                "number": 11,
                                "title": "PR item",
                                "body": "body",
                                "state": "open",
                                "labels": [],
                                "pull_request": {"url": "https://api.github.com/repos/octo/demo/pulls/11"}
                            }
                        ]),
                    )
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let issues = forge
            .fetch_open_issues("octo/demo")
            .expect("fetch open issues");
        assert_eq!(
            issues,
            vec![ForgeIssue {
                number: 10,
                title: "Plain issue".to_string(),
                body: String::new(),
                state: "open".to_string(),
                labels: vec!["task:docs".to_string()],
            }]
        );
        let requests = server.requests();
        let paths: Vec<&str> = requests
            .iter()
            .map(|request| request.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "/app/installations/777/access_tokens",
                "/repos/octo/demo/issues?state=open&per_page=100&page=1",
            ]
        );
        assert_eq!(
            forge.fetch_open_issues("invalid").unwrap_err().to_string(),
            "repo は owner/name 形式で指定してください"
        );
    }

    #[test]
    fn fetch_open_issues_with_label_errors_do_not_leak_credentials() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", _) => MockResponse::text(
                    500,
                    &format!("server error {TOKEN} {}", fake_private_key_marker()),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let error = forge
            .fetch_open_issues_with_label("octo/demo", "plan: approved")
            .expect_err("server error");
        let message = error.to_string();
        assert!(message.contains("500"));
        assert!(!message.contains(TOKEN));
        assert!(!message.contains("PRIVATE KEY"));
        assert!(!message.contains(&pkcs8_pem));
    }

    #[test]
    fn fetch_default_branch_gets_repository_default_branch() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo") => {
                    MockResponse::json(200, json!({"default_branch": "trunk"}))
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        assert_eq!(
            forge
                .fetch_default_branch("octo/demo")
                .expect("fetch default branch"),
            "trunk"
        );
        let requests_before_validation = server.requests().len();
        for repo in ["invalid", "octo/demo/extra", "octo/..", "octo/de mo"] {
            let error = forge
                .fetch_default_branch(repo)
                .expect_err("invalid repo must fail");
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
        }
        assert_eq!(server.requests().len(), requests_before_validation);
        let paths: Vec<String> = server
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert_eq!(
            paths,
            vec!["/app/installations/777/access_tokens", "/repos/octo/demo",]
        );
    }

    #[test]
    fn fetch_default_branch_errors_do_not_leak_credentials() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", _) => MockResponse::text(
                    500,
                    &format!("server error {TOKEN} {}", fake_private_key_marker()),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let error = forge
            .fetch_default_branch("octo/demo")
            .expect_err("server error");
        let message = error.to_string();
        assert!(message.contains("500"));
        assert!(!message.contains(TOKEN));
        assert!(!message.contains("PRIVATE KEY"));
        assert!(!message.contains(&pkcs8_pem));
    }

    #[test]
    fn fetch_build_base_gets_commit_policy_blobs_and_tarball() {
        let (pkcs8_pem, _) = test_key_pems();
        let tarball = build_head_tarball();
        let tree_json = json!({
            "tree": [
                {
                    "path": "AGENTS.md",
                    "mode": "100644",
                    "type": "blob",
                    "sha": BLOB_AGENTS,
                    "size": AGENTS_CONTENT.len(),
                },
                {
                    "path": "docs/code-review-policy.md",
                    "mode": "100644",
                    "type": "blob",
                    "sha": BLOB_POLICY_DOC,
                    "size": POLICY_DOC_CONTENT.len(),
                },
                {
                    "path": "src/app.js",
                    "mode": "100644",
                    "type": "blob",
                    "sha": "8888888888888888888888888888888888888888",
                    "size": 10,
                },
            ],
            "truncated": false,
        });
        let blob_agents_json = json!({
            "content": base64_with_newline(AGENTS_CONTENT.as_bytes()),
            "encoding": "base64",
        });
        let blob_policy_json = json!({
            "content": base64_with_newline(POLICY_DOC_CONTENT.as_bytes()),
            "encoding": "base64",
        });

        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/commits/release%2F1.0") => {
                    MockResponse::json(200, json!({"sha": BASE_SHA}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_AGENTS}") => {
                    MockResponse::json(200, blob_agents_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_POLICY_DOC}") => {
                    MockResponse::json(200, blob_policy_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/tarball/{BASE_SHA}") => {
                    MockResponse::bytes(200, tarball.clone())
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let base = forge
            .fetch_build_base("octo/demo", "release/1.0")
            .expect("fetch build base");

        assert_eq!(base.repo, "octo/demo");
        assert_eq!(base.base_branch, "release/1.0");
        assert_eq!(base.base_sha, BASE_SHA);
        let policy_paths: Vec<&str> = base
            .policy_files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            policy_paths,
            vec!["AGENTS.md", "docs/code-review-policy.md"]
        );
        assert_eq!(base.policy_files[0].content, AGENTS_CONTENT.as_bytes());
        assert_eq!(base.policy_files[1].content, POLICY_DOC_CONTENT.as_bytes());
        assert_eq!(base.repo_files.len(), 3);
        assert!(base
            .repo_files
            .iter()
            .any(|file| file.path == "src/app.js" && file.content == b"console.log(1);\n"));
        assert!(base
            .repo_files
            .iter()
            .all(|file| !file.path.starts_with("octo-demo-")));

        let requests = server.requests();
        let sequence: Vec<(String, String)> = requests
            .iter()
            .map(|request| (request.method.clone(), request.path.clone()))
            .collect();
        assert_eq!(
            sequence,
            vec![
                (
                    "POST".to_string(),
                    "/app/installations/777/access_tokens".to_string()
                ),
                (
                    "GET".to_string(),
                    "/repos/octo/demo/commits/release%2F1.0".to_string()
                ),
                (
                    "GET".to_string(),
                    format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1")
                ),
                (
                    "GET".to_string(),
                    format!("/repos/octo/demo/git/blobs/{BLOB_AGENTS}")
                ),
                (
                    "GET".to_string(),
                    format!("/repos/octo/demo/git/blobs/{BLOB_POLICY_DOC}")
                ),
                (
                    "GET".to_string(),
                    format!("/repos/octo/demo/tarball/{BASE_SHA}")
                ),
            ]
        );

        let requests_before_validation = server.requests().len();
        let errors = vec![
            forge
                .fetch_build_base("invalid", "main")
                .expect_err("invalid repo"),
            forge
                .fetch_build_base("octo/demo", "")
                .expect_err("empty base branch"),
            forge
                .fetch_build_base("octo/demo", "main\nnext")
                .expect_err("control character"),
        ];
        assert_eq!(server.requests().len(), requests_before_validation);
        for error in errors {
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(&pkcs8_pem));
        }
    }

    #[test]
    fn extract_head_snapshot_treats_zero_max_file_bytes_as_zero_byte_limit() {
        let tarball = build_tarball_with_files(
            "prefix",
            vec![
                ("empty.txt".to_string(), Vec::new()),
                ("nonempty.txt".to_string(), b"x".to_vec()),
            ],
        );
        let snapshot = Snapshot {
            exclude_paths: Vec::new(),
            max_file_bytes: 0,
            max_total_bytes: 1024,
        };
        let files = extract_head_snapshot(&tarball, &snapshot, &HashSet::new()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "empty.txt");
        assert!(files[0].content.is_empty());

        let zero_total = Snapshot {
            exclude_paths: Vec::new(),
            max_file_bytes: 1024,
            max_total_bytes: 0,
        };
        let error = extract_head_snapshot(&tarball, &zero_total, &HashSet::new())
            .expect_err("non-empty total must exceed zero limit");
        assert!(error.to_string().contains("総サイズ"));
    }

    #[test]
    fn fetch_build_base_applies_snapshot_policy_and_force_includes_policy_files() {
        let (pkcs8_pem, _) = test_key_pems();
        let policy = r#"{
            "version": 1,
            "agents": {"build": true},
            "snapshot": {
                "exclude_paths": ["docs/images/**", "**/*.lock", ".agents/**"],
                "max_file_bytes": 512,
                "max_total_bytes": 4096
            }
        }"#;
        let factory_config = policy.as_bytes().to_vec();
        let tarball = build_tarball_with_files(
            &format!("octo-demo-{BASE_SHA}"),
            vec![
                (".agents/factory.json".to_string(), factory_config.clone()),
                ("docs/images/photo.png".to_string(), b"png".to_vec()),
                ("crates/app/Cargo.lock".to_string(), b"lock".to_vec()),
                ("src/app.js".to_string(), b"console.log(1);\n".to_vec()),
                ("assets/big.bin".to_string(), vec![b'x'; 513]),
                ("empty.txt".to_string(), Vec::new()),
            ],
        );
        let tree_json = json!({
            "tree": [
                {
                    "path": ".agents/factory.json",
                    "mode": "100644",
                    "type": "blob",
                    "sha": BLOB_FACTORY_CONFIG,
                    "size": factory_config.len(),
                }
            ],
            "truncated": false,
        });
        let blob_factory_json = json!({
            "content": base64_with_newline(policy.as_bytes()),
            "encoding": "base64",
        });
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/commits/main") => {
                    MockResponse::json(200, json!({"sha": BASE_SHA}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_FACTORY_CONFIG}") => {
                    MockResponse::json(200, blob_factory_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/tarball/{BASE_SHA}") => {
                    MockResponse::bytes(200, tarball.clone())
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let base = forge
            .fetch_build_base("octo/demo", "main")
            .expect("fetch build base");

        assert_eq!(base.policy_files.len(), 1);
        assert_eq!(base.policy_files[0].path, ".agents/factory.json");
        let paths: Vec<&str> = base
            .repo_files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![".agents/factory.json", "src/app.js", "empty.txt"]
        );
        assert_eq!(base.repo_files[0].content, factory_config);
        assert_eq!(base.repo_files[2].content, Vec::<u8>::new());
    }

    #[test]
    fn fetch_review_force_includes_changed_files_even_if_excluded() {
        let (pkcs8_pem, _) = test_key_pems();
        let policy = r#"{
            "version": 1,
            "agents": {"review": true},
            "snapshot": {
                "exclude_paths": ["docs/images/**", ".agents/**"],
                "max_file_bytes": 512,
                "max_total_bytes": 4096
            }
        }"#;
        let factory_config = policy.as_bytes().to_vec();
        let tarball = build_tarball_with_files(
            &format!("octo-demo-{HEAD_SHA}"),
            vec![
                (".agents/factory.json".to_string(), factory_config.clone()),
                ("docs/images/changed.png".to_string(), b"changed".to_vec()),
                ("docs/images/old-name.png".to_string(), b"old".to_vec()),
                ("docs/images/renamed.png".to_string(), b"renamed".to_vec()),
                ("docs/images/too-big.png".to_string(), vec![b'z'; 513]),
                (
                    "docs/images/unrelated.png".to_string(),
                    b"unrelated".to_vec(),
                ),
                ("src/app.js".to_string(), b"app\n".to_vec()),
                ("src/other.js".to_string(), b"other\n".to_vec()),
            ],
        );
        let changed_files = json!([
            {"filename": "docs/images/changed.png", "status": "added"},
            {
                "filename": "docs/images/renamed.png",
                "previous_filename": "docs/images/old-name.png",
                "status": "renamed"
            },
            {"filename": "docs/images/too-big.png", "status": "added"},
            {"filename": "src/app.js", "status": "modified"}
        ]);
        let tree_json = json!({
            "tree": [
                {
                    "path": ".agents/factory.json",
                    "mode": "100644",
                    "type": "blob",
                    "sha": BLOB_FACTORY_CONFIG,
                    "size": factory_config.len(),
                }
            ],
            "truncated": false,
        });
        let blob_factory_json = json!({
            "content": base64_with_newline(policy.as_bytes()),
            "encoding": "base64",
        });
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/7") => MockResponse::json(
                    200,
                    json!({
                        "head": {"sha": HEAD_SHA},
                        "base": {"sha": BASE_SHA},
                    }),
                ),
                ("GET", p) if p == format!("/repos/octo/demo/compare/{BASE_SHA}...{HEAD_SHA}") => {
                    MockResponse::json(200, json!({"merge_base_commit": {"sha": MERGE_BASE_SHA}}))
                }
                ("GET", p)
                    if p == format!("/repos/octo/demo/compare/{MERGE_BASE_SHA}...{HEAD_SHA}") =>
                {
                    if request.header("accept") == Some(GITHUB_DIFF_ACCEPT) {
                        MockResponse::bytes(200, RAW_DIFF.to_vec())
                    } else {
                        MockResponse::text(406, "diff accept header required")
                    }
                }
                ("GET", "/repos/octo/demo/pulls/7/files?per_page=100&page=1") => {
                    MockResponse::json(200, changed_files.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_FACTORY_CONFIG}") => {
                    MockResponse::json(200, blob_factory_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/tarball/{HEAD_SHA}") => {
                    MockResponse::bytes(200, tarball.clone())
                }
                ("GET", p)
                    if p == format!(
                        "/repos/octo/demo/commits/{HEAD_SHA}/check-runs?per_page=100&page=1"
                    ) =>
                {
                    MockResponse::json(200, json!({"total_count": 0, "check_runs": []}))
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let review = forge.fetch_review("octo/demo", 7).expect("fetch review");

        assert_eq!(review.changed_files.len(), 4);
        let paths: Vec<&str> = review
            .repo_files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                ".agents/factory.json",
                "docs/images/changed.png",
                "docs/images/old-name.png",
                "docs/images/renamed.png",
                "src/app.js",
                "src/other.js",
            ]
        );
        assert!(!paths.contains(&"docs/images/unrelated.png"));
        assert!(!paths.contains(&"docs/images/too-big.png"));
    }

    #[test]
    fn fetch_build_base_rejects_total_size_over_limit_without_leaking_content() {
        let (pkcs8_pem, _) = test_key_pems();
        let chunk = format!("SECRET_MARKER_{}", "A".repeat(500)).into_bytes();
        let tarball = build_tarball_with_files(
            &format!("octo-demo-{BASE_SHA}"),
            vec![
                ("a.txt".to_string(), chunk.clone()),
                ("b.txt".to_string(), chunk.clone()),
            ],
        );
        let max_total_bytes = tarball.len() as u64 + 8;
        assert!(max_total_bytes < (chunk.len() * 2) as u64);
        let policy = format!(
            r#"{{"version":1,"agents":{{"build":true}},"snapshot":{{"max_file_bytes":4096,"max_total_bytes":{max_total_bytes}}}}}"#
        );
        let factory_config = policy.as_bytes().to_vec();
        let tree_json = json!({
            "tree": [
                {
                    "path": ".agents/factory.json",
                    "mode": "100644",
                    "type": "blob",
                    "sha": BLOB_FACTORY_CONFIG,
                    "size": factory_config.len(),
                }
            ],
            "truncated": false,
        });
        let blob_factory_json = json!({
            "content": base64_with_newline(policy.as_bytes()),
            "encoding": "base64",
        });
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/commits/main") => {
                    MockResponse::json(200, json!({"sha": BASE_SHA}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_FACTORY_CONFIG}") => {
                    MockResponse::json(200, blob_factory_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/tarball/{BASE_SHA}") => {
                    MockResponse::bytes(200, tarball.clone())
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let error = forge
            .fetch_build_base("octo/demo", "main")
            .expect_err("total size over limit must fail");
        let message = error.to_string();
        assert!(message.contains("総サイズ"));
        assert!(!message.contains("SECRET_MARKER"));
        assert!(!message.contains("AAAA"));
    }

    #[test]
    fn tarball_download_limit_rejects_large_content_length_and_stream() {
        let (pkcs8_pem, _) = test_key_pems();
        let within = read_stream_limited(std::io::Cursor::new(vec![b'a'; 10]), 10, "tarball")
            .expect("within limit");
        assert_eq!(within.len(), 10);
        let error = read_stream_limited(std::io::Cursor::new(vec![b'a'; 11]), 10, "tarball")
            .expect_err("stream over limit must fail");
        assert!(error.to_string().contains("上限"));

        let tree_json = json!({"tree": [], "truncated": false});
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/commits/main") => {
                    MockResponse::json(200, json!({"sha": BASE_SHA}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/tarball/{BASE_SHA}") => {
                    MockResponse::bytes(200, vec![b'x'; 64])
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem))
            .expect("construct forge")
            .with_tarball_max_bytes(16);
        let error = forge
            .fetch_build_base("octo/demo", "main")
            .expect_err("content length over limit must fail");
        assert!(error.to_string().contains("上限"));
    }

    #[test]
    fn fetch_base_policy_reads_only_policy_files_without_tarball() {
        let (pkcs8_pem, _) = test_key_pems();
        let tree_json = json!({
            "tree": [
                {
                    "path": "AGENTS.md",
                    "mode": "100644",
                    "type": "blob",
                    "sha": BLOB_AGENTS,
                    "size": AGENTS_CONTENT.len(),
                },
                {
                    "path": "src/app.js",
                    "mode": "100644",
                    "type": "blob",
                    "sha": "8888888888888888888888888888888888888888",
                    "size": 10,
                },
            ],
            "truncated": false,
        });
        let blob_agents_json = json!({
            "content": base64_with_newline(AGENTS_CONTENT.as_bytes()),
            "encoding": "base64",
        });
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/commits/main") => {
                    MockResponse::json(200, json!({"sha": BASE_SHA}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/trees/{BASE_SHA}?recursive=1") => {
                    MockResponse::json(200, tree_json.clone())
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/blobs/{BLOB_AGENTS}") => {
                    MockResponse::json(200, blob_agents_json.clone())
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let files = forge
            .fetch_base_policy("octo/demo", "main")
            .expect("fetch base policy");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "AGENTS.md");
        assert_eq!(files[0].content, AGENTS_CONTENT.as_bytes());
        let requests = server.requests();
        assert!(requests
            .iter()
            .all(|request| !request.path.contains("tarball")));
    }

    #[test]
    fn create_pull_request_creates_blobs_tree_commit_ref_and_pr() {
        let (pkcs8_pem, _) = test_key_pems();
        let add_content = b"new doc\n";
        let mod_content = b"fn main() {}\n";
        let add_b64 = base64::engine::general_purpose::STANDARD.encode(add_content);
        let mod_b64 = base64::engine::general_purpose::STANDARD.encode(mod_content);
        let add_b64_for_server = add_b64.clone();

        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("POST", "/repos/octo/demo/git/blobs") => {
                    let body = request.json_body();
                    let sha = if body["content"] == add_b64_for_server {
                        BLOB_ADD_SHA
                    } else {
                        BLOB_MOD_SHA
                    };
                    MockResponse::json(201, json!({"sha": sha}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/commits/{BASE_SHA}") => {
                    MockResponse::json(200, json!({"tree": {"sha": BASE_TREE_SHA}}))
                }
                ("POST", "/repos/octo/demo/git/trees") => {
                    MockResponse::json(201, json!({"sha": NEW_TREE_SHA}))
                }
                ("POST", "/repos/octo/demo/git/commits") => {
                    MockResponse::json(201, json!({"sha": NEW_COMMIT_SHA}))
                }
                ("POST", "/repos/octo/demo/git/refs") => MockResponse::json(
                    201,
                    json!({"ref": "refs/heads/feature/build", "object": {"sha": NEW_COMMIT_SHA}}),
                ),
                ("POST", "/repos/octo/demo/pulls") => MockResponse::json(
                    201,
                    json!({
                        "number": 42,
                        "node_id": "PR_node_42",
                        "html_url": "https://github.com/octo/demo/pull/42",
                    }),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let request = NewPullRequest {
            repo: "octo/demo".to_string(),
            base_sha: BASE_SHA.to_string(),
            base_branch: "main".to_string(),
            branch: "feature/build".to_string(),
            changes: vec![
                ForgeFileChange {
                    path: "docs/new.md".to_string(),
                    status: "A".to_string(),
                    content: Some(add_content.to_vec()),
                },
                ForgeFileChange {
                    path: "src/lib.rs".to_string(),
                    status: "M".to_string(),
                    content: Some(mod_content.to_vec()),
                },
                ForgeFileChange {
                    path: "old.txt".to_string(),
                    status: "D".to_string(),
                    content: None,
                },
            ],
            title: "Build docs".to_string(),
            body: "Task body".to_string(),
            commit_message: "Add docs".to_string(),
        };
        let created = forge
            .create_pull_request(&request)
            .expect("create pull request");
        assert_eq!(
            created,
            CreatedPullRequest {
                number: 42,
                node_id: "PR_node_42".to_string(),
                head_sha: NEW_COMMIT_SHA.to_string(),
                branch: "feature/build".to_string(),
                html_url: "https://github.com/octo/demo/pull/42".to_string(),
            }
        );

        let requests = server.requests();
        let sequence: Vec<(String, String)> = requests
            .iter()
            .map(|request| (request.method.clone(), request.path.clone()))
            .collect();
        assert_eq!(
            sequence,
            vec![
                (
                    "POST".to_string(),
                    "/app/installations/777/access_tokens".to_string()
                ),
                ("POST".to_string(), "/repos/octo/demo/git/blobs".to_string()),
                ("POST".to_string(), "/repos/octo/demo/git/blobs".to_string()),
                (
                    "GET".to_string(),
                    format!("/repos/octo/demo/git/commits/{BASE_SHA}")
                ),
                ("POST".to_string(), "/repos/octo/demo/git/trees".to_string()),
                (
                    "POST".to_string(),
                    "/repos/octo/demo/git/commits".to_string()
                ),
                ("POST".to_string(), "/repos/octo/demo/git/refs".to_string()),
                ("POST".to_string(), "/repos/octo/demo/pulls".to_string()),
            ]
        );

        let blob_requests: Vec<&MockRequest> = requests
            .iter()
            .filter(|request| request.path == "/repos/octo/demo/git/blobs")
            .collect();
        assert_eq!(blob_requests.len(), 2);
        assert_eq!(
            blob_requests[0].json_body(),
            json!({"content": add_b64, "encoding": "base64"})
        );
        assert_eq!(
            blob_requests[1].json_body(),
            json!({"content": mod_b64, "encoding": "base64"})
        );

        let tree_request = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path == "/repos/octo/demo/git/trees"
            })
            .expect("tree request");
        assert_eq!(
            tree_request.json_body(),
            json!({
                "base_tree": BASE_TREE_SHA,
                "tree": [
                    {"path": "docs/new.md", "mode": "100644", "type": "blob", "sha": BLOB_ADD_SHA},
                    {"path": "src/lib.rs", "mode": "100644", "type": "blob", "sha": BLOB_MOD_SHA},
                    {"path": "old.txt", "mode": "100644", "type": "blob", "sha": null},
                ],
            })
        );

        let commit_request = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path == "/repos/octo/demo/git/commits"
            })
            .expect("commit request");
        assert_eq!(
            commit_request.json_body(),
            json!({
                "message": "Add docs",
                "tree": NEW_TREE_SHA,
                "parents": [BASE_SHA],
            })
        );

        let refs_request = requests
            .iter()
            .find(|request| request.method == "POST" && request.path == "/repos/octo/demo/git/refs")
            .expect("refs request");
        assert_eq!(
            refs_request.json_body(),
            json!({
                "ref": "refs/heads/feature/build",
                "sha": NEW_COMMIT_SHA,
            })
        );

        let pulls_request = requests
            .iter()
            .find(|request| request.method == "POST" && request.path == "/repos/octo/demo/pulls")
            .expect("pulls request");
        assert_eq!(
            pulls_request.json_body(),
            json!({
                "title": "Build docs",
                "body": "Task body",
                "head": "feature/build",
                "base": "main",
                "draft": false,
            })
        );

        let expected_auth = format!("Bearer {TOKEN}");
        for request in requests
            .iter()
            .filter(|request| request.path != "/app/installations/777/access_tokens")
        {
            assert_eq!(
                request.header("authorization"),
                Some(expected_auth.as_str())
            );
            assert_eq!(
                request.header("accept"),
                Some("application/vnd.github+json")
            );
            assert_eq!(request.header("x-github-api-version"), Some("2022-11-28"));
            assert_eq!(
                request.header("user-agent"),
                Some("zli-factory-control-plane")
            );
        }
        assert_eq!(
            server.request_count("POST", "/app/installations/777/access_tokens"),
            1
        );

        let requests_before_validation = server.requests().len();
        let mut invalid_cases = Vec::new();
        let mut case = request.clone();
        case.repo = "invalid".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.base_sha = "not-a-sha".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.base_branch = String::new();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.base_branch = "main\nnext".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = String::new();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = "feature branch".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = "feature/../escape".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = "/leading".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = "trailing/".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = "bad$char".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.title = "   ".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.title = "a".repeat(257);
        invalid_cases.push(case);
        let mut case = request.clone();
        case.body = "  ".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.commit_message = "\n".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.changes.clear();
        invalid_cases.push(case);
        let file_change = |path: &str, status: &str, content: Option<&[u8]>| ForgeFileChange {
            path: path.to_string(),
            status: status.to_string(),
            content: content.map(|bytes| bytes.to_vec()),
        };
        for (path, status, content) in [
            ("/absolute.txt", "A", Some(b"x".as_slice())),
            ("../escape.txt", "A", Some(b"x".as_slice())),
            ("dir\\file.txt", "A", Some(b"x".as_slice())),
            ("dir/bad\nname.txt", "A", Some(b"x".as_slice())),
            ("ok.txt", "R", Some(b"x".as_slice())),
            ("ok.txt", "A", None),
            ("ok.txt", "M", None),
            ("ok.txt", "D", Some(b"x".as_slice())),
        ] {
            let mut case = request.clone();
            case.changes = vec![file_change(path, status, content)];
            invalid_cases.push(case);
        }
        let mut case = request.clone();
        case.changes = vec![
            file_change("dup.txt", "A", Some(b"one".as_slice())),
            file_change("dup.txt", "M", Some(b"two".as_slice())),
        ];
        invalid_cases.push(case);

        for invalid in invalid_cases {
            let error = forge
                .create_pull_request(&invalid)
                .expect_err("invalid request should fail");
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(&pkcs8_pem));
        }
        assert_eq!(server.requests().len(), requests_before_validation);
    }

    #[test]
    fn update_pull_request_with_tree_base_uses_base_tree_and_merge_commit_parent() {
        let (pkcs8_pem, _) = test_key_pems();
        let base_sha = "c".repeat(40);
        let base_sha_for_server = base_sha.clone();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "node_id": "PR_node_42",
                        "html_url": "https://github.com/octo/demo/pull/42",
                        "head": {"sha": HEAD_SHA, "ref": "feature/build"},
                    }),
                ),
                ("POST", "/repos/octo/demo/git/blobs") => {
                    MockResponse::json(201, json!({"sha": BLOB_MOD_SHA}))
                }
                ("GET", p)
                    if p == format!("/repos/octo/demo/git/commits/{base_sha_for_server}") =>
                {
                    MockResponse::json(200, json!({"tree": {"sha": BASE_TREE_SHA}}))
                }
                ("POST", "/repos/octo/demo/git/trees") => {
                    MockResponse::json(201, json!({"sha": NEW_TREE_SHA}))
                }
                ("POST", "/repos/octo/demo/git/commits") => {
                    MockResponse::json(201, json!({"sha": NEW_COMMIT_SHA}))
                }
                ("PATCH", "/repos/octo/demo/git/refs/heads/feature/build") => MockResponse::json(
                    200,
                    json!({"ref": "refs/heads/feature/build", "object": {"sha": NEW_COMMIT_SHA}}),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let request = UpdatePullRequest {
            repo: "octo/demo".to_string(),
            pull_request: 42,
            parent_sha: HEAD_SHA.to_string(),
            tree_base_sha: Some(base_sha.clone()),
            branch: "feature/build".to_string(),
            changes: vec![ForgeFileChange {
                path: "src/lib.rs".to_string(),
                status: "M".to_string(),
                content: Some(b"fn main() {}\n".to_vec()),
            }],
            commit_message: "Resolve conflict".to_string(),
        };
        let updated = forge
            .update_pull_request(&request)
            .expect("update pull request");
        assert_eq!(updated.head_sha, NEW_COMMIT_SHA);
        let requests = server.requests();
        let tree_request = requests
            .iter()
            .find(|request| request.path == "/repos/octo/demo/git/trees")
            .expect("tree request");
        assert_eq!(tree_request.json_body()["base_tree"], BASE_TREE_SHA);
        let commit_request = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path == "/repos/octo/demo/git/commits"
            })
            .expect("commit request");
        assert_eq!(
            commit_request.json_body()["parents"],
            json!([HEAD_SHA, base_sha])
        );
        assert!(!requests
            .iter()
            .any(|request| request.method == "POST" && request.path == "/repos/octo/demo/pulls"));
    }

    #[test]
    fn merge_pull_request_rejects_conflicting_pr_without_merge_request() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "draft": false,
                        "mergeable": false,
                        "node_id": "PR_node_42",
                        "head": {"sha": HEAD_SHA},
                    }),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let error = forge
            .merge_pull_request("octo/demo", 42, HEAD_SHA)
            .expect_err("conflicting PR must fail");
        assert!(error.to_string().contains("コンフリクト"));
        assert!(!server
            .requests()
            .iter()
            .any(|request| request.path.ends_with("/merge")));
    }

    #[test]
    fn merge_pull_request_rejects_draft_without_graphql_or_merge() {
        let (pkcs8_pem, _) = test_key_pems();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "draft": true,
                        "node_id": "PR_node_42",
                        "head": {"sha": HEAD_SHA},
                    }),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let error = forge
            .merge_pull_request("octo/demo", 42, HEAD_SHA)
            .expect_err("draft PR should not be merged");
        assert!(error.to_string().contains("draft"));
        let requests = server.requests();
        let sequence: Vec<(String, String)> = requests
            .iter()
            .map(|request| (request.method.clone(), request.path.clone()))
            .collect();
        assert_eq!(
            sequence,
            vec![
                (
                    "POST".to_string(),
                    "/app/installations/777/access_tokens".to_string()
                ),
                ("GET".to_string(), "/repos/octo/demo/pulls/42".to_string()),
            ]
        );
        assert!(!requests
            .iter()
            .any(|request| request.path == "/graphql" || request.path.ends_with("/merge")));
    }

    #[test]
    fn merge_pull_request_squash_merges_non_draft_and_rejects_bad_state() {
        let (pkcs8_pem, _) = test_key_pems();
        let non_draft_server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/43") => MockResponse::json(
                    200,
                    json!({
                        "draft": false,
                        "node_id": "PR_node_43",
                        "head": {"sha": HEAD_SHA},
                    }),
                ),
                ("PUT", "/repos/octo/demo/pulls/43/merge") => {
                    MockResponse::json(200, json!({"merged": true}))
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&non_draft_server, pkcs8_pem.clone()))
            .expect("construct forge");
        let outcome = forge
            .merge_pull_request("octo/demo", 43, HEAD_SHA)
            .expect("merge non-draft pull request");
        assert_eq!(
            outcome,
            MergeOutcome {
                merged: true,
                sha: None,
            }
        );
        let requests = non_draft_server.requests();
        assert!(!requests.iter().any(|request| request.path == "/graphql"));
        let merge_request = requests
            .iter()
            .find(|request| request.path == "/repos/octo/demo/pulls/43/merge")
            .expect("merge request");
        assert_eq!(merge_request.method, "PUT");
        assert_eq!(
            merge_request.json_body(),
            json!({"sha": HEAD_SHA, "merge_method": "squash"})
        );

        let requests_before_validation = requests.len();
        assert!(forge.merge_pull_request("invalid", 43, HEAD_SHA).is_err());
        assert!(forge.merge_pull_request("octo/demo", 0, HEAD_SHA).is_err());
        assert!(forge
            .merge_pull_request("octo/demo", 43, "not-a-sha")
            .is_err());
        assert_eq!(
            non_draft_server.requests().len(),
            requests_before_validation
        );

        let secret_token = "ghs_merge_super_secret_token";
        let head_moved_server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": secret_token, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "draft": true,
                        "node_id": "PR_node_42",
                        "head": {"sha": "5555555555555555555555555555555555555555"},
                    }),
                ),
                _ => MockResponse::text(500, "unexpected body ghs_merge_super_secret_token"),
            }
        });
        let head_moved_forge = GitHubForge::new(test_config(&head_moved_server, pkcs8_pem.clone()))
            .expect("construct forge");
        let head_moved_error = head_moved_forge
            .merge_pull_request("octo/demo", 42, HEAD_SHA)
            .expect_err("head moved should fail");
        assert!(head_moved_error.to_string().contains("head SHA"));
        let head_moved_requests = head_moved_server.requests();
        assert!(!head_moved_requests
            .iter()
            .any(|request| request.path == "/graphql" || request.path.ends_with("/merge")));

        let merge_failed_server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": secret_token, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "draft": false,
                        "node_id": "PR_node_42",
                        "head": {"sha": HEAD_SHA},
                    }),
                ),
                ("PUT", "/repos/octo/demo/pulls/42/merge") => MockResponse::json(
                    200,
                    json!({
                        "merged": false,
                        "message": format!("blocked ghs_merge_super_secret_token {}", fake_private_key_marker()),
                    }),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let merge_failed_forge =
            GitHubForge::new(test_config(&merge_failed_server, pkcs8_pem.clone()))
                .expect("construct forge");
        let merge_failed_error = merge_failed_forge
            .merge_pull_request("octo/demo", 42, HEAD_SHA)
            .expect_err("merged false should fail");

        let errors = vec![head_moved_error, merge_failed_error];
        let mut all_requests = non_draft_server.requests();
        all_requests.extend(head_moved_server.requests());
        all_requests.extend(merge_failed_server.requests());
        let token_jwts: Vec<String> = all_requests
            .iter()
            .filter(|request| request.path == "/app/installations/777/access_tokens")
            .filter_map(|request| {
                request
                    .header("authorization")
                    .and_then(|value| value.strip_prefix("Bearer "))
                    .map(str::to_string)
            })
            .collect();
        assert!(!token_jwts.is_empty());
        for error in errors {
            let message = error.to_string();
            assert!(!message.contains(secret_token));
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains("blocked"));
            assert!(!message.contains(&pkcs8_pem));
            assert!(token_jwts.iter().all(|jwt| !message.contains(jwt)));
        }
    }

    #[test]
    fn update_pull_request_checks_parent_and_patches_branch_without_new_pr() {
        let (pkcs8_pem, _) = test_key_pems();
        let mod_content = b"fn main() { 2 }\n";
        let mod_b64 = base64::engine::general_purpose::STANDARD.encode(mod_content);
        let mod_content_for_server = mod_content.to_vec();

        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "node_id": "PR_node_42",
                        "html_url": "https://github.com/octo/demo/pull/42",
                        "head": {"sha": HEAD_SHA, "ref": "feature/build"},
                    }),
                ),
                ("POST", "/repos/octo/demo/git/blobs") => {
                    let body = request.json_body();
                    let expected =
                        base64::engine::general_purpose::STANDARD.encode(&mod_content_for_server);
                    if body["content"] != expected {
                        return MockResponse::text(400, "unexpected blob content");
                    }
                    MockResponse::json(201, json!({"sha": BLOB_MOD_SHA}))
                }
                ("GET", p) if p == format!("/repos/octo/demo/git/commits/{HEAD_SHA}") => {
                    MockResponse::json(200, json!({"tree": {"sha": BASE_TREE_SHA}}))
                }
                ("POST", "/repos/octo/demo/git/trees") => {
                    MockResponse::json(201, json!({"sha": NEW_TREE_SHA}))
                }
                ("POST", "/repos/octo/demo/git/commits") => {
                    MockResponse::json(201, json!({"sha": NEW_COMMIT_SHA}))
                }
                ("PATCH", "/repos/octo/demo/git/refs/heads/feature/build") => MockResponse::json(
                    200,
                    json!({"ref": "refs/heads/feature/build", "object": {"sha": NEW_COMMIT_SHA}}),
                ),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge =
            GitHubForge::new(test_config(&server, pkcs8_pem.clone())).expect("construct forge");
        let request = UpdatePullRequest {
            repo: "octo/demo".to_string(),
            pull_request: 42,
            parent_sha: HEAD_SHA.to_string(),
            tree_base_sha: None,
            branch: "feature/build".to_string(),
            changes: vec![ForgeFileChange {
                path: "src/lib.rs".to_string(),
                status: "M".to_string(),
                content: Some(mod_content.to_vec()),
            }],
            commit_message: "Fix review findings".to_string(),
        };
        let updated = forge
            .update_pull_request(&request)
            .expect("update pull request");
        assert_eq!(
            updated,
            CreatedPullRequest {
                number: 42,
                node_id: "PR_node_42".to_string(),
                head_sha: NEW_COMMIT_SHA.to_string(),
                branch: "feature/build".to_string(),
                html_url: "https://github.com/octo/demo/pull/42".to_string(),
            }
        );

        let requests = server.requests();
        let sequence: Vec<(String, String)> = requests
            .iter()
            .map(|request| (request.method.clone(), request.path.clone()))
            .collect();
        assert_eq!(
            sequence,
            vec![
                (
                    "POST".to_string(),
                    "/app/installations/777/access_tokens".to_string()
                ),
                ("GET".to_string(), "/repos/octo/demo/pulls/42".to_string()),
                ("POST".to_string(), "/repos/octo/demo/git/blobs".to_string()),
                (
                    "GET".to_string(),
                    format!("/repos/octo/demo/git/commits/{HEAD_SHA}")
                ),
                ("POST".to_string(), "/repos/octo/demo/git/trees".to_string()),
                (
                    "POST".to_string(),
                    "/repos/octo/demo/git/commits".to_string()
                ),
                (
                    "PATCH".to_string(),
                    "/repos/octo/demo/git/refs/heads/feature/build".to_string()
                ),
            ]
        );
        assert!(!requests
            .iter()
            .any(|request| request.method == "POST" && request.path == "/repos/octo/demo/pulls"));

        let blob_request = requests
            .iter()
            .find(|request| request.path == "/repos/octo/demo/git/blobs")
            .expect("blob request");
        assert_eq!(
            blob_request.json_body(),
            json!({"content": mod_b64, "encoding": "base64"})
        );
        let tree_request = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path == "/repos/octo/demo/git/trees"
            })
            .expect("tree request");
        assert_eq!(
            tree_request.json_body(),
            json!({
                "base_tree": BASE_TREE_SHA,
                "tree": [
                    {"path": "src/lib.rs", "mode": "100644", "type": "blob", "sha": BLOB_MOD_SHA},
                ],
            })
        );
        let commit_request = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path == "/repos/octo/demo/git/commits"
            })
            .expect("commit request");
        assert_eq!(
            commit_request.json_body(),
            json!({
                "message": "Fix review findings",
                "tree": NEW_TREE_SHA,
                "parents": [HEAD_SHA],
            })
        );
        let patch_request = requests
            .iter()
            .find(|request| request.method == "PATCH")
            .expect("patch ref request");
        assert_eq!(
            patch_request.path,
            "/repos/octo/demo/git/refs/heads/feature/build"
        );
        assert_eq!(
            patch_request.json_body(),
            json!({"sha": NEW_COMMIT_SHA, "force": false})
        );
        let expected_auth = format!("Bearer {TOKEN}");
        for request in requests
            .iter()
            .filter(|request| request.path != "/app/installations/777/access_tokens")
        {
            assert_eq!(
                request.header("authorization"),
                Some(expected_auth.as_str())
            );
        }

        let requests_before_validation = server.requests().len();
        let mut invalid_cases = Vec::new();
        let mut case = request.clone();
        case.repo = "invalid".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.pull_request = 0;
        invalid_cases.push(case);
        let mut case = request.clone();
        case.parent_sha = "not-a-sha".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = String::new();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.branch = "feature/../escape".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.commit_message = "  ".to_string();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.changes.clear();
        invalid_cases.push(case);
        let mut case = request.clone();
        case.changes = vec![ForgeFileChange {
            path: "src/lib.rs".to_string(),
            status: "A".to_string(),
            content: None,
        }];
        invalid_cases.push(case);
        let mut case = request.clone();
        case.changes = vec![ForgeFileChange {
            path: "src/lib.rs".to_string(),
            status: "D".to_string(),
            content: Some(b"x".to_vec()),
        }];
        invalid_cases.push(case);
        for invalid in invalid_cases {
            let error = forge
                .update_pull_request(&invalid)
                .expect_err("invalid update should fail");
            let message = error.to_string();
            assert!(!message.contains(TOKEN));
            assert!(!message.contains("PRIVATE KEY"));
            assert!(!message.contains(&pkcs8_pem));
        }
        assert_eq!(server.requests().len(), requests_before_validation);

        let secret_token = "ghs_update_super_secret_token";
        let head_moved_server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": secret_token, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "node_id": "PR_node_42",
                        "html_url": "https://github.com/octo/demo/pull/42",
                        "head": {"sha": "5555555555555555555555555555555555555555", "ref": "feature/build"},
                    }),
                ),
                _ => MockResponse::text(500, "unexpected body ghs_update_super_secret_token"),
            }
        });
        let head_moved_forge = GitHubForge::new(test_config(&head_moved_server, pkcs8_pem.clone()))
            .expect("construct forge");
        let head_moved_error = head_moved_forge
            .update_pull_request(&request)
            .expect_err("head moved should fail");
        assert!(head_moved_error.to_string().contains("head SHA"));
        let head_moved_requests = head_moved_server.requests();
        assert_eq!(head_moved_requests.len(), 2);
        assert_eq!(head_moved_requests[1].path, "/repos/octo/demo/pulls/42");
        assert!(!head_moved_error.to_string().contains(secret_token));
        assert!(!head_moved_error.to_string().contains(&pkcs8_pem));

        let branch_mismatch_server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": secret_token, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo/pulls/42") => MockResponse::json(
                    200,
                    json!({
                        "node_id": "PR_node_42",
                        "html_url": "https://github.com/octo/demo/pull/42",
                        "head": {"sha": HEAD_SHA, "ref": "other/branch"},
                    }),
                ),
                _ => MockResponse::text(500, "unexpected request"),
            }
        });
        let branch_mismatch_forge =
            GitHubForge::new(test_config(&branch_mismatch_server, pkcs8_pem.clone()))
                .expect("construct forge");
        let branch_mismatch_error = branch_mismatch_forge
            .update_pull_request(&request)
            .expect_err("branch mismatch should fail");
        assert!(branch_mismatch_error.to_string().contains("branch"));
        assert_eq!(branch_mismatch_server.requests().len(), 2);
        assert!(!branch_mismatch_error.to_string().contains(secret_token));
        assert!(!branch_mismatch_error.to_string().contains(&pkcs8_pem));
    }

    #[test]
    fn retries_get_500_and_succeeds() {
        let (pkcs8_pem, _) = test_key_pems();
        let calls = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", "/repos/octo/demo") => {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        MockResponse::text(500, "temporary failure")
                    } else {
                        MockResponse::json(200, json!({"default_branch": "main"}))
                    }
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem))
            .expect("construct forge")
            .with_test_retry(|_| {});
        assert_eq!(
            forge.fetch_default_branch("octo/demo").expect("retry GET"),
            "main"
        );
        assert_eq!(server.request_count("GET", "/repos/octo/demo"), 2);
    }

    #[test]
    fn retries_patch_502_and_succeeds() {
        let (pkcs8_pem, _) = test_key_pems();
        let calls = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("PATCH", "/repos/octo/demo/git/refs/heads/feature/build") => {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        MockResponse::text(502, "bad gateway")
                    } else {
                        MockResponse::json(200, json!({"object": {"sha": HEAD_SHA}}))
                    }
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem))
            .expect("construct forge")
            .with_test_retry(|_| {});
        let body = json!({"sha": HEAD_SHA, "force": false});
        let response = forge
            .send_request(
                Method::PATCH,
                &format!(
                    "{}/repos/octo/demo/git/refs/heads/feature/build",
                    server.base_url
                ),
                GITHUB_JSON_ACCEPT,
                Some("test-token"),
                Some(&body),
                RetryPolicy::Retryable,
            )
            .expect("retry PATCH");
        assert_eq!(response.status().as_u16(), 200);
        let _ = response.bytes();
        assert_eq!(
            server.request_count("PATCH", "/repos/octo/demo/git/refs/heads/feature/build"),
            2
        );
    }

    #[test]
    fn retries_429_honoring_retry_after_with_cap() {
        let (pkcs8_pem, _) = test_key_pems();
        let calls = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/retry-after-test") => {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    match call {
                        1 => MockResponse::text(429, "").header("Retry-After", "2"),
                        2 => MockResponse::text(429, "").header("Retry-After", "9999"),
                        _ => MockResponse::text(200, "ok"),
                    }
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let delays = Arc::new(Mutex::new(Vec::new()));
        let sleeper_delays = Arc::clone(&delays);
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem))
            .expect("construct forge")
            .with_test_retry(move |delay| sleeper_delays.lock().unwrap().push(delay));
        let response = forge
            .send_request(
                Method::GET,
                &format!("{}/retry-after-test", server.base_url),
                GITHUB_JSON_ACCEPT,
                Some("test-token"),
                None,
                RetryPolicy::Retryable,
            )
            .expect("retry 429");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(server.request_count("GET", "/retry-after-test"), 3);
        assert_eq!(
            *delays.lock().unwrap(),
            vec![Duration::from_secs(2), Duration::from_secs(10)]
        );
    }

    #[test]
    fn does_not_retry_404() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("GET", "/not-found") => MockResponse::text(404, "not found"),
                    _ => MockResponse::text(500, "unexpected request"),
                },
            );
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem))
            .expect("construct forge")
            .with_test_retry(|_| {});
        let error = forge
            .send_request(
                Method::GET,
                &format!("{}/not-found", server.base_url),
                GITHUB_JSON_ACCEPT,
                Some("test-token"),
                None,
                RetryPolicy::Retryable,
            )
            .expect_err("404 must fail");
        assert!(error.to_string().contains("404"));
        assert_eq!(server.request_count("GET", "/not-found"), 1);
    }

    #[test]
    fn does_not_retry_non_idempotent_post_on_500() {
        let (pkcs8_pem, _) = test_key_pems();
        let server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("POST", "/repos/octo/demo/check-runs") => {
                        MockResponse::text(500, "temporary failure")
                    }
                    _ => MockResponse::text(404, "unexpected request"),
                },
            );
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem.clone()))
            .expect("construct forge")
            .with_test_retry(|_| {});
        let result = ReviewResult {
            verdict: Verdict::ChangesRequired,
            summary: "修正が必要".to_string(),
            findings: vec![Finding {
                severity: Severity::P2,
                path: "src/app.js".to_string(),
                line: 1,
                summary: "指摘".to_string(),
                rationale: "理由".to_string(),
            }],
        };
        let publication = build_publication(&result, false);
        let error = forge
            .post_review("octo/demo", 7, HEAD_SHA, &publication)
            .expect_err("check-run creation must fail");
        assert!(error.to_string().contains("500"));
        assert_eq!(
            server.request_count("POST", "/repos/octo/demo/check-runs"),
            1
        );

        let issue_server =
            MockServer::start(
                |request| match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                        200,
                        json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                    ),
                    ("POST", "/repos/octo/demo/issues") => {
                        MockResponse::text(500, "temporary failure")
                    }
                    _ => MockResponse::text(404, "unexpected request"),
                },
            );
        let issue_forge = GitHubForge::new(test_config(&issue_server, pkcs8_pem))
            .expect("construct forge")
            .with_test_retry(|_| {});
        let issue = NewSweepIssue {
            title: "title".to_string(),
            body: "body".to_string(),
        };
        let error = issue_forge
            .create_issue("octo/demo", &issue)
            .expect_err("issue creation must fail");
        assert!(error.to_string().contains("500"));
        assert_eq!(
            issue_server.request_count("POST", "/repos/octo/demo/issues"),
            1
        );
    }

    #[test]
    fn retries_access_token_post_and_idempotent_git_object_post() {
        let (pkcs8_pem, _) = test_key_pems();
        let token_calls = Arc::new(AtomicUsize::new(0));
        let blob_calls = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => {
                    let call = token_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        MockResponse::text(500, "temporary failure")
                    } else {
                        MockResponse::json(
                            200,
                            json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                        )
                    }
                }
                ("GET", "/repos/octo/demo") => {
                    MockResponse::json(200, json!({"default_branch": "main"}))
                }
                ("POST", "/repos/octo/demo/git/blobs") => {
                    let call = blob_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        MockResponse::text(502, "bad gateway")
                    } else {
                        MockResponse::json(200, json!({"sha": BLOB_AGENTS}))
                    }
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem))
            .expect("construct forge")
            .with_test_retry(|_| {});
        assert_eq!(
            forge
                .fetch_default_branch("octo/demo")
                .expect("token retry"),
            "main"
        );
        assert_eq!(
            server.request_count("POST", "/app/installations/777/access_tokens"),
            2
        );
        let blob: GitObjectShaResponse = forge
            .post_json(
                &format!("{}/repos/octo/demo/git/blobs", server.base_url),
                "test-token",
                &json!({"content": "aGVsbG8=", "encoding": "base64"}),
                "blob 作成",
                RetryPolicy::Retryable,
            )
            .expect("blob create");
        assert_eq!(blob.sha, BLOB_AGENTS);
        assert_eq!(
            server.request_count("POST", "/repos/octo/demo/git/blobs"),
            2
        );
    }

    #[test]
    fn parses_revert_targets_and_rejects_normal_pull_requests() {
        let target = crate::forge::parse_revert_target(
            "octo/demo",
            "Revert \"Fix flaky test\"",
            "This reverts commit 0123456789abcdef0123456789abcdef01234567.\n\nbody",
        )
        .expect("sha revert");
        assert_eq!(
            target.commit_sha.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(target.pull_request, None);

        let target = crate::forge::parse_revert_target(
            "octo/demo",
            "Revert \"Add feature\"",
            "Reverts octo/demo#42",
        )
        .expect("pr revert");
        assert_eq!(target.pull_request, Some(42));
        assert_eq!(target.commit_sha, None);

        let target = crate::forge::parse_revert_target(
            "octo/demo",
            "Normal title",
            "This reverts commit abcdef1234567890.",
        )
        .expect("sha phrase revert");
        assert_eq!(target.commit_sha.as_deref(), Some("abcdef1234567890"));

        assert!(crate::forge::parse_revert_target(
            "octo/demo",
            "Revert documentation cleanup",
            "No target in this body.",
        )
        .is_none());
        assert!(
            crate::forge::parse_revert_target("octo/demo", "Normal", "Reverts octo/demo#42",)
                .is_none()
        );
        assert!(crate::forge::parse_revert_target(
            "octo/demo",
            "Revert \"other\"",
            "Reverts octo/other#42",
        )
        .is_none());
    }

    #[test]
    fn fetch_closed_pull_requests_pages_and_parses_merged_reverts() {
        let (pkcs8_pem, _) = test_key_pems();
        let mut page1 = vec![json!({
            "number": 12,
            "title": "Revert \"Fix flaky test\"",
            "body": "This reverts commit 0123456789abcdef0123456789abcdef01234567.\nsecret-body-marker",
            "merged_at": "2026-12-25T00:00:00Z",
            "merge_commit_sha": "0123456789abcdef0123456789abcdef01234567",
        })];
        for index in 1..100 {
            page1.push(json!({
                "number": 1000 + index,
                "title": format!("filler {index}"),
                "body": null,
                "merged_at": null,
                "merge_commit_sha": null,
            }));
        }
        let page2 = vec![json!({
            "number": 11,
            "title": "Normal closed PR",
            "body": "normal body",
            "merged_at": "2026-12-24T00:00:00Z",
            "merge_commit_sha": null,
        })];
        let page1_for_handler = page1.clone();
        let server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                (
                    "GET",
                    "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=1",
                ) => MockResponse::json(200, Value::Array(page1_for_handler.clone())),
                (
                    "GET",
                    "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=2",
                ) => MockResponse::json(200, Value::Array(page2.clone())),
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let forge = GitHubForge::new(test_config(&server, pkcs8_pem)).expect("construct forge");
        let closed = forge
            .fetch_closed_pull_requests("octo/demo")
            .expect("fetch closed PRs");
        assert_eq!(closed.len(), 101);
        let revert = closed
            .iter()
            .find(|pull_request| pull_request.number == 12)
            .unwrap();
        assert!(revert.merged);
        assert_eq!(
            revert.merge_commit_sha.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert!(revert.body.contains("secret-body-marker"));
        let normal = closed
            .iter()
            .find(|pull_request| pull_request.number == 11)
            .unwrap();
        assert!(normal.merged);
        assert_eq!(normal.merge_commit_sha, None);
        let non_merged = closed
            .iter()
            .find(|pull_request| pull_request.number == 1001)
            .unwrap();
        assert!(!non_merged.merged);
        assert_eq!(closed[0].number, 11);

        assert_eq!(
            server.request_count(
                "GET",
                "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=1"
            ),
            1
        );
        assert_eq!(
            server.request_count(
                "GET",
                "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=2"
            ),
            1
        );
    }

    #[test]
    fn fetch_closed_pull_requests_caps_pages_and_hides_credentials_on_bad_responses() {
        let (pkcs8_pem, _) = test_key_pems();
        let full_page = Value::Array(
            (1..=100)
                .map(|index| {
                    json!({
                        "number": index,
                        "title": format!("filler {index}"),
                        "body": null,
                        "merged_at": null,
                        "merge_commit_sha": null,
                    })
                })
                .collect(),
        );
        let full_page_for_handler = full_page.clone();
        let limit_server = MockServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                    200,
                    json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
                ),
                ("GET", path)
                    if path.starts_with(
                        "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=",
                    ) =>
                {
                    MockResponse::json(200, full_page_for_handler.clone())
                }
                _ => MockResponse::text(404, "unexpected request"),
            }
        });
        let limit_forge =
            GitHubForge::new(test_config(&limit_server, pkcs8_pem.clone())).expect("forge");
        let error = limit_forge
            .fetch_closed_pull_requests("octo/demo")
            .expect_err("page limit must error");
        assert!(error.to_string().contains("ページ数が上限"));
        assert!(!error.to_string().contains(TOKEN));
        for page in 1..=5 {
            assert_eq!(
                limit_server.request_count(
                    "GET",
                    &format!(
                        "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page={page}"
                    )
                ),
                1
            );
        }
        assert_eq!(
            limit_server.request_count(
                "GET",
                "/repos/octo/demo/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=6"
            ),
            0
        );

        let bad_server = MockServer::start(|request| {
            match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/app/installations/777/access_tokens") => MockResponse::json(
                200,
                json!({"token": TOKEN, "expires_at": "2099-01-01T00:00:00Z"}),
            ),
            (
                "GET",
                "/repos/octo/bad/pulls?state=closed&per_page=100&sort=updated&direction=desc&page=1",
            ) => MockResponse::text(200, "{\"token\":\"ghs_secret_body\" malformed"),
            _ => MockResponse::text(404, "unexpected request"),
        }
        });
        let bad_forge = GitHubForge::new(test_config(&bad_server, pkcs8_pem)).expect("forge");
        let error = bad_forge
            .fetch_closed_pull_requests("octo/bad")
            .expect_err("bad JSON must error");
        let message = error.to_string();
        assert!(message.contains("解釈できません"));
        assert!(!message.contains(TOKEN));
        assert!(!message.contains("ghs_secret_body"));
    }
}
