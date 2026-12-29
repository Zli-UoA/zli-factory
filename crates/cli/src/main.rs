mod client;
mod config;
mod remote;

use clap::{Args, Parser, Subcommand, ValueEnum};
use client::ApiClient;
use config::Config;
use remote::PreparedRemoteTask;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};
use zli_factory_worker::fs_safe::read_regular_file;
use zli_factory_worker::{
    create_temp_task_dir, prepare_review_task, submit_local_review, AgentInfo, BuildSubmitResponse,
    FeedbackSubmitRequest, FeedbackSubmitResponse, MetricsReport, PlanSubmitResponse, PreparedTask,
    ReviewOutcome, SubmitResponse, TaskActionResponse, WorkerError, WorkerStatus,
};

#[derive(Debug, Parser)]
#[command(
    name = "zli-factory",
    version,
    about = "チームとエージェントが共有するソフトウェア工場の CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// review タスクを用意し、ハーネスが書いた result.json を検証・保存する
    ReviewPr {
        #[command(subcommand)]
        command: ReviewPrCommand,
    },
    /// 制御盤にログインし、接続設定を保存する
    Login(LoginArgs),
    /// 制御盤から自分の状態を取得する
    Status(OutputArgs),
    /// 制御盤でタスク取得を一時停止する
    Pause(OutputArgs),
    /// 制御盤でタスク取得を再開する
    Resume(OutputArgs),
    /// 制御盤からタスクを取得・待機・提出する
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// 運用者向けの操作（admin トークンを使う）
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// バグ報告・改善要望・質問などのフィードバックを送信する
    Feedback {
        #[command(subcommand)]
        command: FeedbackCommand,
    },
}

