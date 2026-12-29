# 対象リポジトリ導入ガイド

日付: 2026-12-29
対象: zoo2 / zoo2-infra などへ zli-factory を導入するオペレーターとメンテナー

振る舞い・自律性・安全境界は [product.md](product.md)、常駐ワーカーの上限・管理 API・キュー・メトリクス・滞留確認は [operations.md](operations.md)、信頼境界・推奨運用・残るリスクは [threat-model.md](threat-model.md) を参照する。この文書は導入時に確認・判断する事項だけを扱い、詳細は各文書に委ねる。

## 1. 対象リポジトリ追加前の確認

- **GitHub App のインストール先**: 対象リポジトリだけにインストールし、org 全体や無関係なリポジトリへ広げない。private リポジトリでは、そのリポジトリを App のインストール対象に含めることを管理者と確認する
- **必要権限**: 最小権限にする。目安は Contents（読み取り、PR ブランチ作成・マージに必要な書き込み）、Pull requests（書き込み）、Checks（読み取り・書き込み）、Issues（読み取り・書き込み）、Metadata（読み取り）。管理権限や不要な org 権限は与えない
- **制御盤側の秘密**: GitHub App の秘密鍵、Webhook シークレット、admin トークンはリポジトリ外の秘密ファイルで管理し、`.agents/factory.json` や docs・Issue・ログに書かない
- **デフォルトブランチ**: 制御盤はリポジトリの default branch を base にする。実際の default branch 名と、そこへの変更ルールを確認する
- **必須チェック名**: CI のチェック名を確認し、base ポリシーの `auto_merge.required_checks` に実在するチェック名を設定する（例: `ci`）。`zli-factory/review` の扱いと shadow 期間の有無も確認する
- **保護ブランチと保護パス**: ブランチ保護・必須チェック・merge queue / `automerge-gate` など既存のゲートを確認する。保護パスは組み込みの保護対象に加え、リポジトリ固有の機密・高リスク領域を `protected_paths` に追加する（詳細は [product.md](product.md)「6. 安全と信頼の境界」）
- **private リポジトリの扱い**: 対象リポジトリのデータが制御盤のタスクパッケージ経由でメンバーマシンに配布され、ハーネスの LLM へ送信され得ることを関係者で確認する。評価データ・ログの保存期間と閲覧権限は未決定事項（[roadmap.md](roadmap.md)「未決定事項」）であり、確定事項として扱わない。private データを公開作業ツリーに置かず、Secret をタスクやポリシーに含めない
- **参加者と owner**: 独立レビューのため、build と review を別 owner のワーカーが担当できることを確認する。`workers.allowed_owners` / `allowed_agents` / `allowed_tiers` は参加者と相談して決める

## 2. `.agents/factory.json` の base ポリシー例

`.agents/factory.json` は base ブランチから読み、人間がレビューしてマージする。値は例示であり、実リポジトリのブランチ名・チェック名・保護パスに合わせて調整する。Secret や認証情報の値は書かず、プレースホルダだけを使う。

```json
{
  "version": 1,
  "agents": {
    "review": true,
    "sweep": true,
    "triage": false,
    "plan": true,
    "build": true,
    "fix": true
  },
  "workers": {
    "allowed_owners": [
      "<maintainer-a>",
      "<maintainer-b>"
    ],
    "allowed_agents": [
      "opencode"
    ],
    "allowed_tiers": []
  },
  "protected_paths": [
    "<repo-specific-sensitive-dir>/**"
  ],
  "auto_merge": {
    "enabled": false,
    "allow_paths": [
      "docs/**",
      "tests/**"
    ],
    "allowed_task_types": [
      "docs",
      "tests"
    ],
    "required_checks": [
      "ci",
      "zli-factory/review"
    ]
  },
  "limits": {
    "task_timeout_minutes": 60,
    "max_attempts": 2,
    "max_fix_rounds": 2,
    "max_tasks_per_worker_per_day": 5,
    "max_concurrent_tasks_per_worker": 1,
    "max_changed_files": 10
  },
  "checks": {
    "review": {
      "require_strong_tier": false
    },
    "verify": {
      "required": false
    }
  },
  "snapshot": {
    "exclude_paths": [
      "target/**",
      "node_modules/**",
      "dist/**",
      "coverage/**"
    ],
    "max_file_bytes": 2097152,
    "max_total_bytes": 67108864
  }
}
```

