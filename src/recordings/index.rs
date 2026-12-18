//! Background recording directory scanner and in-memory cached SQLite metadata indexer.

use bono_sim::recorder::{
    LIVE_SUFFIX, active_database, discard_marker_path, open_read_only, paths_equivalent,
    recording_timestamp_unix,
};
use std::{
    collections::{HashMap, HashSet},
    fs,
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

            let cached = match cache.entries.get(&path) {
                Some(entry)
                    if (entry.main_len == main_len && entry.modified == modified)
                        || (is_active
                            && now.saturating_duration_since(entry.last_read)
                                < ACTIVE_REREAD_INTERVAL) =>
                {
                    entry.clone()
                }
                _ => {
                    cache.reads += 1;
                    let summary = read_sqlite_summary(&path);
                    let fresh = CachedMeta {
                        main_len,
                        modified,
                        last_read: now,
                        track: summary.track,
                        car: summary.car,
                        sessions: summary.sessions,
                        unreadable: summary.unreadable,
                    };
                    cache.entries.insert(path.clone(), fresh.clone());
                    fresh
                }
            };

            seen.insert(path.clone());
            entries.push(RecordingEntry {
                path,
                file_name,
                sim,
                timestamp_unix,
                date_display,
                track: cached.track,
                car: cached.car,
                sessions: cached.sessions,
                size_bytes,
                is_live,
                is_active,
                unreadable: cached.unreadable,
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
pub fn count_recordings(root: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for sim in RecordingSim::ALL {
        let sim_dir = root.join(sim.folder());
        let Ok(read_dir) = fs::read_dir(&sim_dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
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
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            count += 1;
            bytes = bytes.saturating_add(recording_disk_bytes(&path, meta.len()));
        }
    }
    (count, bytes)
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
    unreadable: bool,
}

fn read_sqlite_summary(path: &Path) -> SqliteSummary {
    let Ok(conn) = open_read_only(path) else {
        return SqliteSummary {
            track: None,
            car: None,
            sessions: Vec::new(),
            unreadable: true,
        };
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
        Err(_) => {
            return SqliteSummary {
                track: None,
                car: None,
                sessions: Vec::new(),
                unreadable: true,
            };
        }
    };

    let car_res = conn.query_row(
        "SELECT vehicle FROM standings WHERE is_player = 1 AND vehicle IS NOT NULL AND vehicle != '' ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    );
    let car = match car_res {
        Ok(val) => Some(val),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(_) => {
            return SqliteSummary {
                track: None,
                car: None,
                sessions: Vec::new(),
                unreadable: true,
            };
        }
    };

    let mut sessions = Vec::new();
    let mut seen = HashSet::new();
    match conn.prepare(
        "SELECT session_type FROM session WHERE session_type IS NOT NULL AND session_type != '' ORDER BY id ASC",
    ) {
        Ok(mut stmt) => match stmt.query_map([], |row| row.get::<_, String>(0)) {
            Ok(rows) => {
                for row in rows {
                    match row {
                        Ok(kind) => {
                            let key = kind.to_ascii_lowercase();
                            if seen.insert(key) {
                                sessions.push(kind);
                            }
                        }
                        Err(_) => {
                            return SqliteSummary {
                                track: None,
                                car: None,
                                sessions: Vec::new(),
                                unreadable: true,
                            };
                        }
                    }
                }
            }
            Err(_) => {
                return SqliteSummary {
                    track: None,
                    car: None,
                    sessions: Vec::new(),
                    unreadable: true,
                };
            }
        },
        Err(_) => {
            return SqliteSummary {
                track: None,
                car: None,
                sessions: Vec::new(),
                unreadable: true,
            };
        }
    }

    SqliteSummary {
        track,
        car,
        sessions,
        unreadable: false,
    }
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

        let (count, bytes) = count_recordings(root.path());
        assert_eq!(count, 2);
        assert_eq!(bytes, 3500);
    }
}
