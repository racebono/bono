//! Background recording directory scanner and in-memory cached SQLite metadata indexer.

use bono_sim::recorder::{
    LIVE_SUFFIX, active_database, discard_marker_path, open_read_only, paths_equivalent,
    recording_timestamp_unix,
};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    mem::MaybeUninit,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Minimum interval between SQLite metadata re-reads for the actively recorded `.live.db`.
const ACTIVE_REREAD_INTERVAL: Duration = Duration::from_secs(10);

/// Managed simulator buckets under the recordings root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordingSim {
    Lmu,
    IRacing,
    RaceRoom,
}

impl RecordingSim {
    pub const ALL: [Self; 3] = [Self::Lmu, Self::IRacing, Self::RaceRoom];

    pub fn folder(self) -> &'static str {
        match self {
            Self::Lmu => "lmu",
            Self::IRacing => "iracing",
            Self::RaceRoom => "raceroom",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Lmu => "LMU",
            Self::IRacing => "iRacing",
            Self::RaceRoom => "RaceRoom",
        }
    }
}

/// Summary metadata for a single saved or live recording on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub sim: RecordingSim,
    pub timestamp_unix: u64,
    pub date_display: String,
    pub track: Option<String>,
    pub car: Option<String>,
    pub sessions: Vec<String>,
    pub size_bytes: u64,
    pub is_live: bool,
    pub is_active: bool,
    pub unreadable: bool,
}

/// Result of scanning the recordings root directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub entries: Vec<RecordingEntry>,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
struct CachedMeta {
    main_len: u64,
    modified: Option<SystemTime>,
    wal_len: u64,
    wal_modified: Option<SystemTime>,
    last_read: Instant,
    track: Option<String>,
    car: Option<String>,
    sessions: Vec<String>,
    unreadable: bool,
}

/// In-memory cache of read-only SQLite summary metadata keyed by recording path.
#[derive(Default, Debug)]
pub struct ScanCache {
    entries: HashMap<PathBuf, CachedMeta>,
    reads: usize,
}

impl ScanCache {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub fn reads(&self) -> usize {
        self.reads
    }
}

/// Scans `<root>/{lmu,iracing,raceroom}` for non-discarded recordings, summing sidecar sizes and
/// extracting cached session metadata via read-only `bvfs` SQLite queries.
pub fn scan_recordings(
    root: &Path,
    active_db: Option<&Path>,
    cache: &mut ScanCache,
) -> ScanResult {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut total_bytes = 0u64;
    let now = Instant::now();

    for sim in RecordingSim::ALL {
        let sim_dir = root.join(sim.folder());
        let folder_active = active_database(&sim_dir);
        let Ok(read_dir) = fs::read_dir(&sim_dir) else {
            continue;
        };

        for dir_entry in read_dir.flatten() {
            let path = dir_entry.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned)
            else {
                continue;
            };
            let is_live = file_name.ends_with(LIVE_SUFFIX);
            if !is_live && !file_name.ends_with(".db") {
                continue;
            }
            if discard_marker_path(&path).exists() {
                continue;
            }
            let Ok(meta) = dir_entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }

            let main_len = meta.len();
            let modified = meta.modified().ok();
            let (wal_len, wal_modified) = wal_metadata(&path);
            let size_bytes = recording_disk_bytes(&path, main_len);
            total_bytes = total_bytes.saturating_add(size_bytes);

            let is_active = active_db.is_some_and(|a| paths_equivalent(a, &path))
                || folder_active
                    .as_deref()
                    .is_some_and(|a| paths_equivalent(a, &path));

            let timestamp_unix = recording_timestamp_unix(&file_name).unwrap_or_else(|| {
                modified
                    .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs())
            });
            let date_display = format_local_timestamp(timestamp_unix);

            let prior = cache.entries.get(&path).cloned();
            let cache_hit = prior.as_ref().is_some_and(|entry| {
                let unchanged = entry.main_len == main_len
                    && entry.modified == modified
                    && entry.wal_len == wal_len
                    && entry.wal_modified == wal_modified;
                if unchanged {
                    return true;
                }
                // For an actively written recording whose track is already known, throttle SQLite
                // re-reads to avoid opening the DB on every scan while still picking up initial
                // scoring immediately once `-wal` grows.
                is_active
                    && entry.track.is_some()
                    && now.saturating_duration_since(entry.last_read) < ACTIVE_REREAD_INTERVAL
            });

            let (track, car, sessions, unreadable) = if cache_hit {
                let entry = prior.unwrap();
                (entry.track, entry.car, entry.sessions, entry.unreadable)
            } else {
                cache.reads += 1;
                match read_sqlite_summary(&path, is_live, wal_len > 0) {
                    SummaryRead::Ok(summary) => {
                        // Re-read `-wal` metadata after closing SQLite: on Windows, opening a
                        // WAL-mode `.db` read-only can create an empty `-wal` that cannot be
                        // unlinked on close, which would otherwise miss the cache on the next scan.
                        let (post_wal_len, post_wal_modified) = wal_metadata(&path);
                        let fresh = CachedMeta {
                            main_len,
                            modified,
                            wal_len: post_wal_len,
                            wal_modified: post_wal_modified,
                            last_read: now,
                            track: summary.track.clone(),
                            car: summary.car.clone(),
                            sessions: summary.sessions.clone(),
                            unreadable: false,
                        };
                        cache.entries.insert(path.clone(), fresh);
                        (summary.track, summary.car, summary.sessions, false)
                    }
                    SummaryRead::Busy => {
                        // Do not mark unreadable or permanently cache transient lock contention;
                        // preserve any previously read valid metadata until the next scan retries.
                        match prior.filter(|p| !p.unreadable) {
                            Some(entry) => (entry.track, entry.car, entry.sessions, false),
                            None => (None, None, Vec::new(), false),
                        }
                    }
                    SummaryRead::Corrupt => {
                        let (post_wal_len, post_wal_modified) = wal_metadata(&path);
                        let fresh = CachedMeta {
                            main_len,
                            modified,
                            wal_len: post_wal_len,
                            wal_modified: post_wal_modified,
                            last_read: now,
                            track: None,
                            car: None,
                            sessions: Vec::new(),
                            unreadable: true,
                        };
                        cache.entries.insert(path.clone(), fresh);
                        (None, None, Vec::new(), true)
                    }
                }
            };

            seen.insert(path.clone());
            entries.push(RecordingEntry {
                path,
                file_name,
                sim,
                timestamp_unix,
                date_display,
                track,
                car,
                sessions,
                size_bytes,
                is_live,
                is_active,
                unreadable,
            });
        }
    }

    cache.entries.retain(|path, _| seen.contains(path));
    entries.sort_by(|a, b| {
        b.timestamp_unix
            .cmp(&a.timestamp_unix)
            .then_with(|| b.file_name.cmp(&a.file_name))
    });

    ScanResult {
        entries,
        total_bytes,
    }
}

