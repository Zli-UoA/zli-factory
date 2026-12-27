use crate::control_plane::SweepConfig;
use crate::forge::{SweepCheck, SweepIssue, SweepPullRequest, SweepSnapshot};

pub(crate) const SWEEP_MARKER_PREFIX: &str = "<!-- zli-factory-sweep:";
const MAX_CHECK_LINES: usize = 20;
const MAX_PR_CHECK_LINES: usize = 10;
const MAX_OLD_ISSUE_LINES: usize = 50;

/// 検出した 1 つの問題。problem key で重複を抑止する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SweepProblem {
    pub key: String,
    pub title: String,
    pub body: String,
    pub update_body: String,
}

pub(crate) fn issue_marker(key: &str) -> String {
    format!("{SWEEP_MARKER_PREFIX}{key} -->")
}

pub(crate) fn body_has_marker(body: &str, key: &str) -> bool {
    body.contains(&issue_marker(key))
}

pub(crate) fn is_sweep_issue(issue: &SweepIssue) -> bool {
    issue.body.contains(SWEEP_MARKER_PREFIX)
}

pub(crate) fn detect_problems(
    snapshot: &SweepSnapshot,
    now: u64,
    config: &SweepConfig,
) -> Vec<SweepProblem> {
    let mut problems = Vec::new();
    detect_red_main(snapshot, &mut problems);
    detect_pull_requests(snapshot, now, config, &mut problems);
    detect_old_unassigned_issues(snapshot, now, config, &mut problems);
    problems
}

fn check_failed(check: &SweepCheck) -> bool {
    check.status == "completed"
        && matches!(
            check.conclusion.as_deref(),
            Some("failure" | "timed_out" | "action_required" | "startup_failure" | "stale")
        )
}

fn check_pending(check: &SweepCheck) -> bool {
    check.status != "completed"
}

fn detect_red_main(snapshot: &SweepSnapshot, problems: &mut Vec<SweepProblem>) {
    let failing: Vec<&SweepCheck> = snapshot
        .main_checks
        .iter()
        .filter(|check| check_failed(check))
        .collect();
    if failing.is_empty() {
        return;
    }
    let branch = single_line(&snapshot.default_branch, 80);
    let title = format!("[sweep] {branch} が red");
    let mut details = vec![
        format!("- default branch: `{branch}`"),
        format!("- head: `{}`", snapshot.main_sha),
        "- 失敗した check:".to_string(),
    ];
    for check in failing.iter().take(MAX_CHECK_LINES) {
        let conclusion = check.conclusion.as_deref().unwrap_or("unknown");
        details.push(format!(
            "- `{}`: {}",
            single_line(&check.name, 100),
            single_line(conclusion, 40)
        ));
    }
    if failing.len() > MAX_CHECK_LINES {
        details.push(format!("- ほか {} 件", failing.len() - MAX_CHECK_LINES));
    }
    problems.push(build_problem("red-main".to_string(), title, details));
}

