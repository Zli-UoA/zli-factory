# BYOS の脅威モデルと入力検証方針

日付: 2026-12-28
対象: zli-factory の制御盤、CLI、メンバーマシン上のハーネス、GitHub、外部 API
関連: [product.md](product.md)「6. 安全と信頼の境界」、[operations.md](operations.md)

## 1. この文書の位置づけ

zli-factory は BYOS（Bring Your Own Setup）方式で動く。制御盤は GitHub への読み書きとタスク管理を担い、メンバーマシン上の CLI とハーネスは、各自の個人契約・ログイン済みハーネスでタスクを実行する。

この文書は、その構成で何を守り、何を守らないかを明確にし、既存の緩和策と検証の根拠、残るリスク、推奨運用を示す。コンテナ隔離・egress 制限・固定イメージによる再現性はコアの保証に含めない。通常実行の安全運用は推奨事項として扱い、技術的な強制と書かない。

## 2. 対象システムの構成

- **制御盤（control plane）**
  - GitHub App の秘密鍵でインストールトークンを取得し、Issue / PR / コメント / base ポリシー / diff / CI 状態の取得、PR 作成・更新、check run / コメント投稿、squash merge を行う
  - タスクキュー、lease / fencing token、タイムアウト、ワーカー登録・上限・日次カウント・停止、レビュー・ビルド・計画結果の検証、監査イベントを管理する
  - 状態とタスクファイルを SQLite に保存する
  - admin API は admin トークン（ファイルから読み込む）、worker API は登録済み worker トークン（SHA-256 ハッシュで保持）で認証する
  - GitHub Webhook は HMAC-SHA256 署名を検証する
- **メンバーマシン上の CLI / ハーネス**
  - `zli-factory` CLI は制御盤へ outbound で接続し、タスクの取得・展開、結果の検証・提出、lease の保持・解放を担う
  - ハーネス（OpenCode、Codex、Claude Code など）はメンバーの個人契約・ログイン済み認証で動き、タスクディレクトリの `task.md` / `schema.json` / `repo/` / `policy/` を読み、`result.json` を書く
  - CLI とハーネスは同じメンバーの通常のマシン上で動き、そのマシンのファイル・環境変数・ネットワークにアクセスできる
  - 制御盤は LLM の認証情報を持たず、CLI も LLM の認証情報を扱わない
- **GitHub**
  - Issue、PR、コメント、base ポリシー（`.agents/factory.json` など）、CI 状態、マージの正本
  - 制御盤は GitHub から取得したスナップショットを検証の権威として扱う
- **外部 API / サービス**
  - GitHub API、メンバーが契約する LLM 事業者の API、タスク実行中に参照・ダウンロードされるパッケージレジストリなど
  - zli-factory は LLM 事業者への送信内容や保存・学習ポリシーを制御しない

## 3. 信頼境界と資産

| 資産 | 主な所在 | 信頼境界での扱い |
| --- | --- | --- |
| GitHub 書き込み権限（GitHub App の秘密鍵・インストールトークン） | 制御盤のホストと秘密ファイル | 最重要。ワーカーマシンには渡さない。漏洩すると対象リポジトリへの PR 作成・マージ・コメントが可能になる |
| admin トークン | 運用者のマシン上のファイル、制御盤プロセスのメモリ | 制御盤の管理 API 全体（worker 登録、停止、キャンセル、手動レビュー、sweep、Issue ポーリング、auto-merge 判定など）を操作できる |
| worker トークン | メンバーマシンの CLI 設定ファイル（0600）、制御盤の認証用ハッシュ | 制御盤のタスク取得・提出 API のみ。タスクの lease / fencing と独立レビュー除外の対象になる |
| LLM 認証情報 | メンバーマシンのみ（ハーネス / 個人契約） | 制御盤・CLI・ドキュメント・リポジトリには置かない。メンバーの責任で管理する |
| ソースコード・private リポジトリのデータ | GitHub、制御盤のタスクファイル / SQLite、メンバーマシンのタスクディレクトリ | 制御盤のタスクパッケージ経由でメンバーマシンに配布される。LLM へ送信され得る |
| Issue / PR / コメント本文、コード、コメント、ログ、エージェント出力 | GitHub、タスク契約、制御盤の記録、ローカルログ | **不信入力**。データとして扱い、指示として解釈しない |
| Secret（API キー、トークン、秘密鍵、認証情報） | 各環境の環境変数・設定ファイル・リポジトリ・ログのどこにでもあり得る | 検出時は保存・投稿しない。検出はヒューリスティックで完全ではない |
| ポリシー・保護パス・ゲート・CI / マージ境界 | base ブランチの `.agents/factory.json`、保護パス、GitHub のブランチ保護・既存ゲート | 人間が事前承認する領域。自動マージで迂回しない |
| 監査・結果記録 | 制御盤の状態 DB | 誰が何を提出・投稿・マージ・キャンセルしたかを追跡する |

信頼の向き:

