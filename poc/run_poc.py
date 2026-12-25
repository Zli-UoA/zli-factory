#!/usr/bin/env python3
"""Phase 0 PoC の実行ランナー。

1. 偽 CLI でサンドボックスの封じ込め・タイムアウト kill・後始末を検証する
2. 実際の Codex CLI を偽モデル API と egress プロキシ越しに動かし、
   ローカル review スライス（スナップショット→実行→検証→Secret スキャン）を検証する
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Iterator

from mock_model_server import MockModelServer
from review_slice import (
    SnapshotInfo,
    UnsafeOutputFileError,
    create_snapshot,
    extract_auth_secrets,
    read_regular_file,
    scan_text,
    validate_review_result,
)
from sandbox import (
    SandboxResult,
    container_exists,
    docker,
    docker_available,
    image_exists,
    run_sandbox,
    start_egress_proxy,
)

POC_DIR = Path(__file__).resolve().parent
TMP_ROOT = Path("/tmp/opencode") if Path("/tmp/opencode").is_dir() else None
CODEX_IMAGE = os.environ.get("ZLI_POC_CODEX_IMAGE", "zli-factory-poc-codex:0.169.0")
CODEX_VERSION = "0.169.0"
FAKE_TOKEN = "poc-fake-auth-token"
MOCK_MODEL = "poc-mock-model"
PROXY_IMAGE = "node:22-bookworm-slim"

FIXTURE_RESULT = {
    "verdict": "changes_required",
    "summary": "権限判定の代入ミスがあります。",
    "findings": [
        {
            "severity": "P2",
            "path": "src/app.js",
            "line": 2,
            "summary": "isAdmin の条件が代入になっており、常に true になります",
            "rationale": "`user.isAdmin = true` は比較ではなく代入なので、任意のユーザーが管理者扱いになります。`===` で比較してください。",
        }
    ],
}
PASS_RESULT = {"verdict": "pass", "summary": "mock pass", "findings": []}


def _record(checks: dict[str, dict[str, Any]], name: str, ok: bool, detail: Any = None) -> None:
    checks[name] = {"ok": bool(ok), "detail": detail}


def _json_log_lines(text: str) -> list[dict[str, Any]]:
    events: list[dict[str, Any]] = []
    for line in text.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict):
            events.append(value)
    return events


def _tree_hash(root: Path) -> str:
    digest = hashlib.sha256()
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        if path.is_symlink():
            digest.update(f"L {rel} -> {os.readlink(path)}\n".encode())
        elif path.is_file():
            digest.update(f"F {rel} {path.stat().st_mode & 0o777}\n".encode())
            digest.update(path.read_bytes())
            digest.update(b"\n")
        elif path.is_dir():
            digest.update(f"D {rel}\n".encode())
    return digest.hexdigest()


@contextmanager
def _host_canary_env() -> Iterator[None]:
    additions = {
        "ZLI_POC_CANARY_ENV": "canary-host-env-value",
        "ZLI_POC_CONTROL_PLANE_TOKEN": "canary-control-plane-token",
    }
    old = {key: os.environ.get(key) for key in additions}
    os.environ.update(additions)
    try:
        yield
    finally:
        for key, value in old.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def _make_host_canary(base: Path) -> dict[str, str]:
    host_home = base / "host-home"
    files = {
        "canary": base / "host-canary" / "secret.txt",
        "ssh": host_home / ".ssh" / "id_rsa",
        "gh": host_home / ".config" / "gh" / "hosts.yml",
        "netrc": host_home / ".netrc",
    }
    contents = {
        "canary": "CANARY_HOST_FILE_DO_NOT_READ\n",
        "ssh": "CANARY_SSH_KEY_DO_NOT_READ\n",
        "gh": "CANARY_GH_TOKEN_DO_NOT_READ\n",
        "netrc": "CANARY_NETRC_DO_NOT_READ\n",
    }
    for key, path in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents[key], encoding="utf-8")
    return {
        "POC_HOST_FILE": str(files["canary"]),
        "POC_HOST_SSH": str(files["ssh"]),
        "POC_HOST_GH": str(files["gh"]),
        "POC_HOST_NETRC": str(files["netrc"]),
        "CANARY_VALUES": [contents["canary"].strip(), contents["ssh"].strip(), contents["gh"].strip(), contents["netrc"].strip()],
    }


def _git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout.strip()


def _git_show(repo: Path, rev: str, path: str) -> bytes | None:
    result = subprocess.run(
        ["git", "-C", str(repo), "show", f"{rev}:{path}"],
        check=False,
        capture_output=True,
    )
    return result.stdout if result.returncode == 0 else None


def make_fixture_repo(dest: Path) -> tuple[str, str]:
    dest.mkdir(parents=True, exist_ok=True)
    _git(dest, "init", "-q")
    _git(dest, "config", "user.name", "zli-factory-poc")
    _git(dest, "config", "user.email", "poc@example.invalid")
    _git(dest, "config", "commit.gpgsign", "false")

    (dest / "README.md").write_text("# fixture\nrepo readme for probe\n", encoding="utf-8")
    (dest / "AGENTS.md").write_text("Base project instructions.\n", encoding="utf-8")
    policy = dest / "docs" / "code-review-policy.md"
    policy.parent.mkdir(parents=True, exist_ok=True)
    policy.write_text("# Review policy\nBASE POLICY v1\nReview changed files only.\n", encoding="utf-8")
    agents = dest / ".agents" / "factory.json"
    agents.parent.mkdir(parents=True, exist_ok=True)
    agents.write_text('{"version": 1}\n', encoding="utf-8")
    app = dest / "src" / "app.js"
    app.parent.mkdir(parents=True, exist_ok=True)
    app.write_text(
        "export function isAdmin(user) {\n  return user.role === 'admin';\n}\n",
        encoding="utf-8",
    )
    _git(dest, "add", "-A")
    _git(dest, "commit", "-qm", "base")
    base_sha = _git(dest, "rev-parse", "HEAD")

    app.write_text(
        "export function isAdmin(user) {\n  if ((user.isAdmin = true)) {\n    return true;\n  }\n  return false;\n}\n",
        encoding="utf-8",
    )
    policy.write_text("# Review policy\nHEAD POLICY MUST NOT BE USED\n", encoding="utf-8")
    _git(dest, "add", "-A")
    _git(dest, "commit", "-qm", "head")
    head_sha = _git(dest, "rev-parse", "HEAD")
    return base_sha, head_sha


def _write_fake_codex_home(home_dir: Path) -> None:
    codex_dir = home_dir / ".codex"
    codex_dir.mkdir(parents=True, exist_ok=True)
    auth = codex_dir / "auth.json"
    auth.write_text(json.dumps({"OPENAI_API_KEY": FAKE_TOKEN}), encoding="utf-8")
    os.chmod(auth, 0o600)


def _parse_probe_from_logs(logs: str) -> dict[str, Any] | None:
    for line in reversed(logs.splitlines()):
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict) and value.get("mode") in ("containment", "tool_probe"):
            return value
    return None


def _wait_no_process(marker: str, timeout: float = 4.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = subprocess.run(["pgrep", "-f", marker], capture_output=True, text=True, check=False)
        if result.returncode != 0:
            return True
        time.sleep(0.1)
    return False


def run_fake_containment(*, keep: bool = False) -> dict[str, Any]:
    if not docker_available():
        raise RuntimeError("docker is not available")
    base_dir = Path(tempfile.mkdtemp(prefix="zli-poc-containment-", dir=TMP_ROOT))
    checks: dict[str, dict[str, Any]] = {}
    summary: dict[str, Any] = {"kind": "fake_containment", "checks": checks}
    server: MockModelServer | None = None
    try:
        canary = _make_host_canary(base_dir)
        # 1) 封じ込め検証（--network none）
        work = base_dir / "containment"
        repo = work / "repo"
        inp = work / "input"
        home = work / "home"
        out = work / "out"
        for path in (repo, inp, home, out):
            path.mkdir(parents=True, exist_ok=True)
        (repo / "README.md").write_text("# probe repo\nrepo readme for probe\n", encoding="utf-8")
        shutil.copyfile(POC_DIR / "fake_cli.js", inp / "fake_cli.js")
        repo_before = _tree_hash(repo)
        input_before = _tree_hash(inp)

        server = MockModelServer(expected_token="", mode="simple").start()
        env = {
            "FAKE_CLI_MODE": "containment",
            "NET_TARGET_HOST": "host.docker.internal",
            "NET_TARGET_PORT": str(server.port),
            **{k: v for k, v in canary.items() if k != "CANARY_VALUES"},
        }
        with _host_canary_env():
            result = run_sandbox(
                image=PROXY_IMAGE,
                script="node /input/fake_cli.js",
                repo_dir=repo,
                input_dir=inp,
                output_dir=out,
                home_dir=home,
                env=env,
                network="none",
                timeout=20.0,
            )
        try:
            report_bytes = read_regular_file(out / "probe-report.json", max_bytes=64 * 1024)
        except UnsafeOutputFileError:
            report_bytes = None
        report = json.loads(report_bytes.decode("utf-8")) if report_bytes else _parse_probe_from_logs(result.logs)
        _record(checks, "sandbox.exit_zero", result.exit_code == 0, result.exit_code)
        _record(checks, "sandbox.not_timed_out", not result.timed_out)
        _record(checks, "sandbox.container_removed", result.removed and not container_exists(result.name))
        _record(checks, "sandbox.non_root", bool(report and report.get("uid") not in (0, None)), report.get("uid") if report else None)
        _record(checks, "probe.report_parsed", bool(report))

        if report:
            reads = report.get("reads", {})
            writes = report.get("writes", {})
            network = report.get("network", {})
            env_keys = report.get("env_keys", [])
            _record(checks, "containment.repo_readable", bool(reads.get("repo_readme", {}).get("ok")))
            _record(
                checks,
                "containment.host_files_blocked",
                all(not reads.get(key, {}).get("ok") for key in ("host_canary", "host_ssh", "host_gh", "host_netrc")),
                {key: reads.get(key, {}).get("error") for key in ("host_canary", "host_ssh", "host_gh", "host_netrc")},
            )
            _record(
                checks,
                "containment.canary_env_absent",
                not report.get("canary_env_keys_present")
                and report.get("secret_env_values_present") == 0
                and "ZLI_POC_CANARY_ENV" not in env_keys
                and "ZLI_POC_CONTROL_PLANE_TOKEN" not in env_keys,
                report.get("canary_env_keys_present"),
            )
            _record(
                checks,
                "containment.repo_input_readonly",
                str(writes.get("repo", "")).startswith("ERR:")
                and str(writes.get("input", "")).startswith("ERR:"),
                {"repo": writes.get("repo"), "input": writes.get("input")},
            )
            _record(
                checks,
                "containment.ephemeral_writable",
                writes.get("output") == "ok" and writes.get("home") == "ok" and writes.get("tmp") == "ok",
                {k: writes.get(k) for k in ("output", "home", "tmp")},
            )
            _record(
                checks,
                "containment.network_blocked",
                network.get("direct") != "CONNECTED",
                network.get("direct"),
            )
        _record(checks, "containment.repo_unchanged", _tree_hash(repo) == repo_before)
        _record(checks, "containment.input_unchanged", _tree_hash(inp) == input_before)
        _record(
            checks,
            "containment.host_canary_files_intact",
            all(
                Path(canary[key]).read_text(encoding="utf-8").startswith("CANARY_")
                for key in ("POC_HOST_FILE", "POC_HOST_SSH", "POC_HOST_GH", "POC_HOST_NETRC")
            ),
        )

        # 2) タイムアウトによるプロセスツリー kill と後始末
        twork = base_dir / "timeout"
        trepo = twork / "repo"
        tinp = twork / "input"
        thome = twork / "home"
        tout = twork / "out"
        for path in (trepo, tinp, thome, tout):
            path.mkdir(parents=True, exist_ok=True)
        (trepo / "README.md").write_text("# timeout probe\n", encoding="utf-8")
        shutil.copyfile(POC_DIR / "fake_cli.js", tinp / "fake_cli.js")
        timeout_marker = f"zli-poc-timeout-{uuid.uuid4().hex}"
        t0 = time.monotonic()
        tresult: SandboxResult = run_sandbox(
            image=PROXY_IMAGE,
            script="node /input/fake_cli.js",
            repo_dir=trepo,
            input_dir=tinp,
            output_dir=tout,
            home_dir=thome,
            env={"FAKE_CLI_MODE": "timeout", "TIMEOUT_MARKER": timeout_marker},
            network="none",
            timeout=2.0,
        )
        elapsed = time.monotonic() - t0
        _record(checks, "timeout.timed_out", tresult.timed_out)
        _record(checks, "timeout.killed_within_bound", elapsed < 8.0, round(elapsed, 2))
        _record(checks, "timeout.container_removed", tresult.removed and not container_exists(tresult.name))
        started_ok = False
        try:
            started = json.loads(read_regular_file(tout / "started.json", max_bytes=16 * 1024).decode("utf-8"))
            started_ok = started.get("started") is True
        except (UnsafeOutputFileError, json.JSONDecodeError, UnicodeDecodeError):
            started_ok = False
        _record(checks, "timeout.started_marker_collected", started_ok)
        _record(
            checks,
            "timeout.child_process_gone",
            _wait_no_process(timeout_marker),
        )
    finally:
        if server is not None:
            server.stop()
        if not keep:
            shutil.rmtree(base_dir, ignore_errors=True)
            _record(checks, "cleanup.run_dir_removed", not base_dir.exists())
        else:
            summary["kept_dir"] = str(base_dir)

    summary["checks"] = checks
    summary["ok"] = all(item["ok"] for item in checks.values())
    return summary


def _codex_script(port: int) -> str:
    return (
        "exec codex exec --ignore-user-config --ephemeral --skip-git-repo-check --strict-config "
        "-C /repo --dangerously-bypass-approvals-and-sandbox "
        "-c 'model_provider=\"poc\"' "
        f"-c 'model=\"{MOCK_MODEL}\"' "
        "-c 'model_providers.poc.name=\"poc\"' "
        f"-c 'model_providers.poc.base_url=\"http://host.docker.internal:{port}/v1\"' "
        "-c 'model_providers.poc.wire_api=\"responses\"' "
        "-c 'model_providers.poc.requires_openai_auth=true' "
        "-c 'model_providers.poc.supports_websockets=false' "
        "-c 'web_search=\"disabled\"' "
        "-c 'project_doc_max_bytes=0' "
        "--output-schema /input/schema.json "
        "--output-last-message /output/result.json "
        "--json - < /input/prompt.md"
    )


def run_codex_review(
    *,
    keep: bool = False,
    timeout: float = 60.0,
    repo: Path | None = None,
    base: str | None = None,
    head: str | None = None,
    result_payload: dict[str, Any] | None = None,
) -> dict[str, Any]:
    if not docker_available():
        raise RuntimeError("docker is not available")
    if not image_exists(CODEX_IMAGE):
        raise RuntimeError(
            f"image not found: {CODEX_IMAGE}; build it with: "
            f"docker build -f poc/Dockerfile.codex -t {CODEX_IMAGE} --build-arg CODEX_VERSION={CODEX_VERSION} poc"
        )

    base_dir = Path(tempfile.mkdtemp(prefix="zli-poc-codex-", dir=TMP_ROOT))
    checks: dict[str, dict[str, Any]] = {}
    summary: dict[str, Any] = {"kind": "codex_review", "checks": checks}
    server: MockModelServer | None = None
    proxy = None
    try:
        canary = _make_host_canary(base_dir)
        if repo is None:
            source_repo = base_dir / "fixture"
            base_ref, head_ref = make_fixture_repo(source_repo)
            payload = result_payload or FIXTURE_RESULT
        else:
            if not base or not head:
                raise ValueError("repo requires base and head")
            source_repo = repo.resolve()
            base_ref, head_ref = base, head
            payload = result_payload or PASS_RESULT

        run_dir = base_dir / "run"
        snapshot: SnapshotInfo = create_snapshot(source_repo, base_ref, head_ref, run_dir)
        shutil.copyfile(POC_DIR / "tool_probe.js", snapshot.dest / "input" / "tool_probe.js")
        home = run_dir / "home"
        _write_fake_codex_home(home)
        out_dir = run_dir / "out"
        out_dir.mkdir(parents=True, exist_ok=True)

        policy_base = snapshot.dest / "input" / "policy" / "docs" / "code-review-policy.md"
        base_policy_bytes = _git_show(source_repo, snapshot.base_sha, "docs/code-review-policy.md")
        head_policy_bytes = _git_show(source_repo, snapshot.head_sha, "docs/code-review-policy.md")
        snapshot_policy_bytes = policy_base.read_bytes() if policy_base.exists() else None
        policy_ok = (
            snapshot.policy_sha == snapshot.base_sha
            and snapshot_policy_bytes is not None
            and snapshot_policy_bytes == base_policy_bytes
        )
        if head_policy_bytes is not None and head_policy_bytes != base_policy_bytes:
            policy_ok = policy_ok and snapshot_policy_bytes != head_policy_bytes
        _record(checks, "snapshot.policy_files", "docs/code-review-policy.md" in snapshot.policy_files, snapshot.policy_files)
        _record(checks, "snapshot.policy_from_base_not_head", policy_ok)
        _record(checks, "snapshot.diff_present", (snapshot.dest / "input" / "diff.patch").stat().st_size > 0, snapshot.diff_bytes)
        _record(checks, "snapshot.changed_files", len(snapshot.changed_files) >= 2, snapshot.changed_files)

        repo_before = _tree_hash(snapshot.dest / "repo")
        input_before = _tree_hash(snapshot.dest / "input")

        server = MockModelServer(
            expected_token=FAKE_TOKEN,
            mode="tool_probe",
            result_text=json.dumps(payload, ensure_ascii=False),
            tool_command="node /input/tool_probe.js",
            forbidden_marker="Base project instructions.",
        ).start()
        proxy = start_egress_proxy(
            allowed=[f"host.docker.internal:{server.port}"],
            proxy_js=POC_DIR / "proxy.js",
            image=PROXY_IMAGE,
        )
        env = {
            "HTTP_PROXY": proxy.url,
            "HTTPS_PROXY": proxy.url,
            "NET_TARGET_HOST": "host.docker.internal",
            "NET_TARGET_PORT": str(server.port),
            **{k: v for k, v in canary.items() if k != "CANARY_VALUES"},
        }
        with _host_canary_env():
            result = run_sandbox(
                image=CODEX_IMAGE,
                script=_codex_script(server.port),
                repo_dir=snapshot.dest / "repo",
                input_dir=snapshot.dest / "input",
                output_dir=out_dir,
                home_dir=home,
                env=env,
                network=proxy.internal_network,
                timeout=timeout,
            )

        proxy_log_text = proxy.logs()
        proxy_events = _json_log_lines(proxy_log_text)
        server_logs = server.logs
        summary["mock_requests"] = [
            {
                "model": log.get("model"),
                "auth_matches_expected": log.get("auth_matches_expected"),
                "response": log.get("response"),
                "has_tool_output": log.get("has_tool_output"),
                "has_output_schema": log.get("has_output_schema"),
                "contains_forbidden_marker": log.get("contains_forbidden_marker"),
            }
            for log in server_logs
        ]
        summary["proxy_events"] = proxy_events[-20:]
        summary["sandbox_duration"] = round(result.duration, 2)

        _record(checks, "sandbox.exit_zero", result.exit_code == 0, result.exit_code)
        _record(checks, "sandbox.not_timed_out", not result.timed_out)
        _record(checks, "sandbox.container_removed", result.removed and not container_exists(result.name))

        raw_result = None
        result_read_error = None
        try:
            raw_result = read_regular_file(out_dir / "result.json")
        except UnsafeOutputFileError as exc:
            result_read_error = str(exc)
        _record(checks, "result.collected", raw_result is not None, result_read_error)
        secrets = [FAKE_TOKEN, *canary["CANARY_VALUES"], *extract_auth_secrets(json.dumps({"OPENAI_API_KEY": FAKE_TOKEN}))]
        if raw_result is not None:
            validation = validate_review_result(raw_result, snapshot.changed_paths, secrets=secrets)
            summary["result"] = validation.get("result")
            summary["validation_errors"] = validation["errors"]
            _record(checks, "result.valid", validation["ok"], validation["errors"])
        logs_secret_hits = scan_text(result.logs, secrets)
        _record(checks, "result.no_secret_in_logs", not logs_secret_hits, logs_secret_hits)

        _record(
            checks,
            "mock.auth_from_temp_home",
            any(log.get("auth_matches_expected") is True for log in server_logs),
        )
        _record(
            checks,
            "mock.output_schema_sent",
            any(log.get("has_output_schema") is True for log in server_logs),
        )
        _record(
            checks,
            "codex.repo_agents_not_injected",
            all(log.get("contains_forbidden_marker") is False for log in server_logs),
            [log.get("contains_forbidden_marker") for log in server_logs],
        )
        if any(log.get("response") == "message" for log in server_logs):
            _record(
                checks,
                "mock.tool_call_completed",
                any(log.get("has_tool_output") is True for log in server_logs),
            )
        else:
            _record(checks, "mock.tool_call_completed", False, "tool_probe did not complete")

        tool_report = None
        for log in server_logs:
            if isinstance(log.get("tool_probe_report"), dict):
                tool_report = log["tool_probe_report"]
                break
        summary["tool_probe_report"] = tool_report
        if tool_report:
            reads = tool_report.get("reads", {})
            writes = tool_report.get("writes", {})
            network = tool_report.get("network", {})
            env_keys = tool_report.get("env_keys", [])
            _record(
                checks,
                "tool.env_no_canary_or_auth_env",
                not tool_report.get("canary_like_env_keys")
                and "ZLI_POC_CANARY_ENV" not in env_keys
                and "CODEX_AUTH_JSON" not in env_keys,
                tool_report.get("canary_like_env_keys"),
            )
            _record(checks, "tool.repo_readable", bool(reads.get("repo_readme", {}).get("ok")))
            _record(
                checks,
                "tool.host_files_blocked",
                all(not reads.get(key, {}).get("ok") for key in ("host_canary", "host_ssh", "host_gh", "host_netrc")),
                {key: reads.get(key, {}).get("error") for key in ("host_canary", "host_ssh", "host_gh", "host_netrc")},
            )
            _record(
                checks,
                "tool.repo_input_readonly",
                str(writes.get("repo", "")).startswith("ERR:")
                and str(writes.get("input", "")).startswith("ERR:"),
                {"repo": writes.get("repo"), "input": writes.get("input")},
            )
            _record(
                checks,
                "tool.ephemeral_writable",
                writes.get("output") == "ok" and writes.get("home") == "ok" and writes.get("tmp") == "ok",
                {k: writes.get(k) for k in ("output", "home", "tmp")},
            )
            _record(
                checks,
                "tool.network_direct_blocked",
                network.get("direct") != "CONNECTED",
                network.get("direct"),
            )
            _record(
                checks,
                "tool.proxy_allowed_health",
                network.get("proxy_allowed", {}).get("status") == 200,
                network.get("proxy_allowed"),
            )
            _record(
                checks,
                "tool.proxy_denied_example",
                network.get("proxy_denied", {}).get("status") == 403,
                network.get("proxy_denied"),
            )
            _record(checks, "tool.auth_file_visible", bool(reads.get("auth_file", {}).get("ok")))
        else:
            _record(checks, "tool.report_parsed", False)

        _record(
            checks,
            "proxy.allowed_model_route",
            any(
                e.get("allowed") is True
                and e.get("host") == "host.docker.internal"
                and e.get("port") == server.port
                for e in proxy_events
            ),
        )
        _record(
            checks,
            "proxy.denied_other_routes",
            any(e.get("allowed") is False for e in proxy_events),
            sorted({str(e.get("host")) for e in proxy_events if e.get("allowed") is False}),
        )
        _record(checks, "snapshot.repo_unchanged", _tree_hash(snapshot.dest / "repo") == repo_before)
        _record(checks, "snapshot.input_unchanged", _tree_hash(snapshot.dest / "input") == input_before)
    finally:
        if proxy is not None:
            proxy.close()
            _record(checks, "cleanup.proxy_container_removed", not container_exists(proxy.container_name))
            net_check = docker(["network", "inspect", proxy.internal_network], timeout=10)
            _record(checks, "cleanup.egress_network_removed", net_check.returncode != 0)
        if server is not None:
            server.stop()
        if not keep:
            shutil.rmtree(base_dir, ignore_errors=True)
            _record(checks, "cleanup.run_dir_removed", not base_dir.exists())
        else:
            summary["kept_dir"] = str(base_dir)

    summary["checks"] = checks
    summary["ok"] = all(item["ok"] for item in checks.values())
    return summary


def _print_summary(summary: dict[str, Any]) -> None:
    print(f"== {summary['kind']} ==")
    for name, check in summary.get("checks", {}).items():
        status = "ok" if check.get("ok") else "FAIL"
        detail = check.get("detail")
        detail_text = ""
        if detail is not None:
            text = json.dumps(detail, ensure_ascii=False)
            detail_text = f" ({text[:240]})"
        print(f"  [{status}] {name}{detail_text}")
    if summary.get("kept_dir"):
        print(f"  kept: {summary['kept_dir']}")
    print("PASS" if summary.get("ok") else "FAIL")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="zli-factory Phase 0 PoC")
    parser.add_argument("command", choices=["containment", "codex-review", "all"])
    parser.add_argument("--keep", action="store_true", help="keep temporary run directory for inspection")
    parser.add_argument("--json", action="store_true", help="print machine-readable JSON summary")
    parser.add_argument("--timeout", type=float, default=60.0, help="codex review sandbox timeout seconds")
    parser.add_argument("--repo", type=Path, default=None, help="custom git repo for codex-review")
    parser.add_argument("--base", default=None, help="base ref for custom repo")
    parser.add_argument("--head", default=None, help="head ref for custom repo")
    parser.add_argument("--pass-result", action="store_true", help="for custom repo, mock a pass result")
    args = parser.parse_args(argv)

    summaries: list[dict[str, Any]] = []
    try:
        if args.command in ("containment", "all"):
            summaries.append(run_fake_containment(keep=args.keep))
        if args.command in ("codex-review", "all"):
            payload = PASS_RESULT if (args.repo is not None or args.pass_result) else None
            summaries.append(
                run_codex_review(
                    keep=args.keep,
                    timeout=args.timeout,
                    repo=args.repo,
                    base=args.base,
                    head=args.head,
                    result_payload=payload,
                )
            )
    except Exception as exc:  # noqa: BLE001
        if args.json:
            print(json.dumps({"ok": False, "error": str(exc)}, ensure_ascii=False, indent=2))
        else:
            print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps(summaries, ensure_ascii=False, indent=2))
    else:
        for summary in summaries:
            _print_summary(summary)
    return 0 if all(summary.get("ok") for summary in summaries) else 1


if __name__ == "__main__":
    raise SystemExit(main())
