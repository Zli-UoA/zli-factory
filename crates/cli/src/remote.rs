use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use zli_factory_worker::fs_safe::read_regular_file;
use zli_factory_worker::{
    create_temp_task_dir, unpack_task_files, Result, SubmitRequest, TaskEnvelope, TaskFile,
    WorkerError,
};

pub const LEASE_FILE_NAME: &str = ".zli-factory-lease.json";
const MAX_LEASE_BYTES: usize = 16 * 1024;
pub const MAX_RESULT_BYTES: usize = 256 * 1024;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub task_id: String,
    pub fencing_token: u64,
}

#[derive(Debug, Clone)]
pub struct PreparedRemoteTask {
    pub task_dir: PathBuf,
    pub task_id: String,
    pub task_kind: String,
    pub repo: String,
    pub pull_request: u64,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub lease_expires_at: u64,
    pub changed_files: Option<usize>,
}

fn decode_task_files(envelope: &TaskEnvelope) -> Result<Vec<TaskFile>> {
    let mut files = Vec::with_capacity(envelope.files.len());
    for file in &envelope.files {
        let content = base64::engine::general_purpose::STANDARD
            .decode(&file.content_base64)
            .map_err(|_| WorkerError::input("invalid base64 in task package"))?;
        files.push(TaskFile {
            path: file.path.clone(),
            content,
        });
    }
    Ok(files)
}

fn changed_files_count(files: &[TaskFile]) -> Option<usize> {
    let file = files
        .iter()
        .find(|file| file.path == "changed_files.json")?;
    let value: serde_json::Value = serde_json::from_slice(&file.content).ok()?;
    value.as_array().map(|items| items.len())
}

pub fn write_lease(task_dir: &Path, lease: &Lease) -> Result<()> {
    let path = task_dir.join(LEASE_FILE_NAME);
    let mut bytes = serde_json::to_vec_pretty(lease)
        .map_err(|_| WorkerError::internal("cannot encode task lease"))?;
    bytes.push(b'\n');

    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&path);
        return Err(WorkerError::internal(format!(
            "cannot write task lease: {err}"
        )));
    }
    #[cfg(unix)]
    {
        if let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&path);
            return Err(WorkerError::internal(format!(
                "cannot set task lease permissions: {err}"
            )));
        }
    }
    Ok(())
}

pub fn read_lease(task_dir: &Path) -> Result<Lease> {
    match fs::symlink_metadata(task_dir) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
        Ok(_) => {
            return Err(WorkerError::input(
                "task directory must be a directory and not a symlink",
            ))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(WorkerError::input("task directory does not exist"))
        }
        Err(err) => {
            return Err(WorkerError::input(format!(
                "cannot inspect task directory: {err}"
            )))
        }
    }
    let bytes = read_regular_file(&task_dir.join(LEASE_FILE_NAME), MAX_LEASE_BYTES)
        .map_err(|err| WorkerError::input(format!("cannot read task lease: {err}")))?;
    let lease: Lease = serde_json::from_slice(&bytes)
        .map_err(|_| WorkerError::input("task lease is not valid JSON"))?;
    if lease.task_id.is_empty() {
        return Err(WorkerError::input("task lease is invalid"));
    }
    Ok(lease)
}

/// 制御盤から受け取ったタスクを検証・展開し、lease ファイルを保存する。
pub fn prepare_remote_task(
    envelope: &TaskEnvelope,
    task_dir: Option<PathBuf>,
) -> Result<PreparedRemoteTask> {
    let files = decode_task_files(envelope)?;
    let changed_files = changed_files_count(&files);
    let (task_dir, created_temp) = match task_dir {
        Some(path) => (path, false),
        None => (create_temp_task_dir()?, true),
    };
    let lease = Lease {
        task_id: envelope.task_id.clone(),
        fencing_token: envelope.fencing_token,
    };
    let prepare_result = (|| -> Result<()> {
        unpack_task_files(&files, &task_dir)?;
        write_lease(&task_dir, &lease)?;
        Ok(())
    })();
    if let Err(err) = prepare_result {
        if created_temp {
            let _ = fs::remove_dir_all(&task_dir);
        }
        return Err(err);
    }
    Ok(PreparedRemoteTask {
        task_dir,
        task_id: envelope.task_id.clone(),
        task_kind: envelope.task_kind.clone(),
        repo: envelope.repo.clone(),
        pull_request: envelope.pull_request,
        base_sha: envelope.base_sha.clone(),
        head_sha: envelope.head_sha.clone(),
        merge_base_sha: envelope.merge_base_sha.clone(),
        lease_expires_at: envelope.lease_expires_at,
        changed_files,
    })
}

