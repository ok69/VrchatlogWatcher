use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use tracing::{debug, info, warn};

use crate::file_identity::{identity_of_path, path_key, FileIdentity};
use crate::log_cursor::{
    boundary_hash, boundary_hash_at, CursorStore, SourceCursor,
};
use crate::history_store::parse_vrchat_timestamp;
use crate::time_utils::now_local_label;

/// Catch-up window: events whose own log timestamp is older than this are
/// not reprocessed on resume (the same five-minute window used when a
/// rejected domain is reprocessed).
pub const CATCH_UP_MAX_AGE_SECS: i64 = 300;

/// Upper bound on the bytes read from the beginning of a source that has no
/// cursor of its own (e.g. the log directory was changed, or VRChat rotated
/// the log while the tool was stopped). Beyond this the watcher falls back
/// to the end-of-file baseline instead of crawling a huge historical log in
/// the live thread; "過去ログから履歴を作成" is the tool for that.
pub const CATCH_UP_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// How long a fully read but still unconfirmed event is held while waiting
/// for a possible continuation line. A VRChat event ends at the next
/// timestamped header; when the file goes quiet (no new bytes for this
/// long) the tail is confirmed so a URL is not delayed indefinitely.
pub const PENDING_CONFIRM_IDLE: Duration = Duration::from_millis(400);

/// A single complete log line emitted by the watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub source_file: String,
    pub line_number: usize,
    pub content: String,
    /// Byte offset of the first byte of the line in the log file.
    pub start_offset: u64,
    /// Byte offset just past the line (including its newline).
    pub end_offset: u64,
    /// SHA-256 of the raw bytes of the line (including the newline). Used as
    /// part of the content-addressed history id, so the decoded `content`
    /// (which is lossy for invalid UTF-8) is never hashed.
    pub raw_hash: String,
    /// True when the line was written while the tool was not watching
    /// (resume catch-up): it may go into history, but must never open a
    /// browser tab or trigger auto-mute on its own.
    pub catch_up: bool,
}

/// A confirmed log event: one timestamped header plus the continuation lines
/// that follow it (stack traces, wrapped output, ...), up to the next header.
///
/// An event is only emitted once it is confirmed — by the next header, by a
/// flush (file switch / caller request), or by [`PENDING_CONFIRM_IDLE`]
/// elapsing without new bytes. Until then the region is a pending tail and
/// is not used for URL extraction or mute decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEvent {
    pub source_file: String,
    /// Generation of the source this event belongs to (bumped on truncation
    /// or replacement).
    pub generation: u64,
    /// Byte offset of the first byte of the event.
    pub start_offset: u64,
    /// Byte offset just past the last line of the event.
    pub end_offset: u64,
    /// True when the event was written while the tool was not watching.
    pub catch_up: bool,
    pub lines: Vec<LogLine>,
}

impl LogEvent {
    /// Line number of the header (first line of the event).
    pub fn first_line_number(&self) -> usize {
        self.lines.first().map(|l| l.line_number).unwrap_or(0)
    }

    /// The event text with newlines between lines.
    #[allow(dead_code)] // used by the content-addressed event id
    pub fn content(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Opens a file in read-only mode with shared read/write/delete permissions so
/// VRChat's log writer is never blocked.
pub fn open_shared_read(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) | FILE_SHARE_DELETE (4)
        opts.share_mode(0x1 | 0x2 | 0x4);
    }

    opts.open(path)
}

/// Returns `true` if `name` matches `output_log_*.txt`.
pub fn is_vrchat_log_filename(name: &str) -> bool {
    name.starts_with("output_log_") && name.ends_with(".txt")
}

/// Finds the latest `output_log_*.txt` file in `log_dir` by modified timestamp
/// (breaking ties by filename lexicographical order).
pub fn find_latest_log_file(log_dir: &Path) -> io::Result<Option<(PathBuf, SystemTime)>> {
    let entries = match fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };

    let mut best: Option<(SystemTime, String, PathBuf)> = None;

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                debug!("Skipping unreadable directory entry: {err}");
                continue;
            }
        };

        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        if !is_vrchat_log_filename(&file_name) {
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) if m.is_file() => m,
            _ => continue,
        };

        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let is_newer = match &best {
            None => true,
            Some((best_time, best_name, _)) => {
                modified > *best_time || (modified == *best_time && file_name > *best_name)
            }
        };

        if is_newer {
            best = Some((modified, file_name, path));
        }
    }

    Ok(best.map(|(mtime, _, path)| (path, mtime)))
}

/// Counts newline bytes in a file from the start and leaves the reader at
/// `end_pos` (end of file when called without an explicit end).
fn count_lines_until(file: &mut File, end_pos: u64) -> io::Result<usize> {
    file.seek(SeekFrom::Start(0))?;
    let mut lines = 0usize;
    let mut total = 0u64;
    let mut buf = [0u8; 8192];

    while total < end_pos {
        let want = (end_pos - total).min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        lines += buf[..n].iter().filter(|&&b| b == b'\n').count();
        total += n as u64;
    }

    file.seek(SeekFrom::Start(end_pos))?;
    Ok(lines)
}

/// How the source was discovered, which decides the startup baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    /// Initial open at startup: an unseen old log is baselined at EOF.
    Startup,
    /// A new log file appeared while the tool was running: its existing
    /// content is fresh, so it is read from the start as live data.
    Running,
    /// The path now holds a different file (OS identity changed): a new
    /// source whose existing content is treated as catch-up.
    Replaced,
}

