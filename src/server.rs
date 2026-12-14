use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::history_store::{
    merge_imported_history, save_history_file, scan_past_logs, MAX_HISTORY_ENTRIES,
};
use crate::metadata::fetch_video_metadata;
use crate::models::{AppState, HistoryEntry, RelayUiMessage};

const MAX_IMPORT_ENRICH_COUNT: usize = 60;

const RELAY_HTML: &str = r#"<!DOCTYPE html>
<html lang="ja">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>VRChat 動画自動オープン</title>
  <style>
    :root {
      color-scheme: dark;
      --bg: #0f172a;
      --panel: #1e293b;
      --card-inner: #0b1220;
      --border: #334155;
      --text: #f1f5f9;
      --muted: #94a3b8;
      --accent: #38bdf8;
      --ok: #22c55e;
      --warn: #f59e0b;
      --err: #ef4444;
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      padding: 24px;
      font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
      background: var(--bg);
      color: var(--text);
      line-height: 1.5;
    }
    .container {
      max-width: 860px;
      margin: 0 auto;
      display: flex;
      flex-direction: column;
      gap: 16px;
    }
    .card {
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 12px;
      padding: 18px 20px;
    }
    .header {
      display: flex;
      justify-content: space-between;
      align-items: center;
      gap: 12px;
      flex-wrap: wrap;
    }
    .header-controls {
      display: flex;
      align-items: center;
      gap: 10px;
      flex-wrap: wrap;
    }
    h1 {
      margin: 0;
      font-size: 1.2rem;
    }
    .badge {
      display: inline-flex;
      align-items: center;
      gap: 8px;
      font-size: 0.85rem;
      padding: 4px 10px;
      border-radius: 999px;
      background: var(--card-inner);
      border: 1px solid var(--border);
    }
    .dot {
      width: 9px;
      height: 9px;
      border-radius: 50%;
      background: var(--warn);
    }
    .dot.connected { background: var(--ok); }
    .dot.disconnected { background: var(--err); }
    .mode-toggle {
      display: inline-flex;
      align-items: center;
      gap: 6px;
      font-size: 0.85rem;
      padding: 5px 12px;
      border-radius: 999px;
      border: 1px solid var(--border);
      background: var(--card-inner);
      color: var(--text);
      cursor: pointer;
      font-weight: 600;
    }
    .mode-toggle.active {
      border-color: var(--accent);
      background: rgba(56, 189, 248, 0.14);
      color: #bae6fd;
    }
    .secondary-btn {
      cursor: pointer;
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 7px 12px;
      font-size: 0.85rem;
      font-weight: 600;
      background: var(--card-inner);
      color: var(--text);
    }
    .secondary-btn:hover:not(:disabled) {
      border-color: var(--accent);
      color: #bae6fd;
    }
    .secondary-btn:disabled {
      opacity: 0.5;
      cursor: not-allowed;
    }
    .label {
      font-size: 0.85rem;
      color: var(--muted);
      margin-bottom: 6px;
    }
    .section-header {
      display: flex;
      justify-content: space-between;
      align-items: center;
      gap: 10px;
      margin-bottom: 10px;
      flex-wrap: wrap;
    }
    .history-actions {
      display: flex;
      align-items: center;
      gap: 10px;
      flex-wrap: wrap;
    }
    .search-input {
      width: 100%;
      padding: 8px 12px;
      margin-bottom: 12px;
      border-radius: 8px;
      border: 1px solid var(--border);
      background: var(--card-inner);
      color: var(--text);
      font-size: 0.9rem;
    }
    .search-input::placeholder {
      color: #64748b;
    }
    .url-box {
      word-break: break-all;
      font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
      font-size: 0.95rem;
      background: var(--card-inner);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 10px 12px;
    }
    .meta {
      margin-top: 8px;
      font-size: 0.85rem;
      color: var(--muted);
    }
    .actions {
      margin-top: 14px;
      display: flex;
      gap: 10px;
      flex-wrap: wrap;
      align-items: center;
    }
    .primary-btn {
      cursor: pointer;
      border: none;
      border-radius: 8px;
      padding: 10px 16px;
      font-size: 0.95rem;
      font-weight: 600;
      background: var(--accent);
      color: #082f49;
    }
    .primary-btn:disabled {
      opacity: 0.45;
      cursor: not-allowed;
    }
    .warning {
      display: none;
      margin-top: 12px;
      padding: 10px 12px;
      border-radius: 8px;
      border: 1px solid var(--warn);
      background: rgba(245, 158, 11, 0.12);
      color: #fde68a;
      font-size: 0.9rem;
    }
    .warning.visible { display: block; }
    .history-list {
      list-style: none;
      margin: 0;
      padding: 0;
      display: flex;
      flex-direction: column;
      gap: 10px;
      max-height: 620px;
      overflow-y: auto;
    }
    .history-empty {
      font-size: 0.88rem;
      color: var(--muted);
      padding: 6px 0;
    }
    .history-card {
      display: flex;
      gap: 14px;
      padding: 12px;
      border-radius: 10px;
      border: 1px solid var(--border);
      background: var(--card-inner);
      align-items: flex-start;
    }
    .thumb-wrap {
      flex: 0 0 144px;
      width: 144px;
      height: 81px;
      border-radius: 8px;
      overflow: hidden;
      background: #172033;
      border: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: center;
      cursor: pointer;
    }
    .thumb-wrap img {
      width: 100%;
      height: 100%;
      object-fit: cover;
      display: block;
    }
    .thumb-placeholder {
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
      gap: 4px;
      color: var(--muted);
      font-size: 0.75rem;
      padding: 6px;
      text-align: center;
    }
    .card-body {
      flex: 1;
      min-width: 0;
      display: flex;
      flex-direction: column;
      gap: 5px;
    }
    .title-btn {
      background: transparent;
      border: none;
      padding: 0;
      margin: 0;
      color: var(--text);
      font-size: 0.98rem;
      font-weight: 600;
      text-align: left;
      cursor: pointer;
      word-break: break-word;
    }
    .title-btn:hover {
      color: var(--accent);
      text-decoration: underline;
    }
    .pill-row {
      display: flex;
      gap: 6px;
      flex-wrap: wrap;
      align-items: center;
    }
    .pill {
      display: inline-block;
      font-size: 0.75rem;
      padding: 2px 8px;
      border-radius: 999px;
      border: 1px solid var(--border);
      background: var(--panel);
      color: var(--muted);
    }
    .pill.ok {
      border-color: rgba(34, 197, 94, 0.45);
      background: rgba(34, 197, 94, 0.12);
      color: #86efac;
    }
    .pill.warn {
      border-color: rgba(245, 158, 11, 0.45);
      background: rgba(245, 158, 11, 0.12);
      color: #fde68a;
    }
    .pill.loading {
      border-color: rgba(56, 189, 248, 0.4);
      background: rgba(56, 189, 248, 0.1);
      color: #bae6fd;
    }
    .sub-url {
      font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
      font-size: 0.78rem;
      color: var(--muted);
      word-break: break-all;
    }
    .log-detail {
      font-size: 0.76rem;
      color: #64748b;
      word-break: break-all;
    }
    .simple-row {
      display: flex;
      align-items: center;
      gap: 8px;
      flex-wrap: wrap;
      font-size: 0.86rem;
      color: var(--muted);
      padding: 4px 0;
    }
    .simple-link {
      background: transparent;
      border: none;
      padding: 0;
      color: var(--accent);
      font-size: 0.86rem;
      text-align: left;
      text-decoration: underline;
      cursor: pointer;
      word-break: break-all;
    }
    .group-toggle {
      cursor: pointer;
      font-size: 0.75rem;
      padding: 2px 9px;
      border-radius: 999px;
      border: 1px solid rgba(148, 163, 184, 0.35);
      background: rgba(148, 163, 184, 0.1);
      color: #cbd5e1;
    }
    .group-toggle:hover {
      border-color: var(--accent);
      color: #bae6fd;
    }
    .group-children {
      margin-top: 6px;
      padding-left: 10px;
      border-left: 2px solid var(--border);
      display: flex;
      flex-direction: column;
      gap: 4px;
    }
    .group-child-row {
      display: flex;
      align-items: center;
      gap: 8px;
      flex-wrap: wrap;
      font-size: 0.76rem;
      color: var(--muted);
    }
    @media (max-width: 600px) {
      .history-card { flex-direction: column; }
      .thumb-wrap { width: 100%; flex: none; height: 160px; }
    }
  </style>
