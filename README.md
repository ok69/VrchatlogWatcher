# <img src="assets/branding/vrchatlogwatcher-icon.png" width="36" height="36" alt="" /> VRChat 動画自動オープン

**VrchatlogWatcher** は、VRChatのワールドで動画が再生できないときに、元の動画ページをPCのブラウザで開くWindows向けツールです。

動画サイトの仕様変更などで「ワールドでは見られない」ときの回避策です。普段も「さっきVRChatで流れていた動画、何だったっけ？」と思ったときに、履歴から探し直せます。

### できること

- **再生エラーが出たら、ブラウザで開く**：VRChatのログに再生エラーが出たときに、元の動画ページを開きます。初期設定では、ふつうに再生できた動画は履歴に残すだけです。元のサイトでも開きたいときは、設定の「VRChatで再生できた動画もブラウザで開く」をオンにできます。
- **同じ再生タブで切り替える**：ふだんは同じタブを使い回します。切り替えられないときは案内が出るので、手動で開けます。
- **気になった動画をあとから探す**：VRChatのログに残った動画を一覧で検索し、元のページを開けます。過去ログからの取り込みにも対応しています。YamaStreamの対応ログでは元のYouTube URLを拾えます。サムネイルは最初はオフです。

### はじめかた

1. [リリースページ](https://github.com/ok69/VrchatlogWatcher/releases/latest)の **Assets** から `vrchat-url-relay.exe` をダウンロードします。
2. 好きなフォルダーに置いて起動します。詳しい使い方は[マニュアル](MANUAL.md)へ。

`config.example.json` は設定の見本です。すでに使っている方は、今の設定や履歴を上書きする必要はありません。

## 詳しい動作

動画ページは履歴から手動でも開けます。視聴回数に反映されるかどうかは動画サイト次第です。このツールは視聴を証明するものではありません。

VRChatのローカルログを監視し、許可済みの動画URLを記録します。同じ再生試行の結果を60秒以内に確認できた場合だけ自動で開きます。初期設定は明示的な失敗のみで、成功時も開く設定はオフです。読み込み中、結果不明、時間切れ、準備完了、URL解決のみでは開きません。

## 主な機能

- **ログ監視 & 自動追従**: ログファイルごとの読み取りカーソル（`log_cursors.json`）を永続化し、起動時は前回の確定オフセットから再開します（初回起動のみ既存ログ末尾 `SEEK_END` から開始）。停止中にVRChatが書き足したURLは、履歴にだけ取り込み（ブラウザは自動で開かず、自動ミュートもしません）、5分より古いものは再処理しません（`catch_up_on_startup` でOFF可）。ログファイルの同一性はOSのファイルID（Windowsはボリューム＋ファイルID、Linuxはデバイス＋inode）で判定し、同じパスでも同一性が変われば別ソース、同じ同一性での切詰め・置換は境界ハッシュで検知して新しい世代として先頭から読み直します（同一性を取得できない場合は警告を出してパス基準へフォールバック）。VRChat再起動や新しいログファイル生成時は自動的に新ファイルへ切り替えます。ログはタイムスタンプ付きヘッダー行から次のヘッダー行までを1イベントとして確定してから解析し、末尾の未確定区間（pending tail）は確定するまでURL抽出やミュート判定に使いません。不完全な書き込み行のロールバックはイベント単位（スタックトレースなどの複数行）に拡張し、UTF-8不正バイトの安全置換、ログ削除時の自動復旧にも対応しています。
- **URL抽出**: `[AVProVideo] Opening ...` / `[Video Playback] Attempting to resolve URL '...'` / `[Video Playback] Resolving URL '...'` に対応。また `[Behaviour] Entering Room: ...` からワールド名もあわせて記録します。
- **セキュリティフィルタ**: `http://` / `https://` のみ許可し、`allowed_domains` による完全一致・サブドメイン一致ホワイトリスト検証を行います（空配列時は全HTTP/HTTPS許可）。シェル経由のコマンド結合は行いません。
- **重複起動抑止（デバウンス）**: `cooldown_sec`（既定15秒）以内の同一URL再検知をスキップします。
- **単一タブ更新制御**:
  - `local_relay`（既定）: `127.0.0.1` 限定の `axum` HTTP/WebSocket中継サーバーを起動し、名前付きウィンドウターゲット (`vrchat_watch_target`) で同一視聴タブを上書き更新します（手動再遷移ボタン付き）。 WS の URL 通知は表示専用です。自動遷移は単発の `playback_fallback` で指示し、初回以降に視聴タブを参照できなければ手動操作を案内します。
  - `cdp`: Chrome DevTools Protocol (`--remote-debugging-port`) に接続し、`Page.navigate` で単一タブのURLを直接書き換えます。
  - `new_tab`: OS既定または指定ブラウザで都度開きます。
- **VRChat 再生結果連動のブラウザ自動ミュート（Windows）**:
  - 自動ミュートが有効な場合、ProTV や iwaSync3 の再生開始ログでブラウザの音声をミュートします。
  - VRChat 側の再生失敗ログ（`[AVProVideo] Error: Loading failed`、`PlayerError` 等）を検知すると、自動でブラウザのミュートを解除します。ツール終了時はミュートを元に戻します。
- **再生動画履歴 & 詳細ログモード（`playback_history.json`）**:
  - VRChat のログとは独立した `playback_history.json`（実行ファイルと同階層、最大1,000件）に再生履歴を永続保存します。各エントリには、ソース世代・バイト範囲・原文ハッシュから作るSHA-256の内容アドレスID（`event_id`）が付き、再取り込み・再起動・catch-upの再走査で同じエントリが重複しません（IDのない既存履歴は読み込み時に決定的に補完します）。
  - **詳細ログモードとサムネイル**はそれぞれ設定を保存します。`detailed_log_mode` はタイトルなどの追加情報の取得、`show_thumbnails` は履歴の画像表示を制御します。どちらも初期値は `false` です。
  - **過去ログからの履歴生成**: 画面上の「過去ログから履歴を作成」ボタンから、既存の `output_log_*.txt` 全体を走査して過去の再生履歴・ワールド名・成否を重複なく一括取り込みできます。走査はURL・ワールド・再生に関係する行だけを先に絞ってから行い（大きなログで全行を索引しない）、履歴の保存が成功した後だけ `import_checkpoints.json` に再開位置を残します。保存できない場合はエラーになり、再取り込みでやり直せます。再開位置だけ保存できない場合も、履歴自体は保存されているため、再走査しても重複しません。
  - **履歴のエクスポート（JSON / CSV）**: 画面の絞り込み条件に従って保存できます。任意で「URL・ワールド名・タイトルを伏せる」を選ぶと、同じ値は同じ置換名（`url-1`、`world-1`、`title-1` など）に置き換わります（既定はOFF）。ローカルパスやログ行番号は従来どおり含みません。
  - **連続重複履歴の折りたたみ & 検索**: 同じ URL が連続して失敗・再試行されている履歴は初期状態で自動的に1件に折りたたまれ、ボタン操作で展開・収納できます。タイトル・URL・サイト名・ワールド名での絞り込み検索にも対応しています。

## ビルド方法

Windows（リリースビルド）:

```powershell
cargo build --release
```

Windows版のビルドにはリソースコンパイラーも必要です。MSVCではWindows SDKの `rc.exe`、GNUではMinGWの `windres.exe` と `ar.exe` を使います。

生成物: `target/release/vrchat-url-relay.exe`

## 設定ファイル（`config.json`）

実行ファイルと同じディレクトリに `config.json` を配置します（初回起動時に自動生成されます）。`--config <パス>` で任意の設定ファイルパスも指定可能です。リポジトリの `config.example.json` を `config.json` としてコピーして使うこともできます。

`browser_command` にはブラウザの実行ファイルパスを指定します。スペースを含むパスは引用符で囲めますし、引数付き（例: `"C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory=Default`）でも指定できます。 自動ミュートの対象は起動コマンドの実行ファイル名（例: `chrome.exe`）です。プロファイル単位には分離されず、同じ実行ファイル名の音声セッションはすべての有効な出力デバイスで対象になり得ます。

```json
{
  "log_dir": "",
  "poll_interval_ms": 300,
  "file_check_interval_sec": 3,
  "cooldown_sec": 15,
  "allowed_domains": [
    "youtube.com",
    "youtu.be",
    "nicovideo.jp",
    "tver.jp",
    "amazon.co.jp",
    "netflix.com"
  ],
  "browser_command": "",
  "tab_control_mode": "local_relay",
  "local_server_port": 8765,
  "cdp_endpoint": "http://127.0.0.1:9222",
  "auto_mute_browser": true,
  "detailed_log_mode": false,
  "show_thumbnails": false,
  "catch_up_on_startup": true
}
```

## 使う前にひとこと

- 個人で作っている非公式ツールです。
- ログと履歴はPC内に保存します。動画ページはブラウザで開きます。動画情報やサムネイルの取得、更新確認では、それぞれのサービスに接続します。
- 配布しているEXEは未署名なので、起動時にWindowsの警告が出ることがあります。

詳しくは[マニュアルの注意点](MANUAL.md#注意点)を参照してください。

## ライセンス

MIT License（`LICENSE` を参照）
