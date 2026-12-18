//! Records a simulator's updates into the database (see `sql`), for the plugins running inside the
//! simulator. The game's threads only copy updates; a thread of its own writes them, so the game
//! never waits on the database, and a failure stops recording instead of crashing the game.
//!
//! The database lives in a folder the app and the race-engineer skill's scripts know, next to a
//! `settings.json` the app writes to ask things of the recorder.
//!
//! Recording is split into epochs (see `sql`). Adapters start one where they know the timeline
//! breaks (`begin_epoch`), and the recorder starts one itself where the scoring shows it: the
//! session's identity changing, its clock going back, or a replay ending somewhere the live
//! timeline doesn't carry on from. Every update is tagged with the epoch when it's queued, and
//! the writer writes the epochs in order, so an update can't land on the wrong side of a boundary.
//! A writer restarted after an error carries on in the same epoch.

use crate::{
    setup::Setup,
    sql::{
        self, EpochReason, Event, EventWriter, ForecastWriter, ScoringWriter, SetDate, SetupWriter,
        TelemetryWriter,
    },
    sys::{bono_forecast_point, bono_session_info, bono_standing, bono_telemetry},
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::RandomState},
    ffi::OsStr,
    fs,
    hash::{BuildHasher, Hasher},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const DATABASE: &str = "telemetry.db";
pub const SETTINGS: &str = "settings.json";
pub const ACTIVE_FILE: &str = "active.json";
pub const RECORDINGS_DIR_FILE: &str = "recordings_dir";
pub const LIVE_SUFFIX: &str = ".live.db";
pub const DISCARD_SUFFIX: &str = ".discard";

/// Pointer to the recording currently being written in a simulator folder (`active.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRecording {
    pub file: String,
    pub pid: u32,
    pub started_at_unix: u64,
}

/// Registers `bono-vfs` (`bvfs`) once per process without changing SQLite's default VFS.
pub fn ensure_vfs() -> Result<(), bono_vfs::Error> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    match REGISTERED.get_or_init(|| bono_vfs::register(false).map_err(|e| e.to_string())) {
        Ok(()) => Ok(()),
        Err(msg) => Err(bono_vfs::Error::Corrupt(msg.clone())),
    }
}

/// Opens an existing recording read-only through `bvfs` (falling back transparently to plain
/// SQLite for legacy `.db` files).
pub fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    ensure_vfs().map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    Connection::open_with_flags_and_vfs(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        bono_vfs::VFS_NAME,
    )
}

/// Opens (or creates) a recording read-write through `bvfs`.
pub fn open_read_write(path: &Path) -> rusqlite::Result<Connection> {
    ensure_vfs().map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    Connection::open_with_flags_and_vfs(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        bono_vfs::VFS_NAME,
    )
}

/// Default root directory for recordings, ignoring `BONO_RECORDINGS_DIR` and the shared pointer
/// file.
pub fn default_recordings_root_with_fallback(fallback: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(local_app_data) = windows_local_app_data() {
        return local_app_data.join("bono").join("recordings");
    }
    fallback
}

/// Default root directory for recordings on this machine (`%LOCALAPPDATA%\bono\recordings` on
/// Windows, `<temp_dir>/bono/recordings` elsewhere).
pub fn default_recordings_root() -> PathBuf {
    default_recordings_root_with_fallback(std::env::temp_dir().join("bono").join("recordings"))
}

/// Returns `Some(path)` when the `BONO_RECORDINGS_DIR` environment variable is set and non-empty.
pub fn env_recordings_dir() -> Option<PathBuf> {
    let val = std::env::var_os("BONO_RECORDINGS_DIR")?;
    (!val.is_empty()).then(|| PathBuf::from(val))
}

/// Path to the shared pointer file storing a user-selected custom recordings root.
pub fn recordings_dir_pointer_path_with_fallback(fallback: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(local_app_data) = windows_local_app_data() {
        return local_app_data.join("bono").join(RECORDINGS_DIR_FILE);
    }
    fallback
        .parent()
        .unwrap_or(fallback)
        .join(RECORDINGS_DIR_FILE)
}

/// Path to the shared pointer file (`%LOCALAPPDATA%\bono\recordings_dir` on Windows).
pub fn recordings_dir_pointer_path() -> PathBuf {
    recordings_dir_pointer_path_with_fallback(&std::env::temp_dir().join("bono").join("recordings"))
}

/// Resolves the recordings root from an optional env override, an optional pointer file, and the
/// default root. Invalid, blank, or relative pointer file contents fall back to `default_root`.
pub fn resolve_recordings_root(
    env_override: Option<&OsStr>,
    pointer_path: Option<&Path>,
    default_root: PathBuf,
) -> PathBuf {
    if let Some(override_dir) = env_override
        && !override_dir.is_empty()
    {
        return PathBuf::from(override_dir);
    }
    if let Some(pointer) = pointer_path
        && let Ok(raw) = fs::read_to_string(pointer)
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.contains(['\n', '\r', '\0']) {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_absolute() {
                return candidate;
            }
        }
    }
    default_root
}

/// Lexically normalizes a path (collapsing `.`, trailing separators, and `..` where possible)
/// without hitting the filesystem.
pub fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `a` and `b` refer to the same lexical path (case-insensitive on Windows).
pub fn paths_equivalent(a: &Path, b: &Path) -> bool {
    let a = normalize_path_lexically(a);
    let b = normalize_path_lexically(b);
    #[cfg(windows)]
    {
        let a_str = a.to_string_lossy().to_lowercase();
        let b_str = b.to_string_lossy().to_lowercase();
        a_str == b_str
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Writes or clears the shared pointer file at `pointer_path`. Passing `None` or a path equivalent
/// to `default_root` removes the pointer file so the default root is used cleanly.
pub fn set_recordings_root_override_at(
    pointer_path: &Path,
    default_root: &Path,
    target: Option<&Path>,
) -> std::io::Result<()> {
    let Some(dir) = target.filter(|dir| !paths_equivalent(dir, default_root)) else {
        match fs::remove_file(pointer_path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    };
    if !dir.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "recordings directory must be an absolute path",
        ));
    }
    let Some(dir_str) = dir.to_str() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "recordings directory must be valid UTF-8",
        ));
    };
    if let Some(parent) = pointer_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = pointer_path.with_extension("tmp");
    fs::write(&tmp, format!("{dir_str}\n"))?;
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp, pointer_path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap())
}

/// Persists (or clears when `None` or equal to default) the user-selected recordings root in the
/// shared pointer file read by both `bono.exe` and `bono_lmu.dll`.
pub fn set_recordings_root_override(target: Option<&Path>) -> std::io::Result<()> {
    let pointer = recordings_dir_pointer_path();
    let default_root = default_recordings_root();
    set_recordings_root_override_at(&pointer, &default_root, target)
}

/// Root directory for live and retained recordings across all simulators.
///
/// Resolution order:
/// 1. `BONO_RECORDINGS_DIR` environment variable if set and non-empty.
/// 2. Shared pointer file (`%LOCALAPPDATA%\bono\recordings_dir` on Windows).
/// 3. Default (`%LOCALAPPDATA%\bono\recordings` on Windows, or `fallback`).
pub fn recordings_root_with_fallback(fallback: PathBuf) -> PathBuf {
    let env = std::env::var_os("BONO_RECORDINGS_DIR");
    let pointer = recordings_dir_pointer_path_with_fallback(&fallback);
    let default_root = default_recordings_root_with_fallback(fallback);
    resolve_recordings_root(env.as_deref(), Some(&pointer), default_root)
}

/// Root directory for recordings, falling back to `<temp_dir>/bono/recordings`.
pub fn recordings_root() -> PathBuf {
    recordings_root_with_fallback(std::env::temp_dir().join("bono").join("recordings"))
}

/// Directory for a single simulator (`lmu`, `iracing`, `raceroom`).
pub fn recordings_dir(sim: &str) -> PathBuf {
    recordings_root().join(sim)
}

#[cfg(windows)]
fn windows_local_app_data() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
    };

    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `FOLDERID_LocalAppData` is a valid KNOWNFOLDERID and `raw` receives a CoTaskMem-allocated
    // NUL-terminated UTF-16 string on success (HRESULT >= 0).
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &mut raw) };
    if hr < 0 || raw.is_null() {
        return None;
    }
    let path = unsafe {
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw, len);
        let os = OsString::from_wide(slice);
        CoTaskMemFree(raw.cast());
        PathBuf::from(os)
    };
    Some(path)
}

/// Whether process `pid` is currently alive.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE},
            System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        };
        // SAFETY: standard Win32 handle lifecycle.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
        }
        let Ok(pid) = std::ffi::c_int::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 performs only an existence/permission check.
        let rc = unsafe { kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

/// Reads and parses `active.json` in `dir`, if present and valid JSON.
pub fn read_active(dir: &Path) -> Option<ActiveRecording> {
    let bytes = fs::read(dir.join(ACTIVE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Validates that `name` is a single filename component (no separators, no `..`) ending in
/// `.live.db` or `.db`.
fn is_safe_recording_filename(name: &str) -> bool {
    if name.contains('/') || name.contains('\\') || !(name.ends_with(LIVE_SUFFIX) || name.ends_with(".db")) {
        return false;
    }
    let path = Path::new(name);
    let mut components = path.components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(c)), None) if c == OsStr::new(name)
    )
}

/// Returns the active recording path in `dir` if `active.json` parses cleanly, names a safe sibling
/// file that exists, and its writer `pid` is alive.
pub fn active_database(dir: &Path) -> Option<PathBuf> {
    let active = read_active(dir)?;
    if !is_safe_recording_filename(&active.file) || !is_pid_alive(active.pid) {
        return None;
    }
    let path = dir.join(&active.file);
    path.is_file().then_some(path)
}

/// Sibling `.discard` marker path for a recording database file (`<file>.discard`).
pub fn discard_marker_path(db: &Path) -> PathBuf {
    let mut os = db.as_os_str().to_owned();
    os.push(DISCARD_SUFFIX);
    PathBuf::from(os)
}

/// Removes a recording file and its `-wal`, `-shm`, and `-bvlock` companions. Fails if the main
/// file is still open (e.g., Windows sharing violation); missing files count as removed.
pub fn remove_recording_files(db: &Path) -> std::io::Result<()> {
    let mut result = Ok(());
    for suffix in ["", "-wal", "-shm", "-bvlock"] {
        let mut target = db.as_os_str().to_owned();
        target.push(suffix);
        match fs::remove_file(Path::new(&target)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if suffix.is_empty() => return Err(e),
            Err(e) => {
                if result.is_ok() {
                    result = Err(e);
                }
            }
        }
    }
    result
}

/// Returns the newest recording file (`*.live.db` or `*.db`) in `dir`, preferring the active one
/// when present. Useful for tests and tooling inspecting a recording folder after `Recorder` stops.
pub fn latest_recording(dir: &Path) -> Option<PathBuf> {
    if let Some(active) = active_database(dir) {
        return Some(active);
    }
    let mut candidates: Vec<(SystemTime, String, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            if !(name.ends_with(LIVE_SUFFIX) || name.ends_with(".db")) {
                return None;
            }
            let path = e.path();
            if !path.is_file() {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().unwrap_or(UNIX_EPOCH);
            Some((mtime, name, path))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.pop().map(|(_, _, path)| path)
}

fn unique_live_filename(dir: &Path) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let (year, month, day, hour, min, sec) = utc_ymdhms(secs);
    let pid = std::process::id();
    for _ in 0..1000 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(secs);
        hasher.write_u32(now.subsec_nanos());
        hasher.write_u32(pid);
        hasher.write_u64(seq);
        let suffix = (hasher.finish() as u32) ^ seq as u32;
        let name = format!(
            "{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}Z-{suffix:08x}{LIVE_SUFFIX}"
        );
        if !dir.join(&name).exists() {
            return name;
        }
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}Z-{seq:08x}{LIVE_SUFFIX}")
}

/// Howard Hinnant's civil-from-days UTC decomposition from Unix seconds.
fn utc_ymdhms(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let rem = (unix_secs % 86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32, hour, min, sec)
}

fn publish_active_json(dir: &Path, file_name: &str) -> std::io::Result<()> {
    let started_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let active = ActiveRecording {
        file: file_name.to_owned(),
        pid: std::process::id(),
        started_at_unix,
    };
    let bytes = serde_json::to_vec(&active).map_err(std::io::Error::other)?;
    let tmp = dir.join("active.json.tmp");
    let dst = dir.join(ACTIVE_FILE);
    fs::write(&tmp, bytes)?;
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp, &dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap())
}

fn remove_active_json_if_owned(dir: &Path, owned_file: &Path) {
    let Some(file_name) = owned_file.file_name().and_then(OsStr::to_str) else {
        return;
    };
    if let Some(current) = read_active(dir)
        && current.file == file_name
        && current.pid == std::process::id()
    {
        let _ = fs::remove_file(dir.join(ACTIVE_FILE));
    }
}

/// Parses leading `YYYYMMDD-HHMMSSZ` from a recording filename into Unix seconds.
pub fn recording_timestamp_unix(name: &str) -> Option<u64> {
    let b = name.as_bytes();
    if b.len() < 16 || b[8] != b'-' || b[15] != b'Z' {
        return None;
    }
    let parse_u64 = |range: std::ops::Range<usize>| -> Option<u64> {
        std::str::from_utf8(&b[range]).ok()?.parse().ok()
    };
    let year = parse_u64(0..4)? as i64;
    let month = parse_u64(4..6)?;
    let day = parse_u64(6..8)?;
    let hour = parse_u64(9..11)?;
    let min = parse_u64(11..13)?;
    let sec = parse_u64(13..15)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59
    {
        return None;
    }
    // Howard Hinnant's civil-from/to-days algorithm (Gregorian calendar).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3_600 + min * 60 + sec)
}

/// Opponents are recorded at every Nth update of each car (the player's car at every update), to keep
/// the database small. The app writes the pilot's choice to settings.json.
pub const DEFAULT_OPPONENT_FREQUENCY: u32 = 5;
/// How often opponents' wheels are recorded, in Hz of session time, with the same aim: four rows an
/// update, of figures that mostly change slowly (the player's wheels at every update). Set in
/// settings.json too.
pub const DEFAULT_OPPONENT_WHEEL_HZ: f64 = 0.25;
pub const MIN_OPPONENT_WHEEL_HZ: f64 = 0.2;
pub const MAX_OPPONENT_WHEEL_HZ: f64 = 0.5;

/// Drops updates rather than growing without limit if the writer ever falls behind.
const MAX_QUEUED_TELEMETRY: usize = 50_000;
const MAX_QUEUED_SCORING: usize = 100;
/// The writer takes what's queued at most this often, so updates arriving close together share a
/// transaction: each commit rewrites the tables' last, part-filled pages into the WAL, however few
/// rows it adds. Short next to the spotter's poll (33 ms by default) and the calls it makes from
/// the rows, which wait this much longer at most. Not when stopping or clearing.
const BATCH_EVERY: Duration = Duration::from_millis(50);
/// The most telemetry updates in a transaction. A backlog (the disk stalled) is written this many
/// at a time, about 1.2 MB with their wheels: well within SQLite's default 2 MB page cache and its
/// checkpoint every 4 MB of WAL, which a single transaction of the whole backlog would hold up.
/// About 2 s of a full LMU grid, so updates never reach it otherwise.
const MAX_BATCH_TELEMETRY: usize = 1_000;
/// How often the writer looks for a new settings.json.
const SETTINGS_CHECK: Duration = Duration::from_secs(2);

