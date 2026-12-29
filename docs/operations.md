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
  - 追加で `stalled_tasks`（滞留タスク総数）、`stalled_queued_tasks`、`stalled_running_tasks` を返す。`tasks` の各待機中タスクには `queued_at` / `elapsed_secs` / `stalled` / `lease_expired_count` を含め、`running` に実行中タスクの一覧（`task_id`、`task_kind`、`repo`、`pull_request`、`worker_id`、`started_at`、`lease_expires_at`、`elapsed_secs`、`stalled`、`lease_expired_count`）を返す
  - 持続的な滞留の確認方法:
    - 待機中タスクは `queued_at` から 30 分（`QUEUED_STALL_THRESHOLD_SECS=1800`）以上経過すると `stalled: true` になる。待機理由（上限待ち・停止中・対象ワーカーなしなど）は問わない
    - 実行中タスクは `started_at` から `task_timeout_secs` の半分以上経過すると `stalled: true` になる（既定の `task_timeout_secs=3600` では 30 分。端的に言うと `task_timeout_secs / 2`、最低 1 秒）
    - キュー投入・release・lease 切れによる再投入で `queued_at` を更新し、実行開始（claim）で `started_at` を記録する。lease 切れで再投入されたタスクは `lease_expired_count` が増え、監査イベント `lease_expired` が残る
    - 滞留検知はキュー状態取得（管理 API / メトリクス経由を含む）と auto-merge の周期処理で行い、同じタスクが同じ状態（`queued` / `running`）で滞留している間は監査イベント `task_stalled` を繰り返し記録しない。滞留が解消した後に再び滞留した場合や、待機中から実行中へ状態が変わった場合は改めて記録する
    - 旧状態のタスクで `queued_at` / `started_at` がない場合は経過時間 0 として扱い、誤って滞留扱いにしない

## フィードバック受付

メンバーは CLI または制御盤 API から、バグ報告・改善要望・質問などのフィードバックを対象リポジトリへ送信できる。

- CLI: `zli-factory feedback submit`
  - 例: `zli-factory feedback submit --repo Zli-UoA/zoo2 --category bug --title "ログインできない" --body "再現手順..." --harness opencode --model deepseek-v4.1-flash --json`
  - `--category` は `bug` / `improvement` / `question` / `other`
  - 本文は `--body`、またはファイルから読む `--body-file` のどちらか一方を指定する（両方または両方なしはエラー）
  - `--harness` / `--model` は任意の自己申告
  - 接続先と認証トークンは `login` で保存した設定を使う。`--json` を付けると応答 JSON をそのまま出力する
- API: `POST /api/feedback`
  - 認証は通常のワーカートークン（`Authorization: Bearer <worker token>`）。admin API が無効な構成でも利用できる
  - 入力例: `{"repo":"Zli-UoA/zoo2","category":"bug","title":"ログインできない","body":"再現手順...","harness":"opencode","model":"deepseek-v4.1-flash"}`
  - 応答例: `{"repo":"Zli-UoA/zoo2","issue_number":123,"category":"bug","duplicate":false}`
  - `harness` / `model` は省略可能。空文字は未指定として扱う
- 入力の検証と Secret:
  - タイトルは trim 後 1〜240 文字（Issue タイトルは `[feedback] ` を付けて 256 文字以内）、改行・制御文字を含めない
  - 本文は trim 後 1〜16,000 文字で、改行とタブ以外の制御文字を含めない
  - ハーネス / モデルは 256 文字以内で制御文字を含めない
  - タイトル・本文・ハーネス / モデルに Secret やワーカートークン自体が含まれている場合は拒否し、Secret の値は保存・Issue 投稿・エラー表示に含めない
- Issue の作成と重複:
  - 対象リポジトリに `[feedback] <title>` の Issue を作成する。本文にはフィードバック種別、任意のハーネス / モデル自己申告、重複判定用マーカー、本文を記録する。ワーカートークンやワーカー ID は記録しない
  - 同じリポジトリで同じ内容（カテゴリ・タイトル・本文）の open な Issue が既にある場合は新規作成せず、既存 Issue 番号を `duplicate: true` で返す
  - 同じ内容の Issue が閉じられている場合は再報告できる
  - 重複として既存 Issue を返した送信は件数上限に数えない
