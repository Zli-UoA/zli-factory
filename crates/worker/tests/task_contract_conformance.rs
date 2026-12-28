//! ハーネス非依存のタスク契約適合テスト。
//!
//! 模擬ハーネスは特定の LLM / CLI 実装を使わず、タスクディレクトリの契約ファイル
//! （task.md、schema.json、task.json と補助ファイル）だけを読んで result.json を書く。
//! review / build / plan / verify のそれぞれで、既存の公開検証 API が結果を受け入れることを確認する。

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use zli_factory_core::{
    is_allowed_path, is_protected_path, validate_review_result, ChangedFile, FactoryConfig, Verdict,
};
use zli_factory_worker::{
    build_plan_task_package, build_task_package, build_verify_task_package,
    collect_worktree_changes, unpack_task_files, validate_build_result, validate_plan_result,
    validate_verify_result, BuildTaskInput, BuildTaskSpec, CiStatus, ErrorKind, PlanTaskInput,
    PlanTaskSpec, TaskFile, TaskPackageInput,
};

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write_result(task_dir: &Path, value: &Value) {
    fs::write(
        task_dir.join("result.json"),
        serde_json::to_vec_pretty(value).unwrap(),
    )
    .unwrap();
}

fn snapshot_tree(task_dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn collect(dir: &Path, relative: &str, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let child = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            let path = entry.path();
            if path.is_dir() {
                collect(&path, &child, files);
            } else {
                files.insert(child, fs::read(&path).unwrap());
            }
        }
    }

    let mut files = BTreeMap::new();
    collect(task_dir, "", &mut files);
    files
}

struct Contract {
    task_md: String,
    schema: Value,
    metadata: Value,
}

impl Contract {
    fn task_kind(&self) -> &str {
        self.metadata["task_kind"].as_str().unwrap()
    }

    fn repo(&self) -> &str {
        self.metadata["repo"].as_str().unwrap()
    }
}

/// ハーネスが読む共通の契約ファイルだけを読み込む。
fn load_contract(task_dir: &Path) -> Contract {
    let task_md = fs::read_to_string(task_dir.join("task.md")).unwrap();
    assert!(!task_md.trim().is_empty());
    assert!(task_md.contains("schema.json"));
    assert!(task_md.contains("result.json"));
    assert!(task_md.contains("不信入力"));

    let schema = read_json(&task_dir.join("schema.json"));
    assert_eq!(schema["type"], json!("object"));
    assert_eq!(schema["additionalProperties"], json!(false));

    let metadata = read_json(&task_dir.join("task.json"));
    assert_eq!(metadata["schema_version"], json!("1"));
    assert!(metadata["task_kind"]
        .as_str()
        .is_some_and(|kind| !kind.is_empty()));
    assert!(metadata["prompt_sha256"]
        .as_str()
        .is_some_and(|sha| sha.len() == 64));
    assert!(metadata["schema_sha256"]
        .as_str()
        .is_some_and(|sha| sha.len() == 64));

    Contract {
        task_md,
        schema,
        metadata,
    }
}

struct MockHarnessReport {
    task_kind: &'static str,
    result: Value,
    modified_path: Option<String>,
}

/// 模擬ハーネス（review）。task.md / schema.json / task.json と変更一覧だけを読む。
fn run_mock_review_harness(task_dir: &Path) -> MockHarnessReport {
    let contract = load_contract(task_dir);
    assert_eq!(contract.task_kind(), "review");
    assert!(contract.task_md.contains("changed_files.json"));
    assert_eq!(
        contract.schema["required"],
        json!(["verdict", "summary", "findings"])
    );

    let changed_files = read_json(&task_dir.join("changed_files.json"));
    let changed_path = changed_files[0]["path"].as_str().unwrap().to_string();
    let ci_status = read_json(&task_dir.join("ci_status.json"));
    let ci_state = ci_status["state"].as_str().unwrap();
    assert!(fs::metadata(task_dir.join("diff.patch")).unwrap().len() > 0);

    let result = json!({
        "verdict": "changes_required",
        "summary": format!(
            "{} の変更を確認しました（CI: {ci_state}）",
            contract.repo()
        ),
        "findings": [{
            "severity": "P2",
            "path": changed_path,
            "line": 1,
            "summary": "変更内容の確認が必要です",
            "rationale": "changed_files.json に載っている変更パスを対象にしています。"
        }]
    });
    write_result(task_dir, &result);
    MockHarnessReport {
        task_kind: "review",
        result,
        modified_path: None,
    }
}

