# accio 開発の入口

コマンドはすべて mise のタスクに集約してある（`mise tasks` で一覧、各タスクの description が説明）。Rust は `rust-toolchain.toml` の指定を使い、CI とリリースも同じツールチェーンでビルドする。

- `mise run test`: ワークスペースのテスト。NTFS テストイメージ `testdata/testfs1.ntfs`（ntfs crate 由来、512B セクタ 2MiB）に対してスキャン→索引→検索まで通す。USN 適用は偽のレコード源で検証する。
- `mise run bench`: 合成 1500 万件での検索・保存・読込のレイテンシ計測（`docs/adr/0002` の数値の再現）。
- `mise run build`: リリースビルド。`target/release/accio.exe` は非昇格で起動すると自己昇格（UAC）する。
- `mise run run`: リリースビルドして起動する。ログは `%LOCALAPPDATA%\accio\accio.log`、索引は同ディレクトリの `*.accio`。

## リリース

- Cargo のバージョンと同じ `docs/releases/v<version>.md` を PR に含め、`release-check` タスクで確認する。
- ノートは利用者に伝える変更点・修正点・必要な更新手順に絞る。実装の詳細、検証報告、作業者の情報は含めない。
- PR の CI と動作確認後にマージし、そのコミットへ対応する `v<version>` タグを push する。ビルド・配布物の検証・リリースの作成と公開は Actions が行う。下書きの手動作成やファイルの手動アップロードは行わない。
- 公開済みのタグと配布ファイルは変更しない。公開済みリリースに対する通常ワークフローの再実行は配布ファイルを上書きしない。
- ビルドは読み取り権限、公開は別ジョブの書き込み権限で実行し、公開前にチェックサムを照合する。
- `Release` の手動実行はビルドと配布物の検証だけを行い、公開しない。
- 公開済みノートの修正はファイルの PR をマージし、`Publish release notes` に対象タグを渡す。タグや配布ファイルは変更しない。
- `Repair v0.2.2 release metadata` は v0.2.2 の公開情報だけを移行する一度限りの保守処理。タグ・コミット・既存配布物のハッシュを固定して確認し、退避したファイルを Actions 名義へ引き継ぐ。移行完了後は無効化し、通常のリリースには使わない。

## 構成

- `crates/accio-ntfs`: Win32/NTFS 生アクセス（ブートセクタ、MFT レコード解釈、$MFT 一括読み、USN、ボリューム検出）。
- `crates/accio-index`: カラム指向のインメモリ索引、構築、永続化、USN 差分適用、フォルダサイズ、フォルダ索引（ディレクトリ走査）。
- `crates/accio-query`: Everything 構文パーサと並列評価器、ソート、重複検出。
- `crates/accio-app`: エンジン統括、egui GUI、トレイ/ホットキー、Everything 互換 IPC、HTTP サーバー、シェル連携。

## 昇格なしで検証できる道具

