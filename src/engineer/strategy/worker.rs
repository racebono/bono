//! The strategy engine's one background thread. The derived thread sends it laps, stops, the live
//! state and wake-ups; it refits the calibration as new rows arrive (see [`REFIT_EVERY`]) and, in
//! races, re-roots the search on each wake-up and refines it a small batch at a time until the
//! next message, publishing both snapshots behind short locks. The pit menu and the new tyres
//! left are read here too, so their HTTP calls never run on the UI thread.
//!
//! Between batches it drains every message waiting, so a burst of wake-ups re-roots once, on the
//! newest live state, and an analyst's query is answered before the next batch.

use super::{
    Compound, Move, RivalPit, TyreFit, TyreInventory, WakeEvent,
    calibration::{
        CalibrationSnapshot, FitContext, FittedCalibration, LapDigest, LapPool, LapRow,
        PitStopRecord,
    },
    math::{KeyedRng, RngPurpose},
    orders::DriverStrategyOrders,
    priors::ShippedPriors,
    search::{CustomPlan, CustomPlanResult, SearchConfig, SearchSession, StrategySnapshot},
    simulator::{OtherClassModel, RaceState, same_name},
};
use crate::{
    engineer::{
        proactive::ProactiveThresholds, tool::derived::fuel_save::FuelSaveProfile,
        weather::live::WeatherNow,
    },
    sim::pit::{CornerMenu, PitMenu, PitService},
};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, TryRecvError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// A search publishes its first snapshot once it has run this many races, then again every this
/// many more, and when it reaches `max_races`. 64 paired races already separate moves a few
/// tenths of a second apart, and take about 1.2 to 2 s in release with 20 to 36 moves (estimated
/// from the measured 18 to 31 ms a race), where 256 would leave the analyst on the last root's
/// plans for 5 to 8 s after each wake-up. Ranking for a snapshot costs about 0.1 s at 16k races,
/// a small share of the 64 races between two
pub(super) const PUBLISH_RACES: usize = 64;
/// A root stops refining before `max_races` once a snapshot of at least this many races shows a
/// settled call (see [`settled`]). A root may settle between two of the analyst's ticks, so its
/// flip tracker takes one snapshot of this many races as enough for a flip to hold
pub(crate) const SETTLE_RACES: usize = 512;
/// How long [`Handle::score_custom_plan`] waits for its answer, over the worst case in release: a
/// pit-menu read and a read of the new tyres left under way (LMU's three requests, each of whose
/// four steps may take 750 ms when LMU hangs, though a refused connection fails at once), the
/// batch under way (under 0.5 s), the races up to [`PUBLISH_RACES`] after a re-root (about 2 s)
/// and the query itself (about 1 s)
const QUERY_TIMEOUT: Duration = Duration::from_secs(13);
/// Rivals' laps refit the calibration at most this often: every car's lap would refit it a few
/// times a second in a full field. Our own laps, any stop, a new session, new compounds and our
/// damage refit it at once. A choice: the pace of the field moves little within a few seconds
const REFIT_EVERY: Duration = Duration::from_secs(5);

/// Another active racing class's live root and standings metadata sent from the derived thread
#[derive(Clone, Debug)]
pub struct OtherClassRoot {
    pub class: String,
    pub root: RaceState,
    pub compounds: Vec<Compound>,
    pub estimated_lap_time_s: Option<f64>,
}

/// The session as the derived thread sees it now. Task 9 fills it from the derived tables, so the
/// worker never reads SQLite
#[derive(Clone, Debug)]
pub struct LiveState {
    /// What the calibration fits for: the session (its `session_type` tells a race from practice,
    /// qualifying or warmup), track, our class, `cars_now` and the rest. Its `compounds` is
    /// replaced by the ones the worker finds we can fit
    pub fit: FitContext,
    /// The compounds our class runs in the standings now, for when the pit menu can't be read
    pub standings_compounds: Vec<Compound>,
    /// Each of our tyres' tread left (%), FL FR RL RR, for the calibration's tyre life
    pub our_wear_left_pct: [Option<f64>; 4],
    /// The weather now, with the forecast and model the search's races run on
    pub weather: Option<WeatherNow>,
    /// The search's root in a race: every car of our class at the end of its lap in progress.
    /// `None` outside races. Our `damage_residual_s` and `burn_per_lap` in it are replaced by the
    /// fit's
    pub race: Option<RaceState>,
    /// Every other active racing class's root in a race; empty outside races or in single-class
    pub other_races: Vec<OtherClassRoot>,
    /// Completed pit stops of our car so far this session (1-based current stint = `our_pit_stops + 1`)
    pub our_pit_stops: u32,
    /// 1-based race lap on which our current stint started (`1` for stint 1 / restart;
    /// populated from `stints.start_lap` when live).
    pub our_stint_start_lap: u32,
    /// Whether our car was in the pit lane when this live state was captured
    pub our_in_pit_lane: bool,
    /// Our car's live primary fuel (L) or virtual energy (%) level at this live state
    pub our_live_level: f64,
    /// Fractional progress through our current lap (`0.0..=1.0`) at this live state
    pub our_lap_fraction: f64,
    /// Session time (s), stamped on the strategy snapshots
    pub at_s: f64,
}

/// What the worker is sent. Task 9's derived thread sends the rows as they're written, and the
/// live state with the wake-ups it detected on the same tick
#[derive(Debug)]
pub enum WorkerMsg {
    /// Laps of any car and session written to `lap_stats` since the last message
    Laps(Vec<LapRow>),
    /// Pit stops completed since
    Stops(Vec<PitStopRecord>),
    /// A saved recording's laps and stops (same-weekend earlier sessions or local history)
    Digest(LapDigest),
    /// Target directory and recording stem for persisting this weekend's digest off the UI thread
    SetDigestTarget {
        dir: std::path::PathBuf,
        stem: String,
    },
    /// The session now, with what changed since the last: each wake-up re-roots the search on
    /// this state (or a newer one in the same burst). Only the newest state of a burst counts;
    /// its wake-ups are coalesced (see [`priority`]). Empty `wakes` only update the state, but
    /// the first race state with weather starts a search
    Live {
        state: Box<LiveState>,
        wakes: Vec<WakeEvent>,
    },
    /// The pit menu didn't take a stop the analyst called: it's read again for the compounds we
    /// can fit, and the search re-rooted
    PitMenuChanged,
    /// Driver strategy orders changed in `published.orders` (`adjust_strategy`): wakes the worker
    /// to sync from `published.orders`, refit calibration if `ignore_damage_pace_loss` changed,
    /// and re-root the search immediately.
    OrdersChanged,
    /// Updated per-lap lift-and-coast physics profile from the derived thread.
    FuelProfile(FuelSaveProfile),
    /// Adopts (`true`) or clears (`false`) engine-initiated (`Auto`) fuel saving in `plans`.
    SetAutoSaveAdopted(bool),
    /// An analyst's query, answered on `reply` against the current search (or with the rule its
    /// stop breaks); dropped unanswered when there's no race search
    CustomPlan {
        plan: CustomPlan,
        reply: oneshot::Sender<Result<CustomPlanResult, String>>,
    },
    Shutdown,
}

/// Live race context passed atomically into [`Handle::modify_orders`] alongside the orders.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveOrderContext {
    pub current_stint: u32,
    pub current_lap: u32,
    pub stint_start_lap: u32,
    pub lap_fraction: f64,
    pub live_damage: (u32, bool),
}

struct OrdersState {
    orders: DriverStrategyOrders,
    current_stint: u32,
    current_lap: u32,
    stint_start_lap: u32,
    lap_fraction: f64,
    live_damage: (u32, bool),
}

impl Default for OrdersState {
    fn default() -> Self {
        Self {
            orders: DriverStrategyOrders::default(),
            current_stint: 1,
            current_lap: 1,
            stint_start_lap: 1,
            lap_fraction: 0.0,
            live_damage: (0, false),
        }
    }
}

/// The latest snapshots, each locked only to put a new one in or clone it out
#[derive(Default)]
struct Published {
    calibration: Mutex<Option<CalibrationSnapshot>>,
    strategy: Mutex<Option<StrategySnapshot>>,
    fuel_plan: Mutex<Option<super::fuel_plan::FuelPlan>>,
    orders: Mutex<OrdersState>,
    /// True while engine-initiated (`Auto`) fuel saving has been adopted into `plans[0]`.
    auto_save_adopted: AtomicBool,
    /// Bumped whenever `calibration`, `strategy`, or `orders` is updated, so readers can tell without cloning.
    version: AtomicU64,
}

/// The worker, for the derived thread and the tool. Dropping it ends the worker
pub struct Handle {
    send: mpsc::Sender<WorkerMsg>,
    published: Arc<Published>,
    thread: Option<JoinHandle<()>>,
}

/// Starts the worker on its own thread, reading the pit menu through `pit_service` when there's
/// one
pub fn spawn(pit_service: Option<Arc<dyn PitService>>, config: SearchConfig) -> Handle {
    let (send, recv) = mpsc::channel();
    let published = Arc::new(Published::default());
    let worker = Worker::new(pit_service, config, published.clone());
    let thread = std::thread::Builder::new()
        .name("bono-strategy".into())
        .spawn(move || {
            lower_priority();
            worker.run(&recv);
        });
    let thread = match thread {
        Ok(thread) => Some(thread),
        Err(e) => {
            log::warn!("The strategy engine didn't start: {e}");
            None
        }
    };
    Handle {
        send,
        published,
        thread,
    }
}

impl Handle {
    /// Queues `msg` without waiting
    pub fn send(&self, msg: WorkerMsg) {
        if self.send.send(msg).is_err() {
            log::debug!("The strategy engine isn't running: a message to it was dropped");
        }
    }

    pub fn calibration(&self) -> Option<CalibrationSnapshot> {
        lock(&self.published.calibration).clone()
    }

    /// `None` outside races, and until a race's first search has run [`PUBLISH_RACES`] races
    pub fn strategy(&self) -> Option<StrategySnapshot> {
        lock(&self.published.strategy).clone()
    }

    /// Unified strategy-owned fuel plan published alongside [`Self::strategy`].
    pub fn fuel_plan(&self) -> Option<super::fuel_plan::FuelPlan> {
        lock(&self.published.fuel_plan).clone()
    }

    /// Monotonic counter incremented whenever `calibration`, `strategy`, or `orders` changes.
    pub fn version(&self) -> u64 {
        self.published.version.load(Ordering::Acquire)
    }

    /// Atomically reads, validates, mutates, and publishes driver strategy orders alongside the
    /// live stint/lap/damage context. Edits a clone first so any validation error leaves shared
    /// state untouched, then wakes the worker with a unit [`WorkerMsg::OrdersChanged`] so stale
    /// snapshots can never overwrite newer pit-stop, crash, or session-reset clears.
    pub fn modify_orders<R>(
        &self,
        f: impl FnOnce(&mut DriverStrategyOrders, LiveOrderContext) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        let out = {
            let mut state = lock(&self.published.orders);
            let ctx = LiveOrderContext {
                current_stint: state.current_stint,
                current_lap: state.current_lap,
                stint_start_lap: state.stint_start_lap,
                lap_fraction: state.lap_fraction,
                live_damage: state.live_damage,
            };
            let mut next = state.orders.clone();
            let out = f(&mut next, ctx)?;
            state.orders = next;
            out
        };
        self.published.version.fetch_add(1, Ordering::Release);
        self.send(WorkerMsg::OrdersChanged);
        Ok(out)
    }

