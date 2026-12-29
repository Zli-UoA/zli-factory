use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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

/// フィードバック送信のリクエスト。CLI と制御盤 HTTP API で共有する。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackSubmitRequest {
    pub repo: String,
    /// `bug` / `improvement` / `question` / `other`
    pub category: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// フィードバック送信の結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackSubmitResponse {
    pub repo: String,
    pub issue_number: u64,
    pub category: String,
    /// 同じ内容の open な Issue が既にあり、新規作成しなかった場合に true。
    pub duplicate: bool,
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

/// build の件数とステータス内訳。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildMetrics {
    pub total: usize,
    /// auto-merge でマージされた build 数。
    pub merged: usize,
    /// 人間へエスカレーションされた build 数。
    pub escalated: usize,
    /// PR を作成した build 数。
    pub pr_created: usize,
    /// 既存 PR を更新した fix build 数。
    pub pr_updated: usize,
    pub queued: usize,
    pub running: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// ステータスごとの件数（既知の区分に含まれない値も含む）。
    pub by_status: BTreeMap<String, usize>,
    /// build タスクの fix_round の合計。
    pub fix_rounds_total: u64,
    /// fix_round が 1 以上の build タスク数。
    pub fix_tasks: usize,
}

/// plan の件数とステータス内訳。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanMetrics {
    pub total: usize,
    pub auto_approved: usize,
    pub awaiting_human: usize,
    pub running: usize,
    pub queued: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// ステータスごとの件数（既知の区分に含まれない値も含む）。
    pub by_status: BTreeMap<String, usize>,
}

/// 投稿済み review の件数と verdict 内訳。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewMetrics {
    pub total: usize,
    pub pass: usize,
    pub changes_required: usize,
    pub needs_human: usize,
    pub abstain: usize,
    /// verdict ごとの件数（4 値以外も含む）。
    pub by_verdict: BTreeMap<String, usize>,
    /// 最初に投稿された review の時刻（Unix 秒）。
    pub first_posted_at: Option<u64>,
    /// 最後に投稿された review の時刻（Unix 秒）。
    pub last_posted_at: Option<u64>,
}

/// 投稿済み verify の件数と verdict 内訳。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyMetrics {
    pub total: usize,
    pub pass: usize,
    pub changes_required: usize,
    pub needs_human: usize,
    pub abstain: usize,
    /// verdict ごとの件数（4 値以外も含む）。
    pub by_verdict: BTreeMap<String, usize>,
    /// 最初に投稿された verify の時刻（Unix 秒）。
    pub first_posted_at: Option<u64>,
    /// 最後に投稿された verify の時刻（Unix 秒）。
    pub last_posted_at: Option<u64>,
}

/// build の outcome から見た auto-merge の成否。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoMergeMetrics {
    /// auto-merge でマージされた build 数。
    pub merged: usize,
    /// 人間へエスカレーションされた build 数。
    pub escalated: usize,
    /// PR が作成・更新されたが auto-merge の判定がまだの build 数。
    pub pending: usize,
    /// 上記以外（未実行・失敗・キャンセルなど）の build 数。
    pub other: usize,
}

/// 滞留しているタスクの詳細。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StalledTaskMetrics {
    pub task_id: String,
    pub task_kind: String,
    pub repo: String,
    pub pull_request: u64,
    /// "queued" または "running"。
    pub state: String,
    pub elapsed_secs: u64,
    #[serde(default)]
    pub waiting_reason: Option<String>,
    #[serde(default)]
    pub worker_id: Option<String>,
    #[serde(default)]
    pub lease_expires_at: Option<u64>,
    #[serde(default)]
    pub lease_expired_count: u32,
}

/// キュー内タスクの状態と待機理由。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueMetrics {
    pub queued: usize,
    pub running: usize,
    /// ワーカーの上限待ちで取得されないタスク数。
    pub waiting_for_worker_limit: usize,
    /// 待機理由ごとの件数（理由なしのタスクは含めない）。
    pub waiting_reasons: BTreeMap<String, usize>,
    /// 滞留しているタスクの総数（待機中 + 実行中）。
    #[serde(default)]
    pub stalled: usize,
    #[serde(default)]
    pub stalled_queued: usize,
    #[serde(default)]
    pub stalled_running: usize,
    /// 滞留しているタスクの詳細（task_id 順）。
    #[serde(default)]
    pub stalled_tasks: Vec<StalledTaskMetrics>,
}