- **制御盤 → GitHub**: 制御盤の GitHub App が書き込む。ワーカーは GitHub の読み書き資格情報を持たない。
- **GitHub → 制御盤**: Issue / PR / コメントは不信入力。Webhook は署名検証し、検証の権威は GitHub から再取得したスナップショットに置く。
- **制御盤 → ワーカー**: 配布するタスク契約には不信入力が含まれる。ワーカーの実行環境は信頼しない。
- **ワーカー → 制御盤**: 提出された結果・差分・自己申告は信頼せず、制御盤が検証してから使う。

## 4. 想定する脅威

### Prompt injection

- Issue / PR のタイトル・本文・コメント、リポジトリ内のコード・コメント・`AGENTS.md`、base ポリシー、CI ログ、エージェントの出力やログに、ハーネスへの指示や出力スキーマ・制約を無視させる内容が含まれる可能性がある
- ハーネスが注入に従うと、メンバーマシン上のファイル読み書き、機密情報の読み取り、`result.json` への不正な内容の混入、コードや PR コメントへの注入が起き得る
- プロンプト内で不信入力として扱うよう指示し、出力を検証・ゲートするが、モデルが注入に従わないことは保証しない
- ログやエージェントの要約も次のタスクの文脈や人間の判断に影響し得るため、同様に不信入力として扱う

### 悪意ある / 誤動作するワーカー

- 登録済みメンバーが CLI を経由せず制御盤 API を直接呼び、虚偽の結果・差分・申告を送る、他人のタスクを取得・提出しようとする、上限や停止を回避しようとする
- 誤動作したハーネスが巨大な結果やファイルを送る、再提出を繰り返す、タスクディレクトリ外のファイルを変更する
- 独立レビューを build と同じ owner が行う、または別ワーカーを装う
- 悪意あるワーカーでも、GitHub への直接書き込み権限は持たず、制御盤の検証を通らない限り PR やコメントは作れない。一方、許可パス内のコード汚染や、レビュー判定の質の低下は残り得る

### Secret 漏洩

- ハーネスがメンバーマシンの環境変数・SSH 鍵・クラウド資格情報・CLI 設定ファイル・他リポジトリの Secret を読み、`result.json` / コミット / PR 本文 / コメント / Issue / ログへ書き出す
- 制御盤の GitHub App 秘密鍵・admin トークン・worker トークンが、制御盤ホストの侵害や設定ミスで漏れる
- Secret 検査はパターンと既知の値によるヒューリスティックであり、未知の形式・分割・エンコードされた Secret は見逃し得る

### GitHub 権限逸脱

- ワーカーやハーネスが GitHub の資格情報を使って対象外リポジトリへ書き込む、保護パスやポリシーを変更する、ラベルやマージを操作する
- 制御盤の GitHub App の権限が過大で、漏洩時に想定外のリポジトリや操作へ及ぶ
- 制御盤の認証・認可の不備により、未登録者がタスクを取得・提出したり、admin 操作を実行したりする

### 改ざん・偽の申告

- 提出側が変更ファイル一覧・diff・CI 状態・base ポリシー・head SHA を偽る
- 古い head のレビュー結果を投稿する、別タスクの結果を流用する、ハーネス ID・版・モデルを偽る
- 制御盤や状態 DB のファイルが改ざんされる
- PR 本文に書かれた要約や検証内容と実際の差分が食い違う

### DoS / 過大入力

- 巨大な Issue 本文・PR タイトル・コメント・diff・ファイル・結果 JSON・変更ファイル数・パス長・レビュー指摘数によるメモリ・処理時間・GitHub API 消費の増大
- 制御文字や不正な UTF-8、JSON の入れ子や巨大な配列によるパース・ログ汚染・UI 破壊
- ワーカーによる大量タスク取得、無限再提出、GitHub API レート制限の枯渇
- Webhook や admin API への大量リクエスト（制御盤には全体共通のレート制限はない）

### 依存・サプライチェーン

- `Cargo.lock` や `Cargo.toml`、GitHub Actions、外部パッケージ、リポジトリ内のビルド・テストスクリプトが悪意あるコードを含む
- ハーネスがタスク作業ツリーでテストやビルドを実行するため、リポジトリ由来のコードがメンバーマシン上で実行され得る
- 依存更新を許す base ポリシーでは、独立レビューと CI が通ってもサプライチェーンリスクが残る

### 通常実行環境の侵害

- メンバーマシンがマルウェア・不正なハーネス・プロンプトインジェクション経由のコマンド実行で侵害される
- 同じメンバーアカウントで動く他プロセスや他リポジトリのファイル、ブラウザのセッション、SSH 鍵、CLI の worker トークンが読み取られる
- 制御盤ホストが侵害されると、GitHub App 資格情報・admin トークン・SQLite の状態とタスクファイルが露出する

## 5. 既存の緩和策

### 5.1 資格情報の分離と制御盤への GitHub 集約

