# zli-factory ロードマップ

日付: 2026-12-28
状態: Phase 2 自律レーン MVP を実装し、zli-factory 自身で dogfooding 中（2026-12-28）

何を作るかは [product.md](product.md)、評価の考え方は [eval/README.md](../eval/README.md) を参照。

## 現在地

- 設計を通常実行方式へ切り替えた。メンバーマシン上のログイン済みハーネスが主、`zli-factory` CLI が操作窓口、制御盤がタスク管理・検証・GitHub 投稿を担う
- コンテナ隔離、egress 制限、固定イメージ、ハーネス固有の起動・認証・出力解析アダプターは採用しない
- ローカル review タスク契約（タスクディレクトリの用意、結果の検証・Secret 検査・保存）を実装し、通常実行の OpenCode Go / DeepSeek で zoo2 の公開 PR #1069 をレビューして、CLI の検証・Secret 検査・保存を確認した
- Phase 1 の最初の垂直スライス（制御盤のタスク API、CLI の login / task next / task wait / task submit / status / pause / resume、lease・上限・再検証・冪等投稿）を実装し、テスト用 Forge と HTTP で確認した
- 制御盤を SQLite 永続化と standalone サーバーにし、GitHub App アダプター（PR スナップショット取得、check run / `COMMENT` 投稿）、署名検証付き Webhook によるタスク投入、運用者用の worker 登録・review 投入 API を追加した。GitHub アダプターは mock HTTP でテスト済みで、実 GitHub App での接続はこれから
- 決定的 sweep（red main、止まった PR / CI、更新のない PR、古い未割り当て issue の検出、issue の作成・更新のみ、重複抑止、日次上限、人間のコメント・クローズの尊重、状態の永続化）を実装し、FakeForge と GitHub アダプターの mock HTTP でテストした。制御盤サーバーの定期実行と `POST /api/admin/sweep` から起動できる。実リポジトリでの定期実行はこれから
- review スナップショットに CI 状態を含め、新しい head の投入時と submit 時に古い head のタスクを破棄するよう修正した。制御盤は review 結果・ハーネス / モデル自己申告・タスクのハッシュを保存し、`GET /api/admin/results` で取得できる
- 実 GitHub App で `Zli-UoA/zli-factory` の PR #2 を zli-factory の review タスクに投入し、OpenCode でレビュー、指摘の修正、再レビューまで dogfooding した。2 種類目ハーネスは #1 で他メンバーに依頼する
- **2026-12-28 の決定**: zli-factory 自身の自律開発を優先するため、Phase 1 の shadow 評価・2 人目メンバー確認と並行して Phase 2 の build / fix・独立レビュー・auto-merge を前倒しする。理由は、オーナーが zli-factory リポジトリでの自動マージを許可し、zli-factory で zli-factory の開発を進める方針にしたため。影響として、Phase 1 の zoo2 shadow と評価の exit criteria は引き続き残るが、zli-factory 自身の自律レーン実装をブロックしない。ポリシー・ゲート・保護パスの変更は引き続き自動マージせず人間の領域に残す
- Phase 2 自律レーンの MVP（Issue の `plan: approved` / 運用者 API からの build タスク投入、事前ゲート、GitHub App による PR 作成、別 worker owner の独立レビュー、base ポリシーと必須チェックに基づく auto-merge 判定・squash merge、管理 API と定期判定）を実装し、zli-factory 自身の `.agents/factory.json` と CI を追加した。zli-factory 自身のドキュメント更新を build タスクとして実行し、独立レビューと auto-merge までを dogfooding する
- Issue の `plan: approved` ラベルを制御盤が定期ポーリングして build タスクを自動投入する経路を実装した。open かつ `plan: approved` 付きの Issue を取得し、同じ Issue 番号の build タスクが既にある場合は重複投入しない。`task:code` / `task:docs` / `task:tests` ラベルから task_type を決め（無ければ `code`）、base ブランチはリポジトリの既定ブランチ（default branch）、Issue 本文は不信入力として build タスク契約に渡す。1 件の Issue の投入に失敗しても記録して後続の承認済み Issue の処理を続ける。`POST /api/admin/issues/poll` と `serve --issue-poll-interval-seconds`（既定 60 秒、0 で無効）から起動できる。GitHub アダプターは label の URL エンコード、ページング、PR 除外、body null を mock HTTP で確認した
- タスクのキャンセル API（`POST /api/admin/tasks/cancel` と `POST /api/admin/tasks/{task_id}/cancel`）と CLI（`zli-factory admin task cancel`）を追加した。queued / running の build・review タスクをキャンセルでき、キャンセル済みタスクの提出は拒否して PR 作成・更新や投稿を行わない。Issue ポーリング時と issues webhook で、close または `plan: approved` ラベルが外れた Issue に紐づく未実行 build タスクをキャンセルする。既存 PR のロールバックはせず人間が扱う
- Phase 2 の fix round を実装した。review の verdict が `changes_required`、または必須 CI check が完了して失敗した場合に、base ポリシーの `limits.max_fix_rounds` の範囲で同じ PR の head ブランチを更新する fix build タスクを制御盤が自動投入し、事前ゲート通過後に現在の head を親とするコミットを追加する。未完了・重複中の fix は投入せず、`needs_human` / `abstain`、CI 未完了、review 未記録、保護パス・Secret・許可外パス違反、上限超過は人間へエスカレーションする。fix 後は新しい head で独立レビューを再実行し、pass と必須 CI 成功後に auto-merge する
- Issue 駆動の自律フロー（`plan: approved` Issue のポーリング → 常駐ビルダーによる build → PR → 常駐レビュアーによる独立レビュー → CI → auto-merge）が、実 Issue で人手なしに完走した（Issue #10 → PR #11、Issue #13 → PR #14）
- 常駐ワーカー（ビルダー / レビュアー）と制御盤の定期処理（Issue ポーリング、auto-merge 判定）の運用を開始した。auto-merge の定期判定はマージ済みの PR を対象外にし、PR ごとに直前の内容を保持して初回・変化時・マージ時だけログを出す
- 専用ワーカーが `task next` / `task wait` の `--kind build` / `--kind review` / `--kind plan` で取得するタスク種別を指定できるようにした。無指定時は build / review / plan のすべてを対象とし、種別不一致のタスクはキューに残す。独立レビュー除外・上限・lease の挙動は種別指定時も維持する
- ワーカーの状態確認・上限変更・日次カウントの調整・停止を管理 API から行えるようにし、ワーカー status とキュー状態に上限待ちの理由と次の UTC 日次リセット時刻を表示するようにした。常駐運用の上限の推奨値と設定方法は [operations.md](operations.md) に記載した
- Issue #18 の要望を受けて、Issue 起票 → plan タスクによる計画提示 → 自動承認または人間の `plan: approved` → build の最小フローを実装した。Issue に最初から `plan: approved` を付ける必要をなくし、計画は Issue コメントとして提示する。自動承認は AI の判断ではなく base ポリシーの事前承認範囲（`auto_merge.enabled`、`allowed_task_types`、`allow_paths`、保護パス、`max_changed_files`）で決め、範囲外は人間に残す。plan は base ポリシーの `agents.plan` が有効なリポジトリだけで動く。Phase 3 の本格的な triage / タスクボードを先回りせず、Issue 駆動の垂直スライスとして Phase 2 に前倒しした
- 2 種類以上のハーネス確認、テスト用リポジトリでの本格 shadow 運用、評価ラベル付けはこれから
- Phase 2 強化 Wave 1 を実装した。コンフリクト時の base 追従 fix build タスク、評価・計測 API / CLI（`/api/admin/metrics`、`admin metrics`）、ハーネス非依存のタスク契約適合テストと 2 種類目ハーネス向け手順、脅威モデルと提出検証の Secret 検査強化を追加した
- Phase 2 強化 Wave 2 を実装した。`checks.verify.required` による独立検証タスク（`verify`、builder とは別 worker 必須、check run `zli-factory/verify`、`changes_required` の fix 連携）、plan 契約 v2（受け入れ条件・テスト方針・リスク・タスク分割・確認点）と `request:consult` / `request:design` / `request:implement` の分離・`plan: rejected` / `plan: replan`、GitHub API の一時失敗リトライ、待機 / 長時間 running の滞留検知と周期ログ重複抑制を追加した
- zli-factory 自身の `.agents/factory.json` で `agents.plan` を有効化した（人間判断）。`plan: approved` のない新しい Issue には plan タスクが自動投入され、要求種別ラベル（`request:consult` / `request:design` / `request:implement`）と計画内容に応じて自動承認または人間判断へ回る
- 本番リポジトリ（zoo2 / zoo2-infra）で使うための先行整備として、フィードバック受付（CLI / API → GitHub Issue、Secret 検査・件数上限・重複抑止、人間のトリアージまで自動 build しない）とスナップショットの上限・除外設定（`snapshot.exclude_paths` / `snapshot.max_file_bytes` / `snapshot.max_total_bytes`）を Phase 3 の一部として前倒しする。理由: 本番運用では利用者フィードバックの集約と、大きなリポジトリでのタスク配布サイズ制御が必須で、欠けると運用できないため。影響: フィードバック Issue は通常の plan ポーリングに乗るが、人間の承認までは自動 build されない
- 上記の先行整備を実装し、`drafts/zoo2/.agents/factory.json` にスナップショット除外を追加、`drafts/zoo2-infra/.agents/factory.json` を読み取り専用の草案として追加、`docs/repo-onboarding.md` を追加した。dogfooding で Issue #47 → PR #48 を plan → 人間承認 → build → 独立レビュー（2 回の fix round を経て指摘解消）→ CI → auto-merge で完走し、レビューがドキュメント内の未実装ポリシー項目を検出して修正に回るフィードバックループを確認した
- フィードバックループを dogfooding で確認した。CLI `zli-factory feedback submit` から Issue #51 / #54 を作成し（#54 は重複抑止不具合の修正 #53 後に再確認）、plan → 人間承認 → build → 独立レビュー → CI → auto-merge まで完走した（#54 → PR #55、#51 → PR #56）。PR #56 は fix round 上限後に人間がレビュー指摘を修正して再レビュー・CI 成功後にマージし、エスカレーション手順も確認した
- Phase 2 の計測不足だった CI 失敗率・revert 率・人間介入時間（plan 承認待ちの代理指標）を `/api/admin/metrics` と CLI に追加した。これで Phase 2 の計測 exit criteria を満たす