/// Deletes the legacy `telemetry.db` in `dir`, with its WAL companions, if it can.
pub fn remove_database(dir: &Path) {
    let _ = try_remove_database(dir);
}

/// Deletes the legacy `telemetry.db` in `dir`, with its WAL companions. Fails while anything still
/// has it open. Missing files count as deleted.
pub fn try_remove_database(dir: &Path) -> std::io::Result<()> {
    remove_recording_files(&dir.join(DATABASE))
}

/// Clonable handle for background pollers (e.g., LMU's web API thread) to push forecast and event
/// updates into a [`Recorder`] without borrowing it. Becomes a no-op once the recorder stops.
#[derive(Clone)]
pub struct RecorderSink {
    shared: Arc<Shared>,
}

impl RecorderSink {
    pub fn push_forecast(&self, points: Vec<bono_forecast_point>) {
        if self.shared.failed.load(Ordering::Relaxed) || self.shared.stop.load(Ordering::Relaxed) {
            return;
        }
        lock(&self.shared.queue).forecast = Some(points);
        self.shared.wake.notify_one();
    }

    pub fn push_event(&self, event: Event) {
        if self.shared.failed.load(Ordering::Relaxed) || self.shared.stop.load(Ordering::Relaxed) {
            return;
        }
        lock(&self.shared.queue).event = Some(event);
        self.shared.wake.notify_one();
    }

    /// Session time of the last scoring update pushed to the recorder.
    pub fn session_time(&self) -> f64 {
        f64::from_bits(self.shared.session_time.load(Ordering::Relaxed))
    }
}

/// Signals completion when dropped, even if the worker thread panics.
struct SignalOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        let (done, cv) = &*self.0;
        *lock(done) = true;
        cv.notify_all();
    }
}

pub struct Recorder {
    dir: PathBuf,
    shared: Arc<Shared>,
    tracking: Mutex<Tracking>,
    thread: Option<JoinHandle<()>>,
    /// The last setup pushed, for a restarted writer: no game sends it again until it changes
    setup: Mutex<Option<(Setup, Pushed)>>,
}

impl Recorder {
    /// Starts recording into a fresh unique `.live.db` `bvfs` container in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Self::start(dir, None, None, 0.0)
    }

    #[cfg(test)]
    fn new_with_hooks(
        dir: impl Into<PathBuf>,
        after_write: Option<Box<dyn FnMut() + Send>>,
        fail_next_rotate: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Self::start_inner(dir, None, None, 0.0, after_write, fail_next_rotate)
    }

    /// Restarts a stopped writer, resuming the same `.live.db` container if one was already open.
    pub fn restart(&mut self) -> std::io::Result<()> {
        if !self.failed() {
            return Ok(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let session = lock(&self.shared.session).clone();
        let queue = {
            let old = lock(&self.shared.queue);
            Queue {
                epoch: old.epoch,
                boundaries: old.boundaries.clone(),
                clear: old.clear,
                clear_requests: old.clear_requests,
                ..Queue::default()
            }
        };
        // `clear()` already wipes `self.setup`, so any setup present here belongs to the new
        // weekend (or current session after a user Clear) and must survive a failed rotation.
        let setup = lock(&self.setup).clone();
        let resume_file = (!queue.clear)
            .then(|| lock(&self.shared.active_path).clone())
            .flatten();
        // If rotating away from the old file, clear its `active.json` ownership now so a
        // subsequent fresh-open failure cannot leak a stale live-PID pointer on drop.
        if queue.clear
            && let Some(old) = lock(&self.shared.active_path).take()
        {
            remove_active_json_if_owned(&self.dir, &old);
        }
        let mut restarted = Self::start(
            self.dir.clone(),
            resume_file,
            Some(queue),
            f64::from_bits(self.shared.session_time.load(Ordering::Relaxed)),
        )?;
        std::mem::swap(
            restarted
                .tracking
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
            self.tracking
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        restarted.shared.player_id.store(
            self.shared.player_id.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        // Hand ownership of `active_path` to the restarted recorder before dropping `self` so old
        // `Recorder::drop` cannot remove the `active.json` the new writer just published.
        *lock(&self.shared.active_path) = None;
        *self = restarted;
        *lock(&self.shared.session) = session;
        if let Some((setup, pushed)) = setup {
            self.queue_setup(setup, pushed);
        }
        Ok(())
    }

    /// Carries on from `queue` if given (its epoch, and what was waiting to be done), or starts an
    /// epoch. `session_time` is where the session is, as far as the scoring said.
    fn start(
        dir: PathBuf,
        resume_file: Option<PathBuf>,
        queue: Option<Queue>,
        session_time: f64,
    ) -> std::io::Result<Self> {
        Self::start_inner(
            dir,
            resume_file,
            queue,
            session_time,
            #[cfg(test)]
            None,
            #[cfg(test)]
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn start_inner(
        dir: PathBuf,
        resume_file: Option<PathBuf>,
        queue: Option<Queue>,
        session_time: f64,
        #[cfg(test)] after_write: Option<Box<dyn FnMut() + Send>>,
        #[cfg(test)] fail_next_rotate: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        let settings = Settings::read(&dir.join(SETTINGS));
        let mut discard_resume: Option<PathBuf> = None;
        let mut resume_file = resume_file;
        let mut queue = match queue {
            Some(mut queue) => {
                if !queue.clear
                    && let Some(clear) = settings.clear
                    && clear != 0
                    && clear != queue.clear_requests
                {
                    queue.clear_requests = clear;
                    queue.clear = true;
                    queue.epoch = next_epoch(queue.epoch);
                    queue.boundaries.clear();
                    queue.boundaries.push((queue.epoch, EpochReason::Cleared));
                    discard_resume = resume_file.take();
                }
                queue
            }
            None => {
                let epoch = next_epoch(0);
                Queue {
                    epoch,
                    boundaries: vec![(epoch, EpochReason::Start)],
                    clear_requests: settings.clear.unwrap_or(0),
                    ..Queue::default()
                }
            }
        };
        // Kept true until the writer finishes opening/reopening its initial database and enters
        // the write loop, so `flush()` never returns before `active_path` is published.
        queue.writing = true;
        let exit = Arc::new((Mutex::new(false), Condvar::new()));
        let shared = Arc::new(Shared {
            queue: Mutex::new(queue),
            wake: Condvar::new(),
            flushed: Condvar::new(),
            opponent_frequency: AtomicU32::new(settings.opponent_frequency),
            opponent_wheel_rate: AtomicU64::new(settings.opponent_wheel_rate.to_bits()),
            player_id: AtomicI64::new(-1),
            session_time: AtomicU64::new(session_time.to_bits()),
            session: Mutex::new((None, None)),
            active_path: Mutex::new(resume_file.clone()),
            failed: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            exit: exit.clone(),
            #[cfg(test)]
            transactions: Default::default(),
        });

        let thread = std::thread::Builder::new()
            .name("bono recorder".into())
            .spawn({
                let shared = shared.clone();
                let mut writer = Writer {
                    dir: dir.clone(),
                    resume_file,
                    discard_resume,
                    settings_path: dir.join(SETTINGS),
                    settings_modified: None,
                    // Before anything is written: a clear the app asked for while the writer was
                    // down comes first
                    next_settings_check: Instant::now(),
                    #[cfg(test)]
                    after_write,
                    #[cfg(test)]
                    fail_next_rotate,
                };
                move || {
                    let _signal = SignalOnDrop(exit);
                    let result = catch_unwind(AssertUnwindSafe(|| writer.run(&shared)));
                    if !matches!(result, Ok(Ok(()))) {
                        shared.failed.store(true, Ordering::Relaxed);
                    }
                    lock(&shared.queue).writing = false;
                    shared.flushed.notify_all();
                }
            })?;

        Ok(Self {
            dir,
            shared,
            tracking: Mutex::new(Tracking::default()),
            thread: Some(thread),
            setup: Mutex::new(None),
        })
    }

    /// Clonable handle for pushing forecast and event updates from another thread.
    pub fn sink(&self) -> RecorderSink {
        RecorderSink {
            shared: self.shared.clone(),
        }
    }

    /// The `.live.db` container currently published by this recorder, if initialized.
    pub fn active_path(&self) -> Option<PathBuf> {
        lock(&self.shared.active_path).clone()
    }

    /// Signals the writer thread to stop without waiting.
    pub fn stop(&self) {
        // Short-circuit repeat calls so shutdown stays within its wall-clock budget, and store
        // `stop` before touching `queue` so a thread the OS already killed holding `queue` cannot
        // hang exit; the wall-clock-bounded `try_lock` still prevents a lost condvar wakeup.
        if self.shared.stop.swap(true, Ordering::AcqRel) {
            self.shared.wake.notify_one();
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(20);
        for attempt in 0u32.. {
            if !matches!(
                self.shared.queue.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            if attempt < 4 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.shared.wake.notify_one();
    }

    /// Waits until the writer thread finishes or `deadline` passes. Joins the thread and returns
    /// `true` if it exited in time; otherwise detaches the thread handle and returns `false`.
    pub fn wait_until(&mut self, deadline: Instant) -> bool {
        self.stop();
        let (done_lock, cv) = &*self.shared.exit;
        let mut done = lock(done_lock);
        while !*done {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, timeout) = cv
                .wait_timeout(done, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            done = guard;
            if timeout.timed_out() {
                break;
            }
        }
        let finished = *done;
        drop(done);
        if let Some(thread) = self.thread.take()
            && finished
        {
            let _ = catch_unwind(AssertUnwindSafe(|| thread.join()));
        }
        finished
    }

    /// Waits until the writer has committed all currently queued updates (or stops/fails).
    pub fn flush(&self) {
        let mut queue = lock(&self.shared.queue);
        queue.flush_requested = true;
        self.shared.wake.notify_one();
        while !self.shared.failed.load(Ordering::Relaxed)
            && !self.shared.stop.load(Ordering::Relaxed)
            && (!queue.is_empty()
                || queue.clear
                || queue.writing
                || lock(&self.shared.active_path).is_none())
        {
            let (guard, _) = self
                .shared
                .flushed
                .wait_timeout(queue, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner);
            queue = guard;
        }
    }

    #[inline]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the writer stopped on an error: nothing more is recorded.
    #[inline]
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }

    /// Whether the car is the one the player drives, as of the last scoring update.
    #[inline]
    pub fn is_player(&self, vehicle_id: i64) -> bool {
        vehicle_id == self.shared.player_id.load(Ordering::Relaxed)
    }

    /// The car the player drives as of the last scoring update, `None` when no car is theirs.
    #[inline]
    pub fn player(&self) -> Option<i64> {
        Some(self.shared.player_id.load(Ordering::Relaxed)).filter(|id| *id >= 0)
    }

    /// Called for every telemetry update of every car, before converting it: moves the car on, and
    /// returns whether this update is recorded (opponents are kept at every Nth update). If it is,
    /// pass it to `push_telemetry` next.
    pub fn wants_telemetry(&self, vehicle_id: i64, session_time: f64, speed: f64) -> bool {
        if self.failed() {
            return false;
        }

        let mut tracking = lock(&self.tracking);
        // A replay isn't recorded: see `push_scoring`. Nor is telemetry from well before the
        // scoring: a replay's before its scoring says so, or a restart's before its scoring starts
        // the epoch it belongs in
        if tracking.replay
            || tracking
                .scoring_time
                .is_some_and(|scoring| session_time < scoring - 1.0)
        {
            return false;
        }
        tracking.advance(vehicle_id, session_time, speed);
        if self.is_player(vehicle_id) {
            tracking.kept.insert(vehicle_id);
            return true;
        }

        let frequency = self
            .shared
            .opponent_frequency
            .load(Ordering::Relaxed)
            .max(1);
        let updates = tracking.opponent_updates.entry(vehicle_id).or_default();
        let keep = *updates % frequency == 0;
        *updates = updates.wrapping_add(1);
        if keep {
            tracking.kept.insert(vehicle_id);
        }
        return keep;
    }

    /// Queues a telemetry update `wants_telemetry` kept. Fills in `is_player`, and `lap_distance`
    /// when the simulator doesn't give it, estimated from the scoring updates.
    pub fn push_telemetry(&self, telemetry: &bono_telemetry) {
        // Held until it's queued: an epoch started meanwhile (on another thread) would have it
        // tagged with the new epoch but filled in from the old one
        let mut tracking = lock(&self.tracking);
        // Only what `wants_telemetry` kept in this epoch: one started since (on another thread) is
        // another timeline's, which the update isn't part of
        let kept = tracking
            .kept
            .remove(&telemetry.vehicle_id.get().unwrap_or(-1));
        if tracking.replay || !kept {
            return;
        }
        let mut telemetry = *telemetry;
        let vehicle = telemetry.vehicle_id.get();
        let player = self.shared.player_id.load(Ordering::Relaxed);
        telemetry.is_player = vehicle.map(|vehicle| vehicle == player).into();
        if telemetry.lap_distance.get().is_none()
            && let Some(vehicle) = vehicle
        {
            telemetry.lap_distance = tracking
                .lap_distances
                .get(&vehicle)
                .map(|lap| lap.distance)
                .into();
        }

        let mut queue = lock(&self.shared.queue);
        if queue.telemetry.len() >= MAX_QUEUED_TELEMETRY {
            return;
        }
        let epoch = queue.epoch;
        queue.telemetry.push_back((epoch, telemetry));
        drop(queue);
        drop(tracking);
        self.shared.wake.notify_one();
    }

    /// Queues a scoring update: the session and every car's standing.
    ///
    /// Starts an epoch when the session's identity (track, type and number) changes, or its clock
    /// goes back more than a second. A replay (a car under replay control) isn't recorded; once it
    /// ends, recording carries on in the same epoch only if the session is the same and its clock
    /// hasn't gone back, and starts another otherwise.
    pub fn push_scoring(&self, session: bono_session_info, standings: Vec<bono_standing>) {
        if self.failed() {
            return;
        }

        let session_time = session.session_time.get().unwrap_or(0.0);
        let replay = standings
            .iter()
            .any(|standing| standing.control.as_deref() == Some("replay"));

        // Held until it's queued: an epoch started meanwhile (on another thread) would have this
        // session's scoring open it, and its player taken for the new session's
        let mut tracking = lock(&self.tracking);
        {
            if replay {
                tracking.replay = true;
                return;
            }
            let mut key = SessionKey::of(&session);
            let other_session = tracking
                .session_key
                .as_ref()
                .is_some_and(|last| last.differs(&key));
            let went_back = session
                .session_time
                .get()
                .zip(tracking.scoring_time)
                .is_some_and(|(time, last)| time < last - 1.0);
            // A field an update leaves out is still what it was, for telling the next one apart
            if !other_session && let Some(last) = &tracking.session_key {
                key.fill_from(last);
            }
            let after_replay = std::mem::take(&mut tracking.replay);
            let reason = if other_session {
                Some(EpochReason::Session)
            } else if went_back && after_replay {
                Some(EpochReason::Replay)
            } else if went_back {
                Some(EpochReason::ClockRollback)
            } else {
                None
            };
            if let Some(reason) = reason {
                let mut queue = lock(&self.shared.queue);
                self.start_epoch(&mut tracking, &mut queue, reason);
            }
            tracking.scored_start = reason;
            tracking.session_key = Some(key);
            if let Some(time) = session.session_time.get() {
                tracking.scoring_time = Some(tracking.scoring_time.map_or(time, |t| t.max(time)));
            }

            // Where each car is now, for the telemetry updates until the next scoring update
            tracking.track_length = session.track_length.get().unwrap_or(0.0);
            for standing in &standings {
                if let (Some(vehicle), Some(distance)) =
                    (standing.vehicle_id.get(), standing.lap_distance.get())
                {
                    let time = standing.session_time.get().unwrap_or(session_time);
                    tracking
                        .lap_distances
                        .insert(vehicle, LapDistance { distance, time });
                }
            }
        }

        self.shared
            .session_time
            .store(session_time.to_bits(), Ordering::Relaxed);
        *lock(&self.shared.session) = (
            session.session_type.as_deref().map(str::to_owned),
            session.session_number.get(),
        );

        // A dropped update doesn't say which car is the player's: telemetry would be flagged as theirs
        // with no scoring to go with it. The epoch it may have started stays, with no player yet
        let mut queue = lock(&self.shared.queue);
        if queue.scoring.len() >= MAX_QUEUED_SCORING {
            return;
        }

        // No car is the player's (spectating, a replay): no telemetry is flagged as theirs, rather
        // than the car that has the player's last id
        if !standings.is_empty() {
            let player = standings
                .iter()
                .find(|standing| standing.is_player.get() == Some(true))
                .and_then(|standing| standing.vehicle_id.get())
                .unwrap_or(-1);
            self.shared.player_id.store(player, Ordering::Relaxed);
        }

        let epoch = queue.epoch;
        queue.scoring.push((epoch, session, standings));
        drop(queue);
        drop(tracking);
        self.shared.wake.notify_one();
    }

    /// Queues the player's setup, for the player and session the last scoring update named, and
    /// written only if it changed (see `SetupWriter`). A newer one replaces one still waiting.
    pub fn push_setup(&self, setup: Setup) {
        let player = self.shared.player_id.load(Ordering::Relaxed);
        let (session_type, session_number) = lock(&self.shared.session).clone();
        let pushed = Pushed {
            vehicle: Some(player).filter(|id| *id >= 0),
            session_time: f64::from_bits(self.shared.session_time.load(Ordering::Relaxed)),
            session_type,
            session_number,
        };
        self.queue_setup(setup, pushed);
    }

    /// Kept for a restarted writer too, as no game sends its setup again until it changes. Queued
    /// in the epoch it's pushed in, after the telemetry already waiting.
    fn queue_setup(&self, setup: Setup, pushed: Pushed) {
        *lock(&self.setup) = Some((setup.clone(), pushed.clone()));
        if self.failed() {
            return;
        }
        let mut queue = lock(&self.shared.queue);
        let after = queue.telemetry.len();
        queue.setup = Some((queue.epoch, setup, pushed, after));
        drop(queue);
        self.shared.wake.notify_one();
    }

    /// Queues the event's sessions and rules, written only if they changed (see `EventWriter`). A
    /// newer one replaces one still waiting.
    pub fn push_event(&self, event: Event) {
        if self.failed() {
            return;
        }
        lock(&self.shared.queue).event = Some(event);
        self.shared.wake.notify_one();
    }

    /// Queues a weather forecast snapshot (see `ForecastWriter`). A newer one replaces one still
    /// waiting.
    pub fn push_forecast(&self, points: Vec<bono_forecast_point>) {
        if self.failed() {
            return;
        }
        lock(&self.shared.queue).forecast = Some(points);
        self.shared.wake.notify_one();
    }

    /// Starts an epoch: the updates queued from now on are another session's, or another part of
    /// the timeline. For adapters that know (a session starting, the clock jumping); the recorder
    /// also starts one itself from the scoring, see `push_scoring`. What's known about the cars
    /// goes, as the new session's cars aren't the old one's until scoring says so.
    pub fn begin_epoch(&self, reason: EpochReason) {
        let mut tracking = lock(&self.tracking);
        let mut queue = lock(&self.shared.queue);
        // The scoring told first, for the same reason, and nothing's been scored since: the
        // adapter is telling the same start (a game that scores a session before saying it
        // started). For another reason (a restart's clock going back, then the game saying a
        // session started) it's an epoch of its own, whichever came first
        if tracking.scored_start.take() == Some(reason) {
            return;
        }
        self.start_epoch(&mut tracking, &mut queue, reason);
        drop(queue);
        drop(tracking);
        self.shared.wake.notify_one();
    }

    /// The epoch updates are queued in now.
    pub fn epoch(&self) -> i64 {
        lock(&self.shared.queue).epoch
    }

    /// With both locks held (tracking's, then the queue's), so nothing is queued half in the old
    /// epoch and half in the new. The caller wakes the writer once they're released.
    fn start_epoch(&self, tracking: &mut Tracking, queue: &mut Queue, reason: EpochReason) {
        // A replay still playing still isn't recorded, whatever starts
        *tracking = Tracking {
            replay: tracking.replay,
            ..Tracking::default()
        };
        self.shared.player_id.store(-1, Ordering::Relaxed);
        queue.epoch = next_epoch(queue.epoch);
        let epoch = queue.epoch;
        queue.boundaries.push((epoch, reason));
    }

    /// How many scoring updates wait to be written. Past `MAX_QUEUED_SCORING`, new ones are
    /// dropped: something replaying a game faster than it runs can wait for room.
    pub fn queued_scoring(&self) -> usize {
        lock(&self.shared.queue).scoring.len()
    }

    /// Deletes everything recorded so far (on the writer thread, soon after), e.g. when a session
    /// ends. What's known about the cars goes too: until the next scoring update, the new
    /// session's cars aren't taken for the old one's (the player's id, where each car was).
    ///
    /// Starts an epoch too, so readers following the last one notice.
    pub fn clear(&self) {
        *lock(&self.setup) = None;
        let mut tracking = lock(&self.tracking);
        let mut queue = lock(&self.shared.queue);
        queue.telemetry.clear();
        queue.scoring.clear();
        queue.boundaries.clear();
        queue.setup = None;
        // The last event's and forecast's: the next ones are pushed after the clear
        queue.event = None;
        queue.forecast = None;
        queue.clear = true;
        // In the same breath as the clear: the writer never clears without the epoch that follows
        self.start_epoch(&mut tracking, &mut queue, EpochReason::Cleared);
        drop(queue);
        drop(tracking);
        self.shared.wake.notify_one();
    }
}

impl Drop for Recorder {
    /// Flushes at most one bounded batch (`<= MAX_BATCH_TELEMETRY`), then stops.
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop();
            // Joining a thread the system already ended (a game closing its plugins as it exits,
            // after every other thread is gone) can panic. It's caught here: a panic leaving this
            // drop could meet another one while unwinding, which aborts the game
            let _ = catch_unwind(AssertUnwindSafe(|| thread.join()));
        }
        // If the writer thread exited (including via error or panic, and not detached on a bounded
        // shutdown timeout), apply any final pending user Clear and clear `active.json` so an
        // in-process recorder never leaves a stale live-PID pointer behind.
        if *lock(&self.shared.exit.0)
            && let Some(active) = lock(&self.shared.active_path).clone()
            && let Some(dir) = active.parent()
        {
            if pending_user_clear(&self.dir.join(SETTINGS), &self.shared) {
                let _ = fs::write(discard_marker_path(&active), b"");
            }
            remove_active_json_if_owned(dir, &active);
        }
    }
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    flushed: Condvar,
    opponent_frequency: AtomicU32,
    /// In Hz (an `f64`)
    opponent_wheel_rate: AtomicU64,
    /// -1 before the first scoring update with the player's car
    player_id: AtomicI64,
    /// The session time of the last scoring update (an `f64`)
    session_time: AtomicU64,
    /// The last scoring update's session type and number, for when a setup was written
    session: Mutex<(Option<String>, Option<i64>)>,
    /// The `.live.db` container currently open (kept on failure so `restart()` resumes the same file)
    active_path: Mutex<Option<PathBuf>>,
    failed: AtomicBool,
    /// Set before touching `queue` (followed by a bounded `try_lock` + `notify_one`), so a thread
    /// the OS already terminated while holding `queue` cannot hang exit, while healthy threads
    /// still wake immediately without missing the condvar notification.
    stop: AtomicBool,
    /// Signalled once the writer thread exits (even on panic), for bounded shutdown waits
    exit: Arc<(Mutex<bool>, Condvar)>,
    /// Write transactions committed, for tests of the batching
    #[cfg(test)]
    transactions: std::sync::atomic::AtomicUsize,
}

/// What's waiting to be written, each update with the epoch it was queued in.
#[derive(Default)]
struct Queue {
    /// The epoch updates are queued in now
    epoch: i64,
    /// Epochs started since the last write, and why
    boundaries: Vec<(i64, EpochReason)>,
    /// Taken from the front: a backlog a batch at a time
    telemetry: VecDeque<(i64, bono_telemetry)>,
    scoring: Vec<(i64, bono_session_info, Vec<bono_standing>)>,
    /// The player's setup, the latest pushed: its epoch, and how much telemetry was waiting before it
    setup: Option<(i64, Setup, Pushed, usize)>,
    /// The event's sessions and rules, the latest pushed. Not an epoch's: it's the whole event's
    event: Option<Event>,
    /// Latest forecast points pushed by the web poller
    forecast: Option<Vec<bono_forecast_point>>,
    /// `clear` was called: the writer rotates to a fresh `.live.db` container
    clear: bool,
    /// The app's last clear request seen in settings.json
    clear_requests: i64,
    /// True while the writer is actively committing a popped batch
    writing: bool,
    /// Set by `Recorder::flush()` to skip the `BATCH_EVERY` wait
    flush_requested: bool,
}

impl Queue {
    fn is_empty(&self) -> bool {
        self.telemetry.is_empty()
            && self.scoring.is_empty()
            && self.boundaries.is_empty()
            && self.setup.is_none()
            && self.event.is_none()
            && self.forecast.is_none()
    }
}

/// The player and session a setup was pushed for, as the last scoring update named them.
#[derive(Debug, Clone, Default, PartialEq)]
struct Pushed {
    vehicle: Option<i64>,
    session_time: f64,
    session_type: Option<String>,
    session_number: Option<i64>,
}

/// The epoch after `previous`. From the clock, so a recording made again (the game restarted) is
/// unlikely to reuse a reader's last epoch, and never going back within a recording.
fn next_epoch(previous: i64) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_micros()).unwrap_or(i64::MAX - 1)
        });
    now.max(previous.saturating_add(1))
}

/// What identifies a session in its scoring. Fields a simulator leaves out (or doesn't fill yet)
/// don't count as a change.
#[derive(Clone, Debug, Default, PartialEq)]
struct SessionKey {
    track: Option<String>,
    session_type: Option<String>,
    session_number: Option<i64>,
}

impl SessionKey {
    fn of(session: &bono_session_info) -> Self {
        Self {
            // Empty is as good as left out (a session still loading)
            track: session
                .track
                .as_deref()
                .filter(|track| !track.is_empty())
                .map(str::to_owned),
            session_type: session
                .session_type
                .as_deref()
                .filter(|kind| !kind.is_empty())
                .map(str::to_owned),
            session_number: session.session_number.get(),
        }
    }

    /// Takes what this leaves out from `last`.
    fn fill_from(&mut self, last: &Self) {
        self.track = self.track.take().or_else(|| last.track.clone());
        self.session_type = self
            .session_type
            .take()
            .or_else(|| last.session_type.clone());
        self.session_number = self.session_number.or(last.session_number);
    }

    fn differs(&self, other: &Self) -> bool {
        fn differ<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
            matches!((a, b), (Some(a), Some(b)) if a != b)
        }
        differ(&self.track, &other.track)
            || differ(&self.session_type, &other.session_type)
            || differ(&self.session_number, &other.session_number)
    }
}

