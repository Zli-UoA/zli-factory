use crate::ci::CiStatus;
use crate::error::{Result, WorkerError};
use crate::record::TaskMetadata;
use crate::task_package::render_task_contract_files;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use tar::EntryType;
use zli_factory_core::{validate_review_config, ChangedFile, MAX_POLICY_FILE_BYTES};

fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| WorkerError::input(format!("failed to run git: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = stderr.trim().chars().take(500).collect();
        return Err(WorkerError::input(format!(
            "git {} failed: {detail}",
            args.join(" ")
        )));
    }
    Ok(output.stdout)
}

fn is_commit_sha(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn resolve_commit(repo: &Path, rev: &str) -> Result<String> {
    if rev.is_empty() || rev.starts_with('-') || rev.chars().any(|c| c.is_control()) {
        return Err(WorkerError::input("invalid git revision"));
    }
    let spec = format!("{rev}^{{commit}}");
    let raw = git_bytes(repo, &["rev-parse", "--verify", "--quiet", &spec])?;
    let sha = String::from_utf8(raw)
        .map_err(|_| WorkerError::input("git returned a non-UTF-8 commit id"))?
        .trim()
        .to_string();
    if !is_commit_sha(&sha) {
        return Err(WorkerError::input("git returned an invalid commit id"));
    }
    Ok(sha)
}

fn validate_git_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(|c| c.is_control())
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(WorkerError::input("unsafe path in git tree"));
    }
    Ok(())
}

fn safe_archive_path(path: &Path) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            _ => return Err(WorkerError::input("unsafe path in git archive")),
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(WorkerError::input("empty path in git archive"));
    }
    Ok(relative)
}

fn ensure_parent_dirs(root: &Path, relative: &Path) -> Result<()> {
    let mut current = root.to_path_buf();
    let Some(parent) = relative.parent() else {
        return Ok(());
    };
    for component in parent.components() {
        let Component::Normal(part) = component else {
            return Err(WorkerError::input("unsafe path in git archive"));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(WorkerError::input("symlink in git archive parent path"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(WorkerError::input(
                    "non-directory in git archive parent path",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|err| WorkerError::input(format!("cannot create repo dir: {err}")))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o755))
                        .map_err(|err| WorkerError::input(format!("cannot set dir mode: {err}")))?;
                }
            }
            Err(err) => {
                return Err(WorkerError::input(format!(
                    "cannot inspect repo dir: {err}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_symlink_target(link_relative: &Path, target: &Path) -> Result<()> {
    let parent_depth = link_relative
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count() as isize
        })
        .unwrap_or(0);
    let mut depth = parent_depth;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(WorkerError::input("symlink escapes snapshot root"));
                }
            }
            _ => return Err(WorkerError::input("absolute symlink in snapshot")),
        }
    }
    Ok(())
}

fn extract_head_archive(repo: &Path, head_sha: &str, dest: &Path) -> Result<()> {
    let data = git_bytes(repo, &["archive", "--format=tar", head_sha])?;
    fs::create_dir_all(dest)
        .map_err(|err| WorkerError::input(format!("cannot create repo snapshot: {err}")))?;
    let mut archive = tar::Archive::new(Cursor::new(data));
    let entries = archive
        .entries()
        .map_err(|err| WorkerError::input(format!("invalid git archive: {err}")))?;
    for entry in entries {
        let mut entry =
            entry.map_err(|err| WorkerError::input(format!("invalid git archive entry: {err}")))?;
        let raw_path = entry
            .path()
            .map_err(|err| WorkerError::input(format!("invalid git archive path: {err}")))?
            .into_owned();
        let relative = safe_archive_path(&raw_path)?;
        let kind = entry.header().entry_type();
        if kind == EntryType::XGlobalHeader {
            continue;
        }
        if kind == EntryType::Directory {
            ensure_parent_dirs(dest, &relative)?;
            let target = dest.join(&relative);
            match fs::symlink_metadata(&target) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(WorkerError::input("conflicting directory in git archive")),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&target).map_err(|err| {
                        WorkerError::input(format!("cannot create repo dir: {err}"))
                    })?;
                }
                Err(err) => {
                    return Err(WorkerError::input(format!(
                        "cannot inspect repo dir: {err}"
                    )));
                }
            }
        } else if kind == EntryType::Regular || kind == EntryType::Continuous {
            ensure_parent_dirs(dest, &relative)?;
            let target = dest.join(&relative);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|err| {
                    WorkerError::input(format!("cannot create repo file in snapshot: {err}"))
                })?;
            std::io::copy(&mut entry, &mut file)
                .map_err(|err| WorkerError::input(format!("cannot extract repo file: {err}")))?;
            file.flush()
                .map_err(|err| WorkerError::input(format!("cannot flush repo file: {err}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = (entry.header().mode().unwrap_or(0o644) & 0o777) | 0o600;
                fs::set_permissions(&target, fs::Permissions::from_mode(mode)).map_err(|err| {
                    WorkerError::input(format!("cannot set repo file mode: {err}"))
                })?;
            }
        } else if kind == EntryType::Symlink {
            ensure_parent_dirs(dest, &relative)?;
            let target = entry
                .link_name()
                .map_err(|err| WorkerError::input(format!("invalid symlink target: {err}")))?
                .ok_or_else(|| WorkerError::input("symlink without target in git archive"))?
                .into_owned();
            validate_symlink_target(&relative, &target)?;
            let link_path = dest.join(&relative);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &link_path).map_err(|err| {
                WorkerError::input(format!("cannot create snapshot symlink: {err}"))
            })?;
            #[cfg(not(unix))]
            return Err(WorkerError::input(
                "symlinks in snapshots are not supported",
            ));
        } else {
            return Err(WorkerError::input("unsupported entry type in git archive"));
        }
    }
    Ok(())
}

