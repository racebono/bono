use crate::{
    process::{ProcessWatcher, Program, Programs},
    sqlite::pool::Pool,
    steam::{self, AppWatcher},
    task::MaybeDone,
    track::TrackData,
};
#[cfg(test)]
use futures::future::select_all;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::{future::Future, pin::Pin};
use std::{
    fmt,
    num::NonZeroU32,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, watch};

#[cfg(windows)]
mod iracing;
#[cfg(windows)]
mod lmu;
#[cfg(windows)]
mod memory;
pub mod pit;
#[cfg(any(windows, test))]
mod probe;
pub mod replay;
#[cfg(windows)]
mod rrre;

pub struct Sim<T: ?Sized = dyn Simulator> {
    name: &'static str,
    /// e.g. `lmu`
    id: &'static str,
    /// Where the game is, shared with the simulator's background tasks
    game: Game,
    /// Whether Steam reports the game running (never, for games Steam doesn't distribute)
    running: watch::Receiver<bool>,
    /// Whether one of the game's processes is running, even outside Steam. Closed if the
    /// processes can't be looked at
    process: watch::Receiver<Program>,
    /// Shared with the task that keeps the session's track description up to date
    track_data: Arc<Mutex<TrackData>>,
    /// Kept for its thread. Without Steam's key for the game (it's not installed, or Steam doesn't
    /// distribute it), a sender kept so `running` stays false instead of closing
    _watcher: Result<AppWatcher, watch::Sender<bool>>,
    /// Following the game again, started in the background by `ActiveSimulator::poll_changed`
    retrying: Option<tokio::task::JoinHandle<Option<AppWatcher>>>,
    /// Whether the game and its process were running at the last `started`
    was_running: (bool, bool),
    simulator: T,
}

impl<T> Sim<T> {
    /// `game` is the one the simulator was made with.
    pub fn new(simulator: T, game: Game) -> Self
    where
        T: SimulatorInfo,
    {
        let (watcher, running) = match T::APP_ID.map(AppWatcher::new) {
            Some(Ok(watcher)) => {
                let running = watcher.subscribe();
                (Ok(watcher), running)
            }
            not_followed => {
                if let Some(Err(e)) = not_followed {
                    log::debug!(
                        "Not following {} starting and stopping in Steam: {e}",
                        T::NAME
                    );
                }
                let (send, running) = watch::channel(false);
                (Err(send), running)
            }
        };

        Self {
            name: T::NAME,
            id: T::TRACK_DATA_ID,
            process: game.0.process.clone(),
            game,
            running,
            track_data: Arc::new(Mutex::new(TrackData::new(T::TRACK_DATA_ID))),
            _watcher: watcher,
            retrying: None,
            was_running: (false, false),
            simulator,
        }
    }
}

impl<T> Sim<T> {
    /// A simulator that's always running, with no game behind it (a replay), called `name` and
    /// known to the app as `id` (e.g. `lmu`, for its track descriptions).
    pub fn always_running(simulator: T, name: &'static str, id: &'static str) -> Self {
        let (send, running) = watch::channel(true);
        Self {
            name,
            id,
            game: Game::none(),
            running,
            process: watch::channel(Program::default()).1,
            track_data: Arc::new(Mutex::new(TrackData::new(id))),
            _watcher: Err(send),
            retrying: None,
            was_running: (false, false),
            simulator,
        }
    }
}

impl<T> Sim<T>
where
    T: ?Sized,
{
    #[inline]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The app's identifier for the simulator, e.g. `lmu` or `rrre`.
    #[inline]
    pub fn id(&self) -> &'static str {
        self.id
    }

    /// Looks for the game's folder, if it's installed, in the background (see
    /// `Game::install_dir`). `None` for simulators that don't look for it
    /// (`SimulatorInfo::INSTALL_DIR`).
    pub fn install_dir(&self) -> Option<MaybeDone<Option<PathBuf>>> {
        self.game.0.install_dir?;
        let game = self.game.clone();
        Some(MaybeDone::spawn_blocking(move || game.install_dir()))
    }

    /// Whether the game is running now: Steam reports it, or one of its processes is running.
    #[inline]
    pub fn is_running(&self) -> bool {
        *self.running.borrow() || process_running(&self.process)
    }

    /// Waits for Steam or the processes to report the game starting or stopping. Closed channels
    /// aren't waited on: `None` if both are.
    #[cfg(test)]
    fn wait_for_change(&mut self) -> Option<Pin<Box<dyn Future<Output = ()> + '_>>> {
        let steam = self.running.has_changed().is_ok();
        let process = self.process.has_changed().is_ok();
        let (running, processes) = (&mut self.running, &mut self.process);
        Some(match (steam, process) {
            (true, true) => Box::pin(async move {
                tokio::select! {
                    _ = running.changed() => {},
                    _ = processes.changed() => {},
                }
            }),
            (true, false) => Box::pin(async move {
                let _ = running.changed().await;
            }),
            (false, true) => Box::pin(async move {
                let _ = processes.changed().await;
            }),
            (false, false) => return None,
        })
    }

    /// The simulator's track descriptions.
    #[inline]
    pub fn track_data(&self) -> &Arc<Mutex<TrackData>> {
        &self.track_data
    }
}

