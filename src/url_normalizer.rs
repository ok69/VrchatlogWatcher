//! URL normalization (DESIGN.md §8).
//!
//! Normalization exists to stabilize same-content detection, history
//! display, and metadata fetching — never to silently change which URL the
//! browser opens. The original URL is always kept (`HistoryEntry::url`);
//! this module only derives the canonical representative, the stable
//! `content_key`, and the service name.
//!
//! Rules:
//! - YouTube: `watch`, `youtu.be`, `shorts`, `live`, `embed` all collapse
//!   to the video id. Start position (`t`) and playlist (`list`) are kept
//!   in the canonical URL because they carry playback intent; `list` also
//!   becomes part of the `content_key` so a playlist play is not merged
//!   into the bare video.
//! - Nicovideo: `watch/{id}` (and `nico.ms/{id}`).
//! - TVer / Netflix / Amazon: only known paths that yield a work/episode
//!   id are collapsed; anything else falls through to `generic`.
//! - Generic: scheme/host lowercased, default port removed, fragment
//!   removed, tracking query parameters removed, unknown query parameters
//!   kept.
//! - Shortened URLs: redirect resolution is NOT implemented in v0.2
//!   (coordinator decision — following redirects could leave the
//!   allow-list). Shorteners therefore stay `generic`.

use url::Url;

use crate::metadata::{extract_nicovideo_id, extract_youtube_video_id};

/// Result of normalizing one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedUrl {
    /// Service-specific representative URL (e.g. a YouTube `watch` URL).
    pub canonical_url: String,
    /// Stable key in `service:content_id` form, used for cooldown,
    /// dedup, and aggregation.
    pub content_key: String,
    /// `youtube` / `nicovideo` / `tver` / `netflix` / `amazon` / `generic`.
    pub service: String,
}

/// Query parameters treated as trackers and dropped by generic
/// normalization (and from canonical URLs where they carry no meaning).
/// Unknown parameters are always kept.
const TRACKING_PARAMS: &[&str] = &[
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "utm_id",
    "gclid",
    "gbraid",
    "wbraid",
    "fbclid",
    "msclkid",
    "mc_cid",
    "mc_eid",
    "_ga",
    "_gl",
    "si",
    "yclid",
    "twclid",
    "igshid",
    "dclid",
    "vero_id",
    "vero_conv",
    "spm",
];

fn is_tracking_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    TRACKING_PARAMS.contains(&lower.as_str()) || lower.starts_with("utm_")
}

/// Normalizes `raw_url` into its canonical form, content key, and service.
/// Never fails: an unparseable input falls back to `generic` with the raw
/// string as both canonical URL and content id.
pub fn normalize_url(raw_url: &str) -> NormalizedUrl {
    let Ok(parsed) = Url::parse(raw_url) else {
        return NormalizedUrl {
            canonical_url: raw_url.to_string(),
            content_key: format!("generic:{raw_url}"),
            service: "generic".to_string(),
        };
    };

    if let Some(norm) = normalize_youtube(&parsed) {
        return norm;
    }
    if let Some(norm) = normalize_nicovideo(&parsed) {
        return norm;
    }
    if let Some(norm) = normalize_tver(&parsed) {
        return norm;
    }
    if let Some(norm) = normalize_netflix(&parsed) {
        return norm;
    }
    if let Some(norm) = normalize_amazon(&parsed) {
        return norm;
    }
    normalize_generic(&parsed)
}