fn copy_base_policy(repo: &Path, base_sha: &str, policy_dir: &Path) -> Result<Vec<String>> {
    let raw = git_bytes(
        repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            base_sha,
            "--",
            "AGENTS.md",
            "docs/code-review-policy.md",
            ".agents",
        ],
    )?;
    let mut files = Vec::new();
    for record in raw
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err(WorkerError::input("invalid git ls-tree output"));
        };
        let header = std::str::from_utf8(&record[..tab])
            .map_err(|_| WorkerError::input("invalid git ls-tree header"))?;
        let path = std::str::from_utf8(&record[tab + 1..])
            .map_err(|_| WorkerError::input("non-UTF-8 policy path is not supported"))?;
        validate_git_path(path)?;
        let allowed = path == "AGENTS.md"
            || path == "docs/code-review-policy.md"
            || path.starts_with(".agents/");
        if !allowed {
            continue;
        }
        let mut fields = header.split_ascii_whitespace();
        let mode = fields.next().unwrap_or("");
        let kind = fields.next().unwrap_or("");
        let oid = fields.next().unwrap_or("");
        if kind != "blob" || !matches!(mode, "100644" | "100755") {
            continue;
        }
        if oid.is_empty() || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(WorkerError::input("invalid object id in git ls-tree"));
        }
        let content = git_bytes(repo, &["cat-file", "blob", oid])?;
        if content.len() > MAX_POLICY_FILE_BYTES {
            continue;
        }
        let path_obj = Path::new(path);
        ensure_parent_dirs(policy_dir, path_obj)?;
        let target = policy_dir.join(path_obj);
        fs::write(&target, &content)
            .map_err(|err| WorkerError::input(format!("cannot write policy file: {err}")))?;
        files.push(path.to_string());
    }
    files.sort();
    Ok(files)
}

fn parse_name_status(raw: &[u8]) -> Result<Vec<ChangedFile>> {
    let tokens: Vec<&[u8]> = raw.split(|byte| *byte == 0).collect();
    let mut entries = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        if token.is_empty() {
            index += 1;
            continue;
        }
        let status = std::str::from_utf8(token)
            .map_err(|_| WorkerError::input("invalid diff status"))?
            .to_string();
        let mut status_chars = status.chars();
        let valid_status = status_chars
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
            && status_chars.all(|ch| ch.is_ascii_digit());
        if !valid_status {
            return Err(WorkerError::input("invalid diff status"));
        }
        let renamed = status.starts_with('R') || status.starts_with('C');
        if renamed {
            if index + 2 >= tokens.len() {
                return Err(WorkerError::input("truncated rename in diff"));
            }
            let old_path = std::str::from_utf8(tokens[index + 1])
                .map_err(|_| WorkerError::input("non-UTF-8 changed path is not supported"))?
                .to_string();
            let new_path = std::str::from_utf8(tokens[index + 2])
                .map_err(|_| WorkerError::input("non-UTF-8 changed path is not supported"))?
                .to_string();
            validate_git_path(&old_path)?;
            validate_git_path(&new_path)?;
            entries.push(ChangedFile {
                status,
                path: new_path,
                old_path: Some(old_path),
            });
            index += 3;
        } else {
            if index + 1 >= tokens.len() {
                return Err(WorkerError::input("truncated entry in diff"));
            }
            let path = std::str::from_utf8(tokens[index + 1])
                .map_err(|_| WorkerError::input("non-UTF-8 changed path is not supported"))?
                .to_string();
            validate_git_path(&path)?;
            entries.push(ChangedFile {
                status,
                path,
                old_path: None,
            });
            index += 2;
        }
    }
    Ok(entries)
}