</head>
<body>
  <div class="container">
    <div class="card">
      <div class="header">
        <h1>VRChat 動画自動オープン</h1>
        <div class="header-controls">
          <button id="detailed-mode-btn" type="button" class="mode-toggle active">詳細ログモード: ON</button>
          <div class="badge">
            <span id="status-dot" class="dot"></span>
            <span id="status-text">準備中...</span>
          </div>
        </div>
      </div>
      <p class="meta">
        このタブを開いたままにすると、VRChat で再生された動画を専用タブへ自動で開きます。
      </p>
    </div>

    <div class="card">
      <div class="label">いま届いている動画</div>
      <div id="current-url" class="url-box">待機中</div>
      <div id="current-meta" class="meta">受信時刻: -</div>
      <div id="playback-status" class="meta">音声の状態: 待機中</div>

      <div class="actions">
        <button id="manual-open-btn" type="button" class="primary-btn" disabled>動画ページを開く</button>
      </div>

      <div id="popup-warning" class="warning">
        自動起動がブロックされました。アドレスバーからポップアップを「常に許可」に設定し、「動画ページを開く」を押してください。
      </div>
    </div>

    <div class="card">
      <div class="section-header">
        <div class="label" style="margin-bottom:0;">再生動画履歴</div>
        <div class="history-actions">
          <span id="import-feedback" class="meta" style="margin-top:0;"></span>
          <button id="import-history-btn" type="button" class="secondary-btn">過去ログから履歴を作成</button>
        </div>
      </div>
      <input id="history-search" type="search" class="search-input" placeholder="タイトル・URL・サイト名で検索..." />
      <ul id="history-list" class="history-list">
        <li class="history-empty">履歴はありません</li>
      </ul>
    </div>
  </div>

  <script>
    (function () {
      const statusDot = document.getElementById("status-dot");
      const statusText = document.getElementById("status-text");
      const currentUrlEl = document.getElementById("current-url");
      const currentMetaEl = document.getElementById("current-meta");
      const playbackStatusEl = document.getElementById("playback-status");
      const manualBtn = document.getElementById("manual-open-btn");
      const popupWarning = document.getElementById("popup-warning");
      const historyList = document.getElementById("history-list");
      const detailedModeBtn = document.getElementById("detailed-mode-btn");
      const importHistoryBtn = document.getElementById("import-history-btn");
      const importFeedbackEl = document.getElementById("import-feedback");
      const historySearchEl = document.getElementById("history-search");

      const TARGET_WINDOW = "vrchat_watch_target";
      let currentUrl = "";
      let lastEventKey = null;
      let detailedLogMode = true;
      let historyEntries = [];
      let searchQuery = "";
      const expandedGroups = new Set();

      function setStatus(state, label) {
        statusDot.className = "dot " + state;
        statusText.textContent = label;
      }

      function updateDetailedModeUi(enabled) {
        detailedLogMode = Boolean(enabled);
        detailedModeBtn.textContent = detailedLogMode ? "詳細ログモード: ON" : "詳細ログモード: OFF";
        detailedModeBtn.classList.toggle("active", detailedLogMode);
        renderHistory();
      }

      function statusBadgeInfo(status, browserMuted) {
        if (status === "playing") {
          return {
            cls: "ok",
            label: browserMuted ? "VRChatで再生中（ブラウザ消音）" : "VRChatで再生"
          };
        }
        if (status === "failed") {
          return {
            cls: "warn",
            label: "VRChatで再生不可"
          };
        }
        if (status === "unknown") {
          return {
            cls: "",
            label: "履歴"
          };
        }
        return {
          cls: "loading",
          label: "確認中..."
        };
      }

      function createPlaceholderThumb(siteName) {
        const box = document.createElement("div");
        box.className = "thumb-placeholder";
        box.innerHTML = '<svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7"><rect x="2" y="4" width="20" height="16" rx="2"/><polygon points="10,9 16,12 10,15" fill="currentColor" stroke="none"/></svg>';
        const caption = document.createElement("span");
        caption.textContent = siteName || "動画";
        box.appendChild(caption);
        return box;
      }

      function matchesSearch(item, q) {
        if (!q) return true;
        const meta = item.metadata || {};
        const haystack = [
          item.url || "",
          item.detected_at || "",
          item.world_name || "",
          meta.title || "",
          meta.author || "",
          meta.site_name || ""
        ].join(" ").toLowerCase();
        return haystack.includes(q);
      }

      function groupConsecutiveEntries(items) {
        const groups = [];
        for (const item of items) {
          const last = groups[groups.length - 1];
          if (last && last[0].url === item.url) {
            last.push(item);
          } else {
            groups.push([item]);
          }
        }
        return groups;
      }

      function createGroupToggleButton(group) {
        const head = group[0];
        const isExpanded = expandedGroups.has(head.id);
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "group-toggle";
        const allFailed = group.every(function (g) { return g.playback_status === "failed"; });
        if (isExpanded) {
          btn.textContent = `折りたたむ (${group.length}件) ▲`;
        } else if (allFailed) {
          btn.textContent = `連続失敗 ${group.length}件 ▼`;
        } else {
          btn.textContent = `連続履歴 ${group.length}件 ▼`;
        }
        btn.addEventListener("click", function () {
          if (expandedGroups.has(head.id)) {
            expandedGroups.delete(head.id);
          } else {
            expandedGroups.add(head.id);
          }
          renderHistory();
        });
        return btn;
      }

      function createGroupChildrenList(group) {
        const wrap = document.createElement("div");
        wrap.className = "group-children";
        for (let i = 1; i < group.length; i++) {
          const child = group[i];
          const childBadge = statusBadgeInfo(child.playback_status, child.browser_muted);
          const row = document.createElement("div");
          row.className = "group-child-row";

          const timeEl = document.createElement("span");
          timeEl.textContent = child.detected_at;

          const badgeEl = document.createElement("span");
          badgeEl.className = "pill " + childBadge.cls;
          badgeEl.textContent = childBadge.label;

          row.appendChild(timeEl);
          row.appendChild(badgeEl);

          if (detailedLogMode) {
            const locEl = document.createElement("span");
            locEl.textContent = `${child.source_file} (${child.line_number}行目)`;
            row.appendChild(locEl);
          }

          wrap.appendChild(row);
        }
        return wrap;
      }

      function renderHistory() {
        historyList.innerHTML = "";
        const q = searchQuery.trim().toLowerCase();
        const filtered = historyEntries.filter(function (item) {
          return matchesSearch(item, q);
        });

        if (filtered.length === 0) {
          const li = document.createElement("li");
          li.className = "history-empty";
          li.textContent = historyEntries.length === 0
            ? "履歴はありません"
            : "条件に一致する動画はありません";
          historyList.appendChild(li);
          return;
        }

        const groups = groupConsecutiveEntries(filtered);

        for (const group of groups) {
          const item = group[0];
          const hasDuplicates = group.length > 1;
          const isExpanded = expandedGroups.has(item.id);
          const li = document.createElement("li");
          const badge = statusBadgeInfo(item.playback_status, item.browser_muted);

          if (!detailedLogMode) {
            li.style.display = "flex";
            li.style.flexDirection = "column";

            const mainRow = document.createElement("div");
            mainRow.className = "simple-row";
            const timeSpan = document.createElement("span");
            timeSpan.textContent = `[${item.detected_at}]`;

            const linkBtn = document.createElement("button");
            linkBtn.type = "button";
            linkBtn.className = "simple-link";
            linkBtn.textContent = (item.metadata && item.metadata.title) ? item.metadata.title : item.url;
            linkBtn.addEventListener("click", function () {
              navigateTarget(item.url);
            });

            const pill = document.createElement("span");
            pill.className = "pill " + badge.cls;
            pill.textContent = badge.label;

            mainRow.appendChild(timeSpan);
            mainRow.appendChild(linkBtn);
            mainRow.appendChild(pill);
            if (hasDuplicates) {
              mainRow.appendChild(createGroupToggleButton(group));
            }
            li.appendChild(mainRow);

            if (hasDuplicates && isExpanded) {
              li.appendChild(createGroupChildrenList(group));
            }
            historyList.appendChild(li);
            continue;
          }

          li.className = "history-card";
          const meta = item.metadata || {};

          const thumbWrap = document.createElement("div");
          thumbWrap.className = "thumb-wrap";
          thumbWrap.addEventListener("click", function () {
            navigateTarget(item.url);
          });

          if (meta.thumbnail_url) {
            const img = document.createElement("img");
            img.src = meta.thumbnail_url;
            img.alt = meta.title || "動画サムネイル";
            img.loading = "lazy";
            img.referrerPolicy = "no-referrer";
            img.addEventListener("error", function () {
              thumbWrap.innerHTML = "";
              thumbWrap.appendChild(createPlaceholderThumb(meta.site_name));
            });
            thumbWrap.appendChild(img);
          } else {
            thumbWrap.appendChild(createPlaceholderThumb(meta.site_name));
          }

          const body = document.createElement("div");
          body.className = "card-body";

          const titleBtn = document.createElement("button");
          titleBtn.type = "button";
          titleBtn.className = "title-btn";
          titleBtn.textContent = meta.title || item.url;
          titleBtn.addEventListener("click", function () {
            navigateTarget(item.url);
          });

          const pillRow = document.createElement("div");
          pillRow.className = "pill-row";

          const statusPill = document.createElement("span");
          statusPill.className = "pill " + badge.cls;
          statusPill.textContent = badge.label;
          pillRow.appendChild(statusPill);

          if (hasDuplicates) {
            pillRow.appendChild(createGroupToggleButton(group));
          }

          if (meta.site_name || meta.author) {
            const sitePill = document.createElement("span");
            sitePill.className = "pill";
            sitePill.textContent = meta.author
              ? `${meta.site_name || "動画"} • ${meta.author}`
              : meta.site_name;
            pillRow.appendChild(sitePill);
          }

          if (item.world_name) {
            const worldPill = document.createElement("span");
            worldPill.className = "pill";
            worldPill.textContent = item.world_name;
            pillRow.appendChild(worldPill);
          }

          const urlEl = document.createElement("div");
          urlEl.className = "sub-url";
          urlEl.textContent = item.url;

          const detailEl = document.createElement("div");
          detailEl.className = "log-detail";
          detailEl.textContent = `${item.detected_at}  /  ${item.source_file} (${item.line_number}行目)`;

          body.appendChild(titleBtn);
          body.appendChild(pillRow);
          body.appendChild(urlEl);
          body.appendChild(detailEl);

          if (hasDuplicates && isExpanded) {
            body.appendChild(createGroupChildrenList(group));
          }

          li.appendChild(thumbWrap);
          li.appendChild(body);
          historyList.appendChild(li);
        }
      }

      function upsertHistoryEntry(entry) {
        if (!entry) return;
        const idx = historyEntries.findIndex(function (e) { return e.id === entry.id; });
        if (idx >= 0) {
          historyEntries[idx] = entry;
        } else {
          historyEntries.unshift(entry);
          if (historyEntries.length > 1000) {
            historyEntries.pop();
          }
        }
        renderHistory();
      }

      function navigateTarget(url) {
        if (!url) return;
        const win = window.open(url, TARGET_WINDOW);
        if (!win || win.closed) {
          popupWarning.classList.add("visible");
        } else {
          popupWarning.classList.remove("visible");
          try { win.focus(); } catch (_) {}
        }
      }

      function handlePlaybackStatus(st) {
        if (!st || st.kind !== "playback_status") return;
        if (st.status === "playing") {
          playbackStatusEl.textContent = st.browser_muted
            ? "音声の状態: VRChat 側で再生中（ブラウザはミュート中）"
            : "音声の状態: VRChat 側で再生中";
        } else if (st.status === "failed") {
          playbackStatusEl.textContent = "音声の状態: VRChat 側で再生不可（ブラウザで音声再生）";
        } else {
          playbackStatusEl.textContent = st.browser_muted
            ? "音声の状態: 読み込み中（ブラウザはミュート中）..."
            : "音声の状態: 読み込み中...";
        }
      }

      function handleEvent(ev) {
        if (!ev) return;
        if (ev.kind === "playback_status") {
          handlePlaybackStatus(ev);
          return;
        }
        if (ev.kind === "history_upsert") {
          upsertHistoryEntry(ev.entry);
          return;
        }
        if (ev.kind === "history_snapshot") {
          historyEntries = Array.isArray(ev.entries) ? ev.entries : [];
          updateDetailedModeUi(ev.detailed_log_mode);
          return;
        }
        if (ev.kind === "detailed_mode") {
          updateDetailedModeUi(ev.enabled);
          return;
        }
        if (!ev.url) return;

        const key = `${ev.source_file}:${ev.line_number}:${ev.url}`;
        const nowStr = new Date().toLocaleTimeString();
        currentUrl = ev.url;
        currentUrlEl.textContent = ev.url;
        currentMetaEl.textContent = `受信時刻: ${nowStr}`;
        manualBtn.disabled = false;

        if (key === lastEventKey) {
          return;
        }
        lastEventKey = key;

        navigateTarget(ev.url);
      }

      async function loadInitialHistory() {
        try {
          const resp = await fetch("/api/history");
          if (!resp.ok) return;
          const data = await resp.json();
          historyEntries = Array.isArray(data.entries) ? data.entries : [];
          updateDetailedModeUi(data.detailed_log_mode);
          if (historyEntries.length > 0 && !currentUrl) {
            const latest = historyEntries[0];
            currentUrl = latest.url;
            currentUrlEl.textContent = latest.url;
            currentMetaEl.textContent = `受信時刻: ${latest.detected_at}`;
            manualBtn.disabled = false;
            lastEventKey = `${latest.source_file}:${latest.line_number}:${latest.url}`;
          }
        } catch (err) {
          console.error("Failed to fetch initial history:", err);
        }
      }

      detailedModeBtn.addEventListener("click", async function () {
        const nextVal = !detailedLogMode;
        updateDetailedModeUi(nextVal);
        try {
          await fetch("/api/detailed-mode", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ enabled: nextVal })
          });
        } catch (err) {
          console.error("Failed to update detailed mode:", err);
        }
      });

      importHistoryBtn.addEventListener("click", async function () {
        importHistoryBtn.disabled = true;
        importFeedbackEl.textContent = "読み込み中...";
        try {
          const resp = await fetch("/api/history/import", { method: "POST" });
          if (!resp.ok) {
            importFeedbackEl.textContent = "読み込みに失敗しました";
            return;
          }
          const data = await resp.json();
          importFeedbackEl.textContent = data.added > 0
            ? `${data.added}件を追加（全${data.total}件）`
            : `新しい履歴はありません（全${data.total}件）`;
        } catch (err) {
          importFeedbackEl.textContent = "読み込みに失敗しました";
          console.error("Failed to import history:", err);
        } finally {
          importHistoryBtn.disabled = false;
        }
      });

      historySearchEl.addEventListener("input", function () {
        searchQuery = historySearchEl.value || "";
        renderHistory();
      });

      manualBtn.addEventListener("click", function () {
        if (currentUrl) {
          navigateTarget(currentUrl);
        }
      });

      function connect() {
        const proto = location.protocol === "https:" ? "wss:" : "ws:";
        const wsUrl = `${proto}//${location.host}/ws`;
        setStatus("", "準備中...");

        const ws = new WebSocket(wsUrl);
        ws.onopen = function () {
          setStatus("connected", "準備OK（待機中）");
          loadInitialHistory();
        };
        ws.onmessage = function (msg) {
          try {
            const data = JSON.parse(msg.data);
            handleEvent(data);
          } catch (err) {
            console.error("Invalid relay payload:", err);
          }
        };
        ws.onclose = function () {
          setStatus("disconnected", "接続が切れました（再接続中...）");
          setTimeout(connect, 2000);
        };
        ws.onerror = function () {
          ws.close();
        };
      }

      loadInitialHistory();
      connect();
    })();
  </script>
