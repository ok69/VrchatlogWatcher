//! Automatic update checking (DESIGN.md §11, Stage 4).
//!
//! Checks GitHub Releases for a newer version and notifies the user.
//! Notification only: no download, no replacement (DESIGN.md §11.2,
//! coordinator decision — automatic replacement waits for signed
//! distribution). The check runs in a background task (30 s after
//! startup when `updates.check_on_startup` is on, then every
//! `updates.interval_hours`, plus manual checks), never blocking log
//! watching; a failed check is recorded quietly and retried next time.
//!
//! Storage split (coordinator decision):
//! - User settings live in `config.updates` (`check_on_startup`,
//!   `interval_hours`, `include_prerelease`). Its `skipped_version` /
//!   `last_checked_at` fields are still honoured on read for backward
//!   compatibility, but the checker never writes them.
//! - Runtime state lives in `app_state.json` (`last_update_check_at`,
//!   `skipped_update_version`, plus `last_notified_update_version` for
//!   the once-per-version toast suppression that survives restarts).
//! - Skipping is done from the UI via `PUT /api/config`
//!   (`updates.skipped_version`); the checker treats a version as
//!   skipped when it matches either stored value.
//!
//! Version comparison uses the `semver` crate: the leading `v` of a
//! GitHub tag (e.g. `v0.2.0`) is stripped first, and prerelease
//! precedence follows semver (`1.0.0-beta.1 < 1.0.0`).

use std::path::PathBuf;
use std::time::Duration;

#[cfg(test)]
use std::sync::Mutex as StdMutex;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::app_state::{load_app_state, save_app_state, AppStateFile};
use crate::models::AppState;
use crate::notifications::NotificationKind;
use crate::rejected_events::{format_unix_local, now_unix};

/// Current version of this binary (from `Cargo.toml`).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// GitHub API base URL. The repo is fixed: ok69/VrchatlogWatcher.
pub const GITHUB_API_BASE: &str = "https://api.github.com";
const GITHUB_REPO: &str = "ok69/VrchatlogWatcher";

/// How long a GitHub API request may take before it counts as failed.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Delay after startup before the first automatic check (§11.1).
const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(30);

/// One GitHub release, as returned by the Releases API. Only the fields
/// the checker reads are modelled; `draft` releases are never candidates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GithubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub published_at: Option<String>,
}

/// Parses one release object (the `/releases/latest` shape). Test
/// helper for §16.1 parse coverage (the fetch path uses `resp.json()`).
#[cfg(test)]
pub fn parse_release_json(json: &str) -> Result<GithubRelease, serde_json::Error> {
    serde_json::from_str(json)
}

/// Parses a release list (the `/releases` shape). Test helper, as above.
#[cfg(test)]
pub fn parse_release_list_json(json: &str) -> Result<Vec<GithubRelease>, serde_json::Error> {
    serde_json::from_str(json)
}

/// First non-draft release in list order (newest first from the API).
pub fn pick_latest_non_draft(releases: Vec<GithubRelease>) -> Option<GithubRelease> {
    releases.into_iter().find(|r| !r.draft)
}

/// Strips the leading `v` from a GitHub tag name (`v0.2.0` -> `0.2.0`).
pub fn strip_version_prefix(tag: &str) -> &str {
    tag.strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag)
}

/// Parses a tag (or bare version) as semver. Returns `None` for tags
/// that are not valid semver (e.g. `nightly`); those are never treated
/// as a newer version.
pub fn parse_version(tag: &str) -> Option<semver::Version> {
    semver::Version::parse(strip_version_prefix(tag.trim())).ok()
}