    /// Returns the currently active driver strategy orders.
    pub fn orders(&self) -> DriverStrategyOrders {
        lock(&self.published.orders).orders.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_strategy_and_stint_for_test(&self, stint: u32, snap: StrategySnapshot) {
        lock(&self.published.orders).current_stint = stint;
        *lock(&self.published.strategy) = Some(snap);
    }

    /// Returns the currently active driver strategy orders alongside our 1-based stint number
    /// and drive-through-safe 1-based stint start lap.
    pub fn orders_with_stint_start(&self) -> (DriverStrategyOrders, u32, u32) {
        let state = lock(&self.published.orders);
        (
            state.orders.clone(),
            state.current_stint,
            state.stint_start_lap,
        )
    }

    /// Returns the currently active driver strategy orders alongside our 1-based stint number.
    pub fn orders_with_stint(&self) -> (DriverStrategyOrders, u32) {
        let state = lock(&self.published.orders);
        (state.orders.clone(), state.current_stint)
    }

    /// True while a save (Bono's own, or an accepted plan) is adopted into the active plans.
    pub fn auto_save_adopted(&self) -> bool {
        self.published.auto_save_adopted.load(Ordering::Acquire)
    }

    /// True when fuel saving is currently active for our car (either via adopted auto-save or an
    /// explicit driver `TargetBurn` / `SavePct` order active on the current lap).
    pub fn fuel_saving_active(&self) -> bool {
        if self.auto_save_adopted() {
            return true;
        }
        let is_final = lock(&self.published.strategy)
            .as_ref()
            .and_then(|s| s.plans.iter().find(|p| p.r#move.stays_out()))
            .is_some_and(super::fuel_tracker::plan_reaches_flag);
        let state = lock(&self.published.orders);
        let stint_lap = state
            .current_lap
            .saturating_sub(state.stint_start_lap.max(1))
            .saturating_add(1);
        matches!(
            state
                .orders
                .resolve_target_at(state.current_stint, state.current_lap, stint_lap, is_final)
                .1,
            super::orders::StintFuelTarget::TargetBurn(_)
                | super::orders::StintFuelTarget::SavePct(_)
        )
    }

    /// Scores `plan` against the current race search, waiting up to [`QUERY_TIMEOUT`] without
    /// holding a thread, or says which rule of our tyres left its stop breaks. `None` without a
    /// race search, when the worker has stopped, or when the answer takes longer
    pub async fn score_custom_plan(
        &self,
        plan: CustomPlan,
    ) -> Option<Result<CustomPlanResult, String>> {
        let (reply, answer) = oneshot::channel();
        self.send.send(WorkerMsg::CustomPlan { plan, reply }).ok()?;
        tokio::time::timeout(QUERY_TIMEOUT, answer).await.ok()?.ok()
    }
}

impl Drop for Handle {
    /// Ends the worker and waits for it: at most the step under way, which can be a pit-menu read
    /// and a read of the new tyres left (about 9 s at worst, when LMU hangs), a batch, and
    /// persisting the session digest to disk. So drop it off the UI thread, as the engineer drops
    /// its tools
    fn drop(&mut self) {
        let _ = self.send.send(WorkerMsg::Shutdown);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::warn!("The strategy engine's thread panicked");
        }
    }
}

/// The messages drained between two batches, coalesced
#[derive(Default)]
struct Inbox {
    /// The live state is the first of a new or restarted session
    started: bool,
    /// Laps, stops or a digest arrived (already in the pool)
    new_rows: bool,
    /// Stops or a digest arrived: they refit at once
    new_stops: bool,
    /// A materially new or updated live `WorkerMsg::Stops` record arrived for our active class
    new_class_stops: bool,
    /// Classes with materially changed live `WorkerMsg::Stops` records in this burst (checked
    /// against `self.live` in `step` when `Stops` precedes the first `Live`)
    changed_stop_classes: Vec<String>,
    /// We finished a lap: it refits at once, whatever else the burst kept as its wake-up
    our_lap: bool,
    /// The newest live state
    live: Option<LiveState>,
    /// The highest-priority wake-up (see [`priority`]), the newest of equals
    wake: Option<WakeEvent>,
    /// Every rival's pit-state change, in order
    rival_pits: Vec<(i64, RivalPit)>,
    /// Our stop finished, the session's phase changed, or the pit menu didn't take a stop, so the
    /// pit menu and the new tyres left are read again
    read_menu: bool,
    /// Our pit stop finished on this burst (auto-clears stint-scoped orders)
    our_stop_finished: bool,
    /// Driver strategy orders updated by `adjust_strategy` in `published.orders`
    orders_changed: bool,
    /// Updated LiCo physics profile from the derived thread
    fuel_profile: Option<FuelSaveProfile>,
    /// Engine-initiated (`Auto`) fuel-saving adoption state change
    auto_save_adopted: Option<bool>,
    queries: Vec<(
        CustomPlan,
        oneshot::Sender<Result<CustomPlanResult, String>>,
    )>,
    shutdown: bool,
}

/// One root's search
struct Search {
    session: SearchSession,
    /// What re-rooted it, and the session time of its root
    wake: WakeEvent,
    at_s: f64,
    /// Completed pit stops and pit-lane flag of our car at its root
    our_pit_stops: u32,
    our_in_pit_lane: bool,
    our_live_level: f64,
    our_lap_fraction: f64,
    /// The rivals whose stop was requested at its root: the simulator stops them there in every
    /// race, so its stop share for them says nothing about the stop's surprise
    requested: Vec<i64>,
    /// Races in the last snapshot published from it
    published_races: usize,
    /// When it was rooted, for the log
    started: Instant,
    /// It settled (see [`settled`]) or reached `max_races`: it runs no more races
    done: bool,
}

/// Cached other-class fit, refreshed lazily in [`Worker::reroot`] when that class's rows or
/// compounds change (throttled by [`REFIT_EVERY`] for routine lap updates)
struct CachedOtherFit {
    cal: Arc<FittedCalibration>,
    compounds: Vec<Compound>,
    version: u64,
    estimated_lap_time_s: Option<f64>,
    fitted_at: Instant,
}

struct Worker {
    pit: Option<Arc<dyn PitService>>,
    config: SearchConfig,
    published: Arc<Published>,
    pool: LapPool,
    /// The compounds seen on laps, with the class that ran them, for when the pit menu can't be
    /// read
    lap_compounds: Vec<(String, Compound)>,
    /// Per-class row counters bumped on incoming laps/stops so other-class fits refresh lazily
    class_versions: BTreeMap<String, u64>,
    /// Monotonic counter bumped on incoming digests (which may span multiple classes)
    digest_version: u64,
    /// Cached other-class fits keyed by class name, cleared on session change
    other_fitted: BTreeMap<String, CachedOtherFit>,
    live: Option<LiveState>,
    /// The pit menu as last read in this session (see [`Worker::read_pit`]); `None` when it
    /// couldn't be read
    menu: Option<PitMenu>,
    /// The new dry tyres left of the weekend's allocation (see [`Worker::read_pit`]); `None`
    /// when unknown or unlimited
    new_tyres_left: Option<u32>,
    /// Our laps completed at the last live state, to read the pit menu and the new tyres left on
    /// each lap
    our_laps: Option<i64>,
    /// The last fit, and the compounds it was given, which the search mounts
    fitted: Option<Arc<FittedCalibration>>,
    fitted_compounds: Vec<Compound>,
    search: Option<Search>,
    /// The leading move of the last strategy published this session, with its `held_for`
    prev_best: Option<(Move, u32)>,
    /// Each rival's stop surprise for the stop under way (see [`Worker::note_rival_pit`])
    stop_probs: BTreeMap<i64, f64>,
    /// A step panicked: the next ones only take messages in, until new rows or a new session
    /// may have changed what panicked
    stalled: bool,
    /// Rows came that the last fit didn't have
    unfitted: bool,
    /// When the last fit ran
    fitted_at: Option<Instant>,
    /// Directory and stem for persisting this weekend's digest off the UI thread
    digest_target: Option<(std::path::PathBuf, String)>,
    /// New live laps or stops arrived since the last digest save
    digest_dirty: bool,
    /// Active pilot strategy orders
    orders: DriverStrategyOrders,
    /// Our 1-based race stint index (`our_pit_stops + 1`)
    our_stint: u32,
    /// 1-based race lap on which our current stint started
    our_stint_start_lap: u32,
    /// True after `stint_advanced` fell back to `live_lap` while waiting for the new `stints` row
    /// after S/F; cleared once that row arrives so a later drive-through cannot advance the start.
    stint_start_provisional: bool,
    /// Last raw `live.our_stint_start_lap` observed from `stints`, so a real pit stop after an
    /// earlier drive-through does not mistake the drive-through's `stints.start_lap` for the new
    /// stint's start lap.
    last_live_stint_start: u32,
    /// Latest per-lap lift-and-coast physics profile from the derived thread
    fuel_profile: Option<FuelSaveProfile>,
    /// True once engine-initiated (`Auto`) saving has been adopted into `plans`
    auto_save_adopted: bool,
    /// Last root's best unadopted advisory saving move and its `held_for` count
    prev_advisory: Option<(Move, u32)>,
}

impl Worker {
    fn new(
        pit: Option<Arc<dyn PitService>>,
        config: SearchConfig,
        published: Arc<Published>,
    ) -> Self {
        Self {
            pit,
            config,
            published,
            pool: LapPool::new(),
            lap_compounds: Vec::new(),
            class_versions: BTreeMap::new(),
            digest_version: 0,
            other_fitted: BTreeMap::new(),
            live: None,
            menu: None,
            new_tyres_left: None,
            our_laps: None,
            fitted: None,
            fitted_compounds: Vec::new(),
            search: None,
            prev_best: None,
            stop_probs: BTreeMap::new(),
            stalled: false,
            unfitted: false,
            fitted_at: None,
            digest_target: None,
            digest_dirty: false,
            orders: DriverStrategyOrders::default(),
            our_stint: 1,
            our_stint_start_lap: 1,
            stint_start_provisional: false,
            last_live_stint_start: 1,
            fuel_profile: None,
            auto_save_adopted: false,
            prev_advisory: None,
        }
    }

    fn persist_digest(&mut self) {
        if !self.digest_dirty {
            return;
        }
        let Some((dir, stem)) = &self.digest_target else {
            return;
        };
        let digest = self.pool.weekend_digest(stem.clone());
        if !digest.laps.is_empty()
            && let Err(e) = super::digest::save(dir, stem, &digest)
        {
            log::debug!("Failed to save strategy digest: {e:#}");
        }
        self.digest_dirty = false;
    }

    /// Takes the messages waiting, a step's worth at a time, until shut down. While there's
    /// nothing to refine it waits for a message without using the processor.
    ///
    /// A panic in a step (the fit or the search on some state nobody foresaw) is caught and logged:
    /// the search it was on is dropped and the published snapshots stay. The steps after only take
    /// messages in until new rows or a new session arrive, so the same panic doesn't repeat on
    /// every message. Queries get no answer meanwhile, so their callers get `None` at once
    fn run(mut self, recv: &mpsc::Receiver<WorkerMsg>) {
        loop {
            let first = if self.refining() {
                match recv.try_recv() {
                    Ok(msg) => Some(msg),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        self.persist_digest();
                        return;
                    }
                }
            } else {
                match recv.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => {
                        self.persist_digest();
                        return;
                    }
                }
            };
            let mut inbox = Inbox::default();
            for msg in first.into_iter().chain(recv.try_iter()) {
                self.take(msg, &mut inbox);
            }
            if inbox.shutdown {
                self.persist_digest();
                return;
            }
            if catch_unwind(AssertUnwindSafe(|| self.step(inbox))).is_err() {
                log::error!("The strategy engine panicked; it waits for new laps or a new session");
                self.search = None;
                self.stalled = true;
            }
        }
    }

    /// Whether the search has races left to run
    fn refining(&self) -> bool {
        (self.search.as_ref()).is_some_and(|s| !s.done)
    }

    /// Adds `msg` to `inbox`, rows straight into the pool
    fn take(&mut self, msg: WorkerMsg, inbox: &mut Inbox) {
        match msg {
            WorkerMsg::Laps(rows) => {
                if !rows.is_empty() {
                    self.digest_dirty = true;
                }
                for row in rows {
                    self.note_compound(&row);
                    *self.class_versions.entry(row.class.clone()).or_default() += 1;
                    self.pool.push_lap(row);
                }
                inbox.new_rows = true;
            }
            WorkerMsg::Stops(stops) => {
                if !stops.is_empty() {
                    self.digest_dirty = true;
                }
                let active_class = inbox
                    .live
                    .as_ref()
                    .or(self.live.as_ref())
                    .map(|l| l.fit.class.as_str());
                for stop in stops {
                    let class = stop.class.clone();
                    *self.class_versions.entry(class.clone()).or_default() += 1;
                    if self.pool.push_stop(stop) {
                        if active_class == Some(class.as_str()) {
                            inbox.new_class_stops = true;
                        }
                        if !inbox.changed_stop_classes.contains(&class) {
                            inbox.changed_stop_classes.push(class);
                        }
                    }
                }
                inbox.new_rows = true;
                inbox.new_stops = true;
            }
            WorkerMsg::Digest(digest) => {
                for row in &digest.laps {
                    self.note_compound(row);
                }
                self.digest_version += 1;
                self.pool.ingest_digest(digest);
                inbox.new_rows = true;
                inbox.new_stops = true;
            }
            WorkerMsg::Live { state, wakes } => {
                match inbox.live.as_ref().or(self.live.as_ref()) {
                    None => inbox.started = true,
                    // A restarted race keeps its session, but its clock goes back (the recorder
                    // starts a new epoch past the same 1 s). All the burst held before is the old
                    // race's, except the rows, already in the pool, and the queries to answer
                    Some(prev)
                        if prev.fit.session != state.fit.session
                            || state.at_s < prev.at_s - 1.0 =>
                    {
                        *inbox = Inbox {
                            started: true,
                            new_rows: inbox.new_rows,
                            new_stops: inbox.new_stops,
                            queries: std::mem::take(&mut inbox.queries),
                            shutdown: inbox.shutdown,
                            ..Inbox::default()
                        };
                    }
                    Some(_) => {}
                }
                inbox.live = Some(*state);
                for wake in wakes {
                    match wake {
                        WakeEvent::RivalPitStateChanged { vehicle_id, pit } => {
                            inbox.rival_pits.push((vehicle_id, pit));
                        }
                        WakeEvent::OurStopFinished => {
                            inbox.read_menu = true;
                            inbox.our_stop_finished = true;
                        }
                        WakeEvent::PhaseChanged => {
                            inbox.read_menu = true;
                        }
                        WakeEvent::LapFinished => inbox.our_lap = true,
                        _ => {}
                    }
                    let kept = inbox.wake.as_ref();
                    if kept.is_none_or(|kept| priority(&wake) >= priority(kept)) {
                        inbox.wake = Some(wake);
                    }
                }
            }
            WorkerMsg::PitMenuChanged => {
                inbox.read_menu = true;
                let wake = WakeEvent::PitMenuChanged;
                if (inbox.wake.as_ref()).is_none_or(|kept| priority(&wake) >= priority(kept)) {
                    inbox.wake = Some(wake);
                }
            }
            WorkerMsg::OrdersChanged => {
                inbox.orders_changed = true;
            }
            WorkerMsg::FuelProfile(profile) => {
                inbox.fuel_profile = Some(profile);
            }
            WorkerMsg::SetAutoSaveAdopted(adopted) => {
                inbox.auto_save_adopted = Some(adopted);
            }
            WorkerMsg::CustomPlan { plan, reply } => inbox.queries.push((plan, reply)),
            WorkerMsg::SetDigestTarget { dir, stem } => {
                self.digest_target = Some((dir, stem));
            }
            WorkerMsg::Shutdown => inbox.shutdown = true,
        }
    }

    fn note_compound(&mut self, row: &LapRow) {
        // A nameless compound is none the menu could fit
        let Some(compound) = (row.front_compound.as_ref()).filter(|c| !c.name.is_empty()) else {
            return;
        };
        let known = (self.lap_compounds.iter())
            .any(|(class, c)| *class == row.class && same_name(c, compound));
        if !known {
            self.lap_compounds
                .push((row.class.clone(), compound.clone()));
        }
    }

