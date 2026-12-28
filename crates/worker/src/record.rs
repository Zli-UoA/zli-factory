use crate::ci::CiState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use zli_factory_core::{ChangedFile, ReviewResult};

fn default_task_kind() -> String {
    "review".to_string()
}

/// タスクディレクトリの `task.json` に保存するメタデータ。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMetadata {
    pub schema_version: String,
    #[serde(default = "default_task_kind")]
    pub task_kind: String,
    /// plan タスクの要求種別（`consult` / `design` / `implement`）。plan 以外では None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_kind: Option<String>,
    pub repo: String,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub policy_sha: String,
    pub changed_files: Vec<ChangedFile>,
    pub policy_files: Vec<String>,
    #[serde(default)]
    pub ci_state: CiState,
    pub diff_truncated: bool,
    pub diff_bytes: usize,
    pub prompt_sha256: String,
    pub schema_sha256: String,
    pub created_at: String,
}

impl TaskMetadata {
    pub fn changed_paths(&self) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        for file in &self.changed_files {
            paths.insert(file.path.clone());
            if let Some(old_path) = &file.old_path {
                paths.insert(old_path.clone());
            }
        }
        paths
    }
}

/// ハーネスやモデルの自己申告情報。検証はせず、記録だけに使う。
#[derive(Debug, Clone, Default)]
pub struct AgentInfo {
    pub harness: Option<String>,
    pub harness_version: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRecord {
    pub harness: Option<String>,
    pub harness_version: Option<String>,
    pub model: Option<String>,
    pub model_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationRecord {
    pub result_schema_version: String,
    pub result_validated: bool,
    pub secret_scan: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub schema_version: String,
    pub run_id: String,
    pub generated_at: String,
    pub repo: String,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub policy_sha: String,
    pub changed_files: Vec<ChangedFile>,
    pub policy_files: Vec<String>,
    pub diff_truncated: bool,
    pub diff_bytes: usize,
    pub prompt_sha256: String,
    pub schema_sha256: String,
    pub agent: AgentRecord,
    pub validation: ValidationRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPaths {
    pub dir: PathBuf,
    pub result: PathBuf,
    pub run: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub run: RunRecord,
    pub result: ReviewResult,
    pub saved: SavedPaths,
}