/// Whether `latest_tag` is a newer version than `current` (semver
/// comparison, prerelease precedence included). Unparseable tags are
/// never newer.
pub fn is_newer_version(current: &str, latest_tag: &str) -> bool {
    match (parse_version(current), parse_version(latest_tag)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Whether two version strings denote the same version, ignoring a
/// leading `v` and (when both parse) semver-normalised form. Falls back
/// to plain string comparison for unparseable input.
pub fn versions_equal(a: &str, b: &str) -> bool {
    match (parse_version(a), parse_version(b)) {
        (Some(x), Some(y)) => x == y,
        _ => strip_version_prefix(a.trim()) == strip_version_prefix(b.trim()),
    }
}

/// Whether `version` is skipped: it matches the skip stored in config
/// (`updates.skipped_version`, legacy/back-compat) or in app state
/// (`skipped_update_version`, written by the checker-era UI flow).
pub fn is_version_skipped(
    version: &str,
    config_skipped: &Option<String>,
    app_state_skipped: &Option<String>,
) -> bool {
    config_skipped
        .as_ref()
        .map(|s| versions_equal(version, s))
        .unwrap_or(false)
        || app_state_skipped
            .as_ref()
            .map(|s| versions_equal(version, s))
            .unwrap_or(false)
}

/// The skipped version to display: the app-state value wins, falling
/// back to the config value (either one is honoured by the skip check).
pub fn effective_skipped_version(
    config_skipped: &Option<String>,
    app_state_skipped: &Option<String>,
) -> Option<String> {
    app_state_skipped
        .clone()
        .or_else(|| config_skipped.clone())
}

/// Whether a toast may be sent for `tag`: not skipped, and not already
/// notified for this version (the caller also requires the version to
/// actually be newer — see `UpdateStatus::update_available`).
pub fn should_notify_update(
    tag: &str,
    config_skipped: &Option<String>,
    app_state_skipped: &Option<String>,
    last_notified: &Option<String>,
) -> bool {
    if is_version_skipped(tag, config_skipped, app_state_skipped) {
        return false;
    }
    if let Some(notified) = last_notified {
        if versions_equal(tag, notified) {
            return false;
        }
    }
    true
}

/// Update state served by `GET /api/update` (DESIGN.md §12) and shown
/// in the info tab.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateStatus {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub latest_url: Option<String>,
    pub latest_prerelease: bool,
    pub last_checked_at: Option<String>,
    pub skipped_version: Option<String>,
    pub update_available: bool,
    pub checking: bool,
    /// Last check failure, if any (network error, rate limit, ...).
    /// `None` means the last check completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            latest_url: None,
            latest_prerelease: false,
            last_checked_at: None,
            skipped_version: None,
            update_available: false,
            checking: false,
            error: None,
        }
    }
}

impl UpdateStatus {
    /// Recomputes `update_available` / `skipped_version` for a stored
    /// latest version against the current skip settings.
    fn refresh_availability(
        &mut self,
        config_skipped: &Option<String>,
        app_state_skipped: &Option<String>,
    ) {
        self.skipped_version =
            effective_skipped_version(config_skipped, app_state_skipped);
        self.update_available = self.latest_version.as_ref().map(|v| {
            is_newer_version(CURRENT_VERSION, v)
                && !is_version_skipped(v, config_skipped, app_state_skipped)
        }).unwrap_or(false);
    }
}

/// Builds the `reqwest` client used for GitHub API calls: short timeout
/// so a stalled network never holds up a manual check for long.
pub fn build_update_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Renders a reqwest error with its source chain, so the log and the
/// info tab show the actual cause (e.g. `InvalidCertificate
/// (UnknownIssuer)` behind a proxy) instead of only the top-level
/// "error sending request" message.
fn describe_error(err: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut parts = vec![err.to_string()];
    let mut source = err.source();
    while let Some(s) = source {
        parts.push(s.to_string());
        source = s.source();
    }
    parts.join(": ")
}

/// Fetches the newest applicable release from the GitHub Releases API.
/// - `include_prerelease = false`: `GET /releases/latest` (stable only).
/// - `include_prerelease = true`: `GET /releases?per_page=10`, first
///   non-draft entry (prereleases included).
///
/// Returns `Ok(None)` when the repo has no (applicable) releases yet —
/// `GET /releases/latest` answers 404 then, which is a normal outcome,
/// not an error. Drafts are never candidates. Any other non-2xx (rate
/// limit included) is an `Err` with the status and a short body excerpt.
///
/// `api_base` is the GitHub API root (overridable for tests); the
/// request carries the mandatory `User-Agent` and the
/// `application/vnd.github+json` Accept header.
pub async fn fetch_latest_release(
    client: &reqwest::Client,
    api_base: &str,
    include_prerelease: bool,
) -> Result<Option<GithubRelease>, String> {
    let base = api_base.trim_end_matches('/');
    let url = if include_prerelease {
        format!("{base}/repos/{GITHUB_REPO}/releases?per_page=10")
    } else {
        format!("{base}/repos/{GITHUB_REPO}/releases/latest")
    };
    let resp = client
        .get(&url)
        .header(
            "User-Agent",
            format!("VrchatlogWatcher/{CURRENT_VERSION}"),
        )
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub API request failed: {}", describe_error(&e)))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND && !include_prerelease {
        // No releases published yet: a normal outcome, not a failure.
        return Ok(None);
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(200).collect();
        return Err(format!("GitHub API returned {status}: {snippet}"));
    }
    if include_prerelease {
        let releases: Vec<GithubRelease> = resp
            .json()
            .await
            .map_err(|e| format!("GitHub API returned an unreadable release list: {e}"))?;
        Ok(pick_latest_non_draft(releases))
    } else {
        let release: GithubRelease = resp
            .json()
            .await
            .map_err(|e| format!("GitHub API returned an unreadable release: {e}"))?;
        if release.draft {
            Ok(None)
        } else {
            Ok(Some(release))
        }
    }
}