/// What the recorder follows of the epoch being recorded.
///
/// Telemetry may have no distance around the lap (LMU's doesn't), scoring (five times a second)
/// does. A telemetry update's is then the car's last scoring distance plus speed x time for every
/// telemetry update since.
#[derive(Default)]
struct Tracking {
    track_length: f64,
    lap_distances: HashMap<i64, LapDistance>,
    /// Updates seen per opponent, for keeping every Nth
    opponent_updates: HashMap<i64, u32>,
    /// The session the epoch's scoring is about
    session_key: Option<SessionKey>,
    /// The latest session time the epoch's scoring has reached
    scoring_time: Option<f64>,
    /// A replay is playing: nothing is recorded until the scoring is live again
    replay: bool,
    /// Why the scoring started the epoch, if it did and none has been queued since: an adapter
    /// starting one now for the same reason is telling the same start (see `begin_epoch`)
    scored_start: Option<EpochReason>,
    /// The cars `wants_telemetry` kept an update of, until `push_telemetry` queues it: an epoch
    /// starting in between forgets them
    kept: HashSet<i64>,
}

struct LapDistance {
    distance: f64,
    /// The session time it was true at
    time: f64,
}

impl Tracking {
    fn advance(&mut self, vehicle_id: i64, session_time: f64, speed: f64) {
        let Some(lap) = self.lap_distances.get_mut(&vehicle_id) else {
            return;
        };

        // Telemetry a little older than the scoring update keeps its distance
        let dt = session_time - lap.time;
        if dt > 0.0 {
            lap.distance += speed * dt;
            lap.time = session_time;
            // Past the line before scoring says so
            if self.track_length > 0.0 && lap.distance >= self.track_length {
                lap.distance -= self.track_length;
            }
        }
    }
}

/// What the app asks of the recorder, in settings.json.
struct Settings {
    opponent_frequency: u32,
    opponent_wheel_rate: f64,
    /// The app adds one to this to have the recorded data cleared. `None` if the file can't be read
    clear: Option<i64>,
}

impl Settings {
    /// With defaults for what's missing or invalid.
    fn read(path: &Path) -> Self {
        let json = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());

        let field = |name: &str| json.as_ref().and_then(|json| json.get(name)?.as_i64());
        Self {
            opponent_frequency: field("opponent_frequency")
                .map_or(DEFAULT_OPPONENT_FREQUENCY, |n| n.clamp(1, 1000) as u32),
            // A JSON number is always finite
            opponent_wheel_rate: json
                .as_ref()
                .and_then(|json| json.get("opponent_wheel_rate")?.as_f64())
                .map_or(DEFAULT_OPPONENT_WHEEL_HZ, |hz| {
                    hz.clamp(MIN_OPPONENT_WHEEL_HZ, MAX_OPPONENT_WHEEL_HZ)
                }),
            clear: json.as_ref().map(|_| field("clear").unwrap_or(0)),
        }
    }
}

/// The writer thread's state.
struct Writer {
    dir: PathBuf,
    /// Existing `.live.db` to reopen on `Recorder::restart()`, if one was already created
    resume_file: Option<PathBuf>,
    /// Prior `.live.db` superseded by a pending user Clear seen during `restart()`
    discard_resume: Option<PathBuf>,
    settings_path: PathBuf,
    settings_modified: Option<SystemTime>,
    next_settings_check: Instant,
    #[cfg(test)]
    after_write: Option<Box<dyn FnMut() + Send>>,
    #[cfg(test)]
    fail_next_rotate: Arc<AtomicBool>,
}