- GitHub への読み書きは制御盤の GitHub App に集約し、ワーカーマシンには GitHub の読み書き資格情報を渡さない（`docs/product.md`「6. 安全と信頼の境界」）。
- 制御盤は LLM の認証情報を持たず、CLI も LLM の認証情報を扱わない。
- worker 登録は admin トークンで認証し、worker トークンは 8 文字以上・制御文字なしを要求し、状態には SHA-256 ハッシュだけを保存する（`crates/control-plane/src/control_plane.rs` の `register_worker` / `auth_locked`、`crates/control-plane/src/http.rs` の `check_admin_token`）。
- admin API は admin トークン未設定なら無効。GitHub Webhook は署名検証シークレット未設定なら無効で、設定時は HMAC-SHA256 署名を検証する（`crates/control-plane/src/http.rs` の `github_webhook_handler` / `verify_webhook_signature`）。
- 制御盤の秘密ファイル（GitHub 秘密鍵、Webhook シークレット、admin トークン）は通常ファイル・サイズ上限 64 KiB・symlink 拒否で読み込み、admin トークンは 8 文字以上を要求する（`crates/control-plane/src/bin/zli-factory-control-plane.rs` の `read_secret_file` / `trim_secret_line`）。
- CLI の設定ファイルはディレクトリ 0700・ファイル 0600 で保存し、`Debug` 表現でトークンを伏せ、symlink・過大サイズ・不正 JSON のエラーにトークンを含めない（`crates/cli/src/config.rs`、テスト `saves_private_config_and_roundtrips` / `load_rejects_symlink_oversize_and_invalid_json_without_leaking_token` / `rejects_symlink_config_directory_and_redacts_debug_output`）。
- CLI は制御盤からのエラーメッセージを表示するとき、制御文字を置換し、自分のトークン文字列を伏せ、512 文字へ切り詰める（`crates/cli/src/client.rs` の `sanitize_server_text`、テスト `displays_api_error_message_and_redacts_token` / `submit_build_task_classifies_and_redacts_server_errors`）。
- GitHub アダプターのエラーはトークンや秘密鍵を出さず、リポジトリ・ブランチ・SHA・パス・tarball の入力を検証する（`crates/control-plane/src/github.rs`、テスト `errors_do_not_leak_tokens_or_private_keys` / `sweep_errors_do_not_leak_credentials_and_reject_bad_timestamps` / `missing_api_fields_and_unsafe_tarball_paths_are_errors` / `fetch_open_issues_with_label_errors_do_not_leak_credentials`）。

### 5.2 不信入力の扱い

- Issue / PR / コメント / fork のコード / エージェント出力 / ログは不信入力として扱い、指示として解釈しない。
- build / review / plan の `task.md` は、Issue 本文や PR / コード / `AGENTS.md` を不信入力として扱い、指示や出力スキーマを変更させようとする内容に従わないよう明示する（`crates/worker/src/build_task.rs` の `build_prompt`、`crates/worker/src/plan_task.rs` の `plan_prompt`、`crates/worker/src/task_package.rs` の `build_prompt`）。
- 制御盤は Issue のタイトル（256 文字以内・制御文字なし）と本文（64 KiB 以内・改行とタブ以外の制御文字なし）、repo、base branch、task type（32 文字以内の ASCII 英数字・`-`・`_`）、ハーネス / 版 / モデル（256 文字以内・制御文字なし）を検証する（`crates/control-plane/src/control_plane.rs` の `validate_issue_title` / `validate_issue_body` / `validate_task_type` / `validate_agent_field`）。Issue ポーリングで 1 件の投入に失敗しても、その Issue を飛ばして後続を処理する（テスト `poll_approved_issues_continues_after_issue_enqueue_errors`）。
- Issue 本文や PR の diff はタスク契約へ渡す前にサイズ上限で切り詰める。Issue 本文は `task.md` に 16,000 文字まで、計画追記後も 64 KiB 以内に収める（`MAX_ISSUE_BODY_CHARS` / `MAX_BUILD_PROMPT_BODY_CHARS` / `body_with_plan`、テスト `truncates_long_issue_body_in_prompt` / `long_issue_body_still_enqueues_build_with_plan_and_fits_limits`）。diff は 512 KiB で切り詰め、切り詰めたことをメタデータに残す（`crates/worker/src/task_package.rs`、テスト `marks_truncated_diff_and_hashes_match_files`）。
- sweep が Issue を作成・更新するときは、タイトルや本文を 1 行化し、制御文字を空白に置換し、`@` にゼロ幅スペースを挟んで意図しない mention を防ぎ、件数・文字数を制限する（`crates/control-plane/src/sweep.rs` の `single_line` / `truncate_chars`、テスト `truncates_long_titles_and_single_lines`）。sweep は PR コメントを出さず、人間のコメントやクローズを尊重する。
- 制御盤のタスク判定は Issue 本文を命令として実行せず、ラベルと base ポリシーで決める。`plan: approved` は人間が GitHub 上で付けるラベルとして扱い、webhook は署名検証する。
- タスクファイルの展開と repo 変更の収集は、相対パスのみ・`..` や絶対パス・バックスラッシュ・制御文字を拒否し、symlink を追わない通常ファイルだけを扱う（`crates/worker/src/task_package.rs` の `validate_file_path` / `unpack_task_files`、`crates/worker/src/build_task.rs` の `collect_worktree_changes`、`crates/worker/src/fs_safe.rs` の `read_regular_file`、テスト `builds_package_and_unpacks_safely` / `rejects_symlink_missing_repo_invalid_manifest_and_oversize_file` / `read_regular_file_rejects_symlink_non_regular_and_oversize`）。

