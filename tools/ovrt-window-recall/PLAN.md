# OVR Toolkit Window Recall — prototype plan
Target: Draft PR #15 baseline 372bf37ae2af01dd8d5beb0a339b040cbc52e35d plus existing HUD-only local work; do not modify those seven files.
- Use actual Windows HWND selected by the user, one role for management and one for video.
- Create only an OVR window-capture overlay, not another browser/player. Explicit setup only; no effect on Watcher navigation, relay state, or audio.
- Main buttons only bring already assigned overlay IDs to the user. Revalidate HWND and UID and window-capture type. No replacement on uncertainty. No persistent UID or automatic reopen.
- Test controller first with a fake API (normal, duplicate, stale HWND and UID, changed type, timeout/uncertain creation, concurrent actions).
- Use official Custom Apps entry package, pinned MIT helper with attribution; use local HTML only. Verify fixture in Chromium and report actual OVR runtime separately.
- Do not install in live OVR Toolkit or enable its window-title permission without separate confirmation if needed.
