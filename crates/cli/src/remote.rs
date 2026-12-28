use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use zli_factory_worker::fs_safe::{read_regular_file, SafeReadError};
use zli_factory_worker::{
    collect_worktree_changes, create_temp_task_dir, unpack_task_files, validate_build_result,
    validate_plan_result, validate_verify_result, FileChange, Result, SubmitBuildRequest,
    SubmitRequest, TaskEnvelope, TaskFile, WorkerError,
};

pub const LEASE_FILE_NAME: &str = ".zli-factory-lease.json";
const MAX_LEASE_BYTES: usize = 16 * 1024;
const MAX_TASK_METADATA_BYTES: usize = 512 * 1024;
pub const MAX_RESULT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub enum TaskSubmitRequest {
    Review(SubmitRequest),
    Build(SubmitBuildRequest),
    Plan(SubmitRequest),
    Verify(SubmitRequest),
}

fn default_review_kind() -> String {
    "review".to_string()
}

#[derive(Debug, Deserialize)]
struct TaskKindMetadata {
    #[serde(default = "default_review_kind")]
    task_kind: String,
}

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

/// `task.json` の `task_kind` を返す。古い task.json や review タスクは "review" として扱う。
pub fn read_task_kind(task_dir: &Path) -> Result<String> {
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
    let bytes = match read_regular_file(&task_dir.join("task.json"), MAX_TASK_METADATA_BYTES) {
        Ok(bytes) => bytes,
        Err(SafeReadError::Open(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok("review".to_string())
        }
        Err(err) => {
            return Err(WorkerError::input(format!(
                "cannot read task metadata: {err}"
            )))
        }
    };
    let metadata: TaskKindMetadata = serde_json::from_slice(&bytes)
        .map_err(|_| WorkerError::input("task metadata is not valid JSON"))?;
    Ok(metadata.task_kind)
}

pub fn build_submit_request_for_build(
    task_dir: &Path,
    result_path: Option<&Path>,
    harness: Option<String>,
    harness_version: Option<String>,
    model: Option<String>,
) -> Result<SubmitBuildRequest> {
    let lease = read_lease(task_dir)?;
    let result_path = result_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| task_dir.join("result.json"));
    let bytes = read_regular_file(&result_path, MAX_RESULT_BYTES)
        .map_err(|err| WorkerError::input(format!("cannot read build result: {err}")))?;
    let build_result = validate_build_result(&bytes)?;
    let result_json = serde_json::to_string(&build_result)
        .map_err(|_| WorkerError::internal("cannot encode build result"))?;
    let changes = collect_worktree_changes(task_dir)?
        .into_iter()
        .map(|change| FileChange {
            path: change.path,
            status: change.status,
            content_base64: change
                .content
                .map(|content| base64::engine::general_purpose::STANDARD.encode(content)),
        })
        .collect();
    Ok(SubmitBuildRequest {
        task_id: lease.task_id,
        fencing_token: lease.fencing_token,
        result_json,
        changes,
        harness,
        harness_version,
        model,
    })
}

pub fn build_submit_request_for_plan(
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
        .map_err(|err| WorkerError::input(format!("cannot read plan result: {err}")))?;
    let plan_result = validate_plan_result(&bytes)?;
    let result_json = serde_json::to_string(&plan_result)
        .map_err(|_| WorkerError::internal("cannot encode plan result"))?;
    Ok(SubmitRequest {
        task_id: lease.task_id,
        fencing_token: lease.fencing_token,
        result_json,
        harness,
        harness_version,
        model,
    })
}

pub fn build_submit_request_for_verify(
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
        .map_err(|err| WorkerError::input(format!("cannot read verify result: {err}")))?;
    let verify_result = validate_verify_result(&bytes)?;
    let result_json = serde_json::to_string(&verify_result)
        .map_err(|_| WorkerError::internal("cannot encode verify result"))?;
    Ok(SubmitRequest {
        task_id: lease.task_id,
        fencing_token: lease.fencing_token,
        result_json,
        harness,
        harness_version,
        model,
    })
}

