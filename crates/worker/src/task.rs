use crate::error::{Result, WorkerError};
use crate::fs_safe::read_regular_file;
use crate::record::{
    AgentInfo, AgentRecord, ReviewOutcome, RunRecord, TaskMetadata, ValidationRecord,
};
use crate::snapshot::create_snapshot;
use crate::store::{default_state_root, save_review};
use crate::time::{now_utc, unique_suffix};
use std::fs;
use std::path::{Path, PathBuf};
use zli_factory_core::{validate_review_result, MAX_RESULT_BYTES, SCHEMA_VERSION};

const MAX_TASK_METADATA_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub struct PreparedTask {
    pub task_dir: PathBuf,
    pub metadata: TaskMetadata,
}

/// CLI が省略時に使う一時タスクディレクトリを作る。
pub fn create_temp_task_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("zli-factory-review-{}", unique_suffix()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|err| WorkerError::internal(format!("cannot create task directory: {err}")))?;
    Ok(dir)
}

/// base / head / merge-base から review タスク一式を用意する。
pub fn prepare_review_task(
    repo: &Path,
    base: &str,
    head: &str,
    task_dir: &Path,
) -> Result<PreparedTask> {
    let metadata = create_snapshot(repo, base, head, task_dir)?;
    let task_dir = task_dir
        .canonicalize()
        .map_err(|err| WorkerError::input(format!("cannot resolve task directory: {err}")))?;
    Ok(PreparedTask { task_dir, metadata })
}

fn normalize_agent_field(label: &str, value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim().to_string();
    if value.is_empty() || value.len() > 256 || value.chars().any(|ch| ch.is_control()) {
        return Err(WorkerError::config(format!("invalid {label}")));
    }
    Ok(Some(value))
}

fn agent_record(info: AgentInfo) -> Result<AgentRecord> {
    let harness = normalize_agent_field("harness", info.harness)?;
    let harness_version = normalize_agent_field("harness-version", info.harness_version)?;
    let model = normalize_agent_field("model", info.model)?;
    let model_source = if model.is_some() {
        "self_reported"
    } else {
        "unknown"
    };
    Ok(AgentRecord {
        harness,
        harness_version,
        model,
        model_source: model_source.to_string(),
    })
}

