//! Live optimization, post-close finalization, and discard/empty cleanup of telemetry recordings.

pub mod index;

use bono_sim::recorder::{
    LIVE_SUFFIX, discard_marker_path, ensure_vfs, is_pid_alive, normalize_path_lexically,
    open_read_write, paths_equivalent, read_active, remove_database, remove_recording_files,
    set_recordings_root_override,
};
use bono_vfs::{
    Error as VfsError,
    optimize::{Background, Progress, Settings, optimize_with_progress},
    precision::Spec,
};
use rusqlite::ErrorCode;
use std::{
    collections::{BTreeMap, HashSet},
    fmt, fs,
    io::{self, ErrorKind, Read, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

/// Simulator subdirectories managed under the recordings root.
pub(crate) const SIM_FOLDERS: [&str; 3] = ["lmu", "iracing", "raceroom"];

/// Chunk size for cross-device recording copies.
const MOVE_COPY_CHUNK_BYTES: usize = 1024 * 1024;

/// Maximum consecutive retry attempts for a single `.live.db` before deferring until the next idle
/// scan.
const MAX_RETRY_ATTEMPTS: u32 = 12;

/// Live snapshot of an in-progress `.live.db` -> `.db` finalization pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalizationSnapshot {
    pub current_file: PathBuf,
    pub files_done: usize,
    pub files_total: usize,
    pub chunks_done: u64,
    pub chunks_total: u64,
}

impl FinalizationSnapshot {
    pub fn file_fraction(&self) -> f32 {
        if self.chunks_total == 0 {
            0.0
        } else {
            (self.chunks_done as f32 / self.chunks_total as f32).clamp(0.0, 1.0)
        }
    }

    pub fn overall_fraction(&self) -> f32 {
        let total = self.files_total.max(1) as f32;
        ((self.files_done as f32 + self.file_fraction()) / total).clamp(0.0, 1.0)
    }
}

/// Shared progress counters updated while moving recordings to a new root directory.
#[derive(Default, Debug)]
pub struct MoveProgress {
    pub files_done: AtomicUsize,
    pub files_total: AtomicUsize,
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
}

impl MoveProgress {
    pub fn fraction(&self) -> f32 {
        let bytes_total = self.bytes_total.load(Ordering::Relaxed);
        if bytes_total > 0 {
            let done = self.bytes_done.load(Ordering::Relaxed);
            return (done as f32 / bytes_total as f32).clamp(0.0, 1.0);
        }
        let files_total = self.files_total.load(Ordering::Relaxed);
        if files_total > 0 {
            let done = self.files_done.load(Ordering::Relaxed);
            return (done as f32 / files_total as f32).clamp(0.0, 1.0);
        }
        0.0
    }
}

/// Outcome of a successful recordings-root switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRootOutcome {
    pub new_root: PathBuf,
    /// Number of cross-device source files that could not be removed from the old folder after the
    /// copy and root switch succeeded (for example, because another program held them open).
    pub leftover_sources: usize,
}

/// Typed failure returned by [`RecordingsManager::delete`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteError {
    InvalidPath,
    ActiveRecording,
    NotFound,
    ManagerStopped,
    Io(String),
}

impl fmt::Display for DeleteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("Refusing to delete path outside managed recordings folders"),
            Self::ActiveRecording => f.write_str("Cannot delete an active recording"),
            Self::NotFound => f.write_str("Recording no longer exists at that path"),
            Self::ManagerStopped => f.write_str("Recordings manager is shutting down"),
            Self::Io(e) => f.write_str(e),
        }
    }
}

/// Reason a recordings-root switch or move failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveErrorKind {
    SimRunning,
    Invalid(RootChangeInvalid),
    DestinationUnwritable(String),
    Collision(PathBuf),
    Cancelled,
    PersistFailed(String),
    ManagerStopped,
    Io(String),
}

/// Error returned when switching/moving the recordings root fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveError {
    pub kind: MoveErrorKind,
    /// Number of already-moved files whose rollback rename failed (normally `0`).
    pub rollback_failed: usize,
}

impl MoveError {
    fn new(kind: MoveErrorKind) -> Self {
        Self {
            kind,
            rollback_failed: 0,
        }
    }
}

impl fmt::Display for MoveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            MoveErrorKind::SimRunning => {
                f.write_str("Cannot change the recordings folder while a simulator is running")
            }
            MoveErrorKind::Invalid(RootChangeInvalid::NotAbsolute) => {
                f.write_str("Destination path must be absolute")
            }
            MoveErrorKind::Invalid(RootChangeInvalid::SameFolder) => {
                f.write_str("Selected folder is already the current recordings folder")
            }
            MoveErrorKind::Invalid(RootChangeInvalid::NestedFolder) => f.write_str(
                "Cannot move recordings into a folder nested inside or containing the current folder",
            ),
            MoveErrorKind::Invalid(RootChangeInvalid::NetworkPath) => f.write_str(
                "Network folders are not supported for live SQLite WAL recordings",
            ),
            MoveErrorKind::DestinationUnwritable(e) => {
                write!(f, "Destination folder is not writable: {e}")
            }
            MoveErrorKind::Collision(path) => {
                write!(f, "Destination already contains {}", path.display())
            }
            MoveErrorKind::Cancelled => {
                f.write_str("Move cancelled because a simulator started or Bono is closing")
            }
            MoveErrorKind::PersistFailed(e) => {
                write!(f, "Could not save recordings folder setting: {e}")
            }
            MoveErrorKind::ManagerStopped => f.write_str("Recordings manager is shutting down"),
            MoveErrorKind::Io(e) => f.write_str(e),
        }
    }
}

/// Validation failures for a requested recordings-root change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootChangeInvalid {
    NotAbsolute,
    SameFolder,
    NestedFolder,
    NetworkPath,
}

/// Validates that `new_root` is an acceptable target folder relative to `old_root`.
///
/// Purely lexical (no filesystem or OS I/O), so it is safe to call from the UI thread.
pub fn validate_root_change(
    old_root: &Path,
    new_root: &Path,
    move_existing: bool,
) -> Result<(), RootChangeInvalid> {
    if !new_root.is_absolute() {
        return Err(RootChangeInvalid::NotAbsolute);
    }
    if is_unc_path(new_root) {
        return Err(RootChangeInvalid::NetworkPath);
    }
    if paths_equivalent(old_root, new_root) {
        return Err(RootChangeInvalid::SameFolder);
    }
    if move_existing && (is_nested_path(old_root, new_root) || is_nested_path(new_root, old_root)) {
        return Err(RootChangeInvalid::NestedFolder);
    }
    Ok(())
}

