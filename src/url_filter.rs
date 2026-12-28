use std::collections::HashMap;
use std::time::{Duration, Instant};

use regex::Regex;
use url::Url;

/// Outcome of VRChat attempting to play a video URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackOutcome {
    Succeeded,
    Failed,
}

/// Inspects a VRChat log line to determine if video playback succeeded or failed.
pub fn detect_playback_outcome(line: &str) -> Option<PlaybackOutcome> {
    // Ignore benign AVPro startup warnings that do not represent a playback failure.
    if line.contains("[AVProVideo] No MediaReference specified")
        || line.contains("[AVProVideo] No file path specified")
    {
        return None;
    }

    // Resolver diagnostics alone do not establish a player failure.
    if line.contains("[Video Playback] ERROR:")
        || line.contains("[AVProVideo] Error: Loading failed")
        || line.contains("Video Error: PlayerError")
        || line.contains("_TvVideoPlayerError")
        || line.contains("There was a `PlayerError` error in the video.")
        || line.contains("Emit event of video error")
        || is_yama_numeric_playback_error(line)
    {
        return Some(PlaybackOutcome::Failed);
    }

    // Resolution, backend selection and readiness precede actual playback.
    if (line.contains("TVManager")
        && (line.contains("Media starting playing.") || line.contains("Now Playing:")))
        || (line.contains("iwaSync3")
            && (line.contains("The video has started playing.")
                || line.contains("Emit event of video start.")))
    {
        return Some(PlaybackOutcome::Succeeded);
    }
    None
}

// YamaPlayer logs a numeric playback error as a distinct message. Keep the
// initial support to the fixture-confirmed numeric form, not arbitrary mentions
// of "Video error" or resolver diagnostics.
fn is_yama_numeric_playback_error(line: &str) -> bool {
    if !line.contains("[YamaStream] [") {
        return false;
    }
    let message = if let Some((_, body)) = line.split_once(" - ") {
        if crate::history_store::parse_vrchat_timestamp(line).is_none() {
            return false;
        }
        body.trim_start()
    } else {
        line.trim_start()
    };
    let Some(rest) = message.strip_prefix("[YamaStream] [") else {
        return false;
    };
    let Some((key, code)) = rest.split_once("] Video error: ") else {
        return false;
    };
    let code = code.trim_end();
    let code = code.strip_suffix('.').unwrap_or(code);
    !key.is_empty()
        && !key.chars().any(|c| c.is_whitespace() || c.is_control())
        && !code.is_empty()
        && code.bytes().all(|b| b.is_ascii_digit())
}

fn resolved_destination(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("[Video Playback] URL '")?;
    let (original, result) = rest.split_once("' resolved to '")?;
    let (destination, _) = result.split_once('\'')?;
    (!original.is_empty() && destination != original && !destination.is_empty())
        .then_some(destination)
}

/// AVPro may open the stream reported on the previous resolution line.
/// A different input, source, or generation is always evaluated normally.
#[derive(Default)]
pub struct Resolution {
    next: Option<(String, u64, usize, String)>,
}

impl Resolution {
    pub fn input(
        &mut self,
        extractor: &UrlExtractor,
        source: &str,
        generation: u64,
        number: usize,
        line: &str,
    ) -> Option<String> {
        let previous = self.next.take();
        if let Some(destination) = resolved_destination(line) {
            self.next = Some((source.to_owned(), generation, number + 1, destination.to_owned()));
        }
        let input = extractor.extract(line)?;
        if let Some((file, gen, expected, result)) = previous {
            if file == source && gen == generation && expected == number
                && line.contains("[AVProVideo] Opening ") && result == input
            {
                return None;
            }
        }
        Some(input)
    }
}

/// Match the observed playlist endpoint only, not the host in general.
pub fn playlist_request(line: &str) -> bool {
    let Some((_, query)) = line.trim_end().split_once(
        "[Video Playback] Attempting to resolve URL 'https://hitsub.net/vrc/playlist/youtube_redirect.php?index=",
    ) else {
        return false;
    };
    let Some((index, id)) = query.strip_suffix('\'').and_then(|q| q.split_once("&id=")) else {
        return false;
    };
    !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())
        && id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The playlist token is not a YouTube ID. Use only a matching three-line