/// Fast filesystem-only count and total on-disk byte size of non-discarded recordings under `root`.
///
/// Missing `root` or missing simulator subdirectories count as `0` (so a user can still switch away
/// from a not-yet-created or unplugged drive), while real filesystem I/O errors are propagated.
pub fn count_recordings(root: &Path) -> io::Result<(usize, u64)> {
    match fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a directory", root.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e),
    }
    let mut count = 0usize;
    let mut bytes = 0u64;
    for sim in RecordingSim::ALL {
        let sim_dir = root.join(sim.folder());
        let read_dir = match fs::read_dir(&sim_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry_res in read_dir {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !(name.ends_with(LIVE_SUFFIX) || name.ends_with(".db")) {
                continue;
            }
            if discard_marker_path(&path).exists() {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !meta.is_file() {
                continue;
            }
            count += 1;
            bytes = bytes.saturating_add(recording_disk_bytes(&path, meta.len()));
        }
    }
    Ok((count, bytes))
}

fn wal_metadata(main_path: &Path) -> (u64, Option<SystemTime>) {
    let mut wal = main_path.as_os_str().to_owned();
    wal.push("-wal");
    match fs::metadata(Path::new(&wal)) {
        Ok(meta) if meta.is_file() => (meta.len(), meta.modified().ok()),
        _ => (0, None),
    }
}

fn recording_disk_bytes(main_path: &Path, main_len: u64) -> u64 {
    let mut total = main_len;
    for suffix in ["-wal", "-shm", "-bvlock"] {
        let mut sidecar = main_path.as_os_str().to_owned();
        sidecar.push(suffix);
        if let Ok(meta) = fs::metadata(Path::new(&sidecar))
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

struct SqliteSummary {
    track: Option<String>,
    car: Option<String>,
    sessions: Vec<String>,
}

enum SummaryRead {
    Ok(SqliteSummary),
    Busy,
    Corrupt,
}

fn classify_sqlite_err(err: &rusqlite::Error, is_live: bool, has_wal: bool) -> SummaryRead {
    if let rusqlite::Error::SqliteFailure(code, _) = err {
        if code.extended_code == rusqlite::ffi::SQLITE_IOERR_CORRUPTFS {
            return SummaryRead::Corrupt;
        }
        if matches!(
            code.code,
            rusqlite::ErrorCode::DatabaseBusy
                | rusqlite::ErrorCode::DatabaseLocked
                | rusqlite::ErrorCode::CannotOpen
                | rusqlite::ErrorCode::SystemIoFailure
        ) {
            return SummaryRead::Busy;
        }
        // Crash-left `.live.db` with `-wal` and missing `-shm` returns SQLITE_READONLY_RECOVERY on
        // RO opens until `RecordingsManager` recovers it RW during finalization.
        if is_live && has_wal && code.code == rusqlite::ErrorCode::ReadOnly {
            return SummaryRead::Busy;
        }
    }
    SummaryRead::Corrupt
}

fn read_sqlite_summary(path: &Path, is_live: bool, has_wal: bool) -> SummaryRead {
    let conn = match open_read_only(path) {
        Ok(conn) => conn,
        Err(e) => return classify_sqlite_err(&e, is_live, has_wal),
    };
    let _ = conn.busy_timeout(Duration::from_millis(200));

    let track_res = conn.query_row(
        "SELECT track FROM session WHERE track IS NOT NULL AND track != '' ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    );
    let track = match track_res {
        Ok(val) => Some(val),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return classify_sqlite_err(&e, is_live, has_wal),
    };

    let car_res = conn.query_row(
        "SELECT vehicle FROM standings WHERE is_player = 1 AND vehicle IS NOT NULL AND vehicle != '' ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    );
    let car = match car_res {
        Ok(val) => Some(val),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return classify_sqlite_err(&e, is_live, has_wal),
    };

    let mut sessions = Vec::new();
    let mut seen = HashSet::new();
    let mut stmt = match conn.prepare(
        "SELECT session_type FROM session WHERE session_type IS NOT NULL AND session_type != '' ORDER BY id ASC",
    ) {
        Ok(stmt) => stmt,
        Err(e) => return classify_sqlite_err(&e, is_live, has_wal),
    };
    let rows = match stmt.query_map([], |row| row.get::<_, String>(0)) {
        Ok(rows) => rows,
        Err(e) => return classify_sqlite_err(&e, is_live, has_wal),
    };
    for row in rows {
        match row {
            Ok(kind) => {
                let key = kind.to_ascii_lowercase();
                if seen.insert(key) {
                    sessions.push(kind);
                }
            }
            Err(e) => return classify_sqlite_err(&e, is_live, has_wal),
        }
    }

    SummaryRead::Ok(SqliteSummary {
        track,
        car,
        sessions,
    })
}

/// Formats Unix seconds as local wall-clock `YYYY-MM-DD HH:MM` via SDL3's thread-safe
/// `SDL_TimeToDateTime`, falling back to UTC if conversion fails.
pub fn format_local_timestamp(unix_secs: u64) -> String {
    if let Some(nanos) = i64::try_from(unix_secs)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
    {
        let mut dt = MaybeUninit::<sdl3::sys::time::SDL_DateTime>::zeroed();
        // SAFETY: `SDL_TimeToDateTime` is documented thread-safe in SDL 3.2+ and writes a valid
        // `SDL_DateTime` into `dt` when it returns `true`.
        let ok = unsafe { sdl3::sys::time::SDL_TimeToDateTime(nanos, dt.as_mut_ptr(), true) };
        if ok {
            let dt = unsafe { dt.assume_init() };
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                dt.year, dt.month, dt.day, dt.hour, dt.minute
            );
        }
    }
    let (year, month, day, hour, minute) = utc_ymdhm(unix_secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}Z")
}

/// Howard Hinnant's civil-from-days UTC decomposition fallback.
fn utc_ymdhm(unix_secs: u64) -> (i64, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let rem = (unix_secs % 86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32, hour, min)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bono_sim::{
        recorder::{ACTIVE_FILE, SETTINGS, discard_marker_path, open_read_write},
        sql::{self, EpochReason, ScoringWriter},
        sys::{bono_session_info, bono_standing},
    };
    use std::{fs, path::Path};

    fn create_session_db(path: &Path, track: &str, car: &str, sessions: &[&str]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let conn = open_read_write(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        sql::create_tables(&conn).unwrap();
        sql::begin_epoch(&conn, 1, EpochReason::Start).unwrap();
        let mut writer = ScoringWriter::new(&conn).unwrap();
        let mut t = 10.0;
        for s_type in sessions {
            let mut s = bono_session_info::default();
            s.track = Some(track.to_owned()).into();
            s.session_type = Some((*s_type).to_owned()).into();
            s.session_time = Some(t).into();
            let mut st = bono_standing::default();
            st.vehicle_id = Some(1).into();
            st.is_player = Some(true).into();
            st.vehicle = Some(car.to_owned()).into();
            writer.write(1, s, vec![st]).unwrap();
            t += 60.0;
        }
        drop(writer);
        drop(conn);
    }

    #[test]
    fn scan_recordings_extracts_metadata_sums_sidecars_skips_discard_and_caches() {
        let root = tempfile::tempdir().unwrap();
        let lmu = root.path().join("lmu");
        let iracing = root.path().join("iracing");
        fs::create_dir_all(&lmu).unwrap();
        fs::create_dir_all(&iracing).unwrap();

        let rec1 = lmu.join("20261218-100000Z-11110001.db");
        create_session_db(
            &rec1,
            "Circuit de Spa-Francorchamps",
            "Porsche 963",
            &["practice", "race"],
        );
        let rec1_wal = PathBuf::from(format!("{}-wal", rec1.display()));
        fs::write(&rec1_wal, vec![1u8; 4096]).unwrap();
        let rec1_expected_size = fs::metadata(&rec1).unwrap().len() + 4096;

        let rec_discard = lmu.join("20261218-103000Z-11110002.live.db");
        fs::write(&rec_discard, b"discarded").unwrap();
        fs::write(discard_marker_path(&rec_discard), b"").unwrap();

        let rec_corrupt = iracing.join("20261218-110000Z-11110003.db");
        fs::write(&rec_corrupt, b"NOT_A_VALID_SQLITE_FILE").unwrap();
        let corrupt_size = fs::metadata(&rec_corrupt).unwrap().len();

        let mut cache = ScanCache::default();
        let first = scan_recordings(root.path(), None, &mut cache);
        assert_eq!(first.entries.len(), 2, "discarded recording must be hidden");
        assert_eq!(first.total_bytes, rec1_expected_size + corrupt_size);

        // Newest first: rec_corrupt (11:00) then rec1 (10:00).
        assert_eq!(first.entries[0].path, rec_corrupt);
        assert_eq!(first.entries[0].sim, RecordingSim::IRacing);
        assert!(first.entries[0].unreadable);
        assert_eq!(first.entries[0].size_bytes, corrupt_size);

        assert_eq!(first.entries[1].path, rec1);
        assert_eq!(first.entries[1].sim, RecordingSim::Lmu);
        assert!(!first.entries[1].unreadable);
        assert_eq!(
            first.entries[1].track.as_deref(),
            Some("Circuit de Spa-Francorchamps")
        );
        assert_eq!(first.entries[1].car.as_deref(), Some("Porsche 963"));
        assert_eq!(first.entries[1].sessions, vec!["practice", "race"]);
        assert_eq!(first.entries[1].size_bytes, rec1_expected_size);
        assert_eq!(cache.reads(), 2);

        // Second scan hits cache with zero extra SQLite reads.
        let second = scan_recordings(root.path(), None, &mut cache);
        assert_eq!(second.entries.len(), 2);
        assert_eq!(cache.reads(), 2, "unchanged files must reuse cached metadata");
    }

    #[test]
    fn count_recordings_matches_non_discard_files() {
        let root = tempfile::tempdir().unwrap();
        let lmu = root.path().join("lmu");
        fs::create_dir_all(&lmu).unwrap();

        let r1 = lmu.join("20261218-090000Z-aaaa0001.db");
        let r2 = lmu.join("20261218-100000Z-aaaa0002.live.db");
        let r_discard = lmu.join("20261218-110000Z-aaaa0003.live.db");
        fs::write(&r1, vec![1u8; 1000]).unwrap();
        fs::write(&r2, vec![2u8; 2000]).unwrap();
        fs::write(PathBuf::from(format!("{}-wal", r2.display())), vec![3u8; 500]).unwrap();
        fs::write(&r_discard, vec![4u8; 4000]).unwrap();
        fs::write(discard_marker_path(&r_discard), b"").unwrap();
        fs::write(lmu.join(SETTINGS), b"{}").unwrap();
        fs::write(lmu.join(ACTIVE_FILE), b"{}").unwrap();
        fs::write(lmu.join("track.json"), b"{}").unwrap();

        let (count, bytes) = count_recordings(root.path()).unwrap();
        assert_eq!(count, 2);
        assert_eq!(bytes, 3500);

        // Missing root returns Ok((0, 0)) so a pilot can switch away from an unplugged drive.
        assert_eq!(
            count_recordings(&root.path().join("nonexistent")).unwrap(),
            (0, 0)
        );
        // Non-directory root propagates an error instead of silently returning (0, 0).
        let file_root = root.path().join("not_a_dir");
        fs::write(&file_root, b"x").unwrap();
        assert!(count_recordings(&file_root).is_err());
    }

    #[test]
    fn scan_recordings_caches_wal_mode_db_without_preexisting_wal() {
        let root = tempfile::tempdir().unwrap();
        let lmu = root.path().join("lmu");
        let rec = lmu.join("20261218-121500Z-99990001.db");
        create_session_db(&rec, "Imola", "BMW M Hybrid V8", &["race"]);
        // Remove any `-wal`/`-shm` sidecars to mimic a freshly finalized recording.
        let _ = fs::remove_file(format!("{}-wal", rec.display()));
        let _ = fs::remove_file(format!("{}-shm", rec.display()));

        let mut cache = ScanCache::default();
        let first = scan_recordings(root.path(), None, &mut cache);
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries[0].track.as_deref(), Some("Imola"));
        assert_eq!(cache.reads(), 1);

        // Second scan must hit cache even if Windows read-only SQLite created an empty `-wal`.
        let second = scan_recordings(root.path(), None, &mut cache);
        assert_eq!(second.entries.len(), 1);
        assert_eq!(
            cache.reads(),
            1,
            "second scan of finalized WAL DB must hit cache without re-reading SQLite"
        );
    }

    #[test]
    fn scan_recordings_invalidates_cache_when_wal_grows() {
        let root = tempfile::tempdir().unwrap();
        let lmu = root.path().join("lmu");
        fs::create_dir_all(&lmu).unwrap();
        let live = lmu.join("20261218-120000Z-77770001.live.db");

        // Create live DB with tables but zero scoring rows and autocheckpoint disabled so later
        // writes land only in `-wal` without touching the main `.live.db` file.
        let conn = open_read_write(&live).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        sql::create_tables(&conn).unwrap();
        sql::begin_epoch(&conn, 1, EpochReason::Start).unwrap();

        let mut cache = ScanCache::default();
        let before = scan_recordings(root.path(), Some(&live), &mut cache);
        assert_eq!(before.entries.len(), 1);
        assert_eq!(before.entries[0].track, None);
        assert!(!before.entries[0].unreadable);

        // Append scoring rows into `-wal`.
        let mut writer = ScoringWriter::new(&conn).unwrap();
        let mut s = bono_session_info::default();
        s.track = Some("Monza".to_owned()).into();
        s.session_type = Some("qualifying".to_owned()).into();
        s.session_time = Some(12.0).into();
        let mut st = bono_standing::default();
        st.vehicle_id = Some(1).into();
        st.is_player = Some(true).into();
        st.vehicle = Some("Ferrari 499P".to_owned()).into();
        writer.write(1, s, vec![st]).unwrap();
        drop(writer);

        // Even while `is_active` and main file unchanged, `-wal` growth with missing track must
        // re-read and populate metadata.
        let after = scan_recordings(root.path(), Some(&live), &mut cache);
        assert_eq!(after.entries[0].track.as_deref(), Some("Monza"));
        assert_eq!(after.entries[0].car.as_deref(), Some("Ferrari 499P"));
        assert_eq!(after.entries[0].sessions, vec!["qualifying"]);
        drop(conn);
    }

    #[test]
    fn scan_recordings_does_not_cache_busy_lock_as_unreadable() {
        let root = tempfile::tempdir().unwrap();
        let lmu = root.path().join("lmu");
        let rec = lmu.join("20261218-120100Z-88880001.db");
        create_session_db(&rec, "Le Mans", "Toyota GR010", &["race"]);

        // Hold an EXCLUSIVE lock so read-only queries hit SQLITE_BUSY after busy_timeout.
        let locker = open_read_write(&rec).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let mut cache = ScanCache::default();
        let during_lock = scan_recordings(root.path(), None, &mut cache);
        assert_eq!(during_lock.entries.len(), 1);
        assert!(
            !during_lock.entries[0].unreadable,
            "transient SQLITE_BUSY must not mark recording unreadable"
        );

        drop(locker);

        // Next scan must retry (not stuck on cached error) and read metadata cleanly.
        let after_unlock = scan_recordings(root.path(), None, &mut cache);
        assert!(!after_unlock.entries[0].unreadable);
        assert_eq!(after_unlock.entries[0].track.as_deref(), Some("Le Mans"));
        assert_eq!(after_unlock.entries[0].car.as_deref(), Some("Toyota GR010"));
    }
}
