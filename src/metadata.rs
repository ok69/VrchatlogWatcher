use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::debug;
use url::Url;

const FETCH_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_HTML_BYTES: usize = 512 * 1024;

/// Enriched metadata for a detected video URL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct VideoMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub site_name: Option<String>,
    pub thumbnail_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YouTubeOEmbed {
    title: Option<String>,
    author_name: Option<String>,
    thumbnail_url: Option<String>,
}

/// Builds a shared HTTP client for fetching video metadata in detailed log mode.
pub fn build_metadata_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Returns immediate, zero-network metadata hints (e.g. YouTube thumbnail & site name).
pub fn quick_metadata_hint(raw_url: &str) -> VideoMetadata {
    let Ok(parsed) = Url::parse(raw_url) else {
        return VideoMetadata::default();
    };

    if let Some(yt_id) = extract_youtube_video_id(&parsed) {
        return VideoMetadata {
            title: None,
            author: None,
            site_name: Some("YouTube".to_string()),
            thumbnail_url: Some(format!("https://i.ytimg.com/vi/{yt_id}/hqdefault.jpg")),
        };
    }

    VideoMetadata {
        title: None,
        author: None,
        site_name: infer_site_name(&parsed),
        thumbnail_url: None,
    }
}

/// Fetches video title, author, site name, and thumbnail URL when possible.
pub async fn fetch_video_metadata(client: &reqwest::Client, raw_url: &str) -> VideoMetadata {
    let mut meta = quick_metadata_hint(raw_url);
    let Ok(parsed) = Url::parse(raw_url) else {
        return meta;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return meta;
    }

    if let Some(yt_id) = extract_youtube_video_id(&parsed) {
        if let Some(yt) = fetch_youtube_oembed(client, &yt_id).await {
            if yt.title.is_some() {
                meta.title = yt.title;
            }
            if yt.author.is_some() {
                meta.author = yt.author;
            }
            if yt.thumbnail_url.is_some() {
                meta.thumbnail_url = yt.thumbnail_url;
            }
            meta.site_name = Some("YouTube".to_string());
            return meta;
        }
    }

    if let Some(nico_id) = extract_nicovideo_id(&parsed) {
        if let Some(nico) = fetch_nicovideo_thumbinfo(client, &nico_id).await {
            return nico;
        }
    }

    if let Some(og) = fetch_opengraph_metadata(client, &parsed).await {
        if og.title.is_some() {
            meta.title = og.title;
        }
        if og.author.is_some() {
            meta.author = og.author;
        }
        if og.site_name.is_some() {
            meta.site_name = og.site_name;
        }
        if og.thumbnail_url.is_some() {
            meta.thumbnail_url = og.thumbnail_url;
        }
    }

    meta
}

pub fn extract_youtube_video_id(parsed: &Url) -> Option<String> {
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let candidate = if host == "youtu.be" || host == "www.youtu.be" {
        parsed.path_segments()?.next()?.to_string()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        let segments: Vec<&str> = parsed.path_segments()?.collect();
        match segments.as_slice() {
            ["watch", ..] | [""] => parsed
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())?,
            ["live" | "shorts" | "embed" | "v", id, ..] => (*id).to_string(),
            _ => parsed
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())?,
        }
    } else {
        return None;
    };

    if is_valid_id(&candidate, 6, 32) {
        Some(candidate)
    } else {
        None
    }
}

pub fn extract_nicovideo_id(parsed: &Url) -> Option<String> {
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let candidate = if host == "nico.ms" {
        parsed.path_segments()?.next()?.to_string()
    } else if host == "nicovideo.jp" || host.ends_with(".nicovideo.jp") {
        let segments: Vec<&str> = parsed.path_segments()?.collect();
        match segments.as_slice() {
            ["watch", id, ..] => (*id).to_string(),
            _ => return None,
        }
    } else {
        return None;
    };

    let valid_prefix = ["sm", "so", "nm", "lv"]
        .iter()
        .any(|p| candidate.starts_with(p));
    if valid_prefix && is_valid_id(&candidate, 3, 24) {
        Some(candidate)
    } else {
        None
    }
}

fn is_valid_id(id: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn infer_site_name(parsed: &Url) -> Option<String> {
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let name = if host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtu.be" {
        "YouTube"
    } else if host == "nicovideo.jp" || host.ends_with(".nicovideo.jp") || host == "nico.ms" {
        "ニコニコ動画"
    } else if host == "tver.jp" || host.ends_with(".tver.jp") {
        "TVer"
    } else if host == "amazon.co.jp" || host.ends_with(".amazon.co.jp") {
        "Prime Video"
    } else if host == "netflix.com" || host.ends_with(".netflix.com") {
        "Netflix"
    } else if host == "twitch.tv" || host.ends_with(".twitch.tv") {
        "Twitch"
    } else if host == "vimeo.com" || host.ends_with(".vimeo.com") {
        "Vimeo"
    } else {
        return Some(host);
    };
    Some(name.to_string())
}

