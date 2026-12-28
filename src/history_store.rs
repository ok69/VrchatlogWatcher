use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::file_identity::{identity_of_path, path_key};
use crate::import_checkpoint::{ImportCheckpoint, ImportCheckpointStore};
use crate::log_cursor::{boundary_hash_at, CursorStore};
use crate::log_watcher::{is_vrchat_log_filename, open_shared_read};
use crate::metadata::quick_metadata_hint;
use crate::models::HistoryEntry;
use crate::url_filter::{detect_playback_outcome, validate_url, PlaybackOutcome, UrlExtractor};

fn imported_track(file: &mut File, offset: u64, request: &str) -> Option<String> {
    use std::io::Read;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file.take(8192));
    let mut process = String::new();
    let mut track = String::new();
    reader.read_line(&mut process).ok()?;
    reader.read_line(&mut track).ok()?;
    if !track.ends_with('\n') {
        return None;
    }
    crate::url_filter::playlist_track(request, &process, &track)
}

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
        // Pre-v0.2.1 entries have no content id; derive a deterministic one
        // so re-saving and re-importing stay idempotent.
        e.ensure_event_id();
    }
    Ok(entries)
}

/// Persists playback history to `path` independently from VRChat log files.
pub fn save_history_file(path: &Path, entries: &[HistoryEntry]) -> io::Result<()> {
    write_history_file(path, entries, false)
}

/// Flushes the imported history before a checkpoint may advance.
pub fn save_import_history_file(path: &Path, entries: &[HistoryEntry]) -> io::Result<()> {
    write_history_file(path, entries, true)
}

fn write_history_file(path: &Path, entries: &[HistoryEntry], durable: bool) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    crate::data_file::preserve_corrupt::<Vec<HistoryEntry>>(path)?;
    let tmp_path = path.with_extension("json.tmp");
    if durable {
        let mut file = File::create(&tmp_path)?;
        writeln!(file, "{json}")?;
        file.sync_all()?;
    } else {
        fs::write(&tmp_path, format!("{json}\n"))?;
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    #[cfg(unix)]
    if durable {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(parent)?.sync_all()?;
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
    /// Content-addressed id of the source line (`crate::event_id`). Two
    /// imports of the same log produce the same ids.
    pub event_id: String,
}

/// Cheap byte markers of lines that can carry a video URL, a world change,
/// or a playback outcome. A line without any of them cannot affect the
/// imported history, so the importer does not decode, parse a timestamp, or
/// run the URL regex on it. This is the lesson from a 76.8 MB / ~609k-line
/// log, where indexing every line stalled the whole app.
const IMPORT_LINE_MARKERS: &[&[u8]] = &[
    b"[AVProVideo]",
    b"[Video Playback]",
    b"Entering Room",
    b"yt-dlp",
    b"TVManager",
    b"iwaSync3",
    b"PlayerError",
    b"Video Error",
    b"[YamaStream] [",
    b"_Tv",
    b"Emit event of video",
    b"NativeProcess.HasExited",
];

/// `true` when `line` (raw bytes, including the newline) can matter for a
/// past-log import. Kept in sync with [`UrlExtractor`],
/// [`extract_entering_room`], and [`detect_playback_outcome`]; a unit test
/// asserts that a filtered-out line yields nothing from all three.
pub fn is_import_interesting_line(line: &[u8]) -> bool {
    IMPORT_LINE_MARKERS
        .iter()
        .any(|marker| contains_bytes(line, marker))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    haystack
        .iter()
        .enumerate()
        .any(|(i, &byte)| byte == first && haystack[i..].starts_with(needle))
}

/// Options for a past-log import scan (pre-filter + resume checkpoints).
#[derive(Debug, Clone)]
pub struct ImportScanOptions<'a> {
    pub allowed_domains: &'a [String],
    pub cooldown_sec: u64,
    /// Where to read checkpoints and propose updated progress.
    pub checkpoint_path: Option<PathBuf>,
    /// `log_cursors.json`, used to read the source generation so imported
    /// event ids match the ones the live watcher produces.
    pub cursor_path: Option<PathBuf>,
}

impl<'a> ImportScanOptions<'a> {
    /// In-memory options (no checkpoint persistence).
    pub fn new(allowed_domains: &'a [String], cooldown_sec: u64) -> Self {
        Self {
            allowed_domains,
            cooldown_sec,
            checkpoint_path: None,
            cursor_path: None,
        }
    }