fn is_unc_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(
            path.components().next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Detects UNC shares and (on Windows) mapped network drives via `GetDriveTypeW` (`DRIVE_REMOTE`).
/// Must run off the UI thread.
fn is_network_path(path: &Path) -> bool {
    if is_unc_path(path) {
        return true;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        // Win32 `DRIVE_REMOTE` return value documented for `GetDriveTypeW`.
        const DRIVE_REMOTE: u32 = 4;
        if let Some(Component::Prefix(p)) = path.components().next()
            && let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = p.kind()
        {
            let root: [u16; 4] = [letter as u16, b':' as u16, b'\\' as u16, 0];
            // SAFETY: `root` is a valid NUL-terminated UTF-16 root path ("X:\\").
            return unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE;
        }
    }
    false
}

/// Checks off the UI thread whether `root` is reachable (exists and is readable, or has an existing
/// directory ancestor so `create_dir_all` can create it when a simulator starts).
fn is_root_available(root: &Path) -> bool {
    if root.is_dir() {
        return fs::read_dir(root).is_ok();
    }
    if root.exists() {
        return false;
    }
    root.ancestors()
        .skip(1)
        .find(|p| p.exists())
        .is_some_and(|p| p.is_dir())
}

/// Ensures `root` and its simulator subdirectories exist and accept file creation.
fn probe_root_writable(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let probe_name = format!(".bono-write-probe-{}", std::process::id());
    for sim in SIM_FOLDERS {
        let sim_dir = root.join(sim);
        fs::create_dir_all(&sim_dir)?;
        let probe = sim_dir.join(&probe_name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&probe)?;
        file.write_all(b"")?;
        drop(file);
        let _ = fs::remove_file(&probe);
    }
    Ok(())
}

/// Returns whether `candidate` is strictly inside `parent` after lexical normalization.
fn is_nested_path(parent: &Path, candidate: &Path) -> bool {
    let parent = normalize_path_lexically(parent);
    let candidate = normalize_path_lexically(candidate);
    let p_comps: Vec<String> = parent
        .components()
        .map(|c| normalize_comp_str(c.as_os_str()))
        .collect();
    let c_comps: Vec<String> = candidate
        .components()
        .map(|c| normalize_comp_str(c.as_os_str()))
        .collect();
    c_comps.len() > p_comps.len() && c_comps[..p_comps.len()] == p_comps[..]
}

fn normalize_comp_str(s: &std::ffi::OsStr) -> String {
    let text = s.to_string_lossy();
    #[cfg(windows)]
    {
        text.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        text.into_owned()
    }
}

struct ActiveFinalization {
    current_file: PathBuf,
    files_done: usize,
    files_total: usize,
    progress: Arc<Progress>,
}

/// Background manager for live `bono-vfs` optimization, idle finalization (`.live.db` -> `.db`),
/// discard/empty cleanup, coordinated deletion, and root-directory moves across all real
/// simulators.
pub struct RecordingsManager {
    tx: Option<Sender<Command>>,
    shared: Arc<Shared>,
    last_sim_running: Option<bool>,
    last_active: Option<PathBuf>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    sim_running: AtomicBool,
    app_quit: AtomicBool,
    cancel_finalize: AtomicBool,
    root_unavailable: AtomicBool,
    pending_commands: AtomicUsize,
    generation: AtomicU64,
    root: Mutex<PathBuf>,
    active_finalization: Mutex<Option<ActiveFinalization>>,
}

impl Shared {
    fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn set_finalization(&self, active: Option<ActiveFinalization>) {
        *self
            .active_finalization
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = active;
    }
}

enum Command {
    Sync {
        sim_running: bool,
        active_db: Option<PathBuf>,
    },
    Delete {
        path: PathBuf,
        reply: oneshot::Sender<Result<(), DeleteError>>,
    },
    ChangeRoot {
        new_root: PathBuf,
        reset_to_default: bool,
        move_existing: bool,
        progress: Arc<MoveProgress>,
        reply: oneshot::Sender<Result<ChangeRootOutcome, MoveError>>,
    },
    Shutdown,
}

type PersistOverrideFn = Arc<dyn Fn(Option<&Path>) -> io::Result<()> + Send + Sync>;

#[derive(Clone)]
struct RecordingsOptions {
    live_interval: Duration,
    /// Chunks at the tail of an active `.live.db` kept in fast ZSTD rather than re-encoded to
    /// `STRUCT` while readers are querying recent laps. Finalization still uses `tail_chunks = 0`.
    live_tail_chunks: u64,
    startup_grace: Duration,
    retry_initial: Duration,
    retry_max: Duration,
    idle_scan_interval: Duration,
    initial_delay: Duration,
    cleanup_legacy_temp: bool,
    persist_override: Option<PersistOverrideFn>,
}

impl RecordingsOptions {
    fn production() -> Self {
        Self {
            live_interval: Duration::from_secs(30),
            live_tail_chunks: 16,
            startup_grace: Duration::from_secs(5),
            retry_initial: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            idle_scan_interval: Duration::from_secs(60),
            initial_delay: Duration::from_millis(500),
            cleanup_legacy_temp: true,
            persist_override: None,
        }
    }
}

/// Removes orphaned pre-upgrade legacy `telemetry.db*` files left in `%TEMP%\bono\{iracing,raceroom}`.
fn cleanup_legacy_temp_recordings() {
    let base = std::env::temp_dir().join("bono");
    for sim in ["iracing", "raceroom"] {
        let dir = base.join(sim);
        if dir.is_dir() {
            remove_database(&dir);
        }
    }
}

/// Dedicated Rayon thread count for post-close finalization.
///
/// Always `>= 1` so `bono-vfs` builds a dedicated pool and never touches Rayon's global thread
/// pool (which `src/synthesizer/radio.rs` uses for real-time radio TTS audio effects).
fn finalize_threads() -> usize {
    let cores = thread::available_parallelism().map_or(2, NonZeroUsize::get);
    (cores / 2).clamp(1, 4)
}

impl RecordingsManager {
    /// Starts the manager only in live mode; returns `None` in `--replay` mode.
    pub fn start_if_live(replaying: bool, root: PathBuf) -> Option<Self> {
        (!replaying).then(|| Self::start(root))
    }

    /// Starts the background worker with production intervals.
    pub fn start(root: PathBuf) -> Self {
        Self::start_with_options(root, RecordingsOptions::production())
    }

    fn start_with_options(root: PathBuf, options: RecordingsOptions) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            sim_running: AtomicBool::new(false),
            app_quit: AtomicBool::new(false),
            cancel_finalize: AtomicBool::new(false),
            root_unavailable: AtomicBool::new(false),
            pending_commands: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            root: Mutex::new(root.clone()),
            active_finalization: Mutex::new(None),
        });
        let worker_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("bono recordings".into())
            .spawn(move || worker(root, options, rx, worker_shared))
            .ok();
        if thread.is_none() {
            log::warn!("Failed to spawn recordings manager thread");
        }
        Self {
            tx: Some(tx),
            shared,
            last_sim_running: None,
            last_active: None,
            thread,
        }
    }

    /// Active recordings root directory.
    pub fn root(&self) -> PathBuf {
        self.shared
            .root
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether the active recordings folder is currently unreachable (for example, an unplugged
    /// external drive).
    pub fn is_root_unavailable(&self) -> bool {
        self.shared.root_unavailable.load(Ordering::Acquire)
    }

    /// Monotonic counter incremented when recordings change on disk (finalized, deleted, auto-cleaned,
    /// or root switched).
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Whether a `.live.db` -> `.db` finalization pass is currently running.
    pub fn is_finalizing(&self) -> bool {
        self.shared
            .active_finalization
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Live progress snapshot of the currently running finalization batch, if any.
    pub fn finalization_progress(&self) -> Option<FinalizationSnapshot> {
        let guard = self
            .shared
            .active_finalization
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let active = guard.as_ref()?;
        Some(FinalizationSnapshot {
            current_file: active.current_file.clone(),
            files_done: active.files_done,
            files_total: active.files_total,
            chunks_done: active.progress.done(),
            chunks_total: active.progress.total(),
        })
    }

    /// Cooperatively deletes a saved recording (cancelling finalization first if needed).
    pub fn delete(&self, path: PathBuf) -> oneshot::Receiver<Result<(), DeleteError>> {
        let (reply, rx) = oneshot::channel();
        let Some(tx) = &self.tx else {
            let _ = reply.send(Err(DeleteError::ManagerStopped));
            return rx;
        };
        self.shared.pending_commands.fetch_add(1, Ordering::SeqCst);
        self.shared.cancel_finalize.store(true, Ordering::SeqCst);
        if tx.send(Command::Delete { path, reply }).is_err() {
            self.shared.pending_commands.fetch_sub(1, Ordering::SeqCst);
        }
        rx
    }

    /// Switches the recordings root directory, optionally moving existing recordings first.
    pub fn change_root(
        &self,
        new_root: PathBuf,
        reset_to_default: bool,
        move_existing: bool,
        progress: Arc<MoveProgress>,
    ) -> oneshot::Receiver<Result<ChangeRootOutcome, MoveError>> {
        let (reply, rx) = oneshot::channel();
        let Some(tx) = &self.tx else {
            let _ = reply.send(Err(MoveError::new(MoveErrorKind::ManagerStopped)));
            return rx;
        };
        self.shared.pending_commands.fetch_add(1, Ordering::SeqCst);
        self.shared.cancel_finalize.store(true, Ordering::SeqCst);
        if tx
            .send(Command::ChangeRoot {
                new_root,
                reset_to_default,
                move_existing,
                progress,
                reply,
            })
            .is_err()
        {
            self.shared.pending_commands.fetch_sub(1, Ordering::SeqCst);
        }
        rx
    }

    /// Non-blocking UI-thread update of simulator running state and active recording path.
    pub fn sync(&mut self, sim_running: bool, active_db: Option<&Path>) {
        self.shared.sim_running.store(sim_running, Ordering::SeqCst);
        if sim_running {
            self.shared.cancel_finalize.store(true, Ordering::SeqCst);
        }
        let unchanged =
            self.last_sim_running == Some(sim_running) && self.last_active.as_deref() == active_db;
        if unchanged {
            return;
        }
        self.last_sim_running = Some(sim_running);
        self.last_active = active_db.map(Path::to_path_buf);
        if let Some(tx) = &self.tx {
            let _ = tx.send(Command::Sync {
                sim_running,
                active_db: self.last_active.clone(),
            });
        }
    }

    /// Cooperatively cancels any active optimization and joins the worker thread off the UI thread.
    pub fn shutdown(mut self) -> tokio::task::JoinHandle<()> {
        self.signal_stop();
        let thread = self.thread.take();
        tokio::task::spawn_blocking(move || {
            if let Some(handle) = thread {
                let _ = handle.join();
            }
        })
    }

    fn signal_stop(&mut self) {
        self.shared.app_quit.store(true, Ordering::SeqCst);
        self.shared.cancel_finalize.store(true, Ordering::SeqCst);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Command::Shutdown);
        }
    }
}

impl Drop for RecordingsManager {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct PendingEntry {
    next_try: Instant,
    attempts: u32,
    explicit: bool,
}

struct LiveOptimizer {
    path: PathBuf,
    bg: Background,
}

struct WorkerState {
    root: PathBuf,
    options: RecordingsOptions,
    shared: Arc<Shared>,
    finalize_threads: usize,
    sim_running: bool,
    live: Option<LiveOptimizer>,
    pending: BTreeMap<PathBuf, PendingEntry>,
    /// Number of recordings finalized in the current idle batch.
    batch_done: usize,
    /// Unrecoverable/corrupt `.live.db` paths skipped for this process lifetime so they never
    /// retry-loop indefinitely.
    skipped: HashSet<PathBuf>,
    next_scan: Instant,
}

fn worker(root: PathBuf, options: RecordingsOptions, rx: Receiver<Command>, shared: Arc<Shared>) {
    if let Err(e) = ensure_vfs() {
        log::error!("Recordings manager failed to register bono-vfs: {e}");
        return;
    }
    if options.cleanup_legacy_temp {
        cleanup_legacy_temp_recordings();
    }

    shared
        .root_unavailable
        .store(!is_root_available(&root), Ordering::Release);

    let mut state = WorkerState {
        root,
        finalize_threads: finalize_threads(),
        sim_running: shared.sim_running.load(Ordering::SeqCst),
        live: None,
        pending: BTreeMap::new(),
        batch_done: 0,
        skipped: HashSet::new(),
        next_scan: Instant::now() + options.initial_delay,
        options,
        shared,
    };

    loop {
        if state.shared.app_quit.load(Ordering::SeqCst) || state.drain_commands(&rx) {
            break;
        }
        state.drain_live_logs();

        let idle = !state.sim_running && !state.shared.sim_running.load(Ordering::SeqCst);
        if idle {
            let now = Instant::now();
            if now >= state.next_scan {
                state.scan_idle(now);
                state.next_scan = Instant::now() + state.options.idle_scan_interval;
            }
            if let Some(path) = state.next_due_pending(Instant::now()) {
                state.process_pending(path);
                // Re-drain commands immediately between pending items so a simulator start,
                // delete, folder switch, or app quit is noticed without waiting for timeout.
                if state.drain_commands(&rx) {
                    break;
                }
                continue;
            }
            if state.pending.is_empty() {
                state.batch_done = 0;
                state.shared.set_finalization(None);
            }
        } else {
            state.batch_done = 0;
            state.shared.set_finalization(None);
            let now = Instant::now();
            if now >= state.next_scan {
                state.cleanup_while_running();
                state.next_scan = Instant::now() + state.options.idle_scan_interval;
            }
        }

        let wait = state.compute_wait();
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                if state.handle_command(cmd) || state.drain_commands(&rx) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    state.shared.set_finalization(None);
    // Cooperatively stop live Background optimizer before exiting the worker thread.
    state.stop_live(false);
}

impl WorkerState {
    fn drain_commands(&mut self, rx: &Receiver<Command>) -> bool {
        while let Ok(cmd) = rx.try_recv() {
            if self.handle_command(cmd) {
                return true;
            }
        }
        false
    }

    fn handle_command(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Shutdown => true,
            Command::Sync {
                sim_running,
                active_db,
            } => {
                let was_running = self.sim_running;
                self.sim_running = sim_running;
                if sim_running {
                    self.batch_done = 0;
                    self.shared.set_finalization(None);
                }
                self.sync_live(active_db);

                if !sim_running && (was_running || self.next_scan > Instant::now()) {
                    // First idle sync or transition from running -> idle triggers an immediate scan.
                    self.next_scan = Instant::now();
                }
                false
            }
            Command::Delete { path, reply } => {
                self.shared.pending_commands.fetch_sub(1, Ordering::SeqCst);
                let result = self.handle_delete(&path);
                let _ = reply.send(result);
                false
            }
            Command::ChangeRoot {
                new_root,
                reset_to_default,
                move_existing,
                progress,
                reply,
            } => {
                self.shared.pending_commands.fetch_sub(1, Ordering::SeqCst);
                let result =
                    self.handle_change_root(new_root, reset_to_default, move_existing, &progress);
                let _ = reply.send(result);
                false
            }
        }
    }

    fn handle_delete(&mut self, path: &Path) -> Result<(), DeleteError> {
        let Some(parent) = path.parent() else {
            return Err(DeleteError::InvalidPath);
        };
        let in_managed_sim = SIM_FOLDERS
            .iter()
            .any(|sim| paths_equivalent(parent, &self.root.join(sim)));
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(DeleteError::InvalidPath);
        };
        if !in_managed_sim
            || name.contains('/')
            || name.contains('\\')
            || !(name.ends_with(LIVE_SUFFIX) || name.ends_with(".db"))
        {
            return Err(DeleteError::InvalidPath);
        }
        if self
            .live
            .as_ref()
            .is_some_and(|l| paths_equivalent(&l.path, path))
            || file_active_owner(path) != ActiveOwner::None
        {
            return Err(DeleteError::ActiveRecording);
        }
        let target = if path.exists() {
            path.to_path_buf()
        } else if name.ends_with(LIVE_SUFFIX)
            && let Some(promoted) = finalized_path(path)
            && promoted.exists()
        {
            promoted
        } else {
            self.pending.remove(path);
            self.skipped.remove(path);
            return Err(DeleteError::NotFound);
        };
        retry_io_if_sharing(&self.shared.app_quit, || remove_recording_files(&target))
            .map_err(|e| DeleteError::Io(e.to_string()))?;
        self.pending.remove(path);
        self.pending.remove(&target);
        self.skipped.remove(path);
        self.skipped.remove(&target);
        let _ = fs::remove_file(discard_marker_path(path));
        let _ = fs::remove_file(discard_marker_path(&target));
        cleanup_stale_active_json(path);
        cleanup_stale_active_json(&target);
        self.shared.bump_generation();
        log::info!("Deleted recording {}", target.display());
        Ok(())
    }