/// 模擬ハーネス（build）。base_manifest.json のファイルを repo/ で編集して summary を書く。
fn run_mock_build_harness(task_dir: &Path) -> MockHarnessReport {
    let contract = load_contract(task_dir);
    assert_eq!(contract.task_kind(), "build");
    assert!(contract.task_md.contains("base_manifest.json"));
    assert_eq!(contract.schema["required"], json!(["summary"]));

    let manifest = read_json(&task_dir.join("base_manifest.json"));
    let entries = manifest["files"].as_array().unwrap();
    let path = entries
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .find(|path| path.ends_with("app.js"))
        .or_else(|| entries[0]["path"].as_str())
        .unwrap()
        .to_string();
    let target = task_dir.join("repo").join(&path);
    let mut content = fs::read_to_string(&target).unwrap();
    content.push_str("// mock harness change\n");
    fs::write(&target, content).unwrap();

    let result = json!({
        "summary": format!("{} の {path} を更新しました", contract.repo())
    });
    write_result(task_dir, &result);
    MockHarnessReport {
        task_kind: "build",
        result,
        modified_path: Some(path),
    }
}

/// 模擬ハーネス（plan）。repo/ のファイルから変更予定パスを組み立てて書く。
fn run_mock_plan_harness(task_dir: &Path) -> MockHarnessReport {
    let contract = load_contract(task_dir);
    assert_eq!(contract.task_kind(), "plan");
    assert!(contract.task_md.contains("paths"));
    assert_eq!(contract.schema["required"], json!(["summary", "paths"]));

    let mut paths: Vec<String> = snapshot_tree(&task_dir.join("repo")).into_keys().collect();
    assert!(!paths.is_empty());
    paths.push("docs/plan.md".to_string());

    let result = json!({
        "summary": format!("{} の変更計画です", contract.repo()),
        "paths": paths
    });
    write_result(task_dir, &result);
    MockHarnessReport {
        task_kind: "plan",
        result,
        modified_path: None,
    }
}

/// 模擬ハーネス（verify）。契約ファイルとスナップショットだけを読み、result.json を書く。
fn run_mock_verify_harness(task_dir: &Path) -> MockHarnessReport {
    let contract = load_contract(task_dir);
    assert_eq!(contract.task_kind(), "verify");
    assert!(contract.task_md.contains("checked_tests"));
    assert!(contract.task_md.contains("commands"));
    assert!(contract.task_md.contains("regression_test_check"));
    assert!(contract.task_md.contains("実装なし"));
    assert!(contract.task_md.contains("回帰テスト"));
    assert_eq!(
        contract.schema["required"],
        json!([
            "verdict",
            "summary",
            "checked_tests",
            "commands",
            "regression_test_check",
            "regression_test_detail"
        ])
    );
    assert!(fs::metadata(task_dir.join("diff.patch")).unwrap().len() > 0);
    read_json(&task_dir.join("changed_files.json"));
    read_json(&task_dir.join("ci_status.json"));

    let result = json!({
        "verdict": "pass",
        "summary": format!("{} の変更を独立検証しました", contract.repo()),
        "checked_tests": ["src/app.js"],
        "commands": ["cargo test --workspace"],
        "regression_test_check": "not_applicable",
        "regression_test_detail": "回帰テストの対象外であることを確認しました"
    });
    write_result(task_dir, &result);
    MockHarnessReport {
        task_kind: "verify",
        result,
        modified_path: None,
    }
}

