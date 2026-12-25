#!/usr/bin/env python3
"""zoo2 などのマージ済み PR からレビュー評価用のデータを収集する。

Phase 0 のローカルツール。Python 3 標準ライブラリと `gh` CLI だけを使い、
GitHub API は読み取り専用で呼ぶ。生成物は git 管理外（eval/data, eval/.cache）。
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterable

BOT_SUFFIX = "[bot]"
EXTRA_BOT_LOGINS = {"coderabbitai", "coderabbitai[bot]"}
TOOL_VERSION = 1


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_revert_of(title: str, body: str | None) -> list[int]:
    """Revert PR が戻した PR 番号を本文・タイトルから抽出する。"""
    text = f"{title or ''}\n{body or ''}"
    found = {
        int(m)
        for m in re.findall(
            r"(?i)\breverts?\s+(?:[\w.-]+/[\w.-]+)?#(\d+)", text
        )
    }
    # GitHub の Revert ボタンが作るタイトル: Revert "元のタイトル (#123)"
    if not found and re.match(r"(?i)^\s*revert\b", title or ""):
        found = {int(m) for m in re.findall(r"\(#(\d+)\)", title or "")}
    return sorted(found)


def truncate(text: str | None, limit: int) -> tuple[str, bool]:
    if text is None:
        return "", False
    if limit > 0 and len(text) > limit:
        return text[:limit], True
    return text, False


def is_bot_login(login: str) -> bool:
    return login.endswith(BOT_SUFFIX) or login in EXTRA_BOT_LOGINS


def login_of(user: Any) -> str:
    if isinstance(user, dict):
        login = user.get("login")
        if isinstance(login, str) and login:
            return login
    return "ghost"


def select_sample(items: list[dict[str, Any]], mode: str, limit: int) -> list[dict[str, Any]]:
    """マージ日時順の PR 一覧から評価対象を選ぶ。items は merged_at 昇順を想定。"""
    ordered = sorted(items, key=lambda p: (p.get("merged_at") or "", p.get("number", 0)))
    if mode == "latest":
        if limit <= 0:
            raise ValueError("limit must be positive")
        chosen = list(reversed(ordered))[:limit]
        return list(reversed(chosen))  # 出力は昇順に戻す
    if mode == "spread":
        if limit <= 0:
            raise ValueError("limit must be positive")
        n = len(ordered)
        if limit >= n:
            return ordered
        if limit == 1:
            return [ordered[-1]]
        indexes = sorted({round(i * (n - 1) / (limit - 1)) for i in range(limit)})
        return [ordered[i] for i in indexes]
    if mode == "all":
        return ordered
    raise ValueError(f"unknown sample mode: {mode}")


def merge_extra_prs(
    selected: list[dict[str, Any]],
    pool: list[dict[str, Any]],
    extra_numbers: list[int],
) -> list[dict[str, Any]]:
    """選択済み PR に、明示指定された PR（revert・既知バグ修正など）を追加する。"""
    by_number = {int(p["number"]): p for p in pool}
    merged = {int(p["number"]): p for p in selected}
    for number in extra_numbers:
        if number in merged:
            continue
        if number not in by_number:
            raise ValueError(
                f"PR #{number} は指定期間内のマージ済み PR に見つかりません"
            )
        merged[number] = by_number[number]
    return sorted(
        merged.values(),
        key=lambda p: (p.get("merged_at") or "", int(p.get("number", 0))),
    )


def normalize_pr(repo: str, raw: dict[str, Any], body_limit: int) -> dict[str, Any]:
    detail = raw.get("detail") or {}
    number = int(detail.get("number") or raw.get("number") or 0)
    base = detail.get("base") or {}
    head = detail.get("head") or {}
    title = detail.get("title") or ""

    body, body_truncated = truncate(detail.get("body"), body_limit)

    files = []
    for f in raw.get("files") or []:
        files.append(
            {
                "path": f.get("filename"),
                "status": f.get("status"),
                "additions": f.get("additions"),
                "deletions": f.get("deletions"),
                "changes": f.get("changes"),
                "previous_path": f.get("previous_filename"),
            }
        )

    reviewed_shas: set[str] = set()

    reviews = []
    for r in raw.get("reviews") or []:
        r_body, r_truncated = truncate(r.get("body"), body_limit)
        sha = r.get("commit_id")
        if sha:
            reviewed_shas.add(sha)
        reviews.append(
            {
                "user": login_of(r.get("user")),
                "state": r.get("state"),
                "submitted_at": r.get("submitted_at"),
                "commit_id": sha,
                "body": r_body,
                "body_truncated": r_truncated,
                "url": r.get("html_url"),
            }
        )

    review_comments = []
    for c in raw.get("review_comments") or []:
        c_body, c_truncated = truncate(c.get("body"), body_limit)
        sha = c.get("commit_id")
        if sha:
            reviewed_shas.add(sha)
        line = c.get("line")
        if line is None:
            line = c.get("original_line")
        review_comments.append(
            {
                "user": login_of(c.get("user")),
                "path": c.get("path"),
                "line": line,
                "original_line": c.get("original_line"),
                "commit_id": sha,
                "created_at": c.get("created_at"),
                "in_reply_to_id": c.get("in_reply_to_id"),
                "body": c_body,
                "body_truncated": c_truncated,
                "url": c.get("html_url"),
            }
        )

    issue_comments = []
    for c in raw.get("issue_comments") or []:
        c_body, c_truncated = truncate(c.get("body"), body_limit)
        issue_comments.append(
            {
                "user": login_of(c.get("user")),
                "created_at": c.get("created_at"),
                "body": c_body,
                "body_truncated": c_truncated,
                "url": c.get("html_url"),
            }
        )

    labels = sorted(
        {
            label.get("name")
            for label in (detail.get("labels") or [])
            if isinstance(label, dict) and label.get("name")
        }
    )

    return {
        "repo": repo,
        "number": number,
        "title": title,
        "url": detail.get("html_url"),
        "author": login_of(detail.get("user")),
        "created_at": detail.get("created_at"),
        "merged_at": detail.get("merged_at"),
        "base_ref": base.get("ref"),
        "base_sha": base.get("sha"),
        "head_sha": head.get("sha"),
        "merge_commit_sha": detail.get("merge_commit_sha"),
        "labels": labels,
        "body": body,
        "body_truncated": body_truncated,
        "files": files,
        "reviews": reviews,
        "review_comments": review_comments,
        "issue_comments": issue_comments,
        "reviewed_shas": sorted(reviewed_shas),
        "revert_of": parse_revert_of(title, detail.get("body")),
        "stats": {
            "changed_files": detail.get("changed_files"),
            "additions": detail.get("additions"),
            "deletions": detail.get("deletions"),
        },
    }


def summarize(records: Iterable[dict[str, Any]], meta: dict[str, Any]) -> dict[str, Any]:
    records = list(records)
    reviewers: dict[str, dict[str, Any]] = {}

    def reviewer(login: str) -> dict[str, Any]:
        if login not in reviewers:
            reviewers[login] = {
                "is_bot": is_bot_login(login),
                "reviews": 0,
                "review_comments": 0,
                "issue_comments": 0,
                "prs": set(),
            }
        return reviewers[login]

    review_states = {"human": {}, "bot": {}}
    human_review_prs: set[int] = set()
    bot_review_prs: set[int] = set()
    human_comment_prs: set[int] = set()
    bot_comment_prs: set[int] = set()
    reverted: list[dict[str, Any]] = []

    for rec in records:
        number = int(rec.get("number") or 0)
        for r in rec.get("reviews") or []:
            login = r.get("user") or "ghost"
            entry = reviewer(login)
            entry["reviews"] += 1
            entry["prs"].add(number)
            cat = "bot" if entry["is_bot"] else "human"
            state = r.get("state") or "UNKNOWN"
            review_states[cat][state] = review_states[cat].get(state, 0) + 1
            if entry["is_bot"]:
                bot_review_prs.add(number)
            else:
                human_review_prs.add(number)

        for c in rec.get("review_comments") or []:
            login = c.get("user") or "ghost"
            entry = reviewer(login)
            entry["review_comments"] += 1
            entry["prs"].add(number)
            if entry["is_bot"]:
                bot_comment_prs.add(number)
            else:
                human_comment_prs.add(number)

        for c in rec.get("issue_comments") or []:
            login = c.get("user") or "ghost"
            entry = reviewer(login)
            entry["issue_comments"] += 1
            entry["prs"].add(number)

        revert_of = rec.get("revert_of") or []
        title = rec.get("title") or ""
        if revert_of or re.match(r"(?i)^\s*revert\b", title):
            reverted.append(
                {"number": number, "title": title, "revert_of": revert_of}
            )

    reviewer_counts = {
        login: {**data, "prs": len(data["prs"])}
        for login, data in sorted(reviewers.items())
    }

    return {
        **meta,
        "pr_count": len(records),
        "reviewers": reviewer_counts,
        "review_states": {
            "human": dict(sorted(review_states["human"].items())),
            "bot": dict(sorted(review_states["bot"].items())),
        },
        "coverage": {
            "prs_with_human_review": len(human_review_prs),
            "prs_with_bot_review": len(bot_review_prs),
            "prs_with_human_inline_comment": len(human_comment_prs),
            "prs_with_bot_inline_comment": len(bot_comment_prs),
            "prs_without_human_review": len(
                {int(r.get("number") or 0) for r in records} - human_review_prs
            ),
        },
        "reverted_prs": reverted,
    }


def run_command(args: list[str], *, retries: int = 3) -> str:
    last_error = ""
    for attempt in range(retries):
        completed = subprocess.run(args, capture_output=True, text=True)
        if completed.returncode == 0:
            return completed.stdout
        last_error = (completed.stderr or completed.stdout or "").strip()
        # 一時的な失敗だけ再試行する
        transient = any(
            marker in last_error
            for marker in ("HTTP 502", "HTTP 503", "HTTP 504", "timed out", "rate limit")
        )
        if not transient or attempt == retries - 1:
            break
        time.sleep(2**attempt)
    raise RuntimeError(f"command failed: {' '.join(args[:4])}...\n{last_error}")


def gh_api_json(path: str) -> Any:
    output = run_command(
        ["gh", "api", "-H", "Accept: application/vnd.github+json", path]
    )
    return json.loads(output)


def gh_api_paginated(path: str) -> list[Any]:
    sep = "&" if "?" in path else "?"
    output = run_command(
        [
            "gh",
            "api",
            "--paginate",
            "--slurp",
            "-H",
            "Accept: application/vnd.github+json",
            f"{path}{sep}per_page=100",
        ]
    )
    pages = json.loads(output)
    if not isinstance(pages, list):
        raise RuntimeError(f"unexpected paginated response for {path}")
    flattened: list[Any] = []
    for page in pages:
        if isinstance(page, list):
            flattened.extend(page)
        else:
            flattened.append(page)
    return flattened


def list_merged_prs(repo: str, since: str, until: str) -> list[dict[str, Any]]:
    query = f"repo:{repo} is:pr is:merged merged:{since}..{until}"
    items: list[dict[str, Any]] = []
    page = 1
    while True:
        response = gh_api_json_search(query, page)
        total = int(response.get("total_count") or 0)
        if total > 1000:
            raise RuntimeError(
                f"検索結果が {total} 件あり Search API の上限 1000 件を超えます。"
                " --since / --until を分割してください。"
            )
        page_items = response.get("items") or []
        items.extend(page_items)
        if len(page_items) < 100:
            break
        page += 1
        if page > 10:
            break
    prs = []
    for item in items:
        pr = item.get("pull_request") or {}
        prs.append(
            {
                "number": int(item["number"]),
                "title": item.get("title") or "",
                "author": login_of(item.get("user")),
                "url": item.get("html_url"),
                "merged_at": pr.get("merged_at"),
            }
        )
    return prs


def gh_api_json_search(query: str, page: int) -> dict[str, Any]:
    output = run_command(
        [
            "gh",
            "api",
            "-X",
            "GET",
            "search/issues",
            "-f",
            f"q={query}",
            "-f",
            "per_page=100",
            "-f",
            f"page={page}",
            "-f",
            "sort=updated",
            "-f",
            "order=desc",
        ]
    )
    return json.loads(output)


def fetch_pr_raw(
    repo: str, number: int, cache_dir: Path, *, refresh: bool = False
) -> dict[str, Any]:
    cache_path = cache_dir / f"pr-{number}.json"
    if cache_path.exists() and not refresh:
        return json.loads(cache_path.read_text(encoding="utf-8"))

    raw = {
        "repo": repo,
        "number": number,
        "fetched_at": utc_now_iso(),
        "detail": gh_api_json(f"repos/{repo}/pulls/{number}"),
        "files": gh_api_paginated(f"repos/{repo}/pulls/{number}/files"),
        "reviews": gh_api_paginated(f"repos/{repo}/pulls/{number}/reviews"),
        "review_comments": gh_api_paginated(
            f"repos/{repo}/pulls/{number}/comments"
        ),
        "issue_comments": gh_api_paginated(
            f"repos/{repo}/issues/{number}/comments"
        ),
    }
    cache_dir.mkdir(parents=True, exist_ok=True)
    tmp_path = cache_path.with_suffix(".json.tmp")
    tmp_path.write_text(
        json.dumps(raw, ensure_ascii=False), encoding="utf-8"
    )
    tmp_path.replace(cache_path)
    return raw


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="マージ済み PR のメタデータとレビューを収集する（読み取り専用）"
    )
    parser.add_argument("--repo", default="Zli-UoA/zoo2")
    parser.add_argument("--since", default="2026-10-01", help="YYYY-MM-DD (UTC)")
    parser.add_argument(
        "--until",
        default=datetime.now(timezone.utc).strftime("%Y-%m-%d"),
        help="YYYY-MM-DD (UTC、この日を含む)",
    )
    parser.add_argument("--limit", type=int, default=100)
    parser.add_argument(
        "--sample", choices=["latest", "spread", "all"], default="latest"
    )
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument("--cache", type=Path, default=None)
    parser.add_argument(
        "--body-limit",
        type=int,
        default=4000,
        help="本文・コメントの最大文字数。0 は無制限",
    )
    parser.add_argument(
        "--include-pr",
        type=int,
        action="append",
        default=[],
        help="サンプルに含まれない PR を追加で含める（revert や既知バグ修正など）",
    )
    parser.add_argument(
        "--refresh", action="store_true", help="キャッシュを無視して再取得する"
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    slug = args.repo.replace("/", "__")
    out_dir = args.out or Path(f"eval/data/{slug}-{args.since}_{args.until}")
    cache_dir = args.cache or Path(f"eval/.cache/{slug}")

    if args.sample != "all" and args.limit <= 0:
        print("--limit must be positive unless --sample all", file=sys.stderr)
        return 2

    print(f"listing merged PRs: {args.repo} {args.since}..{args.until}", file=sys.stderr)
    all_prs = list_merged_prs(args.repo, args.since, args.until)
    if args.include_pr:
        try:
            selected = merge_extra_prs(
                select_sample(all_prs, args.sample, args.limit),
                all_prs,
                args.include_pr,
            )
        except ValueError as error:
            print(str(error), file=sys.stderr)
            return 2
    else:
        selected = select_sample(all_prs, args.sample, args.limit)
    print(
        f"selected {len(selected)} PRs out of {len(all_prs)} merged in range",
        file=sys.stderr,
    )

    records: list[dict[str, Any]] = []
    for index, pr in enumerate(selected, start=1):
        number = int(pr["number"])
        if index == 1 or index % 10 == 0 or index == len(selected):
            print(f"[{index}/{len(selected)}] PR #{number}", file=sys.stderr)
        raw = fetch_pr_raw(
            args.repo, number, cache_dir, refresh=args.refresh
        )
        records.append(normalize_pr(args.repo, raw, args.body_limit))

    out_dir.mkdir(parents=True, exist_ok=True)
    with (out_dir / "prs.jsonl").open("w", encoding="utf-8") as f:
        for record in records:
            f.write(json.dumps(record, ensure_ascii=False) + "\n")

    generated_at = utc_now_iso()
    meta = {
        "tool_version": TOOL_VERSION,
        "repo": args.repo,
        "since": args.since,
        "until": args.until,
        "sample": args.sample,
        "limit": args.limit,
        "include_pr": args.include_pr,
        "body_limit": args.body_limit,
        "total_merged_in_range": len(all_prs),
        "generated_at": generated_at,
    }
    manifest = {
        **meta,
        "selected_prs": [int(r["number"]) for r in records],
        "outputs": ["prs.jsonl", "summary.json", "manifest.json"],
    }
    summary = summarize(records, meta)

    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    (out_dir / "summary.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {len(records)} records to {out_dir}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
