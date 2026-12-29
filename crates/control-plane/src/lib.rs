//! zli-factory 制御盤のタスク API・検証・投稿・スイープ・自律 build レーン。

mod auto_merge_log;
pub mod clock;
pub mod control_plane;
pub mod error;
pub mod fake;
pub mod forge;
mod gate;
pub mod github;
pub mod http;
pub mod publication;
pub mod store;
mod sweep;

pub use auto_merge_log::AutoMergeLogTracker;
pub use clock::{Clock, SystemClock};
pub use control_plane::{
    AuditEvent, AutoMergeMetrics, AutoMergeReport, BuildMetrics, BuildRecord, CiFailureMetrics,
    ControlPlane, ControlPlaneConfig, FeedbackRecord, FeedbackSubmitRequest,
    FeedbackSubmitResponse, HumanInterventionMetrics, MetricsReport, PlanMetrics, PlanRecord,
    QueueMetrics, QueueStatus, QueuedTaskInfo, RevertMetrics, ReviewMetrics, ReviewRecord,
    RunningTaskInfo, StalledTaskMetrics, SweepConfig, SweepReport, VerifyMetrics, VerifyRecord,
    WorkerLimits, WorkerMetrics, WorkerUpdate, DEFAULT_BUILD_BASE_BRANCH, FEEDBACK_MARKER_PREFIX,
    PLAN_APPROVED_LABEL, PLAN_REJECTED_LABEL, PLAN_REPLAN_LABEL, QUEUED_STALL_THRESHOLD_SECS,
    REQUEST_CONSULT_LABEL, REQUEST_DESIGN_LABEL, REQUEST_IMPLEMENT_LABEL,
};
pub use error::ControlPlaneError;
pub use fake::{
    FakeCreatedIssue, FakeForge, FakeIssueComment, FakeRemovedIssueLabel, FakeUpdatedPullRequest,
};
pub use forge::{
    BuildBase, ClosedPullRequest, CreatedPullRequest, CreatedSweepComment, CreatedSweepIssue,
    Forge, ForgeError, ForgeFileChange, ForgeIssue, ForgeReview, MergeOutcome, NewPullRequest,
    NewSweepIssue, PostedReview, SweepCheck, SweepIssue, SweepIssueComment, SweepPullRequest,
    SweepSnapshot, UpdatePullRequest,
};
pub use github::{GitHubAppConfig, GitHubForge};
pub use http::{router, router_with_options, serve, serve_with_options, HttpOptions};
pub use publication::{
    build_publication, build_verify_publication, ReviewPublication, REVIEW_CHECK_NAME,
    VERIFY_CHECK_NAME,
};
pub use store::{Persistence, SqlitePersistence};
