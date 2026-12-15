use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::log_watcher::{is_vrchat_log_filename, open_shared_read};
use crate::metadata::quick_metadata_hint;
use crate::models::HistoryEntry;
use crate::url_filter::{detect_playback_outcome, validate_url, PlaybackOutcome, UrlExtractor};

/// Maximum entries retained in the independent playback history store.
pub const MAX_HISTORY_ENTRIES: usize = 1000;

/// Removes entries beyond `MAX_HISTORY_ENTRIES`, preferring to keep
/// favorites (DESIGN.md §9.1, coordinator decision): non-favorites are
/// dropped from the oldest end first; only when everything left is a
/// favorite is the oldest favorite dropped. `entries` is newest-first.
pub fn trim_history(entries: &mut Vec<HistoryEntry>) {
    while entries.len() > MAX_HISTORY_ENTRIES {
        match entries.iter().rposition(|e| !e.favorite) {
            Some(pos) => {
                entries.remove(pos);
            }
            None => {
                entries.pop();
            }
        }
    }
}

/// Same as `trim_history` for the in-memory deque (also newest-first).
pub fn trim_history_deque(entries: &mut VecDeque<HistoryEntry>) {
    while entries.len() > MAX_HISTORY_ENTRIES {
        match entries.iter().rposition(|e| !e.favorite) {
            Some(pos) => {
                entries.remove(pos);
            }
            None => {
                entries.pop_back();
            }
        }
    }
}

/// Today's local date as (year, month, day), used for period stats.
pub fn today_ymd() -> (i32, u32, u32) {
    let label = crate::rejected_events::format_unix_local(crate::rejected_events::now_unix());
    let year: i32 = label[0..4].parse().unwrap_or(1970);
    let month: u32 = label[5..7].parse().unwrap_or(1);
    let day: u32 = label[8..10].parse().unwrap_or(1);
    (year, month, day)
}

/// Loads saved playback history from `path` (returns empty vec if missing).
/// Old files without the Stage 3 fields load via `#[serde(default)]` and
/// are backfilled with normalization derived from their original URL (§13).
pub fn load_history_file(path: &Path) -> io::Result<Vec<HistoryEntry>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut entries: Vec<HistoryEntry> = serde_json::from_str(&content)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    for e in entries.iter_mut() {
        e.backfill_normalization();
    }
    Ok(entries)
}

/// Persists playback history to `path` independently from VRChat log files.
pub fn save_history_file(path: &Path, entries: &[HistoryEntry]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    crate::data_file::preserve_corrupt::<Vec<HistoryEntry>>(path)?;
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, format!("{json}\n"))?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Returns `playback_history.json` next to `config_path`.
pub fn default_history_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("playback_history.json")
}

/// Parses a VRChat log line timestamp (`YYYY.MM.DD HH:MM:SS`) into
/// display format (`YYYY/MM/DD HH:MM:SS`) and monotonic seconds for cooldown checks.
pub fn parse_vrchat_timestamp(line: &str) -> Option<(String, i64)> {
    let bytes = line.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let prefix = &bytes[..19];
    // Verify ASCII before any string slicing so multi-byte UTF-8 text never panics.
    if !prefix.iter().all(|&b| b.is_ascii()) {
        return None;
    }
    if prefix[4] != b'.'
        || prefix[7] != b'.'
        || prefix[10] != b' '
        || prefix[13] != b':'
        || prefix[16] != b':'
    {
        return None;
    }
    let ts_str = std::str::from_utf8(prefix).ok()?;
    let year: i64 = ts_str[0..4].parse().ok()?;
    let month: i64 = ts_str[5..7].parse().ok()?;
    let day: i64 = ts_str[8..10].parse().ok()?;
    let hour: i64 = ts_str[11..13].parse().ok()?;
    let min: i64 = ts_str[14..16].parse().ok()?;
    let sec: i64 = ts_str[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }

    let formatted = format!("{year:04}/{month:02}/{day:02} {hour:02}:{min:02}:{sec:02}");
    let approx_secs = ((((year * 366 + month * 31 + day) * 24 + hour) * 60 + min) * 60) + sec;
    Some((formatted, approx_secs))
}