    /// Reads source generations from `log_cursors.json`.
    pub fn with_cursors(mut self, path: PathBuf) -> Self {
        self.cursor_path = Some(path);
        self
    }

    /// Reads checkpoints from `path` and prepares pending updates.
    pub fn with_checkpoints(mut self, path: PathBuf) -> Self {
        self.checkpoint_path = Some(path);
        self
    }

}

/// The scan never writes checkpoints. Only the import commit may save them.
#[derive(Debug, Default)]
pub struct ImportScan {
    pub candidates: Vec<ImportedCandidate>,
    pub checkpoints: Option<(PathBuf, ImportCheckpointStore)>,
}

/// Stages one file's progress in memory for the import commit.
#[allow(clippy::too_many_arguments)]
fn stage_import_checkpoint(
    store: &mut ImportCheckpointStore,
    hash_file: &mut File,
    source_key: &str,
    identity_kind: &str,
    source_path: &str,
    offset: u64,
    line_number: usize,
    world_name: &Option<String>,
    scanned_size: u64,
    completed_size: Option<u64>,
) -> io::Result<()> {
    let boundary = boundary_hash_at(hash_file, offset)?;
    store.upsert(ImportCheckpoint {
        source_key: source_key.to_string(),
        identity_kind: identity_kind.to_string(),
        source_path: source_path.to_string(),
        offset,
        line_number,
        world_name: world_name.clone(),
        boundary_hash: boundary,
        scanned_size,
        completed_size,
        updated_at: Some(crate::rejected_events::format_unix_local(
            crate::rejected_events::now_unix(),
        )),
    });
    Ok(())
}

/// Scans past logs with the purpose filter and leaves progress pending.
pub fn scan_past_logs_with_options(
    log_dir: &Path,
    options: &ImportScanOptions<'_>,
) -> io::Result<ImportScan> {
    let allowed_domains = options.allowed_domains;
    let cooldown_sec = options.cooldown_sec;
    let entries = match fs::read_dir(log_dir) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ImportScan::default()),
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

    let mut checkpoints = match options.checkpoint_path.as_deref() {
        Some(path) => ImportCheckpointStore::load(path),
        None => ImportCheckpointStore::default(),
    };
    // Generations are shared with the live watcher so a URL imported here
    // and the same URL seen live get the same content-addressed id.
    let cursors = match options.cursor_path.as_deref() {
        Some(path) => CursorStore::load(path),
        None => CursorStore::default(),
    };
    let mut checkpoints_changed = false;

    for (file_name, path) in files {
        // Identity first: a copied/duplicated log at another path is a
        // different source, and a replaced file starts over.
        let identity = identity_of_path(&path);
        let source_key = identity
            .map(|id| id.key())
            .unwrap_or_else(|| path_key(&path));
        let identity_kind = identity.map(|id| id.kind()).unwrap_or("path").to_string();
        let display_path = path.display().to_string();

        let Ok(mut file) = open_shared_read(&path) else {
            continue;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            continue;
        };

        let generation = cursors.get(&source_key).map(|c| c.generation).unwrap_or(1);
        let mut start = 0u64;
        let mut line_num = 0usize;
        let mut current_world: Option<String> = None;

        if let Some(cp) = checkpoints.get(&source_key).cloned() {
            if cp.completed_size == Some(len) {
                debug!(
                    "Skipping already imported log {} ({len} bytes, {} entries scanned)",
                    display_path, cp.line_number
                );
                continue;
            }
            let boundary_ok = cp.offset <= len
                && boundary_hash_at(&mut file, cp.offset)
                    .map(|hash| hash == cp.boundary_hash)
                    .unwrap_or(false);
            if cp.offset > 0 && boundary_ok {
                start = cp.offset;
                line_num = cp.line_number;
                current_world = cp.world_name.clone();
                info!(
                    "Resuming import of {} at offset {start} (line {line_num}, {} bytes left)",
                    display_path,
                    len.saturating_sub(start)
                );
            } else if cp.offset > 0 {
                info!(
                    "Import checkpoint for {} no longer matches the file; scanning from the start",
                    display_path
                );
            }
        }

        // A second handle is used for boundary hashing so the reading
        // BufReader is never disturbed.
        let Ok(mut hash_file) = open_shared_read(&path) else {
            continue;
        };
        let mut reader = match open_shared_read(&path) {
            Ok(file) => BufReader::new(file),
            Err(_) => continue,
        };
        if reader.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }

        let mut resolution = crate::url_filter::Resolution::default();
        let mut consumed = start;
        let mut buf = Vec::new();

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
            if !buf.ends_with(b"\n") {
                // An incomplete trailing line is left unconsumed: the next
                // import re-reads it once the writer finished it.
                break;
            }
            let line_start = consumed;
            let line_end = line_start + n as u64;
            consumed = line_end;
            line_num += 1;

            // Purpose filter: skip lines that cannot change the history
            // before paying for UTF-8 decoding, timestamp parsing, and the
            // URL regex.
            if !is_import_interesting_line(&buf) {
                continue;
            }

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

            let mut handled_url = false;
            if let Some(mut raw_url) = resolution.input(
                &extractor, &file_name, generation, line_num, trimmed,
            ) {
                // Look ahead on the independent handle without advancing the
                // scanner or its checkpoint. Bound the read even for broken logs.
                if crate::url_filter::playlist_request(trimmed) {
                    if let Some(track) = imported_track(&mut hash_file, line_end, trimmed) {
                        raw_url = track;
                    }
                }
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
                            event_id: crate::event_id::content_id(
                                generation,
                                line_start,
                                line_end,
                                &crate::event_id::sha256_hex(&buf),
                            ),
                        });
                        active_idx = Some(idx);
                        active_ts = Some(ts_sec);
                    }
                    handled_url = true;
                }
            }

            if !handled_url {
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

        if options.checkpoint_path.is_some() {
            // Only full lines have been consumed. A trailing incomplete line
            // will still be scanned on the next successful import.
            let completed = (consumed == len).then_some(len);
            match stage_import_checkpoint(
                &mut checkpoints,
                &mut hash_file,
                &source_key,
                &identity_kind,
                &display_path,
                consumed,
                line_num,
                &current_world,
                len,
                completed,
            ) {
                Ok(()) => checkpoints_changed = true,
                Err(err) => warn!("Failed to prepare import checkpoint: {err}"),
            }
        }
    }

    results.reverse();
    Ok(ImportScan {
        candidates: results,
        checkpoints: options
            .checkpoint_path
            .clone()
            .filter(|_| checkpoints_changed)
            .map(|path| (path, checkpoints)),
    })
}