fn prepare_task_directory(task_dir: &Path) -> Result<()> {
    match fs::symlink_metadata(task_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(WorkerError::input(
                    "task directory must be a directory and not a symlink",
                ));
            }
            let mut entries = fs::read_dir(task_dir)
                .map_err(|err| WorkerError::input(format!("cannot inspect task dir: {err}")))?;
            if entries.next().is_some() {
                return Err(WorkerError::input("task directory is not empty"));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(task_dir)
                .map_err(|err| WorkerError::input(format!("cannot create task dir: {err}")))?;
        }
        Err(err) => {
            return Err(WorkerError::input(format!(
                "cannot inspect task directory: {err}"
            )));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(task_dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// base / head / merge-base から review タスク一式を `task_dir` に作る。
///
/// 生成物: `task.md`、`schema.json`、`policy/`、`repo/`、`diff.patch`、
/// `changed_files.json`、`task.json`。`result.json` はハーネスが書く。
pub fn create_snapshot(
    repo: &Path,
    base: &str,
    head: &str,
    task_dir: &Path,
) -> Result<TaskMetadata> {
    let repo = repo
        .canonicalize()
        .map_err(|err| WorkerError::input(format!("cannot access repository: {err}")))?;
    prepare_task_directory(task_dir)?;
    let task_dir = task_dir
        .canonicalize()
        .map_err(|err| WorkerError::input(format!("cannot resolve task directory: {err}")))?;

    let base_sha = resolve_commit(&repo, base)?;
    let head_sha = resolve_commit(&repo, head)?;
    let raw_merge_base = git_bytes(&repo, &["merge-base", &base_sha, &head_sha])?;
    let merge_base_sha = String::from_utf8(raw_merge_base)
        .map_err(|_| WorkerError::input("git returned a non-UTF-8 merge base"))?
        .trim()
        .to_string();
    if !is_commit_sha(&merge_base_sha) {
        return Err(WorkerError::input("git returned an invalid merge base"));
    }

    let repo_dir = task_dir.join("repo");
    let policy_dir = task_dir.join("policy");
    extract_head_archive(&repo, &head_sha, &repo_dir)?;
    fs::create_dir_all(&policy_dir)
        .map_err(|err| WorkerError::input(format!("cannot create policy dir: {err}")))?;
    let policy_files = copy_base_policy(&repo, &base_sha, &policy_dir)?;

    let config_path = policy_dir.join(".agents/factory.json");
    let config_raw = match fs::read(&config_path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(WorkerError::input(format!(
                "cannot read base policy config: {err}"
            )));
        }
    };
    validate_review_config(config_raw.as_deref())
        .map_err(|err| WorkerError::config(err.to_string()))?;

    let changed_files = parse_name_status(&git_bytes(
        &repo,
        &[
            "diff",
            "--name-status",
            "-z",
            "-M",
            &merge_base_sha,
            &head_sha,
        ],
    )?)?;

    let raw_diff = git_bytes(
        &repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--unified=3",
            &merge_base_sha,
            &head_sha,
        ],
    )?;

    let repo_name = repo
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    let (metadata, task_files) = render_task_contract_files(
        &repo_name,
        &base_sha,
        &head_sha,
        &merge_base_sha,
        &changed_files,
        &policy_files,
        &raw_diff,
        &CiStatus::unknown(),
    )?;
    for file in task_files {
        fs::write(task_dir.join(&file.path), &file.content)
            .map_err(|err| WorkerError::input(format!("cannot write task file: {err}")))?;
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_safe::sha256_hex;
    use std::process::Command;
    use zli_factory_core::MAX_DIFF_BYTES;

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

    fn make_fixture_repo(dest: &Path) -> (String, String) {
        fs::create_dir_all(dest).unwrap();
        git(dest, &["init", "-q"]);
        git(dest, &["config", "user.name", "zli-factory-test"]);
        git(dest, &["config", "user.email", "test@example.invalid"]);
        git(dest, &["config", "commit.gpgsign", "false"]);

        fs::write(dest.join("README.md"), "# fixture\n").unwrap();
        fs::write(dest.join("AGENTS.md"), "Base project instructions.\n").unwrap();
        fs::create_dir_all(dest.join("docs")).unwrap();
        fs::write(
            dest.join("docs/code-review-policy.md"),
            "# Review policy\nBASE POLICY v1\nReview changed files only.\n",
        )
        .unwrap();
        fs::create_dir_all(dest.join(".agents")).unwrap();
        fs::write(
            dest.join(".agents/factory.json"),
            "{\"version\":1,\"agents\":{\"review\":true}}\n",
        )
        .unwrap();
        fs::create_dir_all(dest.join("src")).unwrap();
        fs::write(
            dest.join("src/app.js"),
            "export function isAdmin(user) {\n  return user.role === 'admin';\n}\n",
        )
        .unwrap();
        git(dest, &["add", "-A"]);
        git(dest, &["commit", "-qm", "base"]);
        let base = git(dest, &["rev-parse", "HEAD"]);

        fs::write(
            dest.join("src/app.js"),
            "export function isAdmin(user) {\n  if ((user.isAdmin = true)) {\n    return true;\n  }\n  return false;\n}\n",
        )
        .unwrap();
        fs::write(
            dest.join("docs/code-review-policy.md"),
            "# Review policy\nHEAD POLICY MUST NOT BE USED\n",
        )
        .unwrap();
        fs::write(
            dest.join(".agents/factory.json"),
            "{\"version\":1,\"agents\":{\"review\":false}}\n",
        )
        .unwrap();
        git(dest, &["add", "-A"]);
        git(dest, &["commit", "-qm", "head"]);
        let head = git(dest, &["rev-parse", "HEAD"]);
        (base, head)
    }

    #[test]
    fn snapshot_writes_task_contract_with_base_policy_and_head_repo() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("fixture");
        let (base, head) = make_fixture_repo(&repo);
        let task_dir = temp.path().join("task");
        let metadata = create_snapshot(&repo, &base, &head, &task_dir).unwrap();

        assert_eq!(metadata.base_sha, base);
        assert_eq!(metadata.head_sha, head);
        assert_eq!(metadata.merge_base_sha, base);
        assert_eq!(metadata.policy_sha, base);
        assert!(metadata.changed_paths().contains("src/app.js"));
        assert!(metadata
            .policy_files
            .contains(&"docs/code-review-policy.md".to_string()));

        for file in [
            "task.md",
            "schema.json",
            "diff.patch",
            "changed_files.json",
            "ci_status.json",
            "task.json",
            "repo/src/app.js",
            "policy/docs/code-review-policy.md",
            "policy/.agents/factory.json",
        ] {
            assert!(task_dir.join(file).is_file(), "missing {file}");
        }
        assert!(!task_dir.join("result.json").exists());
        assert!(!task_dir.join("input").exists());

        let base_policy =
            fs::read_to_string(task_dir.join("policy/docs/code-review-policy.md")).unwrap();
        let head_policy =
            fs::read_to_string(task_dir.join("repo/docs/code-review-policy.md")).unwrap();
        assert!(base_policy.contains("BASE POLICY v1"));
        assert!(!base_policy.contains("HEAD POLICY"));
        assert!(head_policy.contains("HEAD POLICY"));
        let base_config = fs::read_to_string(task_dir.join("policy/.agents/factory.json")).unwrap();
        let head_config = fs::read_to_string(task_dir.join("repo/.agents/factory.json")).unwrap();
        assert!(base_config.contains("\"review\":true"));
        assert!(head_config.contains("\"review\":false"));

        let prompt = fs::read_to_string(task_dir.join("task.md")).unwrap();
        assert!(prompt.contains("policy/docs/code-review-policy.md"));
        assert!(prompt.contains("diff.patch"));
        assert!(prompt.contains("result.json"));
        assert!(prompt.contains("不信入力"));
        let on_disk: TaskMetadata =
            serde_json::from_slice(&fs::read(task_dir.join("task.json")).unwrap()).unwrap();
        assert_eq!(on_disk.prompt_sha256, metadata.prompt_sha256);
        assert_eq!(on_disk.schema_sha256, metadata.schema_sha256);
        assert_eq!(
            sha256_hex(&fs::read(task_dir.join("task.md")).unwrap()),
            metadata.prompt_sha256
        );
    }

    #[test]
    fn snapshot_tracks_renames_and_truncates_large_diff() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("fixture");
        let (base, _) = make_fixture_repo(&repo);
        git(&repo, &["reset", "-q", "--hard", &base]);
        git(&repo, &["mv", "src/app.js", "src/admin.js"]);
        fs::write(repo.join("big.txt"), "x".repeat(MAX_DIFF_BYTES + 1024)).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "rename and big"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let task_dir = temp.path().join("task");
        let metadata = create_snapshot(&repo, &base, &head, &task_dir).unwrap();

        assert!(metadata.diff_truncated);
        assert!(metadata.changed_paths().contains("src/admin.js"));
        assert!(metadata.changed_paths().contains("src/app.js"));
        let rename = metadata
            .changed_files
            .iter()
            .find(|entry| entry.status.starts_with('R'))
            .unwrap();
        assert_eq!(rename.old_path.as_deref(), Some("src/app.js"));
        assert_eq!(rename.path, "src/admin.js");
        let diff = fs::read_to_string(task_dir.join("diff.patch")).unwrap();
        assert!(diff.ends_with("[diff truncated by zli-factory]\n"));
    }

    #[test]
    fn snapshot_rejects_invalid_revision_non_empty_destination_and_disabled_policy() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("fixture");
        let (base, head) = make_fixture_repo(&repo);
        let err = create_snapshot(&repo, "--help", &head, &temp.path().join("w1")).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Input);

        let work = temp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("existing"), "x").unwrap();
        let err = create_snapshot(&repo, &base, &head, &work).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Input);

        // base 側の設定を review 無効にしたリポジトリは fail closed
        let repo3 = temp.path().join("fixture-disabled-base");
        fs::create_dir_all(&repo3).unwrap();
        git(&repo3, &["init", "-q"]);
        git(&repo3, &["config", "user.name", "zli-factory-test"]);
        git(&repo3, &["config", "user.email", "test@example.invalid"]);
        git(&repo3, &["config", "commit.gpgsign", "false"]);
        fs::create_dir_all(repo3.join(".agents")).unwrap();
        fs::write(
            repo3.join(".agents/factory.json"),
            "{\"version\":1,\"agents\":{\"review\":false}}\n",
        )
        .unwrap();
        git(&repo3, &["add", "-A"]);
        git(&repo3, &["commit", "-qm", "base"]);
        let base3 = git(&repo3, &["rev-parse", "HEAD"]);
        let err = create_snapshot(&repo3, &base3, &base3, &temp.path().join("w3")).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Config);
    }

    #[test]
    fn snapshot_extracts_safe_symlink_and_rejects_escaping_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("fixture");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "zli-factory-test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::create_dir_all(repo.join("dir")).unwrap();
        fs::write(repo.join("dir/file.txt"), "ok").unwrap();
        std::os::unix::fs::symlink("file.txt", repo.join("dir/link")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "safe link"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let task_dir = temp.path().join("task");
        create_snapshot(&repo, &base, &head, &task_dir).unwrap();
        let link = task_dir.join("repo/dir/link");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&link).unwrap(), "ok");

        let repo2 = temp.path().join("fixture2");
        fs::create_dir_all(&repo2).unwrap();
        git(&repo2, &["init", "-q"]);
        git(&repo2, &["config", "user.name", "zli-factory-test"]);
        git(&repo2, &["config", "user.email", "test@example.invalid"]);
        git(&repo2, &["config", "commit.gpgsign", "false"]);
        std::os::unix::fs::symlink("../../outside", repo2.join("escape")).unwrap();
        git(&repo2, &["add", "-A"]);
        git(&repo2, &["commit", "-qm", "escape link"]);
        let sha = git(&repo2, &["rev-parse", "HEAD"]);
        let err = create_snapshot(&repo2, &sha, &sha, &temp.path().join("task2")).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Input);
    }
}
