//! Rejected-domain events (DESIGN.md §5).
//!
//! When a URL is rejected because its host is not in `allowed_domains`,
//! the rejection is kept as an event instead of ending in a log warning:
//! one event per host (latest URL, first/last detection time, count),
//! retained for 7 days and at most 100 events, persisted to
//! `rejected_domains.json` next to `config.json` (coordinator decision:
//! persist from the first implementation, so events survive a restart).
//!
//! One-click allow / ignore live in the admin API (`server.rs`); this
//! module only owns the data, the eligibility rules, and the file format.
//!
//! Eligibility for one-click allow (§5.1): http/https only, no embedded
//! credentials, and no bare IP address as host. The suggested domain is
//! always the host itself — a subdomain is never widened to its parent.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::warn;

/// Maximum retained events (DESIGN.md §5.1: most recent 100).
pub const MAX_REJECTED_EVENTS: usize = 100;
/// Retention window in seconds (DESIGN.md §5.1: 7 days).
pub const REJECTED_RETENTION_SECS: u64 = 7 * 24 * 3600;
/// Schema version of `rejected_domains.json`.
pub const REJECTED_DOMAINS_SCHEMA_VERSION: u32 = 1;

/// `rejected_domains.json` lives next to `config.json`.
pub fn default_rejected_domains_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            parent.join("rejected_domains.json")
        }
        _ => PathBuf::from("rejected_domains.json"),
    }
}

/// Current Unix time in seconds.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Formats `secs` as local time. On Windows the OS local time is used;
/// elsewhere the timestamp is rendered in JST (+09:00), matching the
/// operator's timezone for the Linux dev/test environment.
pub fn format_unix_local(secs: u64) -> String {
    #[cfg(windows)]
    {
        let _ = secs;
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!(
            "{:04}/{:02}/{:02} {:02}:{:02}:{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
    #[cfg(not(windows))]
    {
        format_unix_with_offset(secs, 9 * 3600)
    }
}

/// Pure Unix-timestamp formatter for an explicit UTC offset (seconds).
/// Used on non-Windows platforms and by unit tests.
#[cfg(any(not(windows), test))]
pub fn format_unix_with_offset(secs: u64, offset_secs: i64) -> String {
    let shifted = secs as i64 + offset_secs;
    let days = shifted.div_euclid(86400);
    let secs_of_day = shifted.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    let h = secs_of_day / 3600;
    let m = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{year:04}/{month:02}/{day:02} {h:02}:{m:02}:{s:02}")
}

/// Days-since-epoch to (year, month, day), Howard Hinnant's algorithm.
#[cfg(any(not(windows), test))]
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Whether a rejected URL may be offered for one-click allow (§5.1).
/// Returns the normalized host when eligible, `None` otherwise:
/// non-http(s) scheme, embedded credentials, bare IP host, or no host.
pub fn rejection_eligible(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    // Only domain hosts are eligible: bare IPv4/IPv6 hosts (and missing
    // hosts) are not. `Host::Domain` excludes IPs by construction.
    let host = match parsed.host() {
        Some(url::Host::Domain(d)) => {
            d.trim_end_matches('.').to_ascii_lowercase()
        }
        _ => return None,
    };
    if host.is_empty() {
        return None;
    }
    Some(host)
}

/// Lifecycle of a rejected-domain event.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RejectedEventState {
    Pending,
    Ignored,
}

/// One aggregated rejected-domain event (DESIGN.md §5.1 example shape,
/// plus Unix timestamps for reliable retention math).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RejectedEvent {
    pub id: String,
    pub url: String,
    pub host: String,
    pub suggested_domain: String,
    pub reason: String,
    #[serde(default)]
    pub world_name: Option<String>,
    pub detected_at: String,
    pub last_detected_at: String,
    pub first_seen_unix: u64,
    pub last_seen_unix: u64,
    pub count: u32,
    pub state: RejectedEventState,
}

