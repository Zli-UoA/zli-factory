use serde::{Deserialize, Serialize};

/// 制御盤が CLI に返すタスクファイル。内容は base64。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskPackageFile {
    pub path: String,
    pub content_base64: String,
}

/// CLI の `task next` / `task wait` が受け取るタスク。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskEnvelope {
    pub task_id: String,
    pub task_kind: String,
    pub repo: String,
    pub pull_request: u64,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub fencing_token: u64,
    pub lease_expires_at: u64,
    pub files: Vec<TaskPackageFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextTaskResponse {
    pub task: Option<TaskEnvelope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitRequest {
    pub task_id: String,
    pub fencing_token: u64,
    pub result_json: String,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub harness_version: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// "A" | "M" | "D"
    pub status: String,
    #[serde(default)]
    pub content_base64: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitBuildRequest {
    pub task_id: String,
    pub fencing_token: u64,
    pub result_json: String,
    pub changes: Vec<FileChange>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub harness_version: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// 別名（呼び出し側との互換用）。
pub type BuildSubmitRequest = SubmitBuildRequest;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSubmitResponse {
    pub task_id: String,
    /// 例: "pr_created", "rejected"
    pub status: String,
    pub pull_request: Option<u64>,
    pub branch: String,
    pub head_sha: Option<String>,
    #[serde(default)]
    pub review_task_id: Option<String>,
    pub reasons: Vec<String>,
}

/// plan タスク提出時の応答。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSubmitResponse {
    pub task_id: String,
    /// "awaiting_human" または "auto_approved"
    pub status: String,
    pub issue_number: Option<u64>,
    pub comment_id: Option<String>,
    #[serde(default)]
    pub build_task_id: Option<String>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostedSummary {
    pub check_name: String,
    pub check_title: String,
    pub check_conclusion: String,
    pub check_run_id: String,
    pub comment_id: Option<String>,
    pub comment_posted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitResponse {
    pub task_id: String,
    pub verdict: String,
    pub posted: PostedSummary,
}

/// ワーカーが実行中タスクの lease を明示的に解放・失敗させるリクエスト。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskActionRequest {
    pub task_id: String,
    pub fencing_token: u64,
}

/// lease の解放・失敗・キャンセル結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskActionResponse {
    pub task_id: String,
    /// "queued" | "failed" | "cancelled"
    pub status: String,
}

/// 運用者によるタスクキャンセルの結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelTaskResponse {
    pub task_id: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStatus {
    pub worker_id: String,
    pub name: String,
    pub paused: bool,
    pub active_tasks: u32,
    pub daily_tasks: u32,
    pub max_concurrent: u32,
    pub max_tasks_per_day: u32,
    pub queued_tasks: usize,
    /// 実行中タスクの ID（決定的な順序）。
    #[serde(default)]
    pub active_task_ids: Vec<String>,
    /// 次に日次カウントが UTC 日付境界でリセットされる時刻（Unix 秒）。
    #[serde(default)]
    pub daily_reset_at: u64,
    /// 当日の日次上限に達している。
    #[serde(default)]
    pub daily_limit_reached: bool,
    /// 並列上限に達している。
    #[serde(default)]
    pub concurrent_limit_reached: bool,
    /// 日次または並列上限のいずれかでタスクを取得できない。
    #[serde(default)]
    pub limit_blocked: bool,
    /// タスクを取得できない理由。例: "paused", "daily_limit", "concurrent_limit"。
    #[serde(default)]
    pub wait_blocked_reason: Option<String>,
    /// キュー内でワーカーの上限待ちになっているタスク数。
    #[serde(default)]
    pub queued_tasks_waiting_for_limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}