/// Opens a fresh unique `.live.db` container, initializes WAL + tables + initial epoch inside a
/// single `BEGIN IMMEDIATE` transaction, and atomically publishes `active.json`.
fn open_fresh_database(
    dir: &Path,
    initial_epoch: i64,
    reason: EpochReason,
    shared: &Shared,
) -> rusqlite::Result<(PathBuf, Connection)> {
    let file_name = unique_live_filename(dir);
    let path = dir.join(&file_name);
    let mut conn = open_read_write(&path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        sql::create_tables(&tx)?;
        sql::begin_epoch(&tx, initial_epoch, reason)?;
        tx.commit()?;
    }
    publish_active_json(dir, &file_name)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    *lock(&shared.active_path) = Some(path.clone());
    shared.flushed.notify_all();
    Ok((path, conn))
}

/// Reopens an existing `.live.db` container after a writer restart and re-publishes `active.json`.
fn reopen_database(dir: &Path, path: &Path, shared: &Shared) -> rusqlite::Result<Connection> {
    let conn = open_read_write(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    if let Some(name) = path.file_name().and_then(OsStr::to_str) {
        publish_active_json(dir, name)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    }
    *lock(&shared.active_path) = Some(path.to_path_buf());
    shared.flushed.notify_all();
    Ok(conn)
}

struct SessionWriters<'conn> {
    telemetry: TelemetryWriter<'conn>,
    scoring: ScoringWriter<'conn>,
    forecast: ForecastWriter<'conn>,
    setup: SetupWriter<'conn>,
    event: EventWriter<'conn>,
}

impl<'conn> SessionWriters<'conn> {
    fn new(conn: &'conn Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            telemetry: TelemetryWriter::new(conn)?,
            scoring: ScoringWriter::new(conn)?,
            forecast: ForecastWriter::new(conn)?,
            setup: SetupWriter::new(conn)?,
            event: EventWriter::new(conn)?,
        })
    }
}

enum LoopExit {
    Stopped,
    Rotated {
        path: PathBuf,
        conn: Connection,
        written: Option<i64>,
        setup: Option<(i64, Setup, Pushed, usize)>,
        event: Option<Event>,
        forecast: Option<Vec<bono_forecast_point>>,
        boundaries: Vec<(i64, EpochReason)>,
        telemetry: VecDeque<(i64, bono_telemetry)>,
        scoring: Vec<(i64, bono_session_info, Vec<bono_standing>)>,
    },
}

impl Writer {
    fn run(&mut self, shared: &Shared) -> rusqlite::Result<()> {
        let mut next_batch = Instant::now();
        // The last setup, event, and forecast, re-written after an explicit app Clear rotation
        let mut last_setup: Option<(Setup, Pushed)> = None;
        let mut last_event: Option<Event> = None;
        let mut last_forecast: Option<Vec<bono_forecast_point>> = None;

        // Open initial container (resuming on restart if one already exists and wasn't cleared; a
        // pending clear starts fresh so an unopenable prior container never blocks later weekends).
        let pending_clear = {
            let mut queue = lock(&shared.queue);
            if queue.clear {
                queue.clear = false;
                let cleared_epoch = queue
                    .boundaries
                    .iter()
                    .position(|(_, reason)| *reason == EpochReason::Cleared)
                    .map(|idx| queue.boundaries.remove(idx).0)
                    .unwrap_or(queue.epoch);
                Some(cleared_epoch)
            } else {
                None
            }
        };
        let (mut current_path, mut conn, mut written) = match (pending_clear, self.resume_file.take())
        {
            (Some(cleared_epoch), _) => {
                if let Some(old) = self.discard_resume.take() {
                    if old.is_file() {
                        let _ = fs::write(discard_marker_path(&old), b"");
                    }
                    remove_active_json_if_owned(&self.dir, &old);
                }
                #[cfg(test)]
                if self.fail_next_rotate.swap(false, Ordering::Relaxed) {
                    let mut queue = lock(&shared.queue);
                    queue.clear = true;
                    queue
                        .boundaries
                        .insert(0, (cleared_epoch, EpochReason::Cleared));
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("injected rotation failure".into()),
                    ));
                }
                match open_fresh_database(&self.dir, cleared_epoch, EpochReason::Cleared, shared) {
                    Ok((path, conn)) => (path, conn, Some(cleared_epoch)),
                    Err(e) => {
                        let mut queue = lock(&shared.queue);
                        queue.clear = true;
                        queue
                            .boundaries
                            .insert(0, (cleared_epoch, EpochReason::Cleared));
                        return Err(e);
                    }
                }
            }
            (None, Some(path)) if pending_user_clear(&self.settings_path, shared) => {
                if path.is_file() {
                    let _ = fs::write(discard_marker_path(&path), b"");
                }
                *lock(&shared.active_path) = None;
                remove_active_json_if_owned(&self.dir, &path);
                let cleared_epoch = {
                    let mut queue = lock(&shared.queue);
                    queue.telemetry.clear();
                    queue.scoring.clear();
                    queue.boundaries.clear();
                    queue.epoch = next_epoch(queue.epoch);
                    let epoch = queue.epoch;
                    if let Some((_, s, pushed, _)) = queue.setup.take() {
                        queue.setup = Some((epoch, s, pushed, 0));
                    }
                    epoch
                };
                #[cfg(test)]
                if self.fail_next_rotate.swap(false, Ordering::Relaxed) {
                    let mut queue = lock(&shared.queue);
                    queue.clear = true;
                    queue
                        .boundaries
                        .insert(0, (cleared_epoch, EpochReason::Cleared));
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("injected rotation failure".into()),
                    ));
                }
                match open_fresh_database(&self.dir, cleared_epoch, EpochReason::Cleared, shared) {
                    Ok((new_path, conn)) => (new_path, conn, Some(cleared_epoch)),
                    Err(e) => {
                        let mut queue = lock(&shared.queue);
                        queue.clear = true;
                        queue
                            .boundaries
                            .insert(0, (cleared_epoch, EpochReason::Cleared));
                        return Err(e);
                    }
                }
            }
            (None, Some(path)) if path.is_file() => {
                let conn = reopen_database(&self.dir, &path, shared)?;
                let active = sql::active_epoch(&conn)?.id;
                (path, conn, active)
            }
            (None, _) => {
                let (init_epoch, init_reason) = {
                    let mut queue = lock(&shared.queue);
                    if !queue.boundaries.is_empty() {
                        queue.boundaries.remove(0)
                    } else {
                        (queue.epoch, EpochReason::Start)
                    }
                };
                let (path, conn) =
                    open_fresh_database(&self.dir, init_epoch, init_reason, shared)?;
                (path, conn, Some(init_epoch))
            }
        };

        let mut pending_setup: Option<(i64, Setup, Pushed, usize)> = None;
        let mut pending_event: Option<Event> = None;
        let mut pending_forecast: Option<Vec<bono_forecast_point>> = None;
        let mut pending_boundaries: Vec<(i64, EpochReason)> = Vec::new();
        let mut pending_telemetry: VecDeque<(i64, bono_telemetry)> = VecDeque::new();
        let mut pending_scoring: Vec<(i64, bono_session_info, Vec<bono_standing>)> = Vec::new();

        loop {
            let (step, has_player_rows) = {
                let mut writers = SessionWriters::new(&conn)?;
                let step = self.write_loop(
                    &conn,
                    &current_path,
                    &mut writers,
                    shared,
                    &mut next_batch,
                    &mut written,
                    &mut last_setup,
                    &mut last_event,
                    &mut last_forecast,
                    &mut pending_setup,
                    &mut pending_event,
                    &mut pending_forecast,
                    &mut pending_boundaries,
                    &mut pending_telemetry,
                    &mut pending_scoring,
                );
                let has_player_rows = writers.telemetry.last_player_row().is_some();
                (step, has_player_rows)
            };
            match step {
                Ok(LoopExit::Stopped) => {
                    drop(conn);
                    if pending_user_clear(&self.settings_path, shared) || !has_player_rows {
                        let _ = fs::write(discard_marker_path(&current_path), b"");
                    }
                    remove_active_json_if_owned(&self.dir, &current_path);
                    return Ok(());
                }
                Ok(LoopExit::Rotated {
                    path,
                    conn: new_conn,
                    written: new_written,
                    setup,
                    event,
                    forecast,
                    boundaries,
                    telemetry,
                    scoring,
                }) => {
                    // Close old container ONLY AFTER the new container and active.json are live.
                    drop(conn);
                    if !has_player_rows {
                        let _ = fs::write(discard_marker_path(&current_path), b"");
                    }
                    current_path = path;
                    conn = new_conn;
                    written = new_written;
                    pending_setup = setup;
                    pending_event = event;
                    pending_forecast = forecast;
                    pending_boundaries = boundaries;
                    pending_telemetry = telemetry;
                    pending_scoring = scoring;
                }
                Err(e) => {
                    lock(&shared.queue).writing = false;
                    shared.flushed.notify_all();
                    return Err(e);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_loop(
        &mut self,
        conn: &Connection,
        current_path: &Path,
        writers: &mut SessionWriters<'_>,
        shared: &Shared,
        next_batch: &mut Instant,
        written: &mut Option<i64>,
        last_setup: &mut Option<(Setup, Pushed)>,
        last_event: &mut Option<Event>,
        last_forecast: &mut Option<Vec<bono_forecast_point>>,
        pending_setup: &mut Option<(i64, Setup, Pushed, usize)>,
        pending_event: &mut Option<Event>,
        pending_forecast: &mut Option<Vec<bono_forecast_point>>,
        pending_boundaries: &mut Vec<(i64, EpochReason)>,
        pending_telemetry: &mut VecDeque<(i64, bono_telemetry)>,
        pending_scoring: &mut Vec<(i64, bono_session_info, Vec<bono_standing>)>,
    ) -> rusqlite::Result<LoopExit> {
        let mut telemetry = std::mem::take(pending_telemetry);
        let mut scoring = std::mem::take(pending_scoring);
        let mut boundaries = std::mem::take(pending_boundaries);
        let mut carried_setup = pending_setup.take();
        let mut carried_event = pending_event.take();
        let mut carried_forecast = pending_forecast.take();

        loop {
            let mut stopping = false;
            let (mut clear, mut setup, mut event, mut forecast) = if carried_setup.is_some()
                || carried_event.is_some()
                || carried_forecast.is_some()
                || !telemetry.is_empty()
                || !scoring.is_empty()
                || !boundaries.is_empty()
            {
                (
                    false,
                    carried_setup.take(),
                    carried_event.take(),
                    carried_forecast.take(),
                )
            } else {
                let mut queue = lock(&shared.queue);
                if queue.writing {
                    queue.writing = false;
                    shared.flushed.notify_all();
                }
                let (queue, _) = shared
                    .wake
                    .wait_timeout_while(queue, SETTINGS_CHECK, |queue| {
                        !shared.stop.load(Ordering::Relaxed)
                            && !queue.clear
                            && !queue.flush_requested
                            && queue.is_empty()
                    })
                    .unwrap_or_else(PoisonError::into_inner);
                let (mut queue, _) = shared
                    .wake
                    .wait_timeout_while(
                        queue,
                        next_batch.saturating_duration_since(Instant::now()),
                        |queue| {
                            !shared.stop.load(Ordering::Relaxed)
                                && !queue.clear
                                && !queue.flush_requested
                                && queue.telemetry.len() < MAX_BATCH_TELEMETRY
                        },
                    )
                    .unwrap_or_else(PoisonError::into_inner);

                queue.flush_requested = false;
                stopping = shared.stop.load(Ordering::Relaxed);
                if stopping && queue.is_empty() {
                    queue.writing = false;
                    shared.flushed.notify_all();
                    return Ok(LoopExit::Stopped);
                }
                *next_batch = Instant::now() + BATCH_EVERY;

                let setup = if queue.telemetry.len() > MAX_BATCH_TELEMETRY {
                    telemetry.extend(queue.telemetry.drain(..MAX_BATCH_TELEMETRY));
                    let last = telemetry.back().map_or(i64::MIN, |(epoch, _)| *epoch);
                    scoring.extend(queue.scoring.extract_if(.., |(epoch, ..)| *epoch <= last));
                    boundaries.extend(queue.boundaries.extract_if(.., |(epoch, _)| *epoch <= last));
                    match queue.setup.take() {
                        Some(setup @ (epoch, .., after))
                            if after <= MAX_BATCH_TELEMETRY && epoch <= last =>
                        {
                            Some(setup)
                        }
                        Some((epoch, setup, pushed, after)) => {
                            let after = after.saturating_sub(MAX_BATCH_TELEMETRY);
                            queue.setup = Some((epoch, setup, pushed, after));
                            None
                        }
                        None => None,
                    }
                } else {
                    std::mem::swap(&mut telemetry, &mut queue.telemetry);
                    std::mem::swap(&mut scoring, &mut queue.scoring);
                    std::mem::swap(&mut boundaries, &mut queue.boundaries);
                    queue.setup.take()
                };
                queue.writing = true;
                (
                    std::mem::take(&mut queue.clear),
                    setup,
                    queue.event.take(),
                    queue.forecast.take(),
                )
            };

            if clear {
                *last_setup = None;
                *last_event = None;
                *last_forecast = None;
            }
            if let Some((_, setup, pushed, _)) = &setup {
                *last_setup = Some((setup.clone(), pushed.clone()));
            }
            if let Some(ev) = &event {
                *last_event = Some(ev.clone());
            }
            if let Some(fc) = &forecast {
                *last_forecast = Some(fc.clone());
            }

            // Explicit user Clear via settings.json (skipped while stopping).
            let mut user_clear = false;
            if !stopping && self.check_settings(shared) {
                telemetry.clear();
                scoring.clear();
                boundaries.clear();
                let mut queue = lock(&shared.queue);
                queue.telemetry.clear();
                queue.scoring.clear();
                queue.boundaries.clear();
                queue.clear = false;
                queue.epoch = next_epoch(queue.epoch);
                boundaries.push((queue.epoch, EpochReason::Cleared));
                if let Some((_, s, pushed, _)) = queue.setup.take() {
                    *last_setup = Some((s, pushed));
                }
                if let Some(ev) = queue.event.take() {
                    *last_event = Some(ev);
                }
                if let Some(fc) = queue.forecast.take() {
                    *last_forecast = Some(fc);
                }
                setup = last_setup
                    .clone()
                    .map(|(s, pushed)| (queue.epoch, s, pushed, 0));
                event = last_event.clone();
                forecast = last_forecast.clone();
                clear = true;
                user_clear = true;
            }

            if clear {
                if stopping {
                    let mut queue = lock(&shared.queue);
                    queue.writing = false;
                    shared.flushed.notify_all();
                    return Ok(LoopExit::Stopped);
                }
                let cleared_epoch = boundaries
                    .iter()
                    .find(|(_, reason)| *reason == EpochReason::Cleared)
                    .map(|(epoch, _)| *epoch)
                    .unwrap_or_else(|| lock(&shared.queue).epoch);
                boundaries.retain(|(epoch, _)| *epoch != cleared_epoch);

                #[cfg(test)]
                if self.fail_next_rotate.swap(false, Ordering::Relaxed) {
                    let mut queue = lock(&shared.queue);
                    queue.clear = true;
                    boundaries.insert(0, (cleared_epoch, EpochReason::Cleared));
                    queue.boundaries.splice(0..0, boundaries.drain(..));
                    queue.writing = false;
                    shared.flushed.notify_all();
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("injected rotation failure".into()),
                    ));
                }

                if user_clear {
                    let _ = fs::write(discard_marker_path(current_path), b"");
                }
                match open_fresh_database(&self.dir, cleared_epoch, EpochReason::Cleared, shared) {
                    Ok((new_path, new_conn)) => {
                        return Ok(LoopExit::Rotated {
                            path: new_path,
                            conn: new_conn,
                            written: Some(cleared_epoch),
                            setup,
                            event,
                            forecast,
                            boundaries,
                            telemetry,
                            scoring,
                        });
                    }
                    Err(e) => {
                        let mut queue = lock(&shared.queue);
                        queue.clear = true;
                        boundaries.insert(0, (cleared_epoch, EpochReason::Cleared));
                        queue.boundaries.splice(0..0, boundaries.drain(..));
                        queue.writing = false;
                        shared.flushed.notify_all();
                        return Err(e);
                    }
                }
            }

            #[cfg(test)]
            let mut did_write = false;
            if !telemetry.is_empty()
                || !scoring.is_empty()
                || !boundaries.is_empty()
                || setup.is_some()
            {
                let result = (|| {
                    let tx = conn.unchecked_transaction()?;
                    writers.telemetry.opponent_wheel_rate =
                        f64::from_bits(shared.opponent_wheel_rate.load(Ordering::Relaxed));
                    let mut epochs = boundaries
                        .iter()
                        .map(|(epoch, _)| *epoch)
                        .chain(telemetry.iter().map(|(epoch, _)| *epoch))
                        .chain(scoring.iter().map(|(epoch, ..)| *epoch))
                        .chain(setup.iter().map(|(epoch, ..)| *epoch))
                        .collect::<Vec<_>>();
                    epochs.sort_unstable();
                    epochs.dedup();
                    for epoch in epochs {
                        if written.is_some_and(|w| epoch < w) {
                            continue;
                        }
                        if *written != Some(epoch) {
                            let reason = boundaries
                                .iter()
                                .find(|(start, _)| *start == epoch)
                                .map_or(EpochReason::Resumed, |(_, reason)| *reason);
                            sql::begin_epoch(conn, epoch, reason)?;
                            writers.telemetry.reset();
                            writers.scoring.reset();
                            *written = Some(epoch);
                        }
                        for (i, (_, update)) in
                            (telemetry.iter().enumerate()).filter(|(_, (of, _))| *of == epoch)
                        {
                            if (setup.as_ref())
                                .is_some_and(|(of, .., after)| *of == epoch && i >= *after)
                            {
                                let (_, setup, pushed, _) = setup.take().unwrap();
                                let player_row = writers.telemetry.last_player_row();
                                write_setup(&tx, &mut writers.setup, player_row, setup, pushed)?;
                            }
                            writers.telemetry.write(epoch, update)?;
                        }
                        if (setup.as_ref()).is_some_and(|(of, ..)| *of == epoch) {
                            let (_, setup, pushed, _) = setup.take().unwrap();
                            let player_row = writers.telemetry.last_player_row();
                            write_setup(&tx, &mut writers.setup, player_row, setup, pushed)?;
                        }
                        for (_, session, standings) in
                            scoring.iter_mut().filter(|(of, ..)| *of == epoch)
                        {
                            writers.scoring.write(
                                epoch,
                                std::mem::take(session),
                                std::mem::take(standings),
                            )?;
                        }
                    }
                    if let Some((_, setup, pushed, _)) = setup.take() {
                        let player_row = writers.telemetry.last_player_row();
                        write_setup(&tx, &mut writers.setup, player_row, setup, pushed)?;
                    }
                    tx.commit()?;
                    #[cfg(test)]
                    shared.transactions.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })();
                if let Err(e) = result {
                    let mut queue = lock(&shared.queue);
                    queue.boundaries.splice(0..0, boundaries.drain(..));
                    queue.writing = false;
                    shared.flushed.notify_all();
                    return Err(e);
                }
                telemetry.clear();
                scoring.clear();
                boundaries.clear();
                #[cfg(test)]
                {
                    did_write = true;
                }
            }

            if let Some(points) = forecast {
                writers.forecast.write(points)?;
                #[cfg(test)]
                {
                    did_write = true;
                }
            }
            if let Some(event) = event {
                writers.event.write(event)?;
                #[cfg(test)]
                {
                    did_write = true;
                }
            }

            {
                let mut queue = lock(&shared.queue);
                queue.writing = false;
                shared.flushed.notify_all();
            }

            #[cfg(test)]
            if did_write
                && !stopping
                && let Some(hook) = &mut self.after_write
            {
                hook();
            }

            // On stop: flush at most this single batch (<= MAX_BATCH_TELEMETRY) and close immediately.
            if stopping {
                return Ok(LoopExit::Stopped);
            }
        }
    }

    /// Picks up a changed settings.json while recording. Returns whether the app asked for the data
    /// to be cleared since the last look.
    fn check_settings(&mut self, shared: &Shared) -> bool {
        let now = Instant::now();
        if now < self.next_settings_check {
            return false;
        }
        self.next_settings_check = now + SETTINGS_CHECK;

        let Ok(modified) = fs::metadata(&self.settings_path).and_then(|meta| meta.modified())
        else {
            return false;
        };
        if self.settings_modified == Some(modified) {
            return false;
        }

        let settings = Settings::read(&self.settings_path);
        shared
            .opponent_frequency
            .store(settings.opponent_frequency, Ordering::Relaxed);
        shared
            .opponent_wheel_rate
            .store(settings.opponent_wheel_rate.to_bits(), Ordering::Relaxed);
        // Unreadable, it says nothing about clears: read again at the next look
        let Some(clear) = settings.clear else {
            return false;
        };
        self.settings_modified = Some(modified);
        let seen = std::mem::replace(&mut lock(&shared.queue).clear_requests, clear);
        // A file written anew, without a count, asks for nothing
        return clear != seen && clear != 0;
    }
}