/// Outcome of recording a rejected URL.
#[derive(Debug, Clone)]
pub struct RecordOutcome {
    /// The (possibly updated) aggregated event.
    pub event: RejectedEvent,
    /// True when this detection created a new event rather than updating
    /// an existing one.
    pub is_new: bool,
    /// True when the host is on the notification-suppression list, so no
    /// toast should be sent for it (the event itself is still kept).
    pub suppressed: bool,
}

/// In-memory rejected-domain store, persisted as `rejected_domains.json`.
/// The struct itself is the file schema (`schema_version` 1).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RejectedEventStore {
    pub schema_version: u32,
    pub events: Vec<RejectedEvent>,
    /// Hosts the user muted with 「今後通知しない」: toasts are suppressed
    /// for them, but events are still recorded and listed (§5.2).
    pub suppressed_hosts: Vec<String>,
    /// Monotonic counter backing event ids (`rej-<n>`).
    pub next_id: u64,
}

impl Default for RejectedEventStore {
    fn default() -> Self {
        Self {
            schema_version: REJECTED_DOMAINS_SCHEMA_VERSION,
            events: Vec::new(),
            suppressed_hosts: Vec::new(),
            next_id: 1,
        }
    }
}

impl RejectedEventStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the store from `path`. A missing or corrupt file starts empty
    /// (the file is left untouched, mirroring `app_state.json`).
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(content) => match serde_json::from_str::<RejectedEventStore>(&content) {
                Ok(mut store) => {
                    store.schema_version = REJECTED_DOMAINS_SCHEMA_VERSION;
                    store.prune(now_unix());
                    store
                }
                Err(err) => {
                    warn!(
                        "Ignoring corrupt rejected-domains file {} ({err}); starting empty",
                        path.display()
                    );
                    Self::new()
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::new(),
            Err(err) => {
                warn!(
                    "Could not read rejected-domains file {} ({err}); starting empty",
                    path.display()
                );
                Self::new()
            }
        }
    }

    /// Atomically saves the store (temp file, flush + fsync, rename).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        crate::data_file::preserve_corrupt::<RejectedEventStore>(path)?;
        let tmp_path = path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(format!("{json}\n").as_bytes())?;
            file.sync_all()?;
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }

    /// Records a rejected URL, aggregating by host. Ineligible URLs
    /// (non-http(s), credentials, bare IP) return `None`.
    /// `now` is the Unix detection time; `display` its local-time string.
    pub fn record(
        &mut self,
        raw_url: &str,
        world_name: Option<String>,
        now: u64,
        display: String,
    ) -> Option<RecordOutcome> {
        let host = rejection_eligible(raw_url)?;
        let suppressed = self.is_suppressed(&host);
        if let Some(event) = self
            .events
            .iter_mut()
            .find(|e| e.host == host && e.state == RejectedEventState::Pending)
        {
            event.url = raw_url.to_string();
            event.last_detected_at = display;
            event.last_seen_unix = now;
            event.count += 1;
            if event.world_name.is_none() {
                event.world_name = world_name;
            }
            let event = event.clone();
            self.prune(now);
            return Some(RecordOutcome {
                event,
                is_new: false,
                suppressed,
            });
        }
        let id = format!("rej-{}", self.next_id);
        self.next_id += 1;
        let event = RejectedEvent {
            id,
            url: raw_url.to_string(),
            host: host.clone(),
            suggested_domain: host,
            reason: "domain_not_allowed".to_string(),
            world_name,
            detected_at: display.clone(),
            last_detected_at: display,
            first_seen_unix: now,
            last_seen_unix: now,
            count: 1,
            state: RejectedEventState::Pending,
        };
        self.events.push(event.clone());
        self.prune(now);
        Some(RecordOutcome {
            event,
            is_new: true,
            suppressed,
        })
    }

    /// Drops expired (>7 days since last detection) events and caps the
    /// store at the newest 100 events by last detection time.
    pub fn prune(&mut self, now: u64) {
        let cutoff = now.saturating_sub(REJECTED_RETENTION_SECS);
        self.events.retain(|e| e.last_seen_unix >= cutoff);
        if self.events.len() > MAX_REJECTED_EVENTS {
            self.events
                .sort_by_key(|e| std::cmp::Reverse(e.last_seen_unix));
            self.events.truncate(MAX_REJECTED_EVENTS);
        }
    }

    /// Number of events awaiting a decision (tray badge + tab count).
    pub fn pending_count(&self) -> usize {
        self.events
            .iter()
            .filter(|e| e.state == RejectedEventState::Pending)
            .count()
    }

    /// Pending events, newest detection first.
    pub fn pending_events(&self) -> Vec<RejectedEvent> {
        let mut events: Vec<RejectedEvent> = self
            .events
            .iter()
            .filter(|e| e.state == RejectedEventState::Pending)
            .cloned()
            .collect();
        events.sort_by_key(|e| std::cmp::Reverse(e.last_seen_unix));
        events
    }

    /// Ignored events, newest detection first (still allow-able later).
    pub fn ignored_events(&self) -> Vec<RejectedEvent> {
        let mut events: Vec<RejectedEvent> = self
            .events
            .iter()
            .filter(|e| e.state == RejectedEventState::Ignored)
            .cloned()
            .collect();
        events.sort_by_key(|e| std::cmp::Reverse(e.last_seen_unix));
        events
    }

    /// Removes the event for one-click allow; returns it (its `host` is
    /// the domain to add to `allowed_domains`). Returns `None` for an
    /// unknown id.
    pub fn allow(&mut self, id: &str) -> Option<RejectedEvent> {
        let pos = self.events.iter().position(|e| e.id == id)?;
        Some(self.events.remove(pos))
    }

    /// Closes the event without touching the allow-list. When
    /// `suppress_future` is set, the host joins the notification-
    /// suppression list. Returns the closed event and whether the host is
    /// now suppressed.
    pub fn ignore(&mut self, id: &str, suppress_future: bool) -> Option<(RejectedEvent, bool)> {
        let pos = self.events.iter().position(|e| e.id == id)?;
        self.events[pos].state = RejectedEventState::Ignored;
        let host = self.events[pos].host.clone();
        if suppress_future && !self.is_suppressed(&host) {
            self.suppressed_hosts.push(host.clone());
        }
        let suppressed = self.is_suppressed(&host);
        Some((self.events[pos].clone(), suppressed))
    }

    /// Whether toasts are suppressed for this host.
    pub fn is_suppressed(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.suppressed_hosts
            .iter()
            .any(|h| h.trim_end_matches('.').to_ascii_lowercase() == host)
    }
}