/// Extracts the VRChat world name from `[Behaviour] Entering Room: <World>`.
pub fn extract_entering_room(line: &str) -> Option<String> {
    let (_, after) = line.split_once("[Behaviour] Entering Room:")?;
    let name = after.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct ImportedCandidate {
    pub url: String,
    pub source_file: String,
    pub line_number: usize,
    pub detected_at: String,
    pub playback_status: String,
    pub world_name: Option<String>,
}

/// Scans all `output_log_*.txt` files in `log_dir` and extracts playback history candidates
/// ordered newest-first.
pub fn scan_past_logs(
    log_dir: &Path,
    allowed_domains: &[String],
    cooldown_sec: u64,
) -> io::Result<Vec<ImportedCandidate>> {
    let entries = match fs::read_dir(log_dir) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_vrchat_log_filename(&name) {
            continue;
        }
        if entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
            files.push((name, entry.path()));
        }
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));

    let extractor = UrlExtractor::new();
    let mut results: Vec<ImportedCandidate> = Vec::new();
    // Cooldown is keyed by content_key (§8), not the raw URL string, so
    // spelling variants of the same video share one cooldown window.
    let mut last_seen_by_key: HashMap<String, i64> = HashMap::new();
    let cooldown = cooldown_sec as i64;

    for (file_name, path) in files {
        let Ok(file) = open_shared_read(&path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut line_num = 0usize;

        let mut current_world: Option<String> = None;
        let mut active_idx: Option<usize> = None;
        let mut active_ts: Option<i64> = None;
        let mut fallback_seq_ts: i64 = 0;

        loop {
            buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut buf) else {
                break;
            };
            if n == 0 {
                break;
            }
            line_num += 1;
            let line = String::from_utf8_lossy(&buf);
            let trimmed = line.trim_end_matches(['\r', '\n']);

            if let Some(room) = extract_entering_room(trimmed) {
                current_world = Some(room);
            }

            let parsed_ts = parse_vrchat_timestamp(trimmed);
            let (ts_label, ts_sec) = match parsed_ts {
                Some((label, sec)) => (label, sec),
                None => {
                    fallback_seq_ts += 1;
                    (String::from("--"), fallback_seq_ts)
                }
            };

            if let Some(raw_url) = extractor.extract(trimmed) {
                if let Ok(valid_url) = validate_url(&raw_url, allowed_domains) {
                    let content_key =
                        crate::url_normalizer::normalize_url(&valid_url).content_key;
                    let debounced = last_seen_by_key
                        .get(&content_key)
                        .map(|&prev| ts_sec - prev < cooldown && ts_sec >= prev)
                        .unwrap_or(false);

                    if !debounced {
                        last_seen_by_key.insert(content_key, ts_sec);
                        let idx = results.len();
                        results.push(ImportedCandidate {
                            url: valid_url,
                            source_file: file_name.clone(),
                            line_number: line_num,
                            detected_at: ts_label,
                            playback_status: "unknown".to_string(),
                            world_name: current_world.clone(),
                        });
                        active_idx = Some(idx);
                        active_ts = Some(ts_sec);
                    }
                    continue;
                }
            }

            if let (Some(idx), Some(start_ts)) = (active_idx, active_ts) {
                if ts_sec - start_ts <= 60 {
                    if let Some(outcome) = detect_playback_outcome(trimmed) {
                        results[idx].playback_status = match outcome {
                            PlaybackOutcome::Succeeded => "playing".to_string(),
                            PlaybackOutcome::Failed => "failed".to_string(),
                        };
                    }
                } else {
                    active_idx = None;
                    active_ts = None;
                }
            }
        }
    }

    results.reverse();
    Ok(results)
}

