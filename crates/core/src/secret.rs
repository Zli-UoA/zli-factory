//! エージェントの出力やログに Secret が含まれていないかを調べる。
//!
//! 見つけた Secret の値そのものは返さず、種類のラベルだけを返す。

use regex::Regex;
use std::collections::BTreeSet;
use std::sync::OnceLock;

fn generic_patterns() -> &'static [(&'static str, Regex)] {
    static PATTERNS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                "github-token",
                Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b")
                    .expect("valid github token pattern"),
            ),
            (
                "api-key",
                Regex::new(r"\bsk-[A-Za-z0-9_-]{20,}\b").expect("valid api key pattern"),
            ),
            (
                "private-key",
                Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")
                    .expect("valid private key pattern"),
            ),
            (
                "bearer-token",
                Regex::new(r"Bearer\s+[A-Za-z0-9._~+/-]{20,}").expect("valid bearer pattern"),
            ),
        ]
    })
}

/// テキストに含まれる Secret らしい種類を返す。値は返さない。
pub fn scan_text(text: &str, secrets: &[String]) -> Vec<String> {
    let mut hits = BTreeSet::new();
    for (label, pattern) in generic_patterns() {
        if pattern.is_match(text) {
            hits.insert((*label).to_string());
        }
    }
    for secret in secrets {
        if secret.len() >= 8 && text.contains(secret) {
            hits.insert("known-auth-secret".to_string());
            break;
        }
    }
    hits.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_patterns_are_detected() {
        let github = format!("ghp_{}", "A".repeat(36));
        let api_key = format!("sk-{}", "b".repeat(24));
        assert_eq!(
            scan_text(&format!("x {github} y"), &[]),
            vec!["github-token"]
        );
        assert_eq!(scan_text(&format!("x {api_key} y"), &[]), vec!["api-key"]);
        assert_eq!(
            scan_text("-----BEGIN PRIVATE KEY-----", &[]),
            vec!["private-key"]
        );
        assert_eq!(
            scan_text(&format!("Authorization: Bearer {}", "c".repeat(24)), &[]),
            vec!["bearer-token"]
        );
    }

    #[test]
    fn known_secret_is_detected_without_echoing_value() {
        let token = "poc-fake-auth-token-value";
        let hits = scan_text(&format!("token is {token}"), &[token.to_string()]);
        assert_eq!(hits, vec!["known-auth-secret"]);
        assert!(!hits.join(",").contains(token));
    }

    #[test]
    fn short_known_secrets_are_ignored_and_clean_text_has_no_hits() {
        assert!(scan_text("nothing sensitive here", &["tiny".to_string()]).is_empty());
        assert!(scan_text("nothing sensitive here", &[]).is_empty());
    }
}