/// Checks `settings.json` unconditionally (ignoring the 2 s poll throttle) for a pending user
/// Clear request on shutdown, updating `clear_requests` so repeated checks don't double-fire.
fn pending_user_clear(settings_path: &Path, shared: &Shared) -> bool {
    let settings = Settings::read(settings_path);
    let Some(clear) = settings.clear else {
        return false;
    };
    let seen = std::mem::replace(&mut lock(&shared.queue).clear_requests, clear);
    clear != seen && clear != 0
}

/// Writes a setup, dated by the rows written so far: the latest of any car's, and the player's.
fn write_setup(
    conn: &rusqlite::Connection,
    setup_writer: &mut SetupWriter<'_>,
    player_row: Option<i64>,
    setup: Setup,
    pushed: Pushed,
) -> rusqlite::Result<()> {
    let date = SetDate {
        telemetry_id: conn.query_row("SELECT max(id) FROM telemetry", [], |row| row.get(0))?,
        player_telemetry_id: player_row,
        session_time: Some(pushed.session_time),
        session_type: pushed.session_type,
        session_number: pushed.session_number,
    };
    setup_writer.write(pushed.vehicle, date, setup)?;
    Ok(())
}

/// A panic on another thread mustn't stop recording: the data behind these locks stays valid.
#[inline]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{bono_event_session, bono_forecast_point};

    fn standing(vehicle_id: i64, is_player: bool, lap_distance: f64) -> bono_standing {
        let mut standing = bono_standing::default();
        standing.session_time = Some(10.0).into();
        standing.vehicle_id = Some(vehicle_id).into();
        standing.is_player = Some(is_player).into();
        standing.driver = Some(format!("Driver {vehicle_id}")).into();
        standing.lap_distance = Some(lap_distance).into();
        standing
    }

    fn open_latest(dir: &Path) -> Connection {
        open_read_only(&latest_recording(dir).expect("no recording in dir")).unwrap()
    }

    #[test]
    fn records_into_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();

        let mut session = bono_session_info::default();
        session.session_time = Some(10.0).into();
        session.track = Some("Circuit de la Sarthe".to_owned()).into();
        session.track_length = Some(1000.0).into();
        // The same scoring twice: written once
        for _ in 0..2 {
            recorder.push_scoring(
                session.clone(),
                vec![standing(1, true, 990.0), standing(2, false, 100.0)],
            );
        }

        // The player's car, half a second after scoring at 40 m/s: past the line
        assert!(recorder.wants_telemetry(1, 10.5, 40.0));
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(1).into();
        telemetry.session_time = Some(10.5).into();
        recorder.push_telemetry(&telemetry);

        let mut point = bono_forecast_point::default();
        point.session_time = Some(10.0).into();
        point.sky_text = Some("Clear".to_owned()).into();
        recorder.push_forecast(vec![point]);

        // Opponents at every 5th update
        let kept = (0..10)
            .filter(|i| recorder.wants_telemetry(2, 10.0 + *i as f64 * 0.01, 0.0))
            .count();
        assert_eq!(kept, 2);

        recorder.flush();
        drop(recorder);
        let conn = open_latest(dir.path());
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert_eq!(count("session"), 1);
        assert_eq!(count("standings"), 2);
        assert_eq!(count("telemetry"), 1);
        assert_eq!(count("telemetry_wheel"), 4);
        assert_eq!(count("car_state"), 1);
        assert_eq!(count("forecast"), 1);

        let (is_player, lap_distance): (bool, f64) = conn
            .query_row("SELECT is_player, lap_distance FROM telemetry", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert!(is_player);
        assert!((lap_distance - 10.0).abs() < 1e-9, "{lap_distance}");

        let track: String = conn
            .query_row("SELECT track FROM session", [], |row| row.get(0))
            .unwrap();
        assert_eq!(track, "Circuit de la Sarthe");
        let sky: String = conn
            .query_row("SELECT sky_text FROM forecast", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sky, "Clear");
    }

    /// Waits for the writer to have written everything queued so far.
    fn written(recorder: &Recorder) {
        recorder.flush();
    }

    #[test]
    fn restarting_a_failed_writer_preserves_earlier_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = Recorder::new_with_hooks(
            dir.path(),
            Some(Box::new(|| panic!("writer failed"))),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        recorder.restart().unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(2, true, 0.0)]);
        recorder.flush();
        drop(recorder);

        let conn = open_latest(dir.path());
        let vehicles = conn
            .prepare("SELECT vehicle_id FROM standings ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(vehicles, [1, 2]);
        let epochs = conn
            .prepare("SELECT DISTINCT epoch FROM standings")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .count();
        assert_eq!(epochs, 1);
        assert_eq!(
            reasons(&conn),
            ["start"],
            "the restarted writer found its epoch already there"
        );
    }

    #[test]
    fn a_restarted_writer_carries_on_from_what_was_known() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = Recorder::new_with_hooks(
            dir.path(),
            Some(Box::new(|| panic!("writer failed"))),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 500.0), vec![standing(1, true, 0.0)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        recorder.restart().unwrap();
        record(&recorder, &telemetry(1, 500.0));
        recorder.push_scoring(session("Spa", "race", 3.0), vec![standing(1, true, 0.0)]);
        recorder.flush();
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "clock_rollback"]);
        let first = conn
            .query_row("SELECT min(id) FROM epoch", [], |row| row.get::<_, i64>(0))
            .unwrap();
        assert_eq!(telemetry_rows(&conn), [(first, 1, true)]);
    }

    fn session(track: &str, kind: &str, time: f64) -> bono_session_info {
        let mut session = bono_session_info::default();
        session.track = Some(track.to_owned()).into();
        session.session_type = Some(kind.to_owned()).into();
        session.session_number = Some(1).into();
        session.session_time = Some(time).into();
        session
    }

    /// What an adapter does with an update: pushes it if `wants_telemetry` keeps it.
    fn record(recorder: &Recorder, telemetry: &bono_telemetry) {
        let vehicle = telemetry.vehicle_id.get().unwrap_or(-1);
        let time = telemetry.session_time.get().unwrap_or(0.0);
        if recorder.wants_telemetry(vehicle, time, 0.0) {
            recorder.push_telemetry(telemetry);
        }
    }

    fn telemetry(vehicle: i64, time: f64) -> bono_telemetry {
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(vehicle).into();
        telemetry.session_time = Some(time).into();
        telemetry
    }

    fn reasons(conn: &rusqlite::Connection) -> Vec<String> {
        conn.prepare("SELECT reason FROM epoch ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// (epoch, vehicle_id, is_player) of every telemetry row, in order.
    fn telemetry_rows(conn: &rusqlite::Connection) -> Vec<(i64, i64, bool)> {
        conn.prepare("SELECT epoch, vehicle_id, is_player FROM telemetry ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_new_session_starts_an_epoch_without_a_player_row_or_the_clock_going_back() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(
            session("Spa", "practice", 100.0),
            vec![standing(1, true, 0.0)],
        );
        record(&recorder, &telemetry(1, 100.0));
        // Qualifying, later on the clock, spectating: nobody's car is the player's
        recorder.push_scoring(
            session("Spa", "qualifying", 200.0),
            vec![standing(1, false, 0.0)],
        );
        record(&recorder, &telemetry(1, 200.0));
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "session"]);
        let epoch = sql::active_epoch(&conn).unwrap();
        let rows = telemetry_rows(&conn);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].0 < rows[1].0);
        // The new epoch's rows are the last one's, and car 1 isn't the player's in it
        assert_eq!(rows[1], (epoch.id.unwrap(), 1, false));
        assert_eq!(epoch.telemetry_from, 2);
        assert_eq!(epoch.standings_from, 2);
        assert_eq!(epoch.session_from, 2);
    }

    #[test]
    fn a_session_change_is_seen_through_an_update_that_leaves_the_track_out() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        let mut unknown = session("Spa", "race", 11.0);
        unknown.track = None::<String>.into();
        recorder.push_scoring(unknown, vec![standing(1, true, 0.0)]);
        recorder.push_scoring(session("Monza", "race", 12.0), vec![standing(1, true, 0.0)]);
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "session"]);
    }

    #[test]
    fn telemetry_from_well_before_the_scoring_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 500.0), vec![standing(1, true, 0.0)]);
        assert!(recorder.wants_telemetry(1, 499.5, 10.0));
        // A replay's, or a restart's, before its scoring says so
        assert!(!recorder.wants_telemetry(1, 20.0, 10.0));
    }

    #[test]
    fn a_replay_playing_through_an_epoch_still_is_not_recorded() {
        let mut replaying = standing(1, true, 0.0);
        replaying.control = Some("replay".to_owned()).into();
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 100.0), vec![standing(1, true, 0.0)]);
        recorder.push_scoring(session("Spa", "race", 5.0), vec![replaying]);
        recorder.clear();
        recorder.begin_epoch(EpochReason::Session);
        assert!(!recorder.wants_telemetry(1, 5.0, 10.0));
        recorder.push_scoring(session("Spa", "race", 6.0), vec![standing(1, true, 0.0)]);
        assert!(recorder.wants_telemetry(1, 6.0, 10.0));
    }

    #[test]
    fn telemetry_kept_before_an_epoch_started_is_not_queued_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 500.0), vec![standing(1, true, 0.0)]);
        assert!(recorder.wants_telemetry(1, 500.2, 10.0));
        // A restart scored on another thread before the update is pushed
        recorder.push_scoring(session("Spa", "race", 3.0), vec![standing(1, true, 0.0)]);
        recorder.push_telemetry(&telemetry(1, 500.2));
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "clock_rollback"]);
        assert!(telemetry_rows(&conn).is_empty());
    }

    #[test]
    fn a_session_the_scoring_tells_first_is_one_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(
            session("Spa", "practice", 500.0),
            vec![standing(1, true, 0.0)],
        );
        // The next session scored before the adapter says it started
        recorder.push_scoring(session("Spa", "race", 0.0), vec![standing(1, true, 0.0)]);
        recorder.begin_epoch(EpochReason::Session);
        assert!(recorder.is_player(1));
        // Once more of it is scored, the adapter starting one is another
        recorder.push_scoring(session("Spa", "race", 1.0), vec![standing(1, true, 0.0)]);
        recorder.begin_epoch(EpochReason::Session);
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "session", "session"]);
    }

    #[test]
    fn a_restart_the_scoring_tells_first_is_still_a_session_start() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 500.0), vec![standing(1, true, 0.0)]);
        // The same session again, its clock back at the start, before the game says it started
        recorder.push_scoring(session("Spa", "race", 0.0), vec![standing(1, true, 0.0)]);
        recorder.begin_epoch(EpochReason::Session);
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "clock_rollback", "session"]);
    }

    #[test]
    fn a_clock_going_back_starts_an_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 500.0), vec![standing(1, true, 0.0)]);
        // Less than a second back is the same session
        recorder.push_scoring(session("Spa", "race", 499.5), vec![standing(1, true, 0.0)]);
        // A restart
        recorder.push_scoring(session("Spa", "race", 3.0), vec![standing(1, true, 0.0)]);
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "clock_rollback"]);
    }

    #[test]
    fn updates_stay_in_the_epoch_they_were_queued_in() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        // Scoring and telemetry queued on both sides of a boundary, however the writer batches them
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.begin_epoch(EpochReason::Session);
        // The slot is reused by someone else, whose state must be written again
        record(&recorder, &telemetry(1, 0.5));
        recorder.push_scoring(session("Spa", "race", 1.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 1.0));
        drop(recorder);

        let conn = open_latest(dir.path());
        let epoch = sql::active_epoch(&conn).unwrap();
        let rows = telemetry_rows(&conn);
        let first = rows[0].0;
        let second = epoch.id.unwrap();
        // Before the new session's scoring, car 1 is nobody's
        assert_eq!(
            rows,
            [(first, 1, true), (second, 1, false), (second, 1, true)]
        );
        assert_eq!(epoch.telemetry_from, 2);
        let states = conn
            .query_row("SELECT count(*) FROM car_state", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(states, 2, "each epoch has the car's state of its own");
        let standings_epochs = conn
            .prepare("SELECT epoch FROM standings ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(standings_epochs, [first, second]);
    }

    #[test]
    fn a_replay_is_not_recorded() {
        let replaying = |vehicle: i64| {
            let mut standing = standing(vehicle, true, 0.0);
            standing.control = Some("replay".to_owned()).into();
            standing
        };
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 100.0), vec![standing(1, true, 0.0)]);

        // Watching the replay from the start
        recorder.push_scoring(session("Spa", "race", 5.0), vec![replaying(1)]);
        assert!(!recorder.wants_telemetry(1, 5.0, 10.0));
        // Live again where it left off: the same epoch
        recorder.push_scoring(session("Spa", "race", 101.0), vec![standing(1, true, 0.0)]);
        assert!(recorder.wants_telemetry(1, 101.0, 10.0));

        // Another replay, and back live with the clock earlier than before it: a new epoch
        recorder.push_scoring(session("Spa", "race", 50.0), vec![replaying(1)]);
        recorder.push_scoring(session("Spa", "race", 60.0), vec![standing(1, true, 0.0)]);
        drop(recorder);

        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "replay"]);
        let times = conn
            .prepare("SELECT session_time FROM session ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, f64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(times, [100.0, 60.0]);
    }

    #[test]
    fn clearing_starts_an_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        written(&recorder);
        let before = recorder.epoch();
        recorder.clear();
        let after = recorder.epoch();
        assert!(after > before);
        recorder.flush();
        let current = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&current).unwrap();
        assert_eq!(reasons(&conn), ["cleared"]);
        assert_eq!(sql::active_epoch(&conn).unwrap().id, Some(after));
    }

    #[test]
    fn forgets_the_player_when_cleared_or_spectating() {
        let dir = tempfile::tempdir().unwrap();
        // Every opponent update kept: car 1 is one, once it's nobody's
        fs::write(dir.path().join(SETTINGS), r#"{"opponent_frequency": 1}"#).unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let telemetry = |vehicle: i64| {
            let mut telemetry = bono_telemetry::default();
            telemetry.vehicle_id = Some(vehicle).into();
            telemetry
        };

        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1));
        written(&recorder);

        // A new weekend: car 1 is someone else's until scoring says otherwise
        recorder.clear();
        record(&recorder, &telemetry(1));
        written(&recorder);

        // Spectating: nobody is the player
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, false, 0.0)]);
        record(&recorder, &telemetry(1));
        recorder.flush();
        let current = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&current).unwrap();
        let flags = conn
            .prepare("SELECT is_player FROM telemetry ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, bool>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(flags, [false, false]);
    }

    /// With the queue full, an update is dropped: it doesn't change whose telemetry is the player's,
    /// even if it starts an epoch, until one is queued.
    #[test]
    fn a_dropped_scoring_update_does_not_set_the_player() {
        let dir = tempfile::tempdir().unwrap();
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut waited = false;
        let recorder = Recorder::new_with_hooks(
            dir.path(),
            Some(Box::new(move || {
                if !waited {
                    waited = true;
                    let _ = asked_tx.send(());
                    let _ = wait.recv();
                }
            })),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let score = |kind: &str, time: f64, player: i64| {
            recorder.push_scoring(
                session("Spa", kind, time),
                vec![standing(player, true, 0.0)],
            );
        };
        score("practice", 100.0, 1);
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        while recorder.queued_scoring() < MAX_QUEUED_SCORING {
            score("practice", 100.0, 1);
        }

        // Dropped, in the same epoch and starting another
        score("practice", 100.0, 2);
        let same_epoch = recorder.player();
        score("qualifying", 200.0, 1);
        let new_epoch = recorder.player();
        record(&recorder, &telemetry(1, 200.0));

        go.send(()).unwrap();
        written(&recorder);
        score("qualifying", 201.0, 1);
        record(&recorder, &telemetry(1, 201.0));
        let epoch = recorder.epoch();
        recorder.flush();
        drop(recorder);

        // Checked once the writer isn't held: a failure before would wait for it forever
        assert_eq!(same_epoch, Some(1));
        assert_eq!(new_epoch, None);
        let conn = open_latest(dir.path());
        assert_eq!(reasons(&conn), ["start", "session"]);
        assert_eq!(telemetry_rows(&conn), [(epoch, 1, false), (epoch, 1, true)]);
    }

    #[test]
    fn clears_what_was_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        // Telemetry too, which the wheel and car state rows reference
        assert!(recorder.wants_telemetry(1, 10.0, 0.0));
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(1).into();
        recorder.push_telemetry(&telemetry);
        written(&recorder);

        recorder.clear();
        recorder.push_scoring(bono_session_info::default(), vec![standing(2, true, 0.0)]);
        recorder.flush();
        let current = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&current).unwrap();
        let telemetry = conn
            .query_row("SELECT count(*) FROM telemetry", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(telemetry, 0);
        let vehicles = conn
            .prepare("SELECT vehicle_id FROM standings")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(vehicles, [2]);
    }

    #[test]
    fn replaces_a_database_still_open_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let count = |conn: &rusqlite::Connection| {
            conn.query_row("SELECT count(*) FROM standings", [], |row| {
                row.get::<_, i64>(0)
            })
        };

        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        recorder.flush();
        let first = recorder.active_path().unwrap();
        drop(recorder);

        // A reader still has the last run's database open
        let reader = open_read_only(&first).unwrap();
        assert_eq!(count(&reader).unwrap(), 1);
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.flush();
        let second = active_database(dir.path()).expect("new active db");

        // The new run writes a fresh unique container without disturbing the open reader
        assert_ne!(first, second);
        let conn = open_read_only(&second).unwrap();
        assert_eq!(count(&conn).unwrap(), 0);
        assert_eq!(count(&reader).unwrap(), 1);
        drop((reader, conn, recorder));
    }

    #[test]
    fn removing_reports_open_databases() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing to delete
        try_remove_database(dir.path()).unwrap();

        let reader = rusqlite::Connection::open(dir.path().join(DATABASE)).unwrap();
        reader.execute_batch("CREATE TABLE t (x)").unwrap();
        if cfg!(windows) {
            assert!(try_remove_database(dir.path()).is_err());
            assert!(dir.path().join(DATABASE).is_file());
        }

        drop(reader);
        try_remove_database(dir.path()).unwrap();
        assert!(!dir.path().join(DATABASE).exists());
    }

    #[test]
    fn readers_see_what_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);

        let deadline = Instant::now() + Duration::from_secs(5);
        let path = loop {
            if let Some(path) = active_database(dir.path()) {
                break path;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        let reader = open_read_only(&path).unwrap();
        reader.busy_timeout(Duration::from_secs(1)).unwrap();

        loop {
            let rows = reader.query_row("SELECT count(*) FROM standings", [], |row| {
                row.get::<_, i64>(0)
            });
            if rows.as_ref().is_ok_and(|rows| *rows == 1) {
                break;
            }
            assert!(Instant::now() < deadline, "{rows:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(recorder);
    }

    fn wing(value: &str) -> crate::setup::Setup {
        crate::setup::Setup {
            source: Some(crate::setup::SetupSource::Garage),
            settings: vec![crate::setup::Setting {
                name: "VM_REAR_WING".to_owned(),
                value: value.to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn push_setup_is_recorded_with_the_latest_telemetry_row() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(1).into();
        telemetry.session_time = Some(10.0).into();
        assert!(recorder.wants_telemetry(1, 10.0, 0.0));
        recorder.push_telemetry(&telemetry);
        // Another car's row after the player's
        telemetry.vehicle_id = Some(2).into();
        assert!(recorder.wants_telemetry(2, 10.0, 0.0));
        recorder.push_telemetry(&telemetry);
        recorder.push_setup(wing("P5"));
        recorder.flush();
        drop(recorder);

        let conn = open_latest(dir.path());
        let (telemetry_id, player_row, vehicle, source): (i64, i64, i64, String) = conn
            .query_row(
                "SELECT telemetry_id, player_telemetry_id, vehicle_id, source FROM setup_set",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let (latest, players): (i64, i64) = conn
            .query_row(
                "SELECT max(id), (SELECT max(id) FROM telemetry WHERE vehicle_id = 1) FROM telemetry",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_ne!(latest, players);
        assert_eq!(
            (telemetry_id, player_row, vehicle, source.as_str()),
            (latest, players, 1, "garage")
        );
        let value: String = conn
            .query_row("SELECT value FROM setup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, "P5");
    }

    /// The app clearing the data doesn't clear the car: no game sends its setup again until it
    /// changes, so the last one is written again, with the first telemetry after the clear.
    #[test]
    fn the_setup_is_written_again_after_the_app_clears_the_data() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        let push = |time: f64| {
            let mut telemetry = bono_telemetry::default();
            telemetry.vehicle_id = Some(1).into();
            telemetry.session_time = Some(time).into();
            assert!(recorder.wants_telemetry(1, time, 0.0));
            recorder.push_telemetry(&telemetry);
        };
        push(10.0);
        recorder.push_setup(wing("P5"));
        recorder.flush();
        let first = recorder.active_path().unwrap();

        // As the app asks
        fs::write(dir.path().join(SETTINGS), r#"{"clear": 1}"#).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let second = loop {
            if let Some(path) = recorder.active_path()
                && path != first
            {
                break path;
            }
            assert!(Instant::now() < deadline, "never rotated on clear");
            std::thread::sleep(Duration::from_millis(20));
        };
        recorder.flush();
        drop(recorder);

        let conn = open_read_only(&second).unwrap();
        let (telemetry_id, value): (Option<i64>, String) = conn
            .query_row(
                "SELECT telemetry_id, (SELECT value FROM setup) FROM setup_set",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((telemetry_id, value.as_str()), (None, "P5"));
    }

    /// Rows of `table` in the active (or latest) recording in `dir`.
    fn rows_in(dir: &Path, table: &str) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(path) = active_database(dir).or_else(|| latest_recording(dir))
                && let Ok(conn) = open_read_only(&path)
                && let Ok(n) =
                    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            {
                return n;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A setup with no telemetry yet (the car in the garage, nothing driven: a test session alone)
    /// is written at once, with the session scoring named: the engineer doesn't need a row to place
    /// it, and has it while the car is set up.
    #[test]
    fn a_setup_before_any_telemetry_is_written_with_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let mut session = bono_session_info::default();
        session.session_type = Some("practice".to_owned()).into();
        recorder.push_scoring(session, vec![standing(1, true, 0.0)]);
        recorder.push_setup(wing("P5"));
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&path).unwrap();
        let set: (Option<i64>, Option<i64>, String) = conn
            .query_row(
                "SELECT telemetry_id, vehicle_id, session_type FROM setup_set",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(set, (None, Some(1), "practice".to_owned()));
    }

    /// A setup is dated by the player's row when it was pushed, even if the writer gets to it after
    /// later rows: dated by those, it could read as coming after the clock it was pushed at.
    #[test]
    fn a_setup_written_late_is_dated_by_the_rows_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut waited = false;
        let recorder = Recorder::new_with_hooks(
            dir.path(),
            Some(Box::new(move || {
                if !waited {
                    waited = true;
                    let _ = asked_tx.send(());
                    let _ = wait.recv();
                }
            })),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        let push = |time: f64| {
            let mut telemetry = bono_telemetry::default();
            telemetry.vehicle_id = Some(1).into();
            telemetry.session_time = Some(time).into();
            assert!(recorder.wants_telemetry(1, time, 0.0));
            recorder.push_telemetry(&telemetry);
        };
        push(10.0);
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        // The writer is held: the setup, then later rows, wait for it
        recorder.push_setup(wing("P5"));
        push(11.0);
        push(12.0);
        go.send(()).unwrap();
        recorder.flush();
        drop(recorder);

        let conn = open_latest(dir.path());
        let (player_row, first): (i64, i64) = conn
            .query_row(
                "SELECT player_telemetry_id, (SELECT min(id) FROM telemetry) FROM setup_set",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(player_row, first);
    }

    /// A setup is the session's it was pushed in, whatever scoring says by the time it's written.
    #[test]
    fn a_setup_keeps_the_session_it_was_pushed_in() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let named = |kind: &str| {
            let mut session = bono_session_info::default();
            session.session_type = Some(kind.to_owned()).into();
            session
        };
        recorder.push_scoring(named("practice"), vec![standing(1, true, 0.0)]);
        recorder.push_setup(wing("P5"));
        recorder.push_scoring(named("qualifying"), vec![standing(1, true, 0.0)]);
        let (_, pushed) = lock(&recorder.setup).clone().unwrap();
        assert_eq!(pushed.session_type.as_deref(), Some("practice"));
        assert_eq!(pushed.vehicle, Some(1));
    }

    /// A restarted writer knows nothing of the setup, and no game sends it again until it changes:
    /// the recorder gives it the last one, the push that came while it was stopped too.
    #[test]
    fn a_restarted_writer_gets_the_last_setup() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = Recorder::new(dir.path()).unwrap();
        let mut session = bono_session_info::default();
        session.session_time = Some(10.0).into();
        session.session_type = Some("race".to_owned()).into();
        session.session_number = Some(2).into();
        recorder.push_scoring(session, vec![standing(1, true, 0.0)]);
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(1).into();
        telemetry.session_time = Some(10.0).into();
        assert!(recorder.wants_telemetry(1, 10.0, 0.0));
        recorder.push_telemetry(&telemetry);
        recorder.push_setup(wing("P5"));
        recorder.flush();

        // As if the writer had failed: stopped, then a push it doesn't take
        fail(&mut recorder);
        recorder.push_setup(wing("P6"));
        recorder.restart().unwrap();
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&path).unwrap();
        let sets = conn
            .prepare(
                "SELECT r.value, s.vehicle_id, s.player_telemetry_id, s.session_time, \
                 s.session_type, s.session_number \
                 FROM setup r JOIN setup_set s ON s.id = r.setup_set_id ORDER BY s.id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<f64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let race = Some("race".to_owned());
        assert_eq!(
            sets,
            [
                (
                    "P5".to_owned(),
                    Some(1),
                    Some(1),
                    Some(10.0),
                    race.clone(),
                    Some(2)
                ),
                ("P6".to_owned(), Some(1), Some(1), Some(10.0), race, Some(2))
            ]
        );
    }

    /// A clear asked for while the writer is down (another track loaded) still happens once it's
    /// restarted: the old recording isn't the new event's.
    #[test]
    fn a_clear_while_the_writer_is_down_happens_after_its_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        recorder.push_setup(wing("P5"));
        recorder.flush();
        fail(&mut recorder);
        recorder.clear();
        recorder.restart().unwrap();
        recorder.flush();
        let path = recorder.active_path().unwrap();
        let conn = open_read_only(&path).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM setup_set", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM standings", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(recorder);
    }

    /// A clear that fails (injected disk/open error) is still owed: the restarted writer rotates.
    #[test]
    fn a_clear_that_fails_happens_after_the_restart() {
        let dir = tempfile::tempdir().unwrap();
        let fail_rotate = Arc::new(AtomicBool::new(false));
        let mut recorder =
            Recorder::new_with_hooks(dir.path(), None, fail_rotate.clone()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        recorder.flush();
        let first = recorder.active_path().unwrap();

        fail_rotate.store(true, Ordering::Relaxed);
        recorder.clear();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "the clear didn't fail");
            std::thread::sleep(Duration::from_millis(20));
        }

        recorder.restart().unwrap();
        recorder.flush();
        let second = recorder.active_path().unwrap();
        assert_ne!(first, second);
        let conn = open_read_only(&second).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM standings", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(recorder);
    }

    /// As if the writer had failed.
    fn fail(recorder: &mut Recorder) {
        recorder.shared.stop.store(true, Ordering::Relaxed);
        recorder.shared.wake.notify_one();
        recorder.thread.take().unwrap().join().unwrap();
        recorder.shared.failed.store(true, Ordering::Relaxed);
    }

    fn wait_for_standings(dir: &Path, n: i64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while rows_in(dir, "standings") != n {
            assert!(Instant::now() < deadline, "never had {n} standings");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The app asking to clear the data while the writer is down, as the pilot might with the disk
    /// full, is seen by the restarted writer. Once, also if it fails to do it at first.
    #[test]
    fn a_clear_the_app_asks_for_while_the_writer_is_down_happens_after_its_restart() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(SETTINGS), r#"{"clear": 1}"#).unwrap();
        let mut recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(bono_session_info::default(), vec![standing(1, true, 0.0)]);
        recorder.flush();
        let before = recorder.epoch();
        fail(&mut recorder);
        fs::write(dir.path().join(SETTINGS), r#"{"clear": 2}"#).unwrap();

        // Inject a rotation failure on the first restart.
        let fail_rotate = Arc::new(AtomicBool::new(true));
        let resume = lock(&recorder.shared.active_path).clone();
        let old_queue = {
            let old = lock(&recorder.shared.queue);
            Queue {
                epoch: old.epoch,
                boundaries: old.boundaries.clone(),
                clear: old.clear,
                clear_requests: old.clear_requests,
                ..Queue::default()
            }
        };
        let mut failing = Recorder::start_inner(
            dir.path().to_path_buf(),
            resume,
            Some(old_queue),
            0.0,
            None,
            fail_rotate,
        )
        .unwrap();
        failing.push_scoring(bono_session_info::default(), vec![standing(2, true, 0.0)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !failing.failed() {
            assert!(Instant::now() < deadline, "the clear didn't fail");
            std::thread::sleep(Duration::from_millis(20));
        }

        failing.restart().unwrap();
        failing.flush();
        let after = failing.epoch();
        assert!(after > before);
        let rotated = failing.active_path().unwrap();
        assert_eq!(
            open_read_only(&rotated)
                .unwrap()
                .query_row("SELECT count(*) FROM standings", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        // Settings looked at again, with the same request in them
        fs::write(
            dir.path().join(SETTINGS),
            r#"{"clear": 2, "opponent_frequency": 7}"#,
        )
        .unwrap();
        while failing.shared.opponent_frequency.load(Ordering::Relaxed) != 7 {
            assert!(Instant::now() < deadline, "settings never looked at");
            std::thread::sleep(Duration::from_millis(20));
        }
        failing.push_scoring(bono_session_info::default(), vec![standing(3, true, 0.0)]);
        failing.flush();
        drop(failing);

        let conn = open_read_only(&rotated).unwrap();
        assert_eq!(reasons(&conn), ["cleared"]);
        assert_eq!(sql::active_epoch(&conn).unwrap().id, Some(after));
        assert_eq!(
            conn.query_row("SELECT count(*) FROM standings", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn opponent_wheel_rate_follows_the_settings_within_range() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(SETTINGS);
        let read = |contents: &str| {
            fs::write(&settings, contents).unwrap();
            Settings::read(&settings).opponent_wheel_rate
        };
        assert_eq!(read(r#"{"opponent_wheel_rate": 0.35}"#), 0.35);
        assert_eq!(read(r#"{"opponent_wheel_rate": 0.01}"#), 0.2);
        assert_eq!(read(r#"{"opponent_wheel_rate": 100}"#), 0.5);
        for invalid in ["{}", r#"{"opponent_wheel_rate": "0.4"}"#, "{"] {
            assert_eq!(read(invalid), DEFAULT_OPPONENT_WHEEL_HZ, "{invalid}");
        }

        // Picked up while recording, and applied to what's written after
        fs::remove_file(&settings).unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        fs::write(&settings, r#"{"opponent_wheel_rate": 3}"#).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while f64::from_bits(recorder.shared.opponent_wheel_rate.load(Ordering::Relaxed)) != 0.5 {
            assert!(Instant::now() < deadline, "settings never looked at");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Car 2 is an opponent: 2 s apart at 0.5 Hz, where the default would be 4 s
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        for time in [10.0, 12.0] {
            assert!(recorder.wants_telemetry(2, time, 0.0));
            recorder.push_telemetry(&telemetry(2, time));
            // Past the opponents not kept
            for _ in 1..DEFAULT_OPPONENT_FREQUENCY {
                recorder.wants_telemetry(2, time, 0.0);
            }
        }
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);
        let conn = open_read_only(&path).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM telemetry", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM telemetry_wheel", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            8
        );
    }

    /// A restart with settings.json unreadable, missing or without a count isn't a clear request,
    /// nor is finding the same count again after.
    #[test]
    fn a_restart_without_settings_does_not_clear() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(SETTINGS);
        fs::write(&settings, r#"{"clear": 3}"#).unwrap();
        let mut recorder = Recorder::new(dir.path()).unwrap();
        let push = |recorder: &Recorder, vehicle: i64| {
            recorder.push_scoring(
                bono_session_info::default(),
                vec![standing(vehicle, true, 0.0)],
            );
            wait_for_standings(dir.path(), vehicle);
        };
        push(&recorder, 1);

        // Each restarted writer looks at the settings before it writes
        for (vehicle, contents) in [
            (2, Some("{")),
            (3, Some(r#"{"clear": 3}"#)),
            (4, None),
            (5, Some(r#"{"clear": 3}"#)),
            (6, Some("{}")),
        ] {
            fail(&mut recorder);
            match contents {
                Some(contents) => fs::write(&settings, contents).unwrap(),
                None => fs::remove_file(&settings).unwrap(),
            }
            recorder.restart().unwrap();
            push(&recorder, vehicle);
        }

        // The app counts from the start again
        fs::write(&settings, r#"{"clear": 1}"#).unwrap();
        wait_for_standings(dir.path(), 0);
    }

    /// An event of one race.
    fn race_event() -> Event {
        let mut race = bono_event_session::default();
        race.event_order = Some(0).into();
        race.session_type = Some("race".to_owned()).into();
        race.session_number = Some(1).into();
        race.length_time = Some(1200.0).into();
        race.finish = Some("time".to_owned()).into();
        Event {
            sessions: vec![race],
            rules: Vec::new(),
        }
    }

    #[test]
    fn pushed_event_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_event(race_event());
        written(&recorder);
        let path = recorder.active_path().unwrap();
        drop(recorder);

        assert_eq!(
            open_read_only(&path)
                .unwrap()
                .query_row("SELECT count(*) FROM event_session", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn sink_pushes_event_and_forecast() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let sink = recorder.sink();
        sink.push_event(race_event());
        let mut point = bono_forecast_point::default();
        point.session_time = Some(10.0).into();
        point.sky_text = Some("Overcast".to_owned()).into();
        sink.push_forecast(vec![point]);
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&path).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM event_session", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM forecast", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    /// The writer forgets the last event on a clear: the same event is written again, into the
    /// rotated recording.
    #[test]
    fn a_cleared_recording_writes_the_next_event_again() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_event(race_event());
        written(&recorder);
        recorder.clear();
        recorder.push_event(race_event());
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        assert_eq!(
            open_read_only(&path)
                .unwrap()
                .query_row("SELECT count(*) FROM event_session", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    /// Updates close together share a transaction: at most one every `BATCH_EVERY`, where each
    /// would otherwise have had its own. Stopping doesn't wait for the next one.
    #[test]
    fn updates_close_together_share_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let shared = recorder.shared.clone();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        written(&recorder);

        let start = Instant::now();
        for i in 0..20 {
            record(&recorder, &telemetry(1, 10.0 + f64::from(i) * 0.01));
            std::thread::sleep(Duration::from_millis(5));
        }
        written(&recorder);
        // Pushed just before stopping, while the writer waits for the next batch
        for i in 20..25 {
            record(&recorder, &telemetry(1, 10.0 + f64::from(i) * 0.01));
        }
        let path = recorder.active_path().unwrap();
        drop(recorder);
        let elapsed = start.elapsed();

        // Besides the scoring's: one per `BATCH_EVERY` since, and the one stopping cut short
        let transactions = shared.transactions.load(Ordering::Relaxed) - 1;
        let most = elapsed.as_millis() / BATCH_EVERY.as_millis() + 2;
        assert!(
            (transactions as u128) <= most && transactions < 20,
            "{transactions} transactions in {elapsed:?}"
        );
        let conn = open_read_only(&path).unwrap();
        assert_eq!(telemetry_rows(&conn).len(), 25);
    }

    /// A recorder whose writer, after its first write, pauses until `go` is sent:
    /// what's pushed meanwhile queues up, as behind a stalled disk. The player drives car 1.
    fn held(dir: &Path) -> (Recorder, std::sync::mpsc::Sender<()>) {
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut waited = false;
        let recorder = Recorder::new_with_hooks(
            dir,
            Some(Box::new(move || {
                if !waited {
                    waited = true;
                    let _ = asked_tx.send(());
                    let _ = wait.recv();
                }
            })),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        (recorder, go)
    }

    /// (epoch, session_time) of every telemetry row, in order.
    fn telemetry_times(conn: &rusqlite::Connection) -> Vec<(i64, f64)> {
        conn.prepare("SELECT epoch, session_time FROM telemetry ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// A backlog is written `MAX_BATCH_TELEMETRY` updates at a time, every one of them, each epoch's
    /// in order, with the setup after the updates queued before it.
    #[test]
    fn a_backlog_is_written_in_bounded_transactions_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (recorder, go) = held(dir.path());
        let shared = recorder.shared.clone();
        let held_at = shared.transactions.load(Ordering::Relaxed);

        let first = recorder.epoch();
        let mut expected = Vec::new();
        for i in 0..1_500 {
            let time = 10.0 + f64::from(i) * 0.001;
            // In the second transaction, past the first's updates
            if i == 1_200 {
                recorder.push_setup(wing("P5"));
            }
            record(&recorder, &telemetry(1, time));
            expected.push((first, time));
        }
        // Across the second transaction's updates
        recorder.begin_epoch(EpochReason::Session);
        let second = recorder.epoch();
        recorder.push_scoring(session("Spa", "race", 20.0), vec![standing(1, true, 0.0)]);
        for i in 0..1_000 {
            let time = 20.0 + f64::from(i) * 0.001;
            record(&recorder, &telemetry(1, time));
            expected.push((second, time));
        }
        go.send(()).unwrap();
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        assert_eq!(shared.transactions.load(Ordering::Relaxed) - held_at, 3);
        let conn = open_read_only(&path).unwrap();
        assert_eq!(reasons(&conn), ["start", "session"]);
        assert_eq!(telemetry_times(&conn), expected);
        let epoch = sql::active_epoch(&conn).unwrap();
        assert_eq!((epoch.id, epoch.telemetry_from), (Some(second), 1_501));
        let sessions = conn
            .prepare("SELECT epoch, session_time FROM session ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<(i64, f64)>>>()
            .unwrap();
        assert_eq!(sessions, [(first, 10.0), (second, 20.0)]);
        let set: (i64, i64) = conn
            .query_row(
                "SELECT telemetry_id, player_telemetry_id FROM setup_set",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(set, (1_200, 1_200));
    }

    /// A backlog cut where an epoch starts: the epoch, its scoring and the setup pushed in it wait
    /// for its updates, rather than beginning it ahead of them.
    #[test]
    fn a_backlog_cut_where_an_epoch_starts_begins_it_with_its_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (recorder, go) = held(dir.path());
        let first = recorder.epoch();
        let mut expected = Vec::new();
        for i in 0..MAX_BATCH_TELEMETRY {
            let time = 10.0 + i as f64 * 0.001;
            record(&recorder, &telemetry(1, time));
            expected.push((first, time));
        }
        recorder.begin_epoch(EpochReason::Session);
        let second = recorder.epoch();
        recorder.push_scoring(session("Spa", "race", 20.0), vec![standing(1, true, 0.0)]);
        recorder.push_setup(wing("P5"));
        for i in 0..200 {
            let time = 20.0 + f64::from(i) * 0.001;
            record(&recorder, &telemetry(1, time));
            expected.push((second, time));
        }
        go.send(()).unwrap();
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&path).unwrap();
        assert_eq!(reasons(&conn), ["start", "session"]);
        assert_eq!(telemetry_times(&conn), expected);
        let epoch = sql::active_epoch(&conn).unwrap();
        assert_eq!(
            (epoch.id, epoch.telemetry_from, epoch.session_from),
            (Some(second), 1_001, 2)
        );
        let set: (i64, i64, f64) = conn
            .query_row(
                "SELECT telemetry_id, player_telemetry_id, session_time FROM setup_set",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(set, (1_000, 1_000, 20.0));
    }

    #[test]
    fn a_setup_pushed_before_a_clear_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_setup(wing("P5"));
        recorder.clear();
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&path).unwrap();
        let sets: i64 = conn
            .query_row("SELECT count(*) FROM setup_set", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sets, 0);
    }

    #[test]
    fn active_json_is_published_only_after_tables_and_epoch_exist() {
        let dir = tempfile::tempdir().unwrap();
        let watch_dir = dir.path().to_path_buf();
        let reader = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(path) = active_database(&watch_dir) {
                    let conn = open_read_only(&path).unwrap();
                    let count: i64 = conn
                        .query_row("SELECT count(*) FROM telemetry", [], |r| r.get(0))
                        .unwrap();
                    assert_eq!(count, 0);
                    let epoch = sql::active_epoch(&conn).unwrap();
                    assert!(epoch.id.is_some());
                    let magic = fs::read(&path).unwrap();
                    assert!(magic.starts_with(b"BONOVFS1"));
                    return path;
                }
                assert!(Instant::now() < deadline, "active.json never appeared");
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        let recorder = Recorder::new(dir.path()).unwrap();
        let seen = reader.join().unwrap();
        assert!(seen.to_string_lossy().ends_with(LIVE_SUFFIX));
        drop(recorder);
        assert!(!dir.path().join(ACTIVE_FILE).exists());
    }

    #[test]
    fn active_database_rejects_dead_pid_corrupt_json_and_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let escape = dir.path().join("escape.live.db");
        fs::write(&escape, b"x").unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inside.live.db"), b"x").unwrap();

        // 1. Corrupt JSON
        fs::write(sub.join(ACTIVE_FILE), b"{not json").unwrap();
        assert!(active_database(&sub).is_none());

        // 2. Dead PID
        let dead = ActiveRecording {
            file: "inside.live.db".into(),
            pid: u32::MAX - 1,
            started_at_unix: 1,
        };
        fs::write(sub.join(ACTIVE_FILE), serde_json::to_vec(&dead).unwrap()).unwrap();
        assert!(active_database(&sub).is_none());

        // 3. Path traversal / nested paths with live PID
        for bad in ["../escape.live.db", "..\\escape.live.db", "a/b.live.db", "a\\b.live.db", ".."] {
            let rec = ActiveRecording {
                file: bad.into(),
                pid: std::process::id(),
                started_at_unix: 1,
            };
            fs::write(sub.join(ACTIVE_FILE), serde_json::to_vec(&rec).unwrap()).unwrap();
            assert!(active_database(&sub).is_none(), "accepted bad file {bad}");
        }

        // 4. Valid sibling file with live PID
        let valid = ActiveRecording {
            file: "inside.live.db".into(),
            pid: std::process::id(),
            started_at_unix: 1,
        };
        fs::write(sub.join(ACTIVE_FILE), serde_json::to_vec(&valid).unwrap()).unwrap();
        assert_eq!(active_database(&sub), Some(sub.join("inside.live.db")));
    }

    #[test]
    fn clear_rotates_to_new_live_file_without_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let first = recorder.active_path().expect("first active path");

        recorder.clear();
        recorder.push_scoring(session("Monza", "race", 20.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 20.0));
        recorder.flush();
        let second = recorder.active_path().expect("second active path");
        drop(recorder);

        assert_ne!(first, second);
        assert!(first.to_string_lossy().ends_with(LIVE_SUFFIX));
        assert!(second.to_string_lossy().ends_with(LIVE_SUFFIX));
        assert!(!discard_marker_path(&first).exists());

        let conn1 = open_read_only(&first).unwrap();
        assert_eq!(telemetry_times(&conn1).len(), 1);
        let conn2 = open_read_only(&second).unwrap();
        assert_eq!(telemetry_times(&conn2).len(), 1);
    }

    #[test]
    fn settings_clear_marks_old_file_for_discard_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        recorder.push_setup(wing("P5"));
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let first = recorder.active_path().expect("first active path");

        // Trigger explicit user Clear via settings.json.
        fs::write(dir.path().join(SETTINGS), r#"{"clear": 1}"#).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let second = loop {
            if let Some(path) = recorder.active_path()
                && path != first
            {
                break path;
            }
            assert!(Instant::now() < deadline, "settings clear never rotated");
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(recorder);

        assert!(discard_marker_path(&first).exists());
        let conn1 = open_read_only(&first).unwrap();
        assert_eq!(telemetry_times(&conn1).len(), 1);
        let conn2 = open_read_only(&second).unwrap();
        assert_eq!(reasons(&conn2), ["cleared"]);
        let sets: i64 = conn2
            .query_row("SELECT count(*) FROM setup_set", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sets, 1);
    }

    #[test]
    fn stop_flushes_at_most_one_batch_and_removes_active_json() {
        let dir = tempfile::tempdir().unwrap();
        let (recorder, go) = held(dir.path());
        let shared = recorder.shared.clone();
        let path = recorder.active_path().expect("active path");
        let held_at = shared.transactions.load(Ordering::Relaxed);

        for i in 0..2_500 {
            record(&recorder, &telemetry(1, 10.0 + f64::from(i) * 0.001));
        }
        recorder.stop();
        go.send(()).unwrap();
        drop(recorder);

        assert_eq!(shared.transactions.load(Ordering::Relaxed) - held_at, 1);
        assert!(!dir.path().join(ACTIVE_FILE).exists());
        let conn = open_read_only(&path).unwrap();
        assert!(telemetry_times(&conn).len() <= MAX_BATCH_TELEMETRY);
    }

    #[test]
    fn empty_clear_rotation_flush_returns_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.flush();
        let started = Instant::now();
        recorder.clear();
        recorder.flush();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "empty clear rotation flush stalled for {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn restart_preserves_restarted_active_json() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut recorder = Recorder::start_inner(
            dir.path().to_path_buf(),
            None,
            None,
            0.0,
            None,
            fail.clone(),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let first = recorder.active_path().expect("first active path");

        // Force writer failure on clear rotation, then restart; active.json must survive drop of
        // the old Recorder handle.
        fail.store(true, Ordering::Relaxed);
        recorder.clear();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "writer never failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        recorder.restart().unwrap();
        recorder.flush();
        let active = active_database(dir.path()).expect("active.json must remain present after restart");
        assert_ne!(active, first);
    }

    #[test]
    fn clear_followed_by_stop_does_not_write_cleared_epoch_to_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let (recorder, go) = held(dir.path());
        let old_path = recorder.active_path().expect("old active path");
        recorder.clear();
        recorder.stop();
        go.send(()).unwrap();
        drop(recorder);

        let conn = open_read_only(&old_path).unwrap();
        assert_eq!(
            reasons(&conn),
            ["start"],
            "stop after clear must not write a trailing Cleared epoch into the old weekend file"
        );
    }

    #[test]
    fn clear_and_restart_recovers_from_unopenable_previous_container() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut recorder = Recorder::start_inner(
            dir.path().to_path_buf(),
            None,
            None,
            0.0,
            None,
            fail.clone(),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let broken = recorder.active_path().expect("active path");

        // Trigger failure so writer exits and releases file handles, then corrupt the old file.
        fail.store(true, Ordering::Relaxed);
        recorder.clear();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "writer never failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::write(&broken, b"CORRUPTED_CONTAINER_BYTES").unwrap();

        // Restarting with the pending clear must skip reopening `broken` and open a fresh container.
        recorder.restart().unwrap();
        recorder.push_scoring(session("Monza", "race", 20.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 20.0));
        recorder.flush();
        let recovered = recorder.active_path().expect("recovered active path");
        assert_ne!(recovered, broken);
        drop(recorder);

        let conn = open_read_only(&recovered).unwrap();
        assert_eq!(reasons(&conn), ["cleared"]);
        assert_eq!(
            telemetry_times(&conn)
                .into_iter()
                .map(|(_, t)| t)
                .collect::<Vec<_>>(),
            [20.0]
        );
    }

    #[test]
    fn settings_clear_right_before_stop_still_writes_discard_marker() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let path = recorder.active_path().expect("active path");

        // Write Clear into settings.json and stop immediately (well within 2 s SETTINGS_CHECK).
        fs::write(dir.path().join(SETTINGS), r#"{"clear": 1}"#).unwrap();
        drop(recorder);

        assert!(
            discard_marker_path(&path).exists(),
            "clear requested right before exit must still mark the recording for discard"
        );
    }

    #[test]
    fn restart_after_failed_clear_preserves_new_weekend_setup() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut recorder = Recorder::start_inner(
            dir.path().to_path_buf(),
            None,
            None,
            0.0,
            None,
            fail.clone(),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.push_setup(wing("P3"));
        recorder.flush();

        // Fail the clear rotation, then push the new weekend's setup before restarting.
        fail.store(true, Ordering::Relaxed);
        recorder.clear();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "writer never failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        recorder.push_setup(wing("P7"));
        recorder.restart().unwrap();
        recorder.push_scoring(session("Monza", "race", 20.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 20.0));
        recorder.flush();
        let recovered = recorder.active_path().expect("recovered active path");
        drop(recorder);

        let conn = open_read_only(&recovered).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM setup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "new weekend's setup must survive failed clear + restart");
    }

    #[test]
    fn restart_after_failed_clear_clears_stale_active_json_when_fresh_open_fails() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut recorder = Recorder::start_inner(
            dir.path().to_path_buf(),
            None,
            None,
            0.0,
            None,
            fail.clone(),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let first = recorder.active_path().expect("first active path");
        assert_eq!(active_database(dir.path()), Some(first));

        fail.store(true, Ordering::Relaxed);
        recorder.clear();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "writer never failed");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Block `publish_active_json` so the restarted writer's fresh open fails too.
        fs::create_dir(dir.path().join("active.json.tmp")).unwrap();
        recorder.restart().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "restarted writer never failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(recorder);

        assert_eq!(
            active_database(dir.path()),
            None,
            "stale active.json pointing to the cleared pre-restart file must not remain after drop"
        );
    }

    #[test]
    fn restart_applies_pending_settings_clear_before_reopening_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut fired = false;
        let mut recorder = Recorder::start_inner(
            dir.path().to_path_buf(),
            None,
            None,
            0.0,
            Some(Box::new(move || {
                if !fired {
                    fired = true;
                    panic!("injected writer failure without queue.clear");
                }
            })),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !recorder.failed() {
            assert!(Instant::now() < deadline, "writer never failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        let broken = recorder.active_path().expect("broken active path");
        fs::write(&broken, b"CORRUPTED_CONTAINER_BYTES").unwrap();
        fs::write(dir.path().join(SETTINGS), r#"{"clear": 1}"#).unwrap();

        recorder.restart().unwrap();
        recorder.push_scoring(session("Spa", "race", 25.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 25.0));
        recorder.flush();
        let recovered = recorder.active_path().expect("recovered active path");
        assert_ne!(recovered, broken);
        drop(recorder);

        assert!(discard_marker_path(&broken).exists());
        let conn = open_read_only(&recovered).unwrap();
        assert_eq!(reasons(&conn), ["cleared"]);
        assert_eq!(
            telemetry_times(&conn)
                .into_iter()
                .map(|(_, t)| t)
                .collect::<Vec<_>>(),
            [25.0]
        );
    }

    #[test]
    fn empty_recording_is_marked_discard_on_rotate_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        // Weekend A: pilot drives (has player telemetry).
        recorder.push_scoring(session("Spa", "race", 10.0), vec![standing(1, true, 0.0)]);
        record(&recorder, &telemetry(1, 10.0));
        recorder.flush();
        let race_a = recorder.active_path().expect("race A path");

        // Weekend B: pilot loads a track but never drives (0 player rows).
        recorder.clear();
        recorder.push_scoring(session("Monza", "practice", 5.0), vec![standing(1, true, 0.0)]);
        recorder.flush();
        let empty_b = recorder.active_path().expect("empty B path");
        assert_ne!(race_a, empty_b);
        assert!(
            !discard_marker_path(&race_a).exists(),
            "recording with player rows must not be marked discard on rotate"
        );

        // Weekend C: rotating away from empty B marks B discard while keeping real race A untouched.
        recorder.clear();
        recorder.flush();
        let empty_c = recorder.active_path().expect("empty C path");
        assert_ne!(empty_b, empty_c);
        assert!(
            discard_marker_path(&empty_b).exists(),
            "empty B must be marked discard on rotate"
        );
        assert!(
            race_a.exists() && !discard_marker_path(&race_a).exists(),
            "real race A must remain untouched on rotate"
        );

        // Stopping on empty C marks C for discard too.
        drop(recorder);
        assert!(
            discard_marker_path(&empty_c).exists(),
            "empty recording must be marked discard on stop"
        );
    }

    #[test]
    fn resolve_recordings_root_precedence_and_invalid_pointer_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let default_root = dir.path().join("default_recordings");
        let custom_root = dir.path().join("custom_recordings");
        let env_root = dir.path().join("env_recordings");
        let pointer = dir.path().join("recordings_dir");

        // Missing pointer file -> default
        assert_eq!(
            resolve_recordings_root(None, Some(&pointer), default_root.clone()),
            default_root
        );

        // Blank / whitespace pointer file -> default
        fs::write(&pointer, "   \r\n\t ").unwrap();
        assert_eq!(
            resolve_recordings_root(None, Some(&pointer), default_root.clone()),
            default_root
        );

        // Relative pointer path -> default (Review Focus #5)
        fs::write(&pointer, "relative/recordings\n").unwrap();
        assert_eq!(
            resolve_recordings_root(None, Some(&pointer), default_root.clone()),
            default_root
        );

        // Multiline / NUL corrupted pointer file -> default (Final review finding)
        fs::write(
            &pointer,
            format!("{}\n{}\n", custom_root.display(), env_root.display()),
        )
        .unwrap();
        assert_eq!(
            resolve_recordings_root(None, Some(&pointer), default_root.clone()),
            default_root
        );

        // Valid absolute path with surrounding whitespace -> custom root
        fs::write(&pointer, format!("  {}  \r\n", custom_root.display())).unwrap();
        assert_eq!(
            resolve_recordings_root(None, Some(&pointer), default_root.clone()),
            custom_root
        );

        // Env override wins over pointer file and default
        assert_eq!(
            resolve_recordings_root(
                Some(env_root.as_os_str()),
                Some(&pointer),
                default_root.clone()
            ),
            env_root
        );
    }

    #[test]
    fn set_recordings_root_override_writes_and_resets_default() {
        let dir = tempfile::tempdir().unwrap();
        let default_root = dir.path().join("default_recordings");
        let custom_root = dir.path().join("custom_recordings");
        let pointer = dir.path().join("nested").join("recordings_dir");

        set_recordings_root_override_at(&pointer, &default_root, Some(&custom_root)).unwrap();
        assert!(pointer.is_file());
        assert_eq!(
            resolve_recordings_root(None, Some(&pointer), default_root.clone()),
            custom_root
        );

        // Setting equal to default removes the pointer file
        set_recordings_root_override_at(&pointer, &default_root, Some(&default_root)).unwrap();
        assert!(!pointer.exists());

        // Setting custom again then None removes the pointer file
        set_recordings_root_override_at(&pointer, &default_root, Some(&custom_root)).unwrap();
        assert!(pointer.exists());
        set_recordings_root_override_at(&pointer, &default_root, None).unwrap();
        assert!(!pointer.exists());
    }
}