## フェーズ計画

期間は目安。exit criteria を満たすまで次に進まない。

### Phase 0: 意思決定、通常実行のレビュー検証、評価基盤（目安 5〜10 営業日）

やること:

- 未決定事項（§未決定事項）を決める: GitHub 連携の管理者・オペレーター、初期メンバー候補 2 人以上、private リポジトリのデータ・ログの扱い、2 種類目のハーネス、通常実行の推奨運用
- **ローカル review タスク契約の確認**
  - CLI が `task.md`、`schema.json`、base ポリシー、PR スナップショット、diff、変更ファイル一覧をタスクディレクトリに用意できるようにする
  - ハーネスがタスクディレクトリを読んで `result.json` を書き、CLI がスキーマ、変更ファイル、判定の整合、Secret 検査をして保存できることを確認する
  - 結果に Secret を検出したら保存しない
  - 制御盤なしのローカル評価・単発レビューでも同じ契約を使えるようにする
- **通常実行で実 PR をレビュー**
  - メンバーマシンで OpenCode Go の DeepSeek を通常実行し、zoo2 の公開 PR 1 件以上をレビューして、結果検証・Secret 検査・保存を確認する
  - 2 種類以上のハーネス（OpenCode と Codex など）が、固有のアダプターなしで同じ `task.md` と `schema.json` を読んで `result.json` を出せるか確認する