/// Merges imported past-log candidates into `existing` without duplicating
/// entries already captured from the same log line.
///
/// Two dedup keys are checked: the content-addressed `event_id` (the primary
/// key, which makes re-imports idempotent) and the legacy
/// `(source_file, line_number, url)` triple (for entries imported before ids
/// existed, or when the source generation is unknown).
pub fn merge_imported_history<F>(
    existing: &mut Vec<HistoryEntry>,
    candidates: Vec<ImportedCandidate>,
    mut alloc_id: F,
) -> (usize, Vec<(u64, String)>)
where
    F: FnMut() -> u64,
{
    let mut seen_ids: HashSet<String> = existing
        .iter()
        .filter(|e| !e.event_id.is_empty())
        .map(|e| e.event_id.clone())
        .collect();
    let mut seen: HashSet<(String, usize, String)> = existing
        .iter()
        .map(|e| (e.source_file.clone(), e.line_number, e.url.clone()))
        .collect();

    let mut added = Vec::new();
    let mut enrich_targets = Vec::new();

    for c in candidates {
        let key = (c.source_file.clone(), c.line_number, c.url.clone());
        let duplicate = (!c.event_id.is_empty() && seen_ids.contains(&c.event_id))
            || seen.contains(&key);
        if duplicate {
            continue;
        }
        let id = alloc_id();
        // Metadata is fetched for the canonical URL so the same video
        // always gets the same result (§8).
        let canonical = crate::url_normalizer::normalize_url(&c.url).canonical_url;
        enrich_targets.push((id, canonical.clone()));
        let mut entry = HistoryEntry::new(
            id,
            c.url,
            c.source_file,
            c.line_number,
            c.detected_at,
            c.playback_status,
            false,
            c.world_name,
            quick_metadata_hint(&canonical),
        );
        entry.event_id = c.event_id;
        if entry.event_id.is_empty() {
            entry.ensure_event_id();
        }
        seen.insert((
            entry.source_file.clone(),
            entry.line_number,
            entry.url.clone(),
        ));
        seen_ids.insert(entry.event_id.clone());
        added.push(entry);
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
                "2026.12.14 21:10:12 Debug - [iwaSync3] The video has started playing.\n"
            ),
        )
        .unwrap();

        let allowed = vec!["youtube.com".to_string(), "youtu.be".to_string()];
        let candidates = scan_past_logs_with_options(
            &log_dir,
            &ImportScanOptions::new(&allowed, 15),
        )
        .unwrap()
        .candidates;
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
        // The missing content id is backfilled deterministically.
        assert_eq!(e.event_id.len(), 64);
        assert!(e.event_id.chars().all(|c| c.is_ascii_hexdigit()));
        let expected = crate::event_id::legacy_id(
            "output_log_1.txt",
            10,
            "https://youtu.be/g36bSA2LGpg",
            "2026/12/14 20:01:00",
        );
        assert_eq!(e.event_id, expected);
        // Reading again yields the same id (no churn on every load).
        let reloaded = load_history_file(&hist_path).unwrap();
        assert_eq!(reloaded[0].event_id, expected);

        // Saving the migrated entry round-trips the new fields.
        save_history_file(&hist_path, &loaded).unwrap();
        let text = fs::read_to_string(&hist_path).unwrap();
        assert!(text.contains("youtube:g36bSA2LGpg"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_is_idempotent_by_event_id_and_keeps_legacy_entries() {
        let mut existing: Vec<HistoryEntry> = Vec::new();
        let candidate = |id: &str, line: usize, url: &str, detected_at: &str| ImportedCandidate {
            url: url.to_string(),
            source_file: "output_log_1.txt".to_string(),
            line_number: line,
            detected_at: detected_at.to_string(),
            playback_status: "playing".to_string(),
            world_name: Some("World".to_string()),
            event_id: id.to_string(),
        };

        let mut next_id = 1u64;
        let (added, _) = merge_imported_history(
            &mut existing,
            vec![candidate("id-a", 5, "https://youtu.be/aaa", "2026/12/15 10:00:00")],
            || {
                let id = next_id;
                next_id += 1;
                id
            },
        );
        assert_eq!(added, 1);
        assert_eq!(existing[0].event_id, "id-a");

        // The same content id again (even with another timestamp or line)
        // is a duplicate and is skipped.
        let (added, _) = merge_imported_history(
            &mut existing,
            vec![candidate("id-a", 5, "https://youtu.be/aaa", "2026/12/15 10:00:05")],
            || {
                let id = next_id;
                next_id += 1;
                id
            },
        );
        assert_eq!(added, 0);
        assert_eq!(existing.len(), 1);

        // A candidate without an id falls back to the legacy triple.
        let (added, _) = merge_imported_history(
            &mut existing,
            vec![candidate("", 5, "https://youtu.be/aaa", "2026/12/15 10:00:00")],
            || {
                let id = next_id;
                next_id += 1;
                id
            },
        );
        assert_eq!(added, 0);
        // ...while a genuinely new line is added with a backfilled id.
        let (added, _) = merge_imported_history(
            &mut existing,
            vec![candidate("", 6, "https://youtu.be/bbb", "2026/12/15 10:01:00")],
            || {
                let id = next_id;
                next_id += 1;
                id
            },
        );
        assert_eq!(added, 1);
        let new_entry = existing
            .iter()
            .find(|e| e.url == "https://youtu.be/bbb")
            .unwrap();
        assert_eq!(new_entry.event_id.len(), 64);
    }

    #[test]
    fn import_event_ids_match_between_two_scans_of_the_same_file() {
        let dir = temp_dir("import_ids");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(
            &log_path,
            concat!(
                "2026.12.14 20:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/same1'\n",
                "2026.12.14 20:02:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/same2'\n",
            ),
        )
        .unwrap();
        let allowed = vec!["youtube.com".to_string(), "youtu.be".to_string()];
        let options = ImportScanOptions::new(&allowed, 0);
        let first = scan_past_logs_with_options(&log_dir, &options).unwrap().candidates;
        let second = scan_past_logs_with_options(&log_dir, &options).unwrap().candidates;
        assert_eq!(first.len(), 2);
        // Scanning the same bytes again yields identical content ids.
        for (a, b) in first.iter().zip(second.iter()) {
            assert_eq!(a.event_id, b.event_id);
            assert_eq!(a.event_id.len(), 64);
        }
        // Different lines get different ids.
        assert_ne!(first[0].event_id, first[1].event_id);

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
    fn import_filter_never_drops_a_line_the_extractors_use() {
        // Lines the import must look at (URL, world, outcome) plus noise.
        let corpus = [
            "2026.12.14 20:00:00 Debug - [AVProVideo] Opening https://youtu.be/x",
            "2026.12.14 20:00:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/x'",
            "2026.12.14 20:00:00 Debug - [Video Playback] Resolving URL \"https://tver.jp/ep1\"",
            "2026.12.14 20:00:00 Debug - [Behaviour] Entering Room: World",
            "2026.12.14 20:00:00 Debug - [iwaSync3] The video has started playing.",
            "2026.12.14 20:00:00 Error - [AVProVideo] Error: Loading failed.",
            "2026.12.14 20:00:00 Debug - [Video Playback] ERROR: broken",
            "2026.12.14 20:00:00 Debug - yt-dlp NativeProcess.HasExited: process exited with code 1",
            "2026.12.14 20:00:00 Debug - TVManager: Media starting playing.",
            "2026.12.14 20:00:00 Debug - TVManager: Now Playing: x",
            "2026.12.14 20:00:00 Debug - iwaSync3 The video has started playing.",
            "2026.12.14 20:00:00 Debug - Video Error: PlayerError",
            "2026.12.14 20:00:00 Debug - [YamaStream] [1] Video error: 500.",
            "2026.12.14 20:00:00 Debug - There was a `PlayerError` error in the video.",
            "2026.12.14 20:00:00 Debug - Emit event of video error",
            "2026.12.14 20:00:00 Debug - _TvVideoPlayerError",
            "2026.12.14 20:00:00 Debug - [Video Playback] URL 'a' resolved to 'b'",
            "2026.12.14 20:00:00 Debug - [Behaviour] OnPlayerJoined Friend",
            "2026.12.14 20:00:00 Debug - UnityEngine.Debug:Log(Object)",
            "2026.12.14 20:00:00 Debug - just some chatter",
        ];
        let extractor = UrlExtractor::new();
        for line in corpus {
            let interesting = is_import_interesting_line(line.as_bytes());
            let url = extractor.extract(line);
            let outcome = detect_playback_outcome(line);
            let world = extract_entering_room(line);
            if !interesting {
                assert!(url.is_none(), "filtered line carries a URL: {line}");
                assert!(
                    outcome.is_none(),
                    "filtered line carries a playback outcome: {line}"
                );
                assert!(world.is_none(), "filtered line carries a world: {line}");
            }
        }
        // The noise lines really are filtered (the filter does its job).
        assert!(!is_import_interesting_line(
            b"2026.12.14 20:00:00 Debug - just some chatter\n"
        ));
        assert!(!is_import_interesting_line(
            b"2026.12.14 20:00:00 Debug - UnityEngine.Debug:Log(Object)\n"
        ));
        // Multi-line continuations of an interesting line are kept.
        assert!(is_import_interesting_line(
            b"  [AVProVideo] Error: Loading failed.\n"
        ));
    }

    #[test]
    fn import_resumes_from_a_sparse_checkpoint_instead_of_the_start() {
        use crate::import_checkpoint::{ImportCheckpoint, ImportCheckpointStore};
        use crate::log_cursor::boundary_hash_at;

        let dir = temp_dir("cp_resume");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("output_log_2026-12-14_20-00-00.txt");
        let content = concat!(
            "2026.12.14 20:00:00 Debug - [Behaviour] Entering Room: 最初の部屋\n",
            "2026.12.14 20:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/first1'\n",
            "2026.12.14 20:02:00 Debug - chatter line that is not indexed\n",
            "2026.12.14 20:03:00 Debug - another chatter line\n",
            "2026.12.14 20:04:00 Debug - [Behaviour] Entering Room: 次の部屋\n",
            "2026.12.14 20:05:00 Debug - [AVProVideo] Opening https://youtu.be/second2\n",
        );
        fs::write(&log_path, content).unwrap();

        // Checkpoint right after the first URL line (as a sparse save would).
        let file = fs::File::open(&log_path).unwrap();
        let identity = crate::file_identity::identity_of_path(&log_path).unwrap();
        let first_url_end = content
            .find("https://youtu.be/first1")
            .map(|i| content[i..].find('\n').map(|j| i + j + 1).unwrap())
            .unwrap() as u64;
        let checkpoint = ImportCheckpoint {
            source_key: identity.key(),
            identity_kind: identity.kind().to_string(),
            source_path: log_path.display().to_string(),
            offset: first_url_end,
            line_number: 2,
            world_name: Some("最初の部屋".to_string()),
            boundary_hash: boundary_hash_at(&mut file.try_clone().unwrap(), first_url_end).unwrap(),
            scanned_size: content.len() as u64,
            completed_size: None,
            updated_at: None,
        };
        let checkpoint_path = dir.join("import_checkpoints.json");
        let mut store = ImportCheckpointStore::default();
        store.upsert(checkpoint);
        store.save(&checkpoint_path).unwrap();
        drop(file);

        let allowed = vec!["youtube.com".to_string(), "youtu.be".to_string()];
        let options = ImportScanOptions::new(&allowed, 15)
            .with_checkpoints(checkpoint_path.clone());
        let scan = scan_past_logs_with_options(&log_dir, &options).unwrap();
        let candidates = scan.candidates;
        // Only the URL after the checkpoint is scanned again.
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].url, "https://youtu.be/second2");
        assert_eq!(candidates[0].line_number, 6);
        assert_eq!(candidates[0].world_name.as_deref(), Some("次の部屋"));

        // The scan itself must not overwrite previously committed progress.
        let previous = ImportCheckpointStore::load(&checkpoint_path);
        assert_eq!(previous.get(&identity.key()).unwrap().completed_size, None);
        let (path, checkpoints) = scan.checkpoints.unwrap();
        checkpoints.save(&path).unwrap();

        // Once committed, a further import skips the file.
        let saved = ImportCheckpointStore::load(&checkpoint_path);
        assert_eq!(
            saved.get(&identity.key()).unwrap().completed_size,
            Some(content.len() as u64)
        );
        let again = scan_past_logs_with_options(&log_dir, &options).unwrap().candidates;
        assert!(again.is_empty(), "{again:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_picks_up_lines_appended_after_a_completed_scan() {
        let dir = temp_dir("cp_append");
        let log_dir = dir.join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(
            &log_path,
            concat!(
                "2026.12.14 20:01:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/first1'\n",
                "2026.12.14 20:01:05 Debug - [iwaSync3] The video has started playing.\n",
            ),
        )
        .unwrap();

        let checkpoint_path = dir.join("import_checkpoints.json");
        let allowed = vec!["youtube.com".to_string(), "youtu.be".to_string()];
        let options = ImportScanOptions::new(&allowed, 0)
            .with_checkpoints(checkpoint_path.clone());

        let first = scan_past_logs_with_options(&log_dir, &options).unwrap();
        assert_eq!(first.candidates.len(), 1);
        assert_eq!(first.candidates[0].playback_status, "playing");
        assert!(!checkpoint_path.is_file());
        let (path, checkpoints) = first.checkpoints.unwrap();
        checkpoints.save(&path).unwrap();
        assert!(checkpoint_path.is_file());

        // Second import: the unchanged file is skipped entirely.
        let second = scan_past_logs_with_options(&log_dir, &options).unwrap().candidates;
        assert!(second.is_empty(), "{second:?}");

        // A line appended later is picked up from the checkpoint.
        let mut f = fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        use std::io::Write;
        f.write_all(
            b"2026.12.14 20:05:00 Debug - [Video Playback] Attempting to resolve URL 'https://youtu.be/second2'\n",
        )
        .unwrap();
        drop(f);

        let third = scan_past_logs_with_options(&log_dir, &options).unwrap().candidates;
        assert_eq!(third.len(), 1, "{third:?}");
        assert_eq!(third[0].url, "https://youtu.be/second2");
        assert_eq!(third[0].line_number, 3);

        let _ = fs::remove_dir_all(&dir);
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
        let candidates = scan_past_logs_with_options(
            &log_dir,
            &ImportScanOptions::new(&allowed, 15),
        )
        .unwrap()
        .candidates;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "https://youtu.be/g36bSA2LGpg");

        let _ = fs::remove_dir_all(&dir);
    }
}