impl<T> Sim<T>
where
    T: ?Sized + Simulator,
{
    /// The database the simulator's plugin is writing right now, if it's running and has written
    /// one.
    #[inline]
    pub fn database(&mut self) -> Option<&Pool> {
        let running = self.is_running();
        self.simulator.database(running)
    }

    /// Whether the game started running since the last call. A newly seen process also counts
    /// while Steam still reports it running, so settings reach a game restarted under a lagging
    /// Steam flag. A start also lets go of what the simulator knew of the last run, as
    /// `release_if_stopped` does: under that lagging flag, a restart never looks like a stop.
    /// Cheap every frame: it reads channels, and a start spawns any work it needs.
    pub fn started(&mut self) -> bool {
        let process = process_running(&self.process);
        let now = (*self.running.borrow() || process, process);
        let (was_running, was_process) = std::mem::replace(&mut self.was_running, now);
        let started = (now.0 && !was_running) || (process && !was_process);
        if started {
            self.simulator.database(false);
        }
        started
    }

    /// Once the game stops, closes the database's connections (when nothing else still holds
    /// the pool), so the plugin can delete the file as the game closes.
    #[inline]
    pub fn release_if_stopped(&mut self) {
        if !self.is_running() {
            self.simulator.database(false);
        }
    }
}

impl<T> Deref for Sim<T>
where
    T: ?Sized,
{
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.simulator
    }
}

impl<T> DerefMut for Sim<T>
where
    T: ?Sized,
{
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.simulator
    }
}

pub trait SimulatorInfo: Simulator {
    const NAME: &'static str;
    const TRACK_DATA_ID: &'static str;
    /// Steam's id for the game, for games Steam distributes: Steam reporting it running counts too
    const APP_ID: Option<u32>;
    /// The game's executables, by file name (compared ignoring ASCII case): any of them running is
    /// the game running, even when started outside Steam
    const EXECUTABLES: &'static [&'static str];
    /// Finds the game's folder, for simulators that need it (to install a plugin, or read what the
    /// game writes there) or that tell whether the game is installed: `None` for the others, which
    /// only follow it running. e.g. `steam_install_dir`. Blocks: it may look at the disk
    const INSTALL_DIR: Option<fn() -> Option<PathBuf>>;
}

/// The folder Steam installed `T` in, if it did, for `SimulatorInfo::INSTALL_DIR`. Blocks: it looks
/// through Steam's libraries.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn steam_install_dir<T: SimulatorInfo + ?Sized>() -> Option<PathBuf> {
    steam::app_install_dir(T::APP_ID?).filter(|dir| dir.is_dir())
}

/// Whether the process watcher reports the program running. Not once its channel closed: the last
/// value it sent would stay forever.
fn process_running(process: &watch::Receiver<Program>) -> bool {
    process.has_changed().is_ok() && process.borrow().running
}

/// Where a game is installed, and whether it's running as Steam (for games it distributes) and the
/// running processes tell. Cheap to clone, for the simulator's background tasks.
#[derive(Clone)]
pub struct Game(Arc<GameInner>);

struct GameInner {
    app_id: Option<u32>,
    process: watch::Receiver<Program>,
    install_dir: Option<fn() -> Option<PathBuf>>,
}

impl Game {
    /// `process` follows `T::EXECUTABLES` (see `Programs::watch`).
    pub fn new<T: SimulatorInfo>(process: watch::Receiver<Program>) -> Self {
        Self(Arc::new(GameInner {
            app_id: T::APP_ID,
            process,
            install_dir: T::INSTALL_DIR,
        }))
    }

    /// Whether one of the game's processes is running, or Steam reports it running. Reads Steam's
    /// registry key, for games Steam distributes: brief, but not for every frame
    /// (`Sim::is_running` is).
    pub fn is_running(&self) -> bool {
        process_running(&self.0.process) || self.0.app_id.is_some_and(steam::is_app_running)
    }