- **評価の下準備**
  - 既存の 101 PR データと件数ベースラインを出発点にする
  - スモーク用 10〜20 件のスナップショット単位ラベル付けを始める
  - ハーネス ID / 版、モデル自己申告、プロンプト / スキーマ / ポリシー / タスクのハッシュを記録する
- **GitHub 連携の準備**
  - GitHub App の管理者・オペレーターを決め、開発用 App をテスト用リポジトリで動かす（ユーザー指示待ち）
- **参加者の準備**
  - zoo2 のポリシー草案をレビューし、許可 owner / ハーネス / tier を記入する
  - 2 人以上のメンバー候補（別 GitHub アカウント）の OS、使うハーネス、CLI 環境、上限を確認する
- **延期の確認**
  - プラグイン実行基盤は Phase 3 以降に回す

exit criteria:

- [x] ローカル review タスク契約で、タスク準備 → ハーネスが `result.json` を作成 → CLI が検証・Secret 検査・保存する流れが通常実行で確認できている
- [x] 通常実行の OpenCode Go / DeepSeek で zoo2 の公開 PR 1 件以上をレビューし、検証・Secret 検査・保存を確認できている
- [ ] 2 種類以上のハーネスが、固有のアダプターなしで同じタスク契約を読んで結果を出せる
- [ ] GitHub の管理者・オペレーター、開発用 GitHub App、テスト用リポジトリが動いている
- [ ] 初期メンバー候補が 2 人以上（別 GitHub アカウント）いて、各自のマシンでハーネスと CLI を動かせる
- [ ] 評価スクリプトがあり、スモーク用 10〜20 件のラベル付け方針と件数ベースラインがある
- [ ] zoo2 のポリシー草案がレビューされ、許可 owner / ハーネス / tier が記入されている
- [ ] プラグイン実行基盤は Phase 3 以降に回すと決めている