async fn fetch_youtube_oembed(client: &reqwest::Client, video_id: &str) -> Option<VideoMetadata> {
    let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
    let resp = client
        .get("https://www.youtube.com/oembed")
        .query(&[("url", watch_url.as_str()), ("format", "json")])
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let data: YouTubeOEmbed = resp.json().await.ok()?;
    Some(VideoMetadata {
        title: data.title.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        author: data
            .author_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        site_name: Some("YouTube".to_string()),
        thumbnail_url: data
            .thumbnail_url
            .filter(|u| u.starts_with("https://") || u.starts_with("http://")),
    })
}

async fn fetch_nicovideo_thumbinfo(
    client: &reqwest::Client,
    video_id: &str,
) -> Option<VideoMetadata> {
    let endpoint = format!("https://ext.nicovideo.jp/api/getthumbinfo/{video_id}");
    let resp = client.get(&endpoint).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = read_limited_text(resp).await?;
    parse_nicovideo_thumbinfo_xml(&body)
}

pub fn parse_nicovideo_thumbinfo_xml(xml: &str) -> Option<VideoMetadata> {
    if !xml.contains("status=\"ok\"") && !xml.contains("status='ok'") {
        return None;
    }

    let title = extract_xml_tag(xml, "title").map(|s| decode_html_entities(&s));
    let thumbnail_url = extract_xml_tag(xml, "thumbnail_url")
        .map(|s| decode_html_entities(&s))
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
    let author = extract_xml_tag(xml, "user_nickname")
        .or_else(|| extract_xml_tag(xml, "ch_name"))
        .map(|s| decode_html_entities(&s));

    if title.is_none() && thumbnail_url.is_none() {
        return None;
    }

    Some(VideoMetadata {
        title,
        author,
        site_name: Some("ニコニコ動画".to_string()),
        thumbnail_url,
    })
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    let val = xml[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

async fn fetch_opengraph_metadata(client: &reqwest::Client, base_url: &Url) -> Option<VideoMetadata> {
    let resp = match client.get(base_url.as_str()).send().await {
        Ok(r) => r,
        Err(err) => {
            debug!("OpenGraph fetch failed for {}: {err}", base_url);
            return None;
        }
    };

    if !resp.status().is_success() {
        return None;
    }

    if let Some(ct) = resp.headers().get(reqwest::header::CONTENT_TYPE) {
        if let Ok(ct_str) = ct.to_str() {
            let lower = ct_str.to_ascii_lowercase();
            if !lower.contains("text/html") && !lower.contains("application/xhtml") {
                return None;
            }
        }
    }

    let final_url = resp.url().clone();
    let html = read_limited_text(resp).await?;
    Some(parse_html_metadata(&html, &final_url))
}

async fn read_limited_text(mut resp: reqwest::Response) -> Option<String> {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_HTML_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_HTML_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&buf).into_owned())
    }
}

