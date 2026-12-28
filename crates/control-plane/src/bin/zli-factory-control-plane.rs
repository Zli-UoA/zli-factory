use clap::{Args, Parser, Subcommand};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zli_factory_control_plane::{
    serve_with_options, AutoMergeLogTracker, ControlPlane, ControlPlaneConfig, GitHubAppConfig,
    GitHubForge, HttpOptions, SqlitePersistence, SweepConfig, SystemClock,
};

const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Parser)]
#[command(
    name = "zli-factory-control-plane",
    version,
    about = "zli-factory の制御盤サーバー"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// GitHub App アダプターと SQLite 永続化で制御盤 HTTP サーバーを起動する
    Serve(ServeArgs),
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// 待ち受けるアドレス
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// SQLite の状態 DB ファイル
    #[arg(long)]
    state_db: PathBuf,
    /// GitHub App ID
    #[arg(long)]
    github_app_id: u64,
    /// GitHub App のインストール ID
    #[arg(long)]
    github_installation_id: u64,
    /// GitHub App の秘密鍵 PEM ファイル
    #[arg(long)]
    github_private_key_file: PathBuf,
    /// GitHub API のベース URL
    #[arg(long, default_value = "https://api.github.com")]
    github_api_url: String,
    /// GitHub Webhook 署名検証シークレットのファイル
    #[arg(long)]
    github_webhook_secret_file: PathBuf,
    /// worker 登録用 admin トークンのファイル
    #[arg(long)]
    admin_token_file: PathBuf,
    /// タスク lease のタイムアウト秒
    #[arg(long, default_value_t = 3600)]
    task_timeout_seconds: u64,
    /// shadow ではなく通常の check conclusion を使う
    #[arg(long)]
    no_shadow: bool,
    /// スイープを定期実行する対象リポジトリ（owner/name、複数指定可）
    #[arg(long = "sweep-repo")]
    sweep_repos: Vec<String>,
    /// 定期スイープの間隔秒（0 なら定期実行しない）
    #[arg(long, default_value_t = 3600)]
    sweep_interval_seconds: u64,
    /// 未マージ build PR の auto-merge 判定間隔秒（0 なら定期実行しない）
    #[arg(long, default_value_t = 60)]
    auto_merge_interval_seconds: u64,
    /// Issue の計画作成と plan: approved の build 投入を定期ポーリングする間隔秒（0 なら定期実行しない）
    #[arg(long, default_value_t = 60)]
    issue_poll_interval_seconds: u64,
    /// 止まった PR / CI とみなす更新なし時間（時間）
    #[arg(long, default_value_t = 24)]
    sweep_stalled_pr_hours: u64,
    /// 更新のない PR とみなす更新なし時間（日）
    #[arg(long, default_value_t = 7)]
    sweep_stale_pr_days: u64,
    /// 古い未割り当て issue とみなす経過時間（日）
    #[arg(long, default_value_t = 14)]
    sweep_old_issue_days: u64,
    /// 1 リポジトリ・1 日あたりの新規 sweep issue 上限
    #[arg(long, default_value_t = 5)]
    sweep_max_new_issues_per_day: u32,
    /// 1 リポジトリ・1 日あたりの sweep 更新コメント上限
    #[arg(long, default_value_t = 10)]
    sweep_max_update_comments_per_day: u32,
}

fn validate_sweep_repo(repo: &str) -> Result<(), String> {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some()
        || owner.is_empty()
        || name.is_empty()
        || repo
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(format!("invalid sweep repo: {repo}"));
    }
    Ok(())
}

fn read_secret_file(path: &Path, label: &str) -> Result<String, String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|err| format!("cannot access {label}: {err}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{label} must be a regular file"));
    }
    if metadata.len() > MAX_SECRET_FILE_BYTES {
        return Err(format!("{label} is too large"));
    }
    let bytes = fs::read(path).map_err(|err| format!("cannot read {label}: {err}"))?;
    String::from_utf8(bytes).map_err(|_| format!("{label} is not valid UTF-8"))
}

fn trim_secret_line(value: String, label: &str) -> Result<String, String> {
    let trimmed = value.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.trim().is_empty() {
        return Err(format!("{label} is empty"));
    }
    Ok(trimmed)
}