/// Reads the update bookkeeping out of `app_state.json`:
/// (last_checked_at, skipped_update_version, last_notified_update_version).
/// Missing file / missing path yields all-`None`.
fn load_update_bookkeeping(
    path: &Option<PathBuf>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(path) = path else {
        return (None, None, None);
    };
    let file = load_app_state(path);
    (
        file.last_update_check_at,
        file.skipped_update_version,
        file.last_notified_update_version,
    )
}

/// Applies `mutate` to `app_state.json` and saves it atomically.
/// Failures only warn — the in-memory status stays authoritative.
fn persist_update_bookkeeping(path: &Option<PathBuf>, mutate: impl FnOnce(&mut AppStateFile)) {
    let Some(path) = path else {
        return;
    };
    let mut file = load_app_state(path);
    mutate(&mut file);
    if let Err(err) = save_app_state(path, &file) {
        warn!("Could not save app state {}: {err}", path.display());
    }
}

/// The stored status refreshed against the live config and app-state
/// skip values, for `GET /api/update`. A skip set via `PUT /api/config`
/// is reflected immediately, without waiting for the next check.
pub async fn view_update_status(state: &AppState) -> UpdateStatus {
    let mut status = state.update_status.read().await.clone();
    let config = state.config_service.snapshot().config.clone();
    let (last_checked_file, skipped_file, _notified) =
        load_update_bookkeeping(&state.app_state_path);
    status.last_checked_at = last_checked_file
        .or_else(|| config.updates.last_checked_at.clone())
        .or(status.last_checked_at);
    status.refresh_availability(&config.updates.skipped_version, &skipped_file);
    status
}

/// Runs one update check: fetches the newest release, refreshes the
/// shared status, records `last_checked_at` in `app_state.json`, and —
/// for automatic checks only — sends the `UpdateAvailable` toast once
/// per version (suppressed when skipped, or when this version was
/// already notified, including across restarts).
///
/// Manual checks (`manual = true`, tray / `POST /api/update`) never send
/// a toast; the caller shows the returned state in the UI instead.
/// Concurrent triggers are serialized: a second caller gets the
/// in-flight snapshot (`checking: true`) instead of starting a second
/// fetch.
pub async fn run_update_check(state: &AppState, manual: bool) -> UpdateStatus {
    let Ok(_guard) = state.update_check_lock.clone().try_lock_owned() else {
        return view_update_status(state).await;
    };

    {
        let mut status = state.update_status.write().await;
        status.checking = true;
        status.error = None;
    }

    let config = state.config_service.snapshot().config.clone();
    let (_prev_checked, skipped_app_state, last_notified) =
        load_update_bookkeeping(&state.app_state_path);

    let client = build_update_client();
    let fetched =
        fetch_latest_release(&client, &state.update_api_base, config.updates.include_prerelease)
            .await;

    let checked_at = format_unix_local(now_unix());
    let finished = {
        let mut status = state.update_status.write().await;
        status.checking = false;
        status.last_checked_at = Some(checked_at.clone());
        match fetched {
            Ok(Some(release)) => {
                status.error = None;
                status.latest_version = Some(release.tag_name.clone());
                status.latest_url = Some(release.html_url.clone());
                status.latest_prerelease = release.prerelease;
                status.refresh_availability(
                    &config.updates.skipped_version,
                    &skipped_app_state,
                );
            }
            Ok(None) => {
                // No releases published (yet): not an error, and any
                // previously known latest version stays unknown.
                status.error = None;
                status.latest_version = None;
                status.latest_url = None;
                status.latest_prerelease = false;
                status.refresh_availability(
                    &config.updates.skipped_version,
                    &skipped_app_state,
                );
            }
            Err(err) => {
                warn!("Update check failed: {err}");
                status.error = Some(err);
                // Keep the previously known latest version; availability
                // is recomputed against the current skip settings.
                status.refresh_availability(
                    &config.updates.skipped_version,
                    &skipped_app_state,
                );
            }
        }
        status.clone()
    };

    // Runtime state goes to app_state.json, never to config.updates
    // (coordinator decision).
    persist_update_bookkeeping(&state.app_state_path, |file| {
        file.last_update_check_at = Some(checked_at.clone());
    });

    if !manual && finished.update_available {
        if let Some(tag) = &finished.latest_version {
            if should_notify_update(
                tag,
                &config.updates.skipped_version,
                &skipped_app_state,
                &last_notified,
            ) {
                info!("New version available: {tag}");
                let settings = config.notifications.clone();
                state
                    .notifier
                    .notify(
                        &settings,
                        NotificationKind::UpdateAvailable,
                        tag,
                        &format!("新しいバージョンがあります: {tag}"),
                        &format!(
                            "VrchatlogWatcher {tag} が公開されました。情報タブからリリースページを開けます。"
                        ),
                    )
                    .await;
                let tag = tag.clone();
                persist_update_bookkeeping(&state.app_state_path, |file| {
                    file.last_notified_update_version = Some(tag);
                });
            }
        }
    }

    // Live-refresh the info tab (its WS handler reloads on status_changed).
    let _ = state.ui_tx.send(state.status_changed_message());
    finished
}

