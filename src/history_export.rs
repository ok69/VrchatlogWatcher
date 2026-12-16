//! History export (DESIGN.md §10): JSON and CSV output of the filtered
//! history. The exported set always follows the screen's filter (§10), so
//! callers pass the already-filtered entries in.
//!
//! - JSON is the master copy: schema version, export time, count, entries.
//! - CSV is UTF-8 with a BOM, RFC 4180 quoting.
//! - Neither format includes the local log path or log line numbers.
//! - Masking is opt-in ([`ExportOptions::mask`], default off). When on, URLs,
//!   world names, and titles are replaced by stable tokens (`url-1`,
//!   `world-2`, ...): the same value always gets the same token, so the
//!   document stays readable without revealing the original strings. The
//!   default export is byte-for-byte what it was before masking existed.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::history_stats::days_from_civil;
use crate::models::HistoryEntry;

/// Export schema version written into the JSON document.
pub const EXPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Csv,
}

impl ExportFormat {
    pub fn from_param(value: Option<&str>) -> Option<Self> {
        match value.unwrap_or("json").to_ascii_lowercase().as_str() {
            "json" => Some(ExportFormat::Json),
            "csv" => Some(ExportFormat::Csv),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Json => "json",
            ExportFormat::Csv => "csv",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            ExportFormat::Json => "application/json; charset=utf-8",
            ExportFormat::Csv => "text/csv; charset=utf-8",
        }
    }
}

/// Options for one export. `Default` is the unmasked export.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// Replace URLs, world names, and titles with stable tokens.
    pub mask: bool,
}

impl ExportOptions {
    #[cfg(test)]
    pub fn masked() -> Self {
        Self { mask: true }
    }
}

/// A ready-to-serve export document.
#[derive(Debug, Clone)]
pub struct ExportDocument {
    pub filename: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct ExportJsonEntry {
    detected_at: String,
    world_name: Option<String>,
    title: Option<String>,
    service: String,
    canonical_url: String,
    original_url: String,
    playback_status: String,
    favorite: bool,
    content_key: String,
}

#[derive(Debug, Serialize)]
struct ExportJson {
    schema_version: u32,
    exported_at: String,
    count: usize,
    /// Present only on masked exports, so the default document is unchanged.
    #[serde(skip_serializing_if = "is_false")]
    masked: bool,
    entries: Vec<ExportJsonEntry>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One export row after optional masking; both formats render from this so
/// JSON and CSV always agree.
struct ExportRow {
    detected_at: String,
    world_name: Option<String>,
    title: Option<String>,
    service: String,
    canonical_url: String,
    original_url: String,
    playback_status: String,
    favorite: bool,
    content_key: String,
}

/// Assigns replacement tokens to a masked export. Values are keyed by their
/// identity (URLs by content key, so every spelling of one video shares a
/// token), and the first occurrence decides the number.
#[derive(Default)]
struct Masker {
    urls: HashMap<String, String>,
    worlds: HashMap<String, String>,
    titles: HashMap<String, String>,
}

impl Masker {
    fn token(map: &mut HashMap<String, String>, prefix: &str, key: &str) -> String {
        let next = map.len() + 1;
        map.entry(key.to_string())
            .or_insert_with(|| format!("{prefix}-{next}"))
            .clone()
    }

    fn url(&mut self, content_key: &str) -> String {
        Self::token(&mut self.urls, "url", content_key)
    }

    fn world(&mut self, name: &str) -> String {
        Self::token(&mut self.worlds, "world", name)
    }

