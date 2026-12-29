use serde_json::Value;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use zli_factory_control_plane::forge::BuildBase;
use zli_factory_control_plane::{
    ControlPlane, ControlPlaneConfig, FakeForge, ForgeReview, HttpOptions, WorkerLimits,
};
use zli_factory_core::ChangedFile;
use zli_factory_worker::{BuildSubmitResponse, CiStatus, SubmitResponse, TaskFile, WorkerStatus};

const TOKEN: &str = "integration-token-123";
const REPO: &str = "Zli-UoA/zoo2";

fn review(pr: u64) -> ForgeReview {
    ForgeReview {
        repo: REPO.to_string(),
        pull_request: pr,
        base_sha: "a".repeat(40),
        head_sha: "b".repeat(40),
        merge_base_sha: "a".repeat(40),
        changed_files: vec![ChangedFile {
            status: "M".to_string(),
            path: "src/app.js".to_string(),
            old_path: None,
        }],
        raw_diff: b"diff --git a/src/app.js b/src/app.js\n".to_vec(),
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
        ci_status: CiStatus::default(),
    }
}

struct TestServer {
    runtime: tokio::runtime::Runtime,
    addr: SocketAddr,
    forge: Arc<FakeForge>,
}

fn start_server(prs: &[u64]) -> TestServer {
    let forge = Arc::new(FakeForge::new());
    for pr in prs {
        forge.put_review(review(*pr));
    }
    let plane = Arc::new(ControlPlane::new(
        forge.clone(),
        ControlPlaneConfig::default(),
    ));
    plane
        .register_worker("alice", TOKEN, Default::default())
        .unwrap();
    for pr in prs {
        plane.enqueue_review(REPO, *pr).unwrap();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener =
        runtime.block_on(async { tokio::net::TcpListener::from_std(std_listener).unwrap() });
    runtime.spawn(async move {
        let _ = zli_factory_control_plane::serve(listener, plane).await;
    });
    wait_for_server(addr);
    TestServer {
        runtime,
        addr,
        forge,
    }
}

fn start_plane_server(plane: Arc<ControlPlane>, forge: Arc<FakeForge>) -> TestServer {
    start_plane_server_with_options(plane, forge, HttpOptions::default())
}

fn start_plane_server_with_options(
    plane: Arc<ControlPlane>,
    forge: Arc<FakeForge>,
    options: HttpOptions,
) -> TestServer {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener =
        runtime.block_on(async { tokio::net::TcpListener::from_std(std_listener).unwrap() });
    runtime.spawn(async move {
        let _ = zli_factory_control_plane::serve_with_options(listener, plane, options).await;
    });
    wait_for_server(addr);
    TestServer {
        runtime,
        addr,
        forge,
    }
}

fn wait_for_server(addr: SocketAddr) {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(response) = client
            .get(format!("http://{addr}/api/status"))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .send()
        {
            if response.status().is_success() {
                return;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("control plane test server did not start");
}

fn run_cli(config_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zli-factory"))
        .args(args)
        .env("ZLI_FACTORY_CONFIG_DIR", config_dir)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap()
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid stdout JSON: {err}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_success(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "CLI failed: status={:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    stdout_json(output)
}

#[test]
fn cli_task_flow_through_control_plane_http_api() {
    let server = start_server(&[42]);
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let task_dir = temp.path().join("task");
    let server_url = format!("http://{}", server.addr);

    let login = run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    );
    assert!(!String::from_utf8_lossy(&login.stdout).contains(TOKEN));
    assert!(!String::from_utf8_lossy(&login.stderr).contains(TOKEN));
    let status: WorkerStatus = serde_json::from_value(assert_success(&login)).unwrap();
    assert_eq!(status.name, "alice");
    assert_eq!(status.queued_tasks, 1);
    let config_file = config_dir.join("config.json");
    assert!(config_file.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            config_file.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let next = run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    );
    let next = assert_success(&next);
    let task = &next["task"];
    let task_id = task["task_id"].as_str().unwrap().to_string();
    assert_eq!(task["repo"], REPO);
    assert_eq!(task["pull_request"], 42);
    assert_eq!(task["head_sha"], "b".repeat(40));
    assert!(task_dir.join("task.md").is_file());
    assert!(task_dir.join("schema.json").is_file());
    assert!(task_dir.join("policy/AGENTS.md").is_file());
    assert!(task_dir.join("repo/src/app.js").is_file());
    assert!(!task_dir.join("result.json").exists());
    let lease_path = task_dir.join(".zli-factory-lease.json");
    assert!(lease_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            lease_path.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(std::fs::read_to_string(&lease_path)
        .unwrap()
        .contains(&task_id));

    let result_json = serde_json::json!({
        "verdict": "changes_required",
        "summary": "修正が必要です",
        "findings": [{
            "severity": "P2",
            "path": "src/app.js",
            "line": 1,
            "summary": "値の変更を確認してください",
            "rationale": "定数が true に変わっています。"
        }]
    });
    std::fs::write(task_dir.join("result.json"), result_json.to_string()).unwrap();
    let submit_args = [
        "task",
        "submit",
        "--task-dir",
        task_dir.to_str().unwrap(),
        "--harness",
        "opencode",
        "--harness-version",
        "2.2.7",
        "--model",
        "deepseek-v4.1-flash",
        "--json",
    ];
    let submitted = run_cli(&config_dir, &submit_args);
    let response: SubmitResponse = serde_json::from_value(assert_success(&submitted)).unwrap();
    assert_eq!(response.task_id, task_id);
    assert_eq!(response.verdict, "changes_required");
    assert_eq!(response.posted.check_name, "zli-factory/review");
    assert!(response.posted.check_title.starts_with("[shadow]"));
    assert_eq!(response.posted.check_conclusion, "neutral");
    assert!(response.posted.comment_posted);
    assert!(response.posted.comment_id.is_some());
    assert_eq!(server.forge.posts().len(), 1);
    assert_eq!(
        server.forge.posts()[0].publication.check_conclusion,
        "neutral"
    );

    // 再送しても提出は冪等で、二重投稿しない
    let repeated = run_cli(&config_dir, &submit_args);
    let repeated: SubmitResponse = serde_json::from_value(assert_success(&repeated)).unwrap();
    assert_eq!(repeated.posted.check_run_id, response.posted.check_run_id);
    assert_eq!(server.forge.posts().len(), 1);

    let after = run_cli(&config_dir, &["status", "--json"]);
    let after: WorkerStatus = serde_json::from_value(assert_success(&after)).unwrap();
    assert_eq!(after.active_tasks, 0);
    assert_eq!(after.daily_tasks, 1);

    let no_task = run_cli(&config_dir, &["task", "next", "--json"]);
    let no_task = assert_success(&no_task);
    assert!(no_task["task"].is_null());

    let paused = run_cli(&config_dir, &["pause", "--json"]);
    let paused: WorkerStatus = serde_json::from_value(assert_success(&paused)).unwrap();
    assert!(paused.paused);
    let resumed = run_cli(&config_dir, &["resume", "--json"]);
    let resumed: WorkerStatus = serde_json::from_value(assert_success(&resumed)).unwrap();
    assert!(!resumed.paused);

    server.runtime.shutdown_background();
}

#[test]
fn cli_task_next_filters_by_kind() {
    let forge = Arc::new(FakeForge::new());
    forge.put_review(review(42));
    forge.put_build_base(BuildBase {
        repo: REPO.to_string(),
        base_branch: "main".to_string(),
        base_sha: "a".repeat(40),
        policy_files: vec![TaskFile {
            path: ".agents/factory.json".to_string(),
            content: br#"{
                "version": 1,
                "agents": {"review": true, "build": true},
                "auto_merge": {
                    "enabled": true,
                    "allow_paths": ["crates/**"],
                    "allowed_task_types": ["code"],
                    "required_checks": ["ci"]
                },
                "limits": {"max_changed_files": 2}
            }"#
            .to_vec(),
        }],
        repo_files: vec![TaskFile {
            path: "crates/app/src/lib.rs".to_string(),
            content: b"pub fn value() -> i32 { 1 }\n".to_vec(),
        }],
    });
    let plane = Arc::new(ControlPlane::new(
        forge.clone(),
        ControlPlaneConfig::default(),
    ));
    plane
        .register_worker(
            "alice",
            TOKEN,
            WorkerLimits {
                max_concurrent: 2,
                max_tasks_per_day: 5,
            },
        )
        .unwrap();
    let build_task_id = plane
        .enqueue_build(
            REPO,
            "main",
            "Implement value 2",
            "Change value to 2",
            Some(9),
            Some("code"),
        )
        .unwrap();
    let review_task_id = plane.enqueue_review(REPO, 42).unwrap();
    let server = start_plane_server(plane, forge);
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let review_dir = temp.path().join("review-task");
    let build_dir = temp.path().join("build-task");
    let server_url = format!("http://{}", server.addr);

    assert_success(&run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    ));

    let invalid = run_cli(&config_dir, &["task", "next", "--kind", "fix", "--json"]);
    assert!(!invalid.status.success());

    let review_next = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--kind",
            "review",
            "--task-dir",
            review_dir.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(review_next["task"]["task_id"], review_task_id);
    assert_eq!(review_next["task"]["task_kind"], "review");

    let build_next = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--kind",
            "build",
            "--task-dir",
            build_dir.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(build_next["task"]["task_id"], build_task_id);
    assert_eq!(build_next["task"]["task_kind"], "build");

    server.runtime.shutdown_background();
}

#[test]
fn cli_rejects_bad_login_secret_result_wrong_fence_and_wait_timeout() {
    let server = start_server(&[43]);
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let task_dir = temp.path().join("task");
    let server_url = format!("http://{}", server.addr);

    let wrong_login = run_cli(
        &config_dir,
        &[
            "login",
            "--server",
            &server_url,
            "--token",
            "wrong-token-123",
            "--json",
        ],
    );
    assert_eq!(wrong_login.status.code(), Some(3));
    assert!(!config_dir.join("config.json").exists());

    let login = run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    );
    assert_success(&login);

    let next = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    ));
    let task_id = next["task"]["task_id"].as_str().unwrap().to_string();

    // Secret を含む結果は制御盤で拒否され、保存・投稿されない
    let secret_token = format!("ghp_{}", "A".repeat(36));
    std::fs::write(
        task_dir.join("result.json"),
        serde_json::json!({
            "verdict": "needs_human",
            "summary": format!("found {secret_token}"),
            "findings": []
        })
        .to_string(),
    )
    .unwrap();
    let rejected = run_cli(
        &config_dir,
        &[
            "task",
            "submit",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(rejected.status.code(), Some(6));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(!combined.contains(&secret_token));
    assert!(combined.contains("secret detected"));
    assert!(server.forge.posts().is_empty());

    // 古い fencing token は拒否される
    let lease_path = task_dir.join(".zli-factory-lease.json");
    let mut lease: Value = serde_json::from_slice(&std::fs::read(&lease_path).unwrap()).unwrap();
    assert_eq!(lease["task_id"], task_id);
    let old_token = lease["fencing_token"].as_u64().unwrap();
    lease["fencing_token"] = serde_json::json!(old_token + 1);
    std::fs::write(&lease_path, serde_json::to_vec(&lease).unwrap()).unwrap();
    std::fs::write(
        task_dir.join("result.json"),
        r#"{"verdict":"pass","summary":"ok","findings":[]}"#,
    )
    .unwrap();
    let conflict = run_cli(
        &config_dir,
        &[
            "task",
            "submit",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(conflict.status.code(), Some(5));
    assert!(server.forge.posts().is_empty());

    // タスク待機はタイムアウトでタスクなしの成功になる
    let wait_started = Instant::now();
    let wait = run_cli(
        &config_dir,
        &[
            "task",
            "wait",
            "--timeout-seconds",
            "1",
            "--interval-ms",
            "50",
            "--json",
        ],
    );
    let wait = assert_success(&wait);
    assert!(wait["task"].is_null());
    assert!(wait_started.elapsed() >= Duration::from_millis(900));

    server.runtime.shutdown_background();
}

#[test]
fn cli_build_task_flow_creates_pr() {
    let forge = Arc::new(FakeForge::new());
    forge.put_build_base(BuildBase {
        repo: REPO.to_string(),
        base_branch: "main".to_string(),
        base_sha: "a".repeat(40),
        policy_files: vec![TaskFile {
            path: ".agents/factory.json".to_string(),
            content: br#"{
                "version": 1,
                "agents": {"review": true, "build": true},
                "auto_merge": {
                    "enabled": true,
                    "allow_paths": ["crates/**"],
                    "allowed_task_types": ["code"],
                    "required_checks": ["ci"]
                },
                "limits": {"max_changed_files": 2}
            }"#
            .to_vec(),
        }],
        repo_files: vec![TaskFile {
            path: "crates/app/src/lib.rs".to_string(),
            content: b"pub fn value() -> i32 { 1 }\n".to_vec(),
        }],
    });
    let plane = Arc::new(ControlPlane::new(
        forge.clone(),
        ControlPlaneConfig::default(),
    ));
    plane
        .register_worker("alice", TOKEN, Default::default())
        .unwrap();
    let expected_task_id = plane
        .enqueue_build(
            REPO,
            "main",
            "Implement value 2",
            "Change value to 2",
            Some(9),
            Some("code"),
        )
        .unwrap();
    let server = start_plane_server(plane, forge);
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let task_dir = temp.path().join("task");
    let server_url = format!("http://{}", server.addr);

    assert_success(&run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    ));
    let next = run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    );
    let next = assert_success(&next);
    let task = &next["task"];
    assert_eq!(task["task_id"], expected_task_id);
    assert_eq!(task["task_kind"], "build");
    assert_eq!(task["repo"], REPO);
    assert!(task_dir.join("task.md").is_file());
    assert!(task_dir.join("schema.json").is_file());
    assert!(task_dir.join("base_manifest.json").is_file());
    assert!(task_dir.join("policy/.agents/factory.json").is_file());
    assert!(task_dir.join("repo/crates/app/src/lib.rs").is_file());

    std::fs::write(
        task_dir.join("repo/crates/app/src/lib.rs"),
        "pub fn value() -> i32 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        task_dir.join("result.json"),
        r#"{"summary":"value を 2 に変更しました"}"#,
    )
    .unwrap();
    let submitted = run_cli(
        &config_dir,
        &[
            "task",
            "submit",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--harness",
            "opencode",
            "--harness-version",
            "2.5.1",
            "--model",
            "deepseek-v4.1-flash",
            "--json",
        ],
    );
    let response: BuildSubmitResponse = serde_json::from_value(assert_success(&submitted)).unwrap();
    assert_eq!(response.task_id, expected_task_id);
    assert_eq!(response.status, "pr_created");
    assert_eq!(response.pull_request, Some(100));
    assert_eq!(response.branch, format!("zli-factory/{expected_task_id}"));
    assert!(response.head_sha.is_some());
    assert!(response.review_task_id.is_some());
    assert!(response.reasons.is_empty());

    let created = server.forge.created_pull_requests();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].request.title, "Implement value 2");
    assert_eq!(created[0].request.changes.len(), 1);
    assert_eq!(created[0].request.changes[0].path, "crates/app/src/lib.rs");
    assert_eq!(created[0].request.changes[0].status, "M");
    assert_eq!(
        created[0].request.changes[0].content.as_deref(),
        Some(b"pub fn value() -> i32 { 2 }\n".as_slice())
    );

    // build を担当した worker には、同じ PR の review タスクは割り当てられない
    let no_task = assert_success(&run_cli(&config_dir, &["task", "next", "--json"]));
    assert!(no_task["task"].is_null());

    server.runtime.shutdown_background();
}