/// Background update-check loop (DESIGN.md §11.1): when
/// `updates.check_on_startup` is on, the first check runs 30 s after
/// startup; afterwards a check runs every `updates.interval_hours`
/// (re-read each round so a hot-reloaded interval takes effect).
/// Exits when the shutdown signal arrives. Never blocks log watching:
/// the loop only sleeps and spawns the (async) check.
pub async fn run_update_checker_loop(state: AppState) {
    let mut first = true;
    loop {
        let updates = state.config_service.snapshot().config.updates.clone();
        if first {
            first = false;
            if updates.check_on_startup {
                if sleep_or_shutdown(&state, STARTUP_CHECK_DELAY).await {
                    return;
                }
                run_update_check(&state, false).await;
            }
        }
        let interval = Duration::from_secs(updates.interval_hours.max(1) * 3600);
        if sleep_or_shutdown(&state, interval).await {
            return;
        }
        run_update_check(&state, false).await;
    }
}

/// Sleeps for `duration`, returning `true` early when shutdown is
/// signalled.
async fn sleep_or_shutdown(state: &AppState, duration: Duration) -> bool {
    let mut shutdown = state.shutdown_rx.clone();
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = async {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
        } => true,
    }
}

    /// Serves one canned response for every request until aborted, and
    /// records the first request line + headers it saw. Shared with the
    /// server tests (`server.rs`).
    #[cfg(test)]
    pub(crate) async fn mock_github_server(
        status: u16,
        body: String,
    ) -> (
        std::net::SocketAddr,
        Arc<StdMutex<Option<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
        let seen_clone = seen.clone();
        let reason = match status {
            200 => "OK",
            403 => "Forbidden",
            404 => "Not Found",
            _ => "Status",
        };
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen_clone.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    {
                        let mut guard = seen.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(request);
                        }
                    }
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, seen, task)
    }