fn review_input() -> TaskPackageInput {
    TaskPackageInput {
        repo: "fixture".to_string(),
        base_sha: "a".repeat(40),
        head_sha: "b".repeat(40),
        merge_base_sha: "a".repeat(40),
        changed_files: vec![ChangedFile {
            status: "M".to_string(),
            path: "src/app.js".to_string(),
            old_path: None,
        }],
        policy_files: vec![
            TaskFile {
                path: ".agents/factory.json".to_string(),
                content: br#"{"version":1,"agents":{"review":true}}"#.to_vec(),
            },
            TaskFile {
                path: "AGENTS.md".to_string(),
                content: b"base policy\n".to_vec(),
            },
        ],
        repo_files: vec![TaskFile {
            path: "src/app.js".to_string(),
            content: b"export const ok = true;\n".to_vec(),
        }],
        raw_diff: b"diff --git a/src/app.js b/src/app.js\n".to_vec(),
        ci_status: CiStatus::unknown(),
    }
}

fn build_input() -> BuildTaskInput {
    BuildTaskInput {
        spec: BuildTaskSpec {
            repo: "fixture".to_string(),
            base_sha: "a".repeat(40),
            base_branch: "main".to_string(),
            title: "Fix the flag".to_string(),
            body: "Change the flag for the fixture.".to_string(),
            issue_number: Some(7),
            task_type: "code".to_string(),
        },
        policy_files: vec![
            TaskFile {
                path: ".agents/factory.json".to_string(),
                content: br#"{
                    "version": 1,
                    "agents": {"review": true, "build": true},
                    "auto_merge": {
                        "enabled": true,
                        "allow_paths": ["src/**"],
                        "allowed_task_types": ["code"]
                    }
                }"#
                .to_vec(),
            },
            TaskFile {
                path: "AGENTS.md".to_string(),
                content: b"base policy\n".to_vec(),
            },
        ],
        repo_files: vec![
            TaskFile {
                path: "src/app.js".to_string(),
                content: b"export const ok = false;\n".to_vec(),
            },
            TaskFile {
                path: "README.md".to_string(),
                content: b"# fixture\n".to_vec(),
            },
        ],
    }
}

fn plan_input() -> PlanTaskInput {
    PlanTaskInput {
        spec: PlanTaskSpec {
            repo: "fixture".to_string(),
            base_sha: "a".repeat(40),
            base_branch: "main".to_string(),
            title: "Add a plan".to_string(),
            body: "Describe the change plan.".to_string(),
            issue_number: 7,
            task_type: "docs".to_string(),
            request_kind: "implement".to_string(),
        },
        policy_files: vec![
            TaskFile {
                path: ".agents/factory.json".to_string(),
                content: br#"{"version":1,"agents":{"plan":true,"build":true}}"#.to_vec(),
            },
            TaskFile {
                path: "AGENTS.md".to_string(),
                content: b"base policy\n".to_vec(),
            },
        ],
        repo_files: vec![TaskFile {
            path: "src/app.js".to_string(),
            content: b"export const ok = false;\n".to_vec(),
        }],
    }
}

fn unpack_review_task(root: &Path) -> PathBuf {
    let (_, files) = build_task_package(review_input()).unwrap();
    let task_dir = root.join("review-task");
    unpack_task_files(&files, &task_dir).unwrap();
    task_dir
}

fn unpack_build_task(root: &Path) -> PathBuf {
    let (_, files) = build_task_package(build_input()).unwrap();
    let task_dir = root.join("build-task");
    unpack_task_files(&files, &task_dir).unwrap();
    task_dir
}

fn unpack_plan_task(root: &Path) -> PathBuf {
    let (_, files) = build_plan_task_package(plan_input()).unwrap();
    let task_dir = root.join("plan-task");
    unpack_task_files(&files, &task_dir).unwrap();
    task_dir
}

fn unpack_verify_task(root: &Path) -> PathBuf {
    let mut input = review_input();
    input.policy_files[0].content =
        br#"{"version":1,"agents":{"review":true},"checks":{"verify":{"required":true}}}"#.to_vec();
    let (_, files) = build_verify_task_package(input).unwrap();
    let task_dir = root.join("verify-task");
    unpack_task_files(&files, &task_dir).unwrap();
    task_dir
}