/// State of the log file currently being followed.
struct ActiveSource {
    key: String,
    /// OS file identity, when the platform provided one.
    identity: Option<FileIdentity>,
    /// `windows` / `unix` / `path` (fallback), persisted for diagnostics.
    identity_kind: String,
    path: PathBuf,
    name: String,
    reader: BufReader<File>,
    generation: u64,
    /// Resume point: end of the last confirmed event.
    committed_offset: u64,
    /// End of the complete lines read so far. The region between
    /// `committed_offset` and `read_offset` is the pending tail.
    read_offset: u64,
    line_number: u64,
    /// File length observed when this source was opened.
    snapshot_end_byte: u64,
    /// Events that start before this offset belong to the catch-up region.
    catch_up_boundary: u64,
    /// Hash of the bytes ending at `committed_offset`.
    boundary_hash: String,
    /// Complete lines of the event being assembled (pending tail).
    pending: Vec<LogLine>,
    /// Byte offset where the pending event starts.
    pending_start_offset: u64,
    /// Whether the pending event began with a timestamped header (only then
    /// may non-timestamped lines be continuations of it).
    pending_starts_with_header: bool,
    /// When the pending event last received a line (idle confirmation).
    pending_last_growth: Option<Instant>,
}

impl ActiveSource {
    fn display_name(path: &Path) -> String {
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string())
    }
}

/// Stateful VRChat log tailer supporting persistent resume, startup
/// catch-up (history only), new log switching, incomplete-line rollback,
/// UTF-8 lossy decoding, and deletion recovery.
pub struct LogWatcher {
    log_dir: PathBuf,
    startup_time: SystemTime,
    cursors: CursorStore,
    cursor_path: Option<PathBuf>,
    catch_up_enabled: bool,
    current: Option<ActiveSource>,
}

impl LogWatcher {
    /// In-memory watcher (no cursor persistence) with catch-up enabled.
    #[cfg(test)]
    pub fn new(log_dir: PathBuf) -> Self {
        Self {
            log_dir,
            startup_time: SystemTime::now(),
            cursors: CursorStore::default(),
            cursor_path: None,
            catch_up_enabled: true,
            current: None,
        }
    }

    /// Watcher that resumes from (and persists) `cursors` at `cursor_path`.
    pub fn with_cursor_store(
        log_dir: PathBuf,
        cursors: CursorStore,
        cursor_path: Option<PathBuf>,
        catch_up_enabled: bool,
    ) -> Self {
        Self {
            log_dir,
            startup_time: SystemTime::now(),
            cursors,
            cursor_path,
            catch_up_enabled,
            current: None,
        }
    }

    /// Turns resume catch-up on/off (live config reload).
    pub fn set_catch_up_enabled(&mut self, enabled: bool) {
        self.catch_up_enabled = enabled;
    }

    /// Switches the watched directory (live config reload). The committed
    /// cursors are kept, so a directory switch never loses positions.
    pub fn set_log_dir(&mut self, log_dir: PathBuf) {
        self.log_dir = log_dir;
        self.current = None;
    }

    /// Cursor table as currently held (tests/diagnostics).
    #[cfg(test)]
    pub fn cursors(&self) -> &CursorStore {
        &self.cursors
    }

    /// Performs the initial log file selection. A known source resumes from
    /// its committed offset (catch-up); only a first-ever run on an old log
    /// still baselines at EOF.
    pub fn initialize(&mut self) {
        match find_latest_log_file(&self.log_dir) {
            Ok(Some((path, mtime))) => {
                if let Err(err) = self.open_source(path.clone(), mtime, OpenMode::Startup) {
                    warn!("Failed to open initial log file {}: {err}", path.display());
                }
            }
            Ok(None) => {
                info!(
                    "No VRChat log files found yet in {}. Waiting for new log file...",
                    self.log_dir.display()
                );
            }
            Err(err) => {
                warn!(
                    "Failed to scan log directory {}: {err}",
                    self.log_dir.display()
                );
            }
        }
    }