fn build_base() -> BuildBase {
    BuildBase {
        repo: REPO.to_string(),
        base_branch: "main".to_string(),
        base_sha: "a".repeat(40),
        policy_files: vec![TaskFile {
            path: ".agents/factory.json".to_string(),
            content: br#"{
                "version": 1,
                "agents": {"review": true, "build": true},
                "auto_merge": {
                    "enabled": true,
                    "allow_paths": ["crates/**"],
                    "allowed_task_types": ["code"],
                    "required_checks": ["ci"]
                },
                "limits": {"max_changed_files": 2}
            }"#
            .to_vec(),
        }],
        repo_files: vec![TaskFile {
            path: "crates/app/src/lib.rs".to_string(),
            content: b"pub fn value() -> i32 { 1 }\n".to_vec(),
        }],
    }
}

#[test]
fn cli_release_and_fail_unblock_worker_after_validation_error() {
    let forge = Arc::new(FakeForge::new());
    forge.put_build_base(build_base());
    let plane = Arc::new(ControlPlane::new(
        forge.clone(),
        ControlPlaneConfig::default(),
    ));
    plane
        .register_worker("alice", TOKEN, Default::default())
        .unwrap();
    let task_a = plane
        .enqueue_build(REPO, "main", "Task A", "Body A", Some(1), Some("code"))
        .unwrap();
    let task_b = plane
        .enqueue_build(REPO, "main", "Task B", "Body B", Some(2), Some("code"))
        .unwrap();
    let server = start_plane_server(plane, forge);
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let server_url = format!("http://{}", server.addr);
    assert_success(&run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    ));

    let task_dir_a = temp.path().join("task-a");
    let next = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir_a.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(next["task"]["task_id"], task_a);

    // 変更なしの結果は検証エラーになり、lease は再提出用に保持される。
    std::fs::write(
        task_dir_a.join("result.json"),
        r#"{"summary":"no changes"}"#,
    )
    .unwrap();
    let rejected = run_cli(
        &config_dir,
        &[
            "task",
            "submit",
            "--task-dir",
            task_dir_a.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(rejected.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("no file changes"));
    let status: WorkerStatus =
        serde_json::from_value(assert_success(&run_cli(&config_dir, &["status", "--json"])))
            .unwrap();
    assert_eq!(status.active_tasks, 1);
    let blocked = assert_success(&run_cli(&config_dir, &["task", "next", "--json"]));
    assert!(blocked["task"].is_null());

    let released = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "release",
            "--task-dir",
            task_dir_a.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(released["task_id"], task_a);
    assert_eq!(released["status"], "queued");
    let status: WorkerStatus =
        serde_json::from_value(assert_success(&run_cli(&config_dir, &["status", "--json"])))
            .unwrap();
    assert_eq!(status.active_tasks, 0);

    // release で空いた枠で次のタスクを取得して提出できる。
    let task_dir_b = temp.path().join("task-b");
    let next = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir_b.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(next["task"]["task_id"], task_b);
    std::fs::write(
        task_dir_b.join("repo/crates/app/src/lib.rs"),
        "pub fn value() -> i32 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        task_dir_b.join("result.json"),
        r#"{"summary":"value を 2 に変更しました"}"#,
    )
    .unwrap();
    let response: BuildSubmitResponse = serde_json::from_value(assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "submit",
            "--task-dir",
            task_dir_b.to_str().unwrap(),
            "--json",
        ],
    )))
    .unwrap();
    assert_eq!(response.status, "pr_created");

    // キューへ戻したタスクは再取得でき、fail で終了状態にできる。
    let task_dir_a2 = temp.path().join("task-a2");
    let reclaimed = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir_a2.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(reclaimed["task"]["task_id"], task_a);
    let failed = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "fail",
            "--task-dir",
            task_dir_a2.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(failed["task_id"], task_a);
    assert_eq!(failed["status"], "failed");
    let status: WorkerStatus =
        serde_json::from_value(assert_success(&run_cli(&config_dir, &["status", "--json"])))
            .unwrap();
    assert_eq!(status.active_tasks, 0);
    let none = assert_success(&run_cli(&config_dir, &["task", "next", "--json"]));
    assert!(none["task"].is_null());

    server.runtime.shutdown_background();
}