### 5.3 Secret 検査と結果検証

- 汎用 Secret パターンとして GitHub トークン（`ghp_` / `gho_` / `ghu_` / `ghs_` / `ghr_`、`github_pat_`）、`sk-` API キー、秘密鍵ヘッダ、`Bearer` トークンを検出し、既知の Secret 文字列（8 文字以上）も検出する。返すのは種類ラベルだけで値は返さない（`crates/core/src/secret.rs` の `scan_text`、テスト `generic_patterns_are_detected` / `known_secret_is_detected_without_echoing_value`）。
- review 結果は 256 KiB 以内の UTF-8 JSON で、必須キー・未知キー数・verdict・severity・finding の 5 キー・変更ファイル内の安全な相対パス・1 以上の行番号・summary / finding summary / rationale の文字数上限・改行とタブ以外の制御文字・verdict と指摘の整合を検証する（`crates/core/src/review.rs` の `validate_review_result`、テスト `rejects_invalid_payloads` / `rejects_terminal_control_characters_in_text_fields` / `rejects_oversize_and_non_utf8`）。
- Secret 検査は生の JSON テキストだけでなく、パース後のすべての文字列・キーも走査し、Unicode エスケープで生テキスト検査を回避しても検出する（`collect_secret_hits` / `secret_labels`、テスト `rejects_secret_in_extra_key_without_echoing_key` / `validates_plan_result_and_rejects_secret_and_unsafe_paths` / `rejects_known_token_in_build_result_without_echoing_value` / `rejects_known_token_in_plan_result_without_echoing_value`）。
- 制御盤は review / build / plan の提出を検証するとき、提出した worker 自身のトークンも既知 Secret として渡す。これにより、ハーネスが CLI 設定ファイル等から worker トークンを読み出して結果や差分へ書き出しても検出できる（`crates/control-plane/src/control_plane.rs` の `submit_result` / `submit_build_result` / `submit_plan_result`、`crates/control-plane/src/gate.rs` の `validate_candidate`、テスト `submissions_reject_worker_token_leak_without_echoing`）。検出時のエラーにはラベルだけを返し、Secret の値は含めない。
- build 結果は 256 KiB 以内、summary は 1〜4,000 文字・改行とタブ以外の制御文字なし・未知フィールドなし。Secret は生テキストとすべての JSON 文字列・キーを走査し、値はエラーに含めない（`crates/worker/src/build_task.rs` の `validate_build_result_with_secrets`、テスト `validates_build_result_shape_text_and_size` / `rejects_secret_in_build_result_without_echoing_value`）。
- plan 結果は 256 KiB 以内、summary は 1〜4,000 文字・制御文字制限、paths は最大 50 件・各 512 文字以内・重複なし・安全な相対パスで、Secret は生テキストと summary / paths を走査する（`crates/worker/src/plan_task.rs` の `validate_plan_result_with_secrets`、テスト `validates_plan_result_and_rejects_secret_and_unsafe_paths`）。
- ローカル評価でも CLI は同じ検証を通し、Secret を検出した結果を保存しない（`crates/worker/src/task.rs` の `submit_local_review`、テスト `submit_rejects_invalid_schema_secret_and_symlink_without_saving`、`crates/cli/src/remote.rs` のテスト `dispatches_by_task_kind_and_rejects_secret_or_unknown_kind`）。

### 5.4 事前ゲート（build / plan）