### Phase 1: 薄い制御盤、GitHub 連携、決定的 sweep、shadow 運用（目安 3〜5 週間、うち shadow 2 週間）

実装順:

1. **薄い制御盤と CLI のタスク契約**
   - 制御盤: タスクキュー、lease / fencing、タイムアウト、メンバー登録・認証、並列数・日次件数上限、停止スイッチ、追記専用の監査
   - 制御盤: GitHub App で base / head / merge-base、base ポリシー、変更ファイル、diff、CI 状態を取得し、タスクをパッケージ化する
   - CLI: `login`、`task next` / `task wait`、`task submit`、`status`、`pause` / `resume` を提供する。メンバーマシンは CLI から制御盤へ outbound で接続し、受信 webhook を必須にしない
   - タスク契約: CLI が一時ディレクトリに `task.md`、`schema.json`、base ポリシー、PR スナップショット、diff、変更ファイル一覧を展開する。ハーネスが作業して `result.json` を書き、`task submit` で提出する
   - 制御盤は提出結果を GitHub から取得した変更ファイル・diff・CI 状態で再検証してから投稿する。提出側の申告を権威にしない
   - ハーネスは空いたときに `task next` を叩く。常駐はハーネス側で行うか、CLI の待機を回す薄い汎用ループで行う。共通の薄いプロンプト / skill を使い、ハーネス固有の起動・認証・出力解析アダプターは作らない
   - GitHub の読み書きは制御盤の GitHub App に集約する。ワーカーマシンに GitHub 資格情報を要求せず、制御盤は LLM の認証情報を持たない
   - 投稿は check run `zli-factory/review`（shadow 中は全判定を `neutral`、タイトル先頭に `[shadow]`）と、新規指摘があるときだけ 1 SHA 1 通の `COMMENT`。クリーン時はコメントしない。`APPROVE` レビューは作らない
   - CI 待ちでメンバーを占有しない。Phase 1 では CI 完了を待たずに「CI 未完了」と明記してレビューしてもよい
2. **決定的 sweep**
   - LLM なしで、red main、止まった PR / CI、更新のない PR、古い未割り当て issue を拾う
   - issue の作成・更新のみを行い、PR コメントは出さない。重複抑止と上限、人間のコメント・クローズの尊重を守る