    /// The game's folder, if it's installed, as its simulator finds it
    /// (`SimulatorInfo::INSTALL_DIR`): `None` for simulators that don't look for it. Blocks: it may
    /// look through Steam's libraries.
    pub fn install_dir(&self) -> Option<PathBuf> {
        (self.0.install_dir?)()
    }

    /// No game: never running, nowhere installed.
    pub fn none() -> Self {
        Self(Arc::new(GameInner {
            app_id: None,
            process: watch::channel(Program::default()).1,
            install_dir: None,
        }))
    }

    #[cfg(test)]
    pub(crate) fn fake() -> Self {
        Self::none()
    }

    /// A game installed where `BONO_TEST_GAME_DIR` says, for tests against a running game.
    #[cfg(test)]
    pub(crate) fn from_test_env() -> Self {
        Self(Arc::new(GameInner {
            app_id: None,
            process: watch::channel(Program::default()).1,
            install_dir: Some(|| std::env::var_os("BONO_TEST_GAME_DIR").map(PathBuf::from)),
        }))
    }
}

pub trait Simulator: Send {
    /// The database the simulator's plugin is writing right now, given whether the game is
    /// running (`Sim::database` passes it). Not running, it lets go of the database.
    fn database(&mut self, running: bool) -> Option<&Pool>;
    fn apply(&mut self, settings: &SimulatorSettings);
    fn clear(&mut self);

    /// Updates the recordings root folder when idle (no-op for replays).
    fn set_recordings_root(&mut self, _root: &Path) {}

    /// The plugin the game needs installed to be recorded, for games that need one: `None` for
    /// the others.
    fn plugin(&mut self) -> Option<MaybeDone<PluginStatus>> {
        None
    }

    /// Installs (or updates) the game's plugin, the copy that comes with the app, and enables it,
    /// in the background.
    fn install_plugin(&mut self) -> MaybeDone<anyhow::Result<()>> {
        MaybeDone::Done(Err(anyhow::anyhow!("This game has no plugin")))
    }

    /// Whether the game runs an outdated plugin (see `PluginStatus::outdated`), so its sessions
    /// aren't followed: `database` has none until the plugin is updated.
    fn plugin_outdated(&self) -> bool {
        false
    }

    /// The game's pit menu, for games the engineer can change it in: `None` for the others.
    fn pit(&self) -> Option<Arc<dyn pit::PitService>> {
        None
    }

    /// The key the engineer requests stops with, as last looked at, for games it presses one in:
    /// `None` for the others, and before it's been looked at.
    fn pit_key(&self) -> Option<PitKeyStatus> {
        None
    }
}

/// What a game's plugin looks like on this computer.
#[derive(PartialEq, Eq)]
pub struct PluginStatus {
    /// The copy in the game's folder: `None` if there isn't one, `Some(None)` if it doesn't say its
    /// version (it's older than the versioned ones)
    pub installed: Option<Option<Version>>,
    /// Whether the game loads it (its plugin settings may disable it)
    pub enabled: bool,
    /// The copy that comes with the app, which `install_plugin` installs: `None` if it's missing,
    /// `Some(None)` if it doesn't say its version
    pub bundled: Option<Option<Version>>,
    /// Whether the installed copy's contents hash the same as the one that comes with the app:
    /// `None` if either is missing or couldn't be read
    pub same_as_bundled: Option<bool>,
}

impl PluginStatus {
    /// The version of the copy that comes with the app, if it's there and says it.
    pub fn bundled_version(&self) -> Option<&Version> {
        self.bundled.as_ref()?.as_ref()
    }

    /// Whether the installed copy is older than the one that comes with the app, another build of
    /// its version, its version with other code (see `unexpected_code`), or too old to say its
    /// version: what it records may not be what the app reads. Without the app's copy, or its
    /// version, there's nothing to tell it by, and a copy with the same contents is the app's,
    /// whatever its version reads as.
    pub fn outdated(&self) -> bool {
        if self.same_as_bundled == Some(true) {
            return false;
        }
        match (&self.installed, self.bundled_version()) {
            (Some(Some(installed)), Some(latest)) => {
                latest.replaces(installed) || self.unexpected_code()
            }
            (Some(None), Some(_)) => true,
            _ => false,
        }
    }

    /// Whether the installed copy says it's the same version as the one that comes with the app,
    /// but its code isn't (a local build, or a damaged or modified file). Other versions are
    /// expected to differ, and without the app's version there's nothing to tell it by.
    pub fn unexpected_code(&self) -> bool {
        self.same_as_bundled == Some(false)
            && self.bundled_version().is_some()
            && self.installed == self.bundled
    }
}