pub fn parse_html_metadata(html: &str, base_url: &Url) -> VideoMetadata {
    let meta_tag_re = Regex::new(r"(?is)<meta\s+([^>]+?)/?>").expect("valid meta regex");
    let attr_re =
        Regex::new(r#"(?is)([a-zA-Z0-9:_-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid attr");
    let title_re = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("valid title regex");

    let mut og_title: Option<String> = None;
    let mut twitter_title: Option<String> = None;
    let mut og_image: Option<String> = None;
    let mut twitter_image: Option<String> = None;
    let mut og_site_name: Option<String> = None;

    for caps in meta_tag_re.captures_iter(html) {
        let attrs_str = &caps[1];
        let mut key: Option<String> = None;
        let mut content: Option<String> = None;

        for attr in attr_re.captures_iter(attrs_str) {
            let name = attr[1].to_ascii_lowercase();
            let val = attr
                .get(2)
                .or_else(|| attr.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            if name == "property" || name == "name" {
                key = Some(val.trim().to_ascii_lowercase());
            } else if name == "content" {
                content = Some(decode_html_entities(val.trim()));
            }
        }

        let (Some(k), Some(v)) = (key, content) else {
            continue;
        };
        if v.is_empty() {
            continue;
        }

        match k.as_str() {
            "og:title" if og_title.is_none() => og_title = Some(v),
            "twitter:title" if twitter_title.is_none() => twitter_title = Some(v),
            "og:image" | "og:image:secure_url" if og_image.is_none() => og_image = Some(v),
            "twitter:image" | "twitter:image:src" if twitter_image.is_none() => {
                twitter_image = Some(v)
            }
            "og:site_name" if og_site_name.is_none() => og_site_name = Some(v),
            _ => {}
        }
    }

    let html_title = title_re
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| decode_html_entities(m.as_str().trim()))
        .filter(|s| !s.is_empty());

    let resolved_image = og_image
        .or(twitter_image)
        .and_then(|raw| base_url.join(&raw).ok())
        .filter(|u| u.scheme() == "https" || u.scheme() == "http")
        .map(|u| u.to_string());

    VideoMetadata {
        title: og_title.or(twitter_title).or(html_title),
        author: None,
        site_name: og_site_name.or_else(|| infer_site_name(base_url)),
        thumbnail_url: resolved_image,
    }
}

fn decode_html_entities(input: &str) -> String {
    let mut out = input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");

    // Decode decimal/hex numeric entities like &#1234; or &#x1F600;
    let num_re = Regex::new(r"&#(x?[0-9a-fA-F]+);").expect("valid entity regex");
    out = num_re
        .replace_all(&out, |caps: &regex::Captures| {
            let code_str = &caps[1];
            let parsed = if let Some(hex) = code_str.strip_prefix('x') {
                u32::from_str_radix(hex, 16).ok()
            } else {
                code_str.parse::<u32>().ok()
            };
            parsed
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_youtube_ids_from_all_url_forms() {
        for (url, expected) in [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10", "dQw4w9WgXcQ"),
            ("https://youtu.be/g36bSA2LGpg?si=abc", "g36bSA2LGpg"),
            ("https://www.youtube.com/live/-xdrmJNqlWU?si=xyz", "-xdrmJNqlWU"),
            ("https://youtube.com/shorts/abcdefghijk", "abcdefghijk"),
            ("https://m.youtube.com/embed/abcdefghijk", "abcdefghijk"),
        ] {
            let parsed = Url::parse(url).unwrap();
            assert_eq!(extract_youtube_video_id(&parsed).as_deref(), Some(expected));
        }

        let hint = quick_metadata_hint("https://youtu.be/g36bSA2LGpg?si=abc");
        assert_eq!(hint.site_name.as_deref(), Some("YouTube"));
        assert_eq!(
            hint.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/g36bSA2LGpg/hqdefault.jpg")
        );
    }

    #[test]
    fn parses_nicovideo_id_and_thumbinfo_xml() {
        let u = Url::parse("https://www.nicovideo.jp/watch/sm9?ref=pc").unwrap();
        assert_eq!(extract_nicovideo_id(&u).as_deref(), Some("sm9"));

        let xml = r#"
        <nicovideo_thumb_response status="ok">
          <thumb>
            <title>テスト動画 &amp; タイトル</title>
            <thumbnail_url>https://nicovideo.cdn.nimg.jp/thumbnails/9/9.M</thumbnail_url>
            <user_nickname>投稿者A</user_nickname>
          </thumb>
        </nicovideo_thumb_response>"#;

        let meta = parse_nicovideo_thumbinfo_xml(xml).unwrap();
        assert_eq!(meta.title.as_deref(), Some("テスト動画 & タイトル"));
        assert_eq!(meta.author.as_deref(), Some("投稿者A"));
        assert_eq!(meta.site_name.as_deref(), Some("ニコニコ動画"));
        assert_eq!(
            meta.thumbnail_url.as_deref(),
            Some("https://nicovideo.cdn.nimg.jp/thumbnails/9/9.M")
        );
    }

    #[test]
    fn parses_opengraph_meta_tags_with_relative_image_and_entities() {
        let html = r#"
        <html><head>
          <title>Fallback Title</title>
          <meta content="番組タイトル &#39;特別版&#39;" property="og:title" />
          <meta property="og:image" content="/assets/thumb.jpg" />
          <meta property="og:site_name" content="TVer" />
        </head></html>"#;

        let base = Url::parse("https://tver.jp/episodes/ep123").unwrap();
        let meta = parse_html_metadata(html, &base);
        assert_eq!(meta.title.as_deref(), Some("番組タイトル '特別版'"));
        assert_eq!(meta.site_name.as_deref(), Some("TVer"));
        assert_eq!(
            meta.thumbnail_url.as_deref(),
            Some("https://tver.jp/assets/thumb.jpg")
        );
    }
}