- 送信数の上限:
  - ワーカー 1 人あたり 1 日（UTC）5 件
  - リポジトリ 1 件あたり 1 日（UTC）10 件
  - UTC 日付が変わるとリセットされる。上限を超えた送信は拒否される
- トリアージ:
  - 作成されたフィードバック Issue は通常の Issue ポーリング対象になり、base ポリシーで plan が有効なら plan タスクが作成される
  - ただしフィードバック Issue は人間が内容を確認するまで自動承認・自動 build の対象にしない。plan の結果は `awaiting_human` になる
  - 人間が内容を確認し、実装へ進める場合は Issue に `plan: approved` ラベルを付けると build タスクが作成される。要求種別ラベル（`request:consult` / `request:design` / `request:implement`）を付けて `plan: replan` で再計画することもできる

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
- `ci_failures`: auto-merge 判定時に観測した PR head ごとの CI 状態を、`(repo, pull_request, head_sha)` 単位で最新値に集約して重複排除した集計。内訳は `total`、`evaluated`、`success`、`failure`、`pending`、`unknown`、`none`、`failure_rate_bps`
  - 分母 `evaluated` は `success` と `failure` の合計（CI 状態が確定した PR head 数）、分子 `failure` は失敗と確定した PR head 数。`pending` / `unknown` / `none` は分母に含めず、内訳件数だけに数える
  - `failure_rate_bps` は `failure / evaluated * 10000` を切り捨てた整数の basis points（0〜10000）。`evaluated` が 0 のときは 0 を返し、ゼロ除算しない
  - auto-merge 判定時に取得した CI 状態が `unknown` の場合のみ、同じ PR head の既存 review / verify の `ci_state` で補完することがある
- `reverts`: auto-merge で `merged` になった PR を母数にした revert 検出の集計。内訳は `merged`、`reverted`、`revert_rate_bps`
  - 分母 `merged` は auto-merge 成功した一意な PR 数、分子 `reverted` は revert PR と照合できた PR 数。`revert_rate_bps` は `reverted / merged * 10000` を切り捨てた整数の basis points（0〜10000）で、`merged` が 0 のときは 0 を返す
  - 既存の sweep サイクルで最近の closed / merged PR を上限付きで取得し、Revert タイトルや `This reverts commit <sha>` / `Reverts <owner>/<repo>#<n>` を解析して、元 PR の番号または merge SHA（7 文字以上の短縮 SHA を含む）と一致したものだけを永続化する。通常 PR は一致先がない限り数えない
  - 解析結果は元 PR 番号・merge SHA・revert PR 番号などの最小情報だけを保存し、PR のタイトルや本文全体は保存しない。取得失敗・不正レスポンス時は観測をスキップし、既存の sweep や既存の観測値には影響させない。closed / merged PR がページ上限を超える場合は更新日時の新しい順で取得できた範囲だけを解析し、ページ上限超過自体はエラーにしない
  - metrics の参照時は永続化済みの検出結果だけを集計し、Forge / GitHub への追加ネットワーク呼び出しは行わない。検出は sweep 周期に依存するため、次の sweep まで反映が遅れる。また観測ウィンドウ外の revert や Revert 以外の表現（手動修正・cherry-pick 取り消しなど）は検出できないため、revert 率は観測ウィンドウ内の下限値として扱う