/// Merges imported past-log candidates into `existing` without duplicating
/// entries already captured from the same `(source_file, line_number, url)`.
pub fn merge_imported_history<F>(
    existing: &mut Vec<HistoryEntry>,
    candidates: Vec<ImportedCandidate>,
    mut alloc_id: F,
) -> (usize, Vec<(u64, String)>)
where
    F: FnMut() -> u64,
{
    let seen: HashSet<(String, usize, String)> = existing
        .iter()
        .map(|e| (e.source_file.clone(), e.line_number, e.url.clone()))
        .collect();

    let mut added = Vec::new();
    let mut enrich_targets = Vec::new();

    for c in candidates {
        let key = (c.source_file.clone(), c.line_number, c.url.clone());
        if seen.contains(&key) {
            continue;
        }
        let id = alloc_id();
        // Metadata is fetched for the canonical URL so the same video
        // always gets the same result (§8).
        let canonical = crate::url_normalizer::normalize_url(&c.url).canonical_url;
        enrich_targets.push((id, canonical.clone()));
        added.push(HistoryEntry::new(
            id,
            c.url,
            c.source_file,
            c.line_number,
            c.detected_at,
            c.playback_status,
            false,
            c.world_name,
            quick_metadata_hint(&canonical),
        ));
    }

    let added_count = added.len();
    if added_count == 0 {
        return (0, Vec::new());
    }

    existing.extend(added);
    existing.sort_by(|a, b| {
        b.detected_at
            .cmp(&a.detected_at)
            .then_with(|| b.source_file.cmp(&a.source_file))
            .then_with(|| b.line_number.cmp(&a.line_number))
    });
    // Favorites survive the cap (§9.1).
    trim_history(existing);

    (added_count, enrich_targets)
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
        let dir = std::env::temp_dir().join(format!("vrchat_hist_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_vrchat_timestamp_safely_including_multibyte_lines() {
        let (label, sec) =
            parse_vrchat_timestamp("2026.12.14 23:13:48 Debug - [Video Playback] ...").unwrap();
        assert_eq!(label, "2026/12/14 23:13:48");
        assert!(sec > 0);
        assert!(parse_vrchat_timestamp("not a timestamp").is_none());
        // Regression test: multi-byte Japanese characters crossing byte offset 4 must not panic
        assert!(parse_vrchat_timestamp("工程表テスト文字列01234567890123456789").is_none());
    }

    #[test]
    fn scans_past_logs_deduplicates_and_persists_independently() {
        let dir = temp_dir("scan_save");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();

        fs::write(
            log_dir.join("output_log_2026-12-14_20-00-00.txt"),
            concat!(
                "工程表テキストのテスト行\n",
                "2026.12.14 19:59:00 Debug - [Behaviour] Entering Room: オシ部屋\n",
                "2026.12.14 20:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/g36bSA2LGpg'\n",
                "2026.12.14 20:01:04 Debug - [AVProVideo] Error: Loading failed.\n",
                "2026.12.14 20:01:08 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/g36bSA2LGpg'\n",
                "2026.12.14 20:05:00 Debug - [Video Playback] Attempting to resolve URL 'https://evil.example.com/bad'\n"
            ),
        )
        .unwrap();

        fs::write(
            log_dir.join("output_log_2026-12-14_21-00-00.txt"),
            concat!(
                "2026.12.14 21:09:00 Debug - [Behaviour] Entering Room: バーチャル六畳半\n",
                "2026.12.14 21:10:00 Debug - [Video Playback] Attempting to resolve URL 'https://www.youtube.com/live/-xdrmJNqlWU'\n",
                "2026.12.14 21:10:12 Debug - [AVProVideo] Using playback path: MF-MediaEngine-Hardware\n"
            ),
        )
        .unwrap();

        let allowed = vec!["youtube.com".to_string(), "youtu.be".to_string()];
        let candidates = scan_past_logs(&log_dir, &allowed, 15).unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].url, "https://www.youtube.com/live/-xdrmJNqlWU");
        assert_eq!(candidates[0].playback_status, "playing");
        assert_eq!(candidates[0].detected_at, "2026/12/14 21:10:00");
        assert_eq!(candidates[0].world_name.as_deref(), Some("バーチャル六畳半"));

        assert_eq!(candidates[1].url, "https://youtu.be/g36bSA2LGpg");
        assert_eq!(candidates[1].playback_status, "failed");
        assert_eq!(candidates[1].world_name.as_deref(), Some("オシ部屋"));

        let mut store = Vec::new();
        let mut next_id = 1u64;
        let (added1, _) = merge_imported_history(&mut store, candidates.clone(), || {
            let id = next_id;
            next_id += 1;
            id
        });
        assert_eq!(added1, 2);

        let (added2, _) = merge_imported_history(&mut store, candidates, || {
            let id = next_id;
            next_id += 1;
            id
        });
        assert_eq!(added2, 0);

        let hist_path = dir.join("playback_history.json");
        save_history_file(&hist_path, &store).unwrap();
        fs::remove_dir_all(&log_dir).unwrap();

        let reloaded = load_history_file(&hist_path).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded[0].url, "https://www.youtube.com/live/-xdrmJNqlWU");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_history_file_loads_and_backfills_normalization() {
        // A pre-Stage 3 file: no canonical_url / content_key / favorite.
        let dir = temp_dir("migrate");
        let hist_path = dir.join("playback_history.json");
        fs::write(
            &hist_path,
            r#"[{
                "id": 7,
                "url": "https://youtu.be/g36bSA2LGpg",
                "source_file": "output_log_1.txt",
                "line_number": 10,
                "detected_at": "2026/12/14 20:01:00",
                "playback_status": "playing",
                "browser_muted": false,
                "world_name": "Test World",
                "metadata": {"title": null, "author": null, "site_name": "YouTube", "thumbnail_url": null}
            }]"#,
        )
        .unwrap();

        let loaded = load_history_file(&hist_path).unwrap();
        assert_eq!(loaded.len(), 1);
        let e = &loaded[0];
        assert_eq!(e.url, "https://youtu.be/g36bSA2LGpg");
        assert_eq!(
            e.canonical_url,
            "https://www.youtube.com/watch?v=g36bSA2LGpg"
        );
        assert_eq!(e.content_key, "youtube:g36bSA2LGpg");
        assert_eq!(e.service, "youtube");
        assert_eq!(e.play_count_key, "youtube:g36bSA2LGpg");
        assert!(!e.favorite);
        assert_eq!(e.favorite_at, None);

        // Saving the migrated entry round-trips the new fields.
        save_history_file(&hist_path, &loaded).unwrap();
        let text = fs::read_to_string(&hist_path).unwrap();
        assert!(text.contains("youtube:g36bSA2LGpg"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trim_keeps_favorites_over_newer_non_favorites() {
        use crate::metadata::VideoMetadata;

        let mut entries: Vec<HistoryEntry> = Vec::new();
        // 1001 entries, newest-first; only the oldest is a favorite.
        for i in (0..1001).rev() {
            let mut e = HistoryEntry::new(
                i as u64,
                format!("https://youtu.be/vid{i:04}"),
                "output_log_1.txt".to_string(),
                1,
                format!("2026/12/15 10:{:02}:00", i % 60),
                "playing".to_string(),
                false,
                None,
                VideoMetadata::default(),
            );
            if i == 0 {
                e.favorite = true;
            }
            entries.push(e);
        }
        // Newest-first order: entry 1000 first, favorite (id 0) last.
        entries.sort_by(|a, b| b.id.cmp(&a.id));
        trim_history(&mut entries);
        assert_eq!(entries.len(), MAX_HISTORY_ENTRIES);
        assert!(entries.iter().any(|e| e.id == 0 && e.favorite));
        // The dropped entry is the oldest non-favorite (id 1), not the favorite.
        assert!(!entries.iter().any(|e| e.id == 1));
        assert!(entries.iter().any(|e| e.id == 1000));
    }

    #[test]
    fn scan_dedupes_same_video_across_url_spellings_by_content_key() {
        let dir = temp_dir("scan_key");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("output_log_2026-12-14_20-00-00.txt"),
            concat!(
                "2026.12.14 20:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/g36bSA2LGpg'\n",
                "2026.12.14 20:01:05 Debug - [Video Playback] Attempting to resolve URL 'https://www.youtube.com/watch?v=g36bSA2LGpg'\n",
                "2026.12.14 20:01:10 Debug - [Video Playback] Attempting to resolve URL 'https://www.youtube.com/watch?v=g36bSA2LGpg&t=30'\n",
            ),
        )
        .unwrap();

        let allowed = vec!["youtube.com".to_string(), "youtu.be".to_string()];
        let candidates = scan_past_logs(&log_dir, &allowed, 15).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "https://youtu.be/g36bSA2LGpg");

        let _ = fs::remove_dir_all(&dir);
    }
}