#[test]
fn cli_feedback_submit_uses_login_config_and_reports_duplicate() {
    let forge = Arc::new(FakeForge::new());
    let plane = Arc::new(ControlPlane::new(
        forge.clone(),
        ControlPlaneConfig::default(),
    ));
    plane
        .register_worker("alice", TOKEN, Default::default())
        .unwrap();
    let server = start_plane_server(plane, forge.clone());
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let body_path = temp.path().join("feedback.txt");
    std::fs::write(&body_path, "再現手順: ログイン後に画面が閉じる").unwrap();
    let server_url = format!("http://{}", server.addr);
    assert_success(&run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    ));

    let submitted = run_cli(
        &config_dir,
        &[
            "feedback",
            "submit",
            "--repo",
            REPO,
            "--category",
            "bug",
            "--title",
            "ログインできない",
            "--body-file",
            body_path.to_str().unwrap(),
            "--harness",
            "opencode",
            "--model",
            "deepseek-v4.1-flash",
            "--json",
        ],
    );
    let response = assert_success(&submitted);
    assert_eq!(response["repo"], REPO);
    assert_eq!(response["category"], "bug");
    assert_eq!(response["duplicate"], false);
    let issue_number = response["issue_number"].as_u64().unwrap();
    assert_eq!(forge.created_issues().len(), 1);
    assert_eq!(
        forge.created_issues()[0].title,
        "[feedback] ログインできない"
    );
    assert!(forge.created_issues()[0]
        .body
        .contains("再現手順: ログイン後に画面が閉じる"));

    let duplicate = run_cli(
        &config_dir,
        &[
            "feedback",
            "submit",
            "--repo",
            REPO,
            "--category",
            "bug",
            "--title",
            "ログインできない",
            "--body",
            "再現手順: ログイン後に画面が閉じる",
        ],
    );
    assert!(duplicate.status.success());
    let stdout = String::from_utf8_lossy(&duplicate.stdout);
    assert!(stdout.contains(&format!("#{issue_number}")), "{stdout}");
    assert!(stdout.contains("既存 Issue"), "{stdout}");
    assert!(stdout.contains("duplicate: true"), "{stdout}");
    assert_eq!(forge.created_issues().len(), 1);

    // --body と --body-file の両方指定はエラー
    let invalid = run_cli(
        &config_dir,
        &[
            "feedback",
            "submit",
            "--repo",
            REPO,
            "--category",
            "bug",
            "--title",
            "title",
            "--body",
            "body",
            "--body-file",
            body_path.to_str().unwrap(),
        ],
    );
    assert!(!invalid.status.success());
    assert_eq!(forge.created_issues().len(), 1);

    server.runtime.shutdown_background();
}

