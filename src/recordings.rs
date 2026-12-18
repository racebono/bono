//! Live optimization, post-close finalization, and local retention of telemetry recordings.

use bono_sim::recorder::{
    LIVE_SUFFIX, discard_marker_path, ensure_vfs, is_pid_alive, open_read_write, read_active,
    recording_timestamp_unix, remove_database, remove_recording_files,
};
use bono_vfs::{
    Error as VfsError,
    optimize::{Background, Settings, optimize_cancellable},
    precision::Spec,
};
use rusqlite::ErrorCode;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::ErrorKind,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Simulator subdirectories managed under the recordings root.
const SIM_FOLDERS: [&str; 3] = ["lmu", "iracing", "raceroom"];

/// Maximum consecutive retry attempts for a single `.live.db` before deferring until the next idle
/// scan, preventing a permanently locked external file from starving retention pruning.
const MAX_RETRY_ATTEMPTS: u32 = 12;

/// Background manager for live `bono-vfs` optimization, idle finalization (`.live.db` -> `.db`),
/// discard/empty cleanup, and local disk retention across all real simulators.
pub struct RecordingsManager {
    tx: Option<Sender<Command>>,
    shared: Arc<Shared>,
    last_sim_running: Option<bool>,
    last_active: Option<PathBuf>,
    last_max_mib: Option<u64>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    sim_running: AtomicBool,
    app_quit: AtomicBool,
    cancel_finalize: AtomicBool,
}

enum Command {
    Sync {
        sim_running: bool,
        active_db: Option<PathBuf>,
        max_bytes: u64,
    },
    Shutdown,
}

#[derive(Clone, Debug)]
struct RecordingsOptions {
    max_bytes: u64,
    /// Optional exact byte cap used by unit tests (ignores `max_mib` updates when set).
    cap_override: Option<u64>,
    live_interval: Duration,
    startup_grace: Duration,
    retry_initial: Duration,
    retry_max: Duration,
    idle_scan_interval: Duration,
    initial_delay: Duration,
    cleanup_legacy_temp: bool,
}