    fn handle_change_root(
        &mut self,
        new_root: PathBuf,
        reset_to_default: bool,
        move_existing: bool,
        progress: &MoveProgress,
    ) -> Result<ChangeRootOutcome, MoveError> {
        if self.sim_running
            || self.shared.sim_running.load(Ordering::SeqCst)
            || self.live.is_some()
            || any_folder_has_live_active(&self.root)
        {
            return Err(MoveError::new(MoveErrorKind::SimRunning));
        }
        if let Err(err) = validate_root_change(&self.root, &new_root, move_existing) {
            return Err(MoveError::new(MoveErrorKind::Invalid(err)));
        }
        if is_network_path(&new_root) {
            return Err(MoveError::new(MoveErrorKind::Invalid(
                RootChangeInvalid::NetworkPath,
            )));
        }
        if let Err(e) = probe_root_writable(&new_root) {
            return Err(MoveError::new(MoveErrorKind::DestinationUnwritable(
                e.to_string(),
            )));
        }

        let mut renamed_files: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut copied_files: Vec<(PathBuf, PathBuf)> = Vec::new();

        if move_existing {
            let groups = match collect_movable_groups(&self.root) {
                Ok(groups) => groups,
                Err(e) => return Err(MoveError::new(MoveErrorKind::Io(e.to_string()))),
            };
            let total = groups.len();
            let total_bytes: u64 = groups.iter().map(|g| g.total_bytes).sum();
            progress.files_total.store(total, Ordering::Relaxed);
            progress.files_done.store(0, Ordering::Relaxed);
            progress.bytes_total.store(total_bytes, Ordering::Relaxed);
            progress.bytes_done.store(0, Ordering::Relaxed);

            // Pre-flight collision check so we never overwrite or partially move into an occupied
            // destination.
            for group in &groups {
                let dst_dir = new_root.join(group.sim);
                for src in &group.files {
                    if let Some(name) = src.file_name() {
                        let dst = dst_dir.join(name);
                        if dst.exists() {
                            return Err(MoveError::new(MoveErrorKind::Collision(dst)));
                        }
                    }
                }
            }

            let cancel_check = || {
                self.shared.sim_running.load(Ordering::SeqCst)
                    || self.shared.app_quit.load(Ordering::SeqCst)
            };

            let mut moved = 0usize;
            for group in &groups {
                if cancel_check() || any_folder_has_live_active(&self.root) {
                    let rollback_failed =
                        rollback_move(&renamed_files, &copied_files, &self.shared.app_quit);
                    if moved > 0 {
                        self.shared.bump_generation();
                    }
                    return Err(MoveError {
                        kind: MoveErrorKind::Cancelled,
                        rollback_failed,
                    });
                }
                let dst_dir = new_root.join(group.sim);
                if let Err(e) = move_recording_group(
                    &group.files,
                    &dst_dir,
                    progress,
                    &cancel_check,
                    &self.shared.app_quit,
                    &mut renamed_files,
                    &mut copied_files,
                ) {
                    let rollback_failed =
                        rollback_move(&renamed_files, &copied_files, &self.shared.app_quit);
                    if !renamed_files.is_empty() || !copied_files.is_empty() {
                        self.shared.bump_generation();
                    }
                    let kind = if e.kind() == ErrorKind::Interrupted {
                        MoveErrorKind::Cancelled
                    } else {
                        MoveErrorKind::Io(e.to_string())
                    };
                    return Err(MoveError {
                        kind,
                        rollback_failed,
                    });
                }
                moved += 1;
                progress.files_done.store(moved, Ordering::Relaxed);
            }
        }

        // Re-check before persisting the pointer file and flipping `self.root` in case a
        // simulator launched or Bono started quitting during the move.
        if self.shared.sim_running.load(Ordering::SeqCst)
            || self.shared.app_quit.load(Ordering::SeqCst)
            || any_folder_has_live_active(&self.root)
        {
            let rollback_failed =
                rollback_move(&renamed_files, &copied_files, &self.shared.app_quit);
            if !renamed_files.is_empty() || !copied_files.is_empty() {
                self.shared.bump_generation();
            }
            return Err(MoveError {
                kind: MoveErrorKind::SimRunning,
                rollback_failed,
            });
        }

        let target = (!reset_to_default).then_some(new_root.as_path());
        let persist_result = match &self.options.persist_override {
            Some(f) => f(target),
            None => set_recordings_root_override(target),
        };
        if let Err(e) = persist_result {
            let rollback_failed =
                rollback_move(&renamed_files, &copied_files, &self.shared.app_quit);
            if !renamed_files.is_empty() || !copied_files.is_empty() {
                self.shared.bump_generation();
            }
            return Err(MoveError {
                kind: MoveErrorKind::PersistFailed(e.to_string()),
                rollback_failed,
            });
        }

        self.root = new_root.clone();
        *self
            .shared
            .root
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = new_root.clone();
        self.shared.root_unavailable.store(false, Ordering::Release);
        self.pending.clear();
        self.skipped.clear();
        self.batch_done = 0;
        self.shared.set_finalization(None);
        self.next_scan = Instant::now();
        self.shared.bump_generation();

        // Cross-device moves keep source files intact until the pointer file and new root are
        // committed, then delete them here so an aborted move never splits the library.
        let mut leftover_sources = 0usize;
        for (src, dst) in &copied_files {
            if let Err(e) = retry_io_if_sharing(&self.shared.app_quit, || fs::remove_file(src))
                && e.kind() != ErrorKind::NotFound
            {
                leftover_sources += 1;
                log::warn!(
                    "Copied {} to {} but could not remove source: {e}",
                    src.display(),
                    dst.display()
                );
            }
        }

        log::info!("Switched recordings folder to {}", new_root.display());
        Ok(ChangeRootOutcome {
            new_root,
            leftover_sources,
        })
    }

    fn sync_live(&mut self, active_db: Option<PathBuf>) {
        let desired = active_db.filter(|p| is_live_filename(p) && p.is_file());
        if self.live.as_ref().map(|l| &l.path) == desired.as_ref() {
            return;
        }
        self.stop_live(true);
        if let Some(path) = desired {
            let Some(path_str) = path.to_str() else {
                log::warn!(
                    "Skipping live optimization for non-UTF-8 path: {}",
                    path.display()
                );
                return;
            };
            let mut settings = Settings::recording(Some(Spec::bono_split(0, -2)));
            settings.tail_chunks = self.options.live_tail_chunks;
            log::debug!("Starting live bono-vfs optimization for {}", path.display());
            let bg = Background::start(path_str, settings, self.options.live_interval);
            // If this path happened to be in pending, remove it while active.
            self.pending.remove(&path);
            self.live = Some(LiveOptimizer { path, bg });
        }
    }

    fn stop_live(&mut self, enqueue_previous: bool) {
        if let Some(live) = self.live.take() {
            log_live_outcome(&live.path, live.bg.take_last());
            drop(live.bg);
            if enqueue_previous {
                self.pending.insert(
                    live.path,
                    PendingEntry {
                        next_try: Instant::now(),
                        attempts: 0,
                        explicit: true,
                    },
                );
                self.next_scan = Instant::now();
            }
        }
    }

    fn drain_live_logs(&self) {
        if let Some(live) = &self.live {
            log_live_outcome(&live.path, live.bg.take_last());
        }
    }

    fn compute_wait(&self) -> Duration {
        let now = Instant::now();
        let idle = !self.sim_running && !self.shared.sim_running.load(Ordering::SeqCst);
        if !idle {
            return self
                .next_scan
                .saturating_duration_since(now)
                .min(Duration::from_secs(1))
                .max(Duration::from_millis(10));
        }
        let mut wait = self.next_scan.saturating_duration_since(now);
        for entry in self.pending.values() {
            wait = wait.min(entry.next_try.saturating_duration_since(now));
        }
        wait.max(Duration::from_millis(10))
    }

    fn next_due_pending(&self, now: Instant) -> Option<PathBuf> {
        self.pending
            .iter()
            .filter(|(_, entry)| entry.next_try <= now)
            .map(|(path, _)| path.clone())
            .next()
    }

