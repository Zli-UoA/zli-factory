//! auto-merge 定期判定のログ重複抑止。

use std::collections::HashMap;

use crate::control_plane::AutoMergeReport;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LogState {
    eligible: bool,
    merged: bool,
    reasons: Vec<String>,
}

/// PR ごとに直前のログ出力内容を保持し、初回または変化したときだけログ行を返す。
#[derive(Debug, Default)]
pub struct AutoMergeLogTracker {
    last: HashMap<(String, u64), LogState>,
}

impl AutoMergeLogTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 判定結果を記録し、表示すべきログ行を返す。同じ内容が連続する場合は `None`。
    pub fn observe(&mut self, report: &AutoMergeReport) -> Option<String> {
        let key = (report.repo.clone(), report.pull_request);
        let state = LogState {
            eligible: report.eligible,
            merged: report.merged,
            reasons: report.reasons.clone(),
        };
        if self.last.get(&key) == Some(&state) {
            return None;
        }
        self.last.insert(key, state);
        Some(format!(
            "auto-merge {}#{}: eligible={} merged={} reasons={}",
            report.repo,
            report.pull_request,
            report.eligible,
            report.merged,
            report.reasons.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(pr: u64, eligible: bool, merged: bool, reasons: &[&str]) -> AutoMergeReport {
        AutoMergeReport {
            repo: "Zli-UoA/zli-factory".to_string(),
            pull_request: pr,
            eligible,
            merged,
            reasons: reasons.iter().map(|reason| reason.to_string()).collect(),
            merge_sha: None,
        }
    }

    #[test]
    fn logs_initial_and_suppresses_identical_consecutive_reports() {
        let mut tracker = AutoMergeLogTracker::new();
        let report = report(
            20,
            false,
            false,
            &[
                "independent review is not recorded",
                "required check is not successful: zli-factory/review",
            ],
        );

        assert_eq!(
            tracker.observe(&report).as_deref(),
            Some(
                "auto-merge Zli-UoA/zli-factory#20: eligible=false merged=false reasons=independent review is not recorded; required check is not successful: zli-factory/review"
            )
        );
        assert_eq!(tracker.observe(&report), None);
        assert_eq!(tracker.observe(&report), None);
    }

    #[test]
    fn logs_when_reasons_eligible_or_merged_change() {
        let mut tracker = AutoMergeLogTracker::new();
        let initial = report(21, false, false, &["independent review is not recorded"]);
        assert!(tracker.observe(&initial).is_some());

        let changed_reasons = report(
            21,
            false,
            false,
            &["required check is not successful: ci"],
        );
        assert!(tracker.observe(&changed_reasons).is_some());
        assert_eq!(tracker.observe(&changed_reasons), None);

        let eligible = report(21, true, false, &[]);
        assert!(tracker.observe(&eligible).is_some());
        assert_eq!(tracker.observe(&eligible), None);

        let merged = report(21, true, true, &[]);
        let line = tracker.observe(&merged).expect("merge log");
        assert!(line.contains("eligible=true merged=true reasons="));
        assert_eq!(tracker.observe(&merged), None);
    }

    #[test]
    fn tracks_each_pull_request_independently() {
        let mut tracker = AutoMergeLogTracker::new();
        let first = report(20, false, false, &["required check is not successful: ci"]);
        let second = report(21, false, false, &["required check is not successful: ci"]);

        assert!(tracker.observe(&first).is_some());
        assert!(tracker.observe(&second).is_some());
        assert_eq!(tracker.observe(&first), None);
        assert_eq!(tracker.observe(&second), None);
    }
}
