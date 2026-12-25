"""eval/collect_dataset.py の単体テスト（ネットワーク・gh を使わない）。"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import collect_dataset as cd  # noqa: E402


class TestHelpers(unittest.TestCase):
    def test_parse_revert_of_body(self) -> None:
        self.assertEqual(
            cd.parse_revert_of("Revert something", "Reverts Zli-UoA/zoo2#123\n"),
            [123],
        )
        self.assertEqual(cd.parse_revert_of("fix", "This reverts #45."), [45])
        self.assertEqual(cd.parse_revert_of("normal PR", "no links"), [])

    def test_parse_revert_of_title(self) -> None:
        self.assertEqual(
            cd.parse_revert_of('Revert "feat: something (#456)"', None), [456]
        )
        self.assertEqual(cd.parse_revert_of("Revert broken change", None), [])

    def test_parse_revert_of_deduplicates(self) -> None:
        self.assertEqual(
            cd.parse_revert_of("Revert #2", "Reverts #2\nReverts #1\nReverts #2"),
            [1, 2],
        )

    def test_truncate(self) -> None:
        self.assertEqual(cd.truncate(None, 10), ("", False))
        self.assertEqual(cd.truncate("abc", 10), ("abc", False))
        self.assertEqual(cd.truncate("abcdef", 3), ("abc", True))
        self.assertEqual(cd.truncate("abcdef", 0), ("abcdef", False))

    def test_bot_and_login(self) -> None:
        self.assertTrue(cd.is_bot_login("coderabbitai[bot]"))
        self.assertTrue(cd.is_bot_login("coderabbitai"))
        self.assertFalse(cd.is_bot_login("kashu-02"))
        self.assertEqual(cd.login_of({"login": "octocat"}), "octocat")
        self.assertEqual(cd.login_of(None), "ghost")
        self.assertEqual(cd.login_of({}), "ghost")


class TestSelectSample(unittest.TestCase):
    def setUp(self) -> None:
        self.items = [
            {"number": n, "merged_at": f"2026-10-{n:02d}T00:00:00Z"}
            for n in range(1, 11)
        ]

    def test_latest_returns_most_recent_in_ascending_order(self) -> None:
        got = cd.select_sample(self.items, "latest", 3)
        self.assertEqual([p["number"] for p in got], [8, 9, 10])

    def test_latest_shuffled_input_is_sorted(self) -> None:
        shuffled = list(reversed(self.items))
        got = cd.select_sample(shuffled, "latest", 2)
        self.assertEqual([p["number"] for p in got], [9, 10])

    def test_spread_covers_range(self) -> None:
        got = cd.select_sample(self.items, "spread", 4)
        self.assertEqual([p["number"] for p in got], [1, 4, 7, 10])

    def test_merge_extra_prs(self) -> None:
        selected = cd.select_sample(self.items, "latest", 2)
        got = cd.merge_extra_prs(selected, self.items, [2, 10, 2])
        self.assertEqual([p["number"] for p in got], [2, 9, 10])
        with self.assertRaises(ValueError):
            cd.merge_extra_prs(selected, self.items, [99])

    def test_all(self) -> None:
        got = cd.select_sample(self.items, "all", 1)
        self.assertEqual([p["number"] for p in got], list(range(1, 11)))

    def test_invalid(self) -> None:
        with self.assertRaises(ValueError):
            cd.select_sample(self.items, "latest", 0)
        with self.assertRaises(ValueError):
            cd.select_sample(self.items, "unknown", 1)


def sample_raw() -> dict:
    return {
        "repo": "Zli-UoA/zoo2",
        "number": 42,
        "detail": {
            "number": 42,
            "title": "feat: example",
            "html_url": "https://github.com/Zli-UoA/zoo2/pull/42",
            "user": {"login": "alice"},
            "created_at": "2026-12-01T00:00:00Z",
            "merged_at": "2026-12-02T00:00:00Z",
            "body": "x" * 50,
            "labels": [{"name": "backend"}, {"name": "docs"}, {"name": "backend"}],
            "base": {"ref": "main", "sha": "base123"},
            "head": {"sha": "head456"},
            "merge_commit_sha": "merge789",
            "changed_files": 1,
            "additions": 10,
            "deletions": 2,
        },
        "files": [
            {
                "filename": "docs/a.md",
                "status": "modified",
                "additions": 10,
                "deletions": 2,
                "changes": 12,
                "patch": "@@ -1 +1 @@ secret diff that must not be stored",
            }
        ],
        "reviews": [
            {
                "user": {"login": "bob"},
                "state": "CHANGES_REQUESTED",
                "submitted_at": "2026-12-01T10:00:00Z",
                "commit_id": "head456",
                "body": "please fix",
                "html_url": "https://github.com/Zli-UoA/zoo2/pull/42#pullrequestreview-1",
            },
            {
                "user": {"login": "coderabbitai[bot]"},
                "state": "APPROVED",
                "submitted_at": "2026-12-01T11:00:00Z",
                "commit_id": "head456",
                "body": "",
                "html_url": "https://github.com/Zli-UoA/zoo2/pull/42#pullrequestreview-2",
            },
        ],
        "review_comments": [
            {
                "user": {"login": "bob"},
                "path": "docs/a.md",
                "line": None,
                "original_line": 3,
                "commit_id": "head456",
                "created_at": "2026-12-01T10:05:00Z",
                "in_reply_to_id": None,
                "body": "line comment",
                "html_url": "https://github.com/Zli-UoA/zoo2/pull/42#discussion_r1",
            },
            {
                "user": {"login": "coderabbitai[bot]"},
                "path": "docs/a.md",
                "line": 4,
                "original_line": 4,
                "commit_id": "head456",
                "created_at": "2026-12-01T11:05:00Z",
                "in_reply_to_id": 99,
                "body": "bot comment",
                "html_url": "https://github.com/Zli-UoA/zoo2/pull/42#discussion_r2",
            },
        ],
        "issue_comments": [
            {
                "user": {"login": "alice"},
                "created_at": "2026-12-01T12:00:00Z",
                "body": "thanks",
                "html_url": "https://github.com/Zli-UoA/zoo2/pull/42#issuecomment-1",
            }
        ],
    }


class TestNormalizeAndSummarize(unittest.TestCase):
    def test_normalize_pr(self) -> None:
        rec = cd.normalize_pr("Zli-UoA/zoo2", sample_raw(), body_limit=10)
        self.assertEqual(rec["number"], 42)
        self.assertEqual(rec["author"], "alice")
        self.assertEqual(rec["base_sha"], "base123")
        self.assertEqual(rec["head_sha"], "head456")
        self.assertEqual(rec["labels"], ["backend", "docs"])
        self.assertEqual(rec["body"], "x" * 10)
        self.assertTrue(rec["body_truncated"])
        # diff の patch は保存しない
        self.assertNotIn("patch", rec["files"][0])
        self.assertEqual(rec["files"][0]["path"], "docs/a.md")
        self.assertEqual(rec["reviews"][0]["user"], "bob")
        self.assertEqual(rec["reviews"][1]["user"], "coderabbitai[bot]")
        self.assertEqual(rec["review_comments"][0]["line"], 3)
        self.assertEqual(rec["review_comments"][1]["line"], 4)
        self.assertEqual(rec["review_comments"][1]["in_reply_to_id"], 99)
        self.assertEqual(rec["reviewed_shas"], ["head456"])
        self.assertEqual(rec["revert_of"], [])
        self.assertEqual(rec["stats"]["changed_files"], 1)

    def test_normalize_missing_user(self) -> None:
        raw = sample_raw()
        raw["detail"]["user"] = None
        raw["reviews"][0]["user"] = None
        rec = cd.normalize_pr("Zli-UoA/zoo2", raw, body_limit=0)
        self.assertEqual(rec["author"], "ghost")
        self.assertEqual(rec["reviews"][0]["user"], "ghost")

    def test_summarize(self) -> None:
        rec1 = cd.normalize_pr("Zli-UoA/zoo2", sample_raw(), body_limit=100)
        raw2 = sample_raw()
        raw2["number"] = 43
        raw2["detail"]["number"] = 43
        raw2["detail"]["title"] = 'Revert "feat: example (#42)"'
        raw2["detail"]["body"] = "Reverts Zli-UoA/zoo2#42"
        raw2["reviews"] = []
        raw2["review_comments"] = []
        raw2["issue_comments"] = []
        rec2 = cd.normalize_pr("Zli-UoA/zoo2", raw2, body_limit=100)
        summary = cd.summarize([rec1, rec2], {"repo": "Zli-UoA/zoo2"})
        self.assertEqual(summary["pr_count"], 2)
        self.assertEqual(summary["coverage"]["prs_with_human_review"], 1)
        self.assertEqual(summary["coverage"]["prs_with_bot_review"], 1)
        self.assertEqual(summary["coverage"]["prs_with_human_inline_comment"], 1)
        self.assertEqual(summary["coverage"]["prs_with_bot_inline_comment"], 1)
        self.assertEqual(summary["coverage"]["prs_without_human_review"], 1)
        self.assertEqual(summary["review_states"]["human"], {"CHANGES_REQUESTED": 1})
        self.assertEqual(summary["review_states"]["bot"], {"APPROVED": 1})
        bob = summary["reviewers"]["bob"]
        self.assertFalse(bob["is_bot"])
        self.assertEqual(bob["reviews"], 1)
        self.assertEqual(bob["review_comments"], 1)
        self.assertEqual(bob["prs"], 1)
        bot = summary["reviewers"]["coderabbitai[bot]"]
        self.assertTrue(bot["is_bot"])
        self.assertEqual(bot["reviews"], 1)
        self.assertEqual(bot["review_comments"], 1)
        self.assertEqual(summary["reverted_prs"][0]["number"], 43)
        self.assertEqual(summary["reverted_prs"][0]["revert_of"], [42])


if __name__ == "__main__":
    unittest.main()