    /// One step on the messages drained: a new or restarted session starts afresh; the pit menu and
    /// the new tyres left are read when they may have changed (see [`Worker::read_pit`]); new rows refit
    /// the calibration (rivals' laps at most every [`REFIT_EVERY`]), as do our damage and new
    /// compounds; rivals' pit-state changes are read on the search before it re-roots; a wake-up
    /// re-roots it, as does a live state while there's no search, or a read that changed what our
    /// stops can fit; then the queries are answered and the search refined by a batch
    fn step(&mut self, mut inbox: Inbox) {
        let started = inbox.started;
        if started {
            if self.live.is_some() {
                self.persist_digest();
            }
            self.search = None;
            self.prev_best = None;
            self.stop_probs.clear();
            self.other_fitted.clear();
            self.orders = DriverStrategyOrders::default();
            self.our_stint = 1;
            self.our_stint_start_lap = 1;
            self.stint_start_provisional = false;
            self.last_live_stint_start = 1;
            self.fuel_profile = None;
            self.auto_save_adopted = false;
            self.prev_advisory = None;
            self.published
                .auto_save_adopted
                .store(false, Ordering::Release);
            {
                let mut state = lock(&self.published.orders);
                state.orders = self.orders.clone();
                state.current_stint = 1;
                state.current_lap = 1;
                state.stint_start_lap = 1;
                state.lap_fraction = 0.0;
                state.live_damage = (0, false);
            }
            *lock(&self.published.strategy) = None;
            *lock(&self.published.fuel_plan) = None;
            self.published.version.fetch_add(1, Ordering::Release);
        }
        let mut orders_refit = false;
        let mut orders_reroot = false;
        if inbox.orders_changed && !started {
            let new_orders = lock(&self.published.orders).orders.clone();
            if new_orders != self.orders {
                let ignore_changed = self.orders.ignore_damage_pace_loss.is_some()
                    != new_orders.ignore_damage_pace_loss.is_some();
                self.orders = new_orders;
                orders_refit |= ignore_changed;
                orders_reroot = true;
            }
        }
        if let Some(profile) = inbox.fuel_profile.take() {
            let first_profile = self.fuel_profile.is_none();
            self.fuel_profile = Some(profile);
            if first_profile {
                orders_reroot = true;
            }
        }
        if let Some(adopted) = inbox.auto_save_adopted.take()
            && !started
            && self.auto_save_adopted != adopted
        {
            self.auto_save_adopted = adopted;
            self.published
                .auto_save_adopted
                .store(adopted, Ordering::Release);
            self.published.version.fetch_add(1, Ordering::Release);
            orders_reroot = true;
        }
        if started || inbox.new_rows {
            self.stalled = false;
        }
        let live_came = inbox.live.is_some();
        if let Some(live) = inbox.live.take() {
            // Drive stint numbering strictly from the sim's monotonic pit-stop counter so
            // `pit_stops` rising in the pit box followed by `OurStopFinished` at pit exit never
            // double-increments `our_stint` (and a drive-through penalty never bumps stint).
            // Mutate `published.orders` in place under its lock so concurrent `modify_orders`
            // edits are preserved and never resurrect cleared stint/crash orders.
            let next_stint = live.our_pit_stops.saturating_add(1);
            let live_lap = live
                .fit
                .cars
                .iter()
                .find(|c| c.is_player)
                .map(|c| (c.laps_completed.max(0) as u32).saturating_add(1))
                .or_else(|| {
                    live.race
                        .as_ref()
                        .and_then(|r| r.cars.iter().find(|c| c.is_us).map(|c| c.laps.max(1)))
                })
                .unwrap_or(1);
            let damage_now = live
                .fit
                .live_damage
                .as_ref()
                .map_or((0, false), |d| (d.body_severity, d.parts_detached));
            let stint_advanced = next_stint > self.our_stint;
            let prev_stint_start = self.our_stint_start_lap;
            let prev_live_start = self.last_live_stint_start;
            let next_stint_start_lap = if next_stint == 1 {
                self.stint_start_provisional = false;
                1
            } else if stint_advanced {
                // On box-after-S/F tracks, `stints` can open the out-lap row (`live == live_lap`)
                // a tick before `our_pit_stops` rises; on box-before-S/F tracks, `our_pit_stops`
                // rises while `live` still holds the prior stint's (or drive-through's) start lap.
                let joining_in_pit_before_sf = (started || self.live.is_none())
                    && live.our_in_pit_lane
                    && live.our_stint_start_lap < live_lap;
                let row_already_matches_stop = !joining_in_pit_before_sf
                    && (live.our_stint_start_lap > prev_stint_start.max(prev_live_start).max(1)
                        || (live.our_stint_start_lap == live_lap
                            && live_lap > prev_stint_start.max(1)));
                if row_already_matches_stop {
                    self.stint_start_provisional = false;
                    live.our_stint_start_lap
                } else {
                    self.stint_start_provisional = true;
                    live_lap.max(1)
                }
            } else if self.stint_start_provisional {
                if live.our_stint_start_lap > prev_stint_start
                    && live.our_stint_start_lap <= prev_stint_start.saturating_add(1)
                {
                    self.stint_start_provisional = false;
                    live.our_stint_start_lap
                } else {
                    if (live.our_stint_start_lap == prev_stint_start && prev_stint_start > 1)
                        || live_lap > prev_stint_start.saturating_add(1)
                    {
                        self.stint_start_provisional = false;
                    }
                    prev_stint_start.max(1)
                }
            } else {
                // Non-provisional tick within the same stint (`our_pit_stops` unchanged): ignore
                // any `stints.start_lap` bump caused by a drive-through penalty.
                prev_stint_start.max(1)
            };
            self.last_live_stint_start = live.our_stint_start_lap.max(1);
            let (orders_mutated, had_ignore_before_stop, damage_cleared, synced_orders) = {
                let mut state = lock(&self.published.orders);
                let mut mutated = false;
                let mut had_ignore = false;
                if stint_advanced {
                    had_ignore = state.orders.ignore_damage_pace_loss.is_some();
                    state.orders.on_pit_stop_finished(next_stint);
                    mutated = true;
                }
                let dmg_cleared = state.orders.on_damage_observed(damage_now.0, damage_now.1);
                if dmg_cleared {
                    mutated = true;
                }
                state.current_stint = if stint_advanced {
                    next_stint
                } else {
                    self.our_stint
                };
                state.current_lap = live_lap;
                state.stint_start_lap = next_stint_start_lap;
                state.lap_fraction = live.our_lap_fraction;
                state.live_damage = damage_now;
                (mutated, had_ignore, dmg_cleared, state.orders.clone())
            };
            self.our_stint_start_lap = next_stint_start_lap;
            if next_stint_start_lap != prev_stint_start && !synced_orders.is_default() {
                orders_reroot = true;
            }
            if stint_advanced {
                self.our_stint = next_stint;
                orders_refit |= had_ignore_before_stop;
                orders_reroot = true;
            }
            if stint_advanced || inbox.our_stop_finished {
                // Clear stale pre-stop strategy snapshot (e.g. an in-lap `BoxNow` call) and
                // advisory hold counts until the post-stop root finishes its first published
                // batch. Clear `auto_save_adopted` only when `stint_advanced` (a real pit stop,
                // NOT a drive-through penalty where `pit_stops` is unchanged).
                self.search = None;
                self.prev_best = None;
                self.prev_advisory = None;
                if stint_advanced && self.auto_save_adopted {
                    self.auto_save_adopted = false;
                    self.published
                        .auto_save_adopted
                        .store(false, Ordering::Release);
                    self.published.version.fetch_add(1, Ordering::Release);
                }
                let strategy_cleared = lock(&self.published.strategy).take().is_some();
                let plan_cleared = lock(&self.published.fuel_plan).take().is_some();
                if strategy_cleared || plan_cleared {
                    self.published.version.fetch_add(1, Ordering::Release);
                }
            }
            if damage_cleared {
                orders_refit = true;
                orders_reroot = true;
            }
            if synced_orders != self.orders {
                let ignore_changed = self.orders.ignore_damage_pace_loss.is_some()
                    != synced_orders.ignore_damage_pace_loss.is_some();
                self.orders = synced_orders;
                orders_refit |= ignore_changed;
                orders_reroot = true;
            }
            if orders_mutated {
                self.published.version.fetch_add(1, Ordering::Release);
            }
            self.live = Some(live);
        }
        if self.live.is_none() || self.stalled {
            return;
        }
        let retired_or_finished = self.live.as_ref().is_some_and(|live| {
            live.race.is_none()
                && live
                    .fit
                    .cars
                    .iter()
                    .find(|car| car.is_player)
                    .is_some_and(|car| {
                        car.in_garage
                            || car
                                .finish_status
                                .as_deref()
                                .is_some_and(|status| status != "none")
                    })
        });
        if retired_or_finished {
            self.search = None;
            self.prev_best = None;
            self.prev_advisory = None;
            if self.auto_save_adopted {
                self.auto_save_adopted = false;
                self.published
                    .auto_save_adopted
                    .store(false, Ordering::Release);
                self.published.version.fetch_add(1, Ordering::Release);
            }
            let strategy_cleared = lock(&self.published.strategy).take().is_some();
            let plan_cleared = lock(&self.published.fuel_plan).take().is_some();
            if strategy_cleared || plan_cleared {
                self.published.version.fetch_add(1, Ordering::Release);
            }
        }
        let (inventory, mountable) = (self.inventory(), self.mountable());
        self.read_pit(started, &inbox);
        let compounds = self.mountable();
        let stops_changed = self.inventory() != inventory || !same_set(&compounds, &mountable);
        self.unfitted |= inbox.new_rows;
        let rows_due = self.unfitted
            && (inbox.new_stops
                || inbox.our_lap
                || (self.fitted_at).is_none_or(|at| at.elapsed() >= REFIT_EVERY));
        let refit = rows_due
            || started
            || orders_refit
            || !same_set(&compounds, &self.fitted_compounds)
            || inbox.wake == Some(WakeEvent::Damage);
        if refit {
            self.refit(compounds);
        }
        if refit || inbox.wake.is_some() || stops_changed || orders_reroot {
            self.publish_calibration();
        }
        for &(vehicle_id, pit) in &inbox.rival_pits {
            self.note_rival_pit(vehicle_id, pit);
        }
        // A race whose first live state came without weather starts once it has some
        let start = live_came && self.search.is_none();
        let class_stop_changed = inbox.new_class_stops
            || self.live.as_ref().is_some_and(|live| {
                inbox
                    .changed_stop_classes
                    .iter()
                    .any(|c| c == &live.fit.class)
            });
        // A read on a new lap of ours can come before its `LapFinished`: what it changed re-roots
        // by itself, so no query is answered on the old tyres
        let wake = (inbox.wake)
            .or(orders_reroot.then_some(WakeEvent::OrdersChanged))
            .or(start.then_some(WakeEvent::PhaseChanged))
            .or(stops_changed.then_some(WakeEvent::LapFinished))
            .or(class_stop_changed.then_some(WakeEvent::LapFinished));
        if let Some(wake) = wake {
            self.reroot(wake);
        }
        for (plan, reply) in inbox.queries {
            self.answer(&plan, reply);
        }
        self.refine();
    }

    /// Reads the pit menu and the new tyres left, on this thread: at the session's start, each
    /// time our laps completed change (LMU may list used tyres only after the grid, and a set is
    /// counted once it's driven, so the race start, a restart or a drive out of the garage shows
    /// within a lap), after our stop, a change of the session's phase or the pit menu not taking a
    /// stop, and on any wake-up while our car is in its garage stall (the pilot may pick another
    /// set there, and no laps go by). Never on every live state: these are requests to the game,
    /// and LMU takes a third of a second over the tyres'. A failed read, or a menu that lists no
    /// tyres after one that did, keeps what was last read in this session
    fn read_pit(&mut self, started: bool, inbox: &Inbox) {
        let us =
            (self.live.as_ref()).and_then(|live| live.fit.cars.iter().find(|car| car.is_player));
        let in_garage = us.is_some_and(|car| car.in_garage);
        let laps = us.map(|car| car.laps_completed);
        let lap_changed = self.our_laps.is_some() && laps != self.our_laps;
        self.our_laps = laps;
        let due = started || lap_changed || inbox.read_menu || (in_garage && inbox.wake.is_some());
        if !due {
            return;
        }
        // The last session's reads say nothing about this one's tyres
        if started {
            self.menu = None;
            self.new_tyres_left = None;
        }
        let Some(pit) = &self.pit else {
            return;
        };
        match pit.read() {
            Ok(menu) => {
                let listed = |menu: &PitMenu| menu.corners.is_some();
                if listed(&menu) || !self.menu.as_ref().is_some_and(listed) {
                    self.menu = Some(menu);
                }
            }
            Err(e) => log::debug!(
                "The strategy engine couldn't read the pit menu, so it keeps the last one, or \
                 takes the compounds from the standings and laps: {e:#}"
            ),
        }
        match pit.new_tyres_left(in_garage) {
            Ok(left) => self.new_tyres_left = left,
            Err(e) => log::debug!(
                "The strategy engine couldn't read the new tyres left, so it keeps the last \
                 count, or takes the pit menu's: {e:#}"
            ),
        }
    }

    /// The compounds we can fit: the pit menu's matched sets, else those in the standings and on
    /// our class's laps. The inventory ([`Self::inventory`]) says which stops may fit them
    fn mountable(&self) -> Vec<Compound> {
        if let Some(menu) = self.menu.as_ref().and_then(menu_compounds) {
            return menu;
        }
        let Some(live) = &self.live else {
            return Vec::new();
        };
        let laps = (self.lap_compounds.iter())
            .filter(|(class, _)| *class == live.fit.class)
            .map(|(_, compound)| compound);
        let mut found: Vec<Compound> = Vec::new();
        for compound in live.standings_compounds.iter().chain(laps) {
            if !found.iter().any(|known| same_name(known, compound)) {
                found.push(compound.clone());
            }
        }
        found
    }

    /// Our tyres left as the pit menu lists them: per corner, every used tyre whose tread it
    /// gives, and the new dry tyres left. Without a menu that lists the tyres, no per-corner
    /// stops
    fn inventory(&self) -> TyreInventory {
        let mut inventory = TyreInventory {
            new_dry_left: self.new_tyres_left,
            ..TyreInventory::default()
        };
        let Some(menu) = &self.menu else {
            return inventory;
        };
        let Some(corners) = &menu.corners else {
            return inventory;
        };
        inventory.per_corner = true;
        inventory.one_compound = menu.iracing_tyres;
        for (c, corner) in corners.iter().enumerate() {
            for tyre in corner.tyres.iter().filter(|tyre| tyre.used) {
                let Some(tread) = tyre.tread_pct.filter(|tread| tread.is_finite()) else {
                    continue;
                };
                inventory.used[c].push(TyreFit {
                    compound: Compound::from_name(&tyre.compound),
                    used_tread_pct: Some(tread),
                });
            }
        }
        inventory
    }

    /// Fits the pool for the live session, able to fit `compounds`. They're kept first, so a fit
    /// that panics isn't retried for them alone
    fn refit(&mut self, compounds: Vec<Compound>) {
        let Some(live) = &self.live else {
            return;
        };
        let ctx = fit_context(
            live,
            &compounds,
            self.orders.ignore_damage_pace_loss.is_some(),
        );
        self.fitted_compounds = compounds;
        self.unfitted = false;
        self.fitted_at = Some(Instant::now());
        let fitted = self.pool.fit_with_fuel_profile(
            &ctx,
            ShippedPriors::shipped(),
            self.fuel_profile.as_ref(),
            &mut fit_rng(),
        );
        self.fitted = Some(Arc::new(fitted));
    }

    fn publish_calibration(&self) {
        let (Some(live), Some(fitted)) = (&self.live, &self.fitted) else {
            return;
        };
        let wetness = (live.weather.as_ref())
            .map_or(0.0, |weather| weather.state.wetness(&weather.model.water));
        let mut snapshot = fitted.snapshot(wetness, live.our_wear_left_pct);
        snapshot.new_tyres_left = self.new_tyres_left;
        *lock(&self.published.calibration) = Some(snapshot);
        self.published.version.fetch_add(1, Ordering::Release);
    }

    /// The stop surprise for a rival whose pit state changed: the chance the search gave it of
    /// stopping at the end of its lap in progress now (by its laps in the live root, which can be
    /// a lap past the search's root for a car behind us), read from the search as it was before
    /// this change re-roots it. It's read on `Requested` or `Entered` while no value is held for
    /// the stop and the search's root didn't have the stop requested already: a requested stop
    /// is made in every race from that root, so its share says nothing. So it's read on the
    /// request, or on the entry when no request was seen, and kept until `Left` (the stop done,
    /// or the request cancelled)
    fn note_rival_pit(&mut self, vehicle_id: i64, pit: RivalPit) {
        if pit == RivalPit::Left {
            self.stop_probs.remove(&vehicle_id);
            return;
        }
        if self.stop_probs.contains_key(&vehicle_id) {
            return;
        }
        let Some(search) = &self.search else {
            return;
        };
        if search.requested.contains(&vehicle_id) {
            return;
        }
        let laps_now = (self.live.as_ref())
            .and_then(|live| live.race.as_ref())
            .and_then(|race| race.cars.iter().find(|car| car.vehicle_id == vehicle_id))
            .map(|car| car.laps);
        let p = laps_now
            .and_then(|laps| (search.session).actual_rival_stop_probability(vehicle_id, laps));
        if let Some(p) = p {
            self.stop_probs.insert(vehicle_id, p);
        }
    }

    /// Compounds an other class may fit: its standings compounds plus any seen on its laps, always
    /// ensuring at least one dry and one wet entry so forecast rain transitions can trigger stops
    fn other_class_compounds(&self, other: &OtherClassRoot) -> Vec<Compound> {
        let laps = (self.lap_compounds.iter())
            .filter(|(class, _)| *class == other.class)
            .map(|(_, compound)| compound);
        let mut found: Vec<Compound> = Vec::new();
        for compound in other.compounds.iter().chain(laps) {
            if !compound.name.is_empty() && !found.iter().any(|known| same_name(known, compound)) {
                found.push(compound.clone());
            }
        }
        if !found.iter().any(|c| !c.wet) {
            found.push(Compound::from_name("Dry"));
        }
        if !found.iter().any(|c| c.wet) {
            found.push(Compound::from_name("Wet"));
        }
        found
    }

    fn class_version(&self, class: &str) -> u64 {
        self.class_versions
            .get(class)
            .copied()
            .unwrap_or(0)
            .wrapping_add(self.digest_version.wrapping_mul(1_000_003))
    }