#[cfg(test)]
pub(crate) fn test_next_release_tag() -> String {
    // A test release must stay newer when Cargo.toml is bumped.
    let current = semver::Version::parse(CURRENT_VERSION).expect("valid package version");
    format!("v{}.{}.{}", current.major, current.minor, current.patch + 1)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::config::Config;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_update_{name}_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ---- Version comparison (§11.1, §16.1) ----

    #[test]
    fn version_comparison_stable_versions() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(is_newer_version("0.1.9", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.0"));
        assert!(!is_newer_version("1.0.0", "0.9.9"));
        assert!(is_newer_version("0.1.0", "0.1.1"));
    }

    #[test]
    fn version_comparison_prereleases_follow_semver() {
        // A prerelease is older than the release with the same numbers.
        assert!(!is_newer_version("1.0.0", "1.0.0-beta.1"));
        assert!(is_newer_version("1.0.0-beta.1", "1.0.0"));
        // Prerelease ordering: alpha < alpha.1 < alpha.beta < beta <
        // beta.2 < beta.11 < rc.1 < release.
        assert!(is_newer_version("1.0.0-alpha", "1.0.0-alpha.1"));
        assert!(is_newer_version("1.0.0-alpha.1", "1.0.0-alpha.beta"));
        assert!(is_newer_version("1.0.0-alpha.beta", "1.0.0-beta"));
        assert!(is_newer_version("1.0.0-beta", "1.0.0-beta.2"));
        assert!(is_newer_version("1.0.0-beta.2", "1.0.0-beta.11"));
        assert!(is_newer_version("1.0.0-beta.11", "1.0.0-rc.1"));
        assert!(is_newer_version("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0-beta.11", "1.0.0-beta.2"));
        // Numeric identifiers compare numerically, not lexically.
        assert!(!is_newer_version("1.0.0-beta.11", "1.0.0-beta.2"));
        // A newer prerelease line is still newer than the current stable
        // when its base version is higher.
        assert!(is_newer_version("0.1.0", "v0.2.0-beta.1"));
        // Current is a prerelease, latest is the matching stable.
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
    }

    #[test]
    fn version_comparison_rejects_unparseable_tags() {
        assert!(!is_newer_version("0.1.0", "nightly"));
        assert!(!is_newer_version("0.1.0", "v1.2"));
        assert!(!is_newer_version("0.1.0", ""));
        assert!(!is_newer_version("0.1.0", "0.2.0-"));
        assert!(!is_newer_version("not-a-version", "0.2.0"));
    }

    #[test]
    fn versions_equal_ignores_leading_v() {
        assert!(versions_equal("v0.2.0", "0.2.0"));
        assert!(versions_equal("0.2.0", "v0.2.0"));
        assert!(versions_equal("v0.2.0-beta.1", "0.2.0-beta.1"));
        assert!(!versions_equal("0.2.0", "0.2.1"));
        assert!(!versions_equal("0.2.0-beta.1", "0.2.0"));
        assert!(versions_equal("nightly", "nightly"));
        assert!(!versions_equal("nightly", "v0.2.0"));
    }

    // ---- Skip / notify suppression ----

    #[test]
    fn skip_check_honours_config_and_app_state() {
        let cfg = Some("v0.2.0".to_string());
        let app = Some("0.3.0".to_string());
        assert!(is_version_skipped("0.2.0", &cfg, &None));
        assert!(is_version_skipped("v0.2.0", &cfg, &None));
        assert!(is_version_skipped("0.3.0", &None, &app));
        assert!(is_version_skipped("v0.3.0", &None, &app));
        assert!(is_version_skipped("0.2.0", &cfg, &app));
        assert!(!is_version_skipped("0.4.0", &cfg, &app));
        assert!(!is_version_skipped("0.2.0", &None, &None));
        // Display value: app-state wins, config is the fallback.
        assert_eq!(
            effective_skipped_version(&cfg, &app),
            Some("0.3.0".to_string())
        );
        assert_eq!(effective_skipped_version(&cfg, &None), cfg);
        assert_eq!(effective_skipped_version(&None, &None), None);
    }

    #[test]
    fn should_notify_update_suppresses_skipped_and_already_notified() {
        let none: Option<String> = None;
        assert!(should_notify_update("v0.2.0", &none, &none, &none));
        // Skipped in either store.
        assert!(!should_notify_update(
            "v0.2.0",
            &Some("0.2.0".to_string()),
            &none,
            &none
        ));
        assert!(!should_notify_update(
            "v0.2.0",
            &none,
            &Some("v0.2.0".to_string()),
            &none
        ));
        // Already notified for this version (across restarts).
        assert!(!should_notify_update(
            "v0.2.0",
            &none,
            &none,
            &Some("0.2.0".to_string())
        ));
        // A different version is still notifiable.
        assert!(should_notify_update(
            "v0.3.0",
            &none,
            &none,
            &Some("0.2.0".to_string())
        ));
    }

    #[test]
    fn status_refresh_computes_availability() {
        let tag = test_next_release_tag();
        let unprefixed = tag.trim_start_matches('v');
        let mut status = UpdateStatus {
            latest_version: Some(tag.clone()),
            ..UpdateStatus::default()
        };
        status.refresh_availability(&None, &None);
        assert!(status.update_available);
        assert_eq!(status.skipped_version, None);

        // Same version is not an update; older is not either.
        status.latest_version = Some(format!("v{CURRENT_VERSION}"));
        status.refresh_availability(&None, &None);
        assert!(!status.update_available);
        status.latest_version = Some("v0.0.9".to_string());
        status.refresh_availability(&None, &None);
        assert!(!status.update_available);

        // Skipped version is not available, in either store.
        status.latest_version = Some(tag.clone());
        status.refresh_availability(&Some(unprefixed.to_string()), &None);
        assert!(!status.update_available);
        assert_eq!(status.skipped_version, Some(unprefixed.to_string()));
        status.refresh_availability(&None, &Some(tag.clone()));
        assert!(!status.update_available);
        assert_eq!(status.skipped_version, Some(tag.clone()));

        // No latest version known: nothing available.
        status.latest_version = None;
        status.refresh_availability(&None, &None);
        assert!(!status.update_available);
    }

    // ---- GitHub response parsing (§16.1) ----

    #[test]
    fn parses_stable_release_json() {
        let release = parse_release_json(
            r#"{
                "tag_name": "v0.2.0",
                "name": "v0.2.0",
                "html_url": "https://github.com/ok69/VrchatlogWatcher/releases/tag/v0.2.0",
                "prerelease": false,
                "draft": false,
                "published_at": "2026-12-20T10:00:00Z"
            }"#,
        )
        .unwrap();
        assert_eq!(release.tag_name, "v0.2.0");
        assert_eq!(release.name.as_deref(), Some("v0.2.0"));
        assert!(release.html_url.contains("releases/tag/v0.2.0"));
        assert!(!release.prerelease);
        assert!(!release.draft);
        assert_eq!(release.published_at.as_deref(), Some("2026-12-20T10:00:00Z"));
        assert!(is_newer_version("0.1.0", &release.tag_name));
    }

    #[test]
    fn parses_prerelease_release_json_with_missing_optionals() {
        // Minimal payload: optional fields absent.
        let release = parse_release_json(
            r#"{"tag_name": "v0.3.0-beta.1", "prerelease": true, "draft": false}"#,
        )
        .unwrap();
        assert_eq!(release.tag_name, "v0.3.0-beta.1");
        assert!(release.prerelease);
        assert_eq!(release.name, None);
        assert_eq!(release.html_url, "");
        assert_eq!(release.published_at, None);
    }

    #[test]
    fn release_list_picks_first_non_draft() {
        let releases = parse_release_list_json(
            r#"[
                {"tag_name": "v0.4.0", "draft": true, "prerelease": false},
                {"tag_name": "v0.3.0-beta.1", "draft": false, "prerelease": true},
                {"tag_name": "v0.2.0", "draft": false, "prerelease": false}
            ]"#,
        )
        .unwrap();
        let picked = pick_latest_non_draft(releases).unwrap();
        assert_eq!(picked.tag_name, "v0.3.0-beta.1");
        assert!(picked.prerelease);

        let all_drafts = parse_release_list_json(
            r#"[{"tag_name": "v0.4.0", "draft": true}]"#,
        )
        .unwrap();
        assert!(pick_latest_non_draft(all_drafts).is_none());
        assert!(pick_latest_non_draft(vec![]).is_none());
    }

    #[test]
    fn malformed_release_json_is_an_error() {
        assert!(parse_release_json("{not json").is_err());
        assert!(parse_release_json(r#"{"name": "no tag"}"#).is_err());
    }

    // ---- HTTP fetch against a local mock GitHub API (§16.2) ----

    fn release_body(tag: &str, prerelease: bool, draft: bool) -> String {
        format!(
            r#"{{"tag_name": "{tag}", "name": "{tag}", "html_url": "https://github.com/ok69/VrchatlogWatcher/releases/tag/{tag}", "prerelease": {prerelease}, "draft": {draft}, "published_at": "2026-12-20T10:00:00Z"}}"#,
        )
    }

    #[tokio::test]
    async fn fetch_stable_release_uses_latest_endpoint_and_headers() {
        let (addr, seen, task) = mock_github_server(200, release_body("v0.2.0", false, false)).await;
        let client = build_update_client();
        let release = fetch_latest_release(&client, &format!("http://{addr}"), false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(release.tag_name, "v0.2.0");
        let request = seen.lock().unwrap().clone().unwrap();
        assert!(request.contains("GET /repos/ok69/VrchatlogWatcher/releases/latest"));
        // Header names are lowercased on the wire by reqwest/hyper.
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains("user-agent: vrchatlogwatcher/"));
        assert!(lower.contains("accept: application/vnd.github+json"));
        task.abort();
    }

    #[tokio::test]
    async fn fetch_prerelease_uses_list_endpoint_and_skips_drafts() {
        let list = format!(
            "[{}, {}, {}]",
            release_body("v0.4.0", false, true),
            release_body("v0.3.0-beta.1", true, false),
            release_body("v0.2.0", false, false),
        );
        let (addr, seen, task) = mock_github_server(200, list).await;
        let client = build_update_client();
        let release = fetch_latest_release(&client, &format!("http://{addr}"), true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(release.tag_name, "v0.3.0-beta.1");
        assert!(release.prerelease);
        let request = seen.lock().unwrap().clone().unwrap();
        assert!(request.contains("GET /repos/ok69/VrchatlogWatcher/releases?per_page=10"));
        task.abort();
    }

    #[tokio::test]
    async fn fetch_returns_none_when_no_release_is_published() {
        // `GET /releases/latest` answers 404 while the repo has no releases.
        let (addr, _seen, task) =
            mock_github_server(404, r#"{"message":"Not Found"}"#.to_string()).await;
        let client = build_update_client();
        assert!(
            fetch_latest_release(&client, &format!("http://{addr}"), false)
                .await
                .unwrap()
                .is_none()
        );
        task.abort();

        // An all-draft / empty list is likewise "no release".
        let (addr, _seen, task) = mock_github_server(200, "[]".to_string()).await;
        let client = build_update_client();
        assert!(
            fetch_latest_release(&client, &format!("http://{addr}"), true)
                .await
                .unwrap()
                .is_none()
        );
        task.abort();
    }

    #[tokio::test]
    async fn fetch_reports_rate_limit_and_bad_json_as_errors() {
        let (addr, _seen, task) = mock_github_server(
            403,
            r#"{"message":"API rate limit exceeded"}"#.to_string(),
        )
        .await;
        let client = build_update_client();
        let err = fetch_latest_release(&client, &format!("http://{addr}"), false)
            .await
            .unwrap_err();
        assert!(err.contains("403"), "unexpected error: {err}");
        task.abort();

        let (addr, _seen, task) =
            mock_github_server(200, "{not json".to_string()).await;
        let client = build_update_client();
        assert!(
            fetch_latest_release(&client, &format!("http://{addr}"), false)
                .await
                .is_err()
        );
        task.abort();
    }

    // ---- run_update_check: state, persistence, suppression ----

    fn check_state(api_base: String, app_state_path: PathBuf) -> AppState {
        let mut state = AppState::with_detailed_mode(16, false);
        state.config_service =
            crate::config_service::ConfigService::from_config(Config::default());
        // Disabled notifier: the update-check test must not fire a real
        // WinRT toast from the test process (Windows).
        state.notifier = Arc::new(crate::notifications::Notifier::disabled());
        state.update_api_base = api_base;
        state.app_state_path = Some(app_state_path);
        state
    }

    #[tokio::test]
    async fn run_update_check_records_state_and_notifies_once_per_version() {
        let tag = test_next_release_tag();
        let dir = temp_dir("check_once");
        let app_state_path = dir.join("app_state.json");
        let (addr, _seen, task) =
            mock_github_server(200, release_body(&tag, false, false)).await;
        let state = check_state(format!("http://{addr}"), app_state_path.clone());

        // Automatic check: new version found, toast recorded as notified.
        let status = run_update_check(&state, false).await;
        assert!(status.update_available);
        assert_eq!(status.latest_version.as_deref(), Some(tag.as_str()));
        assert!(status.latest_url.as_deref().unwrap().contains(tag.as_str()));
        assert!(!status.latest_prerelease);
        assert!(!status.checking);
        assert_eq!(status.error, None);
        assert!(status.last_checked_at.is_some());

        // Bookkeeping persisted to app_state.json (not config).
        let saved = load_app_state(&app_state_path);
        assert_eq!(saved.last_update_check_at, status.last_checked_at);
        assert_eq!(
            saved.last_notified_update_version.as_deref(),
            Some(tag.as_str())
        );

        // Second automatic check (simulating a restart: fresh AppState
        // sharing the same app_state.json): the version is already
        // notified, so the recorded value must not change and no second
        // toast is due.
        let state2 = check_state(format!("http://{addr}"), app_state_path.clone());
        let status2 = run_update_check(&state2, false).await;
        assert!(status2.update_available);
        assert!(!should_notify_update(
            &tag,
            &None,
            &None,
            &load_app_state(&app_state_path).last_notified_update_version,
        ));
        assert_eq!(
            load_app_state(&app_state_path).last_notified_update_version.as_deref(),
            Some(tag.as_str())
        );
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_update_check_manual_never_notifies_but_updates_state() {
        let tag = test_next_release_tag();
        let dir = temp_dir("check_manual");
        let app_state_path = dir.join("app_state.json");
        let (addr, _seen, task) =
            mock_github_server(200, release_body(&tag, false, false)).await;
        let state = check_state(format!("http://{addr}"), app_state_path.clone());

        // Manual check shows the state but records no notification.
        let status = run_update_check(&state, true).await;
        assert!(status.update_available);
        assert_eq!(
            load_app_state(&app_state_path).last_notified_update_version,
            None
        );
        assert!(status.last_checked_at.is_some());

        // A later automatic check for the same version still notifies
        // (it has never been notified).
        let status = run_update_check(&state, false).await;
        assert!(status.update_available);
        assert_eq!(
            load_app_state(&app_state_path).last_notified_update_version.as_deref(),
            Some(tag.as_str())
        );
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_update_check_skipped_version_is_not_available() {
        let tag = test_next_release_tag();
        let dir = temp_dir("check_skipped");
        let app_state_path = dir.join("app_state.json");
        let (addr, _seen, task) =
            mock_github_server(200, release_body(&tag, false, false)).await;
        let mut state = check_state(format!("http://{addr}"), app_state_path.clone());
        // Skip via config (the UI's PUT /api/config path).
        let mut cfg = Config::default();
        cfg.updates.skipped_version = Some(tag.trim_start_matches('v').to_string());
        state.config_service = crate::config_service::ConfigService::from_config(cfg);

        let status = run_update_check(&state, false).await;
        assert!(!status.update_available);
        assert_eq!(status.skipped_version.as_deref(), Some(tag.trim_start_matches('v')));
        assert_eq!(status.latest_version.as_deref(), Some(tag.as_str()));
        // No toast for a skipped version.
        assert_eq!(
            load_app_state(&app_state_path).last_notified_update_version,
            None
        );

        // Skip via app_state.json is honoured the same way.
        let mut cfg = Config::default();
        cfg.updates.skipped_version = None;
        state.config_service = crate::config_service::ConfigService::from_config(cfg);
        persist_update_bookkeeping(&state.app_state_path, |file| {
            file.skipped_update_version = Some(tag.clone());
        });
        let status = run_update_check(&state, false).await;
        assert!(!status.update_available);
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_update_check_failure_is_recorded_and_keeps_running() {
        let dir = temp_dir("check_failure");
        let app_state_path = dir.join("app_state.json");
        let (addr, _seen, task) = mock_github_server(
            403,
            r#"{"message":"API rate limit exceeded"}"#.to_string(),
        )
        .await;
        let state = check_state(format!("http://{addr}"), app_state_path.clone());

        let status = run_update_check(&state, false).await;
        assert!(!status.update_available);
        assert_eq!(status.latest_version, None);
        assert!(status.error.as_deref().unwrap().contains("403"));
        assert!(status.last_checked_at.is_some());
        // The failure is recorded, not fatal: the watcher keeps running
        // and the next check can succeed.
        assert_eq!(
            load_app_state(&app_state_path).last_notified_update_version,
            None
        );
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_update_check_no_releases_is_not_an_error() {
        let dir = temp_dir("check_empty");
        let app_state_path = dir.join("app_state.json");
        let (addr, _seen, task) =
            mock_github_server(404, r#"{"message":"Not Found"}"#.to_string()).await;
        let state = check_state(format!("http://{addr}"), app_state_path.clone());

        let status = run_update_check(&state, false).await;
        assert!(!status.update_available);
        assert_eq!(status.latest_version, None);
        assert_eq!(status.error, None);
        assert!(status.last_checked_at.is_some());
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn view_update_status_reflects_a_later_skip() {
        let tag = test_next_release_tag();
        let dir = temp_dir("view_skip");
        let app_state_path = dir.join("app_state.json");
        let (addr, _seen, task) =
            mock_github_server(200, release_body(&tag, false, false)).await;
        let mut state = check_state(format!("http://{addr}"), app_state_path.clone());
        run_update_check(&state, true).await;
        assert!(view_update_status(&state).await.update_available);

        // Skip afterwards (as PUT /api/config would): the next view shows
        // the version as skipped without waiting for another check.
        let mut cfg = Config::default();
        cfg.updates.skipped_version = Some(tag.clone());
        state.config_service = crate::config_service::ConfigService::from_config(cfg);
        let viewed = view_update_status(&state).await;
        assert!(!viewed.update_available);
        assert_eq!(viewed.skipped_version.as_deref(), Some(tag.as_str()));
        assert_eq!(viewed.latest_version.as_deref(), Some(tag.as_str()));
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