</body>
</html>
"#;

#[derive(Debug, Serialize)]
struct HistoryApiResponse {
    detailed_log_mode: bool,
    entries: Vec<HistoryEntry>,
}

#[derive(Debug, Deserialize)]
struct DetailedModeRequest {
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct DetailedModeResponse {
    detailed_log_mode: bool,
}

#[derive(Debug, Serialize)]
struct ImportHistoryResponse {
    added: usize,
    total: usize,
}

/// Builds the `axum::Router` for `/`, `/ws`, `/api/history`, `/api/history/import`, and `/api/detailed-mode`.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(relay_page_handler))
        .route("/ws", get(ws_handler))
        .route("/api/history", get(history_handler))
        .route("/api/history/import", post(import_history_handler))
        .route("/api/detailed-mode", post(detailed_mode_handler))
        .with_state(state)
}

/// Binds the local relay server exclusively to `127.0.0.1:<port>`.
pub async fn bind_local_server(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(addr).await
}

async fn relay_page_handler() -> Html<&'static str> {
    Html(RELAY_HTML)
}

async fn history_handler(State(state): State<AppState>) -> Json<HistoryApiResponse> {
    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let entries = state.history.read().await.iter().cloned().collect();
    Json(HistoryApiResponse {
        detailed_log_mode: detailed,
        entries,
    })
}