/// sequence. The caller still validates the result against allowed_domains.
pub fn playlist_track(request: &str, process: &str, track: &str) -> Option<String> {
    let stamp = request.get(..19)?;
    if !process.starts_with(stamp) || !track.starts_with(stamp)
        || !process.contains("NativeProcess.Start:") || !process.contains("yt-dlp")
    {
        return None;
    }
    let (_, body) = track.split_once(" -  ")?;
    let raw = body.strip_prefix("[<color=#EF6291>YamaStream</color>] Play track: ")?;
    let url = raw.trim_end().strip_suffix('.').unwrap_or(raw.trim_end());
    let id = url.strip_prefix("https://www.youtube.com/watch?v=")?;
    (id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .then(|| url.to_owned())
}

/// Extracts and validates video URLs from VRChat log lines.
pub struct UrlExtractor {
    pattern: Regex,
}

impl UrlExtractor {
    /// Compiles the VRChat log URL extraction regex.
    pub fn new() -> Self {
        let pattern = Regex::new(
            r#"(?:\[AVProVideo\]\s+Opening\s+|\[Video Playback\]\s+(?:Attempting to resolve|Resolving)\s+URL\s+['"]?)(https?://[^\s'"]+)"#,
        )
        .expect("VRChat URL regex must be valid");
        Self { pattern }
    }

    /// Extracts the first matching video URL from a single log line, trimming trailing punctuation.
    pub fn extract(&self, line: &str) -> Option<String> {
        let caps = self.pattern.captures(line)?;
        let raw = caps.get(1)?.as_str();
        let cleaned = trim_trailing_punctuation(raw);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned.to_string())
        }
    }
}

impl Default for UrlExtractor {
    fn default() -> Self {
        Self::new()
    }
}

fn trim_trailing_punctuation(mut s: &str) -> &str {
    loop {
        let before = s;
        s = s.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '\'' | '"' | '>' | ',' | ';' | '.' | ']')
        });
        if s.ends_with(')') {
            let opens = s.bytes().filter(|&b| b == b'(').count();
            let closes = s.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                s = &s[..s.len() - 1];
            }
        }
        if s == before {
            break;
        }
    }
    s
}

/// Reason a candidate URL was rejected by security validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    InvalidUrl(String),
    DisallowedScheme(String),
    MissingHost,
    DomainNotAllowed(String),
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(err) => write!(f, "invalid URL: {err}"),
            Self::DisallowedScheme(scheme) => write!(f, "disallowed scheme '{scheme}'"),
            Self::MissingHost => write!(f, "URL has no host"),
            Self::DomainNotAllowed(host) => write!(f, "domain '{host}' is not in allowed_domains"),
        }
    }
}

/// Validates protocol (`http`/`https` only) and checks against `allowed_domains`.
///
/// When `allowed_domains` is empty, all HTTP/HTTPS domains are permitted.
pub fn validate_url(raw_url: &str, allowed_domains: &[String]) -> Result<String, RejectReason> {
    let parsed = Url::parse(raw_url).map_err(|e| RejectReason::InvalidUrl(e.to_string()))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RejectReason::InvalidUrl("credentials are not allowed".into()));
    }
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(RejectReason::DisallowedScheme(scheme.to_string()));
    }

    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .ok_or(RejectReason::MissingHost)?;

    if !allowed_domains.is_empty() {
        let allowed = allowed_domains.iter().any(|entry| {
            let domain = entry
                .trim()
                .trim_start_matches('.')
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if domain.is_empty() {
                return false;
            }
            host == domain || host.ends_with(&format!(".{domain}"))
        });

        if !allowed {
            return Err(RejectReason::DomainNotAllowed(host));
        }
    }

    Ok(parsed.to_string())
}

/// Memory-backed URL debouncer preventing duplicate browser triggers within `cooldown`.
pub struct UrlDebouncer {
    cooldown: Duration,
    recent: HashMap<String, Instant>,
}

