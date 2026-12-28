//! Black-box integration tests for vrchat-url-relay.
//!
//! Each test spawns the real binary with `--config` pointing at a temp dir,
//! feeds it mocked VRChat `output_log_*.txt` lines, and asserts on the
//! observable behaviour: WebSocket relay events, the `/api/history` endpoint,
//! the persisted `playback_history.json`, and the browser-launch command.
//!
//! Cross-platform (Linux + Windows): the browser-command recorder is
//! platform-selected (see `recorder_command`). The Windows-only pieces
//! (WASAPI browser auto-mute, CDP against a real Chrome) are out of scope
//! here and are covered by the unit tests where possible.

use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const SEED_LOG: &str = "2026.12.15 00:00:00 Log - VRChat started\n";

fn unique_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("vrchat_it_{name}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Builds the `browser_command` for a test instance: a recorder script
/// that appends its URL arguments to `opened_file` (passed as argv[1]).
/// Paths are double-quoted so temp dirs containing spaces survive the
/// quote-aware `split_command` in `browser.rs` (backslashes are literal
/// inside quotes there).
#[cfg(unix)]
fn recorder_command(dir: &PathBuf, opened_file: &PathBuf) -> String {
    let recorder = dir.join("record.sh");
    fs::write(&recorder, "#!/bin/sh\nout=\"$1\"; shift; echo \"$@\" >> \"$out\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();
    format!("\"{}\" \"{}\"", recorder.display(), opened_file.display())
}

/// Probes for a Python launcher on Windows (`py` first, then `python`).
#[cfg(windows)]
fn python_command() -> &'static str {
    for candidate in ["py", "python"] {
        if Command::new(candidate)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return candidate;
        }
    }
    panic!("no Python launcher found (tried `py` and `python`); the browser-command recorder needs one");
}

#[cfg(windows)]
fn recorder_command(dir: &PathBuf, opened_file: &PathBuf) -> String {
    let recorder = dir.join("record.py");
    fs::write(
        &recorder,
        r#"import sys
with open(sys.argv[1], "a", encoding="utf-8") as f:
    f.write(" ".join(sys.argv[2:]) + "\n")
"#,
    )
    .unwrap();
    format!(
        "{} \"{}\" \"{}\"",
        python_command(),
        recorder.display(),
        opened_file.display()
    )
}

fn is_url_event(v: &Value, url: &str) -> bool {
    v.get("url").and_then(|u| u.as_str()) == Some(url)
        && v.get("line_number").is_some()
        && v.get("kind").is_none()
}

fn is_status(v: &Value, status: &str) -> bool {
    v.get("kind").and_then(|k| k.as_str()) == Some("playback_status")
        && v.get("status").and_then(|s| s.as_str()) == Some(status)
}

/// Current local wall-clock time as a VRChat log timestamp
/// (`YYYY.MM.DD HH:MM:SS`). VRChat timestamps are local time, and the tool
/// ages catch-up events against the same local clock, so this helper reads
/// the system local time on both platforms.
fn now_log_timestamp() -> String {
    #[cfg(unix)]
    {
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                panic!("localtime_r failed");
            }
            format!(
                "{:04}.{:02}.{:02} {:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            )
        }
    }
    #[cfg(windows)]
    {
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!(
            "{:04}.{:02}.{:02} {:02}:{:02}:{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        panic!("unsupported platform for local log timestamps")
    }
}

/// `2026.12.16 10:00:00` -> `2026/12/16 10:00:00` (history display form).
fn log_timestamp_to_display(stamp: &str) -> String {
    stamp.replace('.', "/")
}

fn spawn_child(dir: &PathBuf, config_path: &PathBuf) -> Child {
    let stdout_file = fs::File::create(dir.join("server-stdout.log")).unwrap();
    let stderr_file = fs::File::create(dir.join("server-stderr.log")).unwrap();
    // Cargo provides the exact target path, including the Windows .exe suffix.
    let mut command = Command::new(std::env::var_os("WATCHER_TEST_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_vrchat-url-relay").into()));
    #[cfg(windows)]
    command.env("APPDATA", dir);
    command
        .arg("--config")
        .arg(config_path)
        .env("RUST_LOG", "info")
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn vrchat-url-relay")
}

/// A running binary instance with a mocked log dir and a recorder script
/// standing in for the browser command.
struct TestApp {
    // Windows enforces one instance per logon session. Hold through child.wait().
    #[cfg(windows)]
    _instance: tokio::sync::MutexGuard<'static, ()>,
    dir: PathBuf,
    port: u16,
    log_file: PathBuf,
    opened_file: PathBuf,
    config_path: PathBuf,
    child: Child,
    ws: Option<WsStream>,
    http: reqwest::Client,
}

impl TestApp {
    async fn spawn(name: &str, seed_log: &str) -> Self {
        #[cfg(windows)]
        static INSTANCE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        #[cfg(windows)]
        let instance = INSTANCE.lock().await;
        let dir = unique_dir(name);
        let logs_dir = dir.join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let log_file = logs_dir.join("output_log_2026-12-15_00-00-00.txt");
        fs::write(&log_file, seed_log).unwrap();

        let port = free_port();
        let opened_file = dir.join("opened.txt");
        // Recorder script: stands in for the browser, logs every URL it is
        // asked to open. It takes the output file as argv[1]; the URL(s)
        // follow. Cross-platform: a `.sh` recorder cannot start on Windows
        // (os error 193), so Windows uses a Python recorder instead; the
        // launcher is probed (`py`, then `python`).
        let browser_command = recorder_command(&dir, &opened_file);

        let config = serde_json::json!({
            "schema_version": 2,
            "notifications": { "enabled": false },
            "updates": { "check_on_startup": false },
            "ui": { "open_on_first_launch": false },
            "log_dir": logs_dir.to_string_lossy(),
            "poll_interval_ms": 50,
            "file_check_interval_sec": 1,
            "cooldown_sec": 3,
            "allowed_domains": ["youtube.com", "youtu.be", "nicovideo.jp", "tver.jp"],
            "browser_command": browser_command,
            "tab_control_mode": "local_relay",
            "local_server_port": port,
            "cdp_endpoint": "http://127.0.0.1:9222",
            "auto_mute_browser": false,
            "detailed_log_mode": false
        });
        let config_path = dir.join("config.json");
        fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

        let child = spawn_child(&dir, &config_path);

        let app = Self {
            #[cfg(windows)]
            _instance: instance,
            dir,
            port,
            log_file,
            opened_file,
            config_path,
            child,
            ws: None,
            http: reqwest::Client::new(),
        };
        app.wait_for_server().await;
        app
    }