- `cargo run --release -p accio-query --example query_store -- %LOCALAPPDATA%\accio "<query>"`: 保存済み索引に対する検索と索引のヒープ使用量の概算。
- `cargo run --release -p accio-index --example repack -- <コピー元> <新規ディレクトリ>`: 実機索引のコピーを別ディレクトリへ変換し、再読込とサイズを検査する。読み取り専用のまま旧形式と新形式の起動を比較できる。
- `cargo run --release -p accio-index --example churn -- <変換後のファイル.accio> <新規ディレクトリ> 32`: 作成・改名・削除を繰り返し、再配置・保存・再読込後に行数、索引ヒープ概算、保存サイズが安定するか調べる。
- `python scripts/resident_probe.py --cache <変換後のディレクトリ> --output target/resident.json --bench-search --broad --bursts 3`: 1 文字検索を含めて検索・待機を 3 回繰り返す。別インスタンスで起動・待機・検索直後・再待機の private bytes と working set、検索の初回と反復時間を記録する。開発用データや計測ログには個人情報が含まれ得るため公開しない。
- `ACCIO_NO_ELEVATE=1`: 読み取り専用で GUI を起動（保存済み索引のみ、更新なし）。`-s <query>` `-sort size-descending` `-instance <name>` `-startup` を併用できる。
- `ACCIO_DATA_DIR=<dir>`: 設定・索引・ログの置き場所を切り替える（`folders=` だけ書いた ini を置けばフォルダ索引だけで起動できる）。
- Everything 公式の `es.exe` に `-instance <name>` を付けると IPC 経由で検索・列・ソート・EFU 出力が確認できる。
- `ACCIO_SHELLMENU_PROBE=<path>`: シェルコンテキストメニューの構築だけを試して終了する。
- `ACCIO_PREVIEW_PROBE=<path>` / `ACCIO_DND_PROBE=a;b` / `ACCIO_BULK_PREVIEW=find|repl|regex|case|p1;p2`: プレビュー読み込み・CF_HDROP 往復・一括リネームの置換を試して終了する。
- `-instance <name>` で起動した accio には、同じ `-instance` を付けた 2 つ目の accio から `-s` `-new-tab` `-toggle-window` `-exit` `-reindex` `-save-db` を転送できる。
- `ACCIO_FONT_Y=<f32>`: 日本語フォントのベースライン補正を試す。
- `python -I scripts/etp_client.py <host> <port> "<query>" [user] [password]`: ETP サーバーを Everything 1.4 クライアントと同じ手順で叩き、ftplib で LIST/MLSD も試す。
- `python -I scripts/ipc3_journal.py <instance>`: 索引ジャーナル（READ_JOURNAL ストリーム）を読む。`ACCIO_JOURNAL_PROBE=1` で合成の変更 3 件が入る。
- `python -I scripts/ipc3_client.py <instance> "<query>"`: Everything 1.5 SDK3 互換の IPC v3（名前付きパイプ）を SDK3 と同じ符号化で叩く。

## 常駐時の負荷と終了

`probe-resident` タスクで、保存済み索引を使って常駐時の負荷と非表示中の終了を検証する。既定では昇格せず、ユーザーの設定と索引には触れない。実際の USN 更新を検証する場合は、管理者権限の端末から `--live-usn` を指定する。音飛びは、問題の起きたデバイスで別途確認する。

## 文字入力と逐次検索の検証

`probe-typing` タスクは保存済み索引のコピーを使い、Windows の実キー入力から検索欄の更新・レンダリングまでを測定する。ロックされていないデスクトップが必要で、別アプリにフォーカスが移ると入力を中止する。文字の欠落、検索結果の未更新、入力遅延、IPC との最終件数の不一致を失敗として扱う。

`--scripted` は egui イベントによる検証で、OS のキー入力経路は検証しない。`--floating`、`--sort`、`--screenshot` で表示形態・ソート・画像保存を指定できる。`ACCIO_UI_TRACE=<path>` は更新処理の時間と GPU スクリーンショット応答までの時間を記録する。後者はレンダリングを含む上限値で、ディスプレイ上の実際の表示時刻ではない。

## 権限分離（インデクサ）の試し方

`accio -indexer` はウィンドウなしのインデクサ。UI 側は accio.ini に `use_indexer=1` を書くと昇格せずに起動し、索引ファイルの更新を追従する。
非昇格で試すには `ACCIO_NO_ELEVATE=1 ACCIO_DATA_DIR=<dir>` と `folders=` で両方を起動し、`es.exe -instance ui` と `-instance accio-indexer` で件数を比べる。

## 昇格が必要な経路の検証

MFT スキャンと USN 追従は管理者権限でしか動かない。`scripts/dev-relaunch.ps1` を最高権限のタスク（`accio-dev`）として登録しておくと、
非昇格のセッションから `schtasks /Run /TN accio-dev` で「停止 → リリースビルド → 起動」が回せる。結果は `accio.log` で確認する。

## 検証の考え方（0.x）

内部モジュールの回帰テストは最小限にし、外側で検証する。

1. ユニット: 構文パーサ（`accio-query` の `#[cfg(test)]`）。
2. イメージ E2E: テストイメージで MFT 解釈〜検索の正しさ、USN 適用（`cargo test`）。管理者権限不要。
3. ライブ E2E（管理者権限が必要）: 実機で起動し、`accio.log` の各ボリュームのスキャン時間・件数、ステータスバーの「検索可能まで N s」、USN 反映（ファイルを作って検索に出るか）を確認する。
