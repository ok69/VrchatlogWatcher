//! History statistics and filtering (DESIGN.md §9.2).
//!
//! History counts are small (≤1000 entries), so stats are computed on
//! demand from a slice. Every function here is pure — it takes a history
//! slice (and, for period stats, "today") and returns plain data — so it
//! is unit-testable without any server state.

use std::collections::HashMap;

use serde::Serialize;

use crate::models::HistoryEntry;

/// Label used for entries with no world name.
pub const UNKNOWN_WORLD: &str = "（不明）";

/// A date as (year, month, day). Parsed from `detected_at`
/// (`YYYY/MM/DD HH:MM:SS`); entries without a parseable date are skipped
/// by period stats but still counted everywhere else.
pub type Ymd = (i32, u32, u32);

/// Parses the date part of a `detected_at` string.
pub fn parse_history_date(detected_at: &str) -> Option<Ymd> {
    let bytes = detected_at.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'/' || bytes[7] != b'/' {
        return None;
    }
    let year: i32 = detected_at[0..4].parse().ok()?;
    let month: u32 = detected_at[5..7].parse().ok()?;
    let day: u32 = detected_at[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

/// Days since 1970-01-01 (Howard Hinnant's civil-from-days inverse), so
/// "this week" can be computed without a date library.
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year } as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = ((month + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VideoStats {
    pub content_key: String,
    pub canonical_url: String,
    pub service: String,
    pub title: Option<String>,
    pub play_count: usize,
    pub first_played_at: Option<String>,
    pub last_played_at: Option<String>,
    pub favorite: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorldStats {
    pub world_name: String,
    pub play_count: usize,
    pub last_played_at: Option<String>,
    pub top_videos: Vec<VideoStats>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeriodCounts {
    pub today: usize,
    pub this_week: usize,
    pub this_month: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StatusCounts {
    pub playing: usize,
    pub failed: usize,
    pub unknown: usize,
    pub loading: usize,
    pub other: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HistoryStats {
    pub total: usize,
    pub favorites: usize,
    pub by_world: Vec<WorldStats>,
    pub by_video: Vec<VideoStats>,
    pub period: PeriodCounts,
    pub status: StatusCounts,
    /// Count inside an explicit `[from, to]` date range, when requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_count: Option<usize>,
}

/// Computes all stats for `entries`. `today` is the local date used for
/// the period counts; `range` optionally counts entries inside
/// `[from, to]` (inclusive, by date).
pub fn compute_history_stats(
    entries: &[HistoryEntry],
    today: Ymd,
    range: Option<(Ymd, Ymd)>,
) -> HistoryStats {
    let today_days = days_from_civil(today.0, today.1, today.2);
    let mut period = PeriodCounts {
        today: 0,
        this_week: 0,
        this_month: 0,
    };
    let mut range_count = range.map(|_| 0usize);
    let mut status = StatusCounts {
        playing: 0,
        failed: 0,
        unknown: 0,
        loading: 0,
        other: 0,
        total: entries.len(),
    };
    let mut favorites = 0usize;

    for e in entries {
        match e.playback_status.as_str() {
            "playing" => status.playing += 1,
            "failed" => status.failed += 1,
            "unknown" => status.unknown += 1,
            "loading" => status.loading += 1,
            _ => status.other += 1,
        }
        if e.favorite {
            favorites += 1;
        }
        if let Some(date) = parse_history_date(&e.detected_at) {
            let days = days_from_civil(date.0, date.1, date.2);
            if date == today {
                period.today += 1;
            }
            if (0..=6).contains(&(today_days - days)) {
                period.this_week += 1;
            }
            if date.0 == today.0 && date.1 == today.1 {
                period.this_month += 1;
            }
            if let (Some((from, to)), Some(count)) = (range, range_count.as_mut()) {
                let from_days = days_from_civil(from.0, from.1, from.2);
                let to_days = days_from_civil(to.0, to.1, to.2);
                if days >= from_days && days <= to_days {
                    *count += 1;
                }
            }
        }
    }

    HistoryStats {
        total: entries.len(),
        favorites,
        by_world: compute_world_stats(entries),
        by_video: compute_video_stats(entries),
        period,
        status,
        range_count,
    }
}

/// Groups `entries` by content key (video): play count, first/last played
/// time, and whether any play is favorited. Sorted by play count desc,
/// then last played desc.
pub fn compute_video_stats(entries: &[HistoryEntry]) -> Vec<VideoStats> {
    let mut by_key: HashMap<&str, Vec<&HistoryEntry>> = HashMap::new();
    for e in entries {
        by_key.entry(e.aggregate_key()).or_default().push(e);
    }
    let mut stats: Vec<VideoStats> = by_key
        .into_iter()
        .map(|(key, group)| {
            let first = group
                .iter()
                .map(|e| e.detected_at.as_str())
                .min()
                .map(str::to_string);
            let last = group
                .iter()
                .map(|e| e.detected_at.as_str())
                .max()
                .map(str::to_string);
            let head = group[0];
            let title = group
                .iter()
                .find_map(|e| e.metadata.title.clone())
                .or_else(|| head.metadata.title.clone());
            VideoStats {
                content_key: key.to_string(),
                canonical_url: head.metadata_url().to_string(),
                service: head.service.clone(),
                title,
                play_count: group.len(),
                first_played_at: first,
                last_played_at: last,
                favorite: group.iter().any(|e| e.favorite),
            }
        })
        .collect();
    stats.sort_by(|a, b| {
        b.play_count
            .cmp(&a.play_count)
            .then_with(|| b.last_played_at.cmp(&a.last_played_at))
    });
    stats
}

/// Groups `entries` by world: play count, last played time, and the top 3
/// videos in that world. Sorted by play count desc, then last played desc.
pub fn compute_world_stats(entries: &[HistoryEntry]) -> Vec<WorldStats> {
    let mut by_world: HashMap<&str, Vec<&HistoryEntry>> = HashMap::new();
    for e in entries {
        let world = e.world_name.as_deref().unwrap_or(UNKNOWN_WORLD);
        by_world.entry(world).or_default().push(e);
    }
    let mut stats: Vec<WorldStats> = by_world
        .into_iter()
        .map(|(world, group)| {
            let last = group
                .iter()
                .map(|e| e.detected_at.as_str())
                .max()
                .map(str::to_string);
            // Top videos within this world, reusing the video aggregation
            // on the world's slice.
            let owned: Vec<HistoryEntry> = group.iter().map(|e| (*e).clone()).collect();
            let mut top = compute_video_stats(&owned);
            top.truncate(3);
            WorldStats {
                world_name: world.to_string(),
                play_count: group.len(),
                last_played_at: last,
                top_videos: top,
            }
        })
        .collect();
    stats.sort_by(|a, b| {
        b.play_count
            .cmp(&a.play_count)
            .then_with(|| b.last_played_at.cmp(&a.last_played_at))
    });
    stats
}

/// Search/filter criteria shared by `GET /api/history`, stats, and export
/// so the exported file always matches what the screen shows (§10).
#[derive(Debug, Clone, Default)]
pub struct HistoryFilter {
    /// Free-text match against title, author, site, URL, world, date.
    pub query: Option<String>,
    pub favorite: Option<bool>,
    pub world: Option<String>,
    pub service: Option<String>,
    pub status: Option<String>,
    pub from: Option<Ymd>,
    pub to: Option<Ymd>,
}

impl HistoryFilter {
    pub fn matches(&self, e: &HistoryEntry) -> bool {
        if let Some(want) = self.favorite {
            if e.favorite != want {
                return false;
            }
        }
        if let Some(world) = &self.world {
            let actual = e.world_name.as_deref().unwrap_or(UNKNOWN_WORLD);
            if actual != world {
                return false;
            }
        }
        if let Some(service) = &self.service {
            if e.service != *service {
                return false;
            }
        }
        if let Some(status) = &self.status {
            if e.playback_status != *status {
                return false;
            }
        }
        if self.from.is_some() || self.to.is_some() {
            let Some(date) = parse_history_date(&e.detected_at) else {
                return false;
            };
            let days = days_from_civil(date.0, date.1, date.2);
            if let Some(from) = self.from {
                if days < days_from_civil(from.0, from.1, from.2) {
                    return false;
                }
            }
            if let Some(to) = self.to {
                if days > days_from_civil(to.0, to.1, to.2) {
                    return false;
                }
            }
        }
        if let Some(q) = &self.query {
            let q = q.trim().to_lowercase();
            if !q.is_empty() {
                let haystack = [
                    e.url.as_str(),
                    e.canonical_url.as_str(),
                    e.detected_at.as_str(),
                    e.world_name.as_deref().unwrap_or(""),
                    e.metadata.title.as_deref().unwrap_or(""),
                    e.metadata.author.as_deref().unwrap_or(""),
                    e.metadata.site_name.as_deref().unwrap_or(""),
                ]
                .join(" ")
                .to_lowercase();
                if !haystack.contains(&q) {
                    return false;
                }
            }
        }
        true
    }
}

/// Returns references to the entries matching `filter`, in original order.
pub fn filter_history<'a>(
    entries: impl IntoIterator<Item = &'a HistoryEntry>,
    filter: &HistoryFilter,
) -> Vec<&'a HistoryEntry> {
    entries.into_iter().filter(|e| filter.matches(e)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::VideoMetadata;

    fn entry(
        id: u64,
        url: &str,
        world: Option<&str>,
        detected_at: &str,
        status: &str,
        favorite: bool,
    ) -> HistoryEntry {
        let mut e = HistoryEntry::new(
            id,
            url.to_string(),
            "output_log_1.txt".to_string(),
            1,
            detected_at.to_string(),
            status.to_string(),
            false,
            world.map(str::to_string),
            VideoMetadata {
                title: Some(format!("Title {id}")),
                ..VideoMetadata::default()
            },
        );
        e.favorite = favorite;
        e
    }

    #[test]
    fn world_stats_count_last_played_and_top_videos() {
        let entries = vec![
            entry(1, "https://youtu.be/aaa111", Some("World A"), "2026/12/15 10:00:00", "playing", false),
            entry(2, "https://youtu.be/aaa111", Some("World A"), "2026/12/15 11:00:00", "playing", false),
            entry(3, "https://youtu.be/bbb222", Some("World A"), "2026/12/15 12:00:00", "failed", true),
            entry(4, "https://youtu.be/ccc333", Some("World B"), "2026/12/14 09:00:00", "playing", false),
            entry(5, "https://youtu.be/ddd444", None, "2026/12/14 09:30:00", "unknown", false),
        ];
        let stats = compute_history_stats(&entries, (2026, 12, 15), None);
        assert_eq!(stats.total, 5);
        assert_eq!(stats.favorites, 1);
        assert_eq!(stats.by_world.len(), 3);
        assert_eq!(stats.by_world[0].world_name, "World A");
        assert_eq!(stats.by_world[0].play_count, 3);
        assert_eq!(
            stats.by_world[0].last_played_at.as_deref(),
            Some("2026/12/15 12:00:00")
        );
        // Top video in World A is aaa111 (2 plays).
        assert_eq!(stats.by_world[0].top_videos[0].content_key, "youtube:aaa111");
        assert_eq!(stats.by_world[0].top_videos[0].play_count, 2);
        assert_eq!(stats.by_world[2].world_name, "World B");
        // Tied at 1 play each, the unknown world sorts first: its last
        // play (09:30) is later than World B's (09:00).
        assert_eq!(stats.by_world[1].world_name, UNKNOWN_WORLD);
    }

    #[test]
    fn video_stats_group_by_content_key_not_url_spelling() {
        let entries = vec![
            entry(1, "https://youtu.be/aaa111", Some("W"), "2026/12/15 10:00:00", "playing", false),
            entry(2, "https://www.youtube.com/watch?v=aaa111", Some("W"), "2026/12/15 11:00:00", "playing", true),
            entry(3, "https://youtu.be/bbb222", Some("W"), "2026/12/15 12:00:00", "failed", false),
        ];
        let by_video = compute_video_stats(&entries);
        assert_eq!(by_video.len(), 2);
        assert_eq!(by_video[0].content_key, "youtube:aaa111");
        assert_eq!(by_video[0].play_count, 2);
        assert_eq!(by_video[0].first_played_at.as_deref(), Some("2026/12/15 10:00:00"));
        assert_eq!(by_video[0].last_played_at.as_deref(), Some("2026/12/15 11:00:00"));
        assert!(by_video[0].favorite);
        assert_eq!(by_video[1].play_count, 1);
    }

    #[test]
    fn period_counts_today_week_month() {
        let entries = vec![
            entry(1, "https://youtu.be/a1", None, "2026/12/15 10:00:00", "playing", false),
            entry(2, "https://youtu.be/a2", None, "2026/12/14 10:00:00", "playing", false),
            entry(3, "https://youtu.be/a3", None, "2026/12/09 10:00:00", "playing", false),
            entry(4, "https://youtu.be/a4", None, "2026/12/08 10:00:00", "playing", false),
            entry(5, "https://youtu.be/a5", None, "2026/11/30 10:00:00", "playing", false),
            entry(6, "https://youtu.be/a6", None, "--", "playing", false),
        ];
        let stats = compute_history_stats(&entries, (2026, 12, 15), None);
        assert_eq!(stats.period.today, 1);
        assert_eq!(stats.period.this_week, 3); // 12/15, 12/14, 12/09
        assert_eq!(stats.period.this_month, 4); // all December entries
        assert_eq!(stats.status.playing, 6);
        assert_eq!(stats.status.total, 6);
    }

    #[test]
    fn range_count_counts_inclusive_bounds() {
        let entries = vec![
            entry(1, "https://youtu.be/a1", None, "2026/12/10 10:00:00", "playing", false),
            entry(2, "https://youtu.be/a2", None, "2026/12/12 10:00:00", "playing", false),
            entry(3, "https://youtu.be/a3", None, "2026/12/15 10:00:00", "playing", false),
        ];
        let stats = compute_history_stats(
            &entries,
            (2026, 12, 15),
            Some(((2026, 12, 10), (2026, 12, 12))),
        );
        assert_eq!(stats.range_count, Some(2));
    }

    #[test]
    fn history_filter_favorite_world_query_and_status() {
        let entries = vec![
            entry(1, "https://youtu.be/aaa111", Some("World A"), "2026/12/15 10:00:00", "playing", true),
            entry(2, "https://youtu.be/bbb222", Some("World B"), "2026/12/15 11:00:00", "failed", false),
            entry(3, "https://youtu.be/ccc333", Some("World A"), "2026/12/15 12:00:00", "playing", false),
        ];
        let fav = filter_history(
            &entries,
            &HistoryFilter {
                favorite: Some(true),
                ..HistoryFilter::default()
            },
        );
        assert_eq!(fav.len(), 1);
        assert_eq!(fav[0].id, 1);

        let world_a = filter_history(
            &entries,
            &HistoryFilter {
                world: Some("World A".to_string()),
                ..HistoryFilter::default()
            },
        );
        assert_eq!(world_a.len(), 2);

        let failed = filter_history(
            &entries,
            &HistoryFilter {
                status: Some("failed".to_string()),
                ..HistoryFilter::default()
            },
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id, 2);

        let by_title = filter_history(
            &entries,
            &HistoryFilter {
                query: Some("title 3".to_string()),
                ..HistoryFilter::default()
            },
        );
        assert_eq!(by_title.len(), 1);
        assert_eq!(by_title[0].id, 3);

        let dated = filter_history(
            &entries,
            &HistoryFilter {
                from: Some((2026, 12, 15)),
                to: Some((2026, 12, 15)),
                ..HistoryFilter::default()
            },
        );
        assert_eq!(dated.len(), 3);
    }
}
