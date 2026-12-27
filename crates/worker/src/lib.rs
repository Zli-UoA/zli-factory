//! ローカル評価・単発 review のタスク契約と結果検証。

pub mod ci;
pub mod error;
pub mod fs_safe;
pub mod protocol;
pub mod record;
pub mod snapshot;
pub mod store;
pub mod task;
pub mod task_package;
pub mod time;

pub use ci::{CiCheck, CiState, CiStatus};
pub use error::{ErrorKind, Result, WorkerError};
pub use protocol::{
    ApiError, NextTaskResponse, PostedSummary, SubmitRequest, SubmitResponse, TaskEnvelope,
    TaskPackageFile, WorkerStatus,
};
pub use record::{
    AgentInfo, AgentRecord, ReviewOutcome, RunRecord, SavedPaths, TaskMetadata, ValidationRecord,
};
pub use snapshot::create_snapshot;
pub use store::{default_state_root, save_review};
pub use task::{create_temp_task_dir, prepare_review_task, submit_local_review, PreparedTask};
pub use task_package::{
    build_task_package, render_task_contract_files, unpack_task_files, TaskFile, TaskPackageInput,
};