pub fn build_submit_request(
    task_dir: &Path,
    result_path: Option<&Path>,
    harness: Option<String>,
    harness_version: Option<String>,
    model: Option<String>,
) -> Result<SubmitRequest> {
    let lease = read_lease(task_dir)?;
    let result_path = result_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| task_dir.join("result.json"));
    let bytes = read_regular_file(&result_path, MAX_RESULT_BYTES)
        .map_err(|err| WorkerError::input(format!("cannot read review result: {err}")))?;
    let result_json = String::from_utf8(bytes)
        .map_err(|_| WorkerError::input("review result is not valid UTF-8"))?;
    Ok(SubmitRequest {
        task_id: lease.task_id,
        fencing_token: lease.fencing_token,
        result_json,
        harness,
        harness_version,
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zli_factory_worker::{ErrorKind, TaskPackageFile};

    fn encoded(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn envelope() -> TaskEnvelope {
        TaskEnvelope {
            task_id: "task-123".to_string(),
            task_kind: "review".to_string(),
            repo: "zoo2".to_string(),
            pull_request: 42,
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            merge_base_sha: "a".repeat(40),
            fencing_token: 7,
            lease_expires_at: 1_800_000_000,
            files: vec![
                TaskPackageFile {
                    path: "task.md".to_string(),
                    content_base64: encoded(b"task prompt\n"),
                },
                TaskPackageFile {
                    path: "changed_files.json".to_string(),
                    content_base64: encoded(br#"[{"path":"a"},{"path":"b"}]"#),
                },
            ],
        }
    }

    #[test]
    fn prepares_task_dir_with_private_lease_and_changed_file_count() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = temp.path().join("task");
        let prepared = prepare_remote_task(&envelope(), Some(task_dir.clone())).unwrap();
        assert_eq!(prepared.task_id, "task-123");
        assert_eq!(prepared.changed_files, Some(2));
        assert_eq!(prepared.pull_request, 42);
        assert_eq!(
            fs::read(task_dir.join("task.md")).unwrap(),
            b"task prompt\n"
        );

        let lease_path = task_dir.join(LEASE_FILE_NAME);
        #[cfg(unix)]
        assert_eq!(
            lease_path.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let lease = read_lease(&task_dir).unwrap();
        assert_eq!(lease.task_id, "task-123");
        assert_eq!(lease.fencing_token, 7);
    }

    #[test]
    fn prepare_rejects_bad_base64_and_non_empty_dir() {
        let temp = tempfile::tempdir().unwrap();
        let mut bad = envelope();
        bad.files[0].content_base64 = "!!!not-base64!!!".to_string();
        let err = prepare_remote_task(&bad, Some(temp.path().join("bad"))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
        assert!(!temp.path().join("bad").exists());

        let occupied = temp.path().join("occupied");
        fs::create_dir(&occupied).unwrap();
        fs::write(occupied.join("existing.txt"), b"x").unwrap();
        let err = prepare_remote_task(&envelope(), Some(occupied)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
    }

    #[test]
    fn read_lease_rejects_missing_symlink_and_invalid_json() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = temp.path().join("task");
        fs::create_dir(&task_dir).unwrap();
        assert_eq!(read_lease(&task_dir).unwrap_err().kind(), ErrorKind::Input);

        let outside = temp.path().join("outside.json");
        fs::write(&outside, br#"{"task_id":"t","fencing_token":1}"#).unwrap();
        std::os::unix::fs::symlink(&outside, task_dir.join(LEASE_FILE_NAME)).unwrap();
        let err = read_lease(&task_dir).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
        assert!(!err.to_string().contains("outside.json"));

        fs::remove_file(task_dir.join(LEASE_FILE_NAME)).unwrap();
        fs::write(task_dir.join(LEASE_FILE_NAME), b"not json").unwrap();
        assert_eq!(read_lease(&task_dir).unwrap_err().kind(), ErrorKind::Input);

        let link_dir = temp.path().join("link-dir");
        std::os::unix::fs::symlink(&task_dir, &link_dir).unwrap();
        assert_eq!(read_lease(&link_dir).unwrap_err().kind(), ErrorKind::Input);
    }

    #[test]
    fn builds_submit_request_from_default_and_explicit_result() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = temp.path().join("task");
        fs::create_dir(&task_dir).unwrap();
        write_lease(
            &task_dir,
            &Lease {
                task_id: "task-9".to_string(),
                fencing_token: 3,
            },
        )
        .unwrap();

        let result = r#"{"verdict":"pass","summary":"ok","findings":[]}"#;
        fs::write(task_dir.join("result.json"), result).unwrap();
        let request = build_submit_request(
            &task_dir,
            None,
            Some("opencode".to_string()),
            Some("2.2.7".to_string()),
            Some("deepseek".to_string()),
        )
        .unwrap();
        assert_eq!(request.task_id, "task-9");
        assert_eq!(request.fencing_token, 3);
        assert_eq!(request.result_json, result);
        assert_eq!(request.harness.as_deref(), Some("opencode"));
        assert_eq!(request.harness_version.as_deref(), Some("2.2.7"));
        assert_eq!(request.model.as_deref(), Some("deepseek"));

        let explicit = temp.path().join("custom-result.json");
        fs::write(&explicit, b"{\"verdict\":\"abstain\"}").unwrap();
        let request = build_submit_request(&task_dir, Some(&explicit), None, None, None).unwrap();
        assert_eq!(request.result_json, "{\"verdict\":\"abstain\"}");

        let link = temp.path().join("link-result.json");
        std::os::unix::fs::symlink(&explicit, &link).unwrap();
        assert_eq!(
            build_submit_request(&task_dir, Some(&link), None, None, None)
                .unwrap_err()
                .kind(),
            ErrorKind::Input
        );

        let oversize = temp.path().join("oversize.json");
        fs::write(&oversize, vec![b' '; MAX_RESULT_BYTES + 1]).unwrap();
        assert_eq!(
            build_submit_request(&task_dir, Some(&oversize), None, None, None)
                .unwrap_err()
                .kind(),
            ErrorKind::Input
        );

        let invalid_utf8 = temp.path().join("invalid.json");
        fs::write(&invalid_utf8, [0xff, 0xfe]).unwrap();
        assert_eq!(
            build_submit_request(&task_dir, Some(&invalid_utf8), None, None, None)
                .unwrap_err()
                .kind(),
            ErrorKind::Input
        );
    }
}
