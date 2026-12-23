//! Local-admin-API defense (DESIGN.md §14): Host validation, Origin
//! validation for mutating requests, and a per-process CSRF token.
//!
//! The server only binds 127.0.0.1, but a malicious web page could still
//! reach it from the user's browser, so every request must carry a Host of
//! `127.0.0.1:<port>` or `localhost:<port>`, mutating requests must come
//! from the same origin (or carry no Origin, as non-browser clients do),
//! and mutating requests must present the `X-CSRF-Token` header.

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

/// Generates a random per-process CSRF token: 32 bytes from the OS RNG
/// (`getrandom`, a lightweight crate already in the dependency tree),
/// hex-encoded (64 chars).
pub fn generate_csrf_token() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::getrandom(&mut bytes).is_err() {
        // Fallback if the OS RNG is unavailable (practically never on
        // Windows/Linux): time + pid seeded xorshift, so startup never fails
        // for lack of a token.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut state = seed | 1;
        for b in bytes.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = state as u8;
        }
    }
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Error body shape from DESIGN.md §12.2.
#[derive(Debug, Serialize)]
struct ApiErrorBody {
    error: ApiErrorDetail,
}

#[derive(Debug, Serialize)]
struct ApiErrorDetail {
    code: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<String>,
}

/// An API error rendered as `{ "error": { "code", "message", "field"? } }`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: String,
    message: String,
    field: Option<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            field: None,
        }
    }

    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn invalid_config(field: Option<String>, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_config".to_string(),
            message: message.into(),
            field,
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "config_conflict", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ApiErrorBody {
            error: ApiErrorDetail {
                code: self.code,
                message: self.message,
                field: self.field,
            },
        };
        (self.status, Json(body)).into_response()
    }
}

/// Host/Origin/CSRF policy for one bound port, shared by the middleware.
#[derive(Clone)]
pub struct ApiDefense {
    allowed_hosts: HashSet<String>,
    allowed_origins: HashSet<String>,
    csrf_token: Arc<String>,
}

impl ApiDefense {
    pub fn new(port: u16, csrf_token: Arc<String>) -> Self {
        let allowed_hosts: HashSet<String> = ["127.0.0.1", "localhost"]
            .iter()
            .map(|h| format!("{h}:{port}"))
            .collect();
        let allowed_origins: HashSet<String> = ["127.0.0.1", "localhost"]
            .iter()
            .flat_map(|h| {
                [
                    format!("http://{h}:{port}"),
                    format!("https://{h}:{port}"),
                ]
            })
            .collect();
        Self {
            allowed_hosts,
            allowed_origins,
            csrf_token,
        }
    }

    /// Host must be `127.0.0.1:<port>` or `localhost:<port>` (case-insensitive
    /// host part). A missing Host is rejected.
    pub fn check_host(&self, host: Option<&str>) -> bool {
        let Some(host) = host else {
            return false;
        };
        self.allowed_hosts
            .contains(&host.trim().to_ascii_lowercase())
    }

    /// An absent Origin is allowed (non-browser clients such as curl).
    /// A present Origin must be the same origin as this server.
    pub fn check_origin(&self, origin: Option<&str>) -> bool {
        let Some(origin) = origin else {
            return true;
        };
        self.allowed_origins
            .contains(&origin.trim().to_ascii_lowercase())
    }

    /// `X-CSRF-Token` must equal the per-process token (constant-time compare).
    pub fn check_csrf(&self, token: Option<&str>) -> bool {
        let Some(token) = token else {
            return false;
        };
        constant_time_eq(token.as_bytes(), self.csrf_token.as_bytes())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// axum middleware enforcing Host on every request, and Origin + CSRF on
/// mutating (non-GET/HEAD/OPTIONS) requests. Read-only GET APIs need no token.
pub async fn api_defense_middleware(
    State(defense): State<Arc<ApiDefense>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let host = req.headers().get("host").and_then(|v| v.to_str().ok());
    if !defense.check_host(host) {
        return ApiError::forbidden(
            "forbidden_host",
            "Host header must be 127.0.0.1 or localhost with the configured port",
        )
        .into_response();
    }

    // WebSocket clients may now claim the navigation role. Do not accept
    // browser handshakes from another Origin just because Upgrade uses GET.
    if req.uri().path() == "/ws" {
        if let Some(origin) = req.headers().get("origin") {
            if !origin.to_str().ok().is_some_and(|value| defense.check_origin(Some(value))) {
                return ApiError::forbidden("forbidden_origin", "Cross-origin WebSocket")
                    .into_response();
            }
        }
    }

    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD && method != Method::OPTIONS {
        let origin = req
            .headers()
            .get("origin")
            .and_then(|v| v.to_str().ok());
        if !defense.check_origin(origin) {
            return ApiError::forbidden(
                "forbidden_origin",
                "Cross-origin requests to this API are not allowed",
            )
            .into_response();
        }
        let token = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok());
        match token {
            None => {
                return ApiError::forbidden(
                    "missing_csrf_token",
                    "X-CSRF-Token header is required for this request",
                )
                .into_response();
            }
            Some(t) if !defense.check_csrf(Some(t)) => {
                return ApiError::forbidden(
                    "invalid_csrf_token",
                    "X-CSRF-Token does not match this process",
                )
                .into_response();
            }
            _ => {}
        }
    }

    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csrf_token_is_64_hex_chars_and_unique() {
        let a = generate_csrf_token();
        let b = generate_csrf_token();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn host_check_accepts_only_localhost_with_port() {
        let defense = ApiDefense::new(8765, Arc::new("token".to_string()));
        assert!(defense.check_host(Some("127.0.0.1:8765")));
        assert!(defense.check_host(Some("localhost:8765")));
        assert!(defense.check_host(Some("LOCALHOST:8765")));
        assert!(!defense.check_host(Some("127.0.0.1")));
        assert!(!defense.check_host(Some("127.0.0.1:9999")));
        assert!(!defense.check_host(Some("localhost:9999")));
        assert!(!defense.check_host(Some("example.com:8765")));
        assert!(!defense.check_host(Some("127.0.0.1:8765.evil.example")));
        assert!(!defense.check_host(None));
    }

    #[test]
    fn origin_check_allows_absent_and_same_origin_only() {
        let defense = ApiDefense::new(8765, Arc::new("token".to_string()));
        assert!(defense.check_origin(None));
        assert!(defense.check_origin(Some("http://127.0.0.1:8765")));
        assert!(defense.check_origin(Some("http://localhost:8765")));
        assert!(!defense.check_origin(Some("http://127.0.0.1:9999")));
        assert!(!defense.check_origin(Some("https://evil.example")));
        assert!(!defense.check_origin(Some("http://127.0.0.1:8765.evil.example")));
    }

    #[test]
    fn csrf_check_requires_exact_token() {
        let defense = ApiDefense::new(8765, Arc::new("secret-token".to_string()));
        assert!(defense.check_csrf(Some("secret-token")));
        assert!(!defense.check_csrf(Some("secret-toke")));
        assert!(!defense.check_csrf(Some("secret-token ")));
        assert!(!defense.check_csrf(None));
    }
}