fn host_of(parsed: &Url) -> String {
    parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

fn normalize_youtube(parsed: &Url) -> Option<NormalizedUrl> {
    let host = host_of(parsed);
    if !is_youtube_host(&host) {
        return None;
    }
    let video_id = extract_youtube_video_id(parsed)?;
    // Keep start position (`t`, or `start` normalized to `t`) and the
    // playlist (`list`): both carry playback intent (§8.1).
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let start = pairs
        .iter()
        .find(|(k, _)| k == "t")
        .or_else(|| pairs.iter().find(|(k, _)| k == "start"))
        .map(|(_, v)| v.clone());
    let list = pairs
        .iter()
        .find(|(k, _)| k == "list")
        .map(|(_, v)| v.clone());

    let mut canonical = format!("https://www.youtube.com/watch?v={video_id}");
    if let Some(t) = &start {
        canonical.push_str(&format!("&t={t}"));
    }
    if let Some(list) = &list {
        canonical.push_str(&format!("&list={list}"));
    }
    let content_key = match &list {
        Some(list) => format!("youtube:{video_id}:list:{list}"),
        None => format!("youtube:{video_id}"),
    };
    Some(NormalizedUrl {
        canonical_url: canonical,
        content_key,
        service: "youtube".to_string(),
    })
}

fn normalize_nicovideo(parsed: &Url) -> Option<NormalizedUrl> {
    let host = host_of(parsed);
    if host != "nicovideo.jp" && !host.ends_with(".nicovideo.jp") && host != "nico.ms" {
        return None;
    }
    let video_id = extract_nicovideo_id(parsed)?;
    // Keep a start position when present; other query parameters on a
    // nicovideo watch URL carry no playback meaning.
    let start = parsed
        .query_pairs()
        .find(|(k, _)| k == "t")
        .map(|(_, v)| v.into_owned());
    let mut canonical = format!("https://www.nicovideo.jp/watch/{video_id}");
    if let Some(t) = &start {
        canonical.push_str(&format!("?t={t}"));
    }
    Some(NormalizedUrl {
        canonical_url: canonical,
        content_key: format!("nicovideo:{video_id}"),
        service: "nicovideo".to_string(),
    })
}

fn path_segments(parsed: &Url) -> Vec<String> {
    parsed
        .path_segments()
        .map(|s| s.map(str::to_string).collect())
        .unwrap_or_default()
}

fn normalize_tver(parsed: &Url) -> Option<NormalizedUrl> {
    let host = host_of(parsed);
    if host != "tver.jp" && !host.ends_with(".tver.jp") {
        return None;
    }
    match path_segments(parsed).as_slice() {
        [first, id, ..] if (first == "episodes" || first == "series") && !id.is_empty() => {
            Some(NormalizedUrl {
                canonical_url: format!("https://tver.jp/{first}/{id}"),
                content_key: format!("tver:{first}:{id}"),
                service: "tver".to_string(),
            })
        }
        _ => None,
    }
}

fn normalize_netflix(parsed: &Url) -> Option<NormalizedUrl> {
    let host = host_of(parsed);
    if host != "netflix.com" && !host.ends_with(".netflix.com") {
        return None;
    }
    match path_segments(parsed).as_slice() {
        [first, id, ..] if (first == "watch" || first == "title") && is_valid_id(id, 1, 64) => {
            Some(NormalizedUrl {
                canonical_url: format!("https://www.netflix.com/{first}/{id}"),
                content_key: format!("netflix:{first}:{id}"),
                service: "netflix".to_string(),
            })
        }
        _ => None,
    }
}

fn normalize_amazon(parsed: &Url) -> Option<NormalizedUrl> {
    let host = host_of(parsed);
    let is_amazon = host == "amazon.com"
        || host.ends_with(".amazon.com")
        || host == "amazon.co.jp"
        || host.ends_with(".amazon.co.jp");
    if !is_amazon {
        return None;
    }
    let segments = path_segments(parsed);
    let seg_refs: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
    // Prime Video detail pages: /gp/video/detail/{asin} or /detail/{asin}.
    let asin = match seg_refs.as_slice() {
        ["gp", "video", "detail", asin, ..] => Some((*asin).to_string()),
        ["detail", asin, ..] => Some((*asin).to_string()),
        _ => None,
    }?;
    if !is_valid_id(&asin, 10, 10) {
        return None;
    }
    Some(NormalizedUrl {
        canonical_url: format!("https://{host}/gp/video/detail/{asin}"),
        content_key: format!("amazon:{asin}"),
        service: "amazon".to_string(),
    })
}

/// Generic normalization: lowercased scheme/host, default port removed,
/// fragment removed, tracking query parameters removed, unknown query
/// parameters kept in order.
fn normalize_generic(parsed: &Url) -> NormalizedUrl {
    let mut cleaned = parsed.clone();
    cleaned.set_fragment(None);
    // `url` already lowercases the scheme/host and drops default ports on
    // parse; strip tracking parameters and rebuild the query string.
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !is_tracking_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        cleaned.set_query(None);
    } else {
        let query = kept
            .iter()
            .map(|(k, v)| {
                // Re-encode minimally: keys/values came from a parsed URL,
                // so percent-encoding them again keeps the string stable.
                format!(
                    "{}={}",
                    urlencoding_lite(k),
                    urlencoding_lite(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        cleaned.set_query(Some(&query));
    }
    let canonical = cleaned.to_string();
    NormalizedUrl {
        content_key: format!("generic:{canonical}"),
        canonical_url: canonical,
        service: "generic".to_string(),
    }
}

/// Minimal percent-encoding for query keys/values: leaves the URL-safe set
/// alone, encodes everything else (including `&`, `=`, spaces).
fn urlencoding_lite(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn is_valid_id(id: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether two hosts belong to the same service family, so a canonical URL
/// that switches host within the family (e.g. `youtu.be` ->
/// `www.youtube.com`) is still covered by an allow-list entry for the
/// original host. The mapping is hardcoded here, so normalization can
/// never smuggle in an unrelated host (§8: re-validate after normalizing).
pub fn is_same_service_host(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('.').to_ascii_lowercase();
    let b = b.trim_end_matches('.').to_ascii_lowercase();
    if a == b {
        return true;
    }
    let youtube = |h: &str| {
        h == "youtube.com"
            || h.ends_with(".youtube.com")
            || h == "youtu.be"
            || h == "youtube-nocookie.com"
            || h.ends_with(".youtube-nocookie.com")
    };
    let nicovideo = |h: &str| h == "nicovideo.jp" || h.ends_with(".nicovideo.jp") || h == "nico.ms";
    (youtube(&a) && youtube(&b)) || (nicovideo(&a) && nicovideo(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_forms_collapse_to_one_content_key() {
        let forms = [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "https://m.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&si=TRACKING123",
        ];
        for url in forms {
            let norm = normalize_url(url);
            assert_eq!(norm.service, "youtube", "{url}");
            assert_eq!(norm.content_key, "youtube:dQw4w9WgXcQ", "{url}");
            assert_eq!(
                norm.canonical_url,
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "{url}"
            );
        }
    }

    #[test]
    fn youtube_start_position_and_playlist_are_kept() {
        let norm = normalize_url("https://youtu.be/dQw4w9WgXcQ?t=42");
        assert_eq!(
            norm.canonical_url,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42"
        );
        assert_eq!(norm.content_key, "youtube:dQw4w9WgXcQ");

        // `start` is normalized to `t`.
        let norm = normalize_url("https://www.youtube.com/embed/dQw4w9WgXcQ?start=90");
        assert_eq!(
            norm.canonical_url,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=90"
        );

        // A playlist play keeps its list: same video, different key.
        let norm = normalize_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL1234567890abcdef",
        );
        assert_eq!(
            norm.canonical_url,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL1234567890abcdef"
        );
        assert_eq!(
            norm.content_key,
            "youtube:dQw4w9WgXcQ:list:PL1234567890abcdef"
        );

        // Same video with and without a playlist are different content.
        let bare = normalize_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_ne!(bare.content_key, norm.content_key);
    }

    #[test]
    fn nicovideo_collapses_to_watch_id() {
        for (url, canonical) in [
            (
                "https://www.nicovideo.jp/watch/sm9",
                "https://www.nicovideo.jp/watch/sm9",
            ),
            (
                "https://www.nicovideo.jp/watch/sm9?ref=pc&from=123",
                "https://www.nicovideo.jp/watch/sm9",
            ),
            ("https://nico.ms/sm9", "https://www.nicovideo.jp/watch/sm9"),
        ] {
            let norm = normalize_url(url);
            assert_eq!(norm.service, "nicovideo", "{url}");
            assert_eq!(norm.content_key, "nicovideo:sm9", "{url}");
            assert_eq!(norm.canonical_url, canonical, "{url}");
        }
    }

    #[test]
    fn known_service_paths_collapse_unknown_paths_stay_generic() {
        let norm = normalize_url("https://tver.jp/episodes/ep12345?foo=bar");
        assert_eq!(norm.service, "tver");
        assert_eq!(norm.content_key, "tver:episodes:ep12345");
        assert_eq!(norm.canonical_url, "https://tver.jp/episodes/ep12345");

        // Unknown TVer path: generic, query kept.
        let norm = normalize_url("https://tver.jp/special/page?utm_source=x&keep=1");
        assert_eq!(norm.service, "generic");
        assert_eq!(norm.canonical_url, "https://tver.jp/special/page?keep=1");

        let norm = normalize_url("https://www.netflix.com/watch/81234567");
        assert_eq!(norm.service, "netflix");
        assert_eq!(norm.content_key, "netflix:watch:81234567");

        let norm = normalize_url("https://www.amazon.co.jp/gp/video/detail/B0ABCDEF12");
        assert_eq!(norm.service, "amazon");
        assert_eq!(norm.content_key, "amazon:B0ABCDEF12");
        assert_eq!(
            norm.canonical_url,
            "https://www.amazon.co.jp/gp/video/detail/B0ABCDEF12"
        );

        // Amazon product page (not Prime Video): generic.
        let norm = normalize_url("https://www.amazon.co.jp/dp/B0ABCDEF12");
        assert_eq!(norm.service, "generic");
    }

    #[test]
    fn generic_normalization_strips_tracking_and_fragment_keeps_unknown_queries() {
        let norm = normalize_url(
            "HTTPS://Example.COM:443/Video/Clip.mp4?utm_source=twitter&utm_medium=social&gclid=abc&fbclid=def&custom=keep&x=1#t=30",
        );
        assert_eq!(norm.service, "generic");
        assert_eq!(
            norm.canonical_url,
            "https://example.com/Video/Clip.mp4?custom=keep&x=1"
        );
        assert_eq!(
            norm.content_key,
            "generic:https://example.com/Video/Clip.mp4?custom=keep&x=1"
        );

        // Default http port is removed; a non-default port stays.
        let norm = normalize_url("http://example.com:80/a?b=1");
        assert_eq!(norm.canonical_url, "http://example.com/a?b=1");
        let norm = normalize_url("http://example.com:8080/a?b=1");
        assert_eq!(norm.canonical_url, "http://example.com:8080/a?b=1");

        // Same content with different tracking noise collapses; different
        // unknown queries do not.
        let a = normalize_url("https://example.com/v?utm_source=a&k=1");
        let b = normalize_url("https://example.com/v?gclid=z&k=1");
        assert_eq!(a.content_key, b.content_key);
        let c = normalize_url("https://example.com/v?k=2");
        assert_ne!(a.content_key, c.content_key);
    }

    #[test]
    fn short_urls_are_not_resolved() {
        // No redirect following in v0.2 (coordinator decision): a shortener
        // stays generic with its own URL as the key.
        let norm = normalize_url("https://bit.ly/3abcXYZ?utm_source=x");
        assert_eq!(norm.service, "generic");
        assert_eq!(norm.canonical_url, "https://bit.ly/3abcXYZ");
        assert_eq!(norm.content_key, "generic:https://bit.ly/3abcXYZ");
    }

    #[test]
    fn same_service_host_aliases_are_recognized() {
        assert!(is_same_service_host("youtu.be", "www.youtube.com"));
        assert!(is_same_service_host("m.youtube.com", "youtube.com"));
        assert!(is_same_service_host("nico.ms", "www.nicovideo.jp"));
        assert!(!is_same_service_host("youtu.be", "nicovideo.jp"));
        assert!(!is_same_service_host("youtube.com", "notyoutube.com"));
        assert!(!is_same_service_host("example.com", "example.org"));
    }

    #[test]
    fn unparseable_input_falls_back_to_generic() {
        let norm = normalize_url("not a url at all");
        assert_eq!(norm.service, "generic");
        assert_eq!(norm.canonical_url, "not a url at all");
    }
}
