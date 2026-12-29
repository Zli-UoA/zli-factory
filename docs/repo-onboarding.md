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
- **参加者と owner**: 独立レビューのため、build と review を別 owner のワーカーが担当できることを確認する。独立レビュー除外は build を担当した `worker_id` 単位で行われる。なお現行実装の `workers.allowed_owners` / `allowed_agents` / `allowed_tiers` は設定として読み込まれるだけで、タスク取得の制限には使われない。登録ワーカーにも owner / agent / tier の属性はないため、これらの許可リストをアクセス制御として当てにしない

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
    "max_fix_rounds": 2,
    "max_changed_files": 10
  },
  "checks": {
    "verify": {
      "required": false
    }
  },
  "snapshot": {
    "exclude_paths": [
      "docs/images/**",
      "**/*.png",
      "**/*.jpg",
      "**/*.jpeg",
      "**/*.gif",
      "**/*.webp",
      "frontend/public/emojibase-data/**",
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

- `agents`: 現行実装が参照するのは `review` / `plan` / `build` の有効・無効だけ。`fix` と `sweep` はデシリアライズされるだけで、false にしても fix タスクの投入や sweep の実行は止まらない（sweep は制御盤の起動設定で制御する）。fix タスクは auto-merge 判定で `changes_required` や必須チェック失敗が起きたときに `limits.max_fix_rounds` の範囲で自動投入される。`triage` は現行実装が参照しないため、先回りして有効にしない
- `workers`: `allowed_owners` / `allowed_agents` / `allowed_tiers` は現行実装では読み込まれるだけで、タスク取得の許可判定には参照されない。タスク取得はワーカー登録時の `max_concurrent` / `max_tasks_per_day` / `paused` と、build を担当した `worker_id` の独立レビュー除外で制御される（[operations.md](operations.md)）
- `protected_paths`: 組み込みの保護パスに追加して常に保護するリポジトリ固有の glob。ポリシーで外せない組み込み分は [product.md](product.md) を参照
- `auto_merge.enabled`: 自律マージと、ポリシー内の計画自動承認の有効化。無効時は人間の承認に回る
- `auto_merge.allow_paths`: 自動マージを許可するパスの glob。保護パスに一致するパスは許可しない
- `auto_merge.allowed_task_types`: 自動マージ対象のタスク種別（例: `docs` / `tests` / `code`）。対象は Issue の `task:*` ラベルで決まる
- `auto_merge.required_checks`: auto-merge に必要な必須チェック名。実在するチェック名と独立レビューの check を設定する
- `limits`: 現行実装が参照するのは `max_changed_files`（1 タスクあたりの変更ファイル数上限）と `max_fix_rounds`（fix タスクの上限）だけ。`task_timeout_minutes` / `max_attempts` / `max_tasks_per_worker_per_day` / `max_concurrent_tasks_per_worker` は定義されているが参照されないため、設定しても上限にはならない。実際の日次・並列上限はワーカー登録時の `max_tasks_per_day` / `max_concurrent`（[operations.md](operations.md)）、タイムアウトは制御盤の起動設定 `task_timeout_secs` で決まる。有効に働く上限は小さく始める
- `checks.verify.required`: true にすると独立検証タスクと `zli-factory/verify` が auto-merge 条件に加わる。`checks.review.require_strong_tier` は現行実装では読み込まれるだけで参照されず、ワーカーの tier 概念もないため、値を変えてもレビュー条件は変わらない
- `snapshot`: タスクの `repo/` スナップショットから除外するパスの glob（`exclude_paths`）とサイズ上限（`max_file_bytes` / `max_total_bytes`）。既定値は `exclude_paths` が空、`max_file_bytes` が 2 MiB（2097152）、`max_total_bytes` が 64 MiB（67108864）。`exclude_paths` は安全な相対パスとして解釈できる glob（`*` は `/` 以外、`**` は `/` を含む）で、`**/*.lock` はルート直下の `Cargo.lock` に一致しないため必要なら `*.lock` も併記する。明示的に `0` を指定した場合は既定値に戻さず 0 バイト上限として扱う。除外したパスは事前ゲートや plan の自動承認で許可されず、変更する計画や PR は人間へエスカレーションされる。詳細は [operations.md の「スナップショットの上限と除外」](operations.md#スナップショットの上限と除外) を参照
- 現行の実装が受け付けるのは上記の項目だけであり、未知のフィールドを含むポリシーは設定不正として拒否され、review / plan / build / auto-merge が fail closed になる

### 段階的な有効化

1. **計画とレビュー中心**: `agents.review` と `agents.plan` を有効にし、`agents.build` は必要なら人間の `plan: approved` 経由に限定する。fix の自動投入を止めたい場合は `limits.max_fix_rounds` を 0 にする（`agents.fix` では止まらない）。`auto_merge.enabled` は false にし、計画は Issue コメントで人間が確認する。`checks.verify.required` は false で始めてよい
2. **小さな docs / tests の自動マージ**: 実績を確認したら `auto_merge.enabled` を true にし、`allow_paths` を `docs/**` や `tests/**` などに限定する。`allowed_task_types` は `docs` / `tests` に絞り、`max_changed_files` を小さく保つ。問題があればすぐ無効化できるよう、ポリシー変更は人間が行う
3. **許可範囲・上限の拡大**: 誤マージ・エスカレーション・fix round の傾向を [operations.md](operations.md) のメトリクスで確認してから、許可パス、タスク種別、`limits.max_changed_files`、`limits.max_fix_rounds` を段階的に広げる。日次件数・並列数はワーカー登録設定（[operations.md](operations.md)）で調整する。Secret・認証・暗号・DB マイグレーション・クラスタ・ポリシー / ゲート・保護パスは自動マージに含めない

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

- **メトリクス**: 管理 API `GET /api/admin/metrics` または `zli-factory admin metrics --admin-token <admin token> --repo <owner>/<repo>` で build / plan / review / auto_merge / queue / workers を確認する。`--admin-token` は必須で、トークンの実値はコマンド例やログに書かず秘密ファイル / 設定から渡す。取得項目と `repo` 絞り込みは [operations.md](operations.md) を参照
- **キューと滞留**: `GET /api/admin/queue` で待機理由、実行中タスク、`stalled_tasks`、`lease_expired_count` を確認する。待機中・実行中の滞留基準、監査イベント `task_stalled` / `lease_expired` の見方は [operations.md](operations.md) に従う
- **上限待ち**: 上限待ちが続く場合はワーカーの状態と日次カウントを確認し、必要なら上限変更・日次カウント調整・`paused` で対応する。lease やタスクの整合を壊す操作はしない
- **escalation**: `needs_human` / `abstain`、許可外パス、保護パス、Secret、fix round 上限、必須チェック未完了、コンフリクト解消不能などは自動マージされず人間へエスカレーションされる。PR の理由・レビュー結果・CI を確認し、人間が修正・close・ラベル変更を判断する
- **reject / replan**: 計画が不適切なら `plan: rejected` を付けて理由をコメントする。方向を変えて再計画したい場合は `plan: replan` を付ける。AI の verdict は参考情報であり、人間の承認の代わりにしない

## 4. zoo2 と zoo2-infra 固有の注意点

### zoo2（大きな公開モノレポ）

- リポジトリが大きいため、`target/**`、`node_modules/**`、`dist/**`、ビルド生成物・カバレッジ・大きなバイナリをコミット・追跡しない状態を保ち、スナップショットと配布量を抑える。base ポリシーの `snapshot.exclude_paths` で画像・生成物など大きなアセットを除外し、`snapshot.max_file_bytes` / `snapshot.max_total_bytes` で上限を調整する（上記「base ポリシー例」および [operations.md の「スナップショットの上限と除外」](operations.md#スナップショットの上限と除外) 参照）。除外パスは事前ゲートや plan の自動承認で許可されないため、変更が必要なパスは除外せず、`protected_paths` や `auto_merge.allow_paths` と整合させる。除外設定の例は `drafts/zoo2/.agents/factory.json` も参考にできるが、同ファイルは草案であり変更対象外・正本ではない
- 変更上限は最初に `limits.max_changed_files` を小さく（例: 10 前後）し、`auto_merge.allow_paths` は docs / tests など低リスク領域から始める
- 認証・暗号・E2EE・SQL スキーマ・インフラ設定・署名・設計文書などは `protected_paths` に追加する（例: `backend/src/auth/**`、`backend/src/**/e2ee*`、`backend/sql/**`、`crates/zoo-crypto/**`、`infra/**`、`.sops.yaml`、`flake.nix`、`flake.lock`）。実際の保護対象は最新のリポジトリ構成で確認する
- 公開リポジトリなので、Issue / PR / ログ / 評価データに private 情報や Secret を持ち込まない。既存の必須チェック名（例: CI のジョブ名）とブランチ保護を確認してから `required_checks` に設定する
- `drafts/zoo2/.agents/factory.json` は導入検討用の草案であり、変更対象外かつ正本ではない。実際に使うポリシーは zoo2 の base ブランチで人間がレビューして確定する

### zoo2-infra（private のインフラリポジトリ）

- まず GitHub App のインストールを対象リポジトリだけに限定し、権限を最小化する。Secret はリポジトリ・ポリシー・タスク契約・ログのどこにも置かず、秘密管理は既存の仕組みに委ねる
- **読み取り専用の review / plan から開始する**: `agents.review` と `agents.plan` を有効にし、`agents.build` と `auto_merge.enabled` は false、`limits.max_fix_rounds` は 0 にした状態で運用を確認する。build や auto_merge は、人間がポリシーと権限を確認して明示的に承認するまで有効にしない
- クラスタ・Terraform / IaC の状態・秘密鍵・SOPS ファイル・deploy 設定・認証情報・ポリシー / ゲート自身を `protected_paths` に含め、自動変更の対象にしない。保護パスと必須チェック名は repo 外の実設定を確認する
- private データがメンバーのハーネスと LLM へ送信され得るため、参加メンバー、専用ユーザー / 一時 HOME などの推奨運用（[threat-model.md](threat-model.md)）、データ・ログの保存期間と閲覧権限（未決定、[roadmap.md](roadmap.md)）を運用者と確認する
- 既存のブランチ保護・`automerge-gate` / merge queue・必須チェックを迂回しない。確認事項は運用者に委ね、実設定とずれた例をそのまま使わない