/// A plugin's version, as its file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    /// The build metadata after `+`: the commit, in nightly builds
    pub build: Option<String>,
}

impl Version {
    /// Whether this (the copy that comes with the app) should replace `installed`: it's newer, or
    /// it's the same version from another build, since nightlies only differ in their commit.
    pub fn replaces(&self, installed: &Version) -> bool {
        let number = |v: &Version| (v.major, v.minor, v.patch);
        match number(self).cmp(&number(installed)) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => self.build != installed.build,
            std::cmp::Ordering::Less => false,
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(build) = &self.build {
            write!(f, "+{build}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SimulatorSettings {
    pub opponent_frequency: NonZeroU32,
    /// How often other cars' tyres and brakes are recorded, in Hz
    pub opponent_wheel_rate: f64,
    /// Whether the engineer may request pit stops (in LMU, by pressing the pilot's Pit Request key)
    pub pit_requests: bool,
}

/// The key the engineer presses to request a stop, in games it presses one in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PitKeyStatus {
    /// Bound to this key (a DirectInput scan code)
    Key(u16),
    /// No key yet: one is bound once the game is closed
    Unbound,
    /// No key, and F11 (the one Bono binds) is another control's
    F11Taken,
    /// The game's bindings couldn't be read
    Unreadable,
    /// The pilot doesn't let the engineer request stops
    Off,
}

/// A key, by its DirectInput scan code, as the pilot reads it.
pub fn key_name(scan: u16) -> String {
    match scan {
        0x3B..=0x44 => format!("F{}", scan - 0x3B + 1),
        0x57 => "F11".into(),
        0x58 => "F12".into(),
        _ => format!("key 0x{scan:02X}"),
    }
}

/// Follows which simulator is running. The first one found running stays current for as long as
/// it runs, even if another starts meanwhile; when it stops, the next one running (if any) takes
/// over.
pub struct ActiveSimulator {
    simulators: Vec<Box<Sim<dyn Simulator>>>,
    current: Option<usize>,
    last_watch_retry: Instant,
    /// Following the simulators' processes, for their `process` channels
    processes: Option<ProcessWatcher>,
}

impl ActiveSimulator {
    /// Joins watchers and closes idle database connections away from SDL's event thread.
    pub fn shutdown(&mut self) -> tokio::task::JoinHandle<()> {
        let simulators = std::mem::take(&mut self.simulators);
        let processes = self.processes.take();
        self.current = None;
        tokio::task::spawn_blocking(move || drop((simulators, processes)))
    }

    /// Follows only a replay of what `options` ask, not the games. Blocks: see `Replay::start`.
    pub fn replay(options: &replay::Options) -> anyhow::Result<Self> {
        let replay = replay::Replay::start(options)?;
        let sim = Sim::always_running(replay, "Replay", options.sim);
        Ok(Self::new(vec![Box::new(sim)], None))
    }

    fn new(simulators: Vec<Box<Sim<dyn Simulator>>>, processes: Option<ProcessWatcher>) -> Self {
        let mut this = Self {
            simulators,
            current: None,
            last_watch_retry: Instant::now(),
            processes,
        };
        this.current = this.pick();
        this
    }

    /// The simulator running now, if any.
    #[inline]
    pub fn current(&self) -> Option<&Sim<dyn Simulator>> {
        Some(self.simulators.get(self.current?)?.as_ref())
    }

    /// The simulator running now, if any.
    #[inline]
    pub fn current_mut(&mut self) -> Option<&mut Sim<dyn Simulator>> {
        Some(self.simulators.get_mut(self.current?)?.as_mut())
    }

    /// Whether any configured simulator is currently running.
    #[inline]
    pub fn any_running(&self) -> bool {
        self.simulators.iter().any(|sim| sim.is_running())
    }

    pub fn simulators(&mut self) -> impl Iterator<Item = &mut Sim<dyn Simulator + 'static>> {
        self.simulators.iter_mut().map(|sim| sim.as_mut())
    }

    /// Switches the recordings root folder for all real simulators (called while idle).
    pub fn set_recordings_root(&mut self, root: &Path) {
        for sim in &mut self.simulators {
            sim.set_recordings_root(root);
        }
    }

    /// How often to retry attaching Steam registry watchers for games whose key wasn't found yet.
    const WATCH_RETRY_EVERY: Duration = Duration::from_secs(15);

    /// Synchronous, allocation-free check for whether the running simulator changed.
    /// Returns `Some(current)` only when it changed since the last check; `None` otherwise.
    pub fn poll_changed(&mut self) -> Option<Option<&mut Sim<dyn Simulator>>> {
        let due = self.last_watch_retry.elapsed() >= Self::WATCH_RETRY_EVERY;
        if due {
            self.last_watch_retry = Instant::now();
        }
        for sim in &mut self.simulators {
            poll_retry(sim, due);
        }
        let next = self.pick();
        if next == self.current {
            return None;
        }
        self.current = next;
        Some(self.current_mut())
    }

    /// Waits for the current simulator to change, and returns the new one (`None` when none is
    /// running any more). Simulators starting and stopping while the current one runs on aren't
    /// reported. Waits forever if no simulator can start or stop any more.
    #[cfg(test)]
    pub async fn changed(&mut self) -> Option<&mut Sim<dyn Simulator>> {
        loop {
            if self.poll_changed().is_some() {
                break;
            }

            // A retry in flight is looked at again soon
            let mut wait =
                Self::WATCH_RETRY_EVERY.saturating_sub(self.last_watch_retry.elapsed());
            if self.simulators.iter().any(|sim| sim.retrying.is_some()) {
                wait = wait.min(Duration::from_millis(100));
            }

            // Closed channels aren't waited on: the next retry reconnects Steam's.
            let waits = self
                .simulators
                .iter_mut()
                .filter_map(|sim| sim.wait_for_change())
                .collect::<Vec<_>>();

            let retry = tokio::time::sleep(wait);
            tokio::select! {
                _ = retry => {},
                _ = async {
                    if waits.is_empty() {
                        std::future::pending::<()>().await;
                    } else {
                        let _ = select_all(waits).await;
                    }
                } => {},
            }
        }

        self.current_mut()
    }

    /// The current simulator while it runs, otherwise the first one running.
    fn pick(&self) -> Option<usize> {
        let is_running = |i: usize| self.simulators.get(i).is_some_and(|sim| sim.is_running());

        self.current
            .filter(|&current| is_running(current))
            .or_else(|| (0..self.simulators.len()).find(|&i| is_running(i)))
    }
}

/// Takes a finished background retry of following the game, and starts one if `due` and needed.
/// Never waits for one.
fn poll_retry(sim: &mut Sim<dyn Simulator>, due: bool) {
    if sim.retrying.as_ref().is_some_and(|task| task.is_finished())
        && let Some(task) = sim.retrying.take()
    {
        // Finished, so this doesn't wait
        let next = futures::FutureExt::now_or_never(tokio::task::coop::unconstrained(task))
            .and_then(Result::ok)
            .flatten();
        // A closed watcher being replaced already ended its thread, so dropping it doesn't wait
        retry_watcher(&mut sim._watcher, &mut sim.running, || {
            let watcher = next?;
            let running = watcher.subscribe();
            Some((watcher, running))
        });
    }

    // Only games Steam distributes are followed through it
    if due
        && sim.retrying.is_none()
        && (sim._watcher.is_err() || sim.running.has_changed().is_err())
        && let Some(app_id) = sim.game.0.app_id
    {
        sim.retrying = Some(tokio::task::spawn_blocking(move || {
            AppWatcher::new(app_id).ok()
        }));
    }
}

/// Keeps the fallback channel until Steam can be followed, then takes its current state too.
fn retry_watcher<W>(
    watcher: &mut Result<W, watch::Sender<bool>>,
    running: &mut watch::Receiver<bool>,
    create: impl FnOnce() -> Option<(W, watch::Receiver<bool>)>,
) {
    if (watcher.is_err() || running.has_changed().is_err())
        && let Some((next, receiver)) = create()
    {
        *running = receiver;
        *watcher = Ok(next);
    }
}

impl Default for ActiveSimulator {
    /// Blocks: opens Steam's registry keys and starts threads.
    fn default() -> Self {
        let mut programs = Programs::default();
        let simulators = simulators(&mut programs);
        let processes = programs.spawn().unwrap_or_else(|e| {
            // The `process` channels close with `programs`: only Steam's games are found
            log::warn!("Can't follow the simulators' processes: {e}");
            None
        });
        Self::new(simulators, processes)
    }
}

#[cfg_attr(not(windows), allow(unused_variables, unused_mut))]
fn simulators(programs: &mut Programs) -> Vec<Box<Sim<dyn Simulator>>> {
    let mut simulators = Vec::new();
    #[cfg(windows)]
    {
        add(&mut simulators, programs, lmu::LeMansUltimate::new);
        add(&mut simulators, programs, |_| rrre::RaceRoom::new());
        add(&mut simulators, programs, |_| iracing::IRacing::new());
    }
    simulators
}

/// Adds the simulator `make` makes with its game, whose processes `programs` follows.
#[cfg_attr(not(windows), allow(dead_code))]
fn add<T: SimulatorInfo + 'static>(
    simulators: &mut Vec<Box<Sim<dyn Simulator>>>,
    programs: &mut Programs,
    make: impl FnOnce(Game) -> T,
) {
    let game = Game::new::<T>(programs.watch(T::EXECUTABLES));
    simulators.push(Box::new(Sim::new(make(game.clone()), game)));
}