/// `task.json` の `task_kind` を見て review / build / plan / verify の提出リクエストを作る。
pub fn build_submit_request_for_task(
    task_dir: &Path,
    result_path: Option<&Path>,
    harness: Option<String>,
    harness_version: Option<String>,
    model: Option<String>,
) -> Result<TaskSubmitRequest> {
    match read_task_kind(task_dir)?.as_str() {
        "review" => Ok(TaskSubmitRequest::Review(build_submit_request(
            task_dir,
            result_path,
            harness,
            harness_version,
            model,
        )?)),
        "build" => Ok(TaskSubmitRequest::Build(build_submit_request_for_build(
            task_dir,
            result_path,
            harness,
            harness_version,
            model,
        )?)),
        "plan" => Ok(TaskSubmitRequest::Plan(build_submit_request_for_plan(
            task_dir,
            result_path,
            harness,
            harness_version,
            model,
        )?)),
        "verify" => Ok(TaskSubmitRequest::Verify(build_submit_request_for_verify(
            task_dir,
            result_path,
            harness,
            harness_version,
            model,
        )?)),
        _ => Err(WorkerError::input("unsupported task kind in task metadata")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zli_factory_core::ChangedFile;
    use zli_factory_worker::{
        build_plan_task_package, build_task_package, build_verify_task_package, BuildTaskInput,
        BuildTaskSpec, CiStatus, ErrorKind, PlanTaskInput, PlanTaskSpec, TaskPackageFile,
        TaskPackageInput,
    };

    fn encoded(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn build_task_dir(root: &Path) -> PathBuf {
        let task_dir = root.join("build-task");
        let input = BuildTaskInput {
            spec: BuildTaskSpec {
                repo: "fixture".to_string(),
                base_sha: "a".repeat(40),
                base_branch: "main".to_string(),
                title: "Add a file".to_string(),
                body: "Implement the change.".to_string(),
                issue_number: Some(1),
                task_type: "code".to_string(),
            },
            policy_files: vec![TaskFile {
                path: ".agents/factory.json".to_string(),
                content: br#"{"version":1,"agents":{"review":true,"build":true}}"#.to_vec(),
            }],
            repo_files: vec![
                TaskFile {
                    path: "src/app.js".to_string(),
                    content: b"old\n".to_vec(),
                },
                TaskFile {
                    path: "README.md".to_string(),
                    content: b"readme\n".to_vec(),
                },
            ],
        };
        let (_, files) = build_task_package(input).unwrap();
        unpack_task_files(&files, &task_dir).unwrap();
        write_lease(
            &task_dir,
            &Lease {
                task_id: "task-build-1".to_string(),
                fencing_token: 9,
            },
        )
        .unwrap();
        task_dir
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

    #[test]
    fn builds_build_submit_request_with_base64_changes_and_canonical_result() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = build_task_dir(temp.path());

        fs::write(task_dir.join("repo/src/app.js"), b"new\n").unwrap();
        fs::create_dir_all(task_dir.join("repo/docs")).unwrap();
        fs::write(task_dir.join("repo/docs/new.md"), b"added\n").unwrap();
        fs::remove_file(task_dir.join("repo/README.md")).unwrap();
        fs::write(
            task_dir.join("result.json"),
            b"{ \"summary\" : \"\xe5\xae\x9f\xe8\xa3\x85\xe3\x81\x97\xe3\x81\xbe\xe3\x81\x97\xe3\x81\x9f\" }",
        )
        .unwrap();

        let request = build_submit_request_for_task(
            &task_dir,
            None,
            Some("opencode".to_string()),
            Some("2.2.7".to_string()),
            Some("deepseek".to_string()),
        )
        .unwrap();
        let TaskSubmitRequest::Build(request) = request else {
            panic!("expected build request");
        };
        assert_eq!(request.task_id, "task-build-1");
        assert_eq!(request.fencing_token, 9);
        assert_eq!(request.result_json, "{\"summary\":\"実装しました\"}");
        assert_eq!(request.harness.as_deref(), Some("opencode"));
        assert_eq!(request.harness_version.as_deref(), Some("2.2.7"));
        assert_eq!(request.model.as_deref(), Some("deepseek"));

        let changes: Vec<(String, String, Option<String>)> = request
            .changes
            .iter()
            .map(|change| {
                (
                    change.path.clone(),
                    change.status.clone(),
                    change.content_base64.clone(),
                )
            })
            .collect();
        assert_eq!(
            changes,
            vec![
                ("README.md".to_string(), "D".to_string(), None),
                (
                    "docs/new.md".to_string(),
                    "A".to_string(),
                    Some(encoded(b"added\n"))
                ),
                (
                    "src/app.js".to_string(),
                    "M".to_string(),
                    Some(encoded(b"new\n"))
                ),
            ]
        );

        let custom = temp.path().join("custom-result.json");
        fs::write(&custom, b"{\"summary\":\"custom\"}").unwrap();
        let request =
            build_submit_request_for_build(&task_dir, Some(&custom), None, None, None).unwrap();
        assert_eq!(request.result_json, "{\"summary\":\"custom\"}");
    }

    #[test]
    fn builds_plan_submit_request_and_dispatches_plan_kind() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = temp.path().join("plan-task");
        let input = PlanTaskInput {
            spec: PlanTaskSpec {
                repo: "fixture".to_string(),
                base_sha: "a".repeat(40),
                base_branch: "main".to_string(),
                title: "Add a feature".to_string(),
                body: "Details".to_string(),
                issue_number: 12,
                task_type: "code".to_string(),
                request_kind: "implement".to_string(),
            },
            policy_files: vec![TaskFile {
                path: ".agents/factory.json".to_string(),
                content: br#"{"version":1,"agents":{"plan":true,"build":true}}"#.to_vec(),
            }],
            repo_files: vec![TaskFile {
                path: "src/app.js".to_string(),
                content: b"old\n".to_vec(),
            }],
        };
        let (_, files) = build_plan_task_package(input).unwrap();
        unpack_task_files(&files, &task_dir).unwrap();
        write_lease(
            &task_dir,
            &Lease {
                task_id: "task-plan-1".to_string(),
                fencing_token: 4,
            },
        )
        .unwrap();
        fs::write(
            task_dir.join("result.json"),
            b"{ \"summary\" : \"plan\", \"paths\" : [\"src/app.js\"] }",
        )
        .unwrap();
        let request = build_submit_request_for_task(&task_dir, None, None, None, None).unwrap();
        let TaskSubmitRequest::Plan(request) = request else {
            panic!("expected plan request");
        };
        assert_eq!(request.task_id, "task-plan-1");
        assert_eq!(request.fencing_token, 4);
        assert_eq!(
            request.result_json,
            "{\"summary\":\"plan\",\"paths\":[\"src/app.js\"],\"acceptance_criteria\":[],\"test_plan\":[],\"risks\":[],\"task_breakdown\":[],\"open_questions\":[]}"
        );

        fs::write(
            task_dir.join("result.json"),
            br#"{"summary":"bad","paths":["../outside"]}"#,
        )
        .unwrap();
        let err = build_submit_request_for_task(&task_dir, None, None, None, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
    }

    #[test]
    fn builds_verify_submit_request_and_dispatches_verify_kind() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = temp.path().join("verify-task");
        let input = TaskPackageInput {
            repo: "fixture".to_string(),
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            merge_base_sha: "a".repeat(40),
            changed_files: vec![ChangedFile {
                status: "M".to_string(),
                path: "src/app.js".to_string(),
                old_path: None,
            }],
            policy_files: vec![TaskFile {
                path: ".agents/factory.json".to_string(),
                content: br#"{"version":1,"checks":{"verify":{"required":true}}}"#.to_vec(),
            }],
            repo_files: vec![TaskFile {
                path: "src/app.js".to_string(),
                content: b"export const ok = true;\n".to_vec(),
            }],
            raw_diff: b"diff --git a/src/app.js b/src/app.js\n".to_vec(),
            ci_status: CiStatus::unknown(),
        };
        let (_, files) = build_verify_task_package(input).unwrap();
        unpack_task_files(&files, &task_dir).unwrap();
        write_lease(
            &task_dir,
            &Lease {
                task_id: "task-verify-1".to_string(),
                fencing_token: 6,
            },
        )
        .unwrap();
        assert_eq!(read_task_kind(&task_dir).unwrap(), "verify");
        fs::write(
            task_dir.join("result.json"),
            br#"{ "verdict" : "pass", "summary" : "ok", "checked_tests" : ["tests/a.rs"], "commands" : ["cargo test"], "regression_test_check" : "not_applicable", "regression_test_detail" : "docs only" }"#,
        )
        .unwrap();
        let request = build_submit_request_for_task(
            &task_dir,
            None,
            Some("opencode".to_string()),
            Some("2.2.7".to_string()),
            Some("model".to_string()),
        )
        .unwrap();
        let TaskSubmitRequest::Verify(request) = request else {
            panic!("expected verify request");
        };
        assert_eq!(request.task_id, "task-verify-1");
        assert_eq!(request.fencing_token, 6);
        assert!(request.result_json.contains("\"verdict\":\"pass\""));
        assert!(request
            .result_json
            .contains("\"checked_tests\":[\"tests/a.rs\"]"));
        assert!(request
            .result_json
            .contains("\"regression_test_check\":\"not_applicable\""));
        assert_eq!(request.harness.as_deref(), Some("opencode"));
        assert_eq!(request.harness_version.as_deref(), Some("2.2.7"));
        assert_eq!(request.model.as_deref(), Some("model"));

        let token = format!("ghp_{}", "A".repeat(36));
        let secret = serde_json::json!({
            "verdict": "pass",
            "summary": format!("leaked {token}"),
            "checked_tests": ["tests/a.rs"],
            "commands": ["cargo test"],
            "regression_test_check": "not_applicable",
            "regression_test_detail": "docs only"
        });
        fs::write(task_dir.join("result.json"), secret.to_string()).unwrap();
        let err = build_submit_request_for_task(&task_dir, None, None, None, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
        assert!(err.to_string().contains("secret detected"));
        assert!(!err.to_string().contains(&token));

        let bad = serde_json::json!({
            "verdict": "approve",
            "summary": "ok",
            "checked_tests": [],
            "commands": [],
            "regression_test_check": "not_applicable",
            "regression_test_detail": "docs only"
        });
        fs::write(task_dir.join("result.json"), bad.to_string()).unwrap();
        let err = build_submit_request_for_task(&task_dir, None, None, None, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
    }

    #[test]
    fn dispatches_by_task_kind_and_rejects_secret_or_unknown_kind() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = build_task_dir(temp.path());
        let token = format!("ghp_{}", "A".repeat(36));
        fs::write(
            task_dir.join("result.json"),
            serde_json::json!({"summary": format!("leaked {token}")}).to_string(),
        )
        .unwrap();
        let err = build_submit_request_for_task(&task_dir, None, None, None, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Input);
        assert!(err.to_string().contains("secret detected"));
        assert!(!err.to_string().contains(&token));

        let mut metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(task_dir.join("task.json")).unwrap()).unwrap();
        metadata["task_kind"] = serde_json::json!("unknown");
        fs::write(
            task_dir.join("task.json"),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
        assert_eq!(read_task_kind(&task_dir).unwrap(), "unknown");
        assert_eq!(
            build_submit_request_for_task(&task_dir, None, None, None, None)
                .unwrap_err()
                .kind(),
            ErrorKind::Input
        );
    }

    #[test]
    fn read_task_kind_defaults_to_review_for_missing_task_json() {
        let temp = tempfile::tempdir().unwrap();
        let task_dir = temp.path().join("task");
        fs::create_dir(&task_dir).unwrap();
        assert_eq!(read_task_kind(&task_dir).unwrap(), "review");
    }
}