主な項目の意味:

- `agents`: 各レーンを有効にする。最初は `review` と `plan` を中心にし、必要に応じて `build` / `fix` / `sweep` を有効にする。`triage` は未実装の機能を先回りして有効にしない
- `workers`: タスクを取得できるメンバー（owner）、ハーネス種別、tier の許可リスト。空の許可リストの扱いは実装・検証結果に従う
- `protected_paths`: 組み込みの保護パスに追加して常に保護するリポジトリ固有の glob。ポリシーで外せない組み込み分は [product.md](product.md) を参照
- `auto_merge.enabled`: 自律マージと、ポリシー内の計画自動承認の有効化。無効時は人間の承認に回る
- `auto_merge.allow_paths`: 自動マージを許可するパスの glob。保護パスと `snapshot.exclude_paths` に含まれるパスは許可しない
- `auto_merge.allowed_task_types`: 自動マージ対象のタスク種別（例: `docs` / `tests` / `code`）。対象は Issue の `task:*` ラベルで決まる
- `auto_merge.required_checks`: auto-merge に必要な必須チェック名。実在するチェック名と独立レビューの check を設定する
- `limits`: タイムアウト、試行回数、fix round、ワーカーあたりの日次件数・並列数、1 タスクあたりの変更ファイル数上限。小さく始める
- `checks.review`: レビュー条件（例: 強い tier を必須にするか）。`checks.verify.required` を true にすると独立検証タスクと `zli-factory/verify` が auto-merge 条件に加わる
- `snapshot.exclude_paths`: タスクの repo スナップショットから除外する glob（生成物・依存・大きな成果物など）。除外パスは事前ゲートと計画の自動承認で許可されない
- `snapshot.max_file_bytes` / `snapshot.max_total_bytes`: スナップショットに含めるファイル・総量の上限。既定は 2 MiB / 64 MiB。上限超過は fail closed で、推測して続行しない

### 段階的な有効化

1. **計画とレビュー中心**: `agents.review` と `agents.plan` を有効にし、`build` / `fix` は必要なら人間の `plan: approved` 経由に限定する。`auto_merge.enabled` は false にし、計画は Issue コメントで人間が確認する。`checks.verify.required` は false で始めてよい
2. **小さな docs / tests の自動マージ**: 実績を確認したら `auto_merge.enabled` を true にし、`allow_paths` を `docs/**` や `tests/**` などに限定する。`allowed_task_types` は `docs` / `tests` に絞り、`max_changed_files` と変更サイズを小さく保つ。問題があればすぐ無効化できるよう、ポリシー変更は人間が行う
3. **許可範囲・上限の拡大**: 誤マージ・エスカレーション・fix round の傾向を [operations.md](operations.md) のメトリクスで確認してから、許可パス、タスク種別、変更ファイル数、日次件数を段階的に広げる。Secret・認証・暗号・DB マイグレーション・クラスタ・ポリシー / ゲート・保護パスは自動マージに含めない

## 3. Issue ラベルと運用手順

### 要求種別とタスク種別

- `request:consult`: 相談。plan で調査・回答を提示し、自動承認で build タスクを作らない。実装が必要なら人間が判断する
- `request:design`: 設計。plan で設計案を提示し、自動承認で build タスクを作らない
- `request:implement`: 実装依頼。計画が base ポリシーの範囲なら自動承認され得る。要求種別ラベルがない場合も同じ扱い
- `task:code` / `task:docs` / `task:tests`: タスク種別を指定する。複数ある場合の優先や無指定時の既定（`code`）は実装に従う。ここにない種別名を勝手に作らない

### 計画の承認・却下・再計画

- `plan: approved`: **人間だけが付ける**承認ラベル。要求種別にかかわらず build タスクを作成する。AI の verdict や bot の操作を承認として扱わず、自動付与しない
- `plan: rejected`: 却下済みとして扱い、自動 build と plan の自動再投入を行わない。未実行の build タスクはキャンセル対象になる。再開する場合は人間がラベルを外して判断する
- `plan: replan`: 再計画の依頼。未実行の plan / build タスクがないときに新しい plan タスクを 1 回投入し、ラベルを外す。新しい計画は前回の計画を置き換える。却下済みの Issue では自動再計画されない
- `plan: approved` を外す、または Issue を close すると、その Issue の未実行 build タスクはキャンセルされる。作成済みの PR は自動で閉じないため人間が扱う

