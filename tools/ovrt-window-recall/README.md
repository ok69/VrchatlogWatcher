# VrchatlogWatcher Window Recall — OVR Toolkit Custom App PoC

目的：VRChat中に既存の管理画面と視聴窓を最小の操作で呼び戻す。**再生の主導は既存のVrchatlogWatcherとブラウザのまま**。本品は動画のURL、ブラウザの起動/タブ生成、プレイヤー、音声、Watcher API、OSCを操作しない。

## 実機試験（未実施）
1. SteamVR / OVR Toolkitを起動。標準Window List/プロフィールで同じ操作を行い、比較基準（呼び出しに必要な操作数、時間）を取得する。
2. 既存の管理画面と視聴に使うブラウザを別々のOSウィンドウとして準備する。動画の代わりに最初はタイトルの異なる無音のローカルfixtureを2つ使用。
3. OVR ToolkitのLocalCustomAppsに新規ディレクトリを作成し、app/直下のentry.txt、icon.png、thumbnail.png、html/をコピー。permissions.jsonは配布せず、初回実行時にToolkitが作成する。ウィンドウ一覧を取得する権限のみ必要。既存設定や素材は変更しない。
4. Custom Appを開き、一覧更新、既存の同じ捕捉オーバーレイがないことを確認し、管理/視聴窓を別々に選んで割当。どちらもWindow capture(type=2)であり、視聴側Eco Mode OFF、管理側ONの設定を要求。APIの種類読戻しは内容の画素一致を保証しない。
5. 2つの大ボタンで呼び出し。各5回以上、同じUID・HWNDの対応、OSウィンドウ増加なし、呼び戻しの操作回数・時間、VR Viewで両窓の内容が正しいことを記録。実HMDコントローラーとSimulator Modeは区別。
6. 視聴窓のタイトルをA→B→Aに変え、同一捕捉を維持するか。対象を閉じ、再作成が勝手に生じず、正しい旧窓の終了確認後に再割当できるか。視聴音声は別途Windows/HMDで確認し、VRChat本体操作は別の明示的スコープで行う。
7. 試作を閉じ、作成したオーバーレイをWindow Listで閉じる。追加フォルダを退避し、既存のOVR設定・Watcherに影響がないことを確認。

## 仕様に基づく制約
- Window captureはOSウィンドウでありブラウザの任意タブではない。前面タブ/画面の表示内容を捕捉する。既存のWindowProxyを切らずに個別ウィンドウ化できるかは実機確認が必要。失った場合はWatcher既存の手動復帰手順。
- 呼び戻し時は現在のHWND一覧、UID一覧、捕捉種類を再照合する。公式APIには現在割り当てられたHWNDの読戻しがない。タイトル変更を許容する同一セッション内の実験であり、OSハンドル再利用/別操作による捕捉先変更を完全に識別することはできない。実画面を確認し、不正な表示時は閉じる。
- 初回の割当はユーザーの選択によってのみオーバーレイを作成する。オーバーレイが閉じた場合に自動生成しない。作成結果不明時は再試行しない。古い窓をWindow Listで確認し、必要に応じて閉じた後、アプリを開き直す。shouldSave=false、UIDの永続保存なし。外部で作成したオーバーレイはAPIで確実に同定できないため初回セットアップ前にユーザーが確認。
- ホストのBringToMe/SetContentsに文書化された完了描画ACKはない。UIは「要求しました」と表示する。Windows本体やSteamVRの起動/再生を操作しない。
- 現状はツールキットのWindow Listから呼び出せることを省操作化するPoC。物理HMDの使い勝手と更新設定の効果が成立した場合にのみ製品化・配布設計へ進む。

## 検証コマンド
node --test tools/ovrt-window-recall/tests/*.test.cjs

実Chromium（別の一時プロファイル、ローカルデータのみ）で360/720 CSS pxの描画・操作を検証。OVR SDKの注入関数のみfixtureに置換した診断であり、実際のOVR Toolkitの描画ではない。

## ソース
- OVR Toolkit公式 [Custom Apps](https://wiki.ovrtoolkit.co.uk/#/CustomApps)（Spawning overlays / API / Events / Constants / Simulator Mode）
- [Window Settings](https://wiki.ovrtoolkit.co.uk/#/WindowSettings)（Eco Mode）
- MIT ovrt-helper.js: https://github.com/jangxx/ovrt-helper/blob/6d8bc98ed87a7f9f193ea3a95eb293b6e95a4675/ovrt-helper.js  (Git blob 47cdc8b6d9a56579dc64ed1da6db1b3fd33d99fb; SHA-256 37339e75c3932d0d181f2ec75c3252cd0ffddd767d93754a3a3a9a3d4c1bbe87)。ライセンス全文はファイル先頭に保持。配布時は上流の著作権表記を維持する。
- UIはnative HTML、48px以上の操作領域、テキストありの状態、360/720px reflow。VRには実角度/距離が関わるためCSS pxのみでVR実機受入を主張しない。