fn assert_only_result_added(
    task_dir: &Path,
    before: &BTreeMap<String, Vec<u8>>,
    modified_path: Option<&str>,
) {
    let after = snapshot_tree(task_dir);
    assert_eq!(after.len(), before.len() + 1);
    assert!(after.contains_key("result.json"));
    for (path, content) in before {
        let now = after
            .get(path)
            .unwrap_or_else(|| panic!("{path} disappeared"));
        if Some(path.as_str()) == modified_path {
            assert_ne!(
                now, content,
                "{path} should be modified by the mock harness"
            );
        } else {
            assert_eq!(now, content, "{path} must not be modified by the harness");
        }
    }
}

#[test]
fn mock_harness_completes_review_contract_and_validator_accepts() {
    let temp = tempfile::tempdir().unwrap();
    let task_dir = unpack_review_task(temp.path());
    assert!(!task_dir.join("result.json").exists());
    let before = snapshot_tree(&task_dir);

    let report = run_mock_review_harness(&task_dir);
    assert_eq!(report.task_kind, "review");
    assert_eq!(report.result["verdict"], "changes_required");
    assert_only_result_added(&task_dir, &before, report.modified_path.as_deref());

    let changed: Vec<ChangedFile> =
        serde_json::from_slice(before.get("changed_files.json").unwrap()).unwrap();
    let changed_paths: BTreeSet<String> = changed.into_iter().map(|file| file.path).collect();
    let result_bytes = fs::read(task_dir.join("result.json")).unwrap();
    let outcome = validate_review_result(&result_bytes, &changed_paths, &[]);
    assert!(outcome.ok, "{:?}", outcome.errors);
    let result = outcome.result.unwrap();
    assert_eq!(result.verdict, Verdict::ChangesRequired);
    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.findings[0].path, "src/app.js");
    assert_eq!(result.summary, report.result["summary"].as_str().unwrap());
}

#[test]
fn mock_harness_completes_build_contract_and_validator_and_gate_accept() {
    let temp = tempfile::tempdir().unwrap();
    let task_dir = unpack_build_task(temp.path());
    assert!(!task_dir.join("result.json").exists());
    let before = snapshot_tree(&task_dir);

    let report = run_mock_build_harness(&task_dir);
    assert_eq!(report.task_kind, "build");
    let modified_path = report.modified_path.as_deref().unwrap();
    assert_eq!(modified_path, "src/app.js");
    let snapshot_path = format!("repo/{modified_path}");
    assert_only_result_added(&task_dir, &before, Some(snapshot_path.as_str()));

    let result_bytes = fs::read(task_dir.join("result.json")).unwrap();
    let result = validate_build_result(&result_bytes).unwrap();
    assert_eq!(result.summary, report.result["summary"].as_str().unwrap());

    let changes = collect_worktree_changes(&task_dir).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, modified_path);
    assert_eq!(changes[0].status, "M");
    assert!(
        String::from_utf8_lossy(changes[0].content.as_deref().unwrap())
            .ends_with("// mock harness change\n")
    );

    // 変更パスは base ポリシーの保護パス・許可パスに収まる
    let config = FactoryConfig::from_slice(
        before
            .get("policy/.agents/factory.json")
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    for change in &changes {
        assert!(!is_protected_path(&change.path, &config.protected_paths));
        assert!(is_allowed_path(
            &change.path,
            &config.auto_merge.allow_paths
        ));
    }
}

#[test]
fn mock_harness_completes_plan_contract_and_validator_accepts() {
    let temp = tempfile::tempdir().unwrap();
    let task_dir = unpack_plan_task(temp.path());
    assert!(!task_dir.join("result.json").exists());
    let before = snapshot_tree(&task_dir);

    let report = run_mock_plan_harness(&task_dir);
    assert_eq!(report.task_kind, "plan");
    assert_only_result_added(&task_dir, &before, report.modified_path.as_deref());

    let result_bytes = fs::read(task_dir.join("result.json")).unwrap();
    let result = validate_plan_result(&result_bytes).unwrap();
    assert_eq!(result.summary, report.result["summary"].as_str().unwrap());
    assert_eq!(result.paths, vec!["src/app.js", "docs/plan.md"]);
    assert!(result.acceptance_criteria.is_empty());
    assert!(result.test_plan.is_empty());
    assert!(result.risks.is_empty());
    assert!(result.task_breakdown.is_empty());
    assert!(result.open_questions.is_empty());
    assert!(!result.paths.iter().any(|path| is_protected_path(path, &[])));
}