/// ワーカー数と稼働状況（制御盤全体）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerMetrics {
    pub total: usize,
    /// 実行中タスクを持つワーカー数。
    pub active_workers: usize,
    /// 実行中タスク数の合計。
    pub active_tasks: usize,
    pub paused: usize,
    /// 日次・並列上限のいずれかで待機しているワーカー数。
    pub limit_blocked: usize,
    pub daily_limit_reached: usize,
    pub concurrent_limit_reached: usize,
}

/// auto-merge 判定時に観測した PR head ごとの CI 状態の集計。
/// 失敗率は success / failure を分母にした basis points（0〜10000）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiFailureMetrics {
    /// 観測した PR head の総数（success / failure / pending / unknown / none の合計）。
    #[serde(default)]
    pub total: usize,
    /// 失敗率の分母。success または failure と確定した PR head 数。
    #[serde(default)]
    pub evaluated: usize,
    #[serde(default)]
    pub success: usize,
    #[serde(default)]
    pub failure: usize,
    #[serde(default)]
    pub pending: usize,
    #[serde(default)]
    pub unknown: usize,
    #[serde(default)]
    pub none: usize,
    /// failure / evaluated * 10000。evaluated が 0 のときは 0。
    #[serde(default)]
    pub failure_rate_bps: u32,
}

/// auto-merge でマージされた PR と revert 検出結果の集計。
/// revert 率はマージ済み PR を母数にした basis points（0〜10000）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevertMetrics {
    /// auto-merge でマージされた PR の母数。
    #[serde(default)]
    pub merged: usize,
    /// revert PR と照合できたマージ済み PR の件数。
    #[serde(default)]
    pub reverted: usize,
    /// reverted / merged * 10000。merged が 0 のときは 0。
    #[serde(default)]
    pub revert_rate_bps: u32,
}

/// plan の awaiting_human からリンク済み build の build_task_queued までの承認待ち時間。
/// 人間の実際の作業時間ではなく代理指標。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanInterventionMetrics {
    /// 承認待ちが完了して build が投入されたサンプル数。
    #[serde(default)]
    pub completed_samples: usize,
    /// 完了サンプルの待ち時間合計（秒）。
    #[serde(default)]
    pub total_wait_secs: u64,
    /// 完了サンプルの平均待ち時間（秒）。サンプル 0 のときは 0。
    #[serde(default)]
    pub average_wait_secs: u64,
    /// 完了サンプルの最大待ち時間（秒）。
    #[serde(default)]
    pub max_wait_secs: u64,
    /// まだ build が投入されていない awaiting_human の plan 件数。
    #[serde(default)]
    pub unresolved: usize,
    /// 未解決の待ち時間の最大（秒）。
    #[serde(default)]
    pub longest_unresolved_wait_secs: u64,
}

/// 制御盤の評価・計測用の集計レポート。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricsReport {
    /// 集計対象の repo。None は全リポジトリ。
    pub repo: Option<String>,
    /// 集計時点の Unix 秒。
    pub generated_at: u64,
    /// 対象範囲の監査イベント数。
    pub audit_events: usize,
    /// 監査イベント種別ごとの件数。
    pub audit_event_kinds: BTreeMap<String, usize>,
    /// 対象範囲で最初の監査イベント時刻（Unix 秒）。
    pub first_event_at: Option<u64>,
    /// 対象範囲で最後の監査イベント時刻（Unix 秒）。
    pub last_event_at: Option<u64>,
    pub builds: BuildMetrics,
    pub plans: PlanMetrics,
    pub reviews: ReviewMetrics,
    #[serde(default)]
    pub verify: VerifyMetrics,
    pub auto_merge: AutoMergeMetrics,
    #[serde(default)]
    pub ci_failures: CiFailureMetrics,
    #[serde(default)]
    pub reverts: RevertMetrics,
    #[serde(default)]
    pub human_intervention: HumanInterventionMetrics,
    pub queue: QueueMetrics,
    pub workers: WorkerMetrics,
}