    /// A new search from the live root, in a race with the weather and a fit to run on; none
    /// otherwise
    fn reroot(&mut self, wake: WakeEvent) {
        if let Some(old) = self.search.take()
            && !old.done
        {
            old.log("re-rooted");
        }
        let (Some(live), Some(fitted)) = (&self.live, &self.fitted) else {
            return;
        };
        let (Some(root), Some(weather)) = (&live.race, &live.weather) else {
            return;
        };
        if !live.fit.session.session_type.eq_ignore_ascii_case("race") {
            return;
        }
        // Build or lazily refresh each other active class's fit while always refreshing live
        // rival starting states from `live.fit.cars`
        let wetness = weather.state.wetness(&weather.model.water);
        let weather_model = weather.model.clone();
        let weather_forecast = weather.forecast.clone();
        let other_roots = live.other_races.clone();
        let live_fit = live.fit.clone();
        let mut root = root.clone();
        let fitted = fitted.clone();
        let at_s = live.at_s;
        let our_pit_stops = live.our_pit_stops;
        let our_in_pit_lane = live.our_in_pit_lane;
        let our_live_level = live.our_live_level;
        let our_lap_fraction = live.our_lap_fraction;

        let mut other_models = Vec::with_capacity(other_roots.len());
        for other in other_roots {
            let compounds = self.other_class_compounds(&other);
            let version = self.class_version(&other.class);
            let needs_fit = self.other_fitted.get(&other.class).is_none_or(|entry| {
                !same_set(&entry.compounds, &compounds)
                    || (version == 0 && entry.estimated_lap_time_s != other.estimated_lap_time_s)
                    || (entry.version != version && entry.fitted_at.elapsed() >= REFIT_EVERY)
            });
            let cal = if needs_fit {
                let ctx = FitContext {
                    class: other.class.clone(),
                    compounds: compounds.clone(),
                    estimated_lap_time_s: other.estimated_lap_time_s,
                    game_use_per_lap: None,
                    live_damage: None,
                    ..live_fit.clone()
                };
                let cal = Arc::new(self.pool.fit(
                    &ctx,
                    ShippedPriors::shipped(),
                    &mut fit_rng_for_class(&other.class),
                ));
                self.other_fitted.insert(
                    other.class.clone(),
                    CachedOtherFit {
                        cal: cal.clone(),
                        compounds: compounds.clone(),
                        version,
                        estimated_lap_time_s: other.estimated_lap_time_s,
                        fitted_at: Instant::now(),
                    },
                );
                cal
            } else {
                let entry = self
                    .other_fitted
                    .get_mut(&other.class)
                    .expect("checked cached entry exists");
                Arc::make_mut(&mut entry.cal).refresh_rivals(
                    &self.pool,
                    &live_fit.session,
                    &other.class,
                    &live_fit.cars,
                );
                entry.cal.clone()
            };
            other_models.push(OtherClassModel {
                class: other.class,
                root: other.root,
                cal,
                compounds,
            });
        }

        // Our damage's pace loss and our burn are the fit's, which the derived thread can't know:
        // the burn the races draw ours around, so the moves are generated on the same
        root.inventory = self.inventory();
        let fitted_used = root.our_fitted_used_pct;
        for car in root.cars.iter_mut().filter(|car| car.is_us) {
            // A used tyre fitted at our last stop started the stint with the laps its tread is
            // worth, which only the fit knows
            for (c, tyre) in car.tyres.iter_mut().enumerate() {
                if let Some(tread) = fitted_used[c] {
                    tyre.laps += fitted.used_tyre_laps(&tyre.compound, tread, c);
                }
            }
            car.damage_residual_s = fitted.damage_residual_s;
            let burn = fitted.our_mean_use_per_lap(car.compound(), wetness);
            if burn.is_finite() && burn > 0.0 {
                car.burn_per_lap = burn;
            }
        }
        let session = SearchSession::new(
            root.clone(),
            fitted,
            weather_model,
            weather_forecast,
            self.fitted_compounds.clone(),
            self.prev_best.clone(),
            self.config.clone(),
        )
        .with_other_classes(other_models)
        .with_fuel_profile(self.fuel_profile.clone())
        .with_auto_save_adopted(self.auto_save_adopted)
        .with_prev_advisory(self.prev_advisory.clone())
        .with_stint_start_lap(self.our_stint_start_lap)
        .with_orders(self.orders.clone(), self.our_stint);
        // Without a car of ours there are no moves, and nothing to run
        if session.moves().is_empty() {
            return;
        }
        let requested = (root.cars.iter())
            .filter(|car| !car.is_us && car.pit_requested)
            .map(|car| car.vehicle_id)
            .collect();
        self.search = Some(Search {
            session,
            wake,
            at_s,
            our_pit_stops,
            our_in_pit_lane,
            our_live_level,
            our_lap_fraction,
            requested,
            published_races: 0,
            started: Instant::now(),
            done: false,
        });
    }

    /// Answers a query on the search, once it has the races a first snapshot has; no answer
    /// without a search
    fn answer(
        &mut self,
        plan: &CustomPlan,
        reply: oneshot::Sender<Result<CustomPlanResult, String>>,
    ) {
        let Some(search) = &mut self.search else {
            return;
        };
        let session = &mut search.session;
        session.run_batch(PUBLISH_RACES.saturating_sub(session.races_done()));
        if session.races_done() > 0 {
            // Nobody waiting for it any more is no error
            let _ = reply.send(session.score_custom_plan(plan));
        }
    }

