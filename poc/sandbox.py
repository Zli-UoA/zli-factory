#!/usr/bin/env python3
"""Docker を使ったサンドボックス実行と egress プロキシの PoC 実装。"""

from __future__ import annotations

import os
import subprocess
import time
import uuid
from dataclasses import dataclass
from pathlib import Path


class SandboxError(RuntimeError):
    pass


def _docker_env() -> dict[str, str]:
    """docker CLI に渡す最小の環境変数。ホストの秘密情報は継承しない。"""
    env = {"PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin")}
    for key in ("HOME", "DOCKER_HOST", "DOCKER_CONFIG", "DOCKER_CONTEXT", "XDG_RUNTIME_DIR"):
        value = os.environ.get(key)
        if value:
            env[key] = value
    return env


def docker(args: list[str], *, timeout: float = 30.0) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["docker", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env=_docker_env(),
        check=False,
    )


def docker_available() -> bool:
    try:
        result = docker(["info", "--format", "{{.ServerVersion}}"], timeout=10)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return result.returncode == 0


def image_exists(image: str) -> bool:
    result = docker(["image", "inspect", image], timeout=15)
    return result.returncode == 0


def container_exists(name: str) -> bool:
    return docker(["inspect", name], timeout=10).returncode == 0


@dataclass
class SandboxResult:
    name: str
    exit_code: int | None
    timed_out: bool
    duration: float
    logs: str
    removed: bool = False


def run_sandbox(
    *,
    image: str,
    script: str,
    repo_dir: Path,
    input_dir: Path,
    output_dir: Path,
    home_dir: Path,
    env: dict[str, str] | None = None,
    network: str = "none",
    timeout: float = 30.0,
    name_prefix: str = "zli-poc",
    memory: str = "512m",
    cpus: str = "1",
    pids_limit: int = 128,
    add_host_gateway: bool = True,
) -> SandboxResult:
    """読み取り専用 rootfs・非 root・資源上限つきでコンテナを実行する。

    - repo_dir / input_dir は読み取り専用でマウントする
    - output_dir は専用の一時出力先として書き込み可でマウントする
      （worker は通常ファイルだけを symlink を追わずに読む）
    - home_dir は一時 HOME として読み書き可でマウントする（呼び出し側が後始末する）
    - /tmp はコンテナ内 tmpfs
    - 期限超過時は docker kill でコンテナごと終了し、ログを残して削除する
    """
    repo_dir = repo_dir.resolve()
    input_dir = input_dir.resolve()
    output_dir = output_dir.resolve()
    home_dir = home_dir.resolve()
    if not repo_dir.is_dir() or not input_dir.is_dir():
        raise SandboxError("repo_dir and input_dir must exist")
    output_dir.mkdir(parents=True, exist_ok=True)
    home_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(output_dir, 0o700)
    os.chmod(home_dir, 0o700)

    uid, gid = os.getuid(), os.getgid()
    name = f"{name_prefix}-{uuid.uuid4().hex[:10]}"
    container_env = {
        "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        "HOME": "/home/runner",
        "LANG": "C.UTF-8",
        "TMPDIR": "/tmp",
    }
    if env:
        container_env.update(env)

    args: list[str] = [
        "-d",
        "--name",
        name,
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--network",
        network,
        "--user",
        f"{uid}:{gid}",
        "--pids-limit",
        str(pids_limit),
        "--memory",
        memory,
        "--cpus",
        cpus,
        "--workdir",
        "/repo",
        "--tmpfs",
        f"/tmp:rw,noexec,nosuid,nodev,size=32m,uid={uid},gid={gid},mode=1777",
        "-v",
        f"{repo_dir}:/repo:ro",
        "-v",
        f"{input_dir}:/input:ro",
        "-v",
        f"{output_dir}:/output:rw",
        "-v",
        f"{home_dir}:/home/runner:rw",
        "--entrypoint",
        "/bin/sh",
    ]
    if add_host_gateway:
        args.append("--add-host=host.docker.internal:host-gateway")
    for key, value in container_env.items():
        args.extend(["-e", f"{key}={value}"])
    args.extend([image, "-c", script])

    try:
        start = docker(["run", *args], timeout=30)
    except subprocess.TimeoutExpired as exc:
        raise SandboxError("docker run timed out") from exc
    if start.returncode != 0:
        message = (start.stderr or start.stdout).strip()
        raise SandboxError(f"docker run failed: {message[:1000]}")

    started_at = time.monotonic()
    deadline = started_at + timeout
    timed_out = False
    exit_code: int | None = None

    def inspect_state() -> tuple[str, int | None]:
        info = docker(["inspect", "-f", "{{.State.Status}}|{{.State.ExitCode}}", name], timeout=10)
        if info.returncode != 0:
            return "missing", None
        status, _, raw_code = info.stdout.strip().partition("|")
        code: int | None = None
        if raw_code and raw_code != "<nil>":
            try:
                code = int(raw_code)
            except ValueError:
                code = None
        return status, code

    try:
        while True:
            status, code = inspect_state()
            if status in ("exited", "dead"):
                exit_code = code
                break
            if status == "missing":
                raise SandboxError(f"container {name} disappeared")
            if time.monotonic() >= deadline:
                timed_out = True
                docker(["kill", name], timeout=10)
                kill_deadline = time.monotonic() + 5
                while time.monotonic() < kill_deadline:
                    status, code = inspect_state()
                    if status in ("exited", "dead", "missing"):
                        exit_code = code
                        break
                    time.sleep(0.05)
                break
            time.sleep(0.05)

        duration = time.monotonic() - started_at
        logs_result = docker(["logs", name], timeout=15)
        logs = (logs_result.stdout or "") + (logs_result.stderr or "")
        if len(logs) > 2_000_000:
            logs = logs[-2_000_000:]

        result = SandboxResult(
            name=name,
            exit_code=exit_code,
            timed_out=timed_out,
            duration=duration,
            logs=logs,
        )
        return result
    finally:
        docker(["rm", "-f", name], timeout=15)
        removed = not container_exists(name)
        if "result" in locals():
            result.removed = removed