#[test]
fn mock_harness_completes_verify_contract_and_validator_accepts() {
    let temp = tempfile::tempdir().unwrap();
    let task_dir = unpack_verify_task(temp.path());
    assert!(!task_dir.join("result.json").exists());
    let before = snapshot_tree(&task_dir);

    let report = run_mock_verify_harness(&task_dir);
    assert_eq!(report.task_kind, "verify");
    assert_only_result_added(&task_dir, &before, report.modified_path.as_deref());

    let result_bytes = fs::read(task_dir.join("result.json")).unwrap();
    let result = validate_verify_result(&result_bytes).unwrap();
    assert_eq!(result.verdict, Verdict::Pass);
    assert_eq!(result.commands, vec!["cargo test --workspace"]);
    assert_eq!(result.summary, report.result["summary"].as_str().unwrap());
}

#[test]
fn rejects_invalid_json_secret_schema_violations_and_unsafe_paths() {
    let changed_paths = BTreeSet::from(["src/app.js".to_string()]);
    let token = format!("ghp_{}", "A".repeat(36));

    // review: 不正 JSON、スキーマ違反、変更外パス、Secret
    assert!(!validate_review_result(b"{", &changed_paths, &[]).ok);
    let missing_findings = json!({"verdict": "pass", "summary": "ok"});
    assert!(
        !validate_review_result(missing_findings.to_string().as_bytes(), &changed_paths, &[]).ok
    );
    let extra_key = json!({"verdict": "pass", "summary": "ok", "findings": [], "extra": true});
    assert!(!validate_review_result(extra_key.to_string().as_bytes(), &changed_paths, &[]).ok);
    let pass_with_blocking = json!({
        "verdict": "pass",
        "summary": "ok",
        "findings": [{
            "severity": "P2",
            "path": "src/app.js",
            "line": 1,
            "summary": "x",
            "rationale": "y"
        }]
    });
    assert!(
        !validate_review_result(
            pass_with_blocking.to_string().as_bytes(),
            &changed_paths,
            &[]
        )
        .ok
    );
    let outside_changed = json!({
        "verdict": "changes_required",
        "summary": "x",
        "findings": [{
            "severity": "P2",
            "path": "src/other.js",
            "line": 1,
            "summary": "x",
            "rationale": "y"
        }]
    });
    assert!(
        !validate_review_result(outside_changed.to_string().as_bytes(), &changed_paths, &[]).ok
    );
    let traversal = json!({
        "verdict": "changes_required",
        "summary": "x",
        "findings": [{
            "severity": "P2",
            "path": "../src/app.js",
            "line": 1,
            "summary": "x",
            "rationale": "y"
        }]
    });
    assert!(!validate_review_result(traversal.to_string().as_bytes(), &changed_paths, &[]).ok);
    let secret_review = json!({
        "verdict": "needs_human",
        "summary": format!("found {token}"),
        "findings": []
    });
    let outcome = validate_review_result(secret_review.to_string().as_bytes(), &changed_paths, &[]);
    assert!(!outcome.ok);
    assert!(outcome.errors.join(" ").contains("secret detected"));
    assert!(!outcome.errors.join(" ").contains(&token));

    // build: 不正 JSON、スキーマ違反、Secret
    for raw in [
        b"{".to_vec(),
        b"[]".to_vec(),
        br#"{"summary":"ok","extra":1}"#.to_vec(),
        br#"{}"#.to_vec(),
        br#"{"summary":"   "}"#.to_vec(),
    ] {
        assert_eq!(
            validate_build_result(&raw).unwrap_err().kind(),
            ErrorKind::Input
        );
    }
    let secret_build = json!({"summary": format!("token {token}")}).to_string();
    let err = validate_build_result(secret_build.as_bytes()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Input);
    assert!(err.to_string().contains("secret detected"));
    assert!(!err.to_string().contains(&token));

    // plan: 不正 JSON、スキーマ違反、許可されないパス、Secret
    for raw in [
        "{",
        r#"{"summary":"x"}"#,
        r#"{"summary":"x","paths":"src/app.js"}"#,
        r#"{"summary":"x","paths":["src/app.js"],"extra":true}"#,
        r#"{"summary":"x","paths":["../escape"]}"#,
        r#"{"summary":"x","paths":["/abs/path"]}"#,
        r#"{"summary":"x","paths":["src\\app.js"]}"#,
        r#"{"summary":"x","paths":["src/app.js","src/app.js"]}"#,
    ] {
        assert_eq!(
            validate_plan_result(raw.as_bytes()).unwrap_err().kind(),
            ErrorKind::Input,
            "should reject {raw}"
        );
    }
    let secret_plan = json!({
        "summary": format!("leaked {token}"),
        "paths": ["src/app.js"]
    })
    .to_string();
    let err = validate_plan_result(secret_plan.as_bytes()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Input);
    assert!(err.to_string().contains("secret detected"));
    assert!(!err.to_string().contains(&token));

    // verify: 不正 JSON、未知フィールド、不正 verdict、Secret
    let valid_verify = json!({
        "verdict": "pass",
        "summary": "ok",
        "checked_tests": ["src/app.js"],
        "commands": ["cargo test"],
        "regression_test_check": "not_applicable",
        "regression_test_detail": "なし"
    });
    assert!(validate_verify_result(valid_verify.to_string().as_bytes()).is_ok());
    for raw in [
        "{".to_string(),
        r#"{"verdict":"pass","summary":"ok"}"#.to_string(),
        {
            let mut value = valid_verify.clone();
            value["extra"] = json!(true);
            value.to_string()
        },
        {
            let mut value = valid_verify.clone();
            value["verdict"] = json!("approve");
            value.to_string()
        },
        {
            let mut value = valid_verify.clone();
            value["checked_tests"] = json!(["../escape"]);
            value.to_string()
        },
    ] {
        assert_eq!(
            validate_verify_result(raw.as_bytes()).unwrap_err().kind(),
            ErrorKind::Input,
            "should reject {raw}"
        );
    }
    let secret_verify = {
        let mut value = valid_verify;
        value["summary"] = json!(format!("leaked {token}"));
        value.to_string()
    };
    let err = validate_verify_result(secret_verify.as_bytes()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Input);
    assert!(err.to_string().contains("secret detected"));
    assert!(!err.to_string().contains(&token));

    // 既存のゲート API: 保護パスと許可外パスを拒否する
    assert!(is_protected_path(".agents/factory.json", &[]));
    assert!(is_protected_path("AGENTS.md", &[]));
    assert!(is_protected_path(".github/workflows/ci.yml", &[]));
    let allow = vec!["src/**".to_string()];
    assert!(is_allowed_path("src/app.js", &allow));
    assert!(!is_allowed_path("docs/guide.md", &allow));

    // plan の結果に保護パスが含まれても、ゲートで保護パスとして検出できる
    let planned =
        validate_plan_result(br#"{"summary":"x","paths":[".agents/factory.json"]}"#).unwrap();
    assert!(planned
        .paths
        .iter()
        .any(|path| is_protected_path(path, &[])));

    // build の worktree で禁止パスや symlink が混入した場合も既存 API で拒否できる
    let temp = tempfile::tempdir().unwrap();
    let task_dir = unpack_build_task(temp.path());
    fs::write(task_dir.join("repo/AGENTS.md"), b"tampered\n").unwrap();
    fs::create_dir_all(task_dir.join("repo/docs")).unwrap();
    fs::write(task_dir.join("repo/docs/guide.md"), b"outside\n").unwrap();
    let changes = collect_worktree_changes(&task_dir).unwrap();
    let paths: Vec<&str> = changes.iter().map(|change| change.path.as_str()).collect();
    assert_eq!(paths, vec!["AGENTS.md", "docs/guide.md"]);
    assert!(is_protected_path(&changes[0].path, &[]));
    assert!(!is_allowed_path(&changes[1].path, &allow));

    let temp = tempfile::tempdir().unwrap();
    let task_dir = unpack_build_task(temp.path());
    std::os::unix::fs::symlink("/etc/passwd", task_dir.join("repo/link")).unwrap();
    assert_eq!(
        collect_worktree_changes(&task_dir).unwrap_err().kind(),
        ErrorKind::Input
    );
}
