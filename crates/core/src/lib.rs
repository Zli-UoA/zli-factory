//! エージェント CLI に依存しない review の契約と検証。

pub mod policy;
pub mod review;
pub mod secret;

pub use policy::{
    is_allowed_path, is_protected_path, is_snapshot_excluded, path_matches_glob,
    validate_auto_merge_config, validate_build_config, validate_plan_config,
    validate_review_config, Checks, FactoryConfig, Limits, PolicyError, PolicyStatus, ReviewCheck,
    Snapshot, VerifyCheck, DEFAULT_SNAPSHOT_MAX_FILE_BYTES, DEFAULT_SNAPSHOT_MAX_TOTAL_BYTES,
};
pub use review::{
    review_schema, validate_review_result, ChangedFile, Finding, ReviewResult, Severity,
    ValidationOutcome, Verdict,
};
pub use secret::scan_text;

pub const SCHEMA_VERSION: &str = "1";
pub const MAX_DIFF_BYTES: usize = 512 * 1024;
pub const MAX_POLICY_FILE_BYTES: usize = 256 * 1024;
pub const MAX_RESULT_BYTES: usize = 256 * 1024;