- `human_intervention`: 人間介入時間の代理指標。plan が `awaiting_human` になった時刻から、同じ Issue にリンクされた build の `build_task_queued` 時刻までの承認待ち秒数を集計する。内訳は `completed_samples`、`total_wait_secs`、`average_wait_secs`、`max_wait_secs`、`unresolved`、`longest_unresolved_wait_secs`
  - `completed_samples` / `total_wait_secs` / `average_wait_secs` / `max_wait_secs` は完了サンプルの件数、合計、平均（完了サンプル 0 のときは 0）、最大。`auto_approved` の plan や build が作られていない plan は完了サンプルに含めない
  - `unresolved` は build がまだ投入されていない `awaiting_human` の plan 件数、`longest_unresolved_wait_secs` は現在時刻までの最長待ち秒数
  - 同じ Issue に複数の `awaiting_human` plan がある場合（`plan: replan` 後など）は最新の plan だけを対象にする。close や `plan: rejected` になった Issue の `awaiting_human` plan は未解決から除外し、open かつ rejected でなくなれば再び対象に戻す
  - 旧状態で人間承認の記録がない場合は、同じ Issue の build が plan の提示後に投入されていれば完了サンプルとして待ち時間を再構成する。plan より前に投入された build は完了サンプルに数えない
  - これは実際の人間の作業時間や auto-merge escalation 後の対応時間ではなく、plan 承認待ちの時間を代理指標として測ったもの
- `queue`: キューの `queued` / `running`、上限待ち件数、待機理由ごとの件数、`stalled` / `stalled_queued` / `stalled_running` と滞留タスクの詳細 `stalled_tasks`（`task_id`、`task_kind`、`repo`、`pull_request`、`state`、`elapsed_secs`、`waiting_reason`、`worker_id`、`lease_expires_at`、`lease_expired_count`）。`repo` を指定した場合はそのリポジトリのタスクに絞る
- `workers`: ワーカー数、実行中タスクを持つワーカー数と active タスク数、一時停止中、日次・並列上限で待機中のワーカー数
- `audit_events` / `audit_event_kinds`: 監査イベントの件数と種別内訳、最初と最後のイベント時刻（`repo` 指定時はそのリポジトリのタスクに紐づくイベント）

CLI の通常出力では、既存の行を維持したまま `ci_failures:`、`reverts:`、`human_intervention:` の行に上記の内訳と率（basis points）を表示する。`--json` では同じフィールド名の JSON を出力する。

## GitHub API の一時失敗リトライ

- 以下の一時的な失敗を最大 4 試行（初回 + 3 回の再試行）まで再試行する: 送信失敗・接続失敗・タイムアウトなどのネットワークエラー、HTTP 5xx、HTTP 429
- 待ち時間は指数バックオフ（初回 100ms、倍々で上限 2 秒）を使う。HTTP 429 や 5xx に `Retry-After` ヘッダ（秒数）がある場合はその値を尊重し、上限を 10 秒に抑える
- HTTP 4xx（429 を除く）は恒久エラーとして再試行しない
- 再試行するのは、GET / PATCH / PUT / DELETE と、アクセストークン取得の POST、および内容が同一なら同じ SHA になる git object 作成 POST（blobs / trees / commits）に限る
- PR 作成、PR のレビュー / コメント投稿、check-run 作成、issue 作成 / コメント、git ref 作成などの非べき等な POST は、重複作成を避けるため HTTP 5xx を含めて自動再試行しない（1 回だけ試行する）
- エラーメッセージにはトークン、JWT、秘密鍵を含めない。レスポンス本文もそのままエラーに含めない

滞留タスクの確認は `GET /api/admin/queue` と `GET /api/admin/metrics` の `queue`、監査イベント `lease_expired` / `task_stalled` を使う。CLI では `zli-factory admin metrics` の `queue_stalled` と `queue_stalled_task` に表示される。滞留の判定基準は上記「キュー状態」を参照する。

## スナップショットの上限と除外

大きなリポジトリでタスク配布が破綻しないよう、base ポリシーの `snapshot` でタスクの `repo/` スナップショットを制御できる。

```json
{
  "snapshot": {
    "exclude_paths": ["docs/images/**", "**/*.png"],
    "max_file_bytes": 2097152,
    "max_total_bytes": 67108864
  }
}
```