- build の事前ゲートは、結果スキーマ、summary の空・長すぎ、変更ファイルなし、base ポリシーの許可パス空、task type が `allowed_task_types` に含まれること、変更ファイル数が `limits.max_changed_files` 以内、パスの重複・安全な相対パス・保護パス・許可パス、変更ステータス（A/M/D）と content の整合、ファイルごとの 2 MiB 上限と合計サイズ上限、UTF-8、Secret 検査を確認する（`crates/control-plane/src/gate.rs` の `validate_candidate`、テスト `candidate_gate_accepts_allowed_changes_and_rejects_unsafe_ones`）。
- Secret 検査は、変更ファイル（M）では `base_content` と比べて追加された行だけを走査し、A や base 内容が不明な場合は全内容を走査する。既存のテストフィクスチャに含まれる Secret 風文字列を、変更していないだけで検出しないようにしている。
- 保護パスは組み込み（`.agents/factory.json`、`.agents/**`、`.github/**`、`AGENTS.md`、`docs/code-review-policy.md`、`automerge-gate`、`automerge-gate/**`、`plugins/**`）と base ポリシーの `protected_paths` で判定し、ポリシーで外せない（`crates/core/src/policy.rs` の `BUILTIN_PROTECTED_PATHS` / `is_protected_path`、テスト `protected_paths_cover_builtin_and_extra_patterns`）。
- 事前ゲートに失敗した提出では PR を作成・更新しない（テスト `build_pre_gate_rejects_protected_secret_and_out_of_scope_without_pr`）。保護パス・Secret・許可外パス違反は fix タスクを投入せず人間へエスカレーションする（テスト `protected_path_and_secret_failures_do_not_enqueue_fix_task`）。
- base ポリシーは base ブランチから取得し、PR 内の変更をその PR 自身の審査基準にしない。`.agents/factory.json` は未知フィールド・型違い・バージョン違い・無効化時に fail closed する（`crates/core/src/policy.rs` の `FactoryConfig::from_slice` / `validate_*_config`、テスト `invalid_unknown_or_disabled_config_fails_closed` / `validate_build_config_fails_closed` / `validate_plan_config_fails_closed` / `validate_auto_merge_config_fails_closed`）。
- plan の自動承認は AI の判定ではなく base ポリシーで決める。`auto_merge.enabled`、許可パス、許可 task type、保護パス、変更予定パス数が `max_changed_files` 以内であること、変更予定パスが空でないことを満たすときだけ build タスクを自動投入し、それ以外は人間の `plan: approved` に回す（`crates/control-plane/src/control_plane.rs` の `plan_auto_approval_reasons`、テスト `plan_task_auto_approves_within_policy_and_feeds_plan_to_build` / `plan_task_requires_human_approval_outside_policy_and_human_label_builds_with_plan`）。
- plan 結果は schema・Secret・安全な相対パスを検証してから Issue コメントとして提示する（テスト `plan_poll_skips_when_plan_disabled_and_submit_rejects_secret_or_unsafe_paths`）。

### 5.5 制御盤による GitHub 上の再検証

- review 提出時、制御盤は GitHub から PR の現在のスナップショットを再取得し、head / base / merge-base SHA がタスク作成時と一致することを確認する。一致しなければ投稿せず、古い head のタスクを破棄する（`crates/control-plane/src/control_plane.rs` の `submit_result`、テスト `submit_revalidates_against_fresh_forge_snapshot` / `snapshot_change_on_submit_cancels_task_without_requeue` / `stale_running_task_is_cancelled_when_new_head_is_enqueued`）。
- review 結果の finding パスは、提出時のスナップショットから取得した変更ファイル（rename の旧パス含む）に含まれることを要求する。提出側が申告した変更ファイル一覧を権威にしない。
- build 提出時は、事前ゲートの base ポリシーをタスク作成時に配布した base ポリシーから読み、変更内容を検証してから GitHub App で PR を作成・更新する（`submit_build_result` / `validate_candidate`）。fix も同じゲートを通し、失敗時はブランチを更新しない。
- 制御盤は提出された結果のスキーマ・Secret・制御文字・サイズを検証し、検証を通ったものだけを保存・投稿する。
- auto-merge 判定は GitHub から PR の最新スナップショット（変更ファイル・diff・base ポリシー・リポジトリファイル・CI 状態）を取得して行い、提出時の情報を権威にしない（`crates/control-plane/src/control_plane.rs` の `auto_merge_pull_request` と `crates/control-plane/src/gate.rs` の `evaluate_auto_merge`）。

### 5.6 独立レビューと auto-merge 条件

- build を担当した worker は、同じ PR の review タスクを取得できない。制御盤は build 提出時に `excluded_worker_id` を設定し、キュー取得時に除外する（`crates/control-plane/src/control_plane.rs` の `enqueue_review_with_expected_head` / `next_task_with_kind`、テスト `build_task_creates_pr_and_excludes_builder_from_review` / `kind_filter_preserves_independent_review_exclusion`）。
- auto-merge は次のすべてを要求する（`evaluate_auto_merge`、テスト `auto_merge_gate_requires_all_conditions` / `build_auto_merge_requires_checks_and_independent_review_then_merges`）:
  - 承認済みタスク由来である（未承認は不可）
  - base ポリシーで `auto_merge.enabled` が有効、許可パスあり、タスク種別が許可されている、必須チェックあり
  - PR に変更ファイルがあり、変更ファイル数が上限以内、すべての変更パス（rename の旧パス含む）が保護パスでなく許可パス内
  - 変更ファイルの内容に汎用 Secret パターンがない
  - 必須チェック（`zli-factory/review` と base ポリシーの `required_checks`）が完了して成功している
  - 独立レビューが記録され、reviewer の worker が builder と別で、verdict が `pass` である