@dataclass
class EgressProxy:
    internal_network: str
    container_name: str
    proxy_host: str = "egress-proxy"

    @property
    def url(self) -> str:
        return f"http://{self.proxy_host}:8080"

    def logs(self) -> str:
        result = docker(["logs", self.container_name], timeout=10)
        return (result.stdout or "") + (result.stderr or "")

    def close(self) -> None:
        docker(["rm", "-f", self.container_name], timeout=15)
        docker(["network", "rm", self.internal_network], timeout=15)


def start_egress_proxy(
    *,
    allowed: list[str],
    proxy_js: Path,
    image: str = "node:22-bookworm-slim",
    prefix: str = "zli-poc-egress",
) -> EgressProxy:
    """内部ネットワークと、許可先だけを通すプロキシコンテナを起動する。"""
    suffix = uuid.uuid4().hex[:10]
    network = f"{prefix}-net-{suffix}"
    name = f"{prefix}-proxy-{suffix}"
    create = docker(["network", "create", "--internal", network], timeout=20)
    if create.returncode != 0:
        raise SandboxError(f"docker network create failed: {(create.stderr or '').strip()[:500]}")
    started = False
    try:
        run = docker(
            [
                "run",
                "-d",
                "--name",
                name,
                "--network",
                network,
                "--network-alias",
                "egress-proxy",
                "--add-host=host.docker.internal:host-gateway",
                "-e",
                f"ALLOW={','.join(allowed)}",
                "-v",
                f"{proxy_js.resolve()}:/proxy.js:ro",
                image,
                "node",
                "/proxy.js",
            ],
            timeout=30,
        )
        if run.returncode != 0:
            raise SandboxError(f"proxy start failed: {(run.stderr or run.stdout).strip()[:500]}")
        started = True
        deadline = time.monotonic() + 8
        listening = False
        while time.monotonic() < deadline:
            logs = docker(["logs", name], timeout=10)
            if '"type":"listening"' in (logs.stdout or "") + (logs.stderr or ""):
                listening = True
                break
            time.sleep(0.1)
        if not listening:
            raise SandboxError("proxy did not report listening")
        connect = docker(["network", "connect", "bridge", name], timeout=15)
        if connect.returncode != 0:
            raise SandboxError(f"proxy bridge connect failed: {(connect.stderr or '').strip()[:500]}")
        return EgressProxy(internal_network=network, container_name=name)
    except Exception:
        if started:
            docker(["rm", "-f", name], timeout=15)
        docker(["network", "rm", network], timeout=15)
        raise
