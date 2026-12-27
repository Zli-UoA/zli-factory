//! zli-factory 制御盤のタスク API・検証・投稿・スイープ。

pub mod clock;
pub mod control_plane;
pub mod error;
pub mod fake;
pub mod forge;
pub mod github;
pub mod http;
pub mod publication;
pub mod store;
mod sweep;

pub use clock::{Clock, SystemClock};
pub use control_plane::{
    AuditEvent, ControlPlane, ControlPlaneConfig, ReviewRecord, SweepConfig, SweepReport,
    WorkerLimits,
};
pub use error::ControlPlaneError;
pub use fake::{FakeCreatedIssue, FakeForge, FakeIssueComment};
pub use forge::{
    CreatedSweepComment, CreatedSweepIssue, Forge, ForgeError, ForgeReview, NewSweepIssue,
    PostedReview, SweepCheck, SweepIssue, SweepIssueComment, SweepPullRequest, SweepSnapshot,
};
pub use github::{GitHubAppConfig, GitHubForge};
pub use http::{router, router_with_options, serve, serve_with_options, HttpOptions};
pub use publication::{build_publication, ReviewPublication};
pub use store::{Persistence, SqlitePersistence};