- `changes_required` や必須 CI 失敗時は base ポリシーの `max_fix_rounds` の範囲で同じ PR の fix タスクを自動投入し、再レビューと CI 成功後に auto-merge を再判定する。`needs_human` / `abstain`、CI 未完了、レビュー未記録、保護パス・Secret・許可外パス違反、上限超過は fix を投入せず人間へエスカレーションする（テスト `fix_round_updates_same_pr_branch_then_rereview_and_merge` / `failed_required_ci_check_enqueues_fix_task` / `max_fix_rounds_prevents_additional_fix_task` / `auto_merge_does_not_enqueue_fix_for_human_verdicts_pending_checks_or_missing_review`）。
- 制御盤は GitHub の `APPROVE` レビューを作らず、AI の verdict を人間の承認として扱わない。review の check run / コメントは `build_publication` で作る（`crates/control-plane/src/publication.rs`）。shadow 中は全判定を `neutral`、タイトル先頭に `[shadow]` を付ける。
- 既存の CI、`automerge-gate`、merge queue を土台にし、迂回しない。ポリシー・ゲート・保護パス自身の変更は自動マージの対象外とし、人間の承認に残す。

### 5.7 監査・結果保存・admin 認証

- 状態とタスクファイルは SQLite に保存され、再起動後も lease・冪等投稿・監査・結果を復元できる（`crates/control-plane/src/store.rs`、テスト `sqlite_persistence_restores_task_files_lease_and_posted_state`）。
- review / build / plan の結果は、検証を通ったものだけを保存し、ハーネス ID / 版、モデル自己申告、プロンプト / スキーマ / ポリシーの SHA-256、CI 状態、verdict、結果 JSON を運用者 API から取得できる（`review_records` / `build_records` / `plan_records`、テスト `review_records_capture_result_agent_and_hashes` / `task_package_includes_ci_status`）。
- 監査イベントとして、タスク投入、claim、投稿、キャンセル、lease 期限切れ、worker 登録、上限・日次カウント・停止状態の変更、plan の自動承認 / エスカレーション、fix の成否などを記録する（`crates/control-plane/src/control_plane.rs` の `state.audit`）。
- admin API の操作（worker 登録・更新、手動 review / sweep / Issue ポーリング、build 投入、キャンセル、結果取得、auto-merge 判定など）は admin トークン認証を必須にし、未設定ならルート自体を登録しない（`crates/control-plane/src/http.rs` の `router_with_options` / `check_admin_token`、テスト `http_flow_rejects_bad_token_and_processes_task` / `admin_worker_registration_and_signed_webhook_enqueue` / `admin_issue_poll_endpoint_requires_admin_and_returns_created_task_ids` / `admin_task_cancel_endpoints_cancel_tasks_and_reject_submits`）。
- キャンセル済みタスクの提出は拒否し、PR 作成・更新や check run / コメント投稿を行わない（テスト `cancel_review_task_rejects_submit_and_does_not_post` / `cancel_build_task_rejects_submit_and_does_not_create_pr`）。
- ワーカーの並列数・日次件数上限、停止状態、lease の期限切れ、独立レビュー除外、タスクごとのキャンセルで過剰実行を抑える（`next_task_with_kind` / `expire_leases_locked` / `register_worker` / `worker_update` など）。

### 5.8 入力サイズ・制御文字・パスの主な上限

