use crate::error::{Result, WorkerError};
use crate::fs_safe::write_new_private_file;
use crate::record::{RunRecord, SavedPaths};
use crate::time::unique_suffix;
use std::fs;
use std::path::{Path, PathBuf};
use zli_factory_core::ReviewResult;

pub fn default_state_root() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os("ZLI_FACTORY_STATE_DIR") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    if let Some(value) = std::env::var_os("XDG_STATE_HOME") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value).join("zli-factory"));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home).join(".local/state/zli-factory"));
        }
    }
    Err(WorkerError::config(
        "cannot determine state directory; pass --save-dir",
    ))
}

fn validate_destination(dest: &Path) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(WorkerError::input(
                    "save directory must be a directory and not a symlink",
                ));
            }
            let mut entries = fs::read_dir(dest)
                .map_err(|err| WorkerError::input(format!("cannot inspect save dir: {err}")))?;
            if entries.next().is_some() {
                return Err(WorkerError::input("save directory is not empty"));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(WorkerError::input(format!(
                "cannot inspect save directory: {err}"
            )));
        }
    }
    Ok(())
}

fn encode_json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| WorkerError::internal(format!("cannot serialize record: {err}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// 検証済みの結果だけを、一時ディレクトリ経由で保存する。
pub fn save_review(dest: &Path, record: &RunRecord, result: &ReviewResult) -> Result<SavedPaths> {
    validate_destination(dest)?;
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)
        .map_err(|err| WorkerError::internal(format!("cannot create output parent: {err}")))?;

    let result_bytes = encode_json(result)?;
    let record_bytes = encode_json(record)?;
    let temp_dir = parent.join(format!(".zli-factory-tmp-{}", unique_suffix()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&temp_dir)
        .map_err(|err| WorkerError::internal(format!("cannot create output dir: {err}")))?;

    let write_result = (|| -> Result<()> {
        let result_path = temp_dir.join("result.json");
        let run_path = temp_dir.join("run.json");
        write_new_private_file(&result_path, &result_bytes)
            .map_err(|err| WorkerError::internal(format!("cannot write result.json: {err}")))?;
        write_new_private_file(&run_path, &record_bytes)
            .map_err(|err| WorkerError::internal(format!("cannot write run.json: {err}")))?;
        if dest.exists() {
            fs::remove_dir(dest).map_err(|err| {
                WorkerError::input(format!("cannot replace empty save dir: {err}"))
            })?;
        }
        fs::rename(&temp_dir, dest)
            .map_err(|err| WorkerError::internal(format!("cannot publish output dir: {err}")))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(err);
    }

    Ok(SavedPaths {
        dir: dest.to_path_buf(),
        result: dest.join("result.json"),
        run: dest.join("run.json"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{AgentRecord, ValidationRecord};
    use zli_factory_core::{ReviewResult, Verdict};

    fn sample_record() -> RunRecord {
        RunRecord {
            schema_version: "1".to_string(),
            run_id: "run".to_string(),
            generated_at: "2026-12-26T00:00:00Z".to_string(),
            repo: "fixture".to_string(),
            base_sha: "0".repeat(40),
            head_sha: "1".repeat(40),
            merge_base_sha: "0".repeat(40),
            policy_sha: "0".repeat(40),
            changed_files: Vec::new(),
            policy_files: Vec::new(),
            diff_truncated: false,
            diff_bytes: 0,
            prompt_sha256: "0".repeat(64),
            schema_sha256: "0".repeat(64),
            agent: AgentRecord {
                harness: Some("test".to_string()),
                harness_version: Some("1".to_string()),
                model: Some("test-model".to_string()),
                model_source: "self_reported".to_string(),
            },
            validation: ValidationRecord {
                result_schema_version: "1".to_string(),
                result_validated: true,
                secret_scan: "clean".to_string(),
            },
        }
    }

    #[test]
    fn save_publishes_private_files_and_rejects_non_empty_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("run");
        let record = sample_record();
        let result = ReviewResult {
            verdict: Verdict::Pass,
            summary: "ok".to_string(),
            findings: Vec::new(),
        };
        let saved = save_review(&dest, &record, &result).unwrap();
        assert!(saved.result.exists());
        assert!(saved.run.exists());
        let parsed: serde_json::Value =
            serde_json::from_slice(&fs::read(&saved.result).unwrap()).unwrap();
        assert_eq!(parsed["verdict"], "pass");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&saved.result).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                saved.dir.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        let err = save_review(&dest, &record, &result).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Input);

        let existing_empty = temp.path().join("empty");
        fs::create_dir(&existing_empty).unwrap();
        save_review(&existing_empty, &record, &result).unwrap();
    }
}