async fn import_history_handler(
    State(state): State<AppState>,
) -> Result<Json<ImportHistoryResponse>, (StatusCode, String)> {
    let Some(log_dir) = state.log_dir.clone() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "VRChat log directory is not configured".to_string(),
        ));
    };

    let allowed = state.allowed_domains.clone();
    let cooldown = state.cooldown_sec;

    let candidates = tokio::task::spawn_blocking(move || scan_past_logs(&log_dir, &allowed, cooldown))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let (added, enrich_targets, snapshot, total) = {
        let mut guard = state.history.write().await;
        let mut vec: Vec<HistoryEntry> = guard.iter().cloned().collect();
        let (added, enrich_targets) = merge_imported_history(&mut vec, candidates, || {
            state.next_history_id.fetch_add(1, Ordering::SeqCst)
        });
        *guard = vec.iter().cloned().collect();
        let total = guard.len();
        (added, enrich_targets, vec, total)
    };

    if added > 0 {
        persist_history(&state).await;
    }

    let detailed = state.detailed_log_mode.load(Ordering::SeqCst);
    let _ = state.ui_tx.send(RelayUiMessage::HistorySnapshot {
        detailed_log_mode: detailed,
        entries: snapshot,
    });

    if detailed && !enrich_targets.is_empty() {
        let st = state.clone();
        tokio::spawn(async move {
            enrich_batch_metadata(st, enrich_targets.into_iter().take(MAX_IMPORT_ENRICH_COUNT).collect()).await;
        });
    }

    info!("Imported {added} playback history entries from past VRChat logs (total={total})");
    Ok(Json(ImportHistoryResponse { added, total }))
}