    /// Runs the next batch, and publishes when due. A published snapshot that settles the root
    /// (see [`settled`]), or reaches `max_races`, ends its refining
    fn refine(&mut self) {
        let Some(search) = (self.search.as_mut()).filter(|s| !s.done) else {
            return;
        };
        let max = self.config.max_races;
        search.session.run_batch(self.config.batch_size.max(1));
        let races = search.session.races_done();
        let due = races > search.published_races
            && (races >= search.published_races + PUBLISH_RACES || races >= max);
        if !due {
            return;
        }
        let mut snapshot = search.session.snapshot_for_root(
            search.wake.clone(),
            search.at_s,
            search.our_pit_stops,
            search.our_in_pit_lane,
        );
        for rival in &mut snapshot.rivals {
            rival.last_actual_stop_prob = self.stop_probs.get(&rival.vehicle_id).copied();
        }
        search.published_races = races;
        self.prev_best = (snapshot.plans.first()).map(|plan| (plan.r#move.clone(), plan.held_for));
        self.prev_advisory = snapshot
            .advisory_save
            .as_ref()
            .filter(|plan| plan.held_for > 0)
            .map(|plan| (plan.r#move.clone(), plan.held_for));
        let settled = settled(&snapshot, &self.config);
        let fuel_plan = search.session.fuel_plan(
            search.at_s,
            search.our_pit_stops,
            search.our_live_level,
            search.our_lap_fraction,
            &snapshot,
        );
        *lock(&self.published.fuel_plan) = fuel_plan;
        *lock(&self.published.strategy) = Some(snapshot);
        self.published.version.fetch_add(1, Ordering::Release);
        if settled || races >= max {
            search.done = true;
            search.log(if settled { "settled" } else { "hit the cap" });
        }
    }
}

impl Search {
    /// Logs how the root's refining ended
    fn log(&self, how: &str) {
        log::debug!(
            "Strategy root ({:?} at {:.0} s) {how}: {} races of {} moves in {} ms",
            self.wake,
            self.at_s,
            self.session.races_done(),
            self.session.moves().len(),
            self.started.elapsed().as_millis(),
        );
    }
}

/// Whether `snapshot` settles its root, so more races are unlikely to change the call: it has
/// [`SETTLE_RACES`] races, its leading call's lead over the next distinct call is clear by the
/// analyst's own test (`ProactiveThresholds::lead_is_clear`, which also holds with no other call to
/// make), and the leader's run-dry share is over 2 standard errors from the ranking's run-dry cap
/// (`max_run_dry_prob`), so more races can't move it across the gate. Close calls refine to
/// `max_races`. When we can't stay out, only wets against slicks counts as a close call: we box
/// whichever of one kind's tyres lead
pub(super) fn settled(snapshot: &StrategySnapshot, config: &SearchConfig) -> bool {
    let Some(top) = snapshot.plans.first() else {
        return false;
    };
    let cap = config.max_run_dry_prob;
    let must_box = matches!(top.r#move, Move::BoxNow(_)) && top.lead_over_stay_out.is_none();
    let lead = match must_box {
        true => top.lead_over_other_kind,
        false => top.lead_over_distinct_call,
    };
    // The binomial standard error of a share at the cap
    let dry_se = (cap * (1.0 - cap) / snapshot.races_simulated as f64).sqrt();
    snapshot.races_simulated >= SETTLE_RACES
        && ProactiveThresholds::default().lead_is_clear(lead)
        && (top.expected.p_dry - cap).abs() > 2.0 * dry_se
}

/// Runs the calling thread below normal priority on Windows, so the search yields the processor
/// to the game, the UI and speech; nothing elsewhere. A failure is logged and the thread runs on
fn lower_priority() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: `GetCurrentThread` returns a pseudo handle to the calling thread, valid on it
        // and never closed
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        if ok == 0 {
            log::warn!(
                "The strategy engine runs at normal priority: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// How much a wake-up says, for the one a burst keeps: what it changed in our race, rarer and
/// more decisive first. A lap finishing is routine; our damage most changes the moves
fn priority(wake: &WakeEvent) -> u8 {
    match wake {
        WakeEvent::LapFinished => 0,
        WakeEvent::WeatherChanged => 1,
        WakeEvent::RivalPitStateChanged { .. } => 2,
        WakeEvent::WeatherSurprise => 3,
        WakeEvent::PhaseChanged => 4,
        WakeEvent::OurStopFinished | WakeEvent::PitMenuChanged | WakeEvent::OrdersChanged => 5,
        WakeEvent::Damage => 6,
    }
}

/// The matched sets `menu` offers: the compounds with a new tyre at all four corners, else those
/// listed at all four. `None` without tyres in the menu
fn menu_compounds(menu: &PitMenu) -> Option<Vec<Compound>> {
    let corners = menu.corners.as_ref()?;
    let on_all = |new_only: bool| {
        let listed = |corner: &CornerMenu, name: &str| {
            (corner.tyres.iter())
                .any(|tyre| (!new_only || !tyre.used) && tyre.compound.eq_ignore_ascii_case(name))
        };
        let mut found: Vec<Compound> = Vec::new();
        for tyre in &corners[0].tyres {
            let name = &tyre.compound;
            if corners.iter().all(|corner| listed(corner, name))
                && !found
                    .iter()
                    .any(|known| known.name.eq_ignore_ascii_case(name))
            {
                found.push(Compound::from_name(name));
            }
        }
        found
    };
    let new = on_all(true);
    let found = if new.is_empty() { on_all(false) } else { new };
    (!found.is_empty()).then_some(found)
}

/// What the fit is given for `live`, able to fit `compounds`
fn fit_context(live: &LiveState, compounds: &[Compound], ignore_damage: bool) -> FitContext {
    let mut fit = FitContext {
        compounds: compounds.to_vec(),
        ..live.fit.clone()
    };
    if ignore_damage && let Some(damage) = &mut fit.live_damage {
        damage.ignore_pace_loss = true;
    }
    fit
}

/// The fit's draws: the same for every fit, so the published numbers move only with the data
fn fit_rng() -> KeyedRng {
    KeyedRng::new(0, 0, 0, RngPurpose::ParamDraw)
}

/// Class-salted fit RNG so `race_id % DRAWS` parameter draws do not correlate across classes
fn fit_rng_for_class(class: &str) -> KeyedRng {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in class.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    let car_id = 1 + (h % (i64::MAX as u64 - 1)) as i64;
    KeyedRng::new(0, car_id, 0, RngPurpose::ParamDraw)
}

/// The same compounds, in any order
fn same_set(a: &[Compound], b: &[Compound]) -> bool {
    let within =
        |x: &[Compound], y: &[Compound]| x.iter().all(|c| y.iter().any(|d| same_name(c, d)));
    within(a, b) && within(b, a)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engineer::{
            strategy::{
                LeadDelta,
                calibration::{CarNow, SessionId},
                search::{Expected, PlanSummary, RivalStopSummary},
                simulator::{
                    CarSimState, RaceLength, fuel_for_laps,
                    tests::{
                        LAP_S, US, dry, dry_forecast, medium, new_set, pool_lap, race, rival, us,
                        wet,
                    },
                },
            },
            weather::test_model::fitted,
        },
        sim::pit::Resolved,
    };
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Instant,
    };

    /// The class car ahead of us, a second up the road, and the one behind
    const AHEAD: i64 = 4;
    const BEHIND: i64 = 5;

    /// Polls `ready` until it gives a value, for up to a minute: debug builds are slow
    fn wait_for<T>(mut ready: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = ready() {
                return value;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A search small enough for a debug build
    fn config(max_races: usize) -> SearchConfig {
        SearchConfig {
            batch_size: 4,
            max_races,
            max_query_races: 16,
            ..SearchConfig::default()
        }
    }

    fn soft() -> Compound {
        Compound::from_name("Soft")
    }

    /// Us and two rivals on lap 10 of 16 at Imola, dry, all with fuel to the flag; `requested`
    /// the car ahead's stop
    fn live(session_type: &str, at_s: f64, requested: bool) -> LiveState {
        let ahead = CarSimState {
            vehicle_id: AHEAD,
            race_time_s: 1199.0,
            pit_requested: requested,
            ..rival(medium())
        };
        let behind = CarSimState {
            vehicle_id: BEHIND,
            race_time_s: 1203.0,
            ..rival(medium())
        };
        let cars = vec![us(medium()), ahead, behind];
        LiveState {
            fit: FitContext {
                session: SessionId {
                    session_type: session_type.into(),
                    number: 1,
                },
                track: "Imola".into(),
                class: "LMP2".into(),
                game_build: None,
                cars: vec![CarNow {
                    vehicle_id: US,
                    is_player: true,
                    class: "LMP2".into(),
                    car_model: Some("Oreca 07".into()),
                    laps_completed: 10,
                    tank_capacity_l: Some(75.0),
                    energy_left_pct: None,
                    in_garage: false,
                    finish_status: None,
                }],
                compounds: Vec::new(),
                estimated_lap_time_s: Some(LAP_S),
                track_temp_c: Some(25.0),
                air_temp_c: None,
                tire_warmers: None,
                game_use_per_lap: Some(2.5),
                fuel_use_multiplier: Some(1.0),
                tyre_wear_multiplier: Some(1.0),
                min_stop_s: None,
                live_damage: None,
            },
            standings_compounds: vec![medium(), wet()],
            our_wear_left_pct: [Some(80.0); 4],
            weather: Some(WeatherNow {
                state: dry(),
                forecast: dry_forecast(),
                model: Arc::new(fitted()),
                surprise: None,
                outlook: None,
                at: 600.0,
            }),
            race: Some(race(RaceLength::Laps { total: 16 }, dry(), cars)),
            other_races: Vec::new(),
            our_pit_stops: 0,
            our_stint_start_lap: 1,
            our_in_pit_lane: false,
            our_live_level: 50.0,
            our_lap_fraction: 0.0,
            at_s,
        }
    }

    fn send_live(handle: &Handle, live: LiveState, wakes: Vec<WakeEvent>) {
        let state = Box::new(live);
        handle.send(WorkerMsg::Live { state, wakes });
    }

    fn rival_pit(vehicle_id: i64, pit: RivalPit) -> Vec<WakeEvent> {
        vec![WakeEvent::RivalPitStateChanged { vehicle_id, pit }]
    }

    /// `live` with the car behind changed by `change`
    fn with_behind(mut live: LiveState, change: impl FnOnce(&mut CarSimState)) -> LiveState {
        let race = live.race.as_mut().unwrap();
        change(
            race.cars
                .iter_mut()
                .find(|c| c.vehicle_id == BEHIND)
                .unwrap(),
        );
        live
    }

    /// The strategy published from the root taken at `at_s`, once it has `races`
    fn strategy_at(handle: &Handle, at_s: f64, races: usize) -> StrategySnapshot {
        wait_for(|| {
            (handle.strategy()).filter(|snap| snap.at_s == at_s && snap.races_simulated >= races)
        })
    }

    /// Car `vehicle_id`'s summary in `snap`
    fn summary(snap: &StrategySnapshot, vehicle_id: i64) -> RivalStopSummary {
        let rival = snap.rivals.iter().find(|r| r.vehicle_id == vehicle_id);
        rival.unwrap().clone()
    }

    /// The worker's first search on `state` (no laps, no pit menu, so the standings' compounds),
    /// run here
    fn replay(state: &LiveState, races: usize) -> SearchSession {
        let compounds = state.standings_compounds.clone();
        let ctx = fit_context(state, &compounds, false);
        let cal = LapPool::new().fit(&ctx, ShippedPriors::shipped(), &mut fit_rng());
        let weather = state.weather.clone().unwrap();
        let mut session = SearchSession::new(
            state.race.clone().unwrap(),
            Arc::new(cal),
            weather.model,
            weather.forecast,
            compounds,
            None,
            config(races),
        );
        session.run_batch(races);
        session
    }

    #[tokio::test]
    async fn practice_session_publishes_calibration_only_without_race_search() {
        let handle = spawn(None, config(16));
        let practice = |lap| {
            let mut row = pool_lap(US, lap, 121.0, None);
            row.session.session_type = "practice".into();
            row.is_player = true;
            row.fuel_used_l = Some(2.5);
            row
        };
        handle.send(WorkerMsg::Laps((1..=5).map(practice).collect()));
        // A root and weather too: still no search outside a race
        let wakes = vec![WakeEvent::LapFinished];
        send_live(&handle, live("practice", 1.0, false), wakes);

        let cal = wait_for(|| handle.calibration());
        assert!(cal.pace.iter().any(|pace| pace.compound == medium()));
        // Answered in order after the wake-up: no search to score against
        let query = CustomPlan::Move(Move::StayOut);
        assert!(handle.score_custom_plan(query).await.is_none());
        assert!(handle.strategy().is_none());
    }

    /// A pit menu that hangs until the test lets it go, then fails, as LMU's web API does when it
    /// doesn't answer
    struct Hanging {
        reads: AtomicUsize,
        gate: Mutex<mpsc::Receiver<()>>,
    }

    impl PitService for Hanging {
        fn read(&self) -> anyhow::Result<PitMenu> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let _ = lock(&self.gate).recv_timeout(Duration::from_secs(60));
            anyhow::bail!("timeout")
        }

        fn write(&self, _menu: &PitMenu, _change: &Resolved) -> anyhow::Result<()> {
            anyhow::bail!("not in this test")
        }
    }

    #[test]
    fn failing_pit_service_falls_back_to_standings_without_blocking_and_burst_wakeups_coalesce() {
        let (release, gate) = mpsc::channel();
        let pit = Arc::new(Hanging {
            reads: AtomicUsize::new(0),
            gate: Mutex::new(gate),
        });
        let handle = spawn(Some(pit.clone()), config(16));
        // Dropped before the handle, should an assert fail: the worker's read returns at once
        let release = release;
        let state = |at_s| LiveState {
            standings_compounds: vec![soft(), wet()],
            ..live("race", at_s, false)
        };
        send_live(&handle, state(1.0), Vec::new());
        // The worker is reading the pit menu at the session's start: the handle still answers
        wait_for(|| (pit.reads.load(Ordering::SeqCst) == 1).then_some(()));
        assert!(handle.calibration().is_none() && handle.strategy().is_none());

        // A crash, a rival's pit entry, a wetness step, our stop and laps on 20 ticks in a
        // burst: one re-root on the newest state, for the crash
        let mut burst = vec![
            WakeEvent::Damage,
            WakeEvent::RivalPitStateChanged {
                vehicle_id: BEHIND,
                pit: RivalPit::Entered,
            },
            WakeEvent::WeatherChanged,
            WakeEvent::OurStopFinished,
            WakeEvent::PhaseChanged,
        ];
        burst.resize(20, WakeEvent::LapFinished);
        for (tick, wake) in burst.into_iter().enumerate() {
            send_live(&handle, state(2.0 + tick as f64), vec![wake]);
        }
        // The read fails, now and after our stop
        drop(release);

        let snap = strategy_at(&handle, 21.0, 16);
        assert_eq!(snap.wake_event, WakeEvent::Damage);
        assert_eq!(snap.races_simulated, 16);
        assert!(!snap.plans.is_empty());
        assert_eq!(pit.reads.load(Ordering::SeqCst), 2);
        // The standings' compounds are fitted, without a lap on Softs
        let cal = handle.calibration().unwrap();
        assert!(cal.pace.iter().any(|pace| pace.compound == soft()));
    }

    /// A pit menu the test changes, counting reads; `fail` makes them fail
    #[derive(Default)]
    struct Menu {
        reads: AtomicUsize,
        fail: AtomicBool,
        menu: Mutex<PitMenu>,
    }

    impl PitService for Menu {
        fn read(&self) -> anyhow::Result<PitMenu> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!self.fail.load(Ordering::SeqCst), "timeout");
            Ok(lock(&self.menu).clone())
        }

        fn write(&self, _menu: &PitMenu, _change: &Resolved) -> anyhow::Result<()> {
            anyhow::bail!("not in this test")
        }
    }

    #[test]
    fn a_pit_menu_that_didnt_take_a_stop_is_read_again_and_the_search_re_rooted() {
        // New Mediums and Wets at every corner
        let pit = Arc::new(Menu {
            menu: Mutex::new(crate::sim::pit::tests::menu()),
            ..Menu::default()
        });
        let handle = spawn(Some(pit.clone()), config(16));
        send_live(&handle, live("race", 1.0, false), Vec::new());
        let before = strategy_at(&handle, 1.0, 16);
        assert_eq!(pit.reads.load(Ordering::SeqCst), 1);
        // LMU has no new Mediums left for the rear
        for corner in &mut lock(&pit.menu).corners.as_mut().unwrap()[2..] {
            corner.tyres[0].used = true;
        }
        handle.send(WorkerMsg::PitMenuChanged);
        let after = wait_for(|| {
            (handle.strategy()).filter(|snap| {
                snap.wake_event == WakeEvent::PitMenuChanged && snap.races_simulated >= 16
            })
        });
        assert_eq!(pit.reads.load(Ordering::SeqCst), 2);
        // Fewer moves: none boxes for new Mediums (a used one may still go on)
        assert!(after.moves_evaluated < before.moves_evaluated);
        let new_mediums = |m: &Move| {
            matches!(m, Move::BoxNow(s) if s.tyres.iter().flatten().any(|t| {
                same_name(&t.compound, &medium()) && t.used_tread_pct.is_none()
            }))
        };
        assert!(!after.plans.iter().any(|plan| new_mediums(&plan.r#move)));
    }

    /// One step on a live state, `laps` of ours completed, in the session `number`
    fn step_live(worker: &mut Worker, number: i64, laps: i64, wakes: Vec<WakeEvent>) {
        let mut state = live("race", laps as f64, false);
        state.fit.session.number = number;
        state.fit.cars[0].laps_completed = laps;
        let mut inbox = Inbox::default();
        let state = Box::new(state);
        worker.take(WorkerMsg::Live { state, wakes }, &mut inbox);
        worker.step(inbox);
    }

    /// Scores a stop for the used Mediums at every corner, in its own step
    fn score_used_set(worker: &mut Worker) -> Result<CustomPlanResult, String> {
        let mut service = new_set(medium());
        for tyre in service.tyres.iter_mut().flatten() {
            tyre.used_tread_pct = Some(99.0);
        }
        let plan = CustomPlan::StopOnLap { lap: 12, service };
        let (reply, mut answer) = oneshot::channel();
        let mut inbox = Inbox::default();
        worker.take(WorkerMsg::CustomPlan { plan, reply }, &mut inbox);
        worker.step(inbox);
        answer.try_recv().expect("answered in its step")
    }

    /// LMU's menu on the grid, before it lists the used tyres
    fn grid_menu() -> PitMenu {
        let mut menu = crate::sim::pit::tests::menu();
        for corner in menu.corners.as_mut().unwrap() {
            corner.tyres.retain(|tyre| !tyre.used);
        }
        menu
    }

    #[test]
    fn used_tyres_the_menu_lists_after_the_grid_can_be_fitted_from_the_next_lap() {
        let pit = Arc::new(Menu {
            menu: Mutex::new(grid_menu()),
            ..Menu::default()
        });
        let mut worker = Worker::new(Some(pit.clone()), config(16), Arc::default());
        step_live(&mut worker, 1, 0, Vec::new());
        let refused = score_used_set(&mut worker).unwrap_err();
        assert!(refused.contains("no used Medium 99%"), "{refused}");

        // LMU lists them now, but no live state on the same lap reads the menu
        *lock(&pit.menu) = crate::sim::pit::tests::menu();
        step_live(&mut worker, 1, 0, Vec::new());
        step_live(&mut worker, 1, 0, vec![WakeEvent::WeatherChanged]);
        assert_eq!(pit.reads.load(Ordering::SeqCst), 1);

        // The next lap does, with no wake-up of its own, and the search is rooted again on it
        step_live(&mut worker, 1, 1, Vec::new());
        assert_eq!(pit.reads.load(Ordering::SeqCst), 2);
        score_used_set(&mut worker).unwrap();
    }

    #[test]
    fn a_failed_read_keeps_the_menu_until_a_new_session() {
        let pit = Arc::new(Menu {
            menu: Mutex::new(crate::sim::pit::tests::menu()),
            ..Menu::default()
        });
        let mut worker = Worker::new(Some(pit.clone()), config(16), Arc::default());
        step_live(&mut worker, 1, 0, Vec::new());
        pit.fail.store(true, Ordering::SeqCst);
        step_live(&mut worker, 1, 1, Vec::new());
        assert_eq!(pit.reads.load(Ordering::SeqCst), 2);
        assert_eq!(worker.menu, Some(crate::sim::pit::tests::menu()));
        score_used_set(&mut worker).unwrap();
        // Nor does a menu without tyres replace one with them
        pit.fail.store(false, Ordering::SeqCst);
        *lock(&pit.menu) = PitMenu::default();
        step_live(&mut worker, 1, 2, Vec::new());
        assert_eq!(worker.menu, Some(crate::sim::pit::tests::menu()));
        // The last session's menu is no guide to the new one's
        pit.fail.store(true, Ordering::SeqCst);
        step_live(&mut worker, 2, 0, Vec::new());
        assert_eq!(pit.reads.load(Ordering::SeqCst), 4);
        assert_eq!(worker.menu, None);
    }

    /// New Mediums and Wets at every corner, with the new tyres left the test sets; records
    /// whether the car was in the garage at each read of them
    struct Allocation {
        left: Mutex<Option<u32>>,
        reads: Mutex<Vec<bool>>,
    }

    impl PitService for Allocation {
        fn read(&self) -> anyhow::Result<PitMenu> {
            Ok(crate::sim::pit::tests::menu())
        }

        fn write(&self, _menu: &PitMenu, _change: &Resolved) -> anyhow::Result<()> {
            anyhow::bail!("not in this test")
        }

        fn new_tyres_left(&self, in_garage: bool) -> anyhow::Result<Option<u32>> {
            lock(&self.reads).push(in_garage);
            Ok(*lock(&self.left))
        }
    }

    #[test]
    fn the_new_tyres_left_are_read_when_they_may_have_changed() {
        let pit = Arc::new(Allocation {
            left: Mutex::new(Some(2)),
            reads: Mutex::new(Vec::new()),
        });
        let handle = spawn(Some(pit.clone()), config(16));
        let state = |at_s, in_garage, laps| {
            let mut state = live("race", at_s, false);
            state.fit.cars[0].in_garage = in_garage;
            state.fit.cars[0].laps_completed = laps;
            state
        };
        // Sent, then waited for: each re-roots on its own state
        let step = |at_s, in_garage, laps, wake| {
            send_live(&handle, state(at_s, in_garage, laps), vec![wake]);
            strategy_at(&handle, at_s, 16)
        };
        let reads = || lock(&pit.reads).clone();
        let new_dry = |m: &Move| match m {
            Move::BoxNow(s) => (s.tyres.iter().flatten())
                .filter(|t| !t.compound.wet && t.used_tread_pct.is_none())
                .count(),
            _ => 0,
        };

        // The session's start reads them: 2 left, so no stop fits more new dry tyres
        send_live(&handle, state(1.0, false, 0), Vec::new());
        let two_left = strategy_at(&handle, 1.0, 16);
        assert!(two_left.plans.iter().all(|plan| new_dry(&plan.r#move) <= 2));
        assert_eq!(handle.calibration().unwrap().new_tyres_left, Some(2));
        assert_eq!(reads(), [false]);
        // A live state alone, or a wake-up on track, on the same lap doesn't
        send_live(&handle, state(2.0, false, 0), Vec::new());
        step(3.0, false, 0, WakeEvent::WeatherChanged);
        assert_eq!(reads(), [false]);
        // Each lap does, the first one too (no `LapFinished` comes for it)
        send_live(&handle, state(4.0, false, 1), Vec::new());
        wait_for(|| (lock(&pit.reads).len() == 2).then_some(()));
        step(5.0, false, 2, WakeEvent::LapFinished);
        assert_eq!(reads(), [false; 3]);
        // Our stop and the pit menu not taking one do
        step(6.0, false, 2, WakeEvent::OurStopFinished);
        handle.send(WorkerMsg::PitMenuChanged);
        wait_for(|| (handle.strategy()).filter(|s| s.wake_event == WakeEvent::PitMenuChanged));
        assert_eq!(reads(), [false; 5]);
        // Unknown now: the menu's Mediums are back
        *lock(&pit.left) = None;
        let unknown = step(7.0, false, 3, WakeEvent::LapFinished);
        assert!(unknown.moves_evaluated > two_left.moves_evaluated);
        assert_eq!(handle.calibration().unwrap().new_tyres_left, None);
        // In the garage: not on a live state alone, but on any wake-up
        send_live(&handle, state(8.0, true, 3), Vec::new());
        step(9.0, true, 3, WakeEvent::WeatherChanged);
        assert_eq!(reads(), [false, false, false, false, false, false, true]);
    }

    #[test]
    fn rival_pit_entry_captures_pre_reset_stop_surprise_probability() {
        let handle = spawn(None, config(16));
        send_live(&handle, live("race", 1.0, false), Vec::new());
        let before = strategy_at(&handle, 1.0, 16);
        assert_eq!(summary(&before, AHEAD).last_actual_stop_prob, None);
        // The share the worker must read before re-rooting
        let expected = replay(&live("race", 1.0, false), 16);
        let expected = expected.actual_rival_stop_probability(AHEAD, 10).unwrap();
        assert!(expected < 1.0, "{expected}");

        // A stop as LMU shows it: requested, then entering. The requested root stops it in
        // every race...
        let requested = rival_pit(AHEAD, RivalPit::Requested);
        send_live(&handle, live("race", 2.0, true), requested);
        let ahead = summary(&strategy_at(&handle, 2.0, 16), AHEAD);
        assert_eq!(ahead.next_stop.unwrap().lap_p90, 10);
        // ...but the surprise is the share before it
        assert_eq!(ahead.last_actual_stop_prob, Some(expected));
        // Entering the pits keeps it, rather than reading the requested root's share
        let entered = rival_pit(AHEAD, RivalPit::Entered);
        send_live(&handle, live("race", 3.0, false), entered.clone());
        let ahead = summary(&strategy_at(&handle, 3.0, 16), AHEAD);
        assert_eq!(ahead.last_actual_stop_prob, Some(expected));
        // Leaving them ends the stop
        let left = rival_pit(AHEAD, RivalPit::Left);
        send_live(&handle, live("race", 4.0, false), left.clone());
        let ahead = summary(&strategy_at(&handle, 4.0, 16), AHEAD);
        assert_eq!(ahead.last_actual_stop_prob, None);
        // A stop entered with no request seen is read on the entry
        send_live(&handle, live("race", 5.0, false), entered);
        let ahead = summary(&strategy_at(&handle, 5.0, 16), AHEAD);
        assert_eq!(ahead.last_actual_stop_prob, Some(expected));
        // A cancelled request ends it too
        send_live(&handle, live("race", 6.0, false), left);
        let ahead = summary(&strategy_at(&handle, 6.0, 16), AHEAD);
        assert_eq!(ahead.last_actual_stop_prob, None);
    }

    #[test]
    fn stop_surprise_reads_the_lap_a_rival_is_on_now() {
        // The car behind, short of fuel, crosses the line after our root and requests its stop
        // on its next lap
        let short = |car: &mut CarSimState| car.fuel = fuel_for_laps(2, 2.5);
        let root = with_behind(live("race", 1.0, false), short);
        let handle = spawn(None, config(16));
        send_live(&handle, root.clone(), Vec::new());
        strategy_at(&handle, 1.0, 16);
        let session = replay(&root, 16);
        let on_root_lap = session.actual_rival_stop_probability(BEHIND, 10).unwrap();
        let expected = session.actual_rival_stop_probability(BEHIND, 11).unwrap();
        assert_ne!(on_root_lap, expected);

        let next_lap = with_behind(live("race", 2.0, false), |car| {
            short(car);
            car.laps = 11;
            car.pit_requested = true;
        });
        send_live(&handle, next_lap, rival_pit(BEHIND, RivalPit::Requested));
        let behind = summary(&strategy_at(&handle, 2.0, 16), BEHIND);
        assert_eq!(behind.last_actual_stop_prob, Some(expected));
    }

    /// A pit menu that panics, as a bug in a step might
    struct Panicking {
        reads: AtomicUsize,
    }

    impl PitService for Panicking {
        fn read(&self) -> anyhow::Result<PitMenu> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            panic!("a bug");
        }

        fn write(&self, _menu: &PitMenu, _change: &Resolved) -> anyhow::Result<()> {
            anyhow::bail!("not in this test")
        }
    }

    #[tokio::test]
    async fn a_panicking_step_waits_for_new_rows_before_running_again() {
        let pit = Arc::new(Panicking {
            reads: AtomicUsize::new(0),
        });
        let handle = spawn(Some(pit.clone()), config(16));
        send_live(&handle, live("race", 1.0, false), Vec::new());
        wait_for(|| (pit.reads.load(Ordering::SeqCst) == 1).then_some(()));
        // More state and our stop: nothing runs, and a query is turned down at once
        let wakes = vec![WakeEvent::OurStopFinished, WakeEvent::LapFinished];
        send_live(&handle, live("race", 2.0, false), wakes.clone());
        let query = CustomPlan::Move(Move::StayOut);
        assert!(handle.score_custom_plan(query).await.is_none());
        assert_eq!(pit.reads.load(Ordering::SeqCst), 1);
        assert!(handle.calibration().is_none() && handle.strategy().is_none());
        // New laps: it tries again
        handle.send(WorkerMsg::Laps(vec![pool_lap(AHEAD, 9, 120.0, None)]));
        send_live(&handle, live("race", 3.0, false), wakes);
        wait_for(|| (pit.reads.load(Ordering::SeqCst) == 2).then_some(()));
    }

    #[tokio::test]
    async fn priority_custom_plan_preempts_continuous_search_promptly() {
        // A search that would run for hours
        let handle = spawn(None, config(1_000_000));
        send_live(&handle, live("race", 1.0, false), Vec::new());
        let first = strategy_at(&handle, 1.0, PUBLISH_RACES);

        let plan = CustomPlan::StopOnLap {
            lap: 12,
            service: new_set(wet()),
        };
        let res = handle.score_custom_plan(plan.clone()).await;
        let res = res.expect("answered between batches").unwrap();
        assert_eq!(res.plan, plan);
        assert_eq!(res.expected.races, 16);
        assert!(res.vs_leader.is_some());
        // The search goes on after it
        let races = first.races_simulated;
        wait_for(|| (handle.strategy()).filter(|snap| snap.races_simulated > races));
    }

    #[test]
    fn a_root_settles_on_a_clear_lead_with_enough_races_clear_of_the_dry_cap() {
        let snap = |races: usize, lead: Option<LeadDelta>, p_dry: f64| StrategySnapshot {
            at_s: 0.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: races,
            moves_evaluated: 2,
            plans: vec![PlanSummary {
                r#move: Move::StayOut,
                rank: 1,
                expected: Expected {
                    races,
                    pos_mean: 3.0,
                    pos_p10: 2.0,
                    pos_p90: 4.0,
                    laps_mean: 40.0,
                    stops_mean: 0.0,
                    time_s_mean: 3600.0,
                    time_s_p10: 3590.0,
                    time_s_p90: 3610.0,
                    p_dry,
                    p_out_of_tyres: 0.0,
                },
                lead_over_next: None,
                lead_over_distinct_call: lead,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 1,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let lead = |time_s_mean: f64, time_s_se: f64| LeadDelta {
            pos_mean: 0.0,
            pos_se: 0.0,
            time_s_mean,
            time_s_se,
        };
        let config = SearchConfig::default();
        let clear = Some(lead(61.5, 2.2));
        assert!(settled(&snap(SETTLE_RACES, clear, 0.0), &config));
        // Too few races, however clear
        assert!(!settled(&snap(SETTLE_RACES - 1, clear, 0.0), &config));
        // A close call refines on
        assert!(!settled(
            &snap(SETTLE_RACES, Some(lead(1.0, 0.8)), 0.0),
            &config
        ));
        // No other call to make settles too
        assert!(settled(&snap(SETTLE_RACES, None, 0.0), &config));
        // Running dry near the cap could cross the ranking's gate
        assert!(!settled(&snap(SETTLE_RACES, clear, 0.012), &config));
        assert!(settled(&snap(SETTLE_RACES, clear, 0.05), &config));
        assert!(!settled(&snap(0, clear, 0.0), &config));

        // Boxing, the next tyres close: staying out legal, they refine on
        let close = Some(lead(1.0, 0.8));
        let boxing = |stay_out, other_kind| {
            let mut snap = snap(SETTLE_RACES, close, 0.0);
            let top = &mut snap.plans[0];
            top.r#move = Move::BoxNow(new_set(medium()));
            top.leaves_on_wets = Some(false);
            top.lead_over_stay_out = stay_out;
            top.lead_over_other_kind = other_kind;
            snap
        };
        assert!(!settled(&boxing(clear, None), &config));
        // Having to stop, only wets against slicks can still be open
        assert!(settled(&boxing(None, None), &config));
        assert!(settled(&boxing(None, clear), &config));
        assert!(!settled(&boxing(None, close), &config));
    }

    #[test]
    fn worker_synthesizes_dry_wet_compounds_lazily_refits_and_refreshes_other_class_rivals() {
        let mut worker = Worker::new(None, config(16), Arc::new(Published::default()));
        let gt3_car = CarSimState {
            vehicle_id: 20,
            laps: 9,
            race_time_s: 1205.0,
            fuel: 80.0,
            burn_per_lap: 3.5,
            tank: 100.0,
            ..rival(medium())
        };
        let mut state1 = live("race", 100.0, false);
        state1.fit.cars.push(CarNow {
            vehicle_id: 20,
            is_player: false,
            class: "GT3".into(),
            car_model: Some("Ferrari 296".into()),
            laps_completed: 9,
            tank_capacity_l: Some(120.0),
            energy_left_pct: Some(80.0),
            in_garage: false,
            finish_status: None,
        });
        state1.other_races = vec![OtherClassRoot {
            class: "GT3".into(),
            root: race(RaceLength::Laps { total: 14 }, dry(), vec![gt3_car]),
            compounds: vec![medium()],
            estimated_lap_time_s: Some(110.0),
        }];

        let mut inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state1.clone()),
                wakes: vec![WakeEvent::LapFinished],
            },
            &mut inbox,
        );
        worker.step(inbox);

        let cached1 = worker
            .other_fitted
            .get("GT3")
            .expect("GT3 fit cached on reroot");
        // Synthesizes a wet fallback alongside standing Medium so GT3 can pit for rain
        assert!(cached1.compounds.iter().any(|c| !c.wet));
        assert!(cached1.compounds.iter().any(|c| c.wet));
        let ptr_before = Arc::as_ptr(&cached1.cal);
        assert!((cached1.cal.rivals[0].fuel.now.mean - 80.0).abs() < 1e-6);

        // Live mid-lap energy update without new GT3 laps/stops: reuses cached fit in place
        // (no ridge refit) while refreshing live rival energy to 98%
        let mut state2 = state1.clone();
        state2.at_s = 150.0;
        state2.fit.cars[1].energy_left_pct = Some(98.0);
        let mut inbox2 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state2),
                wakes: vec![WakeEvent::LapFinished],
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        let cached2 = worker.other_fitted.get("GT3").expect("GT3 still cached");
        assert_eq!(Arc::as_ptr(&cached2.cal), ptr_before);
        assert!((cached2.cal.rivals[0].fuel.now.mean - 98.0).abs() < 1e-6);

        // Incoming GT3 lap within REFIT_EVERY is throttled (reuses cached fit & refreshes rivals)
        let mut lap_inbox = Inbox::default();
        worker.take(
            WorkerMsg::Laps(vec![crate::engineer::strategy::calibration::LapRow {
                session: state1.fit.session.clone(),
                track: state1.fit.track.clone(),
                vehicle_id: 20,
                lap: 10,
                is_player: false,
                car_model: "Ferrari 296".into(),
                class: "GT3".into(),
                time_s: Some(110.0),
                complete: true,
                green: true,
                invalid: false,
                pit: false,
                refuelled: false,
                contact: false,
                off_track: false,
                flat: false,
                held_up: false,
                close_ahead_share: None,
                same_class_close: false,
                slower_passed: 0,
                faster_passed_by: 0,
                front_compound: Some(medium()),
                rear_compound: Some(medium()),
                wetness_avg_pct: Some(0.0),
                track_temp_c: Some(30.0),
                fuel_start_l: None,
                fuel_used_l: None,
                energy_start_pct: Some(98.0),
                energy_used_pct: Some(3.5),
                gap_ahead_end_s: None,
                in_garage: false,
                fuel_use_multiplier: None,
                tyre_wear_multiplier: None,
                game_build: None,
                heavy_damage: None,
                lapped_by_faster_class: None,
                class_car_ahead: None,
                wear_pct: None,
                start_s: None,
                wheel_life_start_pct: [None; 4],
                wheel_life_end_pct: [None; 4],
                wheel_force_n: [None; 4],
                wheel_carcass_c: [None; 4],
                wheel_surface_c: [None; 4],
                wheel_optimal_c: [None; 4],
                observed_coast_save_pct: None,
                observed_short_shift: false,
                fuel_saving_active: false,
            }]),
            &mut lap_inbox,
        );
        let mut state2b = state1.clone();
        state2b.at_s = 152.0;
        state2b.fit.cars[1].energy_left_pct = Some(94.5);
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state2b),
                wakes: vec![WakeEvent::LapFinished],
            },
            &mut lap_inbox,
        );
        worker.step(lap_inbox);
        let cached2b = worker.other_fitted.get("GT3").expect("GT3 still cached");
        assert_eq!(Arc::as_ptr(&cached2b.cal), ptr_before);
        assert!((cached2b.cal.rivals[0].fuel.now.mean - 94.5).abs() < 1e-6);

        // Session change clears cached other-class fits
        let mut state3 = state1;
        state3.fit.session.number = 2;
        state3.other_races.clear();
        let mut inbox3 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state3),
                wakes: Vec::new(),
            },
            &mut inbox3,
        );
        worker.step(inbox3);
        assert!(worker.other_fitted.is_empty());
    }

    #[test]
    fn dnf_player_clears_published_strategy_snapshot() {
        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(64), published.clone());
        let state = live("race", 100.0, false);
        let mut inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state.clone()),
                wakes: vec![WakeEvent::PhaseChanged],
            },
            &mut inbox,
        );
        worker.step(inbox);
        while worker.refining() {
            worker.step(Inbox::default());
        }
        assert!(
            lock(&published.strategy).is_some(),
            "active race should publish a strategy snapshot"
        );

        // Player DNFs: race becomes None and finish_status is "dnf"
        let mut dnf_state = state;
        dnf_state.at_s = 120.0;
        dnf_state.race = None;
        dnf_state.fit.cars[0].finish_status = Some("dnf".to_owned());
        let mut dnf_inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(dnf_state),
                wakes: Vec::new(),
            },
            &mut dnf_inbox,
        );
        worker.step(dnf_inbox);
        assert!(
            lock(&published.strategy).is_none(),
            "DNF must clear any previously published StrategySnapshot"
        );
        assert!(worker.search.is_none());
    }

    #[test]
    fn orders_auto_clear_on_stop_and_worse_damage() {
        use crate::engineer::strategy::{
            calibration::LiveDamageInput,
            orders::{CompoundOrder, StintFuelTarget, StopLapOrder},
        };

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        let mut state = live("race", 100.0, false);
        state.fit.live_damage = Some(LiveDamageInput {
            has_bodywork_damage: true,
            body_severity: 2,
            parts_detached: false,
            ignore_pace_loss: false,
            since_lap: 5,
            changed_lap: 5,
            clean_sector_s: vec![31.0, 31.0, 31.0],
            current_sector_s: vec![],
            impact_into_lap_s: None,
        });
        let mut inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state.clone()),
                wakes: vec![WakeEvent::PhaseChanged],
            },
            &mut inbox,
        );
        worker.step(inbox);

        // Apply stint-scoped + race-scoped orders including ignore_damage_pace_loss at severity 2
        let orders = DriverStrategyOrders {
            stint_fuel: BTreeMap::from([
                (1, StintFuelTarget::Push.into()),
                (2, StintFuelTarget::TargetBurn(3.3).into()),
            ]),
            fuel_margin_laps: Some(0.5),
            ignore_damage_pace_loss: Some((2, false)),
            stop_lap: Some(StopLapOrder::ExactLap(14)),
            compound_preference: Some(CompoundOrder::AvoidWet),
            ..DriverStrategyOrders::default()
        };
        lock(&published.orders).orders = orders;
        let mut inbox2 = Inbox::default();
        worker.take(WorkerMsg::OrdersChanged, &mut inbox2);
        worker.step(inbox2);
        assert_eq!(lock(&published.orders).orders.ignore_damage_pace_loss, Some((2, false)));

        // Worse impact (severity 3) clears ignore_damage_pace_loss automatically
        let mut worse = state.clone();
        worse.at_s = 120.0;
        worse.fit.live_damage.as_mut().unwrap().body_severity = 3;
        let mut inbox3 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(worse),
                wakes: vec![WakeEvent::Damage],
            },
            &mut inbox3,
        );
        worker.step(inbox3);
        assert_eq!(lock(&published.orders).orders.ignore_damage_pace_loss, None);

        // Completing pit stop (our_pit_stops = 1 -> stint 2) clears stint 1, stop_lap, compound_preference
        let mut pitted = state;
        pitted.at_s = 160.0;
        pitted.our_pit_stops = 1;
        let mut inbox4 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(pitted),
                wakes: vec![WakeEvent::OurStopFinished],
            },
            &mut inbox4,
        );
        worker.step(inbox4);
        let published_orders = lock(&published.orders);
        assert_eq!(published_orders.current_stint, 2);
        assert!(!published_orders.orders.stint_fuel.contains_key(&1));
        assert_eq!(
            published_orders.orders.stint_fuel.get(&2),
            Some(&super::super::orders::StintFuelSchedule::Constant(
                StintFuelTarget::TargetBurn(3.3)
            ))
        );
        assert_eq!(published_orders.orders.stop_lap, None);
        assert_eq!(published_orders.orders.compound_preference, None);
        assert_eq!(published_orders.orders.fuel_margin_laps, Some(0.5));
    }

    #[test]
    fn pit_stop_completion_clears_stale_strategy_snapshot() {
        let published = Arc::new(Published::default());
        // `PUBLISH_RACES = 64`, while `batch_size = 16` and `max_races = 128`: one `step()`
        // re-roots on the post-stop state and runs 16 races without publishing yet.
        let mut cfg = config(128);
        cfg.batch_size = 16;
        let mut worker = Worker::new(None, cfg, published.clone());
        let mut state = live("race", 100.0, false);
        state.our_pit_stops = 0;

        // Seed a published pre-stop strategy snapshot.
        *lock(&published.strategy) = Some(StrategySnapshot {
            at_s: 100.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: Vec::new(),
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(lock(&published.strategy).is_some());

        // Pit stop completes (our_pit_stops 0 -> 1) with a live post-stop root whose first
        // batch hasn't hit `min_publish_races` yet: stale `at_s = 100.0` snapshot must be gone.
        let mut post_stop = live("race", 150.0, true);
        post_stop.our_pit_stops = 1;
        let mut inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(post_stop),
                wakes: vec![WakeEvent::OurStopFinished],
            },
            &mut inbox,
        );
        worker.step(inbox);

        assert!(
            lock(&published.strategy).is_none(),
            "pit stop completion must clear stale pre-stop StrategySnapshot before first post-stop batch publishes"
        );
    }

    #[test]
    fn pit_stop_counter_before_stop_finished_wake_advances_stint_once() {
        use super::super::orders::{DriverStrategyOrders, StintFuelTarget};

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        let mut state = live("race", 100.0, false);
        state.our_pit_stops = 0;

        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(state.clone()),
                wakes: Vec::new(),
            },
            &mut inbox1,
        );
        worker.step(inbox1);

        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(1, StintFuelTarget::Push.into());
        orders
            .stint_fuel
            .insert(2, StintFuelTarget::TargetBurn(3.3).into());
        lock(&published.orders).orders = orders;
        let mut inbox2 = Inbox::default();
        worker.take(WorkerMsg::OrdersChanged, &mut inbox2);
        worker.step(inbox2);

        // Tick A (in pit box): pit_stops increments 0 -> 1 BEFORE OurStopFinished wake arrives
        let mut in_box = state.clone();
        in_box.at_s = 150.0;
        in_box.our_pit_stops = 1;
        let mut inbox3 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(in_box),
                wakes: Vec::new(),
            },
            &mut inbox3,
        );
        worker.step(inbox3);
        assert_eq!(lock(&published.orders).current_stint, 2);

        // Tick B (pit lane exit): OurStopFinished arrives with pit_stops still 1 — must stay stint 2!
        let mut exited = state;
        exited.at_s = 158.0;
        exited.our_pit_stops = 1;
        let mut inbox4 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(exited),
                wakes: vec![WakeEvent::OurStopFinished],
            },
            &mut inbox4,
        );
        worker.step(inbox4);

        let published_orders = lock(&published.orders);
        assert_eq!(
            published_orders.current_stint, 2,
            "pit stop must advance stint once, not twice"
        );
        assert_eq!(
            published_orders.orders.stint_fuel.get(&2),
            Some(&super::super::orders::StintFuelSchedule::Constant(
                StintFuelTarget::TargetBurn(3.3)
            )),
            "stint 2 order must survive pit exit"
        );
    }

    #[test]
    fn new_session_start_ignores_stale_queued_update_orders() {
        use super::super::orders::{DriverStrategyOrders, StopLapOrder};

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        lock(&published.orders).orders = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::ExactLap(22)),
            ..DriverStrategyOrders::default()
        };
        let mut inbox = Inbox::default();
        worker.take(WorkerMsg::OrdersChanged, &mut inbox);
        worker.take(
            WorkerMsg::Live {
                state: Box::new(live("race", 10.0, false)),
                wakes: Vec::new(),
            },
            &mut inbox,
        );
        worker.step(inbox);
        assert!(
            lock(&published.orders).orders.is_default(),
            "orders queued before a new session start must not leak into the new session"
        );
        // A delayed OrdersChanged arriving on the next step also sees the cleared session orders.
        let mut inbox_next = Inbox::default();
        worker.take(WorkerMsg::OrdersChanged, &mut inbox_next);
        worker.step(inbox_next);
        assert!(lock(&published.orders).orders.is_default());
    }

    #[test]
    fn a_restarted_race_starts_without_the_old_orders_and_stint() {
        use super::super::orders::DriverStrategyOrders;

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        let step = |worker: &mut Worker, at_s: f64, our_pit_stops: u32| {
            let state = Box::new(LiveState {
                our_pit_stops,
                ..live("race", at_s, false)
            });
            let mut inbox = Inbox::default();
            let wakes = Vec::new();
            worker.take(WorkerMsg::Live { state, wakes }, &mut inbox);
            worker.step(inbox);
            let state = lock(&published.orders);
            (state.orders.accept_save_plan, state.current_stint)
        };
        step(&mut worker, 900.0, 1);
        lock(&published.orders).orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        // The clock may step back a little in the same race.
        assert_eq!(step(&mut worker, 899.5, 1), (true, 2));
        // The same session with its clock further back is the race restarted.
        assert_eq!(step(&mut worker, 5.0, 0), (false, 1));
        lock(&published.orders).orders.accept_save_plan = true;

        // Restarted while the worker was busy: the burst holds the end of the old race too, and the
        // new one is already past where the worker last saw the old one.
        let mut inbox = Inbox::default();
        for (at_s, wakes) in [
            (900.0, vec![WakeEvent::OurStopFinished, WakeEvent::LapFinished]),
            (0.0, Vec::new()),
            (7.0, vec![WakeEvent::PhaseChanged]),
        ] {
            let state = Box::new(live("race", at_s, false));
            worker.take(WorkerMsg::Live { state, wakes }, &mut inbox);
        }
        assert!(!inbox.our_stop_finished && !inbox.our_lap);
        assert!(matches!(inbox.wake, Some(WakeEvent::PhaseChanged)));
        worker.step(inbox);
        assert!(!lock(&published.orders).orders.accept_save_plan);
    }

    #[test]
    fn orders_changed_wakeup_after_pit_stop_clear_cannot_resurrect_stint1_orders() {
        use super::super::orders::StopLapOrder;

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        let mut s1 = live("race", 100.0, false);
        s1.our_pit_stops = 0;
        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s1.clone()),
                wakes: Vec::new(),
            },
            &mut inbox1,
        );
        worker.step(inbox1);

        // Concurrent modify_orders sets stop_lap on stint 1 + fuel_margin_laps, and queues OrdersChanged.
        {
            let mut st = lock(&published.orders);
            st.orders.stop_lap = Some(StopLapOrder::ExactLap(15));
            st.orders.fuel_margin_laps = Some(0.5);
        }
        // Step 2: Live pit stop arrives before the OrdersChanged wakeup is drained.
        let mut s2 = s1;
        s2.at_s = 160.0;
        s2.our_pit_stops = 1;
        let mut inbox2 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s2),
                wakes: vec![WakeEvent::OurStopFinished],
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        assert_eq!(lock(&published.orders).orders.stop_lap, None);
        assert_eq!(lock(&published.orders).orders.fuel_margin_laps, Some(0.5));

        // Step 3: Delayed OrdersChanged arrives after pit stop cleared stint 1 — must NOT
        // resurrect stop_lap and must preserve fuel_margin_laps!
        let mut inbox3 = Inbox::default();
        worker.take(WorkerMsg::OrdersChanged, &mut inbox3);
        worker.step(inbox3);
        assert_eq!(lock(&published.orders).orders.stop_lap, None);
        assert_eq!(lock(&published.orders).orders.fuel_margin_laps, Some(0.5));
    }

    #[test]
    fn modify_orders_rolls_back_shared_state_on_validation_error() {
        use super::super::orders::{DriverStrategyOrders, StopLapOrder};

        let published = Arc::new(Published::default());
        let (send, _recv) = mpsc::channel();
        let handle = Handle {
            send,
            published: published.clone(),
            thread: None,
        };
        handle
            .modify_orders(|o, _| {
                o.stop_lap = Some(StopLapOrder::ExactLap(25));
                Ok(())
            })
            .unwrap();

        // A failing closure that mutates `o` partway through MUST leave `published.orders` intact.
        let err = handle.modify_orders(|o, _| -> anyhow::Result<()> {
            *o = DriverStrategyOrders::default();
            anyhow::bail!("validation failed after clear_all")
        });
        assert!(err.is_err());
        assert_eq!(
            handle.orders().stop_lap,
            Some(StopLapOrder::ExactLap(25)),
            "failed modify_orders must not leave half-applied mutations in shared state"
        );
    }

    #[test]
    fn pit_stop_and_retirement_clear_auto_save_adopted_and_prev_advisory() {
        use super::super::{Move, SaveGoal, StintFuelPlan};

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        let mut s1 = live("race", 100.0, false);
        s1.our_pit_stops = 0;
        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s1.clone()),
                wakes: Vec::new(),
            },
            &mut inbox1,
        );
        worker.step(inbox1);

        // Adopt saving and build advisory hold count on stint 1.
        let mut inbox_adopt = Inbox::default();
        worker.take(WorkerMsg::SetAutoSaveAdopted(true), &mut inbox_adopt);
        worker.step(inbox_adopt);
        worker.prev_advisory = Some((
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 3.0),
            },
            3,
        ));
        assert!(worker.auto_save_adopted);
        assert!(published.auto_save_adopted.load(Ordering::Acquire));

        // Pit stop finishes -> must clear both `auto_save_adopted` and `prev_advisory`.
        let mut s2 = s1.clone();
        s2.at_s = 160.0;
        s2.our_pit_stops = 1;
        let mut inbox2 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s2.clone()),
                wakes: vec![WakeEvent::OurStopFinished],
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        assert!(
            !worker.auto_save_adopted && !published.auto_save_adopted.load(Ordering::Acquire),
            "pit stop must clear auto_save_adopted in worker and published state"
        );
        assert!(
            worker.prev_advisory.is_none(),
            "pit stop must clear prev_advisory so stint 2 starts at held_for = 1"
        );

        // Re-adopt on stint 2, then retire to garage -> must also clear both.
        let mut inbox_adopt2 = Inbox::default();
        worker.take(WorkerMsg::SetAutoSaveAdopted(true), &mut inbox_adopt2);
        worker.step(inbox_adopt2);
        worker.prev_advisory = Some((
            Move::StayOutSave {
                goal: SaveGoal::SkipFinalSplash,
                plan: StintFuelPlan::single_stint(2, 2.5),
            },
            2,
        ));
        let mut s_dnf = s2;
        s_dnf.at_s = 240.0;
        s_dnf.race = None;
        if let Some(us) = s_dnf.fit.cars.iter_mut().find(|c| c.is_player) {
            us.in_garage = true;
        }
        let mut inbox_dnf = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s_dnf),
                wakes: Vec::new(),
            },
            &mut inbox_dnf,
        );
        worker.step(inbox_dnf);
        assert!(
            !worker.auto_save_adopted && !published.auto_save_adopted.load(Ordering::Acquire),
            "retirement must clear auto_save_adopted"
        );
        assert!(
            worker.prev_advisory.is_none(),
            "retirement must clear prev_advisory"
        );
    }

    #[test]
    fn first_fuel_profile_coalesced_after_initial_live_is_not_dropped() {
        use crate::engineer::tool::derived::fuel_save::{CurvePoint, FuelSaveProfile};

        let sample_profile = |s_max: f64| FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: s_max,
                    dt_ideal_s: 0.2,
                    dt_fixed_s: 0.4,
                },
            ],
            s_max,
            ranked_zones: Vec::new(),
            uses_energy: false,
            lap_burn: 5.0,
            wot_burn_rate: 0.05,
        };

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published);

        // Session 1 starts with Live followed by FuelProfile in the same drained batch.
        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(live("race-1", 100.0, false)),
                wakes: Vec::new(),
            },
            &mut inbox1,
        );
        worker.take(WorkerMsg::FuelProfile(sample_profile(5.0)), &mut inbox1);
        worker.step(inbox1);
        assert_eq!(
            worker.fuel_profile.as_ref().map(|p| p.s_max),
            Some(5.0),
            "first FuelProfile arriving after initial Live in the same batch must not be dropped"
        );

        // Old session FuelProfile followed by new session Live (no new profile yet) must NOT leak.
        let mut inbox2 = Inbox::default();
        worker.take(WorkerMsg::FuelProfile(sample_profile(7.0)), &mut inbox2);
        worker.take(
            WorkerMsg::Live {
                state: Box::new(live("race-2", 10.0, false)),
                wakes: Vec::new(),
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        assert!(
            worker.fuel_profile.is_none(),
            "stale FuelProfile from prior session before new-session Live must not leak"
        );

        // Nor may the old race's when the same session restarts.
        for (at_s, profile) in [(900.0, Some(7.0)), (5.0, None)] {
            let mut inbox = Inbox::default();
            if at_s < 900.0 {
                worker.take(WorkerMsg::FuelProfile(sample_profile(8.0)), &mut inbox);
            }
            let (state, wakes) = (Box::new(live("race-2", at_s, false)), Vec::new());
            worker.take(WorkerMsg::Live { state, wakes }, &mut inbox);
            if let Some(s_max) = profile {
                worker.take(WorkerMsg::FuelProfile(sample_profile(s_max)), &mut inbox);
            }
            worker.step(inbox);
            assert_eq!(worker.fuel_profile.as_ref().map(|p| p.s_max), profile);
        }
    }

    #[test]
    fn drive_through_preserves_auto_save_adopted_and_box_now_does_not_mark_stint1_final() {
        use super::super::orders::{DriverStrategyOrders, StintFuelTarget};
        use super::super::search::{Expected, PlanSummary, StopForecast, StopTyreAction, StrategySnapshot};
        use super::super::{FuelTarget, Move, PitServiceChoice};

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, config(16), published.clone());
        let mut s1 = live("race", 100.0, false);
        s1.our_pit_stops = 0;
        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s1.clone()),
                wakes: Vec::new(),
            },
            &mut inbox1,
        );
        worker.step(inbox1);

        // Adopt saving on stint 1.
        let mut inbox_adopt = Inbox::default();
        worker.take(WorkerMsg::SetAutoSaveAdopted(true), &mut inbox_adopt);
        worker.step(inbox_adopt);
        assert!(worker.auto_save_adopted);

        // Serve a drive-through penalty (`OurStopFinished` arrives, `our_pit_stops` stays 0):
        // must NOT clear `auto_save_adopted` because stint 1 did not end!
        let mut s_dt = s1;
        s_dt.at_s = 160.0;
        s_dt.our_pit_stops = 0;
        let mut inbox_dt = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(s_dt),
                wakes: vec![WakeEvent::OurStopFinished],
            },
            &mut inbox_dt,
        );
        worker.step(inbox_dt);
        assert!(
            worker.auto_save_adopted && published.auto_save_adopted.load(Ordering::Acquire),
            "drive-through penalty (OurStopFinished with unchanged pit_stops) must NOT clear auto_save_adopted"
        );

        // Handle::fuel_saving_active() must not misclassify stint 1 as final when BoxNow(follows: None)
        // leads plans[0] while StayOut still has `follows: Some(lap 20)`.
        published.auto_save_adopted.store(false, Ordering::Release);
        {
            let mut st = lock(&published.orders);
            st.orders = DriverStrategyOrders {
                default_fuel: StintFuelTarget::Push.into(),
                final_stint_fuel: Some(StintFuelTarget::SavePct(3.0).into()),
                ..DriverStrategyOrders::default()
            };
            st.current_stint = 1;
        }
        *lock(&published.strategy) = Some(StrategySnapshot {
            at_s: 200.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 2,
            plans: vec![
                PlanSummary {
                    r#move: Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
                    rank: 1,
                    expected: Expected {
                        races: 64,
                        pos_mean: 1.0,
                        pos_p10: 1.0,
                        pos_p90: 1.0,
                        laps_mean: 20.0,
                        stops_mean: 1.0,
                        time_s_mean: 1000.0,
                        time_s_p10: 995.0,
                        time_s_p90: 1005.0,
                        p_dry: 0.0,
                        p_out_of_tyres: 0.0,
                    },
                    lead_over_next: None,
                    lead_over_distinct_call: None,
                    leaves_on_wets: None,
                    lead_over_stay_out: None,
                    stay_out_over_dry_cap: false,
                    lead_over_other_kind: None,
                    held_for: 2,
                    hinges_on: Vec::new(),
                    follows: None,
                    outlap_traffic: None,
                },
                PlanSummary {
                    r#move: Move::StayOut,
                    rank: 2,
                    expected: Expected {
                        races: 64,
                        pos_mean: 2.0,
                        pos_p10: 1.0,
                        pos_p90: 3.0,
                        laps_mean: 20.0,
                        stops_mean: 1.0,
                        time_s_mean: 1005.0,
                        time_s_p10: 1000.0,
                        time_s_p90: 1010.0,
                        p_dry: 0.0,
                        p_out_of_tyres: 0.0,
                    },
                    lead_over_next: None,
                    lead_over_distinct_call: None,
                    leaves_on_wets: None,
                    lead_over_stay_out: None,
                    stay_out_over_dry_cap: false,
                    lead_over_other_kind: None,
                    held_for: 0,
                    hinges_on: Vec::new(),
                    follows: Some(StopForecast {
                        share: 0.9,
                        lap_p10: 19,
                        lap_median: 20,
                        lap_p90: 21,
                        compound: super::super::Compound::from_name("Medium"),
                        compound_share: 0.9,
                        tyre_action: StopTyreAction::FullSet,
                    }),
                    outlap_traffic: None,
                },
            ],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let (send, _recv) = mpsc::channel();
        let handle = Handle {
            send,
            published,
            thread: None,
        };
        assert!(
            !handle.fuel_saving_active(),
            "BoxNow(follows: None) on stint 1 must not trigger final_stint_fuel in Handle::fuel_saving_active()"
        );
    }

    #[test]
    fn material_live_class_stop_triggers_reroot_while_identical_finalized_overwrite_does_not() {
        let mut worker = Worker::new(None, SearchConfig::default(), Arc::new(Published::default()));
        let mut inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(live("race", 100.0, false)),
                wakes: vec![],
            },
            &mut inbox,
        );
        worker.step(inbox);
        assert!(worker.search.is_some());
        // Advance search slightly so we can detect whether a re-root resets `races_done` back to 16
        worker.search.as_mut().unwrap().session.run_batch(4);
        assert_eq!(worker.search.as_ref().unwrap().session.races_done(), 20);

        let provisional = PitStopRecord {
            session: SessionId {
                session_type: "race".into(),
                number: 1,
            },
            track: "Imola".into(),
            class: "LMP2".into(),
            vehicle_id: BEHIND,
            is_player: false,
            lap: 10,
            stationary_s: Some(40.0),
            fuel_added_l: None,
            energy_added_pct: None,
            compound_before: Some(medium()),
            compound_after: Some(medium()),
            corners_changed: None,
            repaired: Some(false),
        };

        // 1. Provisional stop for our class triggers re-root
        let mut inbox1 = Inbox::default();
        worker.take(WorkerMsg::Stops(vec![provisional.clone()]), &mut inbox1);
        assert!(inbox1.new_class_stops);
        worker.step(inbox1);
        assert_eq!(
            worker.search.as_ref().unwrap().session.races_done(),
            16, // reroot resets to 0 then step() calls refine() once (batch_size = 16)
            "provisional stop must re-root the search"
        );
        worker.search.as_mut().unwrap().session.run_batch(4);
        let before_dup = worker.search.as_ref().unwrap().session.races_done();

        // 2. Identical finalized overwrite (stationary within 1.5 s, same compound/repaired) does NOT re-root
        let mut finalized_same = provisional.clone();
        finalized_same.stationary_s = Some(40.5);
        let mut inbox2 = Inbox::default();
        worker.take(WorkerMsg::Stops(vec![finalized_same]), &mut inbox2);
        assert!(!inbox2.new_class_stops);
        worker.step(inbox2);
        assert!(
            worker.search.as_ref().unwrap().session.races_done() >= before_dup,
            "identical finalized overwrite must not re-root the search"
        );

        // 3. Material finalized update (repaired flipped) DOES re-root
        let mut finalized_changed = provisional.clone();
        finalized_changed.repaired = Some(true);
        let mut inbox3 = Inbox::default();
        worker.take(WorkerMsg::Stops(vec![finalized_changed]), &mut inbox3);
        assert!(inbox3.new_class_stops);
        worker.step(inbox3);
        assert_eq!(
            worker.search.as_ref().unwrap().session.races_done(),
            16,
            "materially changed finalized stop must re-root"
        );

        // 4. Digest stops never set new_class_stops
        let mut inbox4 = Inbox::default();
        worker.take(
            WorkerMsg::Digest(LapDigest {
                source: "earlier.db".into(),
                laps: Vec::new(),
                stops: vec![PitStopRecord {
                    lap: 5,
                    ..provisional
                }],
            }),
            &mut inbox4,
        );
        assert!(!inbox4.new_class_stops, "Digest stops must never set new_class_stops");
    }

    #[test]
    fn orders_state_tracks_stint_start_lap_across_pit_stop_mid_race_join_and_restart() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, SearchConfig::default(), published.clone());

        // 1. Mid-race join in Stint 2 starting on lap 26 (currently on lap 28)
        let mut join = live("race", 2500.0, false);
        join.our_pit_stops = 1;
        join.our_stint_start_lap = 26;
        join.fit.cars[0].laps_completed = 27; // 1-based lap 28
        let mut inbox = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(join),
                wakes: vec![],
            },
            &mut inbox,
        );
        worker.step(inbox);
        {
            let state = lock(&published.orders);
            assert_eq!(state.current_stint, 2);
            assert_eq!(state.stint_start_lap, 26);
            assert_eq!(state.current_lap, 28);
        }

        // 2. Race restart resets stint_start_lap back to 1
        let mut restart = live("race", 10.0, false);
        restart.our_pit_stops = 0;
        restart.our_stint_start_lap = 1;
        restart.fit.cars[0].laps_completed = 4; // 1-based lap 5
        let mut inbox2 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(restart),
                wakes: vec![],
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        {
            let state = lock(&published.orders);
            assert_eq!(state.current_stint, 1);
            assert_eq!(state.stint_start_lap, 1);
            assert_eq!(state.current_lap, 5);
        }

        // 3. Opening Push phase [Push UntilRaceLap(8), SavePct(6)] -> fuel_saving_active() is false on L5, true on L8
        let (send, _recv) = mpsc::channel();
        let handle = Handle {
            send,
            published: published.clone(),
            thread: None,
        };
        handle
            .modify_orders(|orders, ctx| {
                assert_eq!(ctx.current_stint, 1);
                assert_eq!(ctx.current_lap, 5);
                assert_eq!(ctx.stint_start_lap, 1);
                orders.stint_fuel.insert(
                    1,
                    StintFuelSchedule::phases(vec![
                        FuelPhase {
                            target: StintFuelTarget::Push,
                            bound: Some(PhaseBound::UntilRaceLap(8)),
                        },
                        FuelPhase {
                            target: StintFuelTarget::SavePct(6.0),
                            bound: None,
                        },
                    ])
                    .unwrap(),
                );
                Ok(())
            })
            .unwrap();
        assert!(
            !handle.fuel_saving_active(),
            "opening Push phase on L5 must report fuel_saving_active() == false"
        );
        lock(&published.orders).current_lap = 8;
        assert!(
            handle.fuel_saving_active(),
            "saving phase on L8 must report fuel_saving_active() == true"
        );
    }

    #[test]
    fn stint_2_to_3_pre_sf_pit_box_does_not_keep_stale_stint_2_start_lap() {
        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, SearchConfig::default(), published.clone());

        // Stint 2 started on lap 20.
        let mut st2 = live("race", 2000.0, false);
        st2.our_pit_stops = 1;
        st2.our_stint_start_lap = 20;
        st2.fit.cars[0].laps_completed = 24;
        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st2),
                wakes: vec![],
            },
            &mut inbox1,
        );
        worker.step(inbox1);
        assert_eq!(worker.our_stint, 2);
        assert_eq!(worker.our_stint_start_lap, 20);

        // Pit box on lap 40: pit_stops increments to 2 (Stint 3) BEFORE S/F creates the Stint 3
        // row, so live.our_stint_start_lap is still 20. Worker must advance to lap 40, not stay 20!
        let mut st3 = live("race", 3600.0, false);
        st3.our_pit_stops = 2;
        st3.our_stint_start_lap = 20;
        st3.fit.cars[0].laps_completed = 39; // 1-based lap 40
        let mut inbox2 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st3),
                wakes: vec![],
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        assert_eq!(worker.our_stint, 3);
        assert_eq!(
            worker.our_stint_start_lap, 40,
            "stint 2->3 pre-S/F pit box must not retain stale stint 2 start lap 20"
        );

        // Second pre-S/F tick (~1 s later, still before S/F): `stint_advanced` is now false,
        // `live.our_stint_start_lap` is still 20 -> must NOT revert back to 20!
        let mut st3_tick2 = live("race", 3601.0, false);
        st3_tick2.our_pit_stops = 2;
        st3_tick2.our_stint_start_lap = 20;
        st3_tick2.fit.cars[0].laps_completed = 39;
        let mut inbox3 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st3_tick2),
                wakes: vec![],
            },
            &mut inbox3,
        );
        worker.step(inbox3);
        assert_eq!(
            worker.our_stint_start_lap, 40,
            "second pre-S/F tick must keep stint 3 start lap 40 instead of reverting to 20"
        );

        // Post-S/F tick: `stints` row created with start lap 41 -> advances cleanly to 41.
        let mut st3_post_sf = live("race", 3610.0, false);
        st3_post_sf.our_pit_stops = 2;
        st3_post_sf.our_stint_start_lap = 41;
        st3_post_sf.fit.cars[0].laps_completed = 40;
        let mut inbox4 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st3_post_sf),
                wakes: vec![],
            },
            &mut inbox4,
        );
        worker.step(inbox4);
        assert_eq!(
            worker.our_stint_start_lap, 41,
            "post-S/F tick must advance stint 3 start lap to 41"
        );
    }

    #[test]
    fn drive_through_in_stint_2_does_not_restart_stint_start_lap_or_poison_stint_3() {
        let published = Arc::new(Published::default());
        let mut worker = Worker::new(None, SearchConfig::default(), published.clone());

        // Stint 2 started on lap 20.
        let mut st2 = live("race", 2000.0, false);
        st2.our_pit_stops = 1;
        st2.our_stint_start_lap = 20;
        st2.fit.cars[0].laps_completed = 24;
        let mut inbox1 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st2),
                wakes: vec![],
            },
            &mut inbox1,
        );
        worker.step(inbox1);
        assert_eq!(worker.our_stint, 2);
        assert_eq!(worker.our_stint_start_lap, 20);

        // Drive-through on lap 25: `stints` opens a new row with start_lap = 26, but
        // `our_pit_stops` stays 1 -> our_stint_start_lap must stay 20!
        let mut dt = live("race", 2600.0, false);
        dt.our_pit_stops = 1;
        dt.our_stint_start_lap = 26;
        dt.fit.cars[0].laps_completed = 25;
        let mut inbox2 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(dt),
                wakes: vec![],
            },
            &mut inbox2,
        );
        worker.step(inbox2);
        assert_eq!(worker.our_stint, 2);
        assert_eq!(
            worker.our_stint_start_lap, 20,
            "drive-through in stint 2 must not restart stint_start_lap to 26"
        );

        // Later real pit stop on lap 40 (pre-S/F): `live.our_stint_start_lap` is still 26 from
        // the earlier drive-through. Must fall back to 40, NOT adopt stale 26!
        let mut st3_pre = live("race", 3600.0, false);
        st3_pre.our_pit_stops = 2;
        st3_pre.our_stint_start_lap = 26;
        st3_pre.fit.cars[0].laps_completed = 39; // 1-based lap 40
        let mut inbox3 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st3_pre),
                wakes: vec![],
            },
            &mut inbox3,
        );
        worker.step(inbox3);
        assert_eq!(worker.our_stint, 3);
        assert_eq!(
            worker.our_stint_start_lap, 40,
            "real pit stop after an earlier drive-through must fall back to lap 40, not stale 26"
        );

        // Post-S/F on lap 41 -> advances cleanly to 41.
        let mut st3_post = live("race", 3610.0, false);
        st3_post.our_pit_stops = 2;
        st3_post.our_stint_start_lap = 41;
        st3_post.fit.cars[0].laps_completed = 40;
        let mut inbox4 = Inbox::default();
        worker.take(
            WorkerMsg::Live {
                state: Box::new(st3_post),
                wakes: vec![],
            },
            &mut inbox4,
        );
        worker.step(inbox4);
        assert_eq!(
            worker.our_stint_start_lap, 41,
            "post-S/F tick must finalize stint 3 start lap to 41"
        );

        // Box-after-S/F normal ordering: S/F opens stint row 61 on tick before pit_stops rises to
        // 3, then pit_stops rises on lap 61, then a later drive-through on lap 70 opens row 71.
        // `stint_start_provisional` must NOT stick true, so stint 4 must stay at 61!
        let step_live = |w: &mut Worker, t: f64, stops: u32, start_lap: u32, completed: i64| {
            let mut l = live("race", t, false);
            l.our_pit_stops = stops;
            l.our_stint_start_lap = start_lap;
            l.fit.cars[0].laps_completed = completed;
            let mut inbox = Inbox::default();
            w.take(
                WorkerMsg::Live {
                    state: Box::new(l),
                    wakes: vec![],
                },
                &mut inbox,
            );
            w.step(inbox);
        };
        step_live(&mut worker, 5400.0, 2, 61, 60); // crossed S/F in pit lane on lap 61 before box
        assert_eq!(worker.our_stint_start_lap, 41);
        step_live(&mut worker, 5410.0, 3, 61, 60); // pit_stops rises in box on lap 61
        assert_eq!(worker.our_stint, 4);
        assert_eq!(worker.our_stint_start_lap, 61);
        step_live(&mut worker, 6300.0, 3, 71, 70); // drive-through on lap 70 opens row 71
        assert_eq!(
            worker.our_stint_start_lap, 61,
            "drive-through after box-after-S/F stop must not restart stint 4 start lap to 71"
        );

        // Reverse ordering: pit_stops rises on lap 81 before stints flushes row 81, then row 81
        // arrives, then a drive-through opens row 91 -> must stay 81!
        step_live(&mut worker, 7200.0, 4, 71, 80); // pit_stops rises on lap 81 while live still 71
        assert_eq!(worker.our_stint_start_lap, 81);
        step_live(&mut worker, 7205.0, 4, 81, 80); // stints flushes row 81 -> clears provisional
        assert_eq!(worker.our_stint_start_lap, 81);
        step_live(&mut worker, 8100.0, 4, 91, 90); // drive-through opens row 91 -> must stay 81
        assert_eq!(
            worker.our_stint_start_lap, 81,
            "drive-through after reverse-ordered stop must not restart stint 5 start lap to 91"
        );

        // Mid-race join while inside the pit box pre-S/F: fresh worker sees pit_stops=2, stale
        // start=20, live_lap=40, in_pit_lane=true -> provisional 40, then finalizes to 41 post-S/F.
        let published_join = Arc::new(Published::default());
        let mut join_worker = Worker::new(None, SearchConfig::default(), published_join);
        let mut j1 = live("race", 3600.0, false);
        j1.our_pit_stops = 2;
        j1.our_in_pit_lane = true;
        j1.our_stint_start_lap = 20;
        j1.fit.cars[0].laps_completed = 39; // 1-based lap 40
        let mut jinbox1 = Inbox::default();
        join_worker.take(
            WorkerMsg::Live {
                state: Box::new(j1),
                wakes: vec![],
            },
            &mut jinbox1,
        );
        join_worker.step(jinbox1);
        assert_eq!(join_worker.our_stint_start_lap, 40);
        step_live(&mut join_worker, 3610.0, 2, 41, 40);
        assert_eq!(
            join_worker.our_stint_start_lap, 41,
            "joining mid-race in pit box pre-S/F must finalize to post-S/F lap 41"
        );
    }
}
