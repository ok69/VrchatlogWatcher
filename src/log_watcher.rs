use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tracing::{debug, info, warn};

/// A single complete log line emitted by the watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub source_file: String,
    pub line_number: usize,
    pub content: String,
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

/// Counts newline bytes in a file up to `end_pos` and leaves the reader positioned at `end_pos`.
fn count_lines_and_seek_end(file: &mut File) -> io::Result<(u64, usize)> {
    file.seek(SeekFrom::Start(0))?;
    let mut lines = 0usize;
    let mut total = 0u64;
    let mut buf = [0u8; 8192];

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        lines += buf[..n].iter().filter(|&&b| b == b'\n').count();
        total += n as u64;
    }

    Ok((total, lines))
}

/// Stateful VRChat log tailer supporting startup EOF seek, new log switching,
/// incomplete-line rollback, UTF-8 lossy decoding, and deletion recovery.
pub struct LogWatcher {
    log_dir: PathBuf,
    startup_time: SystemTime,
    startup_done: bool,
    current_path: Option<PathBuf>,
    current_name: String,
    current_modified: Option<SystemTime>,
    reader: Option<BufReader<File>>,
    offset: u64,
    line_number: usize,
}

impl LogWatcher {
    pub fn new(log_dir: PathBuf) -> Self {
        Self {
            log_dir,
            startup_time: SystemTime::now(),
            startup_done: false,
            current_path: None,
            current_name: String::new(),
            current_modified: None,
            reader: None,
            offset: 0,
            line_number: 0,
        }
    }

    /// Performs the initial log file selection, seeking to EOF so historical lines are skipped.
    pub fn initialize(&mut self) {
        self.startup_done = true;
        match find_latest_log_file(&self.log_dir) {
            Ok(Some((path, mtime))) => {
                if let Err(err) = self.open_file(path.clone(), mtime, true) {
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

    /// Checks whether a newer `output_log_*.txt` exists and switches to it from `SeekFrom::Start(0)`.
    /// Also recovers if no file is currently open.
    pub fn check_for_newer_file(&mut self) -> Vec<LogLine> {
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

        let current_path = self.current_path.clone();
        match current_path {
            None => {
                // If recovering or starting after VRChat launches: read from start if created after startup
                // or newer than last observed file; otherwise seek to end to avoid replaying old logs.
                let is_new_since_last = self
                    .current_modified
                    .map(|prev| latest_mtime > prev)
                    .unwrap_or_else(|| latest_mtime >= self.startup_time);

                let seek_end = !is_new_since_last;
                if let Err(err) = self.open_file(latest_path.clone(), latest_mtime, seek_end) {
                    warn!(
                        "Failed to open recovered log file {}: {err}",
                        latest_path.display()
                    );
                }
            }
            Some(cur_path) if cur_path != latest_path => {
                let cur_name = cur_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let new_name = latest_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let cur_mtime = self.current_modified.unwrap_or(SystemTime::UNIX_EPOCH);

                let is_newer =
                    latest_mtime > cur_mtime || (latest_mtime == cur_mtime && new_name > cur_name);

                if is_newer {
                    // Drain any complete lines left in the previous file before switching.
                    drained = self.poll_lines();
                    info!(
                        "Switching log target to newer file: {} (from {})",
                        latest_path.display(),
                        cur_path.display()
                    );
                    if let Err(err) = self.open_file(latest_path.clone(), latest_mtime, false) {
                        warn!(
                            "Failed to switch to new log file {}: {err}",
                            latest_path.display()
                        );
                    }
                }
            }
            Some(_) => {}
        }

        drained
    }

    fn open_file(&mut self, path: PathBuf, mtime: SystemTime, seek_to_end: bool) -> io::Result<()> {
        let mut file = open_shared_read(&path)?;
        let (offset, line_number) = if seek_to_end {
            count_lines_and_seek_end(&mut file)?
        } else {
            file.seek(SeekFrom::Start(0))?;
            (0, 0)
        };

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());

        info!(
            "Watching log file: {} (start_offset={}, start_line={}, mode={})",
            path.display(),
            offset,
            line_number,
            if seek_to_end { "SEEK_END" } else { "SEEK_SET" }
        );

        self.current_path = Some(path);
        self.current_name = file_name;
        self.current_modified = Some(mtime);
        self.reader = Some(BufReader::new(file));
        self.offset = offset;
        self.line_number = line_number;
        Ok(())
    }

    /// Reads any newly appended complete lines from the active log file.
    pub fn poll_lines(&mut self) -> Vec<LogLine> {
        let Some(path) = self.current_path.clone() else {
            return Vec::new();
        };

        // Detect file deletion/move or truncation via path metadata.
        match fs::metadata(&path) {
            Ok(meta) => {
                if meta.len() < self.offset {
                    warn!(
                        "Log file {} shrank ({} < {}), resetting offset to start",
                        path.display(),
                        meta.len(),
                        self.offset
                    );
                    if let Some(reader) = self.reader.as_mut() {
                        if let Err(err) = reader.seek(SeekFrom::Start(0)) {
                            warn!("Failed to seek after truncation: {err}");
                            self.enter_standby();
                            return Vec::new();
                        }
                        self.offset = 0;
                        self.line_number = 0;
                    }
                }
            }
            Err(err) => {
                warn!(
                    "Watched log file {} became unavailable ({err}); entering recovery standby",
                    path.display()
                );
                self.enter_standby();
                return Vec::new();
            }
        }

        let Some(reader) = self.reader.as_mut() else {
            return Vec::new();
        };

        let mut lines = Vec::new();
        let mut buf = Vec::new();

        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if !buf.ends_with(b"\n") {
                        // Incomplete line being written; rewind and defer to next cycle.
                        if let Err(err) = reader.seek(SeekFrom::Start(self.offset)) {
                            warn!("Failed to rewind partial line in {}: {err}", path.display());
                            self.enter_standby();
                        }
                        break;
                    }

                    self.offset += n as u64;
                    self.line_number += 1;

                    let decoded = String::from_utf8_lossy(&buf);
                    let trimmed = decoded.trim_end_matches(['\r', '\n']).to_string();

                    lines.push(LogLine {
                        source_file: self.current_name.clone(),
                        line_number: self.line_number,
                        content: trimmed,
                    });
                }
                Err(err) => {
                    warn!(
                        "Error reading log file {} ({err}); entering recovery standby",
                        path.display()
                    );
                    self.enter_standby();
                    break;
                }
            }
        }

        lines
    }