impl UrlDebouncer {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            recent: HashMap::new(),
        }
    }

    /// Updates the cooldown window (hot reload, DESIGN.md §7.2).
    pub fn set_cooldown(&mut self, cooldown: Duration) {
        self.cooldown = cooldown;
    }

    /// Returns `true` if `url` should be opened now (and records `now`), or `false` if debounced.
    pub fn check_and_record(&mut self, url: &str, now: Instant) -> bool {
        if self.cooldown.is_zero() {
            return true;
        }

        if let Some(&last_seen) = self.recent.get(url) {
            if now.saturating_duration_since(last_seen) < self.cooldown {
                return false;
            }
        }

        if self.recent.len() >= 256 {
            let cooldown = self.cooldown;
            self.recent
                .retain(|_, ts| now.saturating_duration_since(*ts) < cooldown);
        }

        self.recent.insert(url.to_string(), now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_matching_delivery_open_is_consumed() {
        let extractor = UrlExtractor::new();
        let resolved = "[Video Playback] URL 'https://a.test' resolved to 'https://b.test/v'";
        for (source, generation, number, input) in [
            ("a", 1, 2, "[AVProVideo] Opening https://c.test/v"),
            ("b", 1, 2, "[AVProVideo] Opening https://b.test/v"),
            ("a", 2, 2, "[AVProVideo] Opening https://b.test/v"),
            ("a", 1, 3, "[AVProVideo] Opening https://b.test/v"),
            ("a", 1, 2, "[Video Playback] Resolving URL 'https://b.test/v'"),
        ] {
            let mut state = Resolution::default();
            assert!(state.input(&extractor, "a", 1, 1, resolved).is_none());
            assert!(state.input(&extractor, source, generation, number, input).is_some());
        }
    }

    #[test]
    fn playlist_requires_adjacent_matching_track_context() {
        let request = "2026.12.19 12:00:04 Debug -  [Video Playback] Attempting to resolve URL 'https://hitsub.net/vrc/playlist/youtube_redirect.php?index=0&id=invalid'";
        let process = "2026.12.19 12:00:04 Debug -  NativeProcess.Start: yt-dlp.exe";
        let track = "2026.12.19 12:00:04 Debug -  [<color=#EF6291>YamaStream</color>] Play track: https://www.youtube.com/watch?v=aaaaaaaaaaa.";
        assert!(!playlist_request(request));
        let valid = request.replace("invalid", &"a".repeat(64));
        assert!(playlist_request(&valid));
        assert!(!playlist_request(&valid.replace("hitsub.net", "other.test")));
        assert!(playlist_track(&valid, process, &track.replace("12:00:04", "12:00:05")).is_none());
        assert!(playlist_track(&valid, process, &track.replace("youtube.com", "other.test")).is_none());
        assert!(playlist_track(&valid, "other", track).is_none());
        let url = playlist_track(&valid, process, track).unwrap();
        assert!(validate_url(&url, &["hitsub.net".into()]).is_err());
    }

    #[test]
    fn extracts_urls_from_supported_vrchat_log_patterns() {
        let extractor = UrlExtractor::new();

        assert_eq!(
            extractor.extract("2026.12.14 20:30:00 Log        -  [AVProVideo] Opening https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string())
        );

        assert_eq!(
            extractor.extract("[Video Playback] Attempting to resolve URL 'https://youtu.be/dQw4w9WgXcQ?t=42'"),
            Some("https://youtu.be/dQw4w9WgXcQ?t=42".to_string())
        );

        assert_eq!(
            extractor.extract("[Video Playback] Resolving URL 'https://www.nicovideo.jp/watch/sm9'"),
            Some("https://www.nicovideo.jp/watch/sm9".to_string())
        );

        assert_eq!(
            extractor.extract("[AVProVideo] Opening https://tver.jp/episodes/ep12345,"),
            Some("https://tver.jp/episodes/ep12345".to_string())
        );

        assert_eq!(
            extractor.extract("2026.12.14 20:30:00 Log - Unrelated line with https://youtube.com"),
            None
        );
    }

    #[test]
    fn validates_scheme_and_domain_whitelist_securely() {
        let whitelist = vec!["youtube.com".to_string(), "youtu.be".to_string()];

        assert!(validate_url("https://youtube.com/watch?v=1", &whitelist).is_ok());
        assert!(validate_url("https://www.youtube.com/watch?v=1", &whitelist).is_ok());
        assert!(validate_url("https://m.youtube.com/watch?v=1", &whitelist).is_ok());
        assert!(validate_url("http://youtu.be/abc", &whitelist).is_ok());

        // Lookalike / suffix spoofing must be rejected
        assert!(matches!(
            validate_url("https://notyoutube.com/watch?v=1", &whitelist),
            Err(RejectReason::DomainNotAllowed(_))
        ));
        assert!(matches!(
            validate_url("https://youtube.com.evil.example/watch?v=1", &whitelist),
            Err(RejectReason::DomainNotAllowed(_))
        ));

        // Disallowed schemes must be rejected even with empty whitelist
        assert!(matches!(
            validate_url("file:///C:/Windows/System32/cmd.exe", &[]),
            Err(RejectReason::DisallowedScheme(_))
        ));
        assert!(matches!(
            validate_url("javascript:alert(1)", &[]),
            Err(RejectReason::DisallowedScheme(_))
        ));

        // Empty whitelist allows any valid HTTP/HTTPS domain
        assert!(validate_url("https://example.org/video.mp4", &[]).is_ok());
    }

    #[test]
    fn debouncer_suppresses_duplicates_within_cooldown() {
        let mut debouncer = UrlDebouncer::new(Duration::from_secs(15));
        let t0 = Instant::now();

        assert!(debouncer.check_and_record("https://youtu.be/abc", t0));
        assert!(!debouncer.check_and_record("https://youtu.be/abc", t0 + Duration::from_secs(5)));
        assert!(debouncer.check_and_record("https://youtu.be/xyz", t0 + Duration::from_secs(5)));
        assert!(debouncer.check_and_record("https://youtu.be/abc", t0 + Duration::from_secs(15)));
    }

    #[test]
    fn debouncer_cooldown_can_be_updated() {
        let mut debouncer = UrlDebouncer::new(Duration::from_secs(15));
        let t0 = Instant::now();
        assert!(debouncer.check_and_record("https://youtu.be/abc", t0));
        assert!(!debouncer.check_and_record("https://youtu.be/abc", t0 + Duration::from_secs(5)));

        // Zero cooldown disables dedup entirely.
        debouncer.set_cooldown(Duration::from_secs(0));
        assert!(debouncer.check_and_record("https://youtu.be/abc", t0 + Duration::from_secs(6)));

        // A longer cooldown applies from the last recorded sighting (t0).
        debouncer.set_cooldown(Duration::from_secs(60));
        assert!(!debouncer.check_and_record("https://youtu.be/abc", t0 + Duration::from_secs(7)));
        assert!(debouncer.check_and_record("https://youtu.be/abc", t0 + Duration::from_secs(61)));
    }

    #[test]
    fn detects_playback_success_and_failure_from_vrchat_logs() {
        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:14:05 Debug - [AVProVideo] Using playback path: MF-MediaEngine-Hardware (1920x1080@0.00)"
            ),
            None
        );
        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:14:05 Debug - [TVManager (UdonVR - ProTV Frontend)] Media starting playing."
            ),
            Some(PlaybackOutcome::Succeeded)
        );
        assert_eq!(
            detect_playback_outcome(
                "2026.12.13 20:37:05 Debug - [iwaSync3] The video has started playing."
            ),
            Some(PlaybackOutcome::Succeeded)
        );
        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:13:53 Debug - [Video Playback] URL 'https://www.youtube.com/live/abc' resolved to 'https://manifest.googlevideo.com/api/manifest/index.m3u8'"
            ),
            None
        );
        for line in ["[TVManager] _TvMediaReady", "[iwaSync3] The video is ready.",
                     "[iwaSync3] Emit event of video ready.", "[TVManager] _TvPlay"] {
            assert_eq!(detect_playback_outcome(line), None);
        }
        // Same URL means yt-dlp fell back without resolving stream -> not treated as success
        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:02:09 Debug - [Video Playback] URL 'https://youtu.be/abc' resolved to 'https://youtu.be/abc'"
            ),
            None
        );

        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:02:09 Debug - NativeProcess.HasExited: process exited with code 1, took 4714 ms. Command line: C:/.../yt-dlp.exe (...)"
            ),
            None
        );
        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:02:10 Error - [AVProVideo] Error: Loading failed. File not found"
            ),
            Some(PlaybackOutcome::Failed)
        );
        assert_eq!(
            detect_playback_outcome(
                "2026.12.14 23:02:10 Error - [TVManager] Video Error: PlayerError"
            ),
            Some(PlaybackOutcome::Failed)
        );
        assert_eq!(
            detect_playback_outcome("2026.12.14 06:59:16 Error - [AVProVideo] No MediaReference specified"),
            None
        );
    }

    #[test]
    fn yama_numeric_error_requires_exact_player_message() {
        for line in [
            "[YamaStream] [1] Video error: 500.",
            "2026.12.15 00:00:04 Debug  -  [YamaStream] [Player] Video error: 501",
        ] {
            assert_eq!(detect_playback_outcome(line), Some(PlaybackOutcome::Failed), "{line}");
        }
        for line in [
            "[Other] [1] Video error: 500.",
            "2026.12.15 00:00:04 Debug - [Other] saw [YamaStream] [1] Video error: 500.",
            "[Other] - [YamaStream] [1] Video error: 500.",
            "[YamaStream] [] Video error: 500.",
            "[YamaStream] [bad key] Video error: 500.",
            "[YamaStream] [1] Video error: ",
            "[YamaStream] [1] Video error: not numeric.",
            "[YamaStream] Resolve youtube url: https://youtu.be/TESTVID0001",
        ] {
            assert_eq!(detect_playback_outcome(line), None, "{line}");
        }
    }

    #[test]
    fn reject_credentials_before_domain_matching() {
        let allowed = vec!["media.invalid".to_string()];
        for domains in [&allowed[..], &[]] {
            for input in ["https://demo@media.invalid/v", "https://demo:test@media.invalid/v",
                          "https://:test@media.invalid/v"] {
                assert!(matches!(validate_url(input, domains), Err(RejectReason::InvalidUrl(_))));
            }
            assert!(validate_url("https://media.invalid/v?q=a@b", domains).is_ok());
        }
    }
}