### 運用の確認

- **メトリクス**: 管理 API `GET /api/admin/metrics` または `zli-factory admin metrics --repo <owner>/<repo>` で build / plan / review / auto_merge / queue / workers を確認する。取得項目と `repo` 絞り込みは [operations.md](operations.md) を参照
- **キューと滞留**: `GET /api/admin/queue` で待機理由、実行中タスク、`stalled_tasks`、`lease_expired_count` を確認する。待機中・実行中の滞留基準、監査イベント `task_stalled` / `lease_expired` の見方は [operations.md](operations.md) に従う
- **上限待ち**: 上限待ちが続く場合はワーカーの状態と日次カウントを確認し、必要なら上限変更・日次カウント調整・`paused` で対応する。lease やタスクの整合を壊す操作はしない
- **escalation**: `needs_human` / `abstain`、許可外パス、保護パス、Secret、fix round 上限、必須チェック未完了、コンフリクト解消不能などは自動マージされず人間へエスカレーションされる。PR の理由・レビュー結果・CI を確認し、人間が修正・close・ラベル変更を判断する
- **reject / replan**: 計画が不適切なら `plan: rejected` を付けて理由をコメントする。方向を変えて再計画したい場合は `plan: replan` を付ける。AI の verdict は参考情報であり、人間の承認の代わりにしない

## 4. zoo2 と zoo2-infra 固有の注意点

### zoo2（大きな公開モノレポ）

- リポジトリが大きいため、`snapshot.exclude_paths` に `target/**`、`node_modules/**`、`dist/**`、ビルド生成物・カバレッジ・大きなバイナリなどを設定し、`snapshot.max_file_bytes` / `snapshot.max_total_bytes` で配布量を抑える。ソースや設定を広く除外しすぎない
- 変更上限は最初に `limits.max_changed_files` を小さく（例: 10 前後）し、`auto_merge.allow_paths` は docs / tests など低リスク領域から始める
- 認証・暗号・E2EE・SQL スキーマ・インフラ設定・署名・設計文書などは `protected_paths` に追加する（例: `backend/src/auth/**`、`backend/src/**/e2ee*`、`backend/sql/**`、`crates/zoo-crypto/**`、`infra/**`、`.sops.yaml`、`flake.nix`、`flake.lock`）。実際の保護対象は最新のリポジトリ構成で確認する
- 公開リポジトリなので、Issue / PR / ログ / 評価データに private 情報や Secret を持ち込まない。既存の必須チェック名（例: CI のジョブ名）とブランチ保護を確認してから `required_checks` に設定する
- `drafts/zoo2/.agents/factory.json` は導入検討用の草案であり、変更対象外かつ正本ではない。実際に使うポリシーは zoo2 の base ブランチで人間がレビューして確定する

### zoo2-infra（private のインフラリポジトリ）

- まず GitHub App のインストールを対象リポジトリだけに限定し、権限を最小化する。Secret はリポジトリ・ポリシー・タスク契約・ログのどこにも置かず、秘密管理は既存の仕組みに委ねる
- **読み取り専用の review / plan から開始する**: `agents.review` と `agents.plan` を有効にし、`agents.build` / `agents.fix` と `auto_merge.enabled` は false にした状態で運用を確認する。build や auto_merge は、人間がポリシーと権限を確認して明示的に承認するまで有効にしない
- クラスタ・Terraform / IaC の状態・秘密鍵・SOPS ファイル・deploy 設定・認証情報・ポリシー / ゲート自身を `protected_paths` に含め、自動変更の対象にしない。保護パスと必須チェック名は repo 外の実設定を確認する
- private データがメンバーのハーネスと LLM へ送信され得るため、参加メンバー、専用ユーザー / 一時 HOME などの推奨運用（[threat-model.md](threat-model.md)）、データ・ログの保存期間と閲覧権限（未決定、[roadmap.md](roadmap.md)）を運用者と確認する
- 既存のブランチ保護・`automerge-gate` / merge queue・必須チェックを迂回しない。確認事項は運用者に委ね、実設定とずれた例をそのまま使わない
