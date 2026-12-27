use serde::{Deserialize, Serialize};
use zli_factory_core::{Finding, ReviewResult, Verdict};

pub const REVIEW_CHECK_NAME: &str = "zli-factory/review";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewPublication {
    pub check_name: String,
    pub check_title: String,
    pub check_conclusion: String,
    pub body: String,
    pub comment_body: Option<String>,
}

fn render_finding(finding: &Finding) -> String {
    format!(
        "- **[{}] `{}:{}`** {}\n  {}",
        finding.severity.as_str(),
        finding.path,
        finding.line,
        finding.summary,
        finding.rationale.replace('\n', "\n  ")
    )
}

/// review 結果を check run + 必要ならコメントの投稿内容にする。
/// Phase 1 は shadow 運用で、常に中立の conclusion と `[shadow]` タイトルを使う。
pub fn build_publication(result: &ReviewResult, shadow: bool) -> ReviewPublication {
    let title_prefix = if shadow { "[shadow] " } else { "" };
    let check_title = format!(
        "{title_prefix}{REVIEW_CHECK_NAME}: {}",
        result.verdict.as_str()
    );
    let check_conclusion = if shadow {
        "neutral"
    } else {
        match result.verdict {
            Verdict::Pass => "success",
            Verdict::ChangesRequired => "failure",
            Verdict::NeedsHuman | Verdict::Abstain => "neutral",
        }
    };

    let mut body = String::new();
    body.push_str(result.summary.trim());
    if !result.findings.is_empty() {
        body.push_str("\n\n### Findings\n");
        body.push_str(
            &result
                .findings
                .iter()
                .map(render_finding)
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    let needs_comment = !result.findings.is_empty() || result.verdict == Verdict::NeedsHuman;
    let comment_body = if needs_comment {
        let mut comment = String::new();
        if shadow {
            comment.push_str("[shadow]\n\n");
        }
        comment.push_str(&body);
        Some(comment)
    } else {
        None
    };

    ReviewPublication {
        check_name: REVIEW_CHECK_NAME.to_string(),
        check_title,
        check_conclusion: check_conclusion.to_string(),
        body,
        comment_body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zli_factory_core::{ReviewResult, Severity, Verdict};

    fn finding(severity: Severity, summary: &str) -> Finding {
        Finding {
            severity,
            path: "src/app.js".to_string(),
            line: 2,
            summary: summary.to_string(),
            rationale: "理由".to_string(),
        }
    }

    #[test]
    fn pass_without_findings_has_no_comment_and_shadow_is_neutral() {
        let result = ReviewResult {
            verdict: Verdict::Pass,
            summary: "問題なし".to_string(),
            findings: Vec::new(),
        };
        let pubn = build_publication(&result, true);
        assert_eq!(pubn.check_name, "zli-factory/review");
        assert_eq!(pubn.check_title, "[shadow] zli-factory/review: pass");
        assert_eq!(pubn.check_conclusion, "neutral");
        assert_eq!(pubn.comment_body, None);
        assert!(!pubn.check_title.contains("APPROVE"));
    }

    #[test]
    fn findings_and_needs_human_comment_and_pass_without_shadow_is_success() {
        let result = ReviewResult {
            verdict: Verdict::ChangesRequired,
            summary: "修正が必要".to_string(),
            findings: vec![finding(Severity::P2, "代入になっています")],
        };
        let pubn = build_publication(&result, true);
        assert_eq!(
            pubn.check_title,
            "[shadow] zli-factory/review: changes_required"
        );
        assert_eq!(pubn.check_conclusion, "neutral");
        let comment = pubn.comment_body.expect("findings need comment");
        assert!(comment.starts_with("[shadow]"));
        assert!(comment.contains("src/app.js:2"));

        let needs_human = ReviewResult {
            verdict: Verdict::NeedsHuman,
            summary: "人間の確認が必要".to_string(),
            findings: Vec::new(),
        };
        assert!(build_publication(&needs_human, true).comment_body.is_some());

        let pass = ReviewResult {
            verdict: Verdict::Pass,
            summary: "ok".to_string(),
            findings: Vec::new(),
        };
        let non_shadow = build_publication(&pass, false);
        assert_eq!(non_shadow.check_title, "zli-factory/review: pass");
        assert_eq!(non_shadow.check_conclusion, "success");
        assert_eq!(non_shadow.comment_body, None);
        assert_eq!(
            build_publication(&result, false).check_conclusion,
            "failure"
        );
    }
}