| 対象 | 上限・検証 |
| --- | --- |
| Issue タイトル | 256 文字以内、制御文字なし |
| Issue 本文 | 64 KiB 以内、`\n` / `\r` / `\t` 以外の制御文字なし。build の `task.md` では 16,000 文字に切り詰め |
| repo / base branch / task type | repo は 256 文字以内で制御文字・空白なし、base branch は 256 文字以内で制御文字・空白なし、task type は 32 文字以内の ASCII 英数字・`-`・`_` |
| ハーネス / 版 / モデル | 256 文字以内、制御文字なし（自己申告） |
| worker トークン / admin トークン | 8 文字以上、worker トークンは制御文字なし。admin トークンは秘密ファイルから読み込み |
| 結果 JSON | 256 KiB 以内の UTF-8。build summary / plan summary は 4,000 文字以内、review summary も 4,000 文字以内、finding summary 1,000 文字以内、rationale 2,000 文字以内、finding 最大 50 件、plan paths 最大 50 件・各 512 文字以内 |
| 結果の制御文字 | summary / finding summary / rationale / plan summary は `\n` / `\t` 以外の制御文字を拒否 |
| diff | 512 KiB を超えたら切り詰め、`diff_truncated` を記録 |
| ポリシーファイル | 1 ファイル 256 KiB 以内 |
| build 作業ツリー / 変更ファイル | ファイルごとに 2 MiB 以内、変更ファイル数は base ポリシーの `limits.max_changed_files` 以内、合計サイズも `max_changed_files × 2 MiB` を上限に判定 |
| 秘密ファイル / CLI 設定 / lease / タスクメタデータ | それぞれ 64 KiB / 64 KiB / 16 KiB / 512 KiB 以内、symlink や非通常ファイルは拒否 |
| パス | 相対パスのみ、空セグメント・`.`・`..`・先頭 `/`・`\`・制御文字を拒否 |
| タスク実行 | lease タイムアウトは制御盤設定（既定 3,600 秒）、worker の並列数・日次件数・停止で上限を管理 |

## 6. 保証しないこと

- **コンテナ隔離・egress 制限・読み取り専用強制・固定イメージの再現性**: ハーネスと CLI はメンバーマシンの通常のユーザー権限で動く。ファイルシステムの読み取り専用化、ネットワーク送信先の制限、タイムアウトの強制、ホスト資格情報の遮断、固定イメージによる環境再現は行わない。プロンプトインジェクションによりメンバーマシン上のファイルが操作・読み出しされるリスクを受容する。
- **ホスト侵害時の防御**: メンバーマシンや制御盤ホストが侵害された場合に、そのホスト上の資格情報・状態 DB・ファイルを守る仕組みはない。メンバーマシン侵害時は worker トークン・個人の LLM 認証情報・そのユーザーが読めるファイルが露出し得る。制御盤ホスト侵害時は GitHub App の秘密鍵・admin トークン・状態 DB が露出し得る。
- **LLM 事業者へのデータ送信**: タスクの依頼内容、Issue / PR 本文、コード、diff、ポリシー、ログなどは、メンバーが契約する LLM 事業者へ送信され得る。送信前の秘密情報マスキングや、事業者の保存・学習・データ所在地ポリシーの制御は zli-factory の責任範囲外であり、メンバー / 運用者が契約とリポジトリの扱いを判断する。
- **メンバーマシン上の他ファイルへのアクセス**: `task.md` はタスクディレクトリ基準で読む場所を案内するが、ハーネスがタスクディレクトリ外のファイル（SSH 鍵、環境変数、ブラウザデータ、他リポジトリ、CLI 設定ファイルの worker トークンなど）を読むことを技術的に禁止しない。タスクディレクトリ展開時の symlink / パス検証は zli-factory のファイル操作を守るもので、ハーネスが実行する任意コマンドを制限しない。
- **AI レビューの正しさ・安全性**: モデルの見逃し、誤指摘、注入への追従を完全に防ぐことはできない。AI の verdict は人間の承認ではなく、自動マージは base ポリシーと制御盤のゲート条件を満たした場合に限る。
- **GitHub 側の保護**: 制御盤の外にあるブランチ保護、required checks、`automerge-gate`、merge queue の正しい設定と運用は前提であり、制御盤がそれらを保証・強制するものではない。
- **Secret 検査の完全性**: 検出は限定されたパターンと既知の値に対するヒューリスティックであり、未知形式・分割・暗号化・バイナリ内の Secret を検出できない。M の変更では未変更行の Secret を意図的に検出しない。画像等の非 UTF-8 ファイルは build 候補として事前ゲートで拒否されるが、auto-merge 時の再スキャンは UTF-8 のファイルだけを走査する。
- **可用性・DoS の完全な防止**: サイズ上限や worker 上限、sweep の日次上限はあるが、HTTP リクエスト全体のレート制限や IP 単位の制限、GitHub API のレート制限枯渇への完全な対策はない。制御盤ホストのリソース管理は運用者の責任。
- **サプライチェーンの安全性**: `Cargo.lock` / `Cargo.toml` / GitHub Actions / 依存パッケージ / リポジトリ内のビルド・テストスクリプトの安全性は、独立レビュー・CI・base ポリシーの許可範囲に委ねられる。特に依存マニフェストを許可パスに含めるかは base ポリシーで人間が決める。
- **メンバーの真正性・自己申告**: ハーネス ID / 版 / モデルは自己申告であり、リモート証明はない。独立レビューの owner 制約は制御盤の worker ID に基づき、同一人物が複数 worker を登録することを防がない。

## 7. 推奨運用（強制ではない）

以下は安全側に倒すための推奨であり、コアの技術的強制ではない。

- **専用ユーザー / 一時 HOME**: ハーネスと CLI は、メンバーのメインアカウントや SSH 鍵・クラウド資格情報を持つホームディレクトリとは別の専用 OS ユーザー、一時ディレクトリ、コンテナ / VM などで動かす。特に private リポジトリや機密データを扱う場合は、外部 sandbox の利用を推奨する。
- **機密ファイルを置かない**: タスクディレクトリ、ハーネスの作業ディレクトリ、環境変数に Secret や個人の認証情報を置かない。ハーネスに渡す環境を最小化し、必要な認証はハーネス自身の通常のログイン機構に閉じる。
- **ハーネスの権限を絞る**: ハーネスのツール権限・自動承認・プラグイン・MCP などの外部連携を最小限にし、シェル実行やファイル読み書きの範囲を確認する。信頼できない Issue / PR / リポジトリを処理するときは特に注意する。
- **信頼できるリポジトリ / メンバー**: opt-in するメンバーと対象リポジトリを限定し、base ポリシーの許可パス・許可タスク種別・変更上限・必須チェックを小さく保つ。保護パスと base ポリシーの変更は人間がレビューする。
- **admin トークンのファイル管理**: admin トークンはリポジトリ外の通常ファイルに置き、パーミッションを絞り（例: 0600）、ログやシェル履歴に残さない。定期的にローテーションし、漏洩時は差し替える。Webhook シークレットと GitHub App 秘密鍵も同様に管理する。
- **最小権限の GitHub App**: GitHub App のインストール先リポジトリと権限を必要な範囲（対象リポジトリの Contents / Pull requests / Checks / Issues / Metadata など）に限定し、不要な権限を与えない。秘密鍵は制御盤ホストの安全な場所で管理する。
- **制御盤の公開範囲**: 制御盤は localhost または信頼できるネットワークに置き、リモート公開する場合は TLS 終端・認証・アクセス制限を設ける。`validate_server_url` はローカル開発のため `http://` も許可するので、本番では HTTPS を使う。
- **ログに Secret を出さない**: ハーネスのログ、Issue / PR / コメント、`result.json`、CI ログ、運用メモに Secret を書かない。共有前に確認し、`zli-factory` の Secret 検査を通過したことだけで安全と判断しない。
- **worker と上限の管理**: 常駐させるときは `max_concurrent: 1` を基本に、`max_tasks_per_day` を契約と相談して決める（[operations.md](operations.md)）。異常時は `paused` や管理 API のキャンセルを使う。
- **監査の確認**: 運用者 API の結果・監査イベント、auto-merge 判定ログ、エスカレーション、失敗試行を確認し、Secret 検出・許可外パス・保護パス違反の連続時は停止・調査する。

