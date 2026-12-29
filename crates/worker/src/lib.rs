//! ローカル評価・単発 review のタスク契約と結果検証。

pub mod build_task;
pub mod ci;
pub mod error;
pub mod fs_safe;
pub mod plan_task;
pub mod protocol;
pub mod record;
pub mod snapshot;
pub mod store;
pub mod task;
pub mod task_package;
pub mod time;
pub mod verify_task;

pub use build_task::{
    build_result_schema, collect_worktree_changes, validate_build_result,
    validate_build_result_with_secrets, BuildResult, BuildTaskInput, BuildTaskSpec, WorktreeChange,
};
pub use ci::{CiCheck, CiState, CiStatus};
pub use error::{ErrorKind, Result, WorkerError};
pub use plan_task::{
    build_plan_task_package, plan_result_schema, validate_plan_result,
    validate_plan_result_with_secrets, PlanResult, PlanTaskBreakdown, PlanTaskInput, PlanTaskSpec,
};
pub use protocol::{
    ApiError, AutoMergeMetrics, BuildMetrics, BuildSubmitRequest, BuildSubmitResponse,
    CancelTaskResponse, CiFailureMetrics, FeedbackSubmitRequest, FeedbackSubmitResponse,
    FileChange, HumanInterventionMetrics, MetricsReport, NextTaskResponse, PlanMetrics,
    PlanSubmitResponse, PostedSummary, QueueMetrics, RevertMetrics, ReviewMetrics,
    StalledTaskMetrics, SubmitBuildRequest, SubmitRequest, SubmitResponse, TaskActionRequest,
    TaskActionResponse, TaskEnvelope, TaskPackageFile, VerifyMetrics, WorkerMetrics, WorkerStatus,
};
pub use record::{
    AgentInfo, AgentRecord, ReviewOutcome, RunRecord, SavedPaths, TaskMetadata, ValidationRecord,
};
pub use snapshot::create_snapshot;
pub use store::{default_state_root, save_review};
pub use task::{create_temp_task_dir, prepare_review_task, submit_local_review, PreparedTask};
pub use task_package::{render_task_contract_files, unpack_task_files, TaskFile, TaskPackageInput};
pub use verify_task::{
    build_verify_task_package, validate_verify_result, validate_verify_result_with_secrets,
    verify_result_schema, RegressionTestCheck, VerifyResult, VerifyTaskInput,
};

/// review / build のタスクパッケージ入力を受け付けるための共通インターフェース。
pub trait TaskPackageBuilder {
    fn into_task_package(self) -> Result<(TaskMetadata, Vec<TaskFile>)>;
}

impl TaskPackageBuilder for TaskPackageInput {
    fn into_task_package(self) -> Result<(TaskMetadata, Vec<TaskFile>)> {
        task_package::build_task_package(self)
    }
}

impl TaskPackageBuilder for BuildTaskInput {
    fn into_task_package(self) -> Result<(TaskMetadata, Vec<TaskFile>)> {
        build_task::build_task_package(self)
    }
}

/// 入力の種類に応じて review / build のタスクパッケージを作る。
pub fn build_task_package<I: TaskPackageBuilder>(
    input: I,
) -> Result<(TaskMetadata, Vec<TaskFile>)> {
    input.into_task_package()
}
