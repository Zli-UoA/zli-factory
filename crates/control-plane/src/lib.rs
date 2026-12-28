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
    AuditEvent, AutoMergeMetrics, AutoMergeReport, BuildMetrics, BuildRecord, ControlPlane,
    ControlPlaneConfig, MetricsReport, PlanMetrics, PlanRecord, QueueMetrics, QueueStatus,
    QueuedTaskInfo, ReviewMetrics, ReviewRecord, SweepConfig, SweepReport, WorkerLimits,
    WorkerMetrics, WorkerUpdate, DEFAULT_BUILD_BASE_BRANCH, PLAN_APPROVED_LABEL,
};
pub use error::ControlPlaneError;
pub use fake::{FakeCreatedIssue, FakeForge, FakeIssueComment, FakeUpdatedPullRequest};
pub use forge::{
    BuildBase, CreatedPullRequest, CreatedSweepComment, CreatedSweepIssue, Forge, ForgeError,
    ForgeFileChange, ForgeIssue, ForgeReview, MergeOutcome, NewPullRequest, NewSweepIssue,
    PostedReview, SweepCheck, SweepIssue, SweepIssueComment, SweepPullRequest, SweepSnapshot,
    UpdatePullRequest,
};
pub use github::{GitHubAppConfig, GitHubForge};
pub use http::{router, router_with_options, serve, serve_with_options, HttpOptions};
pub use publication::{build_publication, ReviewPublication};
pub use store::{Persistence, SqlitePersistence};