    /// Checks whether a newer `output_log_*.txt` exists and switches to it
    /// from `SeekFrom::Start(0)`. Also recovers if no file is currently open.
    pub fn check_for_newer_file(&mut self) -> Vec<LogEvent> {
        let mut drained = Vec::new();

        let latest = match find_latest_log_file(&self.log_dir) {
            Ok(Some(found)) => found,
            Ok(None) => return drained,
            Err(err) => {
                warn!(
                    "Error scanning log directory {}: {err}",
                    self.log_dir.display()
                );
                return drained;
            }
        };

        let (latest_path, latest_mtime) = latest;

        // 1. Identity change at the same path: a different file now sits
        //    where the watched log was, so it is a new source (not a new
        //    generation of the old one).
        if let Some((path, known)) = self
            .current
            .as_ref()
            .map(|s| (s.path.clone(), s.identity))
        {
            if let Some(known) = known {
                if let Some(observed) = identity_of_path(&path) {
                    if observed != known {
                        warn!(
                            "Log file {} now has a different OS identity; treating it as a new source",
                            path.display()
                        );
                        let mut drained = self.poll_events();
                        drained.extend(self.flush_pending());
                        let mtime = fs::metadata(&path)
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        if let Err(err) = self.open_source(path.clone(), mtime, OpenMode::Replaced)
                        {
                            warn!(
                                "Failed to reopen replaced log file {}: {err}",
                                path.display()
                            );
                            self.enter_standby();
                        }
                        return drained;
                    }
                }
            }
        }

        // 2. A periodic guard for a rewritten file that kept its length
        //    (truncation is caught by the length check in `poll_events`).
        if self.current.is_some() && !self.verify_boundary() {
            warn!(
                "Log file {} was rewritten in place (boundary hash mismatch); reading it again as a new generation",
                self.current
                    .as_ref()
                    .map(|s| s.path.display().to_string())
                    .unwrap_or_default()
            );
            self.restart_generation("boundary changed");
        }

        // 3. Follow a newer file, or recover after deletion.
        match self.current.as_ref().map(|s| s.path.clone()) {
            None => {
                // Recovery (file deleted, or nothing found at startup).
                let mode = OpenMode::Startup;
                if let Err(err) = self.open_source(latest_path.clone(), latest_mtime, mode) {
                    warn!(
                        "Failed to open recovered log file {}: {err}",
                        latest_path.display()
                    );
                }
            }
            Some(cur_path) if cur_path != latest_path => {
                let cur_name = ActiveSource::display_name(&cur_path);
                let new_name = ActiveSource::display_name(&latest_path);
                let cur_known_mtime = self.current_mtime();
                let is_newer = match cur_known_mtime {
                    Some(cur) => {
                        latest_mtime > cur || (latest_mtime == cur && new_name > cur_name)
                    }
                    None => true,
                };

                if is_newer {
                    // Drain any complete lines left in the previous file
                    // (including its pending tail) before switching, and
                    // persist its final cursor.
                    drained = self.poll_events();
                    drained.extend(self.flush_pending());
                    info!(
                        "Switching log target to newer file: {} (from {})",
                        latest_path.display(),
                        cur_path.display()
                    );
                    if let Err(err) = self.open_source(latest_path.clone(), latest_mtime, OpenMode::Running) {
                        warn!(
                            "Failed to switch to new log file {}: {err}",
                            latest_path.display()
                        );
                        self.enter_standby();
                    }
                }
            }
            Some(_) => {}
        }

        drained
    }

    /// Modified time of the currently watched file (from its cursor/metadata).
    fn current_mtime(&self) -> Option<SystemTime> {
        let path = self.current.as_ref()?.path.clone();
        fs::metadata(&path).ok()?.modified().ok()
    }

    fn open_source(
        &mut self,
        path: PathBuf,
        mtime: SystemTime,
        mode: OpenMode,
    ) -> io::Result<()> {
        let mut file = open_shared_read(&path)?;
        let len = file.metadata()?.len();
        // Identity first: the cursor key must not depend on the path alone.
        let identity = FileIdentity::of_file(&file);
        let key = match identity {
            Some(id) => id.key(),
            None => {
                warn!(
                    "Could not determine the OS identity of {}; falling back to a path-based source key",
                    path.display()
                );
                path_key(&path)
            }
        };
        let identity_kind = identity.map(|id| id.kind()).unwrap_or("path").to_string();
        let name = ActiveSource::display_name(&path);

        let mut generation = 1u64;
        let mut start = 0u64;
        let mut line_number = 0u64;
        let mut catch_up_boundary = 0u64;
        let mut resumed = false;
        let had_cursor = self.cursors.get(&key).is_some();

        if let Some(cursor) = self.cursors.get(&key).cloned() {
            generation = cursor.generation.max(1);
            let offset_ok = cursor.committed_offset <= len
                && boundary_hash_at(&mut file, cursor.committed_offset)? == cursor.boundary_hash;
            if offset_ok {
                start = cursor.committed_offset;
                line_number = cursor.line_number;
                resumed = true;
            } else {
                // Same source, different content: a new generation starts
                // from the beginning (history-only for the bytes already
                // present, so no stale URL is opened).
                generation += 1;
                warn!(
                    "Log source {} changed (truncated or replaced); starting generation {} from the beginning",
                    path.display(),
                    generation
                );
            }
        }

        if resumed {
            if self.catch_up_enabled {
                catch_up_boundary = len;
                if start < len {
                    info!(
                        "Resuming log file {} at offset {start} ({} bytes to catch up, history only)",
                        path.display(),
                        len - start
                    );
                }
            } else if start < len {
                info!(
                    "Resume catch-up disabled; skipping {} bytes of {} written while stopped",
                    len - start,
                    path.display()
                );
                start = len;
                line_number = count_lines_until(&mut file, start)? as u64;
                catch_up_boundary = len;
            } else {
                catch_up_boundary = len;
            }
        } else if start == 0 {
            // No usable cursor: decide how much of the existing content is
            // old data (catch-up) versus fresh data (live).
            match mode {
                OpenMode::Startup => {
                    if had_cursor {
                        // The file was truncated or replaced: its content is
                        // a new generation whose existing bytes are treated
                        // as catch-up so no stale URL is opened.
                        catch_up_boundary = len;
                    } else if mtime >= self.startup_time {
                        // A log created after we started is entirely live.
                        catch_up_boundary = 0;
                    } else if self.catch_up_enabled
                        && !self.cursors.is_empty()
                        && len <= CATCH_UP_MAX_BYTES
                    {
                        // Earlier runs watched logs, so this source is a
                        // rotation while stopped: read the gap as catch-up.
                        catch_up_boundary = len;
                        info!(
                            "No cursor for {}; reading {len} bytes from the start as catch-up",
                            path.display()
                        );
                    } else {
                        start = len;
                        line_number = count_lines_until(&mut file, start)? as u64;
                        catch_up_boundary = len;
                    }
                }
                OpenMode::Running => {
                    if had_cursor {
                        catch_up_boundary = len;
                    } else {
                        // A freshly created log: everything already written
                        // is live data (VRChat just produced it).
                        catch_up_boundary = 0;
                    }
                }
                OpenMode::Replaced => {
                    // A different file now sits at the old path. Its
                    // content predates this open, so it is catch-up only.
                    catch_up_boundary = len;
                }
            }
        }

        file.seek(SeekFrom::Start(start))?;
        let hash = boundary_hash_at(&mut file, start)?;

        info!(
            "Watching log file: {} (start_offset={}, start_line={}, generation={}, mode={}, catch_up={})",
            path.display(),
            start,
            line_number,
            generation,
            if start == 0 { "SEEK_SET" } else { "RESUME" },
            if catch_up_boundary > start { "pending" } else { "none" }
        );

        self.current = Some(ActiveSource {
            key,
            identity,
            identity_kind,
            path,
            name,
            reader: BufReader::new(file),
            generation,
            committed_offset: start,
            read_offset: start,
            line_number,
            snapshot_end_byte: len,
            catch_up_boundary,
            boundary_hash: hash,
            pending: Vec::new(),
            pending_start_offset: start,
            pending_starts_with_header: false,
            pending_last_growth: None,
        });
        self.persist_cursor();
        Ok(())
    }

