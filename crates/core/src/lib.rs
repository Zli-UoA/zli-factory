//! エージェント CLI に依存しない review の契約と検証。

pub mod policy;
pub mod review;
pub mod secret;

pub use policy::{validate_review_config, FactoryConfig, PolicyError, PolicyStatus};
pub use review::{
    review_schema, validate_review_result, ChangedFile, Finding, ReviewResult, Severity,
    ValidationOutcome, Verdict,
};
pub use secret::scan_text;

pub const SCHEMA_VERSION: &str = "1";
pub const MAX_DIFF_BYTES: usize = 512 * 1024;
pub const MAX_POLICY_FILE_BYTES: usize = 256 * 1024;
pub const MAX_RESULT_BYTES: usize = 256 * 1024;