/// ローカルで書き出された `result.json` を検証し、保存して表示用に返す。
pub fn submit_local_review(
    task_dir: &Path,
    result_path: Option<&Path>,
    save_dir: Option<&Path>,
    agent: AgentInfo,
) -> Result<ReviewOutcome> {
    let metadata_bytes = read_regular_file(&task_dir.join("task.json"), MAX_TASK_METADATA_BYTES)
        .map_err(|err| WorkerError::input(format!("cannot read task metadata: {err}")))?;
    let metadata: TaskMetadata = serde_json::from_slice(&metadata_bytes)
        .map_err(|_| WorkerError::input("task metadata is not valid JSON"))?;
    if metadata.schema_version != SCHEMA_VERSION {
        return Err(WorkerError::input(
            "unsupported task metadata schema version",
        ));
    }

    let result_path = result_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| task_dir.join("result.json"));
    let result_bytes = read_regular_file(&result_path, MAX_RESULT_BYTES)
        .map_err(|err| WorkerError::input(format!("unsafe or missing review result: {err}")))?;
    let changed_paths = metadata.changed_paths();
    let validation = validate_review_result(&result_bytes, &changed_paths, &[]);
    if !validation.ok {
        return Err(WorkerError::input(format!(
            "review result rejected: {}",
            validation.errors.join("; ")
        )));
    }
    let result = validation
        .result
        .ok_or_else(|| WorkerError::internal("validated result is missing"))?;
    let agent_record = agent_record(agent)?;

    let now = now_utc();
    let suffix = unique_suffix();
    let head_prefix: String = metadata.head_sha.chars().take(12).collect();
    let suffix_prefix: String = suffix.chars().take(8).collect();
    let run_id = format!("{}-{head_prefix}-{suffix_prefix}", now.compact);
    let record = RunRecord {
        schema_version: SCHEMA_VERSION.to_string(),
        run_id,
        generated_at: now.rfc3339,
        repo: metadata.repo,
        base_sha: metadata.base_sha,
        head_sha: metadata.head_sha,
        merge_base_sha: metadata.merge_base_sha,
        policy_sha: metadata.policy_sha,
        changed_files: metadata.changed_files,
        policy_files: metadata.policy_files,
        diff_truncated: metadata.diff_truncated,
        diff_bytes: metadata.diff_bytes,
        prompt_sha256: metadata.prompt_sha256,
        schema_sha256: metadata.schema_sha256,
        agent: agent_record,
        validation: ValidationRecord {
            result_schema_version: SCHEMA_VERSION.to_string(),
            result_validated: true,
            secret_scan: "clean".to_string(),
        },
    };

    let destination = match save_dir {
        Some(path) => path.to_path_buf(),
        None => default_state_root()?.join("runs").join(&record.run_id),
    };
    let saved = save_review(&destination, &record, &result)?;
    Ok(ReviewOutcome {
        run: record,
        result,
        saved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use zli_factory_core::Verdict;

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn fixture_repo(root: &Path) -> (PathBuf, String, String) {
        let repo = root.join("fixture");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join(".agents")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "zli-factory-test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("README.md"), "# fixture\n").unwrap();
        fs::write(repo.join("src/app.js"), "export const ok = false;\n").unwrap();
        fs::write(
            repo.join(".agents/factory.json"),
            "{\"version\":1,\"agents\":{\"review\":true}}\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("src/app.js"), "export const ok = true;\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "head"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        (repo, base, head)
    }

    fn ok_result_json() -> String {
        serde_json::to_string(&zli_factory_core::ReviewResult {
            verdict: Verdict::Pass,
            summary: "問題なし".to_string(),
            findings: Vec::new(),
        })
        .unwrap()
    }

    fn agent() -> AgentInfo {
        AgentInfo {
            harness: Some("opencode".to_string()),
            harness_version: Some("2.2.7".to_string()),
            model: Some("deepseek-v4.1-flash".to_string()),
        }
    }

    #[test]
    fn prepare_and_submit_local_review_saves_validated_result() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, base, head) = fixture_repo(temp.path());
        let task_dir = temp.path().join("task");
        let prepared = prepare_review_task(&repo, &base, &head, &task_dir).unwrap();
        assert_eq!(prepared.metadata.head_sha, head);
        assert!(task_dir.join("task.md").is_file());
        assert!(!task_dir.join("result.json").exists());

        fs::write(task_dir.join("result.json"), ok_result_json()).unwrap();
        let save_dir = temp.path().join("saved");
        let outcome = submit_local_review(&task_dir, None, Some(&save_dir), agent()).unwrap();
        assert_eq!(outcome.result.verdict, Verdict::Pass);
        assert_eq!(outcome.run.repo, "fixture");
        assert_eq!(outcome.run.head_sha, head);
        assert_eq!(outcome.run.agent.harness.as_deref(), Some("opencode"));
        assert_eq!(outcome.run.agent.model_source, "self_reported");
        assert_eq!(outcome.run.validation.secret_scan, "clean");
        assert!(outcome.saved.result.is_file());
        assert!(outcome.saved.run.is_file());
        let saved_result: serde_json::Value =
            serde_json::from_slice(&fs::read(&outcome.saved.result).unwrap()).unwrap();
        assert_eq!(saved_result["verdict"], "pass");
    }

    #[test]
    fn submit_rejects_invalid_schema_secret_and_symlink_without_saving() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, base, head) = fixture_repo(temp.path());
        let task_dir = temp.path().join("task");
        prepare_review_task(&repo, &base, &head, &task_dir).unwrap();

        let cases: Vec<(&str, String)> = vec![
            (
                "invalid schema",
                r#"{"verdict":"pass","summary":"x","findings":[{"x":1}]}"#.to_string(),
            ),
            (
                "secret",
                r#"{"verdict":"needs_human","summary":"token ghp_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","findings":[]}"#.to_string(),
            ),
        ];
        for (name, raw) in cases {
            fs::write(task_dir.join("result.json"), raw).unwrap();
            let save_dir = temp.path().join(format!("saved-{name}"));
            let err = submit_local_review(&task_dir, None, Some(&save_dir), agent()).unwrap_err();
            assert_eq!(err.kind(), crate::error::ErrorKind::Input, "{name}");
            assert!(!err.to_string().contains("ghp_"), "{name}");
            assert!(!save_dir.exists(), "{name}");
        }

        let outside = temp.path().join("outside.json");
        fs::write(&outside, ok_result_json()).unwrap();
        let result_path = task_dir.join("result.json");
        fs::remove_file(&result_path).unwrap();
        std::os::unix::fs::symlink(&outside, &result_path).unwrap();
        let save_dir = temp.path().join("saved-symlink");
        let err = submit_local_review(&task_dir, None, Some(&save_dir), agent()).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Input);
        assert!(err.to_string().contains("unsafe or missing review result"));
        assert!(!save_dir.exists());
    }

    #[test]
    fn submit_rejects_missing_or_invalid_task_metadata_and_agent_fields() {
        let temp = tempfile::tempdir().unwrap();
        let empty = temp.path().join("empty-task");
        fs::create_dir(&empty).unwrap();
        let err =
            submit_local_review(&empty, None, Some(&temp.path().join("s")), agent()).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Input);

        let (repo, base, head) = fixture_repo(temp.path());
        let task_dir = temp.path().join("task");
        prepare_review_task(&repo, &base, &head, &task_dir).unwrap();
        fs::write(task_dir.join("result.json"), ok_result_json()).unwrap();
        let err = submit_local_review(
            &task_dir,
            None,
            Some(&temp.path().join("s2")),
            AgentInfo {
                harness: Some("bad\nname".to_string()),
                harness_version: None,
                model: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Config);
    }

    #[test]
    fn temp_task_dir_is_private_and_unique() {
        let first = create_temp_task_dir().unwrap();
        let second = create_temp_task_dir().unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                first.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let _ = fs::remove_dir_all(first);
        let _ = fs::remove_dir_all(second);
    }
}