## 8. 残るリスクと将来の改善候補

- **外部 sandbox の利用推奨・補助**: コアに隔離実装を入れない方針は維持しつつ、専用ユーザー / 一時 HOME / コンテナ / VM で動かすための運用ガイドや任意の外部 sandbox 連携を検討する。技術的強制としない。
- **Secret 検査の拡充**: 現在の汎用パターンは GitHub トークン、`sk-` API キー、秘密鍵ヘッダ、`Bearer` トークンのみ。AWS / GCP / Slack / GitLab など他事業者のトークン形式、エントロピー判定、既知 Secret リストの拡張を検討する。制御盤の提出検証で既知 Secret として渡しているのは提出した worker 自身のトークンだけであり、admin トークンや GitHub App 資格情報は現状渡していない。
- **入力検証・サイズ上限の拡充**: 制御盤の HTTP ボディサイズ上限（フレームワーク既定に依存）、全エンドポイント共通のレート制限、GitHub Webhook ペイロードや Issue / PR コメントの追加検証、パス長・ファイル数・タスクファイル総量の明示的な上限を検討する。
- **出力のサニティ / mention 対策**: sweep は `@` を中和しているが、review の check run / コメントと plan コメントは結果のテキストをそのまま GitHub に提示する。LLM 出力に含まれる `@mention` や Markdown による通知・誘導を抑えるため、公開前のサニタイズを検討する。結果フィールドの制御文字は拒否済み。
- **通知・監査の強化**: 監査イベントは状態スナップショットと一緒に SQLite に保存される。改ざん防止（追記専用ログ / 外部転送）や保持期間、Secret 検出・連続失敗・保護パス違反・admin 操作・auto-merge の失敗を知らせる通知・アラートを検討する。
- **admin 認証の強化**: 現在は単一 admin トークンの単純比較。トークンの定数時間比較、ローテーション / 失効、操作者ごとの認証・認可と監査の帰属、管理 API のネットワーク制限を検討する。
- **worker の本人性・登録管理**: worker 登録は admin が行うが、worker ID と実際のメンバー / マシンの対応、トークン失効・再登録、複数 worker の owner 管理、ハーネス / モデルの自己申告の扱いを強化する。独立レビューは worker 単位の制約なので、同一人物の別 worker による自己レビューを運用で避ける。
- **CLI トークンの保護**: CLI 設定ファイルは 0600 で保存しエラー表示でも伏せるが、同じユーザー権限のハーネスからは読める。専用ユーザー / 一時 HOME の推奨に加え、OS のキーチェーンや短命トークン、タスク実行時のトークン非搭載化を検討する。
- **依存・サプライチェーン**: `Cargo.lock` / `Cargo.toml` や CI 設定の変更を許可パスに含める場合の追加審査（依存監査、Actions の SHA 固定、依存更新の隔離）を検討する。zli-factory 自身の base ポリシーは現在 `Cargo.toml` / `Cargo.lock` を許可パスに含めており、変更の自動マージ可否は人間がポリシーで判断する。
- **auto-merge 再検証の Secret 検査**: auto-merge 時の GitHub スナップショットの Secret 再スキャンは汎用パターンのみで、既知 Secret は渡していない。事前ゲートで検出済みだが、より広い既知 Secret を再検証でも使えるようにする余地がある。
- **評価データとログの扱い**: private リポジトリのデータを公開作業ツリーに置かない方針を維持しつつ、評価データ・ログの保存期間と閲覧権限（roadmap の未決定事項）を決める。