impl RecordingsOptions {
    fn production(max_mib: u64) -> Self {
        Self {
            max_bytes: mib_to_bytes(max_mib),
            cap_override: None,
            live_interval: Duration::from_secs(30),
            startup_grace: Duration::from_secs(5),
            retry_initial: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            idle_scan_interval: Duration::from_secs(60),
            initial_delay: Duration::from_millis(500),
            cleanup_legacy_temp: true,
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

fn mib_to_bytes(mib: u64) -> u64 {
    mib.saturating_mul(1024 * 1024)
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
    pub fn start_if_live(replaying: bool, root: PathBuf, max_mib: u64) -> Option<Self> {
        (!replaying).then(|| Self::start(root, max_mib))
    }

    /// Starts the background worker with production intervals.
    pub fn start(root: PathBuf, max_mib: u64) -> Self {
        Self::start_with_options(root, RecordingsOptions::production(max_mib))
    }

    fn start_with_options(root: PathBuf, options: RecordingsOptions) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            sim_running: AtomicBool::new(false),
            app_quit: AtomicBool::new(false),
            cancel_finalize: AtomicBool::new(false),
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
            last_max_mib: None,
            thread,
        }
    }

    /// Non-blocking UI-thread update of simulator running state, active recording path, and cap.
    pub fn sync(&mut self, sim_running: bool, active_db: Option<&Path>, max_mib: u64) {
        self.shared.sim_running.store(sim_running, Ordering::SeqCst);
        if sim_running {
            self.shared.cancel_finalize.store(true, Ordering::SeqCst);
        }
        let unchanged = self.last_sim_running == Some(sim_running)
            && self.last_active.as_deref() == active_db
            && self.last_max_mib == Some(max_mib);
        if unchanged {
            return;
        }
        self.last_sim_running = Some(sim_running);
        self.last_active = active_db.map(Path::to_path_buf);
        self.last_max_mib = Some(max_mib);
        if let Some(tx) = &self.tx {
            let _ = tx.send(Command::Sync {
                sim_running,
                active_db: self.last_active.clone(),
                max_bytes: mib_to_bytes(max_mib),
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
    max_bytes: u64,
    live: Option<LiveOptimizer>,
    pending: BTreeMap<PathBuf, PendingEntry>,
    /// Unrecoverable/corrupt `.live.db` paths skipped for this process lifetime so they never
    /// loop or starve retention pruning.
    skipped: HashSet<PathBuf>,
    next_scan: Instant,
    needs_prune: bool,
}

fn worker(root: PathBuf, options: RecordingsOptions, rx: Receiver<Command>, shared: Arc<Shared>) {
    if let Err(e) = ensure_vfs() {
        log::error!("Recordings manager failed to register bono-vfs: {e}");
        return;
    }
    if options.cleanup_legacy_temp {
        cleanup_legacy_temp_recordings();
    }

    let initial_cap = options.cap_override.unwrap_or(options.max_bytes);
    let mut state = WorkerState {
        root,
        finalize_threads: finalize_threads(),
        sim_running: shared.sim_running.load(Ordering::SeqCst),
        max_bytes: initial_cap,
        live: None,
        pending: BTreeMap::new(),
        skipped: HashSet::new(),
        next_scan: Instant::now() + options.initial_delay,
        needs_prune: true,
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
                // Re-drain commands immediately between pending items so a simulator start or app
                // quit is noticed without waiting for the next timeout.
                if state.drain_commands(&rx) {
                    break;
                }
                continue;
            }
            if state.pending.is_empty() && state.needs_prune {
                state.prune_recordings(false);
                state.needs_prune = false;
            }
        } else {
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
                max_bytes,
            } => {
                let effective_cap = self.options.cap_override.unwrap_or(max_bytes);
                if effective_cap < self.max_bytes {
                    self.needs_prune = true;
                    if sim_running {
                        self.next_scan = Instant::now();
                    }
                }
                self.max_bytes = effective_cap;

                let was_running = self.sim_running;
                self.sim_running = sim_running;
                self.sync_live(active_db);

                if !sim_running && (was_running || self.next_scan > Instant::now()) {
                    // First idle sync or transition from running -> idle triggers an immediate scan.
                    self.next_scan = Instant::now();
                    if was_running {
                        self.needs_prune = true;
                    }
                }
                false
            }
        }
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
            let settings = Settings::recording(Some(Spec::bono_split(0, -2)));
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
                self.needs_prune = true;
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
                    "Skipping corrupt recording {} so retention can continue",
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

        // Dekker check: clear cancel_finalize only if neither sim_running nor app_quit is set.
        self.shared.cancel_finalize.store(false, Ordering::SeqCst);
        if self.shared.sim_running.load(Ordering::SeqCst)
            || self.shared.app_quit.load(Ordering::SeqCst)
        {
            self.shared.cancel_finalize.store(true, Ordering::SeqCst);
            return;
        }

        // Step 3: optimize_cancellable with dedicated threads (never Rayon's global pool).
        let Some(path_str) = path.to_str() else {
            log::warn!("Skipping finalization for non-UTF-8 path: {}", path.display());
            self.pending.remove(&path);
            return;
        };
        let settings = Settings {
            threads: self.finalize_threads,
            ..Settings::finished(Some(Spec::bono_split(0, -2)))
        };
        let outcome = match optimize_cancellable(path_str, &settings, &self.shared.cancel_finalize)
        {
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
                self.needs_prune = true;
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
    /// recordings immediately and enforces `max_bytes` across finalized `.db` and closed non-active
    /// `.live.db` files so recordings cannot grow unbounded when Bono is always closed before a sim.
    fn cleanup_while_running(&mut self) {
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
                    log::info!(
                        "Deleted discarded recording while simulator running: {}",
                        path.display()
                    );
                }
            }
        }
        self.prune_recordings(true);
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

    fn prune_recordings(&mut self, include_closed_live: bool) {
        struct ManagedFile {
            sort_ts: u64,
            name: String,
            size: u64,
            path: PathBuf,
            is_live: bool,
        }

        let mut files = Vec::new();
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
                let is_live = name.ends_with(LIVE_SUFFIX);
                if is_live {
                    if !include_closed_live
                        || !self.is_closed_live_candidate(&path)
                        || discard_marker_path(&path).exists()
                    {
                        continue;
                    }
                } else if !name.ends_with(".db") {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let sort_ts = recording_timestamp_unix(name).unwrap_or_else(|| {
                    meta.modified()
                        .ok()
                        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs())
                });
                files.push(ManagedFile {
                    sort_ts,
                    name: name.to_owned(),
                    size: meta.len(),
                    path,
                    is_live,
                });
            }
        }

        // Oldest first. Compute total across all finished/closed recordings, then protect the
        // newest file overall — and when closed `.live.db` files are mixed in while a simulator is
        // running, also protect the newest verified finalized `.db` so an unverified/empty newer
        // `.live.db` can never displace the pilot's last real race recording.
        files.sort_by(|a, b| a.sort_ts.cmp(&b.sort_ts).then_with(|| a.name.cmp(&b.name)));

        let mut total: u64 = files.iter().map(|f| f.size).sum();
        let cap = self.max_bytes;
        let newest_overall = files.len().checked_sub(1);
        let newest_finalized = include_closed_live
            .then(|| files.iter().rposition(|f| !f.is_live))
            .flatten();

        for (idx, file) in files.into_iter().enumerate() {
            if total <= cap {
                break;
            }
            if Some(idx) == newest_overall || Some(idx) == newest_finalized {
                continue;
            }
            match remove_recording_files(&file.path) {
                Ok(()) => {
                    if file.is_live {
                        let _ = fs::remove_file(discard_marker_path(&file.path));
                        cleanup_stale_active_json(&file.path);
                        self.pending.remove(&file.path);
                    }
                    total = total.saturating_sub(file.size);
                    log::info!(
                        "Pruned old recording {} ({} bytes; retention cap {} bytes)",
                        file.path.display(),
                        file.size,
                        cap
                    );
                }
                Err(e) => {
                    log::debug!("Could not prune {}: {e}", file.path.display());
                }
            }
        }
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

    fn test_options(cap_override: Option<u64>) -> RecordingsOptions {
        RecordingsOptions {
            max_bytes: cap_override.unwrap_or(mib_to_bytes(2048)),
            cap_override,
            live_interval: Duration::from_millis(50),
            startup_grace: Duration::ZERO,
            retry_initial: Duration::from_millis(20),
            retry_max: Duration::from_secs(2),
            idle_scan_interval: Duration::from_millis(50),
            initial_delay: Duration::from_millis(50),
            cleanup_legacy_temp: false,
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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));
        mgr.sync(true, Some(&active_path), 2048);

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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));
        mgr.sync(true, None, 2048);

        thread::sleep(Duration::from_millis(300));
        assert!(live_path.exists(), "should defer while sim_running is true");
        assert!(!final_path.exists());

        mgr.sync(false, None, 2048);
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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));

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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));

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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));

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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));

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
    fn retention_runs_after_queue_drain_and_keeps_newest_even_above_cap() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let iracing_dir = root.path().join("iracing");
        fs::create_dir_all(&lmu_dir).unwrap();
        fs::create_dir_all(&iracing_dir).unwrap();

        let old1 = lmu_dir.join("20261217-080000Z-00000001.db");
        let old2 = iracing_dir.join("20261217-090000Z-00000002.db");
        let old3 = lmu_dir.join("20261217-100000Z-00000003.db");
        fs::write(&old1, vec![1u8; 2000]).unwrap();
        fs::write(&old2, vec![2u8; 2000]).unwrap();
        fs::write(&old3, vec![3u8; 2000]).unwrap();

        let newest_live = lmu_dir.join("20261217-110000Z-00000004.live.db");
        let newest_final = lmu_dir.join("20261217-110000Z-00000004.db");
        create_live_bvfs_db(&newest_live, 15);

        // Cap of 100 bytes: even the single newest finalized container exceeds it,
        // so all 3 older finalized files must be pruned after newest_live promotes,
        // while newest_final is preserved.
        let _mgr = RecordingsManager::start_with_options(
            root.path().to_path_buf(),
            test_options(Some(100)),
        );

        assert!(
            wait_until(Duration::from_secs(10), || {
                newest_final.exists()
                    && !newest_live.exists()
                    && !old1.exists()
                    && !old2.exists()
                    && !old3.exists()
            }),
            "oldest finalized files should be pruned after queue drain, keeping newest even above cap"
        );
        assert!(newest_final.exists());
    }

    #[test]
    fn start_if_live_returns_none_in_replay_mode() {
        let root = tempfile::tempdir().unwrap();
        let live_path = root
            .path()
            .join("lmu")
            .join("20261217-120000Z-cccc0001.live.db");
        create_live_bvfs_db(&live_path, 5);

        let mgr = RecordingsManager::start_if_live(true, root.path().to_path_buf(), 2048);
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
            RecordingsManager::start_with_options(root.path().to_path_buf(), test_options(None));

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
        let mut opts = test_options(None);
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
    fn corrupt_live_db_does_not_starve_retention_pruning() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        // Corrupt bytes pretending to be a .live.db container.
        let corrupt = lmu_dir.join("20261217-120300Z-ffff0001.live.db");
        fs::write(&corrupt, b"NOT_A_VALID_SQLITE_OR_BVFS_FILE_AT_ALL").unwrap();

        let old = lmu_dir.join("20261217-080000Z-ffff0002.db");
        let newer = lmu_dir.join("20261217-090000Z-ffff0003.db");
        fs::write(&old, vec![1u8; 2000]).unwrap();
        fs::write(&newer, vec![2u8; 2000]).unwrap();

        let _mgr = RecordingsManager::start_with_options(
            root.path().to_path_buf(),
            test_options(Some(100)),
        );

        assert!(
            wait_until(Duration::from_secs(5), || !old.exists() && newer.exists()),
            "corrupt .live.db must be skipped so retention still prunes old finalized .db files"
        );
        assert!(corrupt.exists(), "corrupt .live.db is skipped without data loss");
    }

    #[test]
    fn corrupt_bvfs_container_does_not_starve_retention_pruning() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let corrupt = lmu_dir.join("20261217-120400Z-ffff0011.live.db");
        create_live_bvfs_db(&corrupt, 20);

        // Preserve the BONOVFS1 superblock header so bvfs opens it, then corrupt container payload
        // bytes so bvfs returns SQLITE_IOERR_CORRUPTFS rather than plain SQLITE_NOTADB.
        let mut bytes = fs::read(&corrupt).unwrap();
        assert!(bytes.starts_with(b"BONOVFS1"));
        assert!(bytes.len() > 20_000);
        for b in &mut bytes[16_384..] {
            *b ^= 0xFF;
        }
        fs::write(&corrupt, &bytes).unwrap();

        let old = lmu_dir.join("20261217-080000Z-ffff0012.db");
        let newer = lmu_dir.join("20261217-090000Z-ffff0013.db");
        fs::write(&old, vec![1u8; 2000]).unwrap();
        fs::write(&newer, vec![2u8; 2000]).unwrap();

        // Long retry interval ensures passing proves immediate Corrupt classification rather than
        // waiting out 12 retries.
        let mut opts = test_options(Some(100));
        opts.retry_initial = Duration::from_secs(30);
        let _mgr = RecordingsManager::start_with_options(root.path().to_path_buf(), opts);

        assert!(
            wait_until(Duration::from_secs(5), || !old.exists() && newer.exists()),
            "corrupt bvfs container (SQLITE_IOERR_CORRUPTFS) must be skipped immediately so retention prunes"
        );
        assert!(corrupt.exists());
    }

    #[test]
    fn retention_never_deletes_newest_when_older_file_is_locked() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        let oldest = lmu_dir.join("20261217-080000Z-aaaa0011.db");
        let middle = lmu_dir.join("20261217-090000Z-aaaa0012.db");
        let newest = lmu_dir.join("20261217-100000Z-aaaa0013.db");
        create_live_bvfs_db(&oldest, 5);
        create_live_bvfs_db(&middle, 5);
        create_live_bvfs_db(&newest, 5);

        // Hold oldest open in SQLite (simulates `--replay oldest.db` on Windows where removal fails).
        let locked = open_read_only(&oldest).unwrap();
        locked.execute_batch("BEGIN;").unwrap();
        let _: i64 = locked
            .query_row("SELECT COUNT(*) FROM telemetry", [], |r| r.get(0))
            .unwrap();

        // Cap of 100 bytes: middle must be pruned, oldest cannot be deleted while open, and newest
        // MUST NEVER be deleted even though total still exceeds cap.
        let _mgr = RecordingsManager::start_with_options(
            root.path().to_path_buf(),
            test_options(Some(100)),
        );

        assert!(
            wait_until(Duration::from_secs(5), || !middle.exists()),
            "unlocked older recording should still be pruned"
        );
        thread::sleep(Duration::from_millis(150));
        assert!(
            newest.exists(),
            "newest finalized recording must NEVER be deleted when an older file fails to delete"
        );
        drop(locked);
    }

    #[test]
    fn running_sim_deletes_closed_discard_and_enforces_cap_on_closed_live_files() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        let discarded = lmu_dir.join("20261217-070000Z-aaaa0001.live.db");
        let old_closed = lmu_dir.join("20261217-080000Z-aaaa0002.live.db");
        let newest_closed = lmu_dir.join("20261217-090000Z-aaaa0003.live.db");
        let active = lmu_dir.join("20261217-100000Z-aaaa0004.live.db");

        create_live_bvfs_db(&discarded, 10);
        fs::write(discard_marker_path(&discarded), b"").unwrap();
        create_live_bvfs_db(&old_closed, 10);
        create_live_bvfs_db(&newest_closed, 10);
        create_live_bvfs_db(&active, 10);

        let mut mgr = RecordingsManager::start_with_options(
            root.path().to_path_buf(),
            test_options(Some(100)),
        );
        mgr.sync(true, Some(&active), 2048);

        assert!(
            wait_until(Duration::from_secs(5), || {
                !discarded.exists()
                    && !discard_marker_path(&discarded).exists()
                    && !old_closed.exists()
            }),
            "closed .discard and over-cap closed .live.db files should be cleaned while sim runs"
        );
        assert!(
            newest_closed.exists(),
            "newest closed recording must be kept while sim runs (deferred finalization, never pruned)"
        );
        assert!(active.exists(), "active recording must never be deleted");
    }

    #[test]
    fn running_sim_pruning_preserves_newest_finalized_db_when_newer_empty_live_exists() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        let older_final = lmu_dir.join("20261217-070000Z-bbbb0001.db");
        let newest_final = lmu_dir.join("20261217-080000Z-bbbb0002.db");
        let newer_empty_live = lmu_dir.join("20261217-090000Z-bbbb0003.live.db");
        let active = lmu_dir.join("20261217-100000Z-bbbb0004.live.db");

        create_live_bvfs_db(&older_final, 10);
        create_live_bvfs_db(&newest_final, 10);
        create_live_bvfs_db(&newer_empty_live, 0);
        create_live_bvfs_db(&active, 10);

        let mut mgr = RecordingsManager::start_with_options(
            root.path().to_path_buf(),
            test_options(Some(100)),
        );
        mgr.sync(true, Some(&active), 2048);

        assert!(
            wait_until(Duration::from_secs(5), || !older_final.exists()),
            "older finalized recording above cap should still be pruned"
        );
        thread::sleep(Duration::from_millis(150));
        assert!(
            newest_final.exists(),
            "newest verified finalized .db must not be displaced by a newer unverified .live.db"
        );
        assert!(
            newer_empty_live.exists(),
            "newest closed .live.db stays protected until idle check"
        );
        assert!(active.exists());
    }

    #[test]
    fn running_sim_preserves_real_closed_live_race_when_newer_empty_session_rotates() {
        let root = tempfile::tempdir().unwrap();
        let lmu_dir = root.path().join("lmu");
        fs::create_dir_all(&lmu_dir).unwrap();

        let finalized = lmu_dir.join("20261217-070000Z-cccc0001.db");
        create_live_bvfs_db(&finalized, 10);

        let recorder = Recorder::new(lmu_dir.clone()).unwrap();
        let mut mgr = RecordingsManager::start_with_options(
            root.path().to_path_buf(),
            test_options(Some(100)),
        );

        // Weekend A: pilot drives (real player telemetry).
        let mut s1 = bono_session_info::default();
        s1.track = Some("Spa".to_owned()).into();
        s1.session_time = Some(10.0).into();
        recorder.push_scoring(s1, vec![sample_standing(1, true)]);
        assert!(recorder.wants_telemetry(1, 10.0, 55.0));
        recorder.push_telemetry(&sample_telemetry(1, true, 10.0));
        recorder.flush();
        let race_a = recorder.active_path().expect("race A");
        mgr.sync(true, Some(&race_a), 2048);

        // Weekend B: pilot loads a track without leaving the garage (0 player telemetry).
        recorder.clear();
        let mut s2 = bono_session_info::default();
        s2.track = Some("Monza".to_owned()).into();
        s2.session_time = Some(5.0).into();
        recorder.push_scoring(s2, vec![sample_standing(1, true)]);
        recorder.flush();
        let empty_b = recorder.active_path().expect("empty B");
        mgr.sync(true, Some(&empty_b), 2048);

        // Weekend C: rotating away from empty B marks B `.discard` so RecordingsManager deletes B
        // and keeps A protected as newest_overall (alongside `finalized`).
        recorder.clear();
        recorder.flush();
        let active_c = recorder.active_path().expect("active C");
        mgr.sync(true, Some(&active_c), 2048);

        assert!(
            wait_until(Duration::from_secs(5), || {
                !empty_b.exists() && !discard_marker_path(&empty_b).exists()
            }),
            "empty B marked discard on rotate should be deleted while sim runs"
        );
        thread::sleep(Duration::from_millis(150));
        assert!(
            race_a.exists(),
            "real race A must NOT be deleted when a newer empty session rotates past it"
        );
        assert!(finalized.exists(), "newest finalized .db must also survive");
        assert!(active_c.exists(), "active recording C must survive");

        drop(recorder);
        drop(mgr);
    }
}
