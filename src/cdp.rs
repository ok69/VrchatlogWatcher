use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::info;
use url::Url;

const CDP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
struct CdpTarget {
    id: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: Option<String>,
}

/// Chrome DevTools Protocol single-tab controller (`tab_control_mode = "cdp"`).
pub struct CdpController {
    endpoint: String,
    managed_tab_id: Option<String>,
}

impl CdpController {
    pub fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            managed_tab_id: None,
        }
    }

    /// Current endpoint (test helper).
    #[cfg(test)]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Switches the CDP endpoint (hot reload, DESIGN.md §7.2). The tracked
    /// tab belongs to the old endpoint, so it is forgotten.
    pub fn set_endpoint(&mut self, endpoint: String) {
        if endpoint != self.endpoint {
            self.endpoint = endpoint;
            self.managed_tab_id = None;
        }
    }

    /// Navigates the tracked CDP tab to `target_url`, or creates a new tab if none is active.
    pub async fn navigate(&mut self, target_url: &str) -> Result<(), String> {
        let base = Url::parse(self.endpoint.trim())
            .map_err(|e| format!("Invalid cdp_endpoint '{}': {e}", self.endpoint))?;
        let host = base
            .host_str()
            .ok_or_else(|| format!("cdp_endpoint '{}' has no host", self.endpoint))?;
        let port = base
            .port_or_known_default()
            .ok_or_else(|| format!("cdp_endpoint '{}' has no port", self.endpoint))?;
        let base_path = base.path().trim_end_matches('/');

        let targets = self.fetch_targets(host, port, base_path).await?;

        if let Some(ref tab_id) = self.managed_tab_id {
            if let Some(target) = targets
                .iter()
                .find(|t| t.id == *tab_id && t.target_type == "page")
            {
                let ws_url = target
                    .web_socket_debugger_url
                    .clone()
                    .unwrap_or_else(|| format!("ws://{host}:{port}{base_path}/devtools/page/{tab_id}"));

                send_page_navigate(&ws_url, target_url).await?;
                info!("CDP accepted Page.navigate on tab {tab_id}: {target_url}");
                return Ok(());
            } else {
                self.managed_tab_id = None;
            }
        }

        let created = self.create_target(host, port, base_path, target_url).await?;
        info!(
            "CDP opened new managed tab {} (url={})",
            created.id, created.url
        );
        self.managed_tab_id = Some(created.id);
        Ok(())
    }

    async fn fetch_targets(
        &self,
        host: &str,
        port: u16,
        base_path: &str,
    ) -> Result<Vec<CdpTarget>, String> {
        let path = format!("{base_path}/json/list");
        let (status, body) = http_request(host, port, "GET", &path).await?;
        if !(200..300).contains(&status) {
            return Err(format!("CDP GET {path} returned HTTP {status}"));
        }
        serde_json::from_slice(&body)
            .map_err(|e| format!("Failed to parse CDP /json/list response: {e}"))
    }

    async fn create_target(
        &self,
        host: &str,
        port: u16,
        base_path: &str,
        target_url: &str,
    ) -> Result<CdpTarget, String> {
        let encoded: String = url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect();
        let path = format!("{base_path}/json/new?{encoded}");

        let (status, body) = http_request(host, port, "PUT", &path).await?;
        let (status, body) = if status == 405 {
            http_request(host, port, "GET", &path).await?
        } else {
            (status, body)
        };

        if !(200..300).contains(&status) {
            return Err(format!("CDP /json/new returned HTTP {status}"));
        }

        serde_json::from_slice(&body)
            .map_err(|e| format!("Failed to parse CDP /json/new response: {e}"))
    }
}

async fn send_page_navigate(ws_url: &str, target_url: &str) -> Result<(), String> {
    let (mut ws_stream, _) = timeout(CDP_TIMEOUT, tokio_tungstenite::connect_async(ws_url))
        .await
        .map_err(|_| format!("Timed out connecting to CDP WebSocket {ws_url}"))?
        .map_err(|e| format!("Failed to connect to CDP WebSocket {ws_url}: {e}"))?;

    let payload = json!({
        "id": 1,
        "method": "Page.navigate",
        "params": {
            "url": target_url
        }
    });

    timeout(
        CDP_TIMEOUT,
        ws_stream.send(WsMessage::Text(payload.to_string().into())),
    )
    .await
    .map_err(|_| "Timed out sending Page.navigate".to_string())?
    .map_err(|e| format!("Failed sending Page.navigate: {e}"))?;

    // Wait briefly for the command response so Chromium processes navigation before close.
    let wait_res = timeout(CDP_TIMEOUT, async {
        while let Some(msg) = ws_stream.next().await {
            match msg {
                Ok(WsMessage::Text(txt)) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if val.get("id").and_then(|v| v.as_u64()) == Some(1) {
                            if let Some(err) = val.get("error") {
                                return Err(format!("CDP error: {err}"));
                            }
                            if let Some(err) = val.pointer("/result/errorText").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                                return Err(format!("CDP navigation error: {err}"));
                            }
                            if val.get("result").is_some_and(|result| result.is_object()) {
                                return Ok(());
                            }
                            return Err("CDP navigation result unknown: malformed response".into());
                        }
                    }
                }
                Ok(WsMessage::Close(_)) => break,
                Ok(_) => {}
                Err(err) => return Err(format!("CDP navigation result unknown: WebSocket read error: {err}")),
            }
        }
        Err("CDP navigation result unknown: closed before matching response".into())
    })
    .await;

    let _ = ws_stream.close(None).await;

    match wait_res {
        Ok(inner) => inner,
        Err(_) => Err("CDP navigation result unknown: timed out waiting for matching response".to_string()),
    }
}