- 既定値は `exclude_paths` が空、`max_file_bytes` が 2 MiB（2097152）、`max_total_bytes` が 64 MiB（67108864）
- `exclude_paths` は glob（`*` は `/` 以外、`**` は `/` を含む）。パスは安全な相対パスとして解釈できない場合はポリシー不正になる。`**/*.lock` はルート直下の `Cargo.lock` には一致しないため、必要なら `*.lock` も併記する
- 除外とサイズ省略は build 作業ツリーと plan 調査スナップショットに適用される。PR の変更ファイルと `.agents/factory.json` などのポリシーファイルは除外対象でもレビュー・検証のためスナップショットに含める（`max_file_bytes` は適用される）
- 展開後の合計サイズが `max_total_bytes` を超える場合、または tarball がダウンロード上限（256 MiB）を超える場合は fail closed でエラーになり、タスクは作成されない。内容はエラーに含まれない
- 事前ゲートと plan の自動承認は `exclude_paths` に一致するパスを許可しない。除外したパスを変更する計画や PR は人間へエスカレーションされる
- `zoo2` のように画像・生成物が多いリポジトリでは、まず `snapshot.exclude_paths` で大きなアセットを除外し、メトリクスや実タスクで `max_total_bytes` 内に収まるか確認する。草案は `drafts/zoo2/.agents/factory.json` を参照
- ポリシーに `snapshot` を書かない既存リポジトリは既定値で動く。明示的に `0` を指定した場合は既定値に戻さず 0 バイト上限として扱う

## 複数リポジトリの運用

- 制御盤の `--sweep-repo` は複数指定できる。Issue ポーリング・auto-merge 判定・スイープは指定したリポジトリごとに実行される
- base ポリシーは各リポジトリの default branch の `.agents/factory.json` から読む。導入初期はリポジトリごとに `agents.build` / `auto_merge.enabled` を小さく始め、`docs/repo-onboarding.md` の段階に従う
- GitHub App は対象リポジトリだけにインストールし、必要権限を最小にする。private リポジトリ（`zoo2-infra` など）はデータがタスクパッケージ経由でメンバーマシンと LLM へ送信され得ることを確認してから有効化する。草案は `drafts/zoo2-infra/.agents/factory.json` を参照
- `GET /api/admin/metrics?repo=<owner>/<repo>` でリポジトリ別の集計を確認できる。フィードバック送信先も対象リポジトリの形式と GitHub App の権限に従う

## 周期ログの重複抑制

- Issue ポーリングの `issue-poll <repo>: plan を実行しません: <reason>` は、同じリポジトリで同じ無効理由が続いている間は出力しない。無効理由が変わったとき、または plan が有効に戻った後に再び無効になったときだけ出力する
- 制御盤の常駐サーバーの定期ログ `issue-poll <repo>: created=<N> task_ids=...` は、作成件数が前回と同じ間は出力しない（`created=0` の周期重複を抑える）
- auto-merge の定期ログは従来どおり PR ごとに直前の判定内容（eligible / merged / reasons）が変わったときだけ出力する

## ワーカー側の status とログ

- CLI の `status`（および `login` / `pause` / `resume`）は自分の上限、当日カウント、`daily_reset_at`、実行中タスク ID、上限到達フラグ、待機理由、上限待ちのキュー件数を表示する
- 制御盤の auto-merge 定期ログは、レビューが未記録のときに該当 review タスクがキューで待機している場合、その待機理由（例: `worker_daily_limit` と各ワーカーの当日カウント）を `reasons` に含める
- 上限で待機しているだけのときは、制御盤の状態を確認し、必要なら上限を上げるか日次カウントを調整する。ワーカーの lease やタスクの整合を壊す操作は行わない

## 制御盤の常駐設定

- 制御盤は `zli-factory-control-plane serve` で起動し、状態 DB、GitHub App、Webhook シークレットファイル、admin トークンファイル、定期処理の各間隔を指定する
- シークレットはファイルから読み、リポジトリやドキュメントに値を置かない
- 定期的な Issue ポーリングと auto-merge 判定を有効にするため、対象リポジトリを `--sweep-repo` に指定する
- `--issue-poll-interval-seconds`、`--auto-merge-interval-seconds`、`--sweep-interval-seconds` は常駐運用に合わせて調整する（0 で無効）
