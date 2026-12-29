# zli-factory

Zli-UoA の複数リポジトリ（zoo2、zeee、AuthZ、emoji、oki、zoo2-infra など）を、人間が方向・ポリシー・例外・監査に集中できるソフトウェア工場にするプロジェクトです。

- 状態: 通常実行方式へ移行し、ローカル review タスク契約、制御盤タスク API、SQLite 永続化、GitHub App アダプター、署名検証付き Webhook、決定的 sweep、Phase 2 の自律 build / 独立レビュー / auto-merge レーンまで実装・確認済み（2026-12-28）。Issue 駆動の自律フロー（Issue 起票 → plan タスクによる計画提示 → base ポリシー内の自動承認または人間の `plan: approved` → 常駐ビルダー → 独立レビュー → CI → auto-merge）が実 Issue（Issue #10 → PR #11、Issue #13 → PR #14）で人手なしに完走し、稼働中
- 最初の対象: **zoo2**
- 人間はすべての PR をレビュー・マージしない。通常の変更は、base ポリシーで事前承認した自律レーンの内側で自動検証・自動マージする
- ハーネス（OpenCode、Codex、Claude Code など）が主。メンバーマシン上の個人契約のログイン済み環境で通常実行され、空いたら CLI で次のタスクを取って処理する
- `zli-factory` CLI は従の操作窓口。login、タスク取得・待機・提出、状態確認、一時停止、ローカル評価を担い、LLM の認証情報や GitHub の読み書き資格情報を持たない
- 制御盤はタスクキュー・lease・上限、GitHub からのスナップショット取得、結果検証、GitHub App による投稿を担う。LLM の API キーを持たず、アカウント共有・トークン集約をしない
- fix round: review が `changes_required` または必須 CI が失敗したとき、base ポリシーの `max_fix_rounds` の範囲で同じ PR の head ブランチを更新する fix タスクを自動投入し、再レビューと CI 成功後に auto-merge する。`needs_human` / `abstain`、check pending、保護パス・Secret・許可外パス違反などは自動修正せず人間へエスカレーションする
- ハーネスはメンバーの通常のマシンで動く。コンテナ隔離・通信制限・読み取り専用強制・固定イメージは保証せず、安全な運用はメンバー責任（推奨事項として専用ユーザー / 一時 HOME、機密ファイルを置かない、権限を絞る）
- AI レビューは中立の判定を check run とコメントで返し、`APPROVE` は使わない。AI の判定を人間の承認として扱わない
- 操作面は GitHub と CLI。専用 Web UI は現時点では作らない
- リポジトリは public、ライセンスは現時点で置かない

## 流れ

```text
人間: 方向・ポリシー・計画を決め、例外・高リスク・監査を扱う
  ↓
制御盤: タスクを用意し、GitHub からスナップショット・ポリシーを取得
  ↓ CLI で取得（outbound）
メンバーマシンのハーネス: タスク契約を読んで作業し、result.json を書く
  ↓ CLI で提出
制御盤: 結果を再検証・Secret 検査して GitHub に check run / コメント
  ↓
人間: 必要な例外と監査を判断（事前承認ポリシーの内側は自動マージ）
```

## Issue 駆動の自律開発フロー

- Issue に問題や機能開発を書くと、制御盤が定期ポーリングし、base ポリシーで plan が有効なら plan タスクを作成する。`plan: approved` ラベルは最初から付けなくてよい
- plan タスクは常駐ワーカーが CLI で取得し、Issue の内容と repo を確認した計画（要約と変更予定パス）を返す。制御盤は検証して Issue に計画コメントとして提示する
- 計画が base ポリシーの事前承認範囲（タスク種別・許可パス・保護パス・変更ファイル数）の内側なら自動承認して build タスクを作成する。範囲外や判断が必要な計画は人間に残し、人間が `plan: approved` ラベルを付けると build タスクを作成する
- タスク種別は `task:code` / `task:docs` / `task:tests` で指定でき、無指定時は `code` になる
- build タスクは常駐ワーカーが CLI で取得し、`repo/` を実装して結果を提出する。制御盤の検証を通った候補は PR になる。承認済みの計画がある場合はその内容も build タスクに渡す
- 常駐ワーカーは `task next` / `task wait` に `--kind build` / `--kind review` / `--kind plan` / `--kind verify` を指定して取得するタスク種別を絞り込める。無指定時は build / review / plan / verify のすべてを処理する
- PR は別 worker による独立レビューと CI が成功すると auto-merge される。base ポリシーの `checks.verify.required` が true のときは、さらに別 worker による独立検証の `pass` が必要になる
- Issue が close されたり `plan: approved` が外れたりすると、その Issue の未実行（queued / running）の build タスクはポーリング時にキャンセルされ、PR は作られない。作成済みの PR は自動で閉じない
- 運用者は運用者 API または CLI（`zli-factory admin task cancel`）で queued / running の build・review タスクをキャンセルできる
- 失敗や人間の判断が必要な場合は自動マージせず、人間へエスカレーションされる
- フィードバックは CLI `zli-factory feedback submit` または `POST /api/feedback` から受け付け、Secret 検査・日次上限・重複抑止のうえ GitHub Issue にする。作成された Issue は人間のトリアージまで自動 build されない
- 大きなリポジトリでは base ポリシーの `snapshot.exclude_paths` / `snapshot.max_file_bytes` / `snapshot.max_total_bytes` でタスク配布スナップショットを制限できる

## ドキュメント

- [docs/product.md](docs/product.md): 何を作るか。目的、利用者、機能、自律性、振る舞い、安全境界、非目標
- [docs/roadmap.md](docs/roadmap.md): フェーズ計画、exit criteria、成功指標、未決定事項、直近のバックログ
- [docs/operations.md](docs/operations.md): 常駐ワーカーの上限の推奨値、状態確認・上限変更の管理 API、キュー待機理由、フィードバック、スナップショット、複数リポジトリ運用
- [docs/repo-onboarding.md](docs/repo-onboarding.md): 対象リポジトリ追加前の確認、base ポリシー例、段階的な有効化、zoo2 / zoo2-infra 固有の注意点
- [eval/README.md](eval/README.md): 評価の考え方、ベースライン、合否基準
- [AGENTS.md](AGENTS.md): このリポジトリで作業するエージェント向けのルール

実装の詳細はコードとテストを基準にし、docs には何を作るかだけを書きます。