    /// Reads newly appended complete lines and returns the events they
    /// confirmed. The last event is held back as a pending tail until the
    /// next header arrives, the file goes quiet for
    /// [`PENDING_CONFIRM_IDLE`], or [`LogWatcher::flush_pending`] is called.
    pub fn poll_events(&mut self) -> Vec<LogEvent> {
        let Some(path) = self.current.as_ref().map(|s| s.path.clone()) else {
            return Vec::new();
        };

        // Detect deletion/move and truncation via path metadata.
        let len = match fs::metadata(&path) {
            Ok(meta) => meta.len(),
            Err(err) => {
                warn!(
                    "Watched log file {} became unavailable ({err}); entering recovery standby",
                    path.display()
                );
                self.enter_standby();
                return Vec::new();
            }
        };

        let read_offset = self.current.as_ref().map(|s| s.read_offset).unwrap_or(0);
        if len < read_offset {
            warn!(
                "Log file {} shrank ({} < {}), starting a new generation from the start",
                path.display(),
                len,
                read_offset
            );
            self.restart_generation("file shrank");
        }

        let mut events = Vec::new();
        let Some(src) = self.current.as_mut() else {
            return events;
        };

        let committed_before = src.committed_offset;
        let read = Self::read_and_frame(src, &mut events);
        let read_advanced = match read {
            Ok(advanced) => advanced,
            Err(err) => {
                warn!(
                    "Error reading log file {} ({err}); entering recovery standby",
                    path.display()
                );
                self.enter_standby();
                return Vec::new();
            }
        };

        // A quiet file confirms its tail: the event is complete as far as
        // the writer is concerned. This keeps URL detection responsive when
        // a video URL happens to be the last line for a while.
        if let Some(src) = self.current.as_mut() {
            let idle = src
                .pending_last_growth
                .map(|at| at.elapsed() >= PENDING_CONFIRM_IDLE)
                .unwrap_or(false);
            if !src.pending.is_empty() && idle {
                events.push(Self::confirm_pending(src));
            }
        }

        if read_advanced || !events.is_empty() {
            // Refresh the boundary hash when the committed offset moved and
            // persist the cursor before returning the events, so a crash
            // resumes from the last confirmed event (`committed_offset`),
            // not from the pending tail (`read_offset`).
            if let Some(src) = self.current.as_mut() {
                if src.committed_offset != committed_before {
                    match boundary_hash_at(src.reader.get_mut(), src.committed_offset) {
                        Ok(hash) => src.boundary_hash = hash,
                        Err(err) => debug!("Failed to hash log boundary: {err}"),
                    }
                }
            }
            self.persist_cursor();
        }

        events
    }

    /// Confirms and returns the pending tail immediately (file switch,
    /// explicit flush, or tests).
    pub fn flush_pending(&mut self) -> Vec<LogEvent> {
        let mut events = Vec::new();
        if let Some(src) = self.current.as_mut() {
            if !src.pending.is_empty() {
                events.push(Self::confirm_pending(src));
            }
        }
        if !events.is_empty() {
            if let Some(src) = self.current.as_mut() {
                match boundary_hash_at(src.reader.get_mut(), src.committed_offset) {
                    Ok(hash) => src.boundary_hash = hash,
                    Err(err) => debug!("Failed to hash log boundary: {err}"),
                }
            }
            self.persist_cursor();
        }
        events
    }

    /// Reads complete lines, frames them into events, and advances the
    /// offsets. A trailing line without a newline stays unread (the reader
    /// re-reads it from `read_offset`), so an incomplete line — and the
    /// whole event it belongs to — is never emitted early.
    fn read_and_frame(src: &mut ActiveSource, events: &mut Vec<LogEvent>) -> io::Result<bool> {
        src.reader.seek(SeekFrom::Start(src.read_offset))?;
        let mut buf = Vec::new();
        let mut read_any = false;

        loop {
            buf.clear();
            let n = src.reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            if !buf.ends_with(b"\n") {
                // Incomplete line being written; defer the whole tail.
                break;
            }

            let line_start = src.read_offset;
            let line_end = line_start + n as u64;
            let raw_hash = crate::event_id::sha256_hex(&buf);
            let decoded = String::from_utf8_lossy(&buf);
            let content = decoded.trim_end_matches(['\r', '\n']).to_string();
            let is_header = parse_vrchat_timestamp(&content).is_some();

            // A timestamped line always opens a new event. A line without a
            // timestamp continues the pending event only when that event
            // began with a header (stack traces, wrapped output); otherwise
            // (logs without timestamps) each line is an event of its own.
            let starts_new = src.pending.is_empty() || is_header || !src.pending_starts_with_header;
            if starts_new && !src.pending.is_empty() {
                events.push(Self::confirm_pending(src));
            }

            if src.pending.is_empty() {
                src.pending_start_offset = line_start;
                src.pending_starts_with_header = is_header;
            }

            src.read_offset = line_end;
            src.line_number += 1;
            src.pending.push(LogLine {
                source_file: src.name.clone(),
                line_number: src.line_number as usize,
                content,
                start_offset: line_start,
                end_offset: line_end,
                raw_hash,
                catch_up: src.pending_start_offset < src.catch_up_boundary,
            });
            src.pending_last_growth = Some(Instant::now());
            read_any = true;
        }

        Ok(read_any)
    }