/// A running simulator whose recording is `pool`'s database, for tests.
#[cfg(test)]
pub(crate) fn recording(pool: Pool) -> Box<Sim> {
    struct Recording(Pool);

    impl Simulator for Recording {
        fn database(&mut self, running: bool) -> Option<&Pool> {
            running.then_some(&self.0)
        }
        fn apply(&mut self, _: &SimulatorSettings) {}
        fn clear(&mut self) {}
    }

    Box::new(Sim::always_running(Recording(pool), "Test", "test"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[test]
    fn always_running_sim_is_current() {
        struct Idle;

        impl Simulator for Idle {
            fn database(&mut self, _: bool) -> Option<&Pool> {
                None
            }
            fn apply(&mut self, _: &SimulatorSettings) {}
            fn clear(&mut self) {}
        }

        let sim = Sim::always_running(Idle, "Replay", "lmu");
        let active = ActiveSimulator::new(vec![Box::new(sim)], None);
        let current = active.current().expect("no simulator is current");
        assert_eq!(current.name(), "Replay");
        assert_eq!(current.id(), "lmu");
    }

    #[test]
    fn retries_missing_watcher_and_adopts_its_running_state() {
        let (send, mut running) = watch::channel(false);
        let mut watcher: Result<(), _> = Err(send);
        retry_watcher(&mut watcher, &mut running, || None);
        assert!(watcher.is_err());
        assert!(!*running.borrow());

        let (send, receiver) = watch::channel(true);
        retry_watcher(&mut watcher, &mut running, || Some(((), receiver)));
        assert!(watcher.is_ok());
        assert!(*running.borrow());
        retry_watcher(&mut watcher, &mut running, || panic!("already watching"));
        send.send(false).unwrap();
        assert!(!*running.borrow());
    }

    #[test]
    fn reconnects_a_closed_watcher() {
        let (send, mut running) = watch::channel(true);
        drop(send);
        let mut watcher = Ok(());
        let (_send, receiver) = watch::channel(false);
        retry_watcher(&mut watcher, &mut running, || Some(((), receiver)));
        assert!(!*running.borrow());
        assert!(running.has_changed().is_ok());
    }

    struct Fake;

    impl Simulator for Fake {
        fn database(&mut self, _: bool) -> Option<&Pool> {
            None
        }
        fn apply(&mut self, _: &SimulatorSettings) {}
        fn clear(&mut self) {}
    }

    /// A simulator whose running state the test sets.
    fn fake(name: &'static str, running: bool) -> (Box<Sim>, watch::Sender<bool>) {
        let (send, running) = watch::channel(running);
        let sim = Box::new(Sim {
            name,
            id: name,
            game: Game::fake(),
            running,
            process: watch::channel(Program::default()).1,
            track_data: Arc::new(Mutex::new(TrackData::new(name.into()))),
            // Not the test's sender, so the test can close the channel
            _watcher: Err(watch::channel(false).0),
            retrying: None,
            was_running: (false, false),
            simulator: Fake,
        });
        (sim, send)
    }

    async fn next(active: &mut ActiveSimulator) -> Option<&'static str> {
        timeout(Duration::from_secs(1), active.changed())
            .await
            .expect("no change")
            .map(|sim| sim.name())
    }

    async fn no_change(active: &mut ActiveSimulator) {
        assert!(
            timeout(Duration::from_millis(50), active.changed())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn keeps_the_current_simulator_while_it_runs() {
        let (a, a_running) = fake("a", false);
        let (b, b_running) = fake("b", true);
        let mut active = ActiveSimulator::new(vec![a, b], None);
        assert_eq!(active.current_mut().map(|sim| sim.name()), Some("b"));

        // Another starting doesn't take over
        a_running.send(true).unwrap();
        no_change(&mut active).await;

        // Until the current one stops
        b_running.send(false).unwrap();
        assert_eq!(next(&mut active).await, Some("a"));

        b_running.send(true).unwrap();
        no_change(&mut active).await;

        a_running.send(false).unwrap();
        assert_eq!(next(&mut active).await, Some("b"));

        b_running.send(false).unwrap();
        assert_eq!(next(&mut active).await, None);
    }

    #[tokio::test]
    async fn ignores_simulators_that_cant_be_followed() {
        let (a, a_running) = fake("a", false);
        let (b, b_running) = fake("b", false);
        let mut active = ActiveSimulator::new(vec![a, b], None);
        drop(a_running);
        no_change(&mut active).await;

        b_running.send(true).unwrap();
        assert_eq!(next(&mut active).await, Some("b"));
    }

    #[tokio::test]
    async fn waits_when_all_watcher_channels_are_closed() {
        let (sim, running) = fake("a", false);
        drop(running);
        let mut active = ActiveSimulator::new(vec![sim], None);
        no_change(&mut active).await;
    }

    #[test]
    fn reports_each_start_once() {
        let (mut sim, steam) = fake("a", false);
        assert!(!sim.started());
        steam.send(true).unwrap();
        assert!(sim.started());
        assert!(!sim.started());
        steam.send(false).unwrap();
        assert!(!sim.started());
        steam.send(true).unwrap();
        assert!(sim.started());

        // The process starting while Steam still reports the game running
        let (process, receiver) = watch::channel(Program::default());
        sim.process = receiver;
        assert!(!sim.started());
        process.send_modify(|program| program.running = true);
        assert!(sim.started());
        assert!(!sim.started());
    }

    #[tokio::test]
    async fn follows_a_game_running_without_steam() {
        let (mut sim, _steam) = fake("a", false);
        let (process, receiver) = watch::channel(Program::default());
        sim.process = receiver;
        let mut active = ActiveSimulator::new(vec![sim], None);
        assert!(active.current().is_none());

        process.send_modify(|program| program.running = true);
        assert_eq!(next(&mut active).await, Some("a"));
        assert!(active.current().is_some_and(|sim| sim.is_running()));

        process.send_modify(|program| program.running = false);
        assert_eq!(next(&mut active).await, None);

        // The watcher stopping while the game runs doesn't leave it running forever
        process.send_modify(|program| program.running = true);
        assert_eq!(next(&mut active).await, Some("a"));
        drop(process);
        assert_eq!(next(&mut active).await, None);
    }

    #[tokio::test]
    async fn either_steam_or_the_process_keeps_a_game_running() {
        let (mut sim, steam) = fake("a", true);
        let (process, receiver) = watch::channel(Program {
            running: true,
            exe: None,
        });
        sim.process = receiver;
        let mut active = ActiveSimulator::new(vec![sim], None);

        // Steam lags behind the process exiting
        process.send_modify(|program| program.running = false);
        no_change(&mut active).await;
        steam.send(false).unwrap();
        assert_eq!(next(&mut active).await, None);

        // The process closing its channel leaves Steam's to follow
        drop(process);
        steam.send(true).unwrap();
        assert_eq!(next(&mut active).await, Some("a"));
    }

    struct Named;

    impl Simulator for Named {
        fn database(&mut self, _: bool) -> Option<&Pool> {
            None
        }
        fn apply(&mut self, _: &SimulatorSettings) {}
        fn clear(&mut self) {}
    }

    /// A game Steam doesn't distribute, whose folder isn't looked for.
    impl SimulatorInfo for Named {
        const NAME: &'static str = "Named";
        const TRACK_DATA_ID: &'static str = "named";
        const APP_ID: Option<u32> = None;
        const EXECUTABLES: &'static [&'static str] = &["Named.exe"];
        const INSTALL_DIR: Option<fn() -> Option<PathBuf>> = None;
    }

    #[test]
    fn follows_a_game_steam_doesnt_distribute_by_its_process() {
        let (process, receiver) = watch::channel(Program::default());
        let game = Game::new::<Named>(receiver);
        // Steam isn't asked (outside Windows it would say running)
        assert!(!game.is_running());
        assert_eq!(game.install_dir(), None);

        let mut sim: Box<Sim> = Box::new(Sim::new(Named, game.clone()));
        assert!(sim.install_dir().is_none());
        assert!(!sim.is_running());
        poll_retry(&mut sim, true);
        assert!(sim.retrying.is_none(), "followed through Steam");

        process.send_replace(Program {
            running: true,
            exe: Some(PathBuf::from("Named.exe")),
        });
        assert!(game.is_running());
        assert!(sim.is_running());
        assert!(sim.started());
        // Where it runs from isn't taken for its folder
        assert_eq!(game.install_dir(), None);
    }

    struct Located;

    impl Simulator for Located {
        fn database(&mut self, _: bool) -> Option<&Pool> {
            None
        }
        fn apply(&mut self, _: &SimulatorSettings) {}
        fn clear(&mut self) {}
    }

    fn located_dir() -> Option<PathBuf> {
        Some(PathBuf::from("installed"))
    }

    /// A game found its own way.
    impl SimulatorInfo for Located {
        const NAME: &'static str = "Located";
        const TRACK_DATA_ID: &'static str = "located";
        const APP_ID: Option<u32> = None;
        const EXECUTABLES: &'static [&'static str] = &["Located.exe"];
        const INSTALL_DIR: Option<fn() -> Option<PathBuf>> = Some(located_dir);
    }

    #[tokio::test]
    async fn install_dir_is_where_the_simulator_finds_it() {
        let (process, receiver) = watch::channel(Program::default());
        let game = Game::new::<Located>(receiver);
        assert_eq!(game.install_dir(), located_dir());

        // Even a live process elsewhere doesn't change it
        process.send_replace(Program {
            running: true,
            exe: Some(PathBuf::from("elsewhere").join("Located.exe")),
        });
        assert_eq!(game.install_dir(), located_dir());

        // Looked for in the background
        assert!(Sim::new(Located, game).install_dir().is_some());
    }

    #[test]
    fn bundled_plugin_replaces_older_versions_and_other_builds() {
        let version = |patch, build: Option<&str>| Version {
            major: 0,
            minor: 1,
            patch,
            build: build.map(str::to_owned),
        };

        assert!(version(1, None).replaces(&version(0, None)));
        assert!(!version(0, None).replaces(&version(1, None)));
        assert!(!version(0, None).replaces(&version(0, None)));
        assert!(!version(0, Some("abc1234")).replaces(&version(0, Some("abc1234"))));
        assert!(version(0, Some("def5678")).replaces(&version(0, Some("abc1234"))));
        assert!(version(0, Some("abc1234")).replaces(&version(0, None)));
        assert!(version(0, None).replaces(&version(0, Some("abc1234"))));
        // A newer number wins whatever the build
        assert!(!version(0, Some("def5678")).replaces(&version(1, Some("abc1234"))));
    }

    #[test]
    fn only_same_version_plugins_with_other_code_are_unexpected() {
        let version = |patch| {
            Some(Some(Version {
                major: 0,
                minor: 1,
                patch,
                build: None,
            }))
        };
        let status = |installed, bundled, same_as_bundled| PluginStatus {
            installed,
            enabled: true,
            bundled,
            same_as_bundled,
        };

        assert!(status(version(0), version(0), Some(false)).unexpected_code());
        assert!(!status(version(0), version(0), Some(true)).unexpected_code());
        assert!(!status(version(0), version(0), None).unexpected_code());
        // Another version is expected to be other code
        assert!(!status(version(0), version(1), Some(false)).unexpected_code());
        assert!(!status(None, version(0), None).unexpected_code());
        // Neither says its version
        assert!(!status(Some(None), Some(None), Some(false)).unexpected_code());
    }

    #[test]
    fn only_plugins_the_apps_copy_replaces_are_outdated() {
        let version = |patch| {
            Some(Some(Version {
                major: 0,
                minor: 1,
                patch,
                build: None,
            }))
        };
        let status = |installed, bundled| PluginStatus {
            installed,
            enabled: true,
            bundled,
            same_as_bundled: None,
        };

        assert!(status(version(0), version(1)).outdated());
        assert!(!status(version(1), version(1)).outdated());
        assert!(!status(version(2), version(1)).outdated());
        // Its version, but other code
        let other_code = PluginStatus {
            same_as_bundled: Some(false),
            ..status(version(1), version(1))
        };
        assert!(other_code.outdated());
        // Another version is expected to be other code: only the version tells
        let newer = PluginStatus {
            same_as_bundled: Some(false),
            ..status(version(2), version(1))
        };
        assert!(!newer.outdated());
        // Too old to say its version
        assert!(status(Some(None), version(1)).outdated());
        // The app's own copy, whatever its version reads as
        let same = PluginStatus {
            same_as_bundled: Some(true),
            ..status(Some(None), version(1))
        };
        assert!(!same.outdated());
        // Nothing to tell it by
        assert!(!status(version(0), None).outdated());
        assert!(!status(version(0), Some(None)).outdated());
        assert!(!status(None, version(1)).outdated());
    }
}