fn detect_pull_requests(
    snapshot: &SweepSnapshot,
    now: u64,
    config: &SweepConfig,
    problems: &mut Vec<SweepProblem>,
) {
    let mut pull_requests: Vec<&SweepPullRequest> = snapshot
        .pull_requests
        .iter()
        .filter(|pull_request| !pull_request.draft)
        .collect();
    pull_requests.sort_by_key(|pull_request| pull_request.number);

    for pull_request in pull_requests {
        let age = now.saturating_sub(pull_request.updated_at);
        let days = age / 86_400;
        let failed: Vec<&SweepCheck> = pull_request
            .checks
            .iter()
            .filter(|check| check_failed(check))
            .collect();
        let pending: Vec<&SweepCheck> = pull_request
            .checks
            .iter()
            .filter(|check| check_pending(check))
            .collect();

        if (!failed.is_empty() || !pending.is_empty()) && age >= config.stalled_pr_secs {
            let title = format!("[sweep] PR #{} の CI が止まっています", pull_request.number);
            let mut details = vec![
                format!("- PR: #{}", pull_request.number),
                format!("- タイトル: {}", single_line(&pull_request.title, 120)),
                format!("- 最終更新: {days} 日前"),
                format!("- head: `{}`", pull_request.head_sha),
            ];
            if !failed.is_empty() {
                details.push(format!("- 失敗した check: {} 件", failed.len()));
                for check in failed.iter().take(MAX_PR_CHECK_LINES) {
                    let conclusion = check.conclusion.as_deref().unwrap_or("unknown");
                    details.push(format!(
                        "  - `{}`: {}",
                        single_line(&check.name, 100),
                        single_line(conclusion, 40)
                    ));
                }
            }
            if !pending.is_empty() {
                details.push(format!("- 未完了の check: {} 件", pending.len()));
                for check in pending.iter().take(MAX_PR_CHECK_LINES) {
                    details.push(format!(
                        "  - `{}`: {}",
                        single_line(&check.name, 100),
                        single_line(&check.status, 40)
                    ));
                }
            }
            problems.push(build_problem(
                format!("stalled-pr-{}", pull_request.number),
                title,
                details,
            ));
        } else if age >= config.stale_pr_secs {
            let title = format!(
                "[sweep] PR #{} が {days} 日間更新されていません",
                pull_request.number
            );
            let details = vec![
                format!("- PR: #{}", pull_request.number),
                format!("- タイトル: {}", single_line(&pull_request.title, 120)),
                format!("- 最終更新: {days} 日前"),
                format!("- 作成者: {}", single_line(&pull_request.author, 80)),
                format!("- head: `{}`", pull_request.head_sha),
            ];
            problems.push(build_problem(
                format!("stale-pr-{}", pull_request.number),
                title,
                details,
            ));
        }
    }
}

fn detect_old_unassigned_issues(
    snapshot: &SweepSnapshot,
    now: u64,
    config: &SweepConfig,
    problems: &mut Vec<SweepProblem>,
) {
    let mut old_issues: Vec<&SweepIssue> = snapshot
        .issues
        .iter()
        .filter(|issue| {
            issue.state == "open"
                && issue.assignees.is_empty()
                && !is_sweep_issue(issue)
                && now.saturating_sub(issue.created_at) >= config.old_unassigned_issue_secs
        })
        .collect();
    old_issues.sort_by_key(|issue| issue.number);
    if old_issues.is_empty() {
        return;
    }
    let threshold_days = config.old_unassigned_issue_secs / 86_400;
    let title = format!(
        "[sweep] 未割り当ての古い issue が {} 件あります",
        old_issues.len()
    );
    let mut details = vec![format!(
        "- 対象: {} 件（{threshold_days} 日以上未割り当て）",
        old_issues.len()
    )];
    for issue in old_issues.iter().take(MAX_OLD_ISSUE_LINES) {
        let days = now.saturating_sub(issue.created_at) / 86_400;
        details.push(format!(
            "- #{}: {}（{days} 日経過）",
            issue.number,
            single_line(&issue.title, 100)
        ));
    }
    if old_issues.len() > MAX_OLD_ISSUE_LINES {
        details.push(format!(
            "- ほか {} 件",
            old_issues.len() - MAX_OLD_ISSUE_LINES
        ));
    }
    problems.push(build_problem(
        "old-unassigned-issues".to_string(),
        title,
        details,
    ));
}

fn build_problem(key: String, title: String, details: Vec<String>) -> SweepProblem {
    let title = single_line(&title, 200);
    let details_text = details.join("\n");
    let marker = issue_marker(&key);
    let update_marker = format!("<!-- zli-factory-sweep-update:{key} -->");
    SweepProblem {
        key,
        title: title.clone(),
        body: format!("{title}\n\n{details_text}\n\n{marker}\n"),
        update_body: format!(
            "同じ問題が続いています: {title}\n\n{details_text}\n\n{update_marker}\n"
        ),
    }
}