#[test]
fn cli_admin_task_cancel_cancels_running_task_and_rejects_submit() {
    const ADMIN_TOKEN: &str = "admin-token-value";
    let forge = Arc::new(FakeForge::new());
    forge.put_review(review(42));
    let plane = Arc::new(ControlPlane::new(
        forge.clone(),
        ControlPlaneConfig::default(),
    ));
    plane
        .register_worker("alice", TOKEN, Default::default())
        .unwrap();
    let task_id = plane.enqueue_review(REPO, 42).unwrap();
    let server = start_plane_server_with_options(
        plane,
        forge,
        HttpOptions {
            github_webhook_secret: None,
            admin_token: Some(ADMIN_TOKEN.to_string()),
        },
    );
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    let task_dir = temp.path().join("task");
    let server_url = format!("http://{}", server.addr);

    assert_success(&run_cli(
        &config_dir,
        &["login", "--server", &server_url, "--token", TOKEN, "--json"],
    ));
    let next = assert_success(&run_cli(
        &config_dir,
        &[
            "task",
            "next",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    ));
    assert_eq!(next["task"]["task_id"], task_id);
    std::fs::write(
        task_dir.join("result.json"),
        r#"{"verdict":"pass","summary":"ok","findings":[]}"#,
    )
    .unwrap();

    // server はログイン済み設定から、admin トークンはコマンドラインから使う
    let cancelled = run_cli(
        &config_dir,
        &[
            "admin",
            "task",
            "cancel",
            "--task-id",
            &task_id,
            "--admin-token",
            ADMIN_TOKEN,
            "--json",
        ],
    );
    let cancelled_output = format!(
        "{}{}",
        String::from_utf8_lossy(&cancelled.stdout),
        String::from_utf8_lossy(&cancelled.stderr)
    );
    assert!(!cancelled_output.contains(ADMIN_TOKEN));
    let cancelled = assert_success(&cancelled);
    assert_eq!(cancelled["task_id"], task_id);
    assert_eq!(cancelled["status"], "cancelled");

    let rejected = run_cli(
        &config_dir,
        &[
            "task",
            "submit",
            "--task-dir",
            task_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(rejected.status.code(), Some(5));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(combined.contains("task_cancelled"));
    assert!(server.forge.posts().is_empty());

    server.runtime.shutdown_background();
}