    fn enter_standby(&mut self) {
        self.current_path = None;
        self.current_name.clear();
        self.reader = None;
        self.offset = 0;
        self.line_number = 0;
    }

    #[cfg(test)]
    pub fn current_file(&self) -> Option<&Path> {
        self.current_path.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::UNIX_EPOCH;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vrchat_url_relay_log_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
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
        assert!(watcher.poll_lines().is_empty());

        // Write partial line without trailing newline
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"[AVProVideo] Opening https://youtu.be/")
            .unwrap();
        f.flush().unwrap();

        assert!(watcher.poll_lines().is_empty());

        // Complete the line plus another line containing invalid UTF-8 bytes
        f.write_all(b"new123\n").unwrap();
        f.write_all(b"prefix \xFF\xFE [Video Playback] Resolving URL 'https://tver.jp/ep1'\n")
            .unwrap();
        f.flush().unwrap();

        let lines = watcher.poll_lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].line_number, 2);
        assert_eq!(lines[0].content, "[AVProVideo] Opening https://youtu.be/new123");
        assert_eq!(lines[1].line_number, 3);
        assert!(lines[1].content.contains("https://tver.jp/ep1"));
        assert!(lines[1].content.contains('\u{FFFD}'));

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

        let new_lines = watcher.poll_lines();
        assert_eq!(new_lines.len(), 1);
        assert_eq!(new_lines[0].source_file, "output_log_2026-12-14_20-05-00.txt");
        assert_eq!(new_lines[0].line_number, 1);

        // Delete active log file -> enters standby without panicking
        fs::remove_file(&log2).unwrap();
        assert!(watcher.poll_lines().is_empty());
        assert_eq!(watcher.current_file(), None);

        // New file created later -> recovers automatically
        std::thread::sleep(std::time::Duration::from_millis(30));
        let log3 = dir.join("output_log_2026-12-14_20-10-00.txt");
        fs::write(&log3, "[AVProVideo] Opening https://youtu.be/recovered\n").unwrap();

        watcher.check_for_newer_file();
        assert_eq!(watcher.current_file(), Some(log3.as_path()));
        let recovered_lines = watcher.poll_lines();
        assert_eq!(recovered_lines.len(), 1);
        assert_eq!(
            recovered_lines[0].content,
            "[AVProVideo] Opening https://youtu.be/recovered"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