fn single_line(input: &str, max_chars: usize) -> String {
    let mut cleaned = String::new();
    for character in input.chars() {
        if character.is_control() {
            cleaned.push(' ');
        } else if character == '@' {
            // issue 本文から意図しない mention を発生させない。
            cleaned.push('@');
            cleaned.push('\u{200b}');
        } else {
            cleaned.push(character);
        }
    }
    truncate_chars(&cleaned, max_chars)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut truncated: String = value.chars().take(max_chars - 1).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::SweepIssueComment;

    fn check(name: &str, status: &str, conclusion: Option<&str>) -> SweepCheck {
        SweepCheck {
            name: name.to_string(),
            status: status.to_string(),
            conclusion: conclusion.map(str::to_string),
        }
    }

    fn snapshot() -> SweepSnapshot {
        let now = 10_000_000u64;
        SweepSnapshot {
            repo: "Zli-UoA/zoo2".to_string(),
            default_branch: "main".to_string(),
            main_sha: "a".repeat(40),
            main_checks: vec![
                check("ci", "completed", Some("success")),
                check("lint", "completed", Some("failure")),
            ],
            pull_requests: vec![
                SweepPullRequest {
                    number: 30,
                    title: "fresh".to_string(),
                    author: "alice".to_string(),
                    draft: false,
                    updated_at: now - 3600,
                    head_sha: "c".repeat(40),
                    checks: vec![check("ci", "completed", Some("failure"))],
                },
                SweepPullRequest {
                    number: 20,
                    title: "stale".to_string(),
                    author: "alice".to_string(),
                    draft: false,
                    updated_at: now - 8 * 86_400,
                    head_sha: "d".repeat(40),
                    checks: vec![check("ci", "completed", Some("success"))],
                },
                SweepPullRequest {
                    number: 10,
                    title: "stalled".to_string(),
                    author: "bob".to_string(),
                    draft: false,
                    updated_at: now - 2 * 86_400,
                    head_sha: "e".repeat(40),
                    checks: vec![
                        check("ci", "completed", Some("failure")),
                        check("deploy", "in_progress", None),
                    ],
                },
                SweepPullRequest {
                    number: 5,
                    title: "draft".to_string(),
                    author: "bob".to_string(),
                    draft: true,
                    updated_at: now - 30 * 86_400,
                    head_sha: "f".repeat(40),
                    checks: vec![check("ci", "completed", Some("failure"))],
                },
            ],
            issues: vec![
                SweepIssue {
                    number: 1,
                    title: "old @alice issue".to_string(),
                    body: String::new(),
                    state: "open".to_string(),
                    author: "alice".to_string(),
                    assignees: Vec::new(),
                    created_at: now - 20 * 86_400,
                    updated_at: now - 20 * 86_400,
                    comments: vec![],
                },
                SweepIssue {
                    number: 2,
                    title: "assigned".to_string(),
                    body: String::new(),
                    state: "open".to_string(),
                    author: "alice".to_string(),
                    assignees: vec!["bob".to_string()],
                    created_at: now - 20 * 86_400,
                    updated_at: now - 20 * 86_400,
                    comments: vec![],
                },
                SweepIssue {
                    number: 3,
                    title: "closed".to_string(),
                    body: String::new(),
                    state: "closed".to_string(),
                    author: "alice".to_string(),
                    assignees: Vec::new(),
                    created_at: now - 20 * 86_400,
                    updated_at: now - 20 * 86_400,
                    comments: vec![],
                },
                SweepIssue {
                    number: 4,
                    title: "sweep issue".to_string(),
                    body: issue_marker("red-main"),
                    state: "open".to_string(),
                    author: "zli-factory[bot]".to_string(),
                    assignees: Vec::new(),
                    created_at: now - 20 * 86_400,
                    updated_at: now - 20 * 86_400,
                    comments: Vec::<SweepIssueComment>::new(),
                },
            ],
        }
    }

    #[test]
    fn detects_all_categories_in_deterministic_order() {
        let config = SweepConfig::default();
        let problems = detect_problems(&snapshot(), 10_000_000, &config);
        let keys: Vec<&str> = problems
            .iter()
            .map(|problem| problem.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "red-main",
                "stalled-pr-10",
                "stale-pr-20",
                "old-unassigned-issues"
            ]
        );
        assert_eq!(problems[0].title, "[sweep] main が red");
        assert!(problems[0].body.contains("`lint`: failure"));
        assert!(problems[0].body.contains(&issue_marker("red-main")));
        assert!(problems[1].title.contains("PR #10"));
        assert!(problems[1].body.contains("未完了の check: 1 件"));
        assert!(problems[2].title.contains("8 日間更新されていません"));
        assert!(problems[3].body.contains("#1: old @\u{200b}alice issue"));
        assert!(!problems[3].body.contains("#2"));
        assert!(!problems[3].body.contains("#3"));
        assert!(!problems[3].body.contains("#4"));
        assert!(problems[3]
            .body
            .contains(&issue_marker("old-unassigned-issues")));
        assert!(problems[0].update_body.contains("同じ問題が続いています"));
        assert!(body_has_marker(&problems[0].body, "red-main"));
    }

    #[test]
    fn respects_threshold_boundaries_and_failed_conclusions() {
        let now = 10_000_000u64;
        let config = SweepConfig {
            stalled_pr_secs: 100,
            stale_pr_secs: 200,
            ..SweepConfig::default()
        };
        let snapshot = SweepSnapshot {
            repo: "Zli-UoA/zoo2".to_string(),
            default_branch: "main".to_string(),
            main_sha: "a".repeat(40),
            main_checks: vec![
                check("neutral", "completed", Some("neutral")),
                check("skipped", "completed", Some("skipped")),
                check("cancelled", "completed", Some("cancelled")),
                check("timeout", "completed", Some("timed_out")),
            ],
            pull_requests: vec![
                SweepPullRequest {
                    number: 1,
                    title: "boundary stalled".to_string(),
                    author: "alice".to_string(),
                    draft: false,
                    updated_at: now - 100,
                    head_sha: "b".repeat(40),
                    checks: vec![check("ci", "queued", None)],
                },
                SweepPullRequest {
                    number: 2,
                    title: "boundary stale".to_string(),
                    author: "alice".to_string(),
                    draft: false,
                    updated_at: now - 200,
                    head_sha: "c".repeat(40),
                    checks: vec![check("ci", "completed", Some("success"))],
                },
                SweepPullRequest {
                    number: 3,
                    title: "young".to_string(),
                    author: "alice".to_string(),
                    draft: false,
                    updated_at: now - 199,
                    head_sha: "d".repeat(40),
                    checks: vec![check("ci", "completed", Some("success"))],
                },
            ],
            issues: vec![SweepIssue {
                number: 9,
                title: "boundary old".to_string(),
                body: String::new(),
                state: "open".to_string(),
                author: "alice".to_string(),
                assignees: Vec::new(),
                created_at: now - config.old_unassigned_issue_secs,
                updated_at: now - config.old_unassigned_issue_secs,
                comments: vec![],
            }],
        };
        let problems = detect_problems(&snapshot, now, &config);
        let keys: Vec<&str> = problems
            .iter()
            .map(|problem| problem.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "red-main",
                "stalled-pr-1",
                "stale-pr-2",
                "old-unassigned-issues"
            ]
        );
        assert!(problems[0].body.contains("`timeout`"));
        assert!(!problems[0].body.contains("`cancelled`"));
    }

    #[test]
    fn truncates_long_titles_and_single_lines() {
        let title = single_line(&format!("{}\n{}", "a".repeat(150), "b@c"), 20);
        assert!(!title.contains('\n'));
        assert_eq!(title.chars().count(), 20);
        assert!(title.ends_with('…'));
    }
}
