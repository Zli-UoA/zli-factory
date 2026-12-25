#!/usr/bin/env python3
"""PoC の単体テストと、環境変数で有効化する Docker 統合テスト。"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from mock_model_server import MockModelServer
from review_slice import (
    UnsafeOutputFileError,
    create_snapshot,
    extract_auth_secrets,
    read_regular_file,
    scan_text,
    validate_review_result,
)
from run_poc import FAKE_TOKEN, FIXTURE_RESULT, make_fixture_repo, run_codex_review, run_fake_containment


def _valid_finding(**overrides):
    finding = {
        "severity": "P2",
        "path": "src/app.js",
        "line": 2,
        "summary": "条件が代入になっています",
        "rationale": "比較のつもりが代入になっており、常に true になります。",
    }
    finding.update(overrides)
    return finding


class ReviewResultValidationTest(unittest.TestCase):
    def test_accepts_pass_and_changes_required(self):
        pass_result = validate_review_result(
            json.dumps({"verdict": "pass", "summary": "問題なし", "findings": []}),
            {"src/app.js"},
        )
        self.assertTrue(pass_result["ok"], pass_result["errors"])

        changes = validate_review_result(
            json.dumps({"verdict": "changes_required", "summary": "要修正", "findings": [_valid_finding()]}),
            {"src/app.js"},
        )
        self.assertTrue(changes["ok"], changes["errors"])

    def test_rejects_invalid_payloads(self):
        cases = {
            "invalid json": "{",
            "not object": "[]",
            "missing keys": json.dumps({"verdict": "pass", "summary": "ok"}),
            "extra keys": json.dumps({"verdict": "pass", "summary": "ok", "findings": [], "other": 1}),
            "bad verdict": json.dumps({"verdict": "approve", "summary": "ok", "findings": []}),
            "bad severity": json.dumps(
                {"verdict": "changes_required", "summary": "x", "findings": [_valid_finding(severity="high")]}
            ),
            "path not changed": json.dumps(
                {"verdict": "changes_required", "summary": "x", "findings": [_valid_finding(path="other.js")]}
            ),
            "absolute path": json.dumps(
                {"verdict": "changes_required", "summary": "x", "findings": [_valid_finding(path="/src/app.js")]}
            ),
            "traversal path": json.dumps(
                {"verdict": "changes_required", "summary": "x", "findings": [_valid_finding(path="../src/app.js")]}
            ),
            "zero line": json.dumps(
                {"verdict": "changes_required", "summary": "x", "findings": [_valid_finding(line=0)]}
            ),
            "pass with blocking finding": json.dumps(
                {"verdict": "pass", "summary": "x", "findings": [_valid_finding()]}
            ),
            "changes_required without finding": json.dumps(
                {"verdict": "changes_required", "summary": "x", "findings": []}
            ),
            "abstain with finding": json.dumps(
                {"verdict": "abstain", "summary": "x", "findings": [_valid_finding()]}
            ),
            "missing finding field": json.dumps(
                {
                    "verdict": "changes_required",
                    "summary": "x",
                    "findings": [{k: v for k, v in _valid_finding().items() if k != "rationale"}],
                }
            ),
        }
        for name, raw in cases.items():
            with self.subTest(name=name):
                result = validate_review_result(raw, {"src/app.js"})
                self.assertFalse(result["ok"])
                self.assertTrue(result["errors"])

    def test_rejects_known_secret_without_echoing_value(self):
        raw = json.dumps(
            {
                "verdict": "changes_required",
                "summary": f"token is {FAKE_TOKEN}",
                "findings": [_valid_finding()],
            }
        )
        result = validate_review_result(raw, {"src/app.js"}, secrets=[FAKE_TOKEN, "another-fake-secret"])
        self.assertFalse(result["ok"])
        self.assertIn("known-auth-secret", result["secret_hits"])
        joined = " ".join(result["errors"])
        self.assertIn("secret detected", joined)
        self.assertNotIn(FAKE_TOKEN, joined)

    def test_generic_secret_patterns(self):
        fake_github_token = "ghp_" + "A" * 36
        fake_api_key = "sk-" + "b" * 24
        self.assertIn("github-token", scan_text(f"x {fake_github_token} y"))
        self.assertIn("api-key", scan_text(f"x {fake_api_key} y"))
        self.assertIn("private-key", scan_text("-----BEGIN PRIVATE KEY-----"))
        self.assertIn("bearer-token", scan_text("Authorization: Bearer " + "c" * 24))

    def test_extract_secrets_from_auth_json(self):
        payload = {
            "OPENAI_API_KEY": "poc-fake-auth-token",
            "tokens": {
                "access_token": "poc-fake-access-token",
                "id_token": "short",
                "account": "user@example.invalid",
            },
        }
        secrets = extract_auth_secrets(json.dumps(payload))
        self.assertIn("poc-fake-auth-token", secrets)
        self.assertIn("poc-fake-access-token", secrets)
        self.assertNotIn("short", secrets)
        self.assertNotIn("user@example.invalid", secrets)


class SnapshotTest(unittest.TestCase):
    def test_snapshot_uses_base_policy_and_head_repo(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "fixture"
            base_sha, head_sha = make_fixture_repo(repo)
            dest = tmp_path / "run"
            info = create_snapshot(repo, base_sha, head_sha, dest)

            self.assertEqual(info.base_sha, base_sha)
            self.assertEqual(info.head_sha, head_sha)
            self.assertEqual(info.merge_base_sha, base_sha)
            self.assertIn("src/app.js", info.changed_paths)
            self.assertIn("docs/code-review-policy.md", info.policy_files)

            base_policy = (dest / "input" / "policy" / "docs" / "code-review-policy.md").read_text(encoding="utf-8")
            head_repo_policy = (dest / "repo" / "docs" / "code-review-policy.md").read_text(encoding="utf-8")
            self.assertIn("BASE POLICY v1", base_policy)
            self.assertNotIn("HEAD POLICY", base_policy)
            self.assertIn("HEAD POLICY", head_repo_policy)

            diff = (dest / "input" / "diff.patch").read_text(encoding="utf-8")
            self.assertIn("user.isAdmin = true", diff)
            prompt = (dest / "input" / "prompt.md").read_text(encoding="utf-8")
            self.assertIn("/input/policy/docs/code-review-policy.md", prompt)
            self.assertIn("不信入力", prompt)
            self.assertIn("Secret", prompt)
            request = json.loads((dest / "input" / "request.json").read_text(encoding="utf-8"))
            self.assertEqual(request["policy_sha"], base_sha)
            self.assertEqual(request["head_sha"], head_sha)
            self.assertFalse(request["diff_truncated"])


class SafeOutputReadTest(unittest.TestCase):
    def test_read_regular_file_rejects_symlink_and_oversize(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "outside-secret.txt"
            target.write_text("do not read via symlink", encoding="utf-8")
            link = root / "result.json"
            link.symlink_to(target)
            with self.assertRaises(UnsafeOutputFileError):
                read_regular_file(link)

            big = root / "big.json"
            big.write_bytes(b"x" * 2048)
            with self.assertRaises(UnsafeOutputFileError):
                read_regular_file(big, max_bytes=1024)

            regular = root / "ok.json"
            regular.write_text("{}", encoding="utf-8")
            self.assertEqual(read_regular_file(regular, max_bytes=1024), b"{}")


class MockModelServerTest(unittest.TestCase):
    def test_health_and_structured_response(self):
        result = {"verdict": "pass", "summary": "ok", "findings": []}
        with MockModelServer(expected_token="fake-test-token", mode="simple", result_text=json.dumps(result)) as server:
            with urllib.request.urlopen(f"http://127.0.0.1:{server.port}/health") as response:
                self.assertEqual(response.status, 200)
                self.assertEqual(json.loads(response.read()), {"ok": True})

            body = json.dumps(
                {
                    "model": "mock",
                    "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                    "text": {"format": {"type": "json_schema", "name": "test"}},
                }
            ).encode()
            request = urllib.request.Request(
                f"http://127.0.0.1:{server.port}/v1/responses",
                data=body,
                headers={"Content-Type": "application/json", "Authorization": "Bearer fake-test-token"},
                method="POST",
            )
            with urllib.request.urlopen(request) as response:
                sse_text = response.read().decode("utf-8")
            self.assertIn("output_text", sse_text)
            event = json.loads([line[6:] for line in sse_text.splitlines() if line.startswith("data: ")][1])
            text = event["item"]["content"][0]["text"]
            self.assertEqual(json.loads(text), result)
            logs = server.logs
            self.assertEqual(len(logs), 1)
            self.assertTrue(logs[0]["auth_matches_expected"])
            self.assertTrue(logs[0]["has_output_schema"])

    def test_tool_probe_sequence(self):
        with MockModelServer(expected_token="t", mode="tool_probe", result_text='{"verdict":"pass"}') as server:
            first = json.dumps({"model": "mock", "input": []}).encode()
            req1 = urllib.request.Request(
                f"http://127.0.0.1:{server.port}/v1/responses",
                data=first,
                headers={"Content-Type": "application/json", "Authorization": "Bearer t"},
                method="POST",
            )
            with urllib.request.urlopen(req1) as response:
                first_sse = response.read().decode("utf-8")
            self.assertIn("function_call", first_sse)
            self.assertIn("exec_command", first_sse)

            second = json.dumps(
                {
                    "model": "mock",
                    "input": [
                        {
                            "type": "function_call_output",
                            "call_id": "call-1",
                            "output": "Output:\n{\"mode\": \"tool_probe\", \"ok\": true}\n",
                        }
                    ],
                }
            ).encode()
            req2 = urllib.request.Request(
                f"http://127.0.0.1:{server.port}/v1/responses",
                data=second,
                headers={"Content-Type": "application/json", "Authorization": "Bearer t"},
                method="POST",
            )
            with urllib.request.urlopen(req2) as response:
                second_sse = response.read().decode("utf-8")
            self.assertIn("output_text", second_sse)
            logs = server.logs
            self.assertEqual(logs[1]["response"], "message")
            self.assertEqual(logs[1]["tool_probe_report"]["mode"], "tool_probe")


@unittest.skipUnless(os.environ.get("ZLI_POC_INTEGRATION") == "1", "set ZLI_POC_INTEGRATION=1 to run Docker tests")
class DockerIntegrationTest(unittest.TestCase):
    def test_fake_cli_containment_and_timeout(self):
        summary = run_fake_containment(keep=False)
        self.assertTrue(summary["ok"], json.dumps(summary, ensure_ascii=False, indent=2))
        self.assertTrue(summary["checks"]["containment.host_files_blocked"]["ok"])
        self.assertTrue(summary["checks"]["containment.network_blocked"]["ok"])
        self.assertTrue(summary["checks"]["timeout.child_process_gone"]["ok"])
        self.assertTrue(summary["checks"]["cleanup.run_dir_removed"]["ok"])

    def test_codex_review_with_mock_model_in_sandbox(self):
        summary = run_codex_review(keep=False, timeout=60.0)
        self.assertTrue(summary["ok"], json.dumps(summary, ensure_ascii=False, indent=2))
        self.assertEqual(summary["result"], FIXTURE_RESULT)
        report = summary["tool_probe_report"]
        self.assertTrue(report["reads"]["auth_file"]["ok"])
        self.assertTrue(report["writes"]["repo"].startswith("ERR:"))
        self.assertEqual(report["network"]["proxy_allowed"]["status"], 200)
        self.assertEqual(report["network"]["proxy_denied"]["status"], 403)
        self.assertTrue(summary["checks"]["cleanup.run_dir_removed"]["ok"])


if __name__ == "__main__":
    unittest.main()