#[derive(Debug, Subcommand)]
enum FeedbackCommand {
    /// フィードバックを対象リポジトリへ送信する
    Submit(FeedbackSubmitArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum FeedbackCategoryArg {
    Bug,
    Improvement,
    Question,
    Other,
}

impl FeedbackCategoryArg {
    fn as_str(self) -> &'static str {
        match self {
            FeedbackCategoryArg::Bug => "bug",
            FeedbackCategoryArg::Improvement => "improvement",
            FeedbackCategoryArg::Question => "question",
            FeedbackCategoryArg::Other => "other",
        }
    }
}

#[derive(Debug, Args)]
struct FeedbackSubmitArgs {
    /// 対象リポジトリ（owner/name）
    #[arg(long)]
    repo: String,
    /// フィードバックの種別
    #[arg(long, value_enum)]
    category: FeedbackCategoryArg,
    /// フィードバックのタイトル
    #[arg(long)]
    title: String,
    /// フィードバックの本文（--body-file とどちらか一方を指定する）
    #[arg(long)]
    body: Option<String>,
    /// 本文を書いたファイル（--body とどちらか一方を指定する）
    #[arg(long)]
    body_file: Option<PathBuf>,
    /// ハーネス ID（任意の自己申告）
    #[arg(long)]
    harness: Option<String>,
    /// モデル（任意の自己申告）
    #[arg(long)]
    model: Option<String>,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum AdminCommand {
    /// 運用者 API のタスク操作
    Task {
        #[command(subcommand)]
        command: AdminTaskCommand,
    },
    /// 評価・計測用の集計を取得する
    Metrics(AdminMetricsArgs),
}

#[derive(Debug, Subcommand)]
enum AdminTaskCommand {
    /// queued / running の build・review タスクをキャンセルする
    Cancel(AdminTaskCancelArgs),
}

#[derive(Debug, Args)]
struct AdminTaskCancelArgs {
    /// キャンセルするタスク ID
    #[arg(long)]
    task_id: String,
    /// 制御盤の URL（http:// または https://）。省略時は login 済みの server を使う
    #[arg(long)]
    server: Option<String>,
    /// 運用者 API の admin トークン
    #[arg(long)]
    admin_token: String,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct AdminMetricsArgs {
    /// 対象のリポジトリ（owner/repo）。省略時は全リポジトリ
    #[arg(long)]
    repo: Option<String>,
    /// 制御盤の URL（http:// または https://）。省略時は login 済みの server を使う
    #[arg(long)]
    server: Option<String>,
    /// 運用者 API の admin トークン
    #[arg(long)]
    admin_token: String,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum ReviewPrCommand {
    /// base / head / merge-base から review タスク一式をタスクディレクトリに作る
    Prepare(PrepareArgs),
    /// タスクディレクトリの result.json を検証し、検証済みの結果を保存する
    Check(CheckArgs),
}

#[derive(Debug, Subcommand)]
enum TaskCommand {
    /// 次のタスクを取得してタスクディレクトリへ展開する
    Next(NextTaskArgs),
    /// タスクが来るまで待機して取得する
    Wait(WaitTaskArgs),
    /// タスクディレクトリの result.json を制御盤へ提出する
    Submit(SubmitTaskArgs),
    /// 実行中タスクの lease を手放し、タスクをキューへ戻す
    Release(ReleaseTaskArgs),
    /// 実行中タスクの lease を手放し、失敗として終了する
    Fail(ReleaseTaskArgs),
}

#[derive(Debug, Args)]
struct OutputArgs {
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct LoginArgs {
    /// 制御盤の URL（http:// または https://）
    #[arg(long)]
    server: String,
    /// 制御盤への認証トークン
    #[arg(long)]
    token: String,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TaskKindArg {
    Build,
    Review,
    Plan,
    Verify,
}

impl TaskKindArg {
    fn as_str(self) -> &'static str {
        match self {
            TaskKindArg::Build => "build",
            TaskKindArg::Review => "review",
            TaskKindArg::Plan => "plan",
            TaskKindArg::Verify => "verify",
        }
    }
}

#[derive(Debug, Args)]
struct NextTaskArgs {
    /// タスクを展開するディレクトリ。省略時は一時ディレクトリを作る
    #[arg(long)]
    task_dir: Option<PathBuf>,
    /// 取得するタスク種別（build / review / plan / verify）。省略時はすべてを対象にする
    #[arg(long, value_enum)]
    kind: Option<TaskKindArg>,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct WaitTaskArgs {
    /// タスクを展開するディレクトリ。省略時は一時ディレクトリを作る
    #[arg(long)]
    task_dir: Option<PathBuf>,
    /// 取得するタスク種別（build / review / plan / verify）。省略時はすべてを対象にする
    #[arg(long, value_enum)]
    kind: Option<TaskKindArg>,
    /// 待機する最大秒数
    #[arg(long, default_value_t = 60, allow_hyphen_values = true)]
    timeout_seconds: i64,
    /// ポーリング間隔（ミリ秒）
    #[arg(long, default_value_t = 500, allow_hyphen_values = true)]
    interval_ms: i64,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct SubmitTaskArgs {
    /// タスクディレクトリ
    #[arg(long)]
    task_dir: PathBuf,
    /// 提出する結果 JSON。省略時は <task-dir>/result.json
    #[arg(long)]
    result: Option<PathBuf>,
    /// ハーネス ID（自己申告の記録用）
    #[arg(long)]
    harness: Option<String>,
    /// ハーネスの版（自己申告の記録用）
    #[arg(long)]
    harness_version: Option<String>,
    /// モデル（自己申告の記録用）
    #[arg(long)]
    model: Option<String>,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ReleaseTaskArgs {
    /// タスクディレクトリ
    #[arg(long)]
    task_dir: PathBuf,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct PrepareArgs {
    /// 対象の git リポジトリ
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// 比較元（base ブランチや commit）
    #[arg(long)]
    base: String,
    /// 比較先（head commit）
    #[arg(long, default_value = "HEAD")]
    head: String,
    /// タスクを展開するディレクトリ。省略時は一時ディレクトリを作る
    #[arg(long)]
    task_dir: Option<PathBuf>,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct CheckArgs {
    /// タスクディレクトリ（task.json がある場所）
    #[arg(long)]
    task_dir: PathBuf,
    /// 検証する結果 JSON。省略時は <task-dir>/result.json
    #[arg(long)]
    result: Option<PathBuf>,
    /// 検証済み結果の保存先。省略時は状態ディレクトリ配下の runs/<run-id>
    #[arg(long)]
    save_dir: Option<PathBuf>,
    /// ハーネス ID（自己申告の記録用。検証はしない）
    #[arg(long)]
    harness: Option<String>,
    /// ハーネスの版（自己申告の記録用。検証はしない）
    #[arg(long)]
    harness_version: Option<String>,
    /// モデル（自己申告の記録用。検証はしない）
    #[arg(long)]
    model: Option<String>,
    /// 機械可読な JSON で出力する
    #[arg(long)]
    json: bool,
}

fn prepare(args: PrepareArgs) -> Result<PreparedTask, WorkerError> {
    let task_dir = match args.task_dir {
        Some(path) => path,
        None => create_temp_task_dir()?,
    };
    prepare_review_task(&args.repo, &args.base, &args.head, &task_dir)
}

fn check(args: CheckArgs) -> Result<ReviewOutcome, WorkerError> {
    let agent = AgentInfo {
        harness: args.harness,
        harness_version: args.harness_version,
        model: args.model,
    };
    submit_local_review(
        &args.task_dir,
        args.result.as_deref(),
        args.save_dir.as_deref(),
        agent,
    )
}

fn print_prepare(task: &PreparedTask) {
    println!("task_dir: {}", task.task_dir.display());
    println!("repo: {}", task.metadata.repo);
    println!("base_sha: {}", task.metadata.base_sha);
    println!("head_sha: {}", task.metadata.head_sha);
    println!("changed_files: {}", task.metadata.changed_files.len());
    println!(
        "next: ハーネスに task_dir を渡して result.json を書かせたあと、`zli-factory review-pr check --task-dir <task_dir>` を実行する"
    );
}

fn print_check(outcome: &ReviewOutcome) {
    println!("verdict: {}", outcome.result.verdict.as_str());
    println!("summary: {}", outcome.result.summary);
    if outcome.result.findings.is_empty() {
        println!("findings: none");
    } else {
        println!("findings ({}):", outcome.result.findings.len());
        for finding in &outcome.result.findings {
            println!(
                "  - [{}] {}:{} {}",
                finding.severity.as_str(),
                finding.path,
                finding.line,
                finding.summary
            );
            println!("    {}", finding.rationale.replace('\n', "\n    "));
        }
    }
    println!("saved: {}", outcome.saved.dir.display());
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), WorkerError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| WorkerError::internal(format!("cannot serialize output: {err}")))?;
    println!("{text}");
    Ok(())
}

fn print_status(status: &WorkerStatus, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(status);
    }
    println!("worker_id: {}", status.worker_id);
    println!("name: {}", status.name);
    println!("paused: {}", status.paused);
    println!(
        "active_tasks: {} / {}",
        status.active_tasks, status.max_concurrent
    );
    println!(
        "daily_tasks: {} / {}",
        status.daily_tasks, status.max_tasks_per_day
    );
    println!("daily_reset_at: {}", status.daily_reset_at);
    println!("daily_limit_reached: {}", status.daily_limit_reached);
    println!(
        "concurrent_limit_reached: {}",
        status.concurrent_limit_reached
    );
    if let Some(reason) = &status.wait_blocked_reason {
        println!("wait_blocked_reason: {reason}");
    }
    println!("active_task_ids: {}", status.active_task_ids.join(","));
    println!("queued_tasks: {}", status.queued_tasks);
    println!(
        "queued_tasks_waiting_for_limit: {}",
        status.queued_tasks_waiting_for_limit
    );
    Ok(())
}

fn print_no_task(json: bool) -> Result<(), WorkerError> {
    if json {
        let value = serde_json::json!({ "task": serde_json::Value::Null });
        return print_json(&value);
    }
    println!("no task available");
    Ok(())
}

fn print_remote_task(task: &PreparedRemoteTask, json: bool) -> Result<(), WorkerError> {
    if json {
        let mut value = serde_json::json!({
            "task_id": &task.task_id,
            "task_dir": &task.task_dir,
            "task_kind": &task.task_kind,
            "repo": &task.repo,
            "pull_request": task.pull_request,
            "base_sha": &task.base_sha,
            "head_sha": &task.head_sha,
            "merge_base_sha": &task.merge_base_sha,
            "lease_expires_at": task.lease_expires_at,
        });
        if let Some(count) = task.changed_files {
            value["changed_files"] = serde_json::json!(count);
        }
        return print_json(&serde_json::json!({ "task": value }));
    }
    println!("task_dir: {}", task.task_dir.display());
    println!("task_id: {}", task.task_id);
    println!("task_kind: {}", task.task_kind);
    println!("repo: {}", task.repo);
    println!("pull_request: #{}", task.pull_request);
    println!("base_sha: {}", task.base_sha);
    println!("head_sha: {}", task.head_sha);
    println!("merge_base_sha: {}", task.merge_base_sha);
    println!("lease_expires_at: {}", task.lease_expires_at);
    match task.changed_files {
        Some(count) => println!("changed_files: {count}"),
        None => println!("changed_files: unknown"),
    }
    println!(
        "next: ハーネスに task_dir を渡して result.json を書かせたあと、`zli-factory task submit --task-dir <task_dir>` を実行する"
    );
    Ok(())
}

fn print_submit(response: &SubmitResponse, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(response);
    }
    println!("task_id: {}", response.task_id);
    println!("verdict: {}", response.verdict);
    println!("check_name: {}", response.posted.check_name);
    println!("check_title: {}", response.posted.check_title);
    println!("check_conclusion: {}", response.posted.check_conclusion);
    println!("check_run_id: {}", response.posted.check_run_id);
    println!("comment_posted: {}", response.posted.comment_posted);
    if let Some(comment_id) = &response.posted.comment_id {
        println!("comment_id: {comment_id}");
    }
    Ok(())
}

fn print_task_action(response: &TaskActionResponse, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(response);
    }
    println!("task_id: {}", response.task_id);
    println!("status: {}", response.status);
    Ok(())
}

fn print_build_submit(response: &BuildSubmitResponse, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(response);
    }
    println!("task_id: {}", response.task_id);
    println!("status: {}", response.status);
    match response.pull_request {
        Some(pull_request) => println!("pull_request: #{pull_request}"),
        None => println!("pull_request: none"),
    }
    println!("branch: {}", response.branch);
    match &response.head_sha {
        Some(head_sha) => println!("head_sha: {head_sha}"),
        None => println!("head_sha: none"),
    }
    match &response.review_task_id {
        Some(review_task_id) => println!("review_task_id: {review_task_id}"),
        None => println!("review_task_id: none"),
    }
    if response.reasons.is_empty() {
        println!("reasons: none");
    } else {
        println!("reasons:");
        for reason in &response.reasons {
            println!("  - {reason}");
        }
    }
    Ok(())
}

fn print_plan_submit(response: &PlanSubmitResponse, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(response);
    }
    println!("task_id: {}", response.task_id);
    println!("status: {}", response.status);
    match response.issue_number {
        Some(issue_number) => println!("issue_number: #{issue_number}"),
        None => println!("issue_number: none"),
    }
    match &response.comment_id {
        Some(comment_id) => println!("comment_id: {comment_id}"),
        None => println!("comment_id: none"),
    }
    match &response.build_task_id {
        Some(build_task_id) => println!("build_task_id: {build_task_id}"),
        None => println!("build_task_id: none"),
    }
    if response.reasons.is_empty() {
        println!("reasons: none");
    } else {
        println!("reasons:");
        for reason in &response.reasons {
            println!("  - {reason}");
        }
    }
    Ok(())
}

fn print_feedback_submit(response: &FeedbackSubmitResponse, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(response);
    }
    println!("repo: {}", response.repo);
    println!("issue_number: #{}", response.issue_number);
    println!("category: {}", response.category);
    println!("duplicate: {}", response.duplicate);
    if response.duplicate {
        println!("note: 同じ内容の既存 Issue を返しました");
    }
    Ok(())
}

const MAX_FEEDBACK_BODY_FILE_BYTES: usize = 64 * 1024;

fn resolve_feedback_body(
    body: Option<String>,
    body_file: Option<PathBuf>,
) -> Result<String, WorkerError> {
    match (body, body_file) {
        (Some(body), None) => Ok(body),
        (None, Some(path)) => {
            let bytes = read_regular_file(&path, MAX_FEEDBACK_BODY_FILE_BYTES)
                .map_err(|err| WorkerError::config(format!("cannot read body file: {err}")))?;
            String::from_utf8(bytes)
                .map_err(|_| WorkerError::config("body file is not valid UTF-8"))
        }
        _ => Err(WorkerError::config(
            "provide exactly one of --body or --body-file",
        )),
    }
}

fn run_feedback_submit(args: FeedbackSubmitArgs) -> Result<(), WorkerError> {
    let FeedbackSubmitArgs {
        repo,
        category,
        title,
        body,
        body_file,
        harness,
        model,
        json,
    } = args;
    let body = resolve_feedback_body(body, body_file)?;
    let request = FeedbackSubmitRequest {
        repo,
        category: category.as_str().to_string(),
        title,
        body,
        harness,
        model,
    };
    let client = load_client()?;
    let response = client.submit_feedback(&request)?;
    print_feedback_submit(&response, json)
}

fn load_client() -> Result<ApiClient, WorkerError> {
    let cfg = config::load_config()?;
    ApiClient::new(&cfg.server_url, &cfg.token)
}

fn wait_timing(args: &WaitTaskArgs) -> Result<(u64, u64), WorkerError> {
    if args.timeout_seconds <= 0 {
        return Err(WorkerError::config(
            "timeout-seconds must be greater than 0",
        ));
    }
    if args.interval_ms <= 0 {
        return Err(WorkerError::config("interval-ms must be greater than 0"));
    }
    Ok((args.timeout_seconds as u64, args.interval_ms as u64))
}

fn run_next(
    client: &ApiClient,
    task_dir: Option<PathBuf>,
    kind: Option<TaskKindArg>,
    json: bool,
) -> Result<(), WorkerError> {
    let response = client.next_task(kind.map(TaskKindArg::as_str))?;
    match response.task {
        None => print_no_task(json),
        Some(envelope) => {
            let prepared = remote::prepare_remote_task(&envelope, task_dir)?;
            print_remote_task(&prepared, json)
        }
    }
}

fn run_wait(
    client: &ApiClient,
    task_dir: Option<PathBuf>,
    kind: Option<TaskKindArg>,
    timeout_seconds: u64,
    interval_ms: u64,
    json: bool,
) -> Result<(), WorkerError> {
    let timeout = Duration::from_secs(timeout_seconds);
    let interval = Duration::from_millis(interval_ms);
    let started = Instant::now();
    loop {
        let response = client.next_task(kind.map(TaskKindArg::as_str))?;
        if let Some(envelope) = response.task {
            let prepared = remote::prepare_remote_task(&envelope, task_dir.clone())?;
            return print_remote_task(&prepared, json);
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return print_no_task(json);
        }
        let remaining = timeout - elapsed;
        thread::sleep(interval.min(remaining));
        if started.elapsed() >= timeout {
            return print_no_task(json);
        }
    }
}

fn run_login(args: LoginArgs) -> Result<(), WorkerError> {
    let LoginArgs {
        server,
        token,
        json,
    } = args;
    let server_url = config::validate_server_url(&server)?;
    config::validate_token(&token)?;
    let config_path = config::config_path()?;
    let client = ApiClient::new(&server_url, &token)?;
    let status = client.get_status()?;
    let cfg = Config { server_url, token };
    config::save_config_to(&config_path, &cfg)?;
    print_status(&status, json)
}

fn format_metrics(report: &MetricsReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    match &report.repo {
        Some(repo) => writeln!(out, "repo: {repo}").unwrap(),
        None => writeln!(out, "repo: all").unwrap(),
    }
    writeln!(out, "generated_at: {}", report.generated_at).unwrap();
    writeln!(
        out,
        "builds: total={} merged={} escalated={} pr_created={} pr_updated={} queued={} running={} failed={} cancelled={}",
        report.builds.total,
        report.builds.merged,
        report.builds.escalated,
        report.builds.pr_created,
        report.builds.pr_updated,
        report.builds.queued,
        report.builds.running,
        report.builds.failed,
        report.builds.cancelled,
    )
    .unwrap();
    write_metric_map(&mut out, "builds_by_status", &report.builds.by_status);
    writeln!(
        out,
        "fix_rounds: total={} fix_tasks={}",
        report.builds.fix_rounds_total, report.builds.fix_tasks
    )
    .unwrap();
    writeln!(
        out,
        "plans: total={} auto_approved={} awaiting_human={} running={} queued={} failed={} cancelled={}",
        report.plans.total,
        report.plans.auto_approved,
        report.plans.awaiting_human,
        report.plans.running,
        report.plans.queued,
        report.plans.failed,
        report.plans.cancelled,
    )
    .unwrap();
    write_metric_map(&mut out, "plans_by_status", &report.plans.by_status);
    writeln!(
        out,
        "reviews: total={} pass={} changes_required={} needs_human={} abstain={}",
        report.reviews.total,
        report.reviews.pass,
        report.reviews.changes_required,
        report.reviews.needs_human,
        report.reviews.abstain,
    )
    .unwrap();
    write_metric_map(&mut out, "reviews_by_verdict", &report.reviews.by_verdict);
    match (
        report.reviews.first_posted_at,
        report.reviews.last_posted_at,
    ) {
        (Some(first), Some(last)) => {
            writeln!(out, "reviews_posted_at: first={first} last={last}").unwrap()
        }
        _ => writeln!(out, "reviews_posted_at: none").unwrap(),
    }
    writeln!(
        out,
        "verify: total={} pass={} changes_required={} needs_human={} abstain={}",
        report.verify.total,
        report.verify.pass,
        report.verify.changes_required,
        report.verify.needs_human,
        report.verify.abstain,
    )
    .unwrap();
    write_metric_map(&mut out, "verify_by_verdict", &report.verify.by_verdict);
    match (report.verify.first_posted_at, report.verify.last_posted_at) {
        (Some(first), Some(last)) => {
            writeln!(out, "verify_posted_at: first={first} last={last}").unwrap()
        }
        _ => writeln!(out, "verify_posted_at: none").unwrap(),
    }
    writeln!(
        out,
        "auto_merge: merged={} escalated={} pending={} other={}",
        report.auto_merge.merged,
        report.auto_merge.escalated,
        report.auto_merge.pending,
        report.auto_merge.other,
    )
    .unwrap();
    writeln!(
        out,
        "ci_failures: total={} evaluated={} success={} failure={} pending={} unknown={} none={} failure_rate_bps={}",
        report.ci_failures.total,
        report.ci_failures.evaluated,
        report.ci_failures.success,
        report.ci_failures.failure,
        report.ci_failures.pending,
        report.ci_failures.unknown,
        report.ci_failures.none,
        report.ci_failures.failure_rate_bps,
    )
    .unwrap();
    writeln!(
        out,
        "reverts: merged={} reverted={} revert_rate_bps={}",
        report.reverts.merged, report.reverts.reverted, report.reverts.revert_rate_bps,
    )
    .unwrap();
    writeln!(
        out,
        "human_intervention: completed_samples={} total_wait_secs={} average_wait_secs={} max_wait_secs={} unresolved={} longest_unresolved_wait_secs={}",
        report.human_intervention.completed_samples,
        report.human_intervention.total_wait_secs,
        report.human_intervention.average_wait_secs,
        report.human_intervention.max_wait_secs,
        report.human_intervention.unresolved,
        report.human_intervention.longest_unresolved_wait_secs,
    )
    .unwrap();
    writeln!(
        out,
        "queue: queued={} running={} waiting_for_worker_limit={}",
        report.queue.queued, report.queue.running, report.queue.waiting_for_worker_limit,
    )
    .unwrap();
    writeln!(
        out,
        "queue_stalled: total={} queued={} running={}",
        report.queue.stalled, report.queue.stalled_queued, report.queue.stalled_running,
    )
    .unwrap();
    write_metric_map(
        &mut out,
        "queue_waiting_reasons",
        &report.queue.waiting_reasons,
    );
    for task in &report.queue.stalled_tasks {
        writeln!(
            out,
            "queue_stalled_task: task_id={} state={} kind={} repo={} pull_request={} elapsed_secs={} waiting_reason={} worker_id={} lease_expires_at={} lease_expired_count={}",
            task.task_id,
            task.state,
            task.task_kind,
            task.repo,
            task.pull_request,
            task.elapsed_secs,
            task.waiting_reason.as_deref().unwrap_or("-"),
            task.worker_id.as_deref().unwrap_or("-"),
            task.lease_expires_at.map_or("-".to_string(), |at| at.to_string()),
            task.lease_expired_count,
        )
        .unwrap();
    }
    writeln!(
        out,
        "workers: total={} active_workers={} active_tasks={} paused={} limit_blocked={} daily_limit_reached={} concurrent_limit_reached={}",
        report.workers.total,
        report.workers.active_workers,
        report.workers.active_tasks,
        report.workers.paused,
        report.workers.limit_blocked,
        report.workers.daily_limit_reached,
        report.workers.concurrent_limit_reached,
    )
    .unwrap();
    writeln!(out, "audit_events: {}", report.audit_events).unwrap();
    write_metric_map(&mut out, "audit_event_kinds", &report.audit_event_kinds);
    match (report.first_event_at, report.last_event_at) {
        (Some(first), Some(last)) => {
            writeln!(out, "event_range: first={first} last={last}").unwrap()
        }
        _ => writeln!(out, "event_range: none").unwrap(),
    }
    out
}

fn write_metric_map(
    out: &mut String,
    label: &str,
    counts: &std::collections::BTreeMap<String, usize>,
) {
    use std::fmt::Write as _;
    if counts.is_empty() {
        writeln!(out, "{label}: none").unwrap();
    } else {
        let joined = counts
            .iter()
            .map(|(key, count)| format!("{key}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(out, "{label}: {joined}").unwrap();
    }
}

fn print_metrics(report: &MetricsReport, json: bool) -> Result<(), WorkerError> {
    if json {
        return print_json(report);
    }
    print!("{}", format_metrics(report));
    Ok(())
}

fn run_admin_metrics(args: AdminMetricsArgs) -> Result<(), WorkerError> {
    let AdminMetricsArgs {
        repo,
        server,
        admin_token,
        json,
    } = args;
    let repo = match repo {
        Some(repo) => {
            let repo = repo.trim();
            if repo.is_empty()
                || repo.len() > 256
                || repo
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
            {
                return Err(WorkerError::config("repo is invalid"));
            }
            Some(repo.to_string())
        }
        None => None,
    };
    let server_url = match server {
        Some(server) => config::validate_server_url(&server)?,
        None => config::load_config()?.server_url,
    };
    config::validate_token(&admin_token)?;
    let client = ApiClient::new(&server_url, &admin_token)?;
    let report = client.metrics(repo.as_deref())?;
    print_metrics(&report, json)
}

fn run_admin_task_cancel(args: AdminTaskCancelArgs) -> Result<(), WorkerError> {
    let AdminTaskCancelArgs {
        task_id,
        server,
        admin_token,
        json,
    } = args;
    let task_id = task_id.trim();
    if task_id.is_empty()
        || task_id.len() > 256
        || task_id
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(WorkerError::config("task-id is invalid"));
    }
    let server_url = match server {
        Some(server) => config::validate_server_url(&server)?,
        None => config::load_config()?.server_url,
    };
    config::validate_token(&admin_token)?;
    let client = ApiClient::new(&server_url, &admin_token)?;
    let response = client.cancel_task(task_id)?;
    if json {
        return print_json(&response);
    }
    println!("task_id: {}", response.task_id);
    println!("status: {}", response.status);
    Ok(())
}

fn run(args: Cli) -> Result<(), WorkerError> {
    match args.command {
        Command::ReviewPr { command } => match command {
            ReviewPrCommand::Prepare(args) => {
                let json = args.json;
                let prepared = prepare(args)?;
                if json {
                    let value = serde_json::json!({
                        "task_dir": prepared.task_dir,
                        "task": prepared.metadata,
                    });
                    print_json(&value)?;
                } else {
                    print_prepare(&prepared);
                }
                Ok(())
            }
            ReviewPrCommand::Check(args) => {
                let json = args.json;
                let outcome = check(args)?;
                if json {
                    print_json(&outcome)?;
                } else {
                    print_check(&outcome);
                }
                Ok(())
            }
        },
        Command::Login(args) => run_login(args),
        Command::Status(args) => {
            let client = load_client()?;
            let status = client.get_status()?;
            print_status(&status, args.json)
        }
        Command::Pause(args) => {
            let client = load_client()?;
            let status = client.pause()?;
            print_status(&status, args.json)
        }
        Command::Resume(args) => {
            let client = load_client()?;
            let status = client.resume()?;
            print_status(&status, args.json)
        }
        Command::Task { command } => match command {
            TaskCommand::Next(args) => {
                let NextTaskArgs {
                    task_dir,
                    kind,
                    json,
                } = args;
                let client = load_client()?;
                run_next(&client, task_dir, kind, json)
            }
            TaskCommand::Wait(args) => {
                let (timeout_seconds, interval_ms) = wait_timing(&args)?;
                let WaitTaskArgs {
                    task_dir,
                    kind,
                    json,
                    timeout_seconds: _,
                    interval_ms: _,
                } = args;
                let client = load_client()?;
                run_wait(&client, task_dir, kind, timeout_seconds, interval_ms, json)
            }
            TaskCommand::Submit(args) => {
                let SubmitTaskArgs {
                    task_dir,
                    result,
                    harness,
                    harness_version,
                    model,
                    json,
                } = args;
                let request = remote::build_submit_request_for_task(
                    &task_dir,
                    result.as_deref(),
                    harness,
                    harness_version,
                    model,
                )?;
                let client = load_client()?;
                match request {
                    remote::TaskSubmitRequest::Review(request) => {
                        let response = client.submit(&request)?;
                        print_submit(&response, json)
                    }
                    remote::TaskSubmitRequest::Build(request) => {
                        let response = client.submit_build_task(&request)?;
                        print_build_submit(&response, json)
                    }
                    remote::TaskSubmitRequest::Plan(request) => {
                        let response = client.submit_plan_task(&request)?;
                        print_plan_submit(&response, json)
                    }
                    remote::TaskSubmitRequest::Verify(request) => {
                        let response = client.submit(&request)?;
                        print_submit(&response, json)
                    }
                }
            }
            TaskCommand::Release(args) => {
                let lease = remote::read_lease(&args.task_dir)?;
                let client = load_client()?;
                let response = client.release_task(&lease.task_id, lease.fencing_token)?;
                print_task_action(&response, args.json)
            }
            TaskCommand::Fail(args) => {
                let lease = remote::read_lease(&args.task_dir)?;
                let client = load_client()?;
                let response = client.fail_task(&lease.task_id, lease.fencing_token)?;
                print_task_action(&response, args.json)
            }
        },
        Command::Admin { command } => match command {
            AdminCommand::Task { command } => match command {
                AdminTaskCommand::Cancel(args) => run_admin_task_cancel(args),
            },
            AdminCommand::Metrics(args) => run_admin_metrics(args),
        },
        Command::Feedback { command } => match command {
            FeedbackCommand::Submit(args) => run_feedback_submit(args),
        },
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use zli_factory_worker::ErrorKind;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_prepare_and_check_commands() {
        let cli = Cli::try_parse_from([
            "zli-factory",
            "review-pr",
            "prepare",
            "--repo",
            "/tmp/repo",
            "--base",
            "main",
            "--task-dir",
            "/tmp/task",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::ReviewPr {
                command: ReviewPrCommand::Prepare(args),
            } => {
                assert_eq!(args.base, "main");
                assert_eq!(args.head, "HEAD");
                assert_eq!(args.task_dir, Some(PathBuf::from("/tmp/task")));
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "review-pr",
            "check",
            "--task-dir",
            "/tmp/task",
            "--save-dir",
            "/tmp/save",
            "--harness",
            "opencode",
            "--harness-version",
            "2.2.7",
            "--model",
            "deepseek-v4.1-flash",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::ReviewPr {
                command: ReviewPrCommand::Check(args),
            } => {
                assert_eq!(args.task_dir, PathBuf::from("/tmp/task"));
                assert_eq!(args.save_dir, Some(PathBuf::from("/tmp/save")));
                assert_eq!(args.harness.as_deref(), Some("opencode"));
                assert_eq!(args.harness_version.as_deref(), Some("2.2.7"));
                assert_eq!(args.model.as_deref(), Some("deepseek-v4.1-flash"));
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn rejects_missing_base_and_unknown_subcommand() {
        assert!(Cli::try_parse_from(["zli-factory", "review-pr", "prepare"]).is_err());
        assert!(Cli::try_parse_from(["zli-factory", "review-pr", "unknown"]).is_err());
    }

    #[test]
    fn parses_login_and_control_commands() {
        let cli = Cli::try_parse_from([
            "zli-factory",
            "login",
            "--server",
            "http://127.0.0.1:8080",
            "--token",
            "secret",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Login(args) => {
                assert_eq!(args.server, "http://127.0.0.1:8080");
                assert_eq!(args.token, "secret");
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        for (input, expect_status, expect_pause, expect_resume) in [
            (["zli-factory", "status", "--json"], true, false, false),
            (["zli-factory", "pause", "--json"], false, true, false),
            (["zli-factory", "resume", "--json"], false, false, true),
        ] {
            let cli = Cli::try_parse_from(input).unwrap();
            match cli.command {
                Command::Status(args) => {
                    assert!(expect_status);
                    assert!(args.json);
                }
                Command::Pause(args) => {
                    assert!(expect_pause);
                    assert!(args.json);
                }
                Command::Resume(args) => {
                    assert!(expect_resume);
                    assert!(args.json);
                }
                _ => panic!("unexpected command"),
            }
        }
    }

    #[test]
    fn parses_task_commands_and_defaults() {
        let cli = Cli::try_parse_from(["zli-factory", "task", "next"]).unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Next(args),
            } => {
                assert_eq!(args.task_dir, None);
                assert_eq!(args.kind, None);
                assert!(!args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "task",
            "next",
            "--task-dir",
            "/tmp/task",
            "--kind",
            "build",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Next(args),
            } => {
                assert_eq!(args.task_dir, Some(PathBuf::from("/tmp/task")));
                assert_eq!(args.kind, Some(TaskKindArg::Build));
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from(["zli-factory", "task", "wait"]).unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Wait(args),
            } => {
                assert_eq!(args.task_dir, None);
                assert_eq!(args.kind, None);
                assert_eq!(args.timeout_seconds, 60);
                assert_eq!(args.interval_ms, 500);
                assert!(!args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "task",
            "wait",
            "--task-dir",
            "/tmp/task",
            "--kind",
            "review",
            "--timeout-seconds",
            "10",
            "--interval-ms",
            "250",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Wait(args),
            } => {
                assert_eq!(args.task_dir, Some(PathBuf::from("/tmp/task")));
                assert_eq!(args.kind, Some(TaskKindArg::Review));
                assert_eq!(args.timeout_seconds, 10);
                assert_eq!(args.interval_ms, 250);
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "task",
            "next",
            "--task-dir",
            "/tmp/verify-task",
            "--kind",
            "verify",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Next(args),
            } => {
                assert_eq!(args.task_dir, Some(PathBuf::from("/tmp/verify-task")));
                assert_eq!(args.kind, Some(TaskKindArg::Verify));
                assert_eq!(TaskKindArg::Verify.as_str(), "verify");
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "task",
            "wait",
            "--kind",
            "verify",
            "--timeout-seconds",
            "5",
            "--interval-ms",
            "100",
        ])
        .unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Wait(args),
            } => {
                assert_eq!(args.kind, Some(TaskKindArg::Verify));
                assert_eq!(args.timeout_seconds, 5);
                assert_eq!(args.interval_ms, 100);
            }
            _ => panic!("unexpected command"),
        }

        assert!(Cli::try_parse_from(["zli-factory", "task", "next", "--kind", "fix"]).is_err());

        let cli = Cli::try_parse_from([
            "zli-factory",
            "task",
            "submit",
            "--task-dir",
            "/tmp/task",
            "--result",
            "/tmp/result.json",
            "--harness",
            "opencode",
            "--harness-version",
            "2.2.7",
            "--model",
            "deepseek-v4.1-flash",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Task {
                command: TaskCommand::Submit(args),
            } => {
                assert_eq!(args.task_dir, PathBuf::from("/tmp/task"));
                assert_eq!(args.result, Some(PathBuf::from("/tmp/result.json")));
                assert_eq!(args.harness.as_deref(), Some("opencode"));
                assert_eq!(args.harness_version.as_deref(), Some("2.2.7"));
                assert_eq!(args.model.as_deref(), Some("deepseek-v4.1-flash"));
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        for (subcommand, expect_release, expect_fail) in
            [("release", true, false), ("fail", false, true)]
        {
            let cli = Cli::try_parse_from([
                "zli-factory",
                "task",
                subcommand,
                "--task-dir",
                "/tmp/task",
                "--json",
            ])
            .unwrap();
            match cli.command {
                Command::Task {
                    command: TaskCommand::Release(args),
                } => {
                    assert!(expect_release);
                    assert_eq!(args.task_dir, PathBuf::from("/tmp/task"));
                    assert!(args.json);
                }
                Command::Task {
                    command: TaskCommand::Fail(args),
                } => {
                    assert!(expect_fail);
                    assert_eq!(args.task_dir, PathBuf::from("/tmp/task"));
                    assert!(args.json);
                }
                _ => panic!("unexpected command"),
            }
        }
    }

    #[test]
    fn parses_admin_task_cancel_command() {
        let cli = Cli::try_parse_from([
            "zli-factory",
            "admin",
            "task",
            "cancel",
            "--task-id",
            "task-000001",
            "--admin-token",
            "admin-token-value",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Admin {
                command:
                    AdminCommand::Task {
                        command: AdminTaskCommand::Cancel(args),
                    },
            } => {
                assert_eq!(args.task_id, "task-000001");
                assert_eq!(args.server, None);
                assert_eq!(args.admin_token, "admin-token-value");
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "admin",
            "task",
            "cancel",
            "--task-id",
            "task-000002",
            "--server",
            "http://127.0.0.1:8080",
            "--admin-token",
            "admin-token-value",
        ])
        .unwrap();
        match cli.command {
            Command::Admin {
                command:
                    AdminCommand::Task {
                        command: AdminTaskCommand::Cancel(args),
                    },
            } => {
                assert_eq!(args.task_id, "task-000002");
                assert_eq!(args.server.as_deref(), Some("http://127.0.0.1:8080"));
                assert!(!args.json);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn parses_admin_metrics_command() {
        let cli = Cli::try_parse_from([
            "zli-factory",
            "admin",
            "metrics",
            "--repo",
            "Zli-UoA/zoo2",
            "--admin-token",
            "admin-token-value",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Admin {
                command: AdminCommand::Metrics(args),
            } => {
                assert_eq!(args.repo.as_deref(), Some("Zli-UoA/zoo2"));
                assert_eq!(args.server, None);
                assert_eq!(args.admin_token, "admin-token-value");
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "admin",
            "metrics",
            "--server",
            "http://127.0.0.1:8080",
            "--admin-token",
            "admin-token-value",
        ])
        .unwrap();
        match cli.command {
            Command::Admin {
                command: AdminCommand::Metrics(args),
            } => {
                assert_eq!(args.repo, None);
                assert_eq!(args.server.as_deref(), Some("http://127.0.0.1:8080"));
                assert!(!args.json);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn parses_feedback_submit_command() {
        let cli = Cli::try_parse_from([
            "zli-factory",
            "feedback",
            "submit",
            "--repo",
            "Zli-UoA/zoo2",
            "--category",
            "bug",
            "--title",
            "ログインできない",
            "--body",
            "再現手順です",
            "--harness",
            "opencode",
            "--model",
            "deepseek-v4.1-flash",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Feedback {
                command: FeedbackCommand::Submit(args),
            } => {
                assert_eq!(args.repo, "Zli-UoA/zoo2");
                assert_eq!(args.category, FeedbackCategoryArg::Bug);
                assert_eq!(args.category.as_str(), "bug");
                assert_eq!(args.title, "ログインできない");
                assert_eq!(args.body.as_deref(), Some("再現手順です"));
                assert_eq!(args.body_file, None);
                assert_eq!(args.harness.as_deref(), Some("opencode"));
                assert_eq!(args.model.as_deref(), Some("deepseek-v4.1-flash"));
                assert!(args.json);
            }
            _ => panic!("unexpected command"),
        }

        let cli = Cli::try_parse_from([
            "zli-factory",
            "feedback",
            "submit",
            "--repo",
            "Zli-UoA/zoo2",
            "--category",
            "improvement",
            "--title",
            "改善要望",
            "--body-file",
            "/tmp/feedback.txt",
        ])
        .unwrap();
        match cli.command {
            Command::Feedback {
                command: FeedbackCommand::Submit(args),
            } => {
                assert_eq!(args.category, FeedbackCategoryArg::Improvement);
                assert_eq!(args.category.as_str(), "improvement");
                assert_eq!(args.body, None);
                assert_eq!(args.body_file, Some(PathBuf::from("/tmp/feedback.txt")));
                assert_eq!(args.harness, None);
                assert_eq!(args.model, None);
                assert!(!args.json);
            }
            _ => panic!("unexpected command"),
        }

        for (name, expected) in [
            ("bug", FeedbackCategoryArg::Bug),
            ("improvement", FeedbackCategoryArg::Improvement),
            ("question", FeedbackCategoryArg::Question),
            ("other", FeedbackCategoryArg::Other),
        ] {
            let cli = Cli::try_parse_from([
                "zli-factory",
                "feedback",
                "submit",
                "--repo",
                "Zli-UoA/zoo2",
                "--category",
                name,
                "--title",
                "title",
                "--body",
                "body",
            ])
            .unwrap();
            match cli.command {
                Command::Feedback {
                    command: FeedbackCommand::Submit(args),
                } => {
                    assert_eq!(args.category, expected);
                    assert_eq!(args.category.as_str(), name);
                }
                _ => panic!("unexpected command"),
            }
        }

        assert!(Cli::try_parse_from([
            "zli-factory",
            "feedback",
            "submit",
            "--repo",
            "Zli-UoA/zoo2",
            "--category",
            "invalid",
            "--title",
            "title",
            "--body",
            "body",
        ])
        .is_err());
    }

    #[test]
    fn resolves_feedback_body_from_argument_or_file() {
        assert_eq!(
            resolve_feedback_body(Some("本文".to_string()), None).unwrap(),
            "本文"
        );
        assert_eq!(
            resolve_feedback_body(None, Some(PathBuf::from("/tmp/a")))
                .unwrap_err()
                .kind(),
            ErrorKind::Config
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        std::fs::write(&path, "ファイルの本文").unwrap();
        assert_eq!(
            resolve_feedback_body(None, Some(path.clone())).unwrap(),
            "ファイルの本文"
        );
        assert_eq!(
            resolve_feedback_body(Some("arg".to_string()), Some(path))
                .unwrap_err()
                .kind(),
            ErrorKind::Config
        );
        assert_eq!(
            resolve_feedback_body(None, None).unwrap_err().kind(),
            ErrorKind::Config
        );
        let invalid_utf8 = dir.path().join("invalid.txt");
        std::fs::write(&invalid_utf8, [0xff, 0xfe]).unwrap();
        assert_eq!(
            resolve_feedback_body(None, Some(invalid_utf8))
                .unwrap_err()
                .kind(),
            ErrorKind::Config
        );
    }

    #[test]
    fn metrics_text_and_json_include_ci_revert_and_human_intervention_breakdown() {
        let report = MetricsReport {
            repo: Some("Zli-UoA/zoo2".to_string()),
            generated_at: 1_234,
            ci_failures: zli_factory_worker::CiFailureMetrics {
                total: 4,
                evaluated: 2,
                success: 1,
                failure: 1,
                pending: 1,
                unknown: 0,
                none: 1,
                failure_rate_bps: 5_000,
            },
            reverts: zli_factory_worker::RevertMetrics {
                merged: 3,
                reverted: 2,
                revert_rate_bps: 6_666,
            },
            human_intervention: zli_factory_worker::HumanInterventionMetrics {
                completed_samples: 2,
                total_wait_secs: 90,
                average_wait_secs: 45,
                max_wait_secs: 60,
                unresolved: 1,
                longest_unresolved_wait_secs: 25,
            },
            ..Default::default()
        };

        let text = format_metrics(&report);
        assert!(text.contains(
            "ci_failures: total=4 evaluated=2 success=1 failure=1 pending=1 unknown=0 none=1 failure_rate_bps=5000"
        ));
        assert!(text.contains("reverts: merged=3 reverted=2 revert_rate_bps=6666"));
        assert!(text.contains(
            "human_intervention: completed_samples=2 total_wait_secs=90 average_wait_secs=45 max_wait_secs=60 unresolved=1 longest_unresolved_wait_secs=25"
        ));
        // 既存の行も維持される
        assert!(text.contains("repo: Zli-UoA/zoo2"));
        assert!(text.contains("builds: total=0"));
        assert!(text.contains("auto_merge: merged=0"));
        assert!(text.contains("workers: total=0"));

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["ci_failures"]["failure_rate_bps"], 5_000);
        assert_eq!(json["ci_failures"]["evaluated"], 2);
        assert_eq!(json["ci_failures"]["none"], 1);
        assert_eq!(json["reverts"]["revert_rate_bps"], 6_666);
        assert_eq!(json["reverts"]["reverted"], 2);
        assert_eq!(json["human_intervention"]["average_wait_secs"], 45);
        assert_eq!(json["human_intervention"]["unresolved"], 1);
    }

    #[test]
    fn validates_wait_timing() {
        let mut args = WaitTaskArgs {
            task_dir: None,
            kind: None,
            timeout_seconds: 60,
            interval_ms: 500,
            json: false,
        };
        assert_eq!(wait_timing(&args).unwrap(), (60, 500));
        args.timeout_seconds = 0;
        assert_eq!(wait_timing(&args).unwrap_err().kind(), ErrorKind::Config);
        args.timeout_seconds = -1;
        assert_eq!(wait_timing(&args).unwrap_err().kind(), ErrorKind::Config);
        args.timeout_seconds = 60;
        args.interval_ms = 0;
        assert_eq!(wait_timing(&args).unwrap_err().kind(), ErrorKind::Config);
    }
}