    /// Stops the binary (the log directory, history and cursor files stay).
    fn stop(&mut self) {
        self.ws = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Rewrites `config.json` with a fresh port and starts the binary again
    /// on the same directory, as a user restart would.
    async fn restart(&mut self) {
        self.stop();
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&self.config_path).unwrap()).unwrap();
        let port = free_port();
        config["local_server_port"] = Value::from(port);
        fs::write(
            &self.config_path,
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        self.port = port;
        self.child = spawn_child(&self.dir, &self.config_path);
        self.wait_for_server().await;
    }

    fn cursor_file(&self) -> PathBuf {
        self.dir.join("log_cursors.json")
    }

    fn server_log_tail(&self) -> String {
        let mut out = String::new();
        for name in ["server-stdout.log", "server-stderr.log"] {
            if let Ok(text) = fs::read_to_string(self.dir.join(name)) {
                let start = text.ceil_char_boundary(text.len().saturating_sub(2000));
                out.push_str(&format!("\n--- {name} (tail) ---\n{}", &text[start..]));
            }
        }
        out
    }

    async fn wait_for_server(&self) {
        let url = format!("http://127.0.0.1:{}/", self.port);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(resp) = self.http.get(&url).send().await {
                // The listener can be ready before the watcher seeks to EOF.
                // Appending earlier would turn the test input into old history.
                if resp.status().is_success()
                    && fs::read_to_string(self.dir.join("server-stdout.log"))
                        .is_ok_and(|log| log.contains("Watching log file:"))
                {
                    return;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "relay server did not come up on port {}{}",
                    self.port,
                    self.server_log_tail()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn append_log(&self, lines: &str) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&self.log_file)
            .unwrap();
        f.write_all(lines.as_bytes()).unwrap();
        f.flush().unwrap();
    }

    async fn connect_ws(&mut self) {
        let url = format!("ws://127.0.0.1:{}/ws", self.port);
        let (mut ws, _) = connect_async(&url).await.expect("ws connect");
        let csrf = self.csrf_token().await;
        ws.send(Message::Text(serde_json::json!({"kind":"driver_ready","has_target":false,"csrf":csrf}).to_string()))
            .await.expect("register driver");
        self.ws = Some(ws);
    }

    /// Reads the next parsed text message, skipping non-text frames.
    async fn next_ws_value(&mut self) -> Option<Value> {
        let ws = self.ws.as_mut().expect("ws not connected");
        loop {
            match ws.next().await? {
                Ok(Message::Text(text)) => return serde_json::from_str(&text).ok(),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    async fn wait_ws(&mut self, dur: Duration, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out waiting for WS message{}",
                    self.server_log_tail()
                );
            }
            match timeout(remaining, self.next_ws_value()).await {
                Ok(Some(v)) if pred(&v) => return v,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("ws closed while waiting for message"),
                Err(_) => panic!(
                    "timed out waiting for WS message{}",
                    self.server_log_tail()
                ),
            }
        }
    }

    /// Collects all WS messages arriving within `dur`.
    async fn drain_ws(&mut self, dur: Duration) -> Vec<Value> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match timeout(remaining, self.next_ws_value()).await {
                Ok(Some(v)) => out.push(v),
                _ => break,
            }
        }
        out
    }

    /// Fetches the per-process CSRF token embedded in the relay page.
    /// Required for mutation APIs (POST /api/history/import etc.) since
    /// the Stage 0 admin-API defense.
    async fn csrf_token(&self) -> String {
        let html = self
            .http
            .get(format!("http://127.0.0.1:{}/", self.port))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let marker = "name=\"csrf-token\" content=\"";
        let start = html.find(marker).expect("csrf meta tag") + marker.len();
        let end = html[start..].find('"').expect("csrf token end") + start;
        html[start..end].to_string()
    }

    async fn history(&self) -> Value {
        self.http
            .get(format!("http://127.0.0.1:{}/api/history", self.port))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn wait_history(&self, dur: Duration, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let h = self.history().await;
            if pred(&h) {
                return h;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for history condition; last history: {h}{}",
                    self.server_log_tail()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn history_file(&self) -> PathBuf {
        self.dir.join("playback_history.json")
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn youtube_url_reaches_ws_and_history() {
    let mut app = TestApp::spawn("yt", SEED_LOG).await;
    app.connect_ws().await;
    // Let the WS client count register before the URL arrives.
    tokio::time::sleep(Duration::from_millis(200)).await;

    app.append_log("2026.12.15 00:00:01 Log        -  [Behaviour] Entering Room: Test World\n");
    app.append_log(
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://www.youtube.com/watch?v=dQw4w9WgXcQ\n",
    );

    let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    let ev = app
        .wait_ws(Duration::from_secs(5), |v| is_url_event(v, url))
        .await;
    assert_eq!(ev["source_file"], "output_log_2026-12-15_00-00-00.txt");

    let hist = app
        .wait_history(Duration::from_secs(5), |h| {
            // The API exposes the in-memory entry before the background file rename.
            app.history_file().is_file()
                && h["entries"]
                    .as_array()
                    .map(|e| e.iter().any(|x| x["url"] == url))
                    .unwrap_or(false)
        })
        .await;
    let entry = hist["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["url"] == url)
        .unwrap();
    assert_eq!(entry["playback_status"], "loading");
    assert_eq!(entry["world_name"], "Test World");
    assert_eq!(entry["metadata"]["site_name"], "YouTube");
    assert_eq!(
        entry["metadata"]["thumbnail_url"],
        "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
    );

    // Persisted on disk next to config.json.
    let disk: Value =
        serde_json::from_str(&fs::read_to_string(app.history_file()).unwrap()).unwrap();
    assert!(disk
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["url"] == url));
}

#[tokio::test]
async fn disallowed_domain_is_ignored() {
    let mut app = TestApp::spawn("disallowed", SEED_LOG).await;
    app.connect_ws().await;
    app.append_log("[Video Playback] Resolving URL 'https://evil.example/video.mp4'\n");

    let msgs = app.drain_ws(Duration::from_secs(2)).await;
    assert!(
        !msgs
            .iter()
            .any(|v| is_url_event(v, "https://evil.example/video.mp4")),
        "disallowed URL must not produce a relay event: {msgs:?}"
    );
    let hist = app.history().await;
    assert_eq!(hist["entries"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn duplicate_url_within_cooldown_sent_once() {
    let mut app = TestApp::spawn("dup", SEED_LOG).await;
    app.connect_ws().await;
    // Let the WS client subscribe before the URL arrives: the dispatcher
    // broadcasts on state.tx, and an event sent before the handler
    // subscribes is lost for that client (the first Windows run lost the
    // race here and saw 0 events).
    tokio::time::sleep(Duration::from_millis(200)).await;
    let line =
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://youtu.be/dup123\n";
    app.append_log(line);
    app.append_log(line);

    let msgs = app.drain_ws(Duration::from_secs(2)).await;
    let events: Vec<_> = msgs
        .iter()
        .filter(|v| is_url_event(v, "https://youtu.be/dup123"))
        .collect();
    assert_eq!(events.len(), 1, "duplicate URL must be debounced: {msgs:?}");
}

#[tokio::test]
async fn playback_success_flips_status_to_playing() {
    let mut app = TestApp::spawn("success", SEED_LOG).await;
    app.connect_ws().await;
    // Let the WS client subscribe before the URL arrives (see dup test).
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.append_log(
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://youtu.be/ok123\n",
    );
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://youtu.be/ok123")
    })
    .await;

    app.append_log("2026.12.15 00:00:03 Debug - [iwaSync3] The video has started playing.\n");
    app.wait_ws(Duration::from_secs(5), |v| is_status(v, "playing"))
        .await;

    let hist = app
        .wait_history(Duration::from_secs(5), |h| {
            h["entries"].as_array().map(|e| {
                e.iter().any(|x| {
                    x["url"] == "https://youtu.be/ok123" && x["playback_status"] == "playing"
                })
            })
            .unwrap_or(false)
        })
        .await;
    assert_eq!(hist["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn playback_failure_flips_status_to_failed() {
    let mut app = TestApp::spawn("failure", SEED_LOG).await;
    app.connect_ws().await;
    // Let the WS client subscribe before the URL arrives (see dup test).
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.append_log(
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://youtu.be/bad123\n",
    );
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://youtu.be/bad123")
    })
    .await;

    app.append_log("2026.12.15 00:00:03 Error - [AVProVideo] Error: Loading failed. File not found\n");
    app.wait_ws(Duration::from_secs(5), |v| is_status(v, "failed"))
        .await;

    let hist = app
        .wait_history(Duration::from_secs(5), |h| {
            h["entries"].as_array().map(|e| {
                e.iter().any(|x| {
                    x["url"] == "https://youtu.be/bad123" && x["playback_status"] == "failed"
                })
            })
            .unwrap_or(false)
        })
        .await;
    assert_eq!(hist["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn only_a_matching_failure_can_request_navigation() {
    let mut app = TestApp::spawn("fallback", SEED_LOG).await;
    app.connect_ws().await;
    app.append_log(concat!(
        "2026.12.15 00:00:01 Log - [AVProVideo] Opening https://youtu.be/one\n",
        "2026.12.15 00:00:02 Log - [iwaSync3] The video has started playing.\n",
        "2026.12.15 00:00:03 Error - [AVProVideo] Error: Loading failed.\n",
        "2026.12.15 00:00:04 Log - [AVProVideo] Opening https://youtu.be/two\n",
        "2026.12.15 00:00:05 Log - [iwaSync3] The video is ready.\n",
        "2026.12.15 00:00:06 Error - [AVProVideo] Error: Loading failed. https://youtu.be/one\n",
        "2026.12.15 00:00:07 Error - [AVProVideo] Error: Loading failed.\n",
        "2026.12.15 00:01:05 Error - [AVProVideo] Error: Loading failed. https://youtu.be/two\n",
    ));
    let data = app.drain_ws(Duration::from_secs(2)).await;
    assert!(data.iter().any(|v| is_status(v, "playing")));
    assert!(data.iter().any(|v| is_url_event(v, "https://youtu.be/two")));
    assert!(!data.iter().any(|v| v["kind"] == "playback_fallback" || is_status(v, "failed")));
    app.append_log(concat!(
        "2026.12.15 00:02:00 Log - [Video Playback] Attempting to resolve URL 'https://youtu.be/three'\n",
        "2026.12.15 00:02:01 Log - [Video Playback] URL 'https://youtu.be/three' resolved to 'https://manifest.googlevideo.com/synthetic'\n",
        "2026.12.15 00:02:02 Error - [AVProVideo] Error: Loading failed.\n",
        "2026.12.15 00:02:03 Error - [AVProVideo] Error: Loading failed.\n",
        "2026.12.15 00:02:04 Log - Test log event boundary.\n",
    ));
    let data = app.drain_ws(Duration::from_secs(2)).await;
    let requests: Vec<_> = data.iter().filter(|v| v["kind"] == "playback_fallback").collect();
    assert_eq!(requests.len(), 1, "{data:?}");
    assert_eq!(requests[0]["event"]["url"], "https://youtu.be/three");
    assert!(!data.iter().any(|v| is_status(v, "playing")));
    app.append_log(concat!(
        "2026.12.15 00:02:05 Log - [AVProVideo] Opening https://denied.example/video\n",
        "2026.12.15 00:02:06 Error - [AVProVideo] Error: Loading failed.\n",
    ));
    assert!(!app.drain_ws(Duration::from_millis(800)).await.iter().any(|v| v["kind"] == "playback_fallback"));
    assert!(!app.opened_file.exists());
}

// Synthetic-only scenario inspired by vrclog-adapters yamaplayer TestVideoError.
// The input/delivery URL distinction and correlation rules are those of this project.
const YAMA_NUMERIC_FAILURE: &str = concat!(
    "2026.12.15 00:00:01 Log - [Video Playback] Attempting to resolve URL 'https://youtu.be/TESTVID0001'\n",
    "2026.12.15 00:00:02 Log - [Video Playback] URL 'https://youtu.be/TESTVID0001' resolved to 'https://manifest.googlevideo.com/synthetic'\n",
    "2026.12.15 00:00:03 Log - [AVProVideo] Opening https://manifest.googlevideo.com/synthetic\n",
    "2026.12.15 00:00:04 Error - [YamaStream] [1] Video error: 500.\n",
    "2026.12.15 00:00:05 Error - [YamaStream] [1] Video error: 500.\n",
    "2026.12.15 00:00:06 Log - Synthetic event boundary.\n",
);
#[tokio::test]
async fn yama_numeric_failure_live_recovers_original_url_once() {
    let mut app = TestApp::spawn("yama-numeric-live", SEED_LOG).await;
    app.connect_ws().await;
    // Ensure the live WS subscription is established and the test is not a catch-up.
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.append_log(YAMA_NUMERIC_FAILURE);
    let data = app.drain_ws(Duration::from_secs(2)).await;
    assert!(data.iter().any(|v| is_url_event(v, "https://youtu.be/TESTVID0001")), "source not detected: {data:?}");
    assert!(!data.iter().any(|v| is_url_event(v, "https://manifest.googlevideo.com/synthetic")), "delivery URL leaked: {data:?}");
    let requests: Vec<_> = data.iter().filter(|v| v["kind"] == "playback_fallback").collect();
    let hist = app.history().await;
    assert_eq!(requests.len(), 1, "expected one correlated fallback, got WS {data:?}; history {hist}");
    assert_eq!(requests[0]["event"]["url"], "https://youtu.be/TESTVID0001");
    assert_eq!(hist["entries"].as_array().unwrap().len(), 1);
    assert_eq!(hist["entries"][0]["url"], "https://youtu.be/TESTVID0001");
    assert_eq!(hist["entries"][0]["playback_status"], "failed");
    assert!(!app.opened_file.exists());
}

#[tokio::test]
async fn yama_numeric_failure_import_recovers_original_url_without_navigation() {
    let seed = format!("{SEED_LOG}{YAMA_NUMERIC_FAILURE}");
    let app = TestApp::spawn("yama-numeric-import", &seed).await;
    let token = app.csrf_token().await;
    let response = app.http
        .post(format!("http://127.0.0.1:{}/api/history/import", app.port))
        .header("X-CSRF-Token", token).send().await.unwrap();
    assert!(response.status().is_success());
    let imported: Value = response.json().await.unwrap();
    assert_eq!(imported["added"], 1);
    let hist = app.history().await;
    assert_eq!(hist["entries"].as_array().unwrap().len(), 1);
    assert_eq!(hist["entries"][0]["url"], "https://youtu.be/TESTVID0001");
    assert_eq!(hist["entries"][0]["playback_status"], "failed");
    assert!(!app.opened_file.exists(), "past import must not navigate");
}

#[tokio::test]
async fn yama_numeric_failure_preserves_ambiguity_guard() {
    let mut app = TestApp::spawn("yama-numeric-ambiguous", SEED_LOG).await;
    app.connect_ws().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.append_log(concat!(
        "2026.12.15 00:00:01 Error - [YamaStream] [1] Video error: 500.\n",
        "2026.12.15 00:00:02 Log - [AVProVideo] Opening https://youtu.be/TESTVID0001\n",
        "2026.12.15 00:00:03 Log - [AVProVideo] Opening https://youtu.be/TESTVID0002\n",
        "2026.12.15 00:00:04 Error - [YamaStream] [1] Video error: 500.\n",
        "2026.12.15 00:00:05 Log - Synthetic event boundary.\n",
    ));
    let data = app.drain_ws(Duration::from_secs(2)).await;
    assert!(data.iter().any(|v| is_url_event(v, "https://youtu.be/TESTVID0002")));
    assert!(data.iter().any(|v| v["kind"] == "snapshot" && v["result"] == "ambiguous"), "{data:?}");
    assert!(!data.iter().any(|v| v["kind"] == "playback_fallback"), "{data:?}");
    assert!(!app.opened_file.exists());
}

#[tokio::test]
async fn yama_numeric_failure_respects_expiry_and_catch_up() {
    let mut app = TestApp::spawn("yama-numeric-age", SEED_LOG).await;
    app.connect_ws().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.append_log(concat!(
        "2026.12.15 00:00:01 Log - [AVProVideo] Opening https://youtu.be/TESTVID0001\n",
        "2026.12.15 00:01:02 Error - [YamaStream] [1] Video error: 500.\n",
        "2026.12.15 00:01:03 Log - Synthetic event boundary.\n",
    ));
    let data = app.drain_ws(Duration::from_secs(2)).await;
    assert!(data.iter().any(|v| is_url_event(v, "https://youtu.be/TESTVID0001")));
    assert!(!data.iter().any(|v| v["kind"] == "playback_fallback" || is_status(v, "failed")));
    assert_eq!(app.history().await["entries"][0]["playback_status"], "loading");
    assert!(app.cursor_file().is_file());
    app.stop();
    let stamp = now_log_timestamp();
    app.append_log(&format!(
        "{stamp} Log - [AVProVideo] Opening https://youtu.be/TESTVID0002\n\
         {stamp} Error - [YamaStream] [1] Video error: 500.\n\
         {stamp} Log - Synthetic event boundary.\n",
    ));
    app.restart().await;
    app.connect_ws().await;
    let hist = app.wait_history(Duration::from_secs(5), |h| {
        h["entries"].as_array().is_some_and(|entries|
            entries.iter().any(|entry| entry["url"] == "https://youtu.be/TESTVID0002"))
    }).await;
    let entry = hist["entries"].as_array().unwrap().iter()
        .find(|entry| entry["url"] == "https://youtu.be/TESTVID0002").unwrap();
    assert_eq!(entry["playback_status"], "unknown");
    let data = app.drain_ws(Duration::from_secs(2)).await;
    assert!(!data.iter().any(|v| v["kind"] == "playback_fallback"));
    assert!(!app.opened_file.exists(), "expired and catch-up errors must not navigate");
}

#[tokio::test]
async fn opt_in_opens_a_confirmed_success_once_and_keeps_failure_fallback() {
    let mut app = TestApp::spawn("open-on-success", SEED_LOG).await;
    let token = app.csrf_token().await;
    let response = app.http.put(format!("http://127.0.0.1:{}/api/config", app.port))
        .header("X-CSRF-Token", token)
        .json(&serde_json::json!({"open_on_success": true}))
        .send().await.unwrap();
    assert!(response.status().is_success());
    app.restart().await;
    app.connect_ws().await;
    app.append_log(concat!(
        "2026.12.15 00:00:01 Log - [AVProVideo] Opening https://youtu.be/optin\n",
        "2026.12.15 00:00:02 Log - [iwaSync3] The video is ready.\n",
    ));
    let data = app.drain_ws(Duration::from_secs(1)).await;
    assert!(data.iter().any(|v| is_url_event(v, "https://youtu.be/optin")));
    assert!(!data.iter().any(|v| v["kind"] == "playback_fallback"));
    app.append_log(concat!(
        "2026.12.15 00:00:03 Log - [iwaSync3] The video has started playing.\n",
        "2026.12.15 00:00:04 Log - [iwaSync3] The video has started playing.\n",
        "2026.12.15 00:00:05 Log - Test log event boundary.\n",
    ));
    let first = app.wait_ws(Duration::from_secs(5), |v| v["kind"] == "playback_fallback").await;
    assert_eq!(first["event"]["url"], "https://youtu.be/optin");
    assert_eq!(first["allow_new"], true);
    app.append_log(concat!(
        "2026.12.15 00:00:05 Log - [AVProVideo] Opening https://denied.example/a\n",
        "2026.12.15 00:00:06 Log - [iwaSync3] The video has started playing.\n",
        "2026.12.15 00:00:07 Log - [AVProVideo] Opening https://youtu.be/failure\n",
        "2026.12.15 00:00:08 Error - [AVProVideo] Error: Loading failed. https://youtu.be/failure\n",
        "2026.12.15 00:00:09 Log - Test log event boundary.\n",
    ));
    let data = app.drain_ws(Duration::from_secs(3)).await;
    let requests: Vec<_> = data.iter().filter(|v| v["kind"] == "playback_fallback").collect();
    assert_eq!(requests.len(), 1, "{data:?}");
    assert_eq!(requests[0]["event"]["url"], "https://youtu.be/failure");
    assert_eq!(requests[0]["allow_new"], false);
}

#[tokio::test]
async fn returning_to_a_routes_three_distinguishable_attempts_but_keeps_two_history_rows() {
    let mut app = TestApp::spawn("return-to-a", SEED_LOG).await;
    app.connect_ws().await;
    let urls = ["https://youtu.be/alpha01", "https://youtu.be/beta02",
                "https://www.youtube.com/watch?v=alpha01"];
    for (index, url) in urls.iter().enumerate() {
        let i = 1 + index * 3;
        app.append_log(&format!(
            "2026.12.15 00:00:{i:02} Log - [AVProVideo] Opening {url}\n2026.12.15 00:00:{:02} Error - [AVProVideo] Error: Loading failed. {url}\n2026.12.15 00:00:{:02} Log - Test boundary.\n",
            i + 1, i + 2
        ));
        let request = app.wait_ws(Duration::from_secs(5), |v| v["kind"] == "playback_fallback").await;
        assert_eq!(request["event"]["url"], *url);
        assert_eq!(request["allow_new"], index == 0);
    }
    let history = app.wait_history(Duration::from_secs(5), |h| h["entries"].as_array().is_some_and(|e| e.len() == 2)).await;
    assert_eq!(history["entries"].as_array().unwrap().len(), 2);

    // The same raw URL no longer distinguishes the old and current attempts.
    app.append_log(concat!(
        "2026.12.15 00:00:10 Log - [AVProVideo] Opening https://youtu.be/beta02\n",
        "2026.12.15 00:00:11 Error - [AVProVideo] Error: Loading failed. https://youtu.be/beta02\n",
        "2026.12.15 00:00:12 Log - Test boundary.\n",
    ));
    let data = app.drain_ws(Duration::from_millis(1200)).await;
    assert!(data.iter().any(|v| v["kind"] == "snapshot" && v["result"] == "ambiguous"), "{data:?}");
    assert!(!data.iter().any(|v| v["kind"] == "playback_fallback"), "{data:?}");
}

#[tokio::test]
async fn no_ws_client_opens_relay_url_via_browser_command() {
    let app = TestApp::spawn("noclient", SEED_LOG).await;
    // Deliberately no WS client: the dispatcher must launch the relay page URL.
    app.append_log(
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://youtu.be/noclient1\n",
    );

    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!app.opened_file.exists());
    app.append_log("2026.12.15 00:00:03 Error - [AVProVideo] Error: Loading failed.\n");
    let expected = format!("http://127.0.0.1:{}/", app.port);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(content) = fs::read_to_string(&app.opened_file) {
            if content.lines().any(|line| line == expected) {
                break;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "browser command was not invoked with {expected}{}",
                app.server_log_tail()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The URL was still recorded in history.
    let hist = app
        .wait_history(Duration::from_secs(5), |h| {
            h["entries"]
                .as_array()
                .map(|e| e.iter().any(|x| x["url"] == "https://youtu.be/noclient1"))
                .unwrap_or(false)
        })
        .await;
    assert_eq!(hist["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn switches_to_newer_log_file() {
    let mut app = TestApp::spawn("switch", SEED_LOG).await;
    app.connect_ws().await;
    // Let the WS client subscribe before the URL arrives (see dup test).
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.append_log(
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://youtu.be/first111\n",
    );
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://youtu.be/first111")
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    let log2 = app
        .dir
        .join("logs")
        .join("output_log_2026-12-15_00-05-00.txt");
    fs::write(
        &log2,
        "2026.12.15 00:05:00 Log        -  [AVProVideo] Opening https://youtu.be/second22\n",
    )
    .unwrap();

    let ev = app
        .wait_ws(Duration::from_secs(8), |v| {
            is_url_event(v, "https://youtu.be/second22")
        })
        .await;
    assert_eq!(ev["source_file"], "output_log_2026-12-15_00-05-00.txt");
    assert_eq!(ev["line_number"], 1);
}

#[tokio::test]
async fn history_import_from_past_logs() {
    // Historical lines only: the live watcher seeks to EOF at startup, so
    // these must come back through the import endpoint, not the relay.
    let seed = concat!(
        "2026.12.15 00:01:00 Debug - [Behaviour] Entering Room: Import World\n",
        "2026.12.15 00:01:05 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/import123'\n",
        "2026.12.15 00:01:10 Debug - [iwaSync3] The video has started playing.\n",
    );
    let app = TestApp::spawn("import", seed).await;

    let token = app.csrf_token().await;
    let imported: Value = app
        .http
        .post(format!("http://127.0.0.1:{}/api/history/import", app.port))
        .header("X-CSRF-Token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imported["added"], 1);
    assert_eq!(imported["total"], 1);

    let hist = app.history().await;
    let entry = &hist["entries"][0];
    assert_eq!(entry["url"], "https://youtu.be/import123");
    assert_eq!(entry["playback_status"], "playing");
    assert_eq!(entry["world_name"], "Import World");
    assert!(app.history_file().exists());
}

#[tokio::test]
async fn cursor_resume_records_missed_urls_in_history_without_opening_browser() {
    let mut app = TestApp::spawn("resume", SEED_LOG).await;
    app.connect_ws().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let live_stamp = now_log_timestamp();
    app.append_log(&format!(
        "{live_stamp} Log        -  [AVProVideo] Opening https://youtu.be/cursorlive\n"
    ));
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://youtu.be/cursorlive")
    })
    .await;
    // The committed cursor is written before the URL is dispatched.
    assert!(
        app.cursor_file().is_file(),
        "log_cursors.json must be persisted{}",
        app.server_log_tail()
    );

    // Stop the tool; VRChat keeps writing. One URL is recent, one is old.
    app.stop();
    let recent_stamp = now_log_timestamp();
    app.append_log(&format!(
        "{recent_stamp} Log        -  [AVProVideo] Opening https://youtu.be/catchrecent\n"
    ));
    app.append_log(
        "2026.12.15 00:00:02 Log        -  [AVProVideo] Opening https://youtu.be/catchold\n",
    );
    // No browser may be launched for catch-up data.
    let _ = fs::remove_file(&app.opened_file);

    app.restart().await;

    let hist = app
        .wait_history(Duration::from_secs(8), |h| {
            h["entries"]
                .as_array()
                .map(|e| e.iter().any(|x| x["url"] == "https://youtu.be/catchrecent"))
                .unwrap_or(false)
        })
        .await;
    let entries = hist["entries"].as_array().unwrap();
    let entry = entries
        .iter()
        .find(|x| x["url"] == "https://youtu.be/catchrecent")
        .expect("recent catch-up URL must be recorded");
    // History only: unknown status, original log time, no playing state.
    assert_eq!(entry["playback_status"], "unknown");
    assert_eq!(entry["detected_at"], log_timestamp_to_display(&recent_stamp));
    assert_eq!(entry["line_number"], 3);
    // Catch-up entries carry a content id too.
    assert_eq!(
        entry["event_id"].as_str().unwrap_or_default().len(),
        64,
        "content id expected: {entry}"
    );
    // The URL older than five minutes is not reprocessed at all.
    assert!(
        !entries
            .iter()
            .any(|x| x["url"] == "https://youtu.be/catchold"),
        "old catch-up URL must be skipped: {entries:?}"
    );
    // Nothing was opened: catch-up must never drive the browser.
    assert!(
        !app.opened_file.exists(),
        "catch-up must not launch the browser"
    );
    // The cursor reaches the end of the file, so a restart does not
    // reprocess these entries again. The last event is confirmed only after
    // the quiet grace, hence the wait.
    let len = fs::metadata(&app.log_file).unwrap().len();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let cursors: Value =
            serde_json::from_str(&fs::read_to_string(app.cursor_file()).unwrap()).unwrap();
        if cursors["sources"][0]["committed_offset"].as_u64() == Some(len) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "cursor never reached EOF ({len}): {cursors}{}",
                app.server_log_tail()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn catch_up_disabled_skips_urls_written_while_stopped() {
    let mut app = TestApp::spawn("nocatchup", SEED_LOG).await;
    app.connect_ws().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let live_stamp = now_log_timestamp();
    app.append_log(&format!(
        "{live_stamp} Log        -  [AVProVideo] Opening https://youtu.be/firstlive\n"
    ));
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://youtu.be/firstlive")
    })
    .await;

    app.stop();
    let recent_stamp = now_log_timestamp();
    app.append_log(&format!(
        "{recent_stamp} Log        -  [AVProVideo] Opening https://youtu.be/skipped\n"
    ));
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&app.config_path).unwrap()).unwrap();
    config["catch_up_on_startup"] = Value::from(false);
    fs::write(
        &app.config_path,
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();

    app.restart().await;
    app.connect_ws().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // A live URL appended now is still detected...
    let after_stamp = now_log_timestamp();
    app.append_log(&format!(
        "{after_stamp} Log        -  [AVProVideo] Opening https://youtu.be/afterrestart\n"
    ));
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://youtu.be/afterrestart")
    })
    .await;

    // ...while the URL written while stopped stayed out of the history.
    let hist = app.history().await;
    let entries = hist["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|x| x["url"] == "https://youtu.be/afterrestart")
    );
    assert!(
        !entries
            .iter()
            .any(|x| x["url"] == "https://youtu.be/skipped"),
        "catch-up disabled must not replay missed URLs: {entries:?}"
    );
}

#[tokio::test]
async fn history_import_is_idempotent_and_resumes_after_restart() {
    // Two historical URLs, written before the tool starts (the live watcher
    // baselines at EOF, so only the importer sees them).
    let seed = concat!(
        "2026.12.15 00:01:00 Debug - [Behaviour] Entering Room: Import World\n",
        "2026.12.15 00:01:05 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/import1'\n",
        "2026.12.15 00:01:10 Debug - [iwaSync3] The video has started playing.\n",
        "2026.12.15 00:02:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/import2'\n",
        "2026.12.15 00:02:05 Debug - [AVProVideo] Error: Loading failed.\n",
    );
    let mut app = TestApp::spawn("import_incremental", seed).await;
    let token = app.csrf_token().await;

    let first: Value = app
        .http
        .post(format!("http://127.0.0.1:{}/api/history/import", app.port))
        .header("X-CSRF-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["added"], 2);
    assert_eq!(first["total"], 2);
    // Sparse import progress is persisted next to config.json.
    assert!(
        app.dir.join("import_checkpoints.json").is_file(),
        "import_checkpoints.json must be written{}",
        app.server_log_tail()
    );

    // Re-running the import neither duplicates entries nor rescans the file.
    let second: Value = app
        .http
        .post(format!("http://127.0.0.1:{}/api/history/import", app.port))
        .header("X-CSRF-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(second["added"], 0);
    assert_eq!(second["total"], 2);

    // A URL appended while the tool is stopped is picked up from the
    // checkpoint on the next import (live catch-up is disabled so only the
    // importer can add it).
    app.stop();
    app.append_log(
        "2026.12.15 00:03:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/import3'\n",
    );
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&app.config_path).unwrap()).unwrap();
    config["catch_up_on_startup"] = Value::from(false);
    fs::write(
        &app.config_path,
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    app.restart().await;

    let token = app.csrf_token().await;
    let third: Value = app
        .http
        .post(format!("http://127.0.0.1:{}/api/history/import", app.port))
        .header("X-CSRF-Token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(third["added"], 1, "{}", app.server_log_tail());
    assert_eq!(third["total"], 3);

    // Each URL appears exactly once.
    let hist = app.history().await;
    let entries = hist["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    // Every entry carries a deterministic SHA-256 content id, and the ids
    // are unique within the history.
    let mut ids = std::collections::HashSet::new();
    for entry in entries {
        let id = entry["event_id"].as_str().unwrap_or_default();
        assert_eq!(id.len(), 64, "content id expected: {entry}");
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(ids.insert(id.to_string()), "duplicate event id: {entry}");
    }
    for url in [
        "https://youtu.be/import1",
        "https://youtu.be/import2",
        "https://youtu.be/import3",
    ] {
        assert_eq!(
            entries.iter().filter(|e| e["url"] == url).count(),
            1,
            "expected exactly one {url}: {entries:?}"
        );
    }
    let import1 = entries
        .iter()
        .find(|e| e["url"] == "https://youtu.be/import1")
        .unwrap();
    assert_eq!(import1["playback_status"], "playing");
    let import2 = entries
        .iter()
        .find(|e| e["url"] == "https://youtu.be/import2")
        .unwrap();
    assert_eq!(import2["playback_status"], "failed");
}

const IMPORT_RETRY_LOG: &str =
    "2026.12.15 00:02:00 Debug - [AVProVideo] Opening https://youtu.be/importretry\n";

async fn call_history_import(app: &TestApp) -> (u16, String) {
    let token = app.csrf_token().await;
    let response = app
        .http
        .post(format!("http://127.0.0.1:{}/api/history/import", app.port))
        .header("X-CSRF-Token", token)
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

async fn assert_import_counts(app: &TestApp, added: u64, total: u64) {
    let (status, body) = call_history_import(app).await;
    assert_eq!(status, 200, "{body}");
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["added"], added, "{response:?}");
    assert_eq!(response["total"], total, "{response:?}");
}

fn assert_one_persisted_import(app: &TestApp) {
    let entries: Vec<Value> =
        serde_json::from_str(&fs::read_to_string(app.history_file()).unwrap()).unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["url"], "https://youtu.be/importretry");
    assert!(!app.opened_file.exists(), "history import must not launch a browser");
}

async fn assert_import_recovers_after_history_write_failure(restart: bool) {
    let mut app = TestApp::spawn("import_save_retry", IMPORT_RETRY_LOG).await;
    let history_temp = app.history_file().with_extension("json.tmp");
    let checkpoints = app.dir.join("import_checkpoints.json");
    fs::create_dir(&history_temp).unwrap();

    let (status, body) = call_history_import(&app).await;
    assert_eq!(status, 500, "failed history save was reported as success: {body}");
    assert!(!app.history_file().exists(), "history was not written");
    assert!(!checkpoints.exists(), "unsaved history advanced its checkpoint");
    assert_eq!(app.history().await["entries"].as_array().unwrap().len(), 0);

    fs::remove_dir(history_temp).unwrap();
    if restart {
        app.restart().await;
    }
    assert_import_counts(&app, 1, 1).await;
    assert_one_persisted_import(&app);
    assert!(checkpoints.is_file());
    assert_import_counts(&app, 0, 1).await;
    assert_one_persisted_import(&app);
}

#[tokio::test]
async fn history_import_retries_failed_save_in_same_process() {
    assert_import_recovers_after_history_write_failure(false).await;
}

#[tokio::test]
async fn history_import_retries_failed_save_after_restart() {
    assert_import_recovers_after_history_write_failure(true).await;
}

#[tokio::test]
async fn history_import_dedupes_after_checkpoint_write_failure() {
    let mut app = TestApp::spawn("import_checkpoint_retry", IMPORT_RETRY_LOG).await;
    let checkpoints = app.dir.join("import_checkpoints.json");
    let checkpoint_temp = checkpoints.with_extension("json.tmp");
    fs::create_dir(&checkpoint_temp).unwrap();

    assert_import_counts(&app, 1, 1).await;
    assert_one_persisted_import(&app);
    assert!(!checkpoints.exists(), "checkpoint failure was not exercised");
    assert_import_counts(&app, 0, 1).await;
    assert_one_persisted_import(&app);

    fs::remove_dir(checkpoint_temp).unwrap();
    app.restart().await;
    assert_import_counts(&app, 0, 1).await;
    assert_one_persisted_import(&app);
    assert!(checkpoints.is_file(), "safe retry did not save the checkpoint");
}

const DELIVERY: &str = "\
2026.12.19 12:00:00 Debug      -  [Video Playback] Attempting to resolve URL 'https://www.youtube.com/watch?v=aaaaaaaaaaa'
2026.12.19 12:00:02 Debug      -  [Video Playback] URL 'https://www.youtube.com/watch?v=aaaaaaaaaaa' resolved to 'https://manifest.googlevideo.com/synthetic'
2026.12.19 12:00:02 Debug      -  [AVProVideo] Opening https://manifest.googlevideo.com/synthetic (offset 0) with API MediaFoundation\n";
const REDIRECT: &str = "2026.12.19 12:00:04 Debug      -  [Video Playback] Attempting to resolve URL 'https://hitsub.net/vrc/playlist/youtube_redirect.php?index=1&id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n";
const TRACK: &str = "\
2026.12.19 12:00:04 Debug      -  NativeProcess.Start: started process id [123]: Tools/yt-dlp.exe (...)
2026.12.19 12:00:04 Debug      -  [<color=#EF6291>YamaStream</color>] Play track: https://www.youtube.com/watch?v=bbbbbbbbbbb.\n";

#[tokio::test]
async fn delivery_and_playlist_are_not_new_domains() {
    let mut app = TestApp::spawn("playlist", SEED_LOG).await;
    app.connect_ws().await;
    app.append_log(DELIVERY);
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://www.youtube.com/watch?v=aaaaaaaaaaa")
    }).await;
    app.append_log(REDIRECT);
    tokio::time::sleep(Duration::from_millis(550)).await;
    app.append_log(TRACK);
    app.wait_ws(Duration::from_secs(5), |v| {
        is_url_event(v, "https://www.youtube.com/watch?v=bbbbbbbbbbb")
    }).await;
    let history = app.wait_history(Duration::from_secs(3), |v| {
        v["entries"].as_array().is_some_and(|e| e.len() == 2)
    }).await;
    assert_eq!(history["entries"][0]["line_number"], 5);
    let endpoint = format!("http://127.0.0.1:{}/api/rejected-domains", app.port);
    let rejected: Value = app.http.get(&endpoint).send().await.unwrap().json().await.unwrap();
    assert_eq!(rejected["events"], serde_json::json!([]));
    // Neither a later independent open nor an unpaired redirect is exempt.
    app.append_log("2026.12.19 12:00:06 Debug - [AVProVideo] Opening https://manifest.googlevideo.com/synthetic\n");
    app.append_log(REDIRECT);
    for _ in 0..50 {
        let r: Value = app.http.get(&endpoint).send().await.unwrap().json().await.unwrap();
        if r["events"].as_array().unwrap().len() == 2 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("independent requests must use the normal allow-list");
}

#[tokio::test]
async fn playlist_import_matches_live_with_redirect_allowed() {
    let input = format!("{DELIVERY}{REDIRECT}{TRACK}");
    let mut app = TestApp::spawn("playlist_import", &input).await;
    let mut cfg: Value = serde_json::from_slice(&fs::read(&app.config_path).unwrap()).unwrap();
    cfg["allowed_domains"] = serde_json::json!(["youtube.com", "hitsub.net", "googlevideo.com"]);
    fs::write(&app.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    app.restart().await;
    assert_import_counts(&app, 2, 2).await;
    let history = app.history().await;
    let entries = history["entries"].as_array().unwrap();
    assert!(entries.iter().all(|v| v["url"].as_str().unwrap().starts_with("https://www.youtube.com/watch?v=")));
    assert_import_counts(&app, 0, 2).await;
}

#[tokio::test]
async fn thumbnail_and_detail_preferences_persist_independently() {
    let mut app = TestApp::spawn("display_prefs", SEED_LOG).await;
    let token = app.csrf_token().await;
    let base = format!("http://127.0.0.1:{}", app.port);
    for (endpoint, patch, thumbnails, details) in [
        ("config", serde_json::json!({"show_thumbnails": true}), true, false),
        ("detailed-mode", serde_json::json!({"enabled": true}), true, true),
        ("config", serde_json::json!({"show_thumbnails": false}), false, true),
    ] {
        let url = format!("{base}/api/{endpoint}");
        let req = if endpoint == "config" { app.http.put(url) } else { app.http.post(url) };
        let resp = req.header("X-CSRF-Token", &token).json(&patch).send().await.unwrap();
        assert!(resp.status().is_success());
        let cfg: Value = serde_json::from_slice(&fs::read(&app.config_path).unwrap()).unwrap();
        assert_eq!(cfg["show_thumbnails"], thumbnails);
        assert_eq!(cfg["detailed_log_mode"], details);
        assert!(cfg["allowed_domains"].as_array().unwrap().len() > 1);
    }
    app.restart().await;
    let cfg: Value = app.http.get(format!("http://127.0.0.1:{}/api/config", app.port))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(cfg["config"]["detailed_log_mode"], true);
    assert_eq!(cfg["config"]["show_thumbnails"], false);
}

async fn socket_barrier(ws: &mut WsStream) -> Vec<Value> {
    // A ping follows the preceding ready/result text on the same connection.
    // Wait for the matching pong instead of guessing a registration delay.
    ws.send(Message::Ping(vec![0x71])).await.unwrap();
    timeout(Duration::from_secs(5), async {
        let mut values = Vec::new();
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Pong(bytes) if bytes == vec![0x71] => return values,
                Message::Text(text) => values.push(serde_json::from_str(&text).unwrap()),
                Message::Close(_) => panic!("socket closed before barrier"),
                _ => {}
            }
        }
    }).await.expect("socket barrier timed out")
}

async fn ready_socket(app: &TestApp, has_target: bool, manual: bool) -> WsStream {
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{}/ws", app.port)).await.unwrap();
    ws.send(Message::Text(serde_json::json!({
        "kind": "driver_ready", "has_target": has_target, "manual": manual,
        "csrf": app.csrf_token().await
    }).to_string())).await.unwrap();
    let values = socket_barrier(&mut ws).await;
    assert!(!values.iter().any(|v| v["kind"] == "playback_fallback"), "{values:?}");
    ws
}

async fn wait_socket_value(ws: &mut WsStream, pred: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if pred(&value) { return value; }
            }
        }
    }).await.expect("socket event timed out")
}

async fn assert_no_fallback(ws: &mut WsStream) {
    let values = socket_barrier(ws).await;
    assert!(!values.iter().any(|v| v["kind"] == "playback_fallback"), "{values:?}");
    // Give queued broadcasts a chance to arrive as well; the positive
    // receipt on the other socket establishes that dispatch has started.
    let unexpected = timeout(Duration::from_millis(400), async {
        loop {
            if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["kind"] == "playback_fallback" { return value; }
            }
        }
    }).await;
    assert!(unexpected.is_err(), "unexpected navigation: {unexpected:?}");
}

fn append_attempt(app: &TestApp, index: usize, url: &str) {
    let i = 1 + index * 3;
    app.append_log(&format!(
        "2026.12.15 00:00:{i:02} Log - [AVProVideo] Opening {url}\n2026.12.15 00:00:{:02} Error - [AVProVideo] Error: Loading failed. {url}\n2026.12.15 00:00:{:02} Log - Test boundary.\n",
        i + 1, i + 2
    ));
}

#[tokio::test]
async fn two_live_sockets_reconnect_without_duplicate_navigation() {
    let app = TestApp::spawn("multi_driver", SEED_LOG).await;
    let mut a = ready_socket(&app, true, false).await;
    let mut b = ready_socket(&app, false, false).await;

    append_attempt(&app, 0, "https://youtu.be/driver01");
    let first = wait_socket_value(&mut a, |v| v["kind"] == "playback_fallback").await;
    assert_eq!(first["event"]["url"], "https://youtu.be/driver01");
    assert_eq!(first["allow_new"], true);
    assert_no_fallback(&mut b).await;
    assert_no_fallback(&mut a).await;

    // Lose A after the first send, before any result. B cannot replay it.
    drop(a);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status: Value = app.http.get(format!("http://127.0.0.1:{}/api/status", app.port))
            .send().await.unwrap().json().await.unwrap();
        if status["connected_clients"] == 1 { break; }
        assert!(tokio::time::Instant::now() < deadline, "A did not disconnect");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_no_fallback(&mut b).await;
    let mut a = ready_socket(&app, true, false).await;
    assert_no_fallback(&mut a).await;

    // A reconnects with its (simulated) retained browser reference.
    append_attempt(&app, 1, "https://youtu.be/driver02");
    let second = wait_socket_value(&mut a, |v| v["kind"] == "playback_fallback").await;
    assert_eq!(second["event"]["url"], "https://youtu.be/driver02");
    assert_eq!(second["allow_new"], false);
    assert_no_fallback(&mut b).await;
    assert_no_fallback(&mut a).await;

    let id = second["event"]["event_id"].as_str().unwrap();
    b.send(Message::Text(serde_json::json!({
        "kind":"playback_result", "event_id":id, "result":"popup_blocked"
    }).to_string())).await.unwrap();
    let values = socket_barrier(&mut b).await;
    assert!(!values.iter().any(|v| v["kind"] == "snapshot" && v["result"] == "popup_blocked"));
    a.send(Message::Text(serde_json::json!({
        "kind":"playback_result", "event_id":id, "result":"navigation_requested"
    }).to_string())).await.unwrap();
    wait_socket_value(&mut b, |v| v["kind"] == "snapshot" && v["event_id"] == id
        && v["result"] == "navigation_requested").await;

    // Explicit manual selection has precedence over the retained reference.
    b.send(Message::Text(serde_json::json!({
        "kind":"driver_ready", "has_target":true, "manual":true,
        "csrf":app.csrf_token().await
    }).to_string())).await.unwrap();
    let values = socket_barrier(&mut b).await;
    assert!(!values.iter().any(|v| v["kind"] == "playback_fallback"));
    append_attempt(&app, 2, "https://youtu.be/driver03");
    let third = wait_socket_value(&mut b, |v| v["kind"] == "playback_fallback").await;
    assert_eq!(third["event"]["url"], "https://youtu.be/driver03");
    assert_eq!(third["allow_new"], false);
    assert_no_fallback(&mut a).await;
    assert_no_fallback(&mut b).await;
    assert!(!app.opened_file.exists());
}