async fn run_serve(args: ServeArgs) -> Result<(), String> {
    let webhook_secret = trim_secret_line(
        read_secret_file(&args.github_webhook_secret_file, "webhook secret file")?,
        "webhook secret",
    )?;
    let admin_token = trim_secret_line(
        read_secret_file(&args.admin_token_file, "admin token file")?,
        "admin token",
    )?;
    if admin_token.len() < 8 {
        return Err("admin token must be at least 8 characters".to_string());
    }
    let private_key = read_secret_file(&args.github_private_key_file, "GitHub private key file")?
        .trim()
        .to_string();
    let sweep_repos: Vec<String> = args
        .sweep_repos
        .iter()
        .map(|repo| repo.trim().to_string())
        .filter(|repo| !repo.is_empty())
        .collect();
    for repo in &sweep_repos {
        validate_sweep_repo(repo)?;
    }

    let forge_config = GitHubAppConfig {
        api_base_url: args.github_api_url.trim_end_matches('/').to_string(),
        app_id: args.github_app_id,
        installation_id: args.github_installation_id,
        private_key_pem: private_key,
        timeout_secs: 30,
    };
    let forge = tokio::task::spawn_blocking(move || GitHubForge::new(forge_config))
        .await
        .map_err(|_| "GitHub adapter initialization task failed".to_string())?
        .map_err(|err| format!("cannot initialize GitHub adapter: {err}"))?;
    let persistence = SqlitePersistence::open(&args.state_db)
        .map_err(|err| format!("cannot open state database: {err}"))?;
    let plane = Arc::new(
        ControlPlane::with_persistence(
            Arc::new(forge),
            ControlPlaneConfig {
                task_timeout_secs: args.task_timeout_seconds,
                shadow: !args.no_shadow,
                sweep: SweepConfig {
                    stalled_pr_secs: args.sweep_stalled_pr_hours.saturating_mul(3600),
                    stale_pr_secs: args.sweep_stale_pr_days.saturating_mul(86_400),
                    old_unassigned_issue_secs: args.sweep_old_issue_days.saturating_mul(86_400),
                    max_new_issues_per_day: args.sweep_max_new_issues_per_day,
                    max_update_comments_per_day: args.sweep_max_update_comments_per_day,
                },
            },
            Arc::new(SystemClock),
            Arc::new(persistence),
        )
        .map_err(|err| format!("cannot initialize control plane: {err}"))?,
    );
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .map_err(|err| format!("cannot bind {}: {err}", args.listen))?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("cannot determine listen address: {err}"))?;
    if !sweep_repos.is_empty() && args.auto_merge_interval_seconds > 0 {
        let auto_merge_plane = plane.clone();
        let auto_merge_repos = sweep_repos.clone();
        let interval_secs = args.auto_merge_interval_seconds;
        tokio::spawn(async move {
            let mut log_tracker = AutoMergeLogTracker::new();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
                for repo in &auto_merge_repos {
                    let plane = auto_merge_plane.clone();
                    let repo = repo.clone();
                    let result =
                        tokio::task::spawn_blocking(move || plane.run_auto_merge(&repo)).await;
                    match result {
                        Ok(Ok(reports)) => {
                            for report in &reports {
                                if let Some(line) = log_tracker.observe(report) {
                                    eprintln!("{line}");
                                }
                            }
                        }
                        Ok(Err(err)) => eprintln!("auto-merge failed: {err}"),
                        Err(err) => eprintln!("auto-merge task failed: {err}"),
                    }
                }
            }
        });
    }
    if !sweep_repos.is_empty() && args.issue_poll_interval_seconds > 0 {
        let issue_poll_plane = plane.clone();
        let issue_poll_repos = sweep_repos.clone();
        let interval_secs = args.issue_poll_interval_seconds;
        tokio::spawn(async move {
            let mut last_created: HashMap<String, usize> = HashMap::new();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
                for repo in &issue_poll_repos {
                    let plane = issue_poll_plane.clone();
                    let target_repo = repo.clone();
                    let result =
                        tokio::task::spawn_blocking(move || plane.poll_issues(&target_repo)).await;
                    match result {
                        Ok(Ok(task_ids)) => {
                            let created = task_ids.len();
                            if last_created.get(repo).copied() != Some(created) {
                                last_created.insert(repo.clone(), created);
                                eprintln!(
                                    "issue-poll {repo}: created={} task_ids={}",
                                    created,
                                    task_ids.join(",")
                                );
                            }
                        }
                        Ok(Err(err)) => eprintln!("issue-poll {repo} failed: {err}"),
                        Err(err) => eprintln!("issue-poll task failed: {err}"),
                    }
                }
            }
        });
    }
    if !sweep_repos.is_empty() && args.sweep_interval_seconds > 0 {
        let sweep_plane = plane.clone();
        let interval_secs = args.sweep_interval_seconds;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
                for repo in &sweep_repos {
                    let plane = sweep_plane.clone();
                    let repo = repo.clone();
                    let result = tokio::task::spawn_blocking(move || plane.run_sweep(&repo)).await;
                    match result {
                        Ok(Ok(report)) => eprintln!(
                            "sweep {}: detected={} created={} updated={} deferred={} suppressed={}",
                            report.repo,
                            report.detected.len(),
                            report.created_issues.len(),
                            report.updated_issues.len(),
                            report.deferred.len(),
                            report.suppressed.len()
                        ),
                        Ok(Err(err)) => eprintln!("sweep failed: {err}"),
                        Err(err) => eprintln!("sweep task failed: {err}"),
                    }
                }
            }
        });
    }
    eprintln!("zli-factory control plane listening on http://{addr}");
    serve_with_options(
        listener,
        plane,
        HttpOptions {
            github_webhook_secret: Some(webhook_secret),
            admin_token: Some(admin_token),
        },
    )
    .await
    .map_err(|err| format!("server error: {err}"))
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve(args) => {
            if let Err(err) = run_serve(args).await {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
    }
}