    fn scan_idle(&mut self, now: Instant) {
        self.shared
            .root_unavailable
            .store(!is_root_available(&self.root), Ordering::Release);
        for sim in SIM_FOLDERS {
            let sim_dir = self.root.join(sim);
            if !sim_dir.is_dir() {
                continue;
            }
            if folder_has_external_live_active(&sim_dir) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&sim_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(stem) = name.strip_suffix(".discard") {
                    let target = sim_dir.join(stem);
                    if !target.exists() {
                        let _ = fs::remove_file(&path);
                    }
                    continue;
                }
                if !name.ends_with(LIVE_SUFFIX) {
                    continue;
                }
                if self.live.as_ref().is_some_and(|l| l.path == path)
                    || self.pending.contains_key(&path)
                    || self.skipped.contains(&path)
                {
                    continue;
                }
                if file_active_owner(&path) == ActiveOwner::External {
                    continue;
                }
                let delay = file_startup_grace_remaining(&path, self.options.startup_grace);
                self.pending.insert(
                    path,
                    PendingEntry {
                        next_try: now + delay,
                        attempts: 0,
                        explicit: false,
                    },
                );
            }
        }
    }

    fn process_pending(&mut self, path: PathBuf) {
        let Some(entry) = self.pending.get(&path) else {
            return;
        };
        let explicit = entry.explicit;

        if self.live.as_ref().is_some_and(|l| l.path == path) {
            self.pending.remove(&path);
            return;
        }
        if let Some(parent) = path.parent()
            && folder_has_external_live_active(parent)
        {
            self.pending.remove(&path);
            return;
        }
        match file_active_owner(&path) {
            ActiveOwner::External => {
                self.pending.remove(&path);
                return;
            }
            ActiveOwner::InProcess => {
                // Our own stopping in-process recorder (iRacing/RaceRoom) has not yet removed
                // `active.json`; keep in pending with backoff instead of dropping for 60 s.
                self.schedule_retry(&path);
                return;
            }
            ActiveOwner::None => {}
        }
        if !path.exists() {
            let _ = fs::remove_file(discard_marker_path(&path));
            let _ = remove_recording_files(&path);
            self.pending.remove(&path);
            return;
        }
        if !explicit {
            let remaining = file_startup_grace_remaining(&path, self.options.startup_grace);
            if !remaining.is_zero() {
                if let Some(e) = self.pending.get_mut(&path) {
                    e.next_try = Instant::now() + remaining;
                }
                return;
            }
        }

        // Step 1: explicit Clear discard marker.
        let discard = discard_marker_path(&path);
        if discard.exists() {
            match remove_recording_files(&path) {
                Ok(()) => {
                    let _ = fs::remove_file(&discard);
                    cleanup_stale_active_json(&path);
                    log::info!("Deleted discarded recording {}", path.display());
                    self.pending.remove(&path);
                    self.shared.bump_generation();
                }
                Err(e) => {
                    log::debug!("Retrying discard of {}: {e}", path.display());
                    self.schedule_retry(&path);
                }
            }
            return;
        }

        // Step 2: RW open (recovers any crash-left WAL without -shm) + cancellable player-row check.
        match check_player_rows(&path, &self.shared) {
            PlayerCheck::HasRows => {}
            PlayerCheck::Paused => {
                log::debug!("Player-row check paused cooperatively for {}", path.display());
                if let Some(e) = self.pending.get_mut(&path) {
                    e.attempts = 0;
                    e.next_try = Instant::now();
                }
                return;
            }
            PlayerCheck::Empty => {
                match remove_recording_files(&path) {
                    Ok(()) => {
                        cleanup_stale_active_json(&path);
                        log::info!("Removed empty recording {}", path.display());
                        self.pending.remove(&path);
                        self.shared.bump_generation();
                    }
                    Err(e) => {
                        log::debug!("Retrying removal of empty recording {}: {e}", path.display());
                        self.schedule_retry(&path);
                    }
                }
                return;
            }
            PlayerCheck::Corrupt => {
                log::warn!(
                    "Skipping corrupt recording {} so finalization of other recordings can continue",
                    path.display()
                );
                self.skipped.insert(path.clone());
                self.pending.remove(&path);
                return;
            }
            PlayerCheck::Busy => {
                self.schedule_retry(&path);
                return;
            }
        }

        // Dekker check: clear cancel_finalize only if neither sim_running, app_quit, nor any
        // queued Delete/ChangeRoot command is pending.
        self.shared.cancel_finalize.store(false, Ordering::SeqCst);
        if self.shared.sim_running.load(Ordering::SeqCst)
            || self.shared.app_quit.load(Ordering::SeqCst)
            || self.shared.pending_commands.load(Ordering::SeqCst) > 0
        {
            self.shared.cancel_finalize.store(true, Ordering::SeqCst);
            return;
        }

        // Step 3: optimize_with_progress with dedicated threads (never Rayon's global pool).
        let Some(path_str) = path.to_str() else {
            log::warn!("Skipping finalization for non-UTF-8 path: {}", path.display());
            self.pending.remove(&path);
            return;
        };
        let progress = Arc::new(Progress::new());
        let files_total = self.batch_done + self.pending.len();
        self.shared.set_finalization(Some(ActiveFinalization {
            current_file: path.clone(),
            files_done: self.batch_done,
            files_total,
            progress: progress.clone(),
        }));
        let settings = Settings {
            threads: self.finalize_threads,
            ..Settings::finished(Some(Spec::bono_split(0, -2)))
        };
        let opt_result = optimize_with_progress(
            path_str,
            &settings,
            &self.shared.cancel_finalize,
            Some(&progress),
        );
        self.shared.set_finalization(None);
        let outcome = match opt_result {
            Ok(outcome) => Some(outcome),
            Err(VfsError::Busy) => {
                log::debug!("Finalization busy for {}, retrying", path.display());
                self.schedule_retry(&path);
                return;
            }
            Err(VfsError::Sqlite(code))
                if matches!(
                    code & 0xff,
                    rusqlite::ffi::SQLITE_BUSY | rusqlite::ffi::SQLITE_LOCKED
                ) =>
            {
                log::debug!(
                    "Finalization busy for {} (code {code}), retrying",
                    path.display()
                );
                self.schedule_retry(&path);
                return;
            }
            Err(VfsError::Io(ref e)) if is_retryable_io(e) => {
                log::debug!("Finalization I/O busy for {}, retrying: {e}", path.display());
                self.schedule_retry(&path);
                return;
            }
            Err(VfsError::NotAContainer) => {
                log::debug!(
                    "{} is not a bono-vfs container; promoting as-is",
                    path.display()
                );
                None
            }
            Err(VfsError::Corrupt(ref msg)) => {
                log::warn!(
                    "Skipping corrupt container {} during finalization: {msg}",
                    path.display()
                );
                self.skipped.insert(path.clone());
                self.pending.remove(&path);
                return;
            }
            Err(VfsError::Sqlite(code))
                if code == rusqlite::ffi::SQLITE_IOERR_CORRUPTFS
                    || matches!(
                        code & 0xff,
                        rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB
                    ) =>
            {
                log::warn!(
                    "Skipping corrupt SQLite recording {} during finalization (code {code})",
                    path.display()
                );
                self.skipped.insert(path.clone());
                self.pending.remove(&path);
                return;
            }
            Err(e) => {
                log::warn!("Failed to optimize {}: {e}", path.display());
                self.schedule_retry(&path);
                return;
            }
        };

        if outcome.as_ref().is_some_and(|o| o.cancelled)
            || self.shared.cancel_finalize.load(Ordering::SeqCst)
        {
            log::debug!("Finalization paused cooperatively for {}", path.display());
            if let Some(e) = self.pending.get_mut(&path) {
                e.attempts = 0;
                e.next_try = Instant::now();
            }
            return;
        }

        // Step 4: atomic promotion `<name>.live.db` -> `<name>.db`.
        let Some(final_path) = finalized_path(&path) else {
            self.pending.remove(&path);
            return;
        };
        remove_sidecars(&path);
        match fs::rename(&path, &final_path) {
            Ok(()) => {
                remove_sidecars(&path);
                cleanup_stale_active_json(&path);
                if let Some(o) = outcome {
                    log::info!(
                        "Finalized recording {} ({} -> {} bytes, {} chunks)",
                        final_path.display(),
                        o.logical,
                        o.after,
                        o.chunks
                    );
                } else {
                    log::info!("Promoted recording {}", final_path.display());
                }
                self.pending.remove(&path);
                self.batch_done += 1;
                self.shared.bump_generation();
            }
            Err(e) => {
                log::debug!(
                    "Retrying rename of {} -> {}: {e}",
                    path.display(),
                    final_path.display()
                );
                self.schedule_retry(&path);
            }
        }
    }

    fn schedule_retry(&mut self, path: &Path) {
        let exhausted = self
            .pending
            .get(path)
            .is_some_and(|e| e.attempts >= MAX_RETRY_ATTEMPTS);
        if exhausted {
            log::warn!(
                "Deferring {} until next idle scan after {MAX_RETRY_ATTEMPTS} retries",
                path.display()
            );
            self.pending.remove(path);
            return;
        }
        if let Some(entry) = self.pending.get_mut(path) {
            let shift = entry.attempts.min(10);
            let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
            let delay = self
                .options
                .retry_initial
                .saturating_mul(factor)
                .min(self.options.retry_max);
            entry.attempts = entry.attempts.saturating_add(1);
            entry.next_try = Instant::now() + delay;
        }
    }

    /// Cheap non-CPU file maintenance while a simulator is running: deletes closed `.discard`
    /// recordings and orphaned `.discard` markers immediately.
    fn cleanup_while_running(&mut self) {
        self.shared
            .root_unavailable
            .store(!is_root_available(&self.root), Ordering::Release);
        for sim in SIM_FOLDERS {
            let sim_dir = self.root.join(sim);
            let Ok(entries) = fs::read_dir(&sim_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(stem) = name.strip_suffix(".discard") {
                    let target = sim_dir.join(stem);
                    if !target.exists() {
                        let _ = fs::remove_file(&path);
                    }
                    continue;
                }
                if !name.ends_with(LIVE_SUFFIX) {
                    continue;
                }
                if !self.is_closed_live_candidate(&path) {
                    continue;
                }
                let discard = discard_marker_path(&path);
                if discard.exists() && remove_recording_files(&path).is_ok() {
                    let _ = fs::remove_file(&discard);
                    cleanup_stale_active_json(&path);
                    self.pending.remove(&path);
                    self.shared.bump_generation();
                    log::info!(
                        "Deleted discarded recording while simulator running: {}",
                        path.display()
                    );
                }
            }
        }
    }

    fn is_closed_live_candidate(&self, path: &Path) -> bool {
        if self.live.as_ref().is_some_and(|l| l.path == path) || self.skipped.contains(path) {
            return false;
        }
        if file_active_owner(path) != ActiveOwner::None {
            return false;
        }
        let explicit = self.pending.get(path).is_some_and(|e| e.explicit);
        explicit || file_startup_grace_remaining(path, self.options.startup_grace).is_zero()
    }
}

fn log_live_outcome(path: &Path, last: Option<bono_vfs::Result<bono_vfs::optimize::Outcome>>) {
    match last {
        Some(Ok(o)) if o.coded > 0 => {
            log::debug!(
                "Live optimized {} ({} chunks coded, {} -> {} bytes)",
                path.display(),
                o.coded,
                o.before,
                o.after
            );
        }
        Some(Ok(_)) => {}
        Some(Err(e)) => {
            log::debug!("Live optimization pass for {} deferred: {e}", path.display());
        }
        None => {}
    }
}

fn is_live_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(LIVE_SUFFIX))
}