    /// Turns the pending tail into a confirmed event and moves the committed
    /// offset to its end. The pending region is never reused.
    fn confirm_pending(src: &mut ActiveSource) -> LogEvent {
        let lines = std::mem::take(&mut src.pending);
        let start_offset = src.pending_start_offset;
        let end_offset = src.read_offset;
        let event = LogEvent {
            source_file: src.name.clone(),
            generation: src.generation,
            start_offset,
            end_offset,
            catch_up: start_offset < src.catch_up_boundary,
            lines,
        };
        src.committed_offset = end_offset;
        src.pending_start_offset = end_offset;
        src.pending_starts_with_header = false;
        src.pending_last_growth = None;
        event
    }

    /// Re-reads the source from the start as a new generation. The bytes
    /// already present are treated as catch-up (history only) so a replaced
    /// log cannot replay an old URL into the browser.
    fn restart_generation(&mut self, reason: &str) {
        let Some(src) = self.current.as_mut() else {
            return;
        };
        src.generation = src.generation.saturating_add(1);
        src.committed_offset = 0;
        src.read_offset = 0;
        src.line_number = 0;
        src.boundary_hash = boundary_hash(&[]);
        // Data buffered for the previous content is not part of the new
        // generation; re-read everything from the start instead.
        src.pending.clear();
        src.pending_start_offset = 0;
        src.pending_starts_with_header = false;
        src.pending_last_growth = None;
        match src.reader.get_mut().metadata() {
            Ok(meta) => {
                src.snapshot_end_byte = meta.len();
                src.catch_up_boundary = meta.len();
            }
            Err(_) => {
                src.snapshot_end_byte = 0;
                src.catch_up_boundary = 0;
            }
        }
        if let Err(err) = src.reader.seek(SeekFrom::Start(0)) {
            warn!("Failed to seek after {reason}: {err}");
        }
        info!(
            "Log source {} restarted as generation {} ({reason})",
            src.path.display(),
            src.generation
        );
        self.persist_cursor();
    }

    /// Verifies the stored boundary hash against the file on disk.
    fn verify_boundary(&mut self) -> bool {
        let Some(src) = self.current.as_mut() else {
            return true;
        };
        match boundary_hash_at(src.reader.get_mut(), src.committed_offset) {
            Ok(hash) => hash == src.boundary_hash,
            Err(err) => {
                debug!(
                    "Failed to verify log boundary for {}: {err}",
                    src.path.display()
                );
                true
            }
        }
    }

    /// Writes the current committed position to the cursor table/file.
    fn persist_cursor(&mut self) {
        let cursor = match self.current.as_ref() {
            Some(src) => SourceCursor {
                source_key: src.key.clone(),
                identity_kind: src.identity_kind.clone(),
                source_path: src.path.display().to_string(),
                generation: src.generation,
                read_offset: src.read_offset,
                committed_offset: src.committed_offset,
                boundary_hash: src.boundary_hash.clone(),
                snapshot_end_byte: src.snapshot_end_byte,
                line_number: src.line_number,
                updated_at: Some(now_local_label()),
            },
            None => return,
        };
        self.cursors.upsert(cursor);
        if let Some(path) = self.cursor_path.clone() {
            if let Err(err) = self.cursors.save(&path) {
                warn!("Failed to save log cursors {}: {err}", path.display());
            }
        }
    }

    fn enter_standby(&mut self) {
        self.current = None;
    }

    #[cfg(test)]
    pub fn current_file(&self) -> Option<&Path> {
        self.current.as_ref().map(|s| s.path.as_path())
    }

    #[cfg(test)]
    pub fn current_generation(&self) -> Option<u64> {
        self.current.as_ref().map(|s| s.generation)
    }
}