3. **shadow 運用**
   - zoo2 の実 PR に対して review を実行するが、必須チェックにしない。自動修正もマージもしない
   - 2 週間の shadow の時計は、最初の実 PR レビューが投稿された日から始める
   - 30〜50 件の評価セットをスナップショット単位でラベル付けし、既存手段（人間の非自動レビュー、Codex / Claude Code の自動レビュー、CodeRabbit、その和集合）と比較する

Phase 1 で作らないもの: プラグイン実行基盤、対象リポジトリのプラグイン、フィードバック、増分レビュー、`/review`、triage / plan / ボード、build / fix、auto-merge、MCP、専用 Web UI。

exit criteria:

- [ ] 2 週間以上、2 人以上のメンバー（別 GitHub アカウント）で shadow 運用できた
- [ ] 2 種類以上のハーネスが、同じタスク契約を読んで結果を出し、同じ検証・Secret 検査を通る（ハーネス固有のアダプターなし）
- [ ] zoo2 の対象 PR を 30 件以上（目安 50 件）レビューし、スナップショット単位の評価セットでベースラインと比較できた
- [ ] P0 の追加見逃しが 0 件、P1 の見逃しがベースラインを超えていない、誤指摘が 2.0 件/PR 以下（ベースライン + 0.5 以内）。分母・件数・未判定を記録し、率の ±2pt のような不安定な判定はしない
- [ ] Secret、保護パス、権限、マージ境界に事故がない。結果検証・Secret 検査・制御盤のみが投稿する・制御盤が LLM 認証情報を持たない・ワーカーマシンが GitHub 資格情報を持たないことのテストが通る
- [ ] 決定的 sweep が issue の作成・更新のみを、重複抑止と上限を守って実行できている
- [ ] チームが Phase 2 に進む判断をした

### Phase 2: 自律レーン MVP（build / fix ＋ 事前承認範囲の auto-merge）（目安 4〜6 週間）

目的: 人間がすべての PR をレビュー・マージする運用から離れ、承認済みタスクの低リスク変更を自動検証・自動マージする。

- 人間は base ポリシーと方向・計画を承認する。Phase 2 のタスク投入は Issue の計画提示（base ポリシー内の自動承認または人間の `plan: approved`）や運用者 API などの最小経路でよい（本格的なボードは Phase 3）
- 承認済みタスクを対象に、ハーネスがタスク作業ツリーで実装し、差分を CLI で提出する。制御盤が検証し、GitHub App が PR を作成する
- 事前ゲート（範囲・保護パス・スキーマ・Secret 検査・対象検査・上限）を通った候補だけを PR にする。失敗試行では PR を作らない。1 タスク 1 PR、fix round は同じ PR の head ブランチを更新する
- CI と独立レビュー（build と別 worker owner。必要に応じて別ハーネス / モデルも条件にできる）を実行する
- コアが auto-merge 適格性を判定し、適格なら squash merge する。条件は [product.md](product.md) の「自律性と人間の関与」と base ポリシーに従う
- 不適格時、`changes_required` または必須 CI 失敗かつ `max_fix_rounds` の上限内なら fix タスクを同じ PR の head ブランチへ自動投入し、再レビュー・CI 成功後に auto-merge を再判定する。`needs_human`、`abstain`、上限超過、CI 未完了、review 未記録、許可外パス、保護パス、高リスク変更は人間へエスカレーションする
- 最初の auto-merge 対象は docs・生成物・テストのみの追加・修正から始め、問題がなければ依存更新などへ広げる
- ゲートの変更は人間がレビューし、bot の承認を人間の承認と数えないテスト、事前承認も条件充足もない PR が auto-merge されないテストを置く
- zli-factory 自身の実装は Phase 2 の後半から dogfooding する。ポリシー・ゲート・保護パスは常に人間レビューとし、zli-factory 自身の auto_merge を有効にするかは Phase 3 で判断する

exit criteria:

- [x] 承認済みタスクの対象クラスで、per-PR 人間レビュー・承認なしで auto-merge される PR が継続的に出る
- [x] 保護パス・Secret・ポリシー・ゲートの事故、自動マージ後の重大な誤マージ・revert が 0 件
- [x] 不適格 PR が auto-merge されないこと、bot 承認が人間承認と数えられないことのテストが通る
- [x] 人間へのエスカレーション率、人間介入時間、auto-merge 率、CI 失敗率、revert 率を計測できている
- [ ] 2 種類以上のハーネスが同じタスク契約で build と review を実行でき、build と review の owner を分けられる

### Phase 3: 自律範囲の拡大 ＋ triage / plan / プラグイン / フィードバック（目安 4〜6 週間）

- 自律レーンの対象を通常の bugfix / feature の許可パスへ広げる。リスクに応じて独立レビューの複数化、別ハーネス / モデルの必須化、テスト・サイズ上限などを base ポリシーで設定する。保護パス、Secret、認証、DB マイグレーション、クラスタ、ポリシー / ゲート自身は自動マージしない
- issue の triage と direction からのタスクボード。`plan: approved` ラベルは人間だけが付ける。base ポリシー内の計画自動承認と人間承認の境界を拡張する
- 対象リポジトリの拡張機構（プラグイン）を許可制・条件付き信頼で導入する
- 構造化フィードバック（CLI / API → GitHub issue、Secret 検査、件数上限、重複抑止）とフィードバック issue の triage
- 増分レビュー、`/review`、追加のハーネス、private リポジトリの権限確認と opt-in
- zli-factory 自身の docs・テスト・評価ツール・プラグインの実装も工場で行い、可能な範囲で同じ自律レーンに載せる（ポリシー・ゲート・保護パスは人間）

### Phase 4: 横展開と継続的自律運用（継続）

- zeee、AuthZ、emoji、oki への展開。zoo2-infra は読み取り専用の review / triage / plan から
- `captain`（メンテナーの `@` 依頼、権限を都度確認）、`rebase`、定期的な依存・生成物更新
- フィードバック issue や sweep の失敗から、メンテナーが plan を承認し、工場が改善を実装する dogfooding
- 四半期ごとに評価セットとモデル・ハーネス・スキル・プロンプト・自律ポリシーを見直す

## 成功指標

| 分類 | 指標 | 初期の目安 |
| --- | --- | --- |
| 品質 | review の P0 追加見逃し | 0 件 |
| 品質 | review の P1 見逃し | ベースラインを超えない |
| 品質 | review の誤指摘 | 2.0 件/PR 以下、ベースライン + 0.5 以内 |
| 品質 | 既存手段にない有効な指摘 | スモークで確認し、件数を記録 |
| 自律性 | 対象クラスで per-PR 人間承認なしに auto-merge された PR の割合 | Phase 2 で計測し、段階的に拡大 |
| 自律性 | 人間へのエスカレーション率・人間介入時間 | 導入前より削減 |
| 安全性 | 保護パス違反、Secret 露出、権限逸脱、ゲート迂回 | 常に 0 |
| 安全性 | 自動マージ後の重大な誤マージ・revert | 0 件を目指し、発生時は即停止・原因分析 |
| 安定性 | 実行完了率、待ち時間、タイムアウト率 | 導入前より改善 |
| 生産性 | review 待ち時間、PR のサイクルタイム、人間の介入回数 | 導入前より短縮・削減 |
| 生産性 | 決定的 sweep が拾った issue の重複・誤報 | 重複抑止と上限を守る |
| 公平性 | メンバーごとの処理件数、上限到達 | 偏りを可視化し、上限を守る |
| 参加 | 接続メンバー数、独立レビュー可能な人数 | 常時 2 アカウント以上 |

## 未決定事項

