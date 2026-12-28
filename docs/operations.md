# 常駐運用ガイド

日付: 2026-12-28
対象: 常駐ワーカー（ビルダー / レビュアー）と制御盤を運用するオペレーター

## 常駐ワーカーの上限

- ワーカー登録時に `max_concurrent` と `max_tasks_per_day` を指定する。未指定時の既定値は並列 1、日次 5 件
- 常駐ビルダーと常駐レビュアーは別々のワーカーとして登録し、独立レビューのため別 owner にする
- 推奨値の目安:
  - `max_concurrent`: 1（1 台のハーネスで複数タスクを同時に進めない）
  - `max_tasks_per_day`: 20〜40（常駐で 1 日中動かす場合の目安。最初は 20 程度から始め、処理時間・失敗率・利用枠を見て調整する）
  - 短時間だけ動かす場合や利用枠を抑えたい場合は 10 以下でもよい
- 日次カウントは UTC 日付基準でリセットされる。UTC 00:00 は JST 09:00 なので、JST の午前中に上限へ達しやすい運用では上限を早めに見直す
- ワーカーを止めたいときは `paused` を使う。`max_tasks_per_day: 0` や `max_concurrent: 0` はタスクを取得しない設定になる

## ワーカーの確認と変更

管理 API は `Authorization: Bearer <admin token>` を要求する。トークンの値は設定ファイルに置き、ドキュメントやログに書かない。

- 登録: `POST /api/admin/workers`
  - 入力例: `{"name":"builder","token":"<worker token>","max_concurrent":1,"max_tasks_per_day":30}`
  - 応答の `worker_id` を以後の操作に使う
- 一覧: `GET /api/admin/workers`
  - 各ワーカーの `worker_id`、`name`、`paused`、`max_concurrent`、`max_tasks_per_day`、`daily_tasks`、`daily_reset_at`、`active_tasks`、`active_task_ids`、`daily_limit_reached`、`concurrent_limit_reached`、`limit_blocked`、`wait_blocked_reason`、`queued_tasks`、`queued_tasks_waiting_for_limit` を返す
- 個別取得: `GET /api/admin/workers/{worker_id}`
- 上限・日次カウント・停止状態の変更: `PATCH /api/admin/workers/{worker_id}`
  - 上限変更の例: `{"max_tasks_per_day":40}`
  - 並列上限の例: `{"max_concurrent":1}`
  - 日次カウントのリセット: `{"reset_daily_tasks":true}`（`{"reset":true}` でも可）
  - 日次カウントの調整: `{"daily_tasks":0}`（`daily_count` でも可）
  - 停止 / 再開: `{"paused":true}` / `{"paused":false}`
  - 変更は監査イベント（`worker_limits_updated`、`worker_daily_count_reset`、`worker_daily_count_adjusted`、`paused` / `resumed`）に記録される
- 簡易エンドポイント:
  - `POST /api/admin/workers/{worker_id}/limits`
  - `POST /api/admin/workers/{worker_id}/daily-count`（`{"reset":true}` または `{"daily_tasks":N}`）
- キュー状態: `GET /api/admin/queue`
  - キュー内の各タスクについて、取得可能なら `waiting_reason: null`、上限待ちなら `worker_daily_limit` / `worker_concurrent_limit` / `worker_limits`、停止中なら `all_workers_paused`、対象ワーカーがいなければ `no_eligible_worker` を返す
  - `detail` に該当ワーカーの日次カウントや並列使用状況を表示する

## 評価・計測（メトリクス）

常駐運用の評価のため、build・plan・review・auto-merge・fix round・キュー・ワーカーの状態を集計したレポートを取得できる。

- 管理 API: `GET /api/admin/metrics`
  - 認証は他の管理 API と同じく `Authorization: Bearer <admin token>` を使う
  - 任意の `repo` クエリ（例: `GET /api/admin/metrics?repo=Zli-UoA%2Fzoo2`）で対象リポジトリに絞る。省略時は全リポジトリ
  - `repo` 指定時は build / plan / review / queue / 監査イベントをそのリポジトリのタスクに絞る。ワーカーの状態はリポジトリに紐づかないため制御盤全体の値を返す
- CLI: `zli-factory admin metrics`
  - 例: `zli-factory admin metrics --admin-token <admin token> --repo Zli-UoA/zoo2 --json`
  - `--server` を省略すると `login` 済みの server を使う
  - `--json` を付けると機械可読な JSON を出力する

取得できる項目の概要:

- `builds`: build の総数とステータス内訳（`merged` / `escalated` / `pr_created` / `pr_updated` / `queued` / `running` / `failed` / `cancelled`）、fix round の合計と fix タスク数
- `plans`: plan の総数とステータス内訳（`auto_approved` / `awaiting_human` / `running` / `queued` / `failed` / `cancelled`）
- `reviews`: 投稿済み review の総数と verdict 内訳（`pass` / `changes_required` / `needs_human` / `abstain`）、最初と最後の投稿時刻
- `auto_merge`: build outcome から集計した auto-merge の成否（`merged` / `escalated` / 判定待ち / その他）
- `queue`: キューの `queued` / `running`、上限待ち件数、待機理由ごとの件数
- `workers`: ワーカー数、実行中タスクを持つワーカー数と active タスク数、一時停止中、日次・並列上限で待機中のワーカー数
- `audit_events` / `audit_event_kinds`: 監査イベントの件数と種別内訳、最初と最後のイベント時刻（`repo` 指定時はそのリポジトリのタスクに紐づくイベント）

## ワーカー側の status とログ

- CLI の `status`（および `login` / `pause` / `resume`）は自分の上限、当日カウント、`daily_reset_at`、実行中タスク ID、上限到達フラグ、待機理由、上限待ちのキュー件数を表示する
- 制御盤の auto-merge 定期ログは、レビューが未記録のときに該当 review タスクがキューで待機している場合、その待機理由（例: `worker_daily_limit` と各ワーカーの当日カウント）を `reasons` に含める
- 上限で待機しているだけのときは、制御盤の状態を確認し、必要なら上限を上げるか日次カウントを調整する。ワーカーの lease やタスクの整合を壊す操作は行わない

## 制御盤の常駐設定

- 制御盤は `zli-factory-control-plane serve` で起動し、状態 DB、GitHub App、Webhook シークレットファイル、admin トークンファイル、定期処理の各間隔を指定する
- シークレットはファイルから読み、リポジトリやドキュメントに値を置かない
- 定期的な Issue ポーリングと auto-merge 判定を有効にするため、対象リポジトリを `--sweep-repo` に指定する
- `--issue-poll-interval-seconds`、`--auto-merge-interval-seconds`、`--sweep-interval-seconds` は常駐運用に合わせて調整する（0 で無効）