async fn http_request(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
) -> Result<(u16, Vec<u8>), String> {
    let addr = format!("{host}:{port}");
    let mut stream = timeout(CDP_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("Timed out connecting to CDP endpoint {addr}"))?
        .map_err(|e| format!("Failed to connect to CDP endpoint {addr}: {e}"))?;

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    timeout(CDP_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "Timed out writing CDP HTTP request".to_string())?
        .map_err(|e| format!("Failed writing CDP HTTP request: {e}"))?;

    let mut raw = Vec::new();
    timeout(CDP_TIMEOUT, read_framed_response(&mut stream, &mut raw))
        .await
        .map_err(|_| "Timed out reading CDP HTTP response".to_string())?
        .map_err(|e| format!("Failed reading CDP HTTP response: {e}"))?;

    parse_http_response(&raw)
}

/// Reads one HTTP response, stopping at the end of its body as described
/// by its own framing (Content-Length or chunked transfer encoding).
///
/// Chrome's DevTools HTTP server keeps the connection alive even when the
/// request asks for `Connection: close`, so `read_to_end` (which waits
/// for EOF) timed out on every CDP request. Reading by framing instead
/// also makes the read end promptly on servers that do close.
async fn read_framed_response(
    stream: &mut TcpStream,
    raw: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];

    // 1. Read until the headers are complete.
    let header_end = loop {
        if let Some(pos) = find_subslice(raw, b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            // EOF before the headers finished: let parse_http_response
            // report the malformed response.
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > 1 << 20 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP response headers too large",
            ));
        }
    };

    // 2. Read the body according to the headers' framing.
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            } else if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    if is_chunked {
        loop {
            if chunked_body_complete(&raw[header_end..]) {
                break;
            }
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(len) = content_length {
        while raw.len() < header_end + len {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        raw.truncate(header_end + len);
    } else {
        // No framing at all: fall back to reading until EOF.
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
    }
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Whether the buffered chunked body already contains its terminal
/// zero-size chunk. Runs out of data mid-chunk (or mid-size-line) means
/// "not complete yet"; malformed input means "stop reading and let
/// decode_chunked report it".
fn chunked_body_complete(mut input: &[u8]) -> bool {
    loop {
        let Some(pos) = find_subslice(input, b"\r\n") else {
            return false;
        };
        let size_str = match std::str::from_utf8(&input[..pos]) {
            Ok(s) => s.split(';').next().unwrap_or("").trim(),
            Err(_) => return true,
        };
        let Ok(size) = usize::from_str_radix(size_str, 16) else {
            return true;
        };
        input = &input[pos + 2..];
        if size == 0 {
            return true;
        }
        if input.len() < size + 2 {
            return false;
        }
        input = &input[size + 2..];
    }
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Malformed HTTP response from CDP endpoint".to_string())?;

    let header_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_str.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| "Empty HTTP status line from CDP".to_string())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid HTTP status line '{status_line}'"))?;

    let is_chunked = lines.any(|line| {
        line.split_once(':')
            .map(|(k, v)| {
                k.trim().eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
            })
            .unwrap_or(false)
    });

    let body_slice = &raw[header_end + 4..];
    let body = if is_chunked {
        decode_chunked(body_slice)?
    } else {
        body_slice.to_vec()
    };

    Ok((status, body))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = input.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&input[..pos])
            .map_err(|e| format!("Invalid chunk header: {e}"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|e| format!("Invalid chunk size '{size_str}': {e}"))?;
        input = &input[pos + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size {
            return Err("Truncated chunked HTTP body".to_string());
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size..];
        if input.starts_with(b"\r\n") {
            input = &input[2..];
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::extract::State;
    use axum::routing::{get, put};
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Clone, Default)]
    struct MockCdpState {
        has_tab: Arc<Mutex<bool>>,
        navigated_urls: Arc<Mutex<Vec<String>>>,
        created_urls: Arc<Mutex<Vec<String>>>,
        addr: Arc<Mutex<String>>,
    }

    #[tokio::test]
    async fn cdp_controller_creates_tab_then_reuses_via_page_navigate() {
        let mock = MockCdpState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *mock.addr.lock().unwrap() = addr.to_string();

        let app = Router::new()
            .route(
                "/json/list",
                get(|State(st): State<MockCdpState>| async move {
                    let exists = *st.has_tab.lock().unwrap();
                    let addr = st.addr.lock().unwrap().clone();
                    if exists {
                        Json(vec![json!({
                            "id": "tab-1",
                            "type": "page",
                            "url": "about:blank",
                            "webSocketDebuggerUrl": format!("ws://{addr}/devtools/page/tab-1")
                        })])
                    } else {
                        Json(Vec::<serde_json::Value>::new())
                    }
                }),
            )
            .route(
                "/json/new",
                put(
                    |State(st): State<MockCdpState>, raw: axum::extract::RawQuery| async move {
                        let url = raw.0.unwrap_or_default();
                        *st.has_tab.lock().unwrap() = true;
                        st.created_urls.lock().unwrap().push(url.clone());
                        let addr = st.addr.lock().unwrap().clone();
                        Json(json!({
                            "id": "tab-1",
                            "type": "page",
                            "url": url,
                            "webSocketDebuggerUrl": format!("ws://{addr}/devtools/page/tab-1")
                        }))
                    },
                ),
            )
            .route(
                "/devtools/page/tab-1",
                get(|ws: WebSocketUpgrade, State(st): State<MockCdpState>| async move {
                    ws.on_upgrade(move |mut socket: WebSocket| async move {
                        if let Some(Ok(Message::Text(txt))) = socket.recv().await {
                            let val: serde_json::Value = serde_json::from_str(&txt).unwrap();
                            if val["method"] == "Page.navigate" {
                                let url = val["params"]["url"].as_str().unwrap().to_string();
                                st.navigated_urls.lock().unwrap().push(url.clone());
                                let response = match url.rsplit('/').next().unwrap_or_default() {
                                    "closed" => return,
                                    "wrong-id" => json!({ "id": 8, "result": {} }),
                                    "error-text" => json!({ "id": 1, "result": { "errorText": "net::ERR_ABORTED" } }),
                                    "error" => json!({ "id": 1, "error": { "message": "Rejected" } }),
                                    _ => json!({ "id": 1, "result": {} }),
                                };
                                let _ = socket.send(Message::Text(response.to_string())).await;
                            }
                        }
                    })
                }),
            )
            .with_state(mock.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cdp = CdpController::new(format!("http://{addr}"));
        cdp.navigate("https://youtu.be/first").await.unwrap();
        cdp.navigate("https://youtu.be/second").await.unwrap();

        assert_eq!(mock.created_urls.lock().unwrap().len(), 1);
        assert_eq!(
            *mock.navigated_urls.lock().unwrap(),
            vec!["https://youtu.be/second".to_string()]
        );

        for (case, needle) in [("closed", "unknown"), ("wrong-id", "unknown"),
                               ("error-text", "ERR_ABORTED"), ("error", "Rejected")] {
            let error = cdp.navigate(&format!("https://youtu.be/{case}")).await.unwrap_err();
            assert!(error.contains(needle), "{error}");
            assert_eq!(mock.created_urls.lock().unwrap().len(), 1);
        }

        // Simulate user closing the tab -> next navigation creates a new tab
        *mock.has_tab.lock().unwrap() = false;
        cdp.navigate("https://youtu.be/third").await.unwrap();
        assert_eq!(mock.created_urls.lock().unwrap().len(), 2);

        server.abort();
    }

    #[test]
    fn set_endpoint_updates_endpoint() {
        let mut cdp = CdpController::new("http://127.0.0.1:9222".to_string());
        assert_eq!(cdp.endpoint(), "http://127.0.0.1:9222");
        cdp.set_endpoint("http://127.0.0.1:9223".to_string());
        assert_eq!(cdp.endpoint(), "http://127.0.0.1:9223");
        // Same value again is a no-op.
        cdp.set_endpoint("http://127.0.0.1:9223".to_string());
        assert_eq!(cdp.endpoint(), "http://127.0.0.1:9223");
    }

    /// Chrome's DevTools HTTP server answers with a chunked body and keeps
    /// the connection alive even after `Connection: close`, so reading to
    /// EOF timed out on every CDP request. The framed read must return
    /// promptly once the terminal chunk arrives.
    #[tokio::test]
    async fn http_request_reads_chunked_response_without_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = socket.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if find_subslice(&buf, b"\r\n\r\n").is_some() {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[]\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
            // Hold the connection open: the old read_to_end implementation
            // waited for EOF here until the 5 s timeout.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let (status, body) = tokio::time::timeout(
            Duration::from_secs(2),
            http_request("127.0.0.1", addr.port(), "GET", "/json/list"),
        )
        .await
        .expect("http_request must return before the CDP timeout")
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"[]");
        server.abort();
    }
}