fn finalized_path(live_path: &Path) -> Option<PathBuf> {
    let name = live_path.file_name()?.to_str()?;
    let stem = name.strip_suffix(LIVE_SUFFIX)?;
    Some(live_path.with_file_name(format!("{stem}.db")))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveOwner {
    None,
    InProcess,
    External,
}

fn folder_has_external_live_active(sim_dir: &Path) -> bool {
    read_active(sim_dir)
        .is_some_and(|active| active.pid != std::process::id() && is_pid_alive(active.pid))
}

fn any_folder_has_live_active(root: &Path) -> bool {
    SIM_FOLDERS.iter().any(|sim| {
        let sim_dir = root.join(sim);
        read_active(&sim_dir).is_some_and(|a| is_pid_alive(a.pid))
    })
}

struct MovableGroup {
    sim: &'static str,
    files: Vec<PathBuf>,
    total_bytes: u64,
}

fn collect_movable_groups(root: &Path) -> io::Result<Vec<MovableGroup>> {
    // Verify the source root itself is readable so an unplugged drive never looks like an empty
    // move that silently flips the root pointer.
    let _ = fs::read_dir(root)?;
    let mut groups = Vec::new();
    for sim in SIM_FOLDERS {
        let sim_dir = root.join(sim);
        let entries = match fs::read_dir(&sim_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry_res in entries {
            let entry = entry_res?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !(name.ends_with(LIVE_SUFFIX) || name.ends_with(".db")) {
                continue;
            }
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let mut files = vec![path.clone()];
            let mut total_bytes = meta.len();
            for suffix in ["-wal", "-shm", "-bvlock", ".discard"] {
                let mut sidecar = path.as_os_str().to_owned();
                sidecar.push(suffix);
                let sidecar_path = PathBuf::from(sidecar);
                match fs::metadata(&sidecar_path) {
                    Ok(sm) if sm.is_file() => {
                        total_bytes = total_bytes.saturating_add(sm.len());
                        files.push(sidecar_path);
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            groups.push(MovableGroup {
                sim,
                files,
                total_bytes,
            });
        }
    }
    Ok(groups)
}

fn is_cross_device_error(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_SAME_DEVICE (17)
        err.raw_os_error() == Some(17)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn retry_io_if_sharing<T>(quit: &AtomicBool, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const MAX_ATTEMPTS: usize = 10;
    const RETRY_DELAY: Duration = Duration::from_millis(100);
    for attempt in 0..MAX_ATTEMPTS {
        match op() {
            Ok(v) => return Ok(v),
            Err(e)
                if is_retryable_io(&e)
                    && attempt + 1 < MAX_ATTEMPTS
                    && !quit.load(Ordering::SeqCst) =>
            {
                thread::sleep(RETRY_DELAY);
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn rollback_move(
    renamed_files: &[(PathBuf, PathBuf)],
    copied_files: &[(PathBuf, PathBuf)],
    quit: &AtomicBool,
) -> usize {
    let mut failed = 0usize;
    for (orig, moved) in renamed_files.iter().rev() {
        if let Err(e) = retry_io_if_sharing(quit, || fs::rename(moved, orig)) {
            failed += 1;
            log::warn!(
                "Could not restore moved recording {} -> {}: {e}",
                moved.display(),
                orig.display()
            );
        }
    }
    for (_, copied_dst) in copied_files.iter().rev() {
        if let Err(e) = retry_io_if_sharing(quit, || fs::remove_file(copied_dst))
            && e.kind() != ErrorKind::NotFound
        {
            log::warn!(
                "Could not remove rolled-back copy {}: {e}",
                copied_dst.display()
            );
        }
    }
    failed
}

fn move_recording_group(
    files: &[PathBuf],
    dst_dir: &Path,
    progress: &MoveProgress,
    cancelled: &impl Fn() -> bool,
    quit: &AtomicBool,
    renamed_files: &mut Vec<(PathBuf, PathBuf)>,
    copied_files: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let start_len = renamed_files.len();
    let mut total_bytes = 0u64;
    for src in files {
        if cancelled() {
            return Err(io::Error::new(ErrorKind::Interrupted, "move cancelled"));
        }
        let name = src
            .file_name()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "missing filename"))?;
        let dst = dst_dir.join(name);
        if dst.exists() {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("destination already exists: {}", dst.display()),
            ));
        }
        let len = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
        match retry_io_if_sharing(quit, || fs::rename(src, &dst)) {
            Ok(()) => {
                renamed_files.push((src.clone(), dst));
                total_bytes = total_bytes.saturating_add(len);
            }
            Err(e) if is_cross_device_error(&e) && renamed_files.len() == start_len => {
                let copied =
                    move_group_by_copy_cancellable(files, dst_dir, progress, cancelled, quit)?;
                copied_files.extend(copied);
                return Ok(());
            }
            Err(e) => {
                return Err(e);
            }
        }
    }
    progress
        .bytes_done
        .fetch_add(total_bytes, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
fn move_group_by_copy(
    files: &[PathBuf],
    dst_dir: &Path,
    progress: &MoveProgress,
) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let quit = AtomicBool::new(false);
    move_group_by_copy_cancellable(files, dst_dir, progress, || false, &quit)
}

/// Copies a recording group across devices via `.moving` staging files and atomically renames each
/// staged file into `dst_dir`. Source files are left intact and returned as `(src, dst)` pairs so
/// the caller can delete them only after every group and the pointer file have committed.
fn move_group_by_copy_cancellable(
    files: &[PathBuf],
    dst_dir: &Path,
    progress: &MoveProgress,
    cancelled: impl Fn() -> bool,
    quit: &AtomicBool,
) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(files.len());
    let mut buf = vec![0u8; MOVE_COPY_CHUNK_BYTES];

    // Copy every file in the group into `<dst>.moving` first.
    for src in files {
        if cancelled() {
            for (_, _, tmp) in &staged {
                let _ = fs::remove_file(tmp);
            }
            return Err(io::Error::new(ErrorKind::Interrupted, "move cancelled"));
        }
        let name = src
            .file_name()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "missing filename"))?;
        let dst = dst_dir.join(name);
        if dst.exists() {
            for (_, _, tmp) in &staged {
                let _ = fs::remove_file(tmp);
            }
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("destination already exists: {}", dst.display()),
            ));
        }
        let mut tmp_os = dst.as_os_str().to_owned();
        tmp_os.push(".moving");
        let tmp = PathBuf::from(tmp_os);
        let copy_res = (|| -> io::Result<()> {
            let mut reader = fs::File::open(src)?;
            let mut writer = fs::File::create(&tmp)?;
            loop {
                if cancelled() {
                    return Err(io::Error::new(ErrorKind::Interrupted, "move cancelled"));
                }
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
                progress.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
            }
            writer.sync_all()?;
            Ok(())
        })();
        if let Err(e) = copy_res {
            let _ = fs::remove_file(&tmp);
            for (_, _, prev_tmp) in &staged {
                let _ = fs::remove_file(prev_tmp);
            }
            return Err(e);
        }
        staged.push((src.clone(), dst, tmp));
    }

    // Rename all staged files into place; rollback on any rename error.
    let mut finalized: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(staged.len());
    for (idx, (src, dst, tmp)) in staged.iter().enumerate() {
        if let Err(e) = retry_io_if_sharing(quit, || fs::rename(tmp, dst)) {
            for (_, f) in &finalized {
                let _ = fs::remove_file(f);
            }
            for (_, _, rem_tmp) in &staged[idx..] {
                let _ = fs::remove_file(rem_tmp);
            }
            return Err(e);
        }
        finalized.push((src.clone(), dst.clone()));
    }

    Ok(finalized)
}

fn file_active_owner(path: &Path) -> ActiveOwner {
    let Some(dir) = path.parent() else {
        return ActiveOwner::None;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return ActiveOwner::None;
    };
    let Some(active) = read_active(dir) else {
        return ActiveOwner::None;
    };
    if active.file != name || !is_pid_alive(active.pid) {
        return ActiveOwner::None;
    }
    if active.pid == std::process::id() {
        ActiveOwner::InProcess
    } else {
        ActiveOwner::External
    }
}

fn cleanup_stale_active_json(recording_path: &Path) {
    let Some(dir) = recording_path.parent() else {
        return;
    };
    let Some(name) = recording_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if let Some(active) = read_active(dir)
        && active.file == name
        && !is_pid_alive(active.pid)
    {
        let _ = fs::remove_file(dir.join(bono_sim::recorder::ACTIVE_FILE));
    }
}

fn remove_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm", "-bvlock"] {
        let mut target = path.as_os_str().to_owned();
        target.push(suffix);
        let _ = fs::remove_file(Path::new(&target));
    }
}

fn file_startup_grace_remaining(path: &Path, grace: Duration) -> Duration {
    if grace.is_zero() {
        return Duration::ZERO;
    }
    let Ok(meta) = fs::metadata(path) else {
        return Duration::ZERO;
    };
    let Ok(modified) = meta.modified() else {
        return Duration::ZERO;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return Duration::ZERO;
    };
    grace.saturating_sub(age)
}

enum PlayerCheck {
    HasRows,
    Empty,
    Paused,
    Corrupt,
    Busy,
}

fn is_corrupt_sqlite_error(err: rusqlite::ffi::Error) -> bool {
    matches!(err.code, ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
        || err.extended_code == rusqlite::ffi::SQLITE_IOERR_CORRUPTFS
}

fn check_player_rows(path: &Path, shared: &Arc<Shared>) -> PlayerCheck {
    if shared.app_quit.load(Ordering::Acquire) || shared.sim_running.load(Ordering::Acquire) {
        return PlayerCheck::Paused;
    }
    let conn = match open_read_write(path) {
        Ok(c) => c,
        Err(rusqlite::Error::SqliteFailure(err, _)) if is_corrupt_sqlite_error(err) => {
            return PlayerCheck::Corrupt;
        }
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                ErrorCode::DatabaseBusy
                    | ErrorCode::DatabaseLocked
                    | ErrorCode::CannotOpen
                    | ErrorCode::SystemIoFailure
            ) =>
        {
            return PlayerCheck::Busy;
        }
        Err(e) => {
            log::debug!("Could not open {} for player check: {e}", path.display());
            return PlayerCheck::Busy;
        }
    };
    let _ = conn.busy_timeout(Duration::from_millis(500));
    let cancel = shared.clone();
    let _ = conn.progress_handler(
        1_000,
        Some(move || {
            cancel.app_quit.load(Ordering::Relaxed) || cancel.sim_running.load(Ordering::Relaxed)
        }),
    );
    let result = match conn.query_row("SELECT 1 FROM telemetry WHERE is_player = 1 LIMIT 1", [], |_| {
        Ok(())
    }) {
        Ok(()) => PlayerCheck::HasRows,
        Err(rusqlite::Error::QueryReturnedNoRows) => PlayerCheck::Empty,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.contains("no such table") =>
        {
            PlayerCheck::Empty
        }
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == ErrorCode::OperationInterrupted =>
        {
            PlayerCheck::Paused
        }
        Err(rusqlite::Error::SqliteFailure(err, _)) if is_corrupt_sqlite_error(err) => {
            PlayerCheck::Corrupt
        }
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(err.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) =>
        {
            PlayerCheck::Busy
        }
        Err(e) => {
            log::debug!("Player-row check error on {}: {e}", path.display());
            PlayerCheck::Busy
        }
    };
    let _ = conn.progress_handler(0, None::<fn() -> bool>);
    result
}