/// Sorted view for `GET /api/rejected-domains`: pending first (newest
/// first), then ignored (newest first).
pub fn sorted_events(store: &RejectedEventStore) -> Vec<RejectedEvent> {
    let mut events = store.pending_events();
    events.extend(store.ignored_events());
    events
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_rej_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn display(ts: u64) -> String {
        format_unix_with_offset(ts, 9 * 3600)
    }

    #[test]
    fn format_unix_with_offset_matches_known_date() {
        // 2026-12-15 00:00:00 UTC = 2026-12-15 09:00:00 JST.
        assert_eq!(
            format_unix_with_offset(1797292800, 9 * 3600),
            "2026/12/15 09:00:00"
        );
        assert_eq!(format_unix_with_offset(0, 0), "1970/01/01 00:00:00");
        // Negative offset (UTC-5): 2026-12-15 00:00 UTC -> 2026-12-14 19:00.
        assert_eq!(
            format_unix_with_offset(1797292800, -5 * 3600),
            "2026/12/14 19:00:00"
        );
    }

    #[test]
    fn eligibility_excludes_non_http_credentials_and_ip_hosts() {
        assert_eq!(
            rejection_eligible("https://example.com/watch/1"),
            Some("example.com".to_string())
        );
        // Host is lower-cased and a trailing dot is trimmed.
        assert_eq!(
            rejection_eligible("https://EXAMPLE.com./watch/1"),
            Some("example.com".to_string())
        );
        // Subdomain stays as-is (never widened to the parent domain).
        assert_eq!(
            rejection_eligible("https://sub.example.com/x"),
            Some("sub.example.com".to_string())
        );
        assert_eq!(rejection_eligible("ftp://example.com/x"), None);
        assert_eq!(rejection_eligible("file:///C:/x"), None);
        assert_eq!(
            rejection_eligible("https://user:pass@example.com/x"),
            None
        );
        assert_eq!(rejection_eligible("https://user@example.com/x"), None);
        assert_eq!(rejection_eligible("https://192.168.0.1/x"), None);
        assert_eq!(rejection_eligible("https://127.0.0.1/x"), None);
        assert_eq!(rejection_eligible("https://[::1]/x"), None);
        assert_eq!(rejection_eligible("not a url"), None);
        assert_eq!(rejection_eligible("https://:8080/x"), None);
    }

    #[test]
    fn record_aggregates_same_host_and_keeps_first_seen() {
        let mut store = RejectedEventStore::new();
        let t0 = 1797292800;
        let first = store
            .record(
                "https://example.com/watch/1",
                Some("World A".to_string()),
                t0,
                display(t0),
            )
            .unwrap();
        assert!(first.is_new);
        assert!(!first.suppressed);
        assert_eq!(first.event.count, 1);
        assert_eq!(first.event.host, "example.com");
        assert_eq!(first.event.suggested_domain, "example.com");
        assert_eq!(first.event.reason, "domain_not_allowed");
        assert_eq!(first.event.state, RejectedEventState::Pending);

        let second = store
            .record("https://example.com/watch/2", None, t0 + 60, display(t0 + 60))
            .unwrap();
        assert!(!second.is_new);
        assert_eq!(second.event.count, 2);
        assert_eq!(second.event.url, "https://example.com/watch/2");
        assert_eq!(second.event.first_seen_unix, t0);
        assert_eq!(second.event.last_seen_unix, t0 + 60);
        assert_eq!(second.event.detected_at, display(t0));
        assert_eq!(second.event.last_detected_at, display(t0 + 60));
        // World name from the first sighting is kept when the later one lacks it.
        assert_eq!(second.event.world_name.as_deref(), Some("World A"));

        // A different host is a separate event.
        let other = store
            .record("https://other.org/v/9", None, t0 + 120, display(t0 + 120))
            .unwrap();
        assert!(other.is_new);
        assert_eq!(store.pending_count(), 2);
        assert_eq!(store.events.len(), 2);
    }

    #[test]
    fn record_rejects_ineligible_urls() {
        let mut store = RejectedEventStore::new();
        assert!(store
            .record("https://10.0.0.5/video", None, 1000, display(1000))
            .is_none());
        assert!(store
            .record("https://user@example.com/video", None, 1000, display(1000))
            .is_none());
        assert_eq!(store.pending_count(), 0);
    }

    #[test]
    fn prune_drops_expired_events_and_caps_at_100() {
        let mut store = RejectedEventStore::new();
        let now = 1797292800;
        // Expired: last seen 8 days ago.
        store
            .record(
                "https://old.example/x",
                None,
                now - 8 * 86400,
                display(now - 8 * 86400),
            )
            .unwrap();
        // Exactly at the 7-day boundary: kept.
        store
            .record(
                "https://edge.example/x",
                None,
                now - REJECTED_RETENTION_SECS,
                display(now - REJECTED_RETENTION_SECS),
            )
            .unwrap();
        // Fresh.
        store
            .record("https://fresh.example/x", None, now, display(now))
            .unwrap();
        assert_eq!(store.pending_count(), 2);
        assert!(!store.events.iter().any(|e| e.id == "rej-1"));
        assert!(store.events.iter().any(|e| e.id == "rej-2"));

        // Fill past the cap: the oldest events are dropped.
        for i in 0..150 {
            store
                .record(
                    &format!("https://host{i}.example/x"),
                    None,
                    now + i as u64,
                    display(now + i as u64),
                )
                .unwrap();
        }
        assert_eq!(store.events.len(), MAX_REJECTED_EVENTS);
        // The newest event survives, the oldest does not.
        assert!(store.events.iter().any(|e| e.host == "host149.example"));
        assert!(!store.events.iter().any(|e| e.host == "host0.example"));
    }

    #[test]
    fn ignore_closes_event_and_optionally_suppresses_host() {
        let mut store = RejectedEventStore::new();
        let t0 = 1797292800;
        let outcome = store
            .record("https://example.com/a", None, t0, display(t0))
            .unwrap();
        let id = outcome.event.id.clone();

        let (closed, suppressed) = store.ignore(&id, false).unwrap();
        assert_eq!(closed.state, RejectedEventState::Ignored);
        assert!(!suppressed);
        assert_eq!(store.pending_count(), 0);
        assert_eq!(store.ignored_events().len(), 1);
        assert!(!store.is_suppressed("example.com"));

        // A later detection of the same host opens a fresh pending event
        // (ignore does not permanently hide the host).
        let again = store
            .record("https://example.com/b", None, t0 + 10, display(t0 + 10))
            .unwrap();
        assert!(again.is_new);
        assert_ne!(again.event.id, id);
        assert_eq!(store.pending_count(), 1);

        // Suppressing on ignore mutes toasts but keeps the event listed.
        let (closed2, suppressed2) = store.ignore(&again.event.id, true).unwrap();
        assert_eq!(closed2.state, RejectedEventState::Ignored);
        assert!(suppressed2);
        assert!(store.is_suppressed("example.com"));
        assert!(store.is_suppressed("EXAMPLE.COM"));
        let third = store
            .record("https://example.com/c", None, t0 + 20, display(t0 + 20))
            .unwrap();
        assert!(third.suppressed);
        assert_eq!(store.pending_count(), 1);
    }

    #[test]
    fn allow_removes_event_and_unknown_ids_fail() {
        let mut store = RejectedEventStore::new();
        let t0 = 1797292800;
        let outcome = store
            .record("https://example.com/a", None, t0, display(t0))
            .unwrap();
        let id = outcome.event.id.clone();
        assert!(store.allow("rej-999").is_none());
        assert!(store.ignore("rej-999", false).is_none());
        let removed = store.allow(&id).unwrap();
        assert_eq!(removed.host, "example.com");
        assert_eq!(store.pending_count(), 0);
        assert!(!store.events.iter().any(|e| e.id == id));
    }

    #[test]
    fn save_load_round_trip_and_corrupt_file_starts_empty() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("rejected_domains.json");
        let mut store = RejectedEventStore::new();
        let t0 = now_unix();
        store
            .record("https://example.com/a", None, t0, display(t0))
            .unwrap();
        store.ignore("rej-1", true);
        store.save(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists());

        let loaded = RejectedEventStore::load(&path);
        assert_eq!(loaded.events.len(), 1);
        assert_eq!(loaded.events[0].host, "example.com");
        assert_eq!(loaded.events[0].state, RejectedEventState::Ignored);
        assert!(loaded.is_suppressed("example.com"));
        assert_eq!(loaded.next_id, 2);

        // Corrupt content: empty store, file untouched.
        fs::write(&path, "{not json").unwrap();
        let fresh = RejectedEventStore::load(&path);
        assert_eq!(fresh.events.len(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");

        // Missing file: empty store.
        assert_eq!(
            RejectedEventStore::load(&dir.join("missing.json")).events.len(),
            0
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_sits_next_to_config() {
        assert_eq!(
            default_rejected_domains_path(Path::new("/some/dir/config.json")),
            PathBuf::from("/some/dir/rejected_domains.json")
        );
        assert_eq!(
            default_rejected_domains_path(Path::new("config.json")),
            PathBuf::from("rejected_domains.json")
        );
    }

    #[test]
    fn sorted_events_puts_pending_first_newest_first() {
        let mut store = RejectedEventStore::new();
        let t0 = 1797292800;
        let a = store
            .record("https://a.example/1", None, t0, display(t0))
            .unwrap();
        store
            .record("https://b.example/1", None, t0 + 10, display(t0 + 10))
            .unwrap();
        store.ignore(&a.event.id, false);
        let sorted = sorted_events(&store);
        assert_eq!(sorted.len(), 2);
        assert_eq!(sorted[0].host, "b.example");
        assert_eq!(sorted[1].host, "a.example");
        assert_eq!(sorted[1].state, RejectedEventState::Ignored);
    }
}