/// Stable key for a log source: the OS file identity when available, else
/// a canonical path (with a warning). Kept as a thin wrapper so tests can
/// build the same key the watcher uses.
#[cfg(test)]
fn source_key(path: &Path) -> String {
    match open_shared_read(path) {
        Ok(file) => crate::file_identity::source_key_for_file(&file, path),
        Err(_) => path_key(path),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::log_cursor::CursorStore;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_url_relay_log_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn append(path: &Path, text: &str) {
        let mut f = OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
        f.flush().unwrap();
    }

    /// Polls and confirms the tail, as a caller that must not wait for the
    /// idle timeout would (file switch, shutdown, tests).
    fn poll_all(watcher: &mut LogWatcher) -> Vec<LogEvent> {
        let mut events = watcher.poll_events();
        events.extend(watcher.flush_pending());
        events
    }

    fn contents(events: &[LogEvent]) -> Vec<String> {
        events
            .iter()
            .flat_map(|e| e.lines.iter().map(|l| l.content.clone()))
            .collect()
    }

    #[test]
    fn startup_seeks_to_end_and_handles_partial_and_invalid_utf8_lines() {
        let dir = temp_dir("partial_utf8");
        let log_path = dir.join("output_log_2026-12-14_20-00-00.txt");

        fs::write(
            &log_path,
            "[AVProVideo] Opening https://youtube.com/watch?v=old\n",
        )
        .unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();

        // Historical line must not be emitted
        assert!(poll_all(&mut watcher).is_empty());

        // Write partial line without trailing newline
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"[AVProVideo] Opening https://youtu.be/")
            .unwrap();
        f.flush().unwrap();

        assert!(poll_all(&mut watcher).is_empty());

        // Complete the line plus another line containing invalid UTF-8 bytes
        f.write_all(b"new123\n").unwrap();
        f.write_all(b"prefix \xFF\xFE [Video Playback] Resolving URL 'https://tver.jp/ep1'\n")
            .unwrap();
        f.flush().unwrap();

        let events = poll_all(&mut watcher);
        let lines = contents(&events);
        assert_eq!(lines.len(), 2);
        assert_eq!(events[0].lines[0].line_number, 2);
        assert_eq!(lines[0], "[AVProVideo] Opening https://youtu.be/new123");
        assert_eq!(events[1].lines[0].line_number, 3);
        assert!(lines[1].contains("https://tver.jp/ep1"));
        assert!(lines[1].contains('\u{FFFD}'));
        // Live events are not catch-up.
        assert!(events.iter().all(|e| !e.catch_up));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_carry_contiguous_byte_ranges_and_stable_raw_hashes() {
        let dir = temp_dir("offsets");
        let log_path = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        let first = "2026.12.14 20:01:00 Debug - [AVProVideo] Opening https://youtu.be/one\n";
        let second = "  continuation line\n";
        append(&log_path, &format!("{first}{second}"));

        let events = poll_all(&mut watcher);
        let lines: Vec<&LogLine> = events.iter().flat_map(|e| e.lines.iter()).collect();
        assert_eq!(lines.len(), 2);
        // Ranges are contiguous and cover the raw bytes exactly.
        assert_eq!(lines[0].start_offset, 10);
        assert_eq!(lines[0].end_offset, 10 + first.len() as u64);
        assert_eq!(lines[1].start_offset, lines[0].end_offset);
        assert_eq!(lines[1].end_offset, lines[1].start_offset + second.len() as u64);
        // The raw hash is the SHA-256 of the original bytes (newline
        // included), which is what the content id is built from.
        assert_eq!(lines[0].raw_hash, crate::event_id::sha256_hex(first.as_bytes()));
        assert_ne!(lines[0].raw_hash, lines[1].raw_hash);
        assert_eq!(lines[1].raw_hash, crate::event_id::sha256_hex(second.as_bytes()));

        // The same bytes in the same generation give the same content id.
        let id = crate::event_id::content_id(
            events[0].generation,
            lines[0].start_offset,
            lines[0].end_offset,
            &lines[0].raw_hash,
        );
        let again = crate::event_id::content_id(
            events[0].generation,
            lines[0].start_offset,
            lines[0].end_offset,
            &crate::event_id::sha256_hex(first.as_bytes()),
        );
        assert_eq!(id, again);
        assert_eq!(id.len(), 64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn headerless_lines_form_separate_events() {
        let dir = temp_dir("headerless");
        let log_path = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        append(
            &log_path,
            "[AVProVideo] Opening https://youtu.be/one\nsecond line\n",
        );

        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].lines.len(), 1);
        assert_eq!(events[1].lines.len(), 1);
        assert_eq!(events[0].lines[0].content, "[AVProVideo] Opening https://youtu.be/one");
        assert_eq!(events[1].lines[0].content, "second line");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn continuation_lines_belong_to_the_header_event_until_the_next_header() {
        let dir = temp_dir("multiline");
        let log_path = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        append(
            &log_path,
            concat!(
                "2026.12.14 20:01:00 Debug - [Behaviour] Exception caught:\n",
                "  at VRC.SDKBase.Utility.Instantiate() [0x00000]\n",
                "  [AVProVideo] Error: Loading failed. File not found\n",
            ),
        );

        // Nothing is confirmed yet: the event may still be growing.
        assert!(watcher.poll_events().is_empty());

        append(
            &log_path,
            "2026.12.14 20:01:05 Debug - [Behaviour] Entering Room: Next World\n",
        );
        let events = watcher.poll_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].lines.len(), 3);
        assert_eq!(events[0].first_line_number(), 2);
        assert!(events[0].lines[2].content.contains("Loading failed"));
        // The whole event is one unit with one byte range.
        assert!(events[0].end_offset > events[0].start_offset);

        // The second header is still pending, and becomes an event on flush.
        let tail = watcher.flush_pending();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].first_line_number(), 5);
        assert!(tail[0].lines[0].content.contains("Next World"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_multiline_event_is_rolled_back_as_a_whole() {
        let dir = temp_dir("multiline_partial");
        let log_path = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        let header = "2026.12.14 20:01:00 Debug - [Behaviour] Exception caught:";
        append(&log_path, &format!("{header}\n  partial con"));

        // The complete header line is not used while its event is partial.
        assert!(watcher.poll_events().is_empty());
        let cursor = watcher.cursors().get(&source_key(&log_path)).unwrap();
        // The committed offset stops before the incomplete event, while the
        // complete header line has been read.
        assert_eq!(cursor.committed_offset, 10);
        assert_eq!(cursor.read_offset, 10 + header.len() as u64 + 1);

        append(&log_path, "tinuation\n");
        assert!(watcher.poll_events().is_empty());
        let events = watcher.flush_pending();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].lines.len(), 2);
        assert_eq!(events[0].lines[1].content, "  partial continuation");
        assert_eq!(events[0].first_line_number(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_file_confirms_the_pending_tail_after_the_idle_grace() {
        let dir = temp_dir("idle");
        let log_path = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log_path, "boot line\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        append(
            &log_path,
            "2026.12.14 20:01:00 Debug - [AVProVideo] Opening https://youtu.be/tail\n",
        );
        // Immediately after writing, the event is still pending.
        assert!(watcher.poll_events().is_empty());

        std::thread::sleep(PENDING_CONFIRM_IDLE + Duration::from_millis(100));
        let events = watcher.poll_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].lines.len(), 1);
        assert!(events[0].lines[0].content.contains("https://youtu.be/tail"));
        // The committed offset now covers the confirmed event.
        let cursor = watcher.cursors().get(&source_key(&log_path)).unwrap();
        assert_eq!(cursor.committed_offset, fs::metadata(&log_path).unwrap().len());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switches_to_newer_log_file_from_start_and_recovers_after_deletion() {
        let dir = temp_dir("switch_recover");
        let log1 = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log1, "line1\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        assert_eq!(watcher.current_file(), Some(log1.as_path()));

        // Sleep briefly so filesystem mtime advances reliably
        std::thread::sleep(std::time::Duration::from_millis(30));

        let log2 = dir.join("output_log_2026-12-14_20-05-00.txt");
        fs::write(&log2, "[AVProVideo] Opening https://youtu.be/fresh\n").unwrap();

        let drained = watcher.check_for_newer_file();
        assert!(drained.is_empty());
        assert_eq!(watcher.current_file(), Some(log2.as_path()));

        let new_events = poll_all(&mut watcher);
        assert_eq!(new_events.len(), 1);
        assert_eq!(
            new_events[0].source_file,
            "output_log_2026-12-14_20-05-00.txt"
        );
        assert_eq!(new_events[0].first_line_number(), 1);

        // Delete active log file -> enters standby without panicking
        fs::remove_file(&log2).unwrap();
        assert!(watcher.poll_events().is_empty());
        assert_eq!(watcher.current_file(), None);

        // New file created later -> recovers automatically
        std::thread::sleep(std::time::Duration::from_millis(30));
        let log3 = dir.join("output_log_2026-12-14_20-10-00.txt");
        fs::write(&log3, "[AVProVideo] Opening https://youtu.be/recovered\n").unwrap();

        watcher.check_for_newer_file();
        assert_eq!(watcher.current_file(), Some(log3.as_path()));
        let recovered = poll_all(&mut watcher);
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            contents(&recovered),
            vec!["[AVProVideo] Opening https://youtu.be/recovered"]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_files_confirms_the_previous_file_pending_tail() {
        let dir = temp_dir("switch_pending");
        let log1 = dir.join("output_log_2026-12-14_20-00-00.txt");
        fs::write(&log1, "line1\n").unwrap();

        let mut watcher = LogWatcher::new(dir.clone());
        watcher.initialize();
        append(
            &log1,
            "2026.12.14 20:00:30 Debug - [AVProVideo] Opening https://youtu.be/last\n",
        );
        // Held as pending; a file switch must not lose it.
        assert!(watcher.poll_events().is_empty());

        std::thread::sleep(std::time::Duration::from_millis(30));
        let log2 = dir.join("output_log_2026-12-14_20-05-00.txt");
        fs::write(&log2, "line1\n").unwrap();
        let drained = watcher.check_for_newer_file();
        assert_eq!(drained.len(), 1);
        assert!(drained[0].lines[0].content.contains("https://youtu.be/last"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumes_from_committed_cursor_and_marks_missed_events_as_catch_up() {
        let dir = temp_dir("resume");
        let cursor_path = dir.join("log_cursors.json");
        let log_path = dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "first\n").unwrap();

        {
            let mut watcher = LogWatcher::with_cursor_store(
                dir.clone(),
                CursorStore::default(),
                Some(cursor_path.clone()),
                true,
            );
            watcher.initialize();
            assert_eq!(watcher.current_file(), Some(log_path.as_path()));
            // First run baselines at EOF; append a live line.
            append(&log_path, "live\n");
            let events = poll_all(&mut watcher);
            assert_eq!(events.len(), 1);
            assert!(!events[0].catch_up);
            assert_eq!(watcher.current_generation(), Some(1));
        }

        // While the tool is stopped, VRChat keeps writing.
        append(
            &log_path,
            concat!(
                "2026.12.15 20:01:00 Debug - [AVProVideo] Opening https://youtu.be/missed\n",
                "2026.12.15 20:01:05 Debug - [AVProVideo] Using playback path: MF\n",
            ),
        );

        let mut watcher = LogWatcher::with_cursor_store(
            dir.clone(),
            CursorStore::load(&cursor_path),
            Some(cursor_path.clone()),
            true,
        );
        watcher.initialize();
        // Resumes at the committed offset instead of seeking to EOF.
        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events.iter().all(|e| e.catch_up));
        assert!(events[0].lines[0].content.contains("https://youtu.be/missed"));
        // Physical line numbers continue from the previous run.
        assert_eq!(events[0].first_line_number(), 3);
        assert_eq!(events[1].first_line_number(), 4);

        // Nothing is pending any more; the cursor addresses EOF.
        assert!(watcher.poll_events().is_empty());
        let saved = CursorStore::load(&cursor_path);
        let cursor = saved
            .get(&source_key(&log_path))
            .expect("cursor saved for the log source");
        assert_eq!(cursor.committed_offset, fs::metadata(&log_path).unwrap().len());
        assert_eq!(cursor.line_number, 4);
        assert_eq!(cursor.generation, 1);

        // A line appended after the restart is live again.
        append(&log_path, "live again\n");
        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 1);
        assert!(!events[0].catch_up);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catch_up_disabled_skips_data_written_while_stopped() {
        let dir = temp_dir("nocatchup");
        let cursor_path = dir.join("log_cursors.json");
        let log_path = dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "first\n").unwrap();

        {
            let mut watcher = LogWatcher::with_cursor_store(
                dir.clone(),
                CursorStore::default(),
                Some(cursor_path.clone()),
                true,
            );
            watcher.initialize();
            append(&log_path, "live\n");
            assert_eq!(poll_all(&mut watcher).len(), 1);
        }

        append(&log_path, "missed\n");

        let mut watcher = LogWatcher::with_cursor_store(
            dir.clone(),
            CursorStore::load(&cursor_path),
            Some(cursor_path.clone()),
            false,
        );
        watcher.initialize();
        assert!(poll_all(&mut watcher).is_empty());

        append(&log_path, "live\n");
        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].first_line_number(),
            4,
            "skipped lines still count"
        );
        assert!(!events[0].catch_up);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncation_starts_a_new_generation_and_does_not_replay_old_lines() {
        let dir = temp_dir("truncate");
        let cursor_path = dir.join("log_cursors.json");
        let log_path = dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "old line 1\nold line 2\n").unwrap();

        let mut watcher = LogWatcher::with_cursor_store(
            dir.clone(),
            CursorStore::default(),
            Some(cursor_path.clone()),
            true,
        );
        watcher.initialize();
        assert_eq!(watcher.current_generation(), Some(1));
        append(&log_path, "live\n");
        assert_eq!(poll_all(&mut watcher).len(), 1);

        // Replace the file with shorter content: new generation, reads from
        // the start, and the pre-existing bytes are catch-up only.
        fs::write(
            &log_path,
            "[AVProVideo] Opening https://youtu.be/replaced\n",
        )
        .unwrap();
        // The replacement is longer than the committed offset, so only the
        // boundary hash reveals it (checked on the periodic file check).
        watcher.check_for_newer_file();
        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 1);
        assert_eq!(watcher.current_generation(), Some(2));
        assert!(events.iter().all(|e| e.catch_up));
        assert!(events[0].lines[0].content.contains("https://youtu.be/replaced"));

        // Appends after the restart are live.
        append(&log_path, "after\n");
        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 1);
        assert!(!events[0].catch_up);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_different_file_at_the_same_path_is_a_new_source() {
        let dir = temp_dir("identity_change");
        let cursor_path = dir.join("log_cursors.json");
        let log_path = dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "old\n").unwrap();

        let mut watcher = LogWatcher::with_cursor_store(
            dir.clone(),
            CursorStore::default(),
            Some(cursor_path.clone()),
            true,
        );
        watcher.initialize();
        append(&log_path, "live\n");
        assert_eq!(poll_all(&mut watcher).len(), 1);
        assert_eq!(watcher.current_generation(), Some(1));
        let first_key = watcher.cursors().as_file().sources[0].source_key.clone();
        assert!(
            first_key.starts_with("unix:") || first_key.starts_with("win:"),
            "identity-based key expected: {first_key}"
        );

        // Replace the path with a different file (its own inode/file id).
        let replacement = dir.join("replacement.txt");
        fs::write(
            &replacement,
            "2026.12.15 20:05:00 Debug - [AVProVideo] Opening https://youtu.be/newfile\n",
        )
        .unwrap();
        fs::remove_file(&log_path).unwrap();
        fs::rename(&replacement, &log_path).unwrap();

        let drained = watcher.check_for_newer_file();
        assert!(drained.is_empty());

        let events = poll_all(&mut watcher);
        assert_eq!(events.len(), 1);
        // The replacement's existing content is catch-up (history only).
        assert!(events[0].catch_up);
        // A new source, not a new generation of the old one.
        assert_eq!(watcher.current_generation(), Some(1));

        let saved = CursorStore::load(&cursor_path);
        let sources = &saved.as_file().sources;
        assert_eq!(sources.len(), 2, "both sources keep their cursors");
        assert_ne!(sources[0].source_key, sources[1].source_key);
        assert!(sources
            .iter()
            .all(|c| c.identity_kind == "unix" || c.identity_kind == "windows"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replaced_file_with_same_length_is_detected_by_boundary_hash() {
        let dir = temp_dir("replace");
        let cursor_path = dir.join("log_cursors.json");
        let log_path = dir.join("output_log_2026-12-15_20-00-00.txt");
        fs::write(&log_path, "aaaa\n").unwrap();

        {
            let mut watcher = LogWatcher::with_cursor_store(
                dir.clone(),
                CursorStore::default(),
                Some(cursor_path.clone()),
                true,
            );
            watcher.initialize();
            append(&log_path, "bbbb\n");
            assert_eq!(poll_all(&mut watcher).len(), 1);
        }

        // Rewrite both lines with the same total length but different bytes;
        // only the boundary hash can notice this.
        fs::write(&log_path, "zzzz\nzzzz\n").unwrap();
        let mut watcher = LogWatcher::with_cursor_store(
            dir.clone(),
            CursorStore::load(&cursor_path),
            Some(cursor_path.clone()),
            true,
        );
        watcher.initialize();
        let events = poll_all(&mut watcher);
        assert_eq!(watcher.current_generation(), Some(2));
        assert!(events.iter().all(|e| e.catch_up));
        assert_eq!(events[0].lines[0].content, "zzzz");

        let _ = fs::remove_dir_all(&dir);
    }
}