fn is_retryable_io(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::WouldBlock | ErrorKind::ResourceBusy
    ) || matches!(err.raw_os_error(), Some(32 | 33))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bono_sim::{
        recorder::{ACTIVE_FILE, ActiveRecording, Recorder, open_read_only},
        sql::{self, EpochReason},
        sys::{bono_session_info, bono_standing, bono_telemetry},
    };
    use std::sync::atomic::AtomicUsize;

    fn test_options() -> RecordingsOptions {
        RecordingsOptions {
            live_interval: Duration::from_millis(50),
            live_tail_chunks: 2,
            startup_grace: Duration::ZERO,
            retry_initial: Duration::from_millis(20),
            retry_max: Duration::from_secs(2),
            idle_scan_interval: Duration::from_millis(50),
            initial_delay: Duration::from_millis(50),
            cleanup_legacy_temp: false,
            persist_override: None,
        }
    }

    fn sample_standing(vehicle_id: i64, is_player: bool) -> bono_standing {
        let mut s = bono_standing::default();
        s.vehicle_id = Some(vehicle_id).into();
        s.is_player = Some(is_player).into();
        s.driver = Some("Driver".to_owned()).into();
        s
    }

    fn sample_telemetry(vehicle_id: i64, is_player: bool, t: f64) -> bono_telemetry {
        let mut tel = bono_telemetry::default();
        tel.vehicle_id = Some(vehicle_id).into();
        tel.is_player = Some(is_player).into();
        tel.session_time = Some(t).into();
        tel.time_since_last_update = Some(0.02).into();
        tel.lap = Some(1).into();
        tel.lap_distance = Some((t * 50.0) % 5000.0).into();
        tel.position_x = Some(t * 10.0).into();
        tel.position_y = Some(1.5).into();
        tel.position_z = Some(t * 2.0).into();
        tel.speed = Some(55.0 + t.sin() * 10.0).into();
        tel.velocity_longitudinal = Some(54.0).into();
        tel.velocity_lateral = Some(1.2).into();
        tel.velocity_vertical = Some(0.05).into();
        tel.acceleration_longitudinal = Some(0.5).into();
        tel.acceleration_lateral = Some(9.8).into();
        tel.acceleration_vertical = Some(-0.2).into();
        tel.heading = Some(0.45).into();
        tel.course = Some(0.44).into();
        tel.pitch = Some(0.01).into();
        tel.roll = Some(-0.02).into();
        tel.pitch_rate = Some(0.003).into();
        tel.yaw_rate = Some(0.15).into();
        tel.roll_rate = Some(-0.01).into();
        tel.pitch_acceleration = Some(0.02).into();
        tel.yaw_acceleration = Some(0.04).into();
        tel.roll_acceleration = Some(-0.03).into();
        tel.throttle = Some(0.85).into();
        tel.brake = Some(0.0).into();
        tel.steering = Some(0.12).into();
        tel.clutch = Some(0.0).into();
        tel.throttle_filtered = Some(0.85).into();
        tel.brake_filtered = Some(0.0).into();
        tel.steering_filtered = Some(0.12).into();
        tel.clutch_filtered = Some(0.0).into();
        tel.steering_shaft_torque = Some(6.5).into();
        tel.gear = Some(4).into();
        tel.engine_rpm = Some(6500.0 + t * 2.0).into();
        tel.engine_torque = Some(480.0).into();
        tel.clutch_rpm = Some(6500.0).into();
        tel.engine_water_temperature = Some(91.5).into();
        tel.engine_oil_temperature = Some(104.2).into();
        tel.fuel = Some(60.0 - t * 0.01).into();
        tel.virtual_energy = Some(0.82 - t * 0.0001).into();
        tel.front_ride_height = Some(0.058).into();
        tel.rear_ride_height = Some(0.072).into();
        tel.drag = Some(1850.0).into();
        tel.front_downforce = Some(2200.0).into();
        tel.rear_downforce = Some(3100.0).into();
        for (i, w) in tel.wheels.iter_mut().enumerate() {
            let offset = i as f64;
            w.suspension_deflection = Some(0.02 + offset * 0.001).into();
            w.suspension_force = Some(3500.0 + offset * 100.0).into();
            w.ride_height = Some(0.06).into();
            w.wheel_vertical_position = Some(-0.01 + offset * 0.001).into();
            w.camber = Some(-0.05).into();
            w.toe = Some(0.002).into();
            w.brake_temperature = Some(420.0 + offset * 5.0).into();
            w.brake_optimal_temperature = Some(550.0).into();
            w.brake_pressure = Some(0.0).into();
            w.rotation_speed = Some(120.0 + offset).into();
            w.lateral_patch_velocity = Some(0.4 + offset * 0.05).into();
            w.longitudinal_patch_velocity = Some(0.2 + offset * 0.02).into();
            w.lateral_ground_velocity = Some(1.1 + offset * 0.05).into();
            w.longitudinal_ground_velocity = Some(54.0 + offset * 0.1).into();
            w.lateral_force = Some(2100.0 + offset * 20.0).into();
            w.longitudinal_force = Some(1500.0 + offset * 15.0).into();
            w.tire_load = Some(4000.0 + offset * 50.0).into();
            w.sliding_fraction = Some(0.03).into();
            w.surface_type = Some(0).into();
            w.tire_pressure = Some(185.0 + offset).into();
            w.tire_surface_temperature_left = Some(82.0 + offset).into();
            w.tire_surface_temperature_center = Some(85.0 + offset).into();
            w.tire_surface_temperature_right = Some(83.0 + offset).into();
            w.tire_inner_temperature_left = Some(79.0 + offset).into();
            w.tire_inner_temperature_center = Some(81.0 + offset).into();
            w.tire_inner_temperature_right = Some(80.0 + offset).into();
            w.tire_carcass_temperature = Some(80.0 + offset).into();
            w.tire_optimal_temperature = Some(90.0).into();
            w.tire_wear = Some(0.95 - t * 0.0001).into();
            w.tire_vertical_deflection = Some(0.014).into();
        }
        tel
    }

    fn create_live_bvfs_db(path: &Path, player_rows: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let conn = open_read_write(path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        sql::create_tables(&tx).unwrap();
        sql::begin_epoch(&tx, 1, EpochReason::Start).unwrap();
        for i in 0..player_rows {
            let t = i as f64 * 0.02;
            tx.execute(
                "INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time, speed, throttle, brake, lap_distance, position_x, position_y, position_z) \
                 VALUES (1, 1, 1, ?1, ?2, 0.85, 0.0, ?3, ?4, 1.5, ?5)",
                rusqlite::params![t, 55.0 + t.sin() * 10.0, (t * 50.0) % 5000.0, t * 10.0, t * 2.0],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        pred()
    }

    fn container_stats(path: &Path) -> bono_vfs::container::Stats {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let st = bono_vfs::storage::FileStorage(file);
        let c = bono_vfs::container::Container::open(
            &st,
            Box::new(bono_vfs::oslock::OsLock::new(path)),
            bono_vfs::container::Options::default(),
        )
        .unwrap();
        c.stats(&st).unwrap()
    }

    #[test]
    fn live_background_optimizes_alongside_active_writer_and_reader() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        let recorder = Recorder::new(lmu_dir.clone()).unwrap();

        let mut session = bono_session_info::default();
        session.track = Some("Spa".to_owned()).into();
        session.session_time = Some(1.0).into();
        recorder.push_scoring(session, vec![sample_standing(1, true)]);
        recorder.flush();
        let active_path = recorder.active_path().unwrap();

        let mut mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());
        mgr.sync(true, Some(&active_path));

        let stop_reader = Arc::new(AtomicBool::new(false));
        let reader_errors = Arc::new(AtomicUsize::new(0));
        let reader_reads = Arc::new(AtomicUsize::new(0));
        let reader_path = active_path.clone();
        let stop_clone = stop_reader.clone();
        let err_clone = reader_errors.clone();
        let reads_clone = reader_reads.clone();
        let reader_handle = thread::spawn(move || {
            let conn = open_read_only(&reader_path).unwrap();
            conn.busy_timeout(Duration::from_secs(1)).unwrap();
            while !stop_clone.load(Ordering::Relaxed) {
                match conn.query_row("SELECT COUNT(*) FROM telemetry", [], |r| r.get::<_, i64>(0))
                {
                    Ok(_) => {
                        reads_clone.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        err_clone.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(33));
            }
        });

        // Seed just past 2 * 8 MiB logical (> 16 MiB => >= 3 logical chunks) so
        // Settings::recording (tail_chunks: 2) has chunk 0 eligible to STRUCT-encode.
        let min_logical = 2 * 8 * 1024 * 1024 + 4096;
        let mut t = 1.0;
        for _ in 0..50 {
            for _ in 0..1_000 {
                if recorder.wants_telemetry(1, t, 55.0) {
                    recorder.push_telemetry(&sample_telemetry(1, true, t));
                }
                t += 0.02;
            }
            recorder.flush();
            let stats = container_stats(&active_path);
            if stats.logical_size >= min_logical || stats.struct_chunks > 0 {
                break;
            }
        }
        assert!(
            {
                let stats = container_stats(&active_path);
                stats.logical_size >= min_logical || stats.struct_chunks > 0
            },
            "expected logical_size >= {min_logical} before waiting for live Background (stats: {:?})",
            container_stats(&active_path)
        );

        // Keep writing live telemetry at steady cadence while Background optimizes chunk 0 and the
        // 30 Hz reader queries concurrently.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut optimized = false;
        while Instant::now() < deadline {
            for _ in 0..5 {
                if recorder.wants_telemetry(1, t, 55.0) {
                    recorder.push_telemetry(&sample_telemetry(1, true, t));
                }
                t += 0.02;
            }
            if container_stats(&active_path).struct_chunks > 0 {
                optimized = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        stop_reader.store(true, Ordering::Relaxed);
        reader_handle.join().unwrap();

        assert!(
            optimized,
            "live Background never struct-encoded earlier chunks (stats: {:?})",
            container_stats(&active_path)
        );
        assert_eq!(reader_errors.load(Ordering::Relaxed), 0);
        assert!(reader_reads.load(Ordering::Relaxed) > 0);
        assert!(active_path.exists());

        drop(recorder);
        drop(mgr);
    }

    #[test]
    fn finalization_defers_while_sim_running_and_resumes_on_exit() {
        let root = tempfile::tempdir().unwrap();
        let live_path = root
            .path()
            .join("lmu")
            .join("20261217-100000Z-11112222.live.db");
        let final_path = root
            .path()
            .join("lmu")
            .join("20261217-100000Z-11112222.db");
        create_live_bvfs_db(&live_path, 50);

        let mut mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());
        mgr.sync(true, None);

        thread::sleep(Duration::from_millis(300));
        assert!(live_path.exists(), "should defer while sim_running is true");
        assert!(!final_path.exists());

        mgr.sync(false, None);
        assert!(
            wait_until(Duration::from_secs(10), || {
                final_path.exists() && !live_path.exists()
            }),
            "should promote .live.db -> .db once sim stops"
        );

        let conn = open_read_only(&final_path).unwrap();
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM telemetry WHERE is_player = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 50);
    }

    #[test]
    fn finalizes_crash_left_wal_without_shm_and_promotes_live_db_to_db() {
        let src_dir = tempfile::tempdir().unwrap();
        let src_db = src_dir.path().join("crash.live.db");
        let conn = open_read_write(&src_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA wal_autocheckpoint = 0;",
        )
        .unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            sql::create_tables(&tx).unwrap();
            sql::begin_epoch(&tx, 1, EpochReason::Start).unwrap();
            for i in 0..25 {
                let t = i as f64 * 0.02;
                tx.execute(
                    "INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time, speed) \
                     VALUES (1, 1, 1, ?1, 55.0)",
                    rusqlite::params![t],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let mut src_wal = src_db.as_os_str().to_owned();
        src_wal.push("-wal");
        let src_wal = PathBuf::from(src_wal);
        assert!(
            fs::metadata(&src_wal).unwrap().len() > 0,
            "WAL should hold uncheckpointed frames"
        );

        // Copy .live.db and .live.db-wal WITHOUT -shm while writer is still open (simulates crash).
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();
        let live_path = lmu_dir.join("20261217-100100Z-33334444.live.db");
        let mut live_wal = live_path.as_os_str().to_owned();
        live_wal.push("-wal");
        let live_wal = PathBuf::from(live_wal);
        let mut live_shm = live_path.as_os_str().to_owned();
        live_shm.push("-shm");
        let live_shm = PathBuf::from(live_shm);
        fs::copy(&src_db, &live_path).unwrap();
        fs::copy(&src_wal, &live_wal).unwrap();
        drop(conn);

        // Also place a stale active.json pointing at a dead PID to verify dead PID is recovered.
        let stale = ActiveRecording {
            file: "20261217-100100Z-33334444.live.db".into(),
            pid: 0,
            started_at_unix: 1,
        };
        fs::write(
            lmu_dir.join(ACTIVE_FILE),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();

        let final_path = lmu_dir.join("20261217-100100Z-33334444.db");
        let _mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        assert!(
            wait_until(Duration::from_secs(10), || {
                final_path.exists() && !live_path.exists()
            }),
            "crash-left WAL recording should finalize and promote"
        );
        assert!(!live_wal.exists(), "leftover -wal should be cleaned");
        assert!(!live_shm.exists(), "leftover -shm should be cleaned");

        let ro = open_read_only(&final_path).unwrap();
        let count: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM telemetry WHERE is_player = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 25);
    }

    #[test]
    fn short_session_with_no_gain_chunks_promotes_once_and_never_reoptimizes() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let live_path = lmu_dir.join("20261217-100200Z-55556666.live.db");
        let final_path = lmu_dir.join("20261217-100200Z-55556666.db");
        create_live_bvfs_db(&live_path, 1);

        let _mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        assert!(
            wait_until(Duration::from_secs(10), || {
                final_path.exists() && !live_path.exists()
            }),
            "tiny session should still promote to .db once"
        );
        let mtime_first = fs::metadata(&final_path).unwrap().modified().unwrap();
        thread::sleep(Duration::from_millis(250));
        let mtime_after = fs::metadata(&final_path).unwrap().modified().unwrap();
        assert_eq!(
            mtime_first, mtime_after,
            "promoted .db must never be re-optimized"
        );
    }

    #[test]
    fn prunes_empty_and_discard_sessions_without_retaining() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let empty_live = lmu_dir.join("20261217-100300Z-aaaa0001.live.db");
        let discard_live = lmu_dir.join("20261217-100400Z-aaaa0002.live.db");
        let discard_marker = discard_marker_path(&discard_live);

        create_live_bvfs_db(&empty_live, 0);
        create_live_bvfs_db(&discard_live, 20);
        fs::write(&discard_marker, b"").unwrap();

        let _mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        assert!(
            wait_until(Duration::from_secs(10), || {
                !empty_live.exists() && !discard_live.exists() && !discard_marker.exists()
            }),
            "empty and discarded recordings should be deleted"
        );
        assert!(!lmu_dir.join("20261217-100300Z-aaaa0001.db").exists());
        assert!(!lmu_dir.join("20261217-100400Z-aaaa0002.db").exists());
    }

    #[test]
    fn discard_retries_after_reader_releases_handle() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let discard_live = lmu_dir.join("20261217-100500Z-bbbb0001.live.db");
        let discard_marker = discard_marker_path(&discard_live);

        create_live_bvfs_db(&discard_live, 10);
        fs::write(&discard_marker, b"").unwrap();

        let reader = open_read_only(&discard_live).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM telemetry", [], |r| r.get(0))
            .unwrap();

        let _mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        thread::sleep(Duration::from_millis(120));
        // While reader holds open handle, .discard must remain intact so retry still discards.
        assert!(discard_marker.exists() || !discard_live.exists());
        drop(reader);

        assert!(
            wait_until(Duration::from_secs(10), || {
                !discard_live.exists() && !discard_marker.exists()
            }),
            "discard should retry and delete once reader releases handle"
        );
        assert!(!lmu_dir.join("20261217-100500Z-bbbb0001.db").exists());
    }

    #[test]
    fn start_if_live_returns_none_in_replay_mode() {
        let root = tempfile::tempdir().unwrap();
        let live_path = root
            .path()
            .join("lmu")
            .join("20261217-120000Z-cccc0001.live.db");
        create_live_bvfs_db(&live_path, 5);

        let mgr = RecordingsManager::start_if_live(true, root.path().to_path_buf());
        assert!(mgr.is_none());
        thread::sleep(Duration::from_millis(100));
        assert!(
            live_path.exists(),
            "replay mode must not touch .live.db files"
        );
    }

    #[test]
    fn empty_recording_retries_after_reader_releases_handle_without_promoting() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let empty_live = lmu_dir.join("20261217-120100Z-dddd0001.live.db");
        let promoted = lmu_dir.join("20261217-120100Z-dddd0001.db");
        create_live_bvfs_db(&empty_live, 0);

        let reader = open_read_only(&empty_live).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM telemetry", [], |r| r.get(0))
            .unwrap();

        let _mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        thread::sleep(Duration::from_millis(120));
        drop(reader);

        assert!(
            wait_until(Duration::from_secs(10), || !empty_live.exists()),
            "empty recording should be deleted once reader releases handle"
        );
        assert!(
            !promoted.exists(),
            "empty recording must never fall through and promote to .db"
        );
    }

    #[test]
    fn in_process_active_json_retries_until_removed_without_60s_stall() {
        let root = tempfile::tempdir().unwrap();
        let iracing_dir = root.path().join("iracing");
        let live_path = iracing_dir.join("20261217-120200Z-eeee0001.live.db");
        let final_path = iracing_dir.join("20261217-120200Z-eeee0001.db");
        create_live_bvfs_db(&live_path, 15);

        let active_path = iracing_dir.join(ACTIVE_FILE);
        let active = ActiveRecording {
            file: "20261217-120200Z-eeee0001.live.db".into(),
            pid: std::process::id(),
            started_at_unix: 1,
        };
        fs::write(&active_path, serde_json::to_vec(&active).unwrap()).unwrap();

        // Use a long idle_scan_interval (60 s) so passing proves pending retried rather than
        // dropping the entry and waiting for the next idle scan.
        let mut opts = test_options();
        opts.idle_scan_interval = Duration::from_secs(60);
        let _mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), opts);

        thread::sleep(Duration::from_millis(150));
        assert!(
            live_path.exists() && !final_path.exists(),
            "must not finalize while in-process active.json is still present"
        );

        // Simulate stopping iRacing/RaceRoom Reader removing active.json.
        fs::remove_file(&active_path).unwrap();

        assert!(
            wait_until(Duration::from_secs(5), || {
                final_path.exists() && !live_path.exists()
            }),
            "should finalize promptly via pending retry without waiting 60 s"
        );
    }

    #[test]
    fn corrupt_live_db_is_skipped_without_blocking_later_finalization() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        // Corrupt bytes pretending to be an earlier .live.db container.
        let corrupt = lmu_dir.join("20261217-080000Z-ffff0001.live.db");
        fs::write(&corrupt, b"NOT_A_VALID_SQLITE_OR_BVFS_FILE_AT_ALL").unwrap();

        let healthy_live = lmu_dir.join("20261217-090000Z-ffff0002.live.db");
        let healthy_final = lmu_dir.join("20261217-090000Z-ffff0002.db");
        create_live_bvfs_db(&healthy_live, 15);

        let _mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        assert!(
            wait_until(Duration::from_secs(5), || {
                healthy_final.exists() && !healthy_live.exists()
            }),
            "corrupt .live.db must be skipped so later healthy recordings finalize"
        );
        assert!(corrupt.exists(), "corrupt .live.db is skipped without data loss");
    }

    #[test]
    fn corrupt_bvfs_container_is_skipped_immediately_without_blocking_later_finalization() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let corrupt = lmu_dir.join("20261217-080000Z-ffff0011.live.db");
        create_live_bvfs_db(&corrupt, 20);
        // Seal chunks and table blocks into the superblock first so payload corruption hits a
        // committed extent/table block (returning SQLITE_IOERR_CORRUPTFS) rather than an
        // uncommitted log tail that bvfs crash recovery truncates back to an empty DB.
        let sealed = bono_vfs::optimize::optimize(
            corrupt.to_str().unwrap(),
            &Settings::finished(None),
        )
        .unwrap();
        assert!(sealed.chunks > 0);

        // Preserve the BONOVFS1 superblock header so bvfs opens it, then corrupt container payload
        // bytes so bvfs returns SQLITE_IOERR_CORRUPTFS rather than plain SQLITE_NOTADB.
        let mut bytes = fs::read(&corrupt).unwrap();
        assert!(bytes.starts_with(b"BONOVFS1"));
        assert!(bytes.len() > 16_384);
        for b in &mut bytes[16_384..] {
            *b ^= 0xFF;
        }
        fs::write(&corrupt, &bytes).unwrap();

        let healthy_live = lmu_dir.join("20261217-090000Z-ffff0012.live.db");
        let healthy_final = lmu_dir.join("20261217-090000Z-ffff0012.db");
        create_live_bvfs_db(&healthy_live, 15);

        // Long retry interval ensures passing proves immediate Corrupt classification rather than
        // waiting out 12 retries.
        let mut opts = test_options();
        opts.retry_initial = Duration::from_secs(30);
        let _mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), opts);

        assert!(
            wait_until(Duration::from_secs(5), || {
                healthy_final.exists() && !healthy_live.exists()
            }),
            "corrupt bvfs container (SQLITE_IOERR_CORRUPTFS) must be skipped immediately"
        );
        assert!(corrupt.exists());
    }

    #[test]
    fn running_sim_deletes_closed_discard_and_preserves_all_real_recordings() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        let finalized = lmu_dir.join("20261217-070000Z-cccc0001.db");
        create_live_bvfs_db(&finalized, 10);

        let recorder = Recorder::new(lmu_dir.clone()).unwrap();
        let mut mgr =
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());

        // Weekend A: pilot drives (real player telemetry).
        let mut s1 = bono_session_info::default();
        s1.track = Some("Spa".to_owned()).into();
        s1.session_time = Some(10.0).into();
        recorder.push_scoring(s1, vec![sample_standing(1, true)]);
        assert!(recorder.wants_telemetry(1, 10.0, 55.0));
        recorder.push_telemetry(&sample_telemetry(1, true, 10.0));
        recorder.flush();
        let race_a = recorder.active_path().expect("race A");
        mgr.sync(true, Some(&race_a));

        // Weekend B: pilot loads a track without leaving the garage (0 player telemetry).
        recorder.clear();
        let mut s2 = bono_session_info::default();
        s2.track = Some("Monza".to_owned()).into();
        s2.session_time = Some(5.0).into();
        recorder.push_scoring(s2, vec![sample_standing(1, true)]);
        recorder.flush();
        let empty_b = recorder.active_path().expect("empty B");
        mgr.sync(true, Some(&empty_b));

        // Weekend C: rotating away from empty B marks B `.discard` so RecordingsManager deletes B
        // while keeping every real recording untouched.
        recorder.clear();
        recorder.flush();
        let active_c = recorder.active_path().expect("active C");
        mgr.sync(true, Some(&active_c));

        assert!(
            wait_until(Duration::from_secs(5), || {
                !empty_b.exists() && !discard_marker_path(&empty_b).exists()
            }),
            "empty B marked discard on rotate should be deleted while sim runs"
        );
        thread::sleep(Duration::from_millis(150));
        assert!(race_a.exists(), "real race A must be preserved");
        assert!(finalized.exists(), "existing finalized .db must be preserved");
        assert!(active_c.exists(), "active recording C must survive");

        drop(recorder);
        drop(mgr);
    }

    #[test]
    fn finalization_reports_chunk_progress_and_clears_on_completion() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let live1 = lmu_dir.join("20261218-100000Z-11110001.live.db");
        let live2 = lmu_dir.join("20261218-110000Z-11110002.live.db");
        let final1 = lmu_dir.join("20261218-100000Z-11110001.db");
        let final2 = lmu_dir.join("20261218-110000Z-11110002.db");
        create_live_bvfs_db(&live1, 400);
        create_live_bvfs_db(&live2, 400);

        let mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());
        let gen_before = mgr.generation();
        let mut saw_progress = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(snap) = mgr.finalization_progress() {
                assert!(snap.files_total >= 1);
                assert!(snap.overall_fraction() >= 0.0 && snap.overall_fraction() <= 1.0);
                saw_progress = true;
            }
            if final1.exists() && final2.exists() && mgr.finalization_progress().is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(final1.exists() && final2.exists(), "both recordings must finalize");
        assert!(!mgr.is_finalizing());
        assert!(mgr.finalization_progress().is_none());
        assert!(
            mgr.generation() > gen_before,
            "generation must bump after finalization"
        );
        // Even on very fast SSDs, verify snapshot fraction math directly too.
        let sample = FinalizationSnapshot {
            current_file: live1,
            files_done: 1,
            files_total: 2,
            chunks_done: 3,
            chunks_total: 6,
        };
        assert!((sample.file_fraction() - 0.5).abs() < 1e-6);
        assert!((sample.overall_fraction() - 0.75).abs() < 1e-6);
        let _ = saw_progress;
    }

    #[test]
    fn delete_removes_files_cancels_active_finalization_and_refuses_live() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let iracing_dir = root.path().join("iracing");
        fs::create_dir_all(&lmu_dir).unwrap();
        fs::create_dir_all(&iracing_dir).unwrap();

        let finalized = lmu_dir.join("20261218-090000Z-22220001.db");
        create_live_bvfs_db(&finalized, 10);
        let wal = PathBuf::from(format!("{}-wal", finalized.display()));
        fs::write(&wal, b"sidecar").unwrap();

        // Active live recording (live active.json pointing to current pid).
        let active = iracing_dir.join("20261218-100000Z-22220002.live.db");
        create_live_bvfs_db(&active, 10);
        fs::write(
            iracing_dir.join(ACTIVE_FILE),
            serde_json::to_vec(&ActiveRecording {
                file: "20261218-100000Z-22220002.live.db".into(),
                pid: std::process::id(),
                started_at_unix: 1,
            })
            .unwrap(),
        )
        .unwrap();

        // Pending/finalizing recording to delete cooperatively.
        let finalizing = lmu_dir.join("20261218-110000Z-22220003.live.db");
        create_live_bvfs_db(&finalizing, 200);

        let mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());
        let gen0 = mgr.generation();

        // 1. Delete finalized .db + sidecar.
        mgr.delete(finalized.clone()).recv().unwrap().unwrap();
        assert!(!finalized.exists());
        assert!(!wal.exists());
        assert!(mgr.generation() > gen0);

        // 2. Delete finalizing/pending .live.db (cooperatively cancels if currently optimizing).
        let del_fin = mgr.delete(finalizing.clone()).recv().unwrap();
        // Either deleted while .live.db or already promoted right before delete ran:
        if del_fin.is_ok() {
            assert!(!finalizing.exists());
        } else {
            let promoted = lmu_dir.join("20261218-110000Z-22220003.db");
            assert!(promoted.exists());
            mgr.delete(promoted.clone()).recv().unwrap().unwrap();
            assert!(!promoted.exists());
        }

        // 3. Refuse deleting active live recording.
        assert!(mgr.delete(active.clone()).recv().unwrap().is_err());
        assert!(active.exists());

        // 4. Refuse path outside <root>/<sim>.
        let outside = root.path().join("outside.db");
        fs::write(&outside, b"outside").unwrap();
        assert!(mgr.delete(outside.clone()).recv().unwrap().is_err());
        assert!(outside.exists());
    }

    #[test]
    fn change_root_keep_and_move_and_error_guards() {
        let base = tempfile::tempdir().unwrap();
        let old_root = base.path().join("old");
        let keep_root = base.path().join("keep_dest");
        let move_root = base.path().join("move_dest");
        let collide_root = base.path().join("collide_dest");
        fs::create_dir_all(old_root.join("lmu")).unwrap();
        fs::create_dir_all(old_root.join("iracing")).unwrap();
        fs::create_dir_all(keep_root.join("lmu")).unwrap();

        let rec_lmu = old_root.join("lmu").join("20261218-080000Z-33330001.db");
        let rec_ir = old_root.join("iracing").join("20261218-090000Z-33330002.db");
        create_live_bvfs_db(&rec_lmu, 10);
        create_live_bvfs_db(&rec_ir, 10);
        fs::write(old_root.join("lmu").join("settings.json"), b"{}").unwrap();
        fs::write(old_root.join("lmu").join("track.json"), b"{}").unwrap();

        // Validation guards: equal and nested paths rejected.
        assert!(validate_root_change(&old_root, &old_root, false).is_err());
        assert!(validate_root_change(&old_root, &old_root.join("lmu").join("sub"), true).is_err());
        assert!(validate_root_change(&old_root, base.path(), true).is_err());

        let mut opts = test_options();
        opts.persist_override = Some(Arc::new(|_| Ok(())));
        let mut mgr = RecordingsManager::start_with_options(old_root.clone(), opts);
        assert_eq!(mgr.root(), old_root);

        // TOCTOU guard: refuse while sim_running is true.
        mgr.sync(true, None);
        let progress = Arc::new(MoveProgress::default());
        assert!(
            mgr.change_root(keep_root.clone(), false, false, progress.clone())
                .recv()
                .unwrap()
                .is_err()
        );
        assert_eq!(mgr.root(), old_root);
        mgr.sync(false, None);

        // Collision guard: destination already has same filename -> fails without overwriting or
        // flipping root, leaves source intact, and cleans .moving temp files.
        fs::create_dir_all(collide_root.join("lmu")).unwrap();
        let existing_dst = collide_root.join("lmu").join("20261218-080000Z-33330001.db");
        fs::write(&existing_dst, b"precious_existing").unwrap();
        let move_err = mgr
            .change_root(collide_root.clone(), false, true, Arc::new(MoveProgress::default()))
            .recv()
            .unwrap()
            .unwrap_err();
        assert!(matches!(move_err.kind, MoveErrorKind::Collision(_)));
        assert_eq!(fs::read(&existing_dst).unwrap(), b"precious_existing");
        assert!(rec_lmu.exists(), "source must stay intact on collision");
        assert_eq!(mgr.root(), old_root, "root must not flip on failed move");

        // Move existing recordings into move_root (moves .db files, skips settings.json/track.json).
        let move_progress = Arc::new(MoveProgress::default());
        let outcome = mgr
            .change_root(move_root.clone(), false, true, move_progress.clone())
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(outcome.new_root, move_root);
        assert_eq!(outcome.leftover_sources, 0);
        assert_eq!(mgr.root(), move_root);
        assert!(!rec_lmu.exists());
        assert!(!rec_ir.exists());
        assert!(move_root.join("lmu").join("20261218-080000Z-33330001.db").exists());
        assert!(move_root.join("iracing").join("20261218-090000Z-33330002.db").exists());
        assert!(old_root.join("lmu").join("settings.json").exists());
        assert!(!move_root.join("lmu").join("settings.json").exists());
        assert_eq!(move_progress.files_done.load(Ordering::Relaxed), 2);
        assert_eq!(move_progress.files_total.load(Ordering::Relaxed), 2);

        // Switch without moving (keep_existing): old files stay in move_root.
        let switched = mgr
            .change_root(keep_root.clone(), false, false, Arc::new(MoveProgress::default()))
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(switched.new_root, keep_root);
        assert_eq!(mgr.root(), keep_root);
        assert!(move_root.join("lmu").join("20261218-080000Z-33330001.db").exists());

        // Direct test of cross-device copy helper (`move_group_by_copy`): stages, renames, and
        // preserves sources until the caller commits and removes them.
        let src_dir = base.path().join("xdev_src");
        let dst_dir = base.path().join("xdev_dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let src_main = src_dir.join("20261218-120000Z-44440001.db");
        let src_wal = PathBuf::from(format!("{}-wal", src_main.display()));
        fs::write(&src_main, vec![7u8; 4096]).unwrap();
        fs::write(&src_wal, vec![9u8; 1024]).unwrap();
        let xdev_progress = Arc::new(MoveProgress::default());
        let copied =
            move_group_by_copy(&[src_main.clone(), src_wal.clone()], &dst_dir, &xdev_progress)
                .unwrap();
        assert_eq!(copied.len(), 2);
        assert!(
            src_main.exists() && src_wal.exists(),
            "cross-device helper must keep sources intact until pointer commits"
        );
        assert_eq!(
            fs::read(dst_dir.join("20261218-120000Z-44440001.db")).unwrap(),
            vec![7u8; 4096]
        );
        assert_eq!(
            fs::read(dst_dir.join("20261218-120000Z-44440001.db-wal")).unwrap(),
            vec![9u8; 1024]
        );
        assert_eq!(xdev_progress.bytes_done.load(Ordering::Relaxed), 5120);
    }

    #[test]
    fn change_root_rolls_back_all_moved_files_when_persist_fails() {
        let base = tempfile::tempdir().unwrap();
        let old_root = base.path().join("old");
        let new_root = base.path().join("new");
        fs::create_dir_all(old_root.join("lmu")).unwrap();
        fs::create_dir_all(old_root.join("iracing")).unwrap();
        let r1 = old_root.join("lmu").join("20261218-122000Z-77770001.db");
        let r2 = old_root.join("iracing").join("20261218-122100Z-77770002.db");
        create_live_bvfs_db(&r1, 5);
        create_live_bvfs_db(&r2, 5);

        let mut opts = test_options();
        opts.persist_override = Some(Arc::new(|_| {
            Err(io::Error::new(ErrorKind::PermissionDenied, "simulated persist failure"))
        }));
        let mgr = RecordingsManager::start_with_options(old_root.clone(), opts);
        let err = mgr
            .change_root(new_root.clone(), false, true, Arc::new(MoveProgress::default()))
            .recv()
            .unwrap()
            .unwrap_err();
        assert!(matches!(err.kind, MoveErrorKind::PersistFailed(_)));
        assert_eq!(err.rollback_failed, 0);
        assert_eq!(mgr.root(), old_root);
        assert!(r1.exists() && r2.exists(), "rollback must restore every recording to old_root");
        assert!(
            !new_root.join("lmu").join("20261218-122000Z-77770001.db").exists()
                && !new_root.join("iracing").join("20261218-122100Z-77770002.db").exists(),
            "new_root must not retain rolled-back recordings"
        );
    }

    #[test]
    fn change_root_rejects_unwritable_destination_and_network_paths() {
        let base = tempfile::tempdir().unwrap();
        let old_root = base.path().join("old");
        fs::create_dir_all(&old_root).unwrap();

        // Destination where `lmu` is a regular file blocks `probe_root_writable` even when
        // `move_existing == false`.
        let unwritable = base.path().join("unwritable");
        fs::create_dir_all(&unwritable).unwrap();
        fs::write(unwritable.join("lmu"), b"blocking file").unwrap();

        let mut opts = test_options();
        opts.persist_override = Some(Arc::new(|_| Ok(())));
        let mgr = RecordingsManager::start_with_options(old_root.clone(), opts);
        let err = mgr
            .change_root(unwritable.clone(), false, false, Arc::new(MoveProgress::default()))
            .recv()
            .unwrap()
            .unwrap_err();
        assert!(matches!(err.kind, MoveErrorKind::DestinationUnwritable(_)));
        assert_eq!(mgr.root(), old_root);

        #[cfg(windows)]
        {
            assert_eq!(
                validate_root_change(&old_root, Path::new(r"\\server\share\recordings"), false),
                Err(RootChangeInvalid::NetworkPath)
            );
        }
    }

    #[test]
    fn root_unavailable_detects_missing_parent_or_file_root() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("ok");
        assert!(is_root_available(&dir), "creatable child under existing dir is available");
        let file_root = base.path().join("is_a_file");
        fs::write(&file_root, b"x").unwrap();
        assert!(!is_root_available(&file_root));

        let mgr = RecordingsManager::start_with_options(file_root, test_options());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !mgr.is_root_unavailable() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(mgr.is_root_unavailable());
    }

    #[cfg(windows)]
    #[test]
    fn delete_retries_transient_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();
        let rec = lmu_dir.join("20261218-123000Z-88880001.db");
        create_live_bvfs_db(&rec, 5);

        // Hold the file open without FILE_SHARE_DELETE (matching SQLite on Windows) and release it
        // after 150 ms so `handle_delete` must retry past ERROR_SHARING_VIOLATION.
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&rec)
            .unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            drop(holder);
        });

        let mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());
        mgr.delete(rec.clone()).recv().unwrap().unwrap();
        release.join().unwrap();
        assert!(!rec.exists());
    }

    #[test]
    fn change_root_move_fails_instead_of_flipping_when_old_root_vanishes() {
        let base = tempfile::tempdir().unwrap();
        let old_root = base.path().join("vanished_old");
        let new_root = base.path().join("dest");

        let mut opts = test_options();
        opts.persist_override = Some(Arc::new(|_| Ok(())));
        let mgr = RecordingsManager::start_with_options(old_root.clone(), opts);
        let err = mgr
            .change_root(new_root, false, true, Arc::new(MoveProgress::default()))
            .recv()
            .unwrap()
            .unwrap_err();
        assert!(matches!(err.kind, MoveErrorKind::Io(_)));
        assert_eq!(mgr.root(), old_root, "missing source root must abort a move");
    }

    #[test]
    fn move_group_by_copy_cancels_cleanly_on_interrupt_without_temp_files() {
        let base = tempfile::tempdir().unwrap();
        let src_dir = base.path().join("cancel_src");
        let dst_dir = base.path().join("cancel_dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let src_main = src_dir.join("20261218-120500Z-55550001.db");
        fs::write(&src_main, vec![5u8; 2 * 1024 * 1024]).unwrap();
        let progress = Arc::new(MoveProgress::default());
        let cancel = AtomicBool::new(true);
        let quit = AtomicBool::new(false);

        let err = move_group_by_copy_cancellable(
            &[src_main.clone()],
            &dst_dir,
            &progress,
            || cancel.load(Ordering::Relaxed),
            &quit,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(src_main.exists(), "source must stay intact on cancellation");
        assert!(
            fs::read_dir(&dst_dir).unwrap().next().is_none(),
            "destination must not retain partial or .moving files after cancel"
        );
    }

    #[test]
    fn delete_live_path_deletes_promoted_db_when_finalized_meanwhile() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        // Simulate a recording whose `.live.db` finished promoting to `.db` while the delete
        // confirmation popup was open.
        let stale_live_path = lmu_dir.join("20261218-121000Z-66660001.live.db");
        let promoted_path = lmu_dir.join("20261218-121000Z-66660001.db");
        create_live_bvfs_db(&promoted_path, 10);

        let mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), test_options());
        mgr.delete(stale_live_path).recv().unwrap().unwrap();
        assert!(
            !promoted_path.exists(),
            "deleting a .live.db path that just promoted to .db must remove the promoted .db"
        );
    }
}