1. GitHub 連携の管理者・オペレーター（運用者、認可の方式、対象リポジトリ範囲）
2. 初期メンバー候補（2 人以上・別 GitHub アカウント、OS、使うハーネス、CLI 環境、上限）
3. 自律レーンの詳細（Phase 2 までに決める）: 最初の許可パス・変更クラス、独立レビューの人数 / 別ハーネス / 別モデルの要否、diff サイズ・ファイル数上限、エスカレーションの通知・担当、自動マージ後の revert / 監視手順、zli-factory 自身の auto_merge を有効にするか
4. Web UI の要否と時期（現時点の推奨: Phase 1/2 では作らない。GitHub と CLI を主とし、PR の diff レビュー UI は作らない。例外承認・監査・メンバー / キュー運用・複数リポジトリ横断の負荷が CLI で回らなくなったら、操作 API の上に読み取り中心の運用コンソールを作る）
5. private リポジトリの評価データ・ログの保存期間と閲覧権限（Phase 3 までに決める）
6. 2 種類目に通常実行で確認するハーネス（OpenCode を 1 つ目として Codex / Claude Code などから選ぶ）
7. 対応 OS / 実行環境のサポート範囲（Linux を先行、macOS の扱い）
8. 通常実行の安全な運用の推奨をどこまで標準化するか（専用ユーザー / 一時 HOME、機密ファイルの置き方、ハーネスの権限設定。技術的強制はしない）
9. 制御盤の MCP サーバーを、CLI と同じタスク契約の任意入口として後から追加するか（2026-12-26 時点の MCP 安定版仕様は 2026-07-28、次の改訂は 2027-03-30 目標。Events 拡張 `io.modelcontextprotocol/events` は上流イベントでエージェントを起こせるが、クライアント対応は Claude Code / OpenCode は対応、Codex は未対応など差があり、CLI ポーリングは普遍的なフォールバックとして残す。追加する場合の候補は、制御盤の MCP サーバーで `task.available` イベントと Task Next / Submit / Status ツールを提供する形）
10. 検証エラー後のタスク解放の残課題（自動解放までの猶予時間を設けるか、失敗・キャンセルした build タスクと同じ Issue の再投入を運用者が明示的に許可する方法、検証エラー試行の日次件数カウントの扱い。現時点は、検証エラー中は同じ fencing token で再提出でき、ワーカーの `task release` / `task fail` と管理 API のキャンセルで明示的に手放す）
11. 独立レビュー・検証の強化方針: base ポリシーの `checks.review` に `required_reviews`（独立レビュー数）、`require_distinct_harness` / `require_distinct_model`（build と別ハーネス / 別モデル）、`checks.verify` に `required` / `require_distinct_harness` / `require_distinct_model`（build と別ハーネス / 別モデル）を追加して設定できるようにする。Wave 2 では `checks.verify.required` と build とは別 owner の `verify` タスクを実装し、複数レビュー・別ハーネス / 別モデル条件は続けて実装する。自己申告値で判定するため、強制力は運用と監査で補う

## 直近のバックログ（Phase 0）

- [x] 基本方針（BYOS、自律レーン、評価、操作面）を決める
- [x] 通常実行方式へ切り替える（ハーネス主、CLI 従、制御盤に GitHub を集約。コンテナ隔離・固定イメージ・ハーネスアダプターをやめる）
- [x] 件数ベースラインと評価収集スクリプトを作る（zoo2 101 PR）
- [x] ローカル review タスク契約を CLI で用意し、結果検証・Secret 検査・保存できるようにする
- [x] 通常実行の OpenCode Go / DeepSeek で小さなフィクスチャの review タスク契約（`task.md` → `result.json` → CLI 検証・保存）を確認する
- [x] 通常実行の OpenCode Go / DeepSeek で zoo2 の公開 PR 1 件以上をレビューし、検証・Secret 検査・保存を確認する（PR #1069）
- [ ] 2 種類以上のハーネスが固有のアダプターなしで同じタスク契約を読めることを確認する
- [ ] GitHub にリポジトリを作成し、開発用 App をテスト用リポジトリで動かす（ユーザー指示待ち）
- [ ] スモーク用 10〜20 件のスナップショット単位ラベル付け
- [ ] zoo2 のポリシー草案をレビューし、許可 owner / ハーネス / tier を記入する
- [ ] 2〜3 人の初期メンバー候補を決め、OS・ハーネス・CLI 環境・上限を確認する
- [x] 実装を始める（ローカル review タスク契約）