    fn title(&mut self, title: &str) -> String {
        Self::token(&mut self.titles, "title", title)
    }
}

fn export_rows(entries: &[HistoryEntry], mask: bool) -> Vec<ExportRow> {
    let mut masker = Masker::default();
    entries
        .iter()
        .map(|e| {
            let mut row = ExportRow {
                detected_at: e.detected_at.clone(),
                world_name: e.world_name.clone(),
                title: e.metadata.title.clone(),
                service: e.service.clone(),
                canonical_url: e.metadata_url().to_string(),
                original_url: e.url.clone(),
                playback_status: e.playback_status.clone(),
                favorite: e.favorite,
                content_key: e.aggregate_key().to_string(),
            };
            if mask {
                // One token per video (content key), reused for the original
                // URL, the canonical URL, and the content key itself.
                let url_token = masker.url(&row.content_key);
                row.original_url = url_token.clone();
                row.canonical_url = url_token.clone();
                row.content_key = url_token;
                row.world_name = row.world_name.map(|w| masker.world(&w));
                row.title = row.title.map(|t| masker.title(&t));
            }
            row
        })
        .collect()
}

/// Builds the export document for `entries` (already filtered by the
/// caller). `exported_at` is an ISO-8601 UTC timestamp for the JSON
/// document; the filename carries the same instant as `YYYYMMDD-HHMMSS`.
pub fn build_export(
    entries: &[HistoryEntry],
    format: ExportFormat,
    exported_at: &str,
    options: ExportOptions,
) -> ExportDocument {
    let filename = format!(
        "vrchatlogwatcher-history-{}.{}",
        filename_timestamp(exported_at),
        format.extension()
    );
    let rows = export_rows(entries, options.mask);
    let bytes = match format {
        ExportFormat::Json => build_json(&rows, exported_at, options.mask),
        ExportFormat::Csv => build_csv(&rows),
    };
    ExportDocument {
        filename,
        content_type: format.content_type(),
        bytes,
    }
}

/// Current instant as an ISO-8601 UTC timestamp (`2026-12-15T01:23:45Z`).
pub fn now_export_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let secs_of_day = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// Days-since-epoch to (year, month, day), Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// `2026-12-15T01:23:45Z` -> `20261215-012345` for the filename.
fn filename_timestamp(exported_at: &str) -> String {
    let digits: String = exported_at
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    if digits.len() >= 14 {
        format!("{}-{}", &digits[0..8], &digits[8..14])
    } else {
        // Fallback: derive from today so the filename is never empty.
        let (y, m, d) = civil_from_days(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|dur| (dur.as_secs() / 86400) as i64)
                .unwrap_or(0),
        );
        format!("{y:04}{m:02}{d:02}-000000")
    }
}

fn json_entries(rows: &[ExportRow]) -> Vec<ExportJsonEntry> {
    rows.iter()
        .map(|row| ExportJsonEntry {
            detected_at: row.detected_at.clone(),
            world_name: row.world_name.clone(),
            title: row.title.clone(),
            service: row.service.clone(),
            canonical_url: row.canonical_url.clone(),
            original_url: row.original_url.clone(),
            playback_status: row.playback_status.clone(),
            favorite: row.favorite,
            content_key: row.content_key.clone(),
        })
        .collect()
}

fn build_json(rows: &[ExportRow], exported_at: &str, masked: bool) -> Vec<u8> {
    let doc = ExportJson {
        schema_version: EXPORT_SCHEMA_VERSION,
        exported_at: exported_at.to_string(),
        count: rows.len(),
        masked,
        entries: json_entries(rows),
    };
    let mut text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    text.into_bytes()
}

/// CSV header columns (DESIGN.md §10).
pub const CSV_HEADER: &str =
    "detected_at,world_name,title,service,canonical_url,original_url,playback_status,favorite";

fn build_csv(rows: &[ExportRow]) -> Vec<u8> {
    let mut out = String::new();
    // UTF-8 BOM so spreadsheet apps detect the encoding.
    out.push('\u{feff}');
    out.push_str(CSV_HEADER);
    out.push_str("\r\n");
    for row in rows {
        let values = [
            row.detected_at.clone(),
            row.world_name.clone().unwrap_or_default(),
            row.title.clone().unwrap_or_default(),
            row.service.clone(),
            row.canonical_url.clone(),
            row.original_url.clone(),
            row.playback_status.clone(),
            if row.favorite { "true".into() } else { "false".into() },
        ];
        let escaped: Vec<String> = values.iter().map(|f| csv_escape(f)).collect();
        out.push_str(&escaped.join(","));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// RFC 4180 field quoting: quote when the field contains a comma, quote,
/// CR, or LF; double any embedded quotes.
pub fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\r') || field.contains('\n')
    {
        let doubled = field.replace('"', "\"\"");
        format!("\"{doubled}\"")
    } else {
        field.to_string()
    }
}

/// Parses a `YYYY-MM-DD` query parameter into a date. Accepts both
/// `YYYY-MM-DD` and `YYYY/MM/DD`.
pub fn parse_query_date(value: &str) -> Option<(i32, u32, u32)> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || (bytes[4] != b'-' && bytes[4] != b'/') || bytes[7] != bytes[4] {
        return None;
    }
    let year: i32 = value[0..4].parse().ok()?;
    let month: u32 = value[5..7].parse().ok()?;
    let day: u32 = value[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Validate the day exists (e.g. reject 2026-02-30).
    let days = days_from_civil(year, month, day);
    let (y2, m2, d2) = civil_from_days(days);
    if y2 != year as i64 || m2 != month || d2 != day {
        return None;
    }
    Some((year, month, day))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::VideoMetadata;

    fn entry(id: u64, url: &str, title: &str, favorite: bool) -> HistoryEntry {
        let mut e = HistoryEntry::new(
            id,
            url.to_string(),
            "output_log_1.txt".to_string(),
            1,
            "2026/12/15 10:00:00".to_string(),
            "playing".to_string(),
            false,
            Some("World A".to_string()),
            VideoMetadata {
                title: Some(title.to_string()),
                ..VideoMetadata::default()
            },
        );
        e.favorite = favorite;
        e
    }

    #[test]
    fn json_export_has_schema_version_count_and_entries() {
        let entries = vec![
            entry(1, "https://youtu.be/aaa111", "First, Video", true),
            entry(2, "https://youtu.be/bbb222", "Second \"Video\"", false),
        ];
        let doc = build_export(
            &entries,
            ExportFormat::Json,
            "2026-12-15T01:23:45Z",
            ExportOptions::default(),
        );
        assert_eq!(doc.filename, "vrchatlogwatcher-history-20261215-012345.json");
        assert_eq!(doc.content_type, "application/json; charset=utf-8");
        let parsed: serde_json::Value =
            serde_json::from_slice(&doc.bytes).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["exported_at"], "2026-12-15T01:23:45Z");
        assert_eq!(parsed["count"], 2);
        let first = &parsed["entries"][0];
        assert_eq!(first["detected_at"], "2026/12/15 10:00:00");
        assert_eq!(first["world_name"], "World A");
        assert_eq!(first["title"], "First, Video");
        assert_eq!(first["service"], "youtube");
        assert_eq!(
            first["canonical_url"],
            "https://www.youtube.com/watch?v=aaa111"
        );
        assert_eq!(first["original_url"], "https://youtu.be/aaa111");
        assert_eq!(first["playback_status"], "playing");
        assert_eq!(first["favorite"], true);
        assert_eq!(first["content_key"], "youtube:aaa111");
        // No local log path or line number leaks into the export.
        let text = String::from_utf8(doc.bytes).unwrap();
        assert!(!text.contains("output_log_1.txt"));
        assert!(!text.contains("line_number"));
    }

    #[test]
    fn csv_export_has_bom_rfc4180_quoting_and_unicode() {
        let entries = vec![
            entry(1, "https://youtu.be/aaa111", "タイトル,「引用\"と改行\nあり」", true),
            entry(2, "https://youtu.be/bbb222", "plain", false),
        ];
        let doc = build_export(
            &entries,
            ExportFormat::Csv,
            "2026-12-15T01:23:45Z",
            ExportOptions::default(),
        );
        assert_eq!(doc.filename, "vrchatlogwatcher-history-20261215-012345.csv");
        assert_eq!(doc.content_type, "text/csv; charset=utf-8");
        let text = String::from_utf8(doc.bytes).unwrap();
        // UTF-8 BOM first.
        assert!(text.starts_with('\u{feff}'));
        let body = text.trim_start_matches('\u{feff}');
        assert!(body.starts_with(CSV_HEADER));
        // Comma, quote, and newline force quoting; inner quotes doubled.
        assert!(body.contains("\"タイトル,「引用\"\"と改行\nあり」\""));
        // CRLF line endings.
        assert!(body.contains("\r\n"));
        // Boolean renders as true/false.
        assert!(body.contains(",true\r\n"));
        assert!(body.contains(",false\r\n"));
    }

    #[test]
    fn csv_escape_quotes_only_when_needed() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("with,comma"), "\"with,comma\"");
        assert_eq!(csv_escape("with\"quote"), "\"with\"\"quote\"");
        assert_eq!(csv_escape("multi\nline"), "\"multi\nline\"");
        assert_eq!(csv_escape(""), "");
        assert_eq!(csv_escape("日本語タイトル"), "日本語タイトル");
    }

    #[test]
    fn query_date_parsing_accepts_both_separators_and_rejects_bad_days() {
        assert_eq!(parse_query_date("2026-12-15"), Some((2026, 12, 15)));
        assert_eq!(parse_query_date("2026/12/15"), Some((2026, 12, 15)));
        assert_eq!(parse_query_date("2026-02-30"), None);
        assert_eq!(parse_query_date("2026-13-01"), None);
        assert_eq!(parse_query_date("2026-1-5"), None);
        assert_eq!(parse_query_date("not-a-date"), None);
    }

    #[test]
    fn empty_export_still_has_header_and_zero_count() {
        let doc = build_export(
            &[],
            ExportFormat::Json,
            "2026-12-15T01:23:45Z",
            ExportOptions::default(),
        );
        let parsed: serde_json::Value = serde_json::from_slice(&doc.bytes).unwrap();
        assert_eq!(parsed["count"], 0);
        assert_eq!(parsed["entries"].as_array().unwrap().len(), 0);

        let doc = build_export(
            &[],
            ExportFormat::Csv,
            "2026-12-15T01:23:45Z",
            ExportOptions::default(),
        );
        let text = String::from_utf8(doc.bytes).unwrap();
        assert_eq!(text, format!("\u{feff}{CSV_HEADER}\r\n"));
    }

    #[test]
    fn masked_export_replaces_urls_worlds_titles_with_stable_tokens() {
        let mut entries = vec![
            entry(1, "https://youtu.be/aaa111", "Secret Title A", true),
            entry(2, "https://youtu.be/bbb222", "Secret Title B", false),
            // Same video, different spelling: the same URL token.
            entry(3, "https://www.youtube.com/watch?v=aaa111", "Secret Title A", false),
        ];
        entries[0].world_name = Some("Private World".to_string());
        entries[1].world_name = Some("Private World".to_string());

        let doc = build_export(
            &entries,
            ExportFormat::Json,
            "2026-12-15T01:23:45Z",
            ExportOptions::masked(),
        );
        let text = String::from_utf8(doc.bytes.clone()).unwrap();
        // No original URL, world, or title survives.
        for secret in [
            "youtu.be",
            "youtube.com",
            "aaa111",
            "bbb222",
            "Secret Title A",
            "Secret Title B",
            "Private World",
        ] {
            assert!(!text.contains(secret), "'{secret}' leaked: {text}");
        }

        let parsed: serde_json::Value = serde_json::from_slice(&doc.bytes).unwrap();
        assert_eq!(parsed["masked"], true);
        assert_eq!(parsed["count"], 3);
        let e = parsed["entries"].as_array().unwrap();
        // Same video (including a different URL spelling) -> same token.
        assert_eq!(e[0]["original_url"], "url-1");
        assert_eq!(e[0]["canonical_url"], "url-1");
        assert_eq!(e[0]["content_key"], "url-1");
        assert_eq!(e[2]["original_url"], "url-1");
        assert_eq!(e[1]["original_url"], "url-2");
        // Same world/title text -> same token, different text -> new token.
        assert_eq!(e[0]["world_name"], "world-1");
        assert_eq!(e[1]["world_name"], "world-1");
        assert_eq!(e[0]["title"], "title-1");
        assert_eq!(e[2]["title"], "title-1");
        assert_eq!(e[1]["title"], "title-2");
        // Non-identifying fields are kept.
        assert_eq!(e[0]["service"], "youtube");
        assert_eq!(e[0]["detected_at"], "2026/12/15 10:00:00");
        assert_eq!(e[0]["favorite"], true);

        // CSV is masked the same way.
        let csv = build_export(
            &entries,
            ExportFormat::Csv,
            "2026-12-15T01:23:45Z",
            ExportOptions::masked(),
        );
        let csv_text = String::from_utf8(csv.bytes).unwrap();
        assert!(csv_text.contains("url-1"));
        assert!(!csv_text.contains("aaa111"));
        assert!(!csv_text.contains("Secret Title"));
        assert!(!csv_text.contains("Private World"));

        // The default export is unchanged: raw values, no `masked` field.
        let plain = build_export(
            &entries,
            ExportFormat::Json,
            "2026-12-15T01:23:45Z",
            ExportOptions::default(),
        );
        let plain_text = String::from_utf8(plain.bytes.clone()).unwrap();
        assert!(plain_text.contains("https://youtu.be/aaa111"));
        let plain_json: serde_json::Value = serde_json::from_slice(&plain.bytes).unwrap();
        assert!(plain_json.get("masked").is_none());
        // Local paths and line numbers stay out of both variants.
        assert!(!plain_text.contains("output_log_1.txt"));
        assert!(!plain_text.contains("line_number"));
        assert!(!text.contains("output_log_1.txt"));
        assert!(!text.contains("line_number"));
    }
}