async fn detailed_mode_handler(
    State(state): State<AppState>,
    Json(req): Json<DetailedModeRequest>,
) -> Json<DetailedModeResponse> {
    state.detailed_log_mode.store(req.enabled, Ordering::SeqCst);
    let _ = state.ui_tx.send(RelayUiMessage::DetailedMode {
        enabled: req.enabled,
    });
    info!("Detailed log mode set to {}", req.enabled);

    if req.enabled {
        let missing: Vec<(u64, String)> = {
            let guard = state.history.read().await;
            guard
                .iter()
                .filter(|e| e.metadata.title.is_none())
                .take(MAX_IMPORT_ENRICH_COUNT)
                .map(|e| (e.id, e.url.clone()))
                .collect()
        };

        if !missing.is_empty() {
            let st = state.clone();
            tokio::spawn(async move {
                enrich_batch_metadata(st, missing).await;
            });
        }
    }

    Json(DetailedModeResponse {
        detailed_log_mode: req.enabled,
    })
}

async fn enrich_batch_metadata(state: AppState, targets: Vec<(u64, String)>) {
    let sem = Arc::new(Semaphore::new(4));
    let mut handles = Vec::with_capacity(targets.len());

    for (id, url) in targets {
        let permit = Arc::clone(&sem);
        let st = state.clone();
        handles.push(tokio::spawn(async move {
            let Ok(_guard) = permit.acquire_owned().await else {
                return;
            };
            let meta = fetch_video_metadata(&st.metadata_client, &url).await;
            let updated = {
                let mut guard = st.history.write().await;
                if let Some(entry) = guard.iter_mut().find(|e| e.id == id) {
                    entry.metadata = meta;
                    Some(entry.clone())
                } else {
                    None
                }
            };
            if let Some(entry) = updated {
                let _ = st.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }
    persist_history(&state).await;
}

/// Fetches video metadata in the background and broadcasts the updated history card.
pub async fn enrich_history_metadata(state: AppState, entry_id: u64, url: String) {
    let meta = fetch_video_metadata(&state.metadata_client, &url).await;
    let updated = {
        let mut guard = state.history.write().await;
        if let Some(entry) = guard.iter_mut().find(|e| e.id == entry_id) {
            entry.metadata = meta;
            Some(entry.clone())
        } else {
            None
        }
    };

    if let Some(entry) = updated {
        let _ = state.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
        persist_history(&state).await;
    }
}

/// Inserts a new history entry at the front of `state.history` (bounded to `MAX_HISTORY_ENTRIES`).
pub async fn push_history_entry(state: &AppState, entry: HistoryEntry) {
    {
        let mut guard = state.history.write().await;
        guard.push_front(entry.clone());
        while guard.len() > MAX_HISTORY_ENTRIES {
            guard.pop_back();
        }
    }
    let _ = state.ui_tx.send(RelayUiMessage::HistoryUpsert { entry });
    persist_history(state).await;
}

pub async fn persist_history(state: &AppState) {
    let Some(path) = state.history_path.clone() else {
        return;
    };
    let entries: Vec<HistoryEntry> = state.history.read().await.iter().cloned().collect();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = save_history_file(&path, &entries) {
            warn!("Failed to save playback history {}: {err}", path.display());
        }
    })
    .await;
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

struct ClientCountGuard {
    state: AppState,
}

impl ClientCountGuard {
    fn new(state: AppState) -> Self {
        let prev = state.connected_clients.fetch_add(1, Ordering::SeqCst);
        info!("WebSocket client connected (active={})", prev + 1);
        Self { state }
    }
}

impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        let prev = self.state.connected_clients.fetch_sub(1, Ordering::SeqCst);
        info!(
            "WebSocket client disconnected (active={})",
            prev.saturating_sub(1)
        );
    }
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let _guard = ClientCountGuard::new(state.clone());
    let mut rx = state.tx.subscribe();
    let mut status_rx = state.status_tx.subscribe();
    let mut ui_rx = state.ui_tx.subscribe();

    // Replay the latest event on connect so the very first browser launch does not
    // miss the URL that triggered opening the relay tab.
    let latest = { state.latest_event.read().await.clone() };
    if let Some(event) = latest {
        if let Ok(payload) = serde_json::to_string(&event) {
            if socket.send(Message::Text(payload)).await.is_err() {
                return;
            }
        }
    }

    let latest_status = { state.latest_status.read().await.clone() };
    if let Some(st) = latest_status {
        if let Ok(payload) = serde_json::to_string(&st) {
            if socket.send(Message::Text(payload)).await.is_err() {
                return;
            }
        }
    }

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(event) => {
                        match serde_json::to_string(&event) {
                            Ok(payload) => {
                                if socket.send(Message::Text(payload)).await.is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                warn!("Failed to serialize UrlDetectedEvent: {err}");
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("WebSocket client lagged, skipped {skipped} event(s)");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            status_result = status_rx.recv() => {
                match status_result {
                    Ok(st) => {
                        if let Ok(payload) = serde_json::to_string(&st) {
                            if socket.send(Message::Text(payload)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
            ui_result = ui_rx.recv() => {
                match ui_result {
                    Ok(msg) => {
                        if let Ok(payload) = serde_json::to_string(&msg) {
                            if socket.send(Message::Text(payload)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(_)) => {
                        debug!("Ignoring incoming WebSocket message from relay client");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::metadata::VideoMetadata;
    use crate::models::UrlDetectedEvent;

    #[tokio::test]
    async fn relay_server_serves_html_and_streams_ws_events() {
        let state = AppState::new(16);
        let first_event = UrlDetectedEvent {
            url: "https://www.youtube.com/watch?v=initial".to_string(),
            source_file: "output_log_1.txt".to_string(),
            line_number: 10,
        };
        *state.latest_event.write().await = Some(first_event.clone());

        let listener = bind_local_server(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // Verify GET / returns HTML containing target window name and controls
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("vrchat_watch_target"));
        assert!(resp.contains("manual-open-btn"));
        assert!(resp.contains("detailed-mode-btn"));
        assert!(resp.contains("import-history-btn"));
        assert!(resp.contains("groupConsecutiveEntries"));

        // Verify WebSocket connects, replays initial event, broadcasts new event, and cleans up count
        let ws_url = format!("ws://{addr}/ws");
        let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

        let msg1 = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let decoded1: UrlDetectedEvent = serde_json::from_str(&msg1.into_text().unwrap()).unwrap();
        assert_eq!(decoded1, first_event);
        assert_eq!(state.connected_clients.load(Ordering::SeqCst), 1);

        let second_event = UrlDetectedEvent {
            url: "https://youtu.be/next".to_string(),
            source_file: "output_log_1.txt".to_string(),
            line_number: 42,
        };
        state.tx.send(second_event.clone()).unwrap();

        let msg2 = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let decoded2: UrlDetectedEvent = serde_json::from_str(&msg2.into_text().unwrap()).unwrap();
        assert_eq!(decoded2, second_event);

        drop(ws);
        // Allow server handler drop guard to run
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state.connected_clients.load(Ordering::SeqCst), 0);

        server_task.abort();
    }

    #[tokio::test]
    async fn history_import_and_detailed_mode_endpoints_work() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("vrchat_srv_import_{nanos}"));
        let log_dir = temp.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("output_log_2026-12-14_22-00-00.txt"),
            "2026.12.14 22:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/g36bSA2LGpg'\n",
        )
        .unwrap();

        let mut state = AppState::with_detailed_mode(16, false);
        state.log_dir = Some(log_dir);
        state.history_path = Some(temp.join("playback_history.json"));
        state.allowed_domains = vec!["youtu.be".to_string(), "youtube.com".to_string()];

        push_history_entry(
            &state,
            HistoryEntry {
                id: 1,
                url: "https://youtu.be/manual".to_string(),
                source_file: "output_log_1.txt".to_string(),
                line_number: 100,
                detected_at: "2026/12/14 23:40:00".to_string(),
                playback_status: "playing".to_string(),
                browser_muted: true,
                world_name: Some("Test World".to_string()),
                metadata: VideoMetadata {
                    title: Some("Sample Video".to_string()),
                    author: Some("Creator".to_string()),
                    site_name: Some("YouTube".to_string()),
                    thumbnail_url: Some("https://i.ytimg.com/vi/manual/hqdefault.jpg".to_string()),
                },
            },
        )
        .await;
        state.next_history_id.store(2, Ordering::SeqCst);

        let listener = bind_local_server(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::new();
        let imported: serde_json::Value = client
            .post(format!("http://{addr}/api/history/import"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(imported["added"], 1);
        assert_eq!(imported["total"], 2);
        assert!(temp.join("playback_history.json").exists());

        let hist: serde_json::Value = client
            .get(format!("http://{addr}/api/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hist["detailed_log_mode"], false);
        assert_eq!(hist["entries"].as_array().unwrap().len(), 2);

        let toggled: serde_json::Value = client
            .post(format!("http://{addr}/api/detailed-mode"))
            .json(&serde_json::json!({ "enabled": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(toggled["detailed_log_mode"], true);
        assert!(state.detailed_log_mode.load(Ordering::SeqCst));

        server_task.abort();
        let _ = fs::remove_dir_all(&temp);
    }
}
