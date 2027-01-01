//! Feeds the strategy engine from the derived thread, and mirrors what it publishes into
//! `strategy_now`.
//!
//! Every tick it reads a few signals: our last lap, our damage, the session's phase and full-course
//! yellow, the weather, and each car's pit state. A change that matters since the last tick is a
//! wake-up. On a wake-up it refreshes the tables of how things are now; otherwise it waits for the
//! thread's own refresh (the progress snapshot's, once a second). Either way it then sends the
//! worker the laps and stops written since, then the live state: the worker re-roots its search on
//! wake-ups only, so the state in between costs it nothing but a copy, and the newest is at hand
//! for the next one.
//!
//! Laps are found by triggers on `lap_stats` and `lap_wheel_stats`, which note every row written or
//! rewritten (an official time, a lap turned invalid, the tables read again), so a lap is sent
//! again whenever it changes. The thread writes the session's laps as it first catches up with the
//! recording, so Bono started mid-session replays the session into the pool. Only the current
//! session's: the derived tables don't hold the earlier sessions' laps of every car.

use super::*;
use rusqlite::OptionalExtension;
use crate::engineer::{
    proactive::ProactiveThresholds,
    strategy::{
        CORNER_NAMES, Compound, CornerTyre, FuelTarget, LeadDelta, Move, PitServiceChoice,
        RivalPit, TyreInventory, WakeEvent,
        calibration::{
            CalibrationSnapshot, CarAhead, CarNow, FitContext, LapRow, LiveDamageInput,
            NEW_TYRE_LIFE_PCT, PaceSource, PitStopRecord, SessionId, TRAFFIC_CLOSE_S,
            UNKNOWN_TANK_L, fitted_life,
        },
        priors::ShippedPriors,
        search::{
            CustomPlan, CustomPlanResult, DEFAULT_STAY_OUT_MIN_TIME_S, Expected, MIN_POS_DIFF,
            PlanSummary, RivalStopSummary, StopForecast, StopTyreAction, StrategySnapshot, Trigger,
        },
        simulator::{CarSimState, RaceLength, RaceState},
        worker::{Handle, LiveState, OtherClassRoot, WorkerMsg},
    },
    weather::scenario::WeatherState,
};

/// Estimated remaining pit time (s) for an other-class car already entering/stopped/exiting its
/// box at root (half an average ~50 s full stop)
const ROOT_PIT_BOX_REMAINING_S: f64 = 25.0;
/// Estimated remaining pit-lane exit time (s) for an other-class car with `in_pit_lane = 1` and
/// `pit_state = NULL` / `"none"` (LMU pit-lane exit after leaving the box)
const ROOT_PIT_EXIT_REMAINING_S: f64 = 10.0;

/// Our worst mechanical damage (0–1) wakes the engine each time it rises past another step of this.
/// In LMU recordings it moves only at impacts, a hard one adding 5–15%
const DAMAGE_STEP: f64 = 0.05;
/// A tyre's life rising by more than this (%) over two laps is a new set
const NEW_SET_PCT: f64 = 1.0;
/// A car in the pit lane below this speed (m/s) is stopped in its box. Its first and last rows
/// below it bound the stop: in LMU recordings the stop's span moves by under a second between 0.3
/// and 3 m/s, while the speed jitters up to about 0.6 m/s on the jacks
pub(super) const STOPPED_MS: f64 = 1.0;
/// Off the circuit this long over a lap (s), it was an excursion: running wide at an exit takes
/// under a second
const OFF_TRACK_S: f64 = 1.0;
/// Each car's pairs of laps `i`, `o` (`o` the later) over which its tyres' life rose by more than
/// `?2` ([`NEW_SET_PCT`]) from the start of `i` to the end of `o`: a new set fitted at a stop on
/// `i`'s end. The box sits before the line on some tracks (Imola) and after it on others, so the
/// set goes on during the in lap or the out lap; from the in lap's start to the out lap's end it
/// shows either way. The rows a query adds its own conditions to, `?1` the car
const NEW_SET: &str = "FROM lap_wheel_stats o JOIN lap_wheel_stats i \
     ON i.vehicle_id = o.vehicle_id AND i.wheel = o.wheel AND i.lap = o.lap - 1 \
     WHERE o.vehicle_id = ?1";

/// Notes every lap whose row is written or rewritten, for [`Feed`] to send. Temporary, so it stays
/// out of the tables the model is told about, and written in the same transaction as the laps: a
/// tick rolled back takes its notes with it
const TRIGGERS: &str = "
CREATE TEMP TABLE IF NOT EXISTS strategy_laps (
    vehicle_id INTEGER NOT NULL, lap INTEGER NOT NULL, PRIMARY KEY (vehicle_id, lap)
) WITHOUT ROWID;
CREATE TEMP TRIGGER IF NOT EXISTS strategy_lap_written AFTER INSERT ON lap_stats
BEGIN INSERT OR IGNORE INTO strategy_laps VALUES (NEW.vehicle_id, NEW.lap); END;
CREATE TEMP TRIGGER IF NOT EXISTS strategy_lap_changed AFTER UPDATE ON lap_stats
BEGIN INSERT OR IGNORE INTO strategy_laps VALUES (NEW.vehicle_id, NEW.lap); END;
CREATE TEMP TRIGGER IF NOT EXISTS strategy_wheel_written AFTER INSERT ON lap_wheel_stats
BEGIN INSERT OR IGNORE INTO strategy_laps VALUES (NEW.vehicle_id, NEW.lap); END;
CREATE TEMP TRIGGER IF NOT EXISTS strategy_wheel_changed AFTER UPDATE ON lap_wheel_stats
BEGIN INSERT OR IGNORE INTO strategy_laps VALUES (NEW.vehicle_id, NEW.lap); END;
";

/// What the feed compares from one tick to the next
#[derive(Clone, Debug, Default, PartialEq)]
struct Signals {
    /// Our last lap over
    our_lap: Option<i64>,
    /// The session's `phase` and `full_course_yellow`
    phase: (Option<String>, Option<String>),
    /// The rain level and wetness step (indexes into `LEVELS` and `STEPS`)
    rain_level: Option<u8>,
    wetness_step: Option<u8>,
    /// When the latest weather change unlikely on both scores was scored
    surprise_at: Option<f64>,
    damage: Damage,
    /// Each car's `pit_state`
    pit: BTreeMap<i64, String>,
}

/// Our damage, as far as it wakes the engine
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Damage {
    flat: bool,
    detached: bool,
    parts: bool,
    /// Our bodywork damage summed over the zones (see [`severity`]): a hit to another zone adds
    /// to it, where the worst zone may already be at 2
    body: i64,
    /// Our worst mechanical damage, in whole [`DAMAGE_STEP`]s
    steps: i64,
}

/// What changed from `before` to `now` that wakes the engine: `us` our vehicle, `class` our class
/// rivals'
fn wakes(before: &Signals, now: &Signals, us: i64, class: &BTreeSet<i64>) -> Vec<WakeEvent> {
    let mut wakes = Vec::new();
    if now.our_lap > before.our_lap && before.our_lap.is_some() {
        wakes.push(WakeEvent::LapFinished);
    }
    let (b, n) = (before.damage, now.damage);
    if (n.flat && !b.flat)
        || (n.detached && !b.detached)
        || (n.parts && !b.parts)
        || n.body > b.body
        || n.steps > b.steps
    {
        wakes.push(WakeEvent::Damage);
    }
    if now.phase != before.phase {
        wakes.push(WakeEvent::PhaseChanged);
    }
    if (now.rain_level, now.wetness_step) != (before.rain_level, before.wetness_step) {
        wakes.push(WakeEvent::WeatherChanged);
    }
    if now.surprise_at.is_some() && now.surprise_at != before.surprise_at {
        wakes.push(WakeEvent::WeatherSurprise);
    }
    for (&vehicle_id, state) in &now.pit {
        let Some(old) = before.pit.get(&vehicle_id) else {
            continue;
        };
        if vehicle_id == us {
            if matches!(old.as_str(), "entering" | "exiting") && state == "none" {
                wakes.push(WakeEvent::OurStopFinished);
            }
        } else if class.contains(&vehicle_id)
            && now.phase.0.as_deref() != Some("over")
            && let Some(pit) = rival_pit(old, state)
        {
            wakes.push(WakeEvent::RivalPitStateChanged { vehicle_id, pit });
        }
    }
    wakes
}

/// A rival's pit state going from `old` to `new`, as [`RivalPit`] reads LMU's: a request from
/// none; the entry at `entering`, or at `exiting` (the car in its box) when the entry wasn't seen;
/// and back to `none`, the stop done or the request cancelled. LMU's `pit_state` is NULL from the
/// box to the lane's end, which [`Followed::read_rows`] passes over
fn rival_pit(old: &str, new: &str) -> Option<RivalPit> {
    match (old, new) {
        ("none", "requested") => Some(RivalPit::Requested),
        ("none" | "requested", "entering" | "exiting") => Some(RivalPit::Entered),
        ("requested" | "entering" | "exiting", "none") => Some(RivalPit::Left),
        _ => None,
    }
}

/// A rival's pit request is woken for once it has stood this long. Rivals in LMU often toggle a
/// request on and off, up to some 15 s apart, and every wake re-roots (and aborts) the search. A
/// real stop is woken for at its entry whatever the request did, so holding the request back only
/// delays the search seeing it
const REQUEST_HOLD: Duration = Duration::from_secs(20);

/// Holds rivals' pit requests back from the wakes until they have stood [`REQUEST_HOLD`], so a
/// request cancelled before then wakes nothing, nor does its cancelling
#[derive(Default)]
struct RequestHold {
    /// Rivals requesting that weren't woken for yet, and when each was first seen to
    waiting: BTreeMap<i64, Instant>,
}

impl RequestHold {
    /// `wakes` as they go on to the worker at `now`: every wake but a rival's request and its
    /// cancelling, which go only once the request has stood [`REQUEST_HOLD`]. Entries and exits
    /// go at once. `over`: the leader has finished, when rivals' pit changes wake nothing
    fn filter(&mut self, wakes: Vec<WakeEvent>, now: Instant, over: bool) -> Vec<WakeEvent> {
        let mut kept = Vec::with_capacity(wakes.len());
        for wake in wakes {
            let WakeEvent::RivalPitStateChanged { vehicle_id, pit } = wake else {
                kept.push(wake);
                continue;
            };
            match pit {
                RivalPit::Requested => {
                    self.waiting.insert(vehicle_id, now);
                }
                RivalPit::Entered => {
                    self.waiting.remove(&vehicle_id);
                    kept.push(wake);
                }
                // Out of a request not woken for, it's a cancelling nobody needs telling of; else
                // the stop done, or a request cancelled that was woken for
                RivalPit::Left => {
                    if self.waiting.remove(&vehicle_id).is_none() {
                        kept.push(wake);
                    }
                }
            }
        }
        if over {
            self.waiting.clear();
        }
        let due: Vec<i64> = (self.waiting.iter())
            .filter(|(_, since)| now.saturating_duration_since(**since) >= REQUEST_HOLD)
            .map(|(&vehicle_id, _)| vehicle_id)
            .collect();
        for vehicle_id in due {
            self.waiting.remove(&vehicle_id);
            kept.push(WakeEvent::RivalPitStateChanged {
                vehicle_id,
                pit: RivalPit::Requested,
            });
        }
        kept
    }
}

/// Parses a fuel or tyre-wear rule multiplier (`"off"` -> `0.0`, `"×2"` -> `2.0`).
fn parse_rule_multiplier(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(0.0);
    }
    trimmed
        .trim_start_matches(['×', 'x', 'X'])
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// Parses a `tire_warmers` rule value (`"On"` / `"Off"` / `"1"` / `"0"`).
fn parse_tire_warmers(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" => Some(true),
        "off" | "0" | "false" => Some(false),
        _ => None,
    }
}

/// Whether a car with this `pit_state` is committed to a stop at the end of its lap: requested,
/// or in the pit lane on the way to its box or in it
fn pit_committed(state: Option<&str>) -> bool {
    matches!(state, Some("requested" | "entering" | "exiting"))
}

/// Minimum stationary time (s) for a rival pit exit to emit a provisional `PitStopRecord`
/// (filters out drive-through penalties).
const MIN_PROVISIONAL_STOP_S: f64 = 1.0;

/// A pit stop record ready to send to the strategy worker, flagged as finalized (out-lap complete)
/// or provisional (rival just left pit box/lane).
#[derive(Clone, Debug)]
struct NewStop {
    record: PitStopRecord,
    finalized: bool,
}

/// The session the feed follows: what it read of it so far
#[derive(Default)]
struct Followed {
    epoch: Option<i64>,
    session_cursor: i64,
    standings_cursor: i64,
    /// The latest session row's `phase` and `full_course_yellow`
    phase: (Option<String>, Option<String>),
    /// (session time, track °C) at each change, shared with [`Now`] without a copy
    track_c: Arc<Vec<(f64, f64)>>,
    /// The session time of its first green row: the race's start
    green_s: Option<f64>,
    /// Each car's latest `pit_state`
    pit: BTreeMap<i64, String>,
    /// Each car's latest positive `estimated_lap_time` from `standings` (tracked incrementally to
    /// avoid per-tick full-table scans on unindexed `standings`)
    estimated_lap_time: BTreeMap<i64, f64>,
    /// Whether this recording's `standings` table carries `estimated_lap_time`
    has_estimated_lap_time: bool,
    /// The last tick's, `None` before the first
    signals: Option<Signals>,
    /// Wake-ups not yet sent with a live state
    pending: Vec<WakeEvent>,
    /// Rivals' pit requests not yet woken for
    requests: RequestHold,
    /// When the last live state was sent
    sent_at: Option<Instant>,
    /// Finalized stops sent, by car and out lap
    stops_sent: HashSet<(i64, i64)>,
    /// Provisional rival stops sent while out-lap is still in progress, by car and out lap
    provisional_stops_sent: HashSet<(i64, i64)>,
    /// Our class rivals, as of the last live state
    class: BTreeSet<i64>,
    /// Our bodywork damage, while we have some
    body_damage: Option<BodyDamage>,
    /// Whether our car has reported positive virtual energy in this session
    our_uses_energy: bool,
    /// Our car's last observed completed pit stop count
    our_pit_stops: Option<i64>,
    /// Lap on which our pit stop count last rose, held until post-refuel load refreshes
    /// Guard active after `our_pit_stops` rises: `Some(None)` while still inside the pit lane
    /// (so crossing the S/F line inside pit exit cannot clear it early), then `Some(Some(lap))`
    /// once on track until fuel/energy refreshes (`> 0.0`) or the next lap starts.
    post_stop_guard: Option<Option<i64>>,
    /// Player lap numbers during which Bono fuel saving was active, used to tag `LapRow`.
    saving_laps: BTreeSet<i64>,
    /// Last player lap whose `FuelSaveProfile` was forwarded to the strategy worker.
    last_fuel_profile_lap: Option<i64>,
}

/// Our bodywork damage, as followed from one live state to the next
struct BodyDamage {
    /// The laps it began and last changed on
    since_lap: i64,
    changed_lap: i64,
    /// Its [`severity`], and whether parts are off
    level: (i64, bool),
}

/// Feeds the worker from the derived thread; created with the triggers it reads
pub(super) struct Feed {
    followed: Followed,
    /// The last tick failed: told once, not on every tick
    failing: bool,
    /// `(epoch, class, track)` for which weekend `earlier_laps` and local cached digests were sent
    digests_loaded_for: Option<(Option<i64>, String, String)>,
}

impl Feed {
    pub fn new(conn: &Connection) -> rusqlite::Result<Self> {
        conn.execute_batch(TRIGGERS)?;
        Ok(Self {
            followed: Followed::default(),
            failing: false,
            digests_loaded_for: None,
        })
    }

    /// Reads the signals and sends what's due (see [`Self::send`]). A failure is logged as it
    /// starts, and the next tick tries again. Returns how many strategy laps were processed.
    pub fn tick(
        &mut self,
        conn: &Connection,
        stream: &mut Stream,
        shared: &Shared,
        handle: &Handle,
    ) -> usize {
        match self.send(conn, stream, shared, handle) {
            Ok(queued_laps) => {
                self.failing = false;
                queued_laps
            }
            Err(e) => {
                if !std::mem::replace(&mut self.failing, true) {
                    log::debug!("The strategy engine wasn't fed: {e:#}");
                }
                0
            }
        }
    }

    /// Reads the signals and sends what's due. Only once the tables have caught up with the
    /// recording and have the player's car: before, the signals are history
    fn send(
        &mut self,
        conn: &Connection,
        stream: &mut Stream,
        shared: &Shared,
        handle: &Handle,
    ) -> anyhow::Result<usize> {
        let Some(us) = stream.player.filter(|_| !stream.behind && !stream.failed) else {
            return Ok(0);
        };
        let f = &mut self.followed;
        if f.signals.is_none() || f.epoch != stream.epoch.id {
            *f = Followed::start_from(conn, stream)?;
        }
        f.read_rows(conn)?;
        let signals = f.signals(conn, stream, shared, us)?;
        if let Some(before) = &f.signals {
            let over = f.phase.0.as_deref() == Some("over");
            let woken = wakes(before, &signals, us, &f.class);
            f.pending
                .extend(f.requests.filter(woken, Instant::now(), over));
        }
        f.signals = Some(signals);
        // The tables of how things are now: refreshed for a wake-up, else the thread's own refresh
        // (the progress snapshot's, once a second), once since the last send
        if !f.pending.is_empty() {
            stream.refresh_now(conn, shared)?;
        }
        let fresh = (stream.refreshed_at)
            .is_some_and(|refreshed| f.sent_at.is_none_or(|sent| refreshed > sent));
        if !fresh || !stream.now_written {
            return Ok(0);
        }
        let Some(now) = Now::read(conn, f, stream.water_wetness.clone())? else {
            return Ok(0);
        };
        // Everything read before anything is sent or marked sent: a failure leaves it for the
        // next tick
        let repair_s_per_severity = (handle.calibration())
            .map_or(ShippedPriors::shipped().pit.repair_s_per_severity, |cal| {
                cal.pit_costs.repair_s_per_severity
            });
        let state = f.live_state(conn, &now, shared, repair_s_per_severity)?;
        let digest_key = (f.epoch, state.fit.class.clone(), state.fit.track.clone());
        if self.digests_loaded_for.as_ref() != Some(&digest_key)
            && !state.fit.class.is_empty()
            && !state.fit.track.is_empty()
        {
            self.digests_loaded_for = Some(digest_key);
            let car_model = state
                .fit
                .cars
                .iter()
                .find(|c| c.is_player)
                .and_then(|c| c.car_model.as_deref())
                .unwrap_or("");
            if let Ok(Some(weekend_earlier)) = crate::engineer::strategy::digest::from_earlier_laps(
                conn,
                &now.track,
                &state.fit.class,
                car_model,
                now.us,
                now.game_build,
                now.fuel_multiplier,
                now.tyre_multiplier,
            ) {
                handle.send(WorkerMsg::Digest(weekend_earlier));
            }
            if let (Some(sim_dir), Some(raw_stem)) = (
                shared.path.parent(),
                shared.path.file_stem().and_then(|s| s.to_str()),
            ) {
                let stem = raw_stem.strip_suffix(".live").unwrap_or(raw_stem);
                handle.send(WorkerMsg::SetDigestTarget {
                    dir: sim_dir.to_path_buf(),
                    stem: stem.to_owned(),
                });
                for d in crate::engineer::strategy::digest::load_matching(
                    sim_dir,
                    stem,
                    &state.fit.class,
                    &now.track,
                    5,
                ) {
                    handle.send(WorkerMsg::Digest(d));
                }
            }
        }
        if handle.fuel_saving_active()
            && let Some(lap) = now.our_car().and_then(|c| c.i("lap"))
        {
            f.saving_laps.insert(lap);
        }
        let laps = noted_laps_with_saving(conn, &now, &f.saving_laps)?;
        let queued_laps = laps.len();
        let stops = f.new_stops(conn, &now, Some(stream))?;
        if !laps.is_empty() {
            handle.send(WorkerMsg::Laps(laps));
        }
        conn.execute("DELETE FROM temp.strategy_laps", [])?;
        if !stops.is_empty() {
            f.mark_stops_sent(&stops);
            let records = stops.into_iter().map(|s| s.record).collect();
            handle.send(WorkerMsg::Stops(records));
        }
        f.sent_at = Some(Instant::now());
        let wakes = std::mem::take(&mut f.pending);
        handle.send(WorkerMsg::Live {
            state: Box::new(state),
            wakes,
        });
        // Send FuelProfile AFTER Live so a profile built on session start / catch-up arrives
        // after the session-start Live message and is never discarded by the session-change reset.
        if let Some(fs) = stream.cars.get(&us).and_then(|c| c.fuel_save.as_deref())
            && let Some(profile) = fs.profile.as_ref()
            && let Some(lap) = fs.profile_lap.or_else(|| fs.last_obs.map(|(l, _)| l))
            && f.last_fuel_profile_lap != Some(lap)
        {
            f.last_fuel_profile_lap = Some(lap);
            handle.send(WorkerMsg::FuelProfile(profile.clone()));
        }
        Ok(queued_laps)
    }
}

impl Followed {
    /// Seeds `Followed` from `stream`'s already-read standings state when available, avoiding two
    /// full-table `GROUP BY` scans of `standings` on session start.
    fn start_from(conn: &Connection, stream: &Stream) -> rusqlite::Result<Self> {
        if stream.latest_standings.is_empty()
            && stream.standings_cursor < stream.epoch.standings_from
        {
            return Self::start(conn, stream.epoch);
        }
        let has_estimated_lap_time =
            rows(conn, "SELECT estimated_lap_time FROM standings LIMIT 0", []).is_ok();
        let mut f = Self {
            epoch: stream.epoch.id,
            session_cursor: stream.epoch.session_from - 1,
            standings_cursor: stream.standings_cursor.max(stream.epoch.standings_from - 1),
            has_estimated_lap_time,
            ..Self::default()
        };
        while f.read_session(conn)? == CHUNK as usize {}
        for (&vehicle, r) in &stream.latest_standings {
            if let Some(state) = r.text("pit_state") {
                f.pit.insert(vehicle, state.to_owned());
            }
        }
        f.estimated_lap_time = stream.latest_estimated_lap_time.clone();
        Ok(f)
    }

    /// The feed on `epoch`'s session, as it is now: its session rows read to the end, and each
    /// car's latest pit state. Caught up at once, so what happened before isn't woken for
    fn start(conn: &Connection, epoch: Epoch) -> rusqlite::Result<Self> {
        let has_estimated_lap_time =
            rows(conn, "SELECT estimated_lap_time FROM standings LIMIT 0", []).is_ok();
        let mut f = Self {
            epoch: epoch.id,
            session_cursor: epoch.session_from - 1,
            standings_cursor: epoch.standings_from - 1,
            has_estimated_lap_time,
            ..Self::default()
        };
        while f.read_session(conn)? == CHUNK as usize {}
        // The standings are written as they change, so a car's latest row can be far back
        for r in rows(
            conn,
            "SELECT id, vehicle_id, pit_state FROM standings WHERE id IN \
             (SELECT MAX(id) FROM standings WHERE id >= ? GROUP BY vehicle_id)",
            [epoch.standings_from],
        )? {
            f.standings_cursor = f.standings_cursor.max(r.i("id").unwrap_or(0));
            if let (Some(vehicle), Some(state)) = (r.i("vehicle_id"), r.text("pit_state")) {
                f.pit.insert(vehicle, state.to_owned());
            }
        }
        if has_estimated_lap_time {
            for r in rows(
                conn,
                "SELECT vehicle_id, estimated_lap_time FROM standings WHERE id IN \
                 (SELECT MAX(id) FROM standings WHERE id >= ? AND estimated_lap_time > 0 \
                  GROUP BY vehicle_id)",
                [epoch.standings_from],
            )? {
                if let (Some(vehicle), Some(est)) = (
                    r.i("vehicle_id"),
                    r.f("estimated_lap_time")
                        .filter(|t| t.is_finite() && *t > 0.0),
                ) {
                    f.estimated_lap_time.insert(vehicle, est);
                }
            }
        }
        Ok(f)
    }

    /// The session's and the standings' rows since the last tick
    fn read_rows(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        self.read_session(conn)?;
        let sql = if self.has_estimated_lap_time {
            "SELECT id, vehicle_id, pit_state, estimated_lap_time FROM standings WHERE id > ? \
             ORDER BY id LIMIT ?"
        } else {
            "SELECT id, vehicle_id, pit_state FROM standings WHERE id > ? ORDER BY id LIMIT ?"
        };
        for r in rows(conn, sql, params![self.standings_cursor, CHUNK])? {
            self.standings_cursor = r.i("id").unwrap_or(self.standings_cursor);
            if let Some(vehicle) = r.i("vehicle_id") {
                if let Some(state) = r.text("pit_state") {
                    self.pit.insert(vehicle, state.to_owned());
                }
                if self.has_estimated_lap_time
                    && let Some(est) = r
                        .f("estimated_lap_time")
                        .filter(|t| t.is_finite() && *t > 0.0)
                {
                    self.estimated_lap_time.insert(vehicle, est);
                }
            }
        }
        Ok(())
    }

    /// The session's rows since the last read, as many as [`CHUNK`]: how many were read
    fn read_session(&mut self, conn: &Connection) -> rusqlite::Result<usize> {
        let read = rows(
            conn,
            "SELECT id, session_time, phase, full_course_yellow, track_temperature FROM session \
             WHERE id > ? ORDER BY id LIMIT ?",
            params![self.session_cursor, CHUNK],
        )?;
        for r in &read {
            self.session_cursor = r.i("id").unwrap_or(self.session_cursor);
            let phase = r.text("phase").map(str::to_owned);
            self.phase = (phase, r.text("full_course_yellow").map(str::to_owned));
            let Some(t) = r.f("session_time") else {
                continue;
            };
            if self.green_s.is_none() && r.text("phase") == Some("green") {
                self.green_s = Some(t);
            }
            if let Some(c) = r.f("track_temperature")
                && self.track_c.last().is_none_or(|(_, last)| *last != c)
            {
                Arc::make_mut(&mut self.track_c).push((t, c));
            }
        }
        Ok(read.len())
    }

    fn signals(
        &self,
        conn: &Connection,
        stream: &Stream,
        shared: &Shared,
        us: i64,
    ) -> rusqlite::Result<Signals> {
        let weather = lock(&shared.weather);
        let weather = weather.as_ref();
        // The proactive calls' rule for a weather call
        let thresholds = ProactiveThresholds::default();
        let surprise = (weather.and_then(|w| w.surprise.as_ref()))
            .filter(|s| thresholds.weather_is_surprising(s));
        Ok(Signals {
            our_lap: (stream.cars.get(&us))
                .and_then(|car| car.finished.last())
                .map(|lap| lap.lap),
            phase: self.phase.clone(),
            rain_level: weather.map(|w| w.state.level),
            wetness_step: weather.map(|w| w.state.step),
            surprise_at: surprise.map(|s| s.at),
            damage: our_damage(
                conn,
                us,
                stream.epoch.telemetry_from,
                stream.player_row.map(|r| r.id),
                stream.latest_car_state.get(&us).map(|(_, r)| r),
            )?,
            pit: self.pit.clone(),
        })
    }
}

/// Our damage on our newest rows
fn our_damage(
    conn: &Connection,
    us: i64,
    telemetry_from: i64,
    latest_telemetry_id: Option<i64>,
    cached_state: Option<&Row>,
) -> rusqlite::Result<Damage> {
    let fetched_state;
    let state = match cached_state {
        Some(s) => Some(s),
        None => {
            fetched_state = row(
                conn,
                "SELECT * FROM car_state WHERE vehicle_id = ? AND telemetry_id >= ? \
                 ORDER BY telemetry_id DESC LIMIT 1",
                params![us, telemetry_from],
            )?;
            fetched_state.as_ref()
        }
    };
    let wheels = match latest_telemetry_id {
        Some(tid) => row(
            conn,
            "SELECT MAX(tire_flat) AS flat, MAX(wheel_detached) AS detached FROM telemetry_wheel \
             WHERE telemetry_id = ?",
            [tid],
        )?,
        None => row(
            conn,
            "SELECT MAX(tire_flat) AS flat, MAX(wheel_detached) AS detached FROM telemetry_wheel \
             WHERE telemetry_id = (SELECT MAX(id) FROM telemetry WHERE vehicle_id = ? AND id >= ?)",
            params![us, telemetry_from],
        )?,
    };
    let mechanical = state.map_or(0.0, |s| {
        (DAMAGE_PARTS.iter())
            .filter_map(|(key, _)| s.f(key))
            .fold(0.0, f64::max)
    });
    Ok(Damage {
        flat: wheels.as_ref().is_some_and(|w| w.b("flat")),
        detached: wheels.as_ref().is_some_and(|w| w.b("detached")),
        parts: state.is_some_and(|s| s.b("parts_detached")),
        body: state.map_or(0, severity),
        steps: (mechanical / DAMAGE_STEP).floor() as i64,
    })
}

/// A `car_state` row's bodywork zones that are reported
fn zones(state: &Row) -> impl Iterator<Item = i64> + '_ {
    BODY_ZONES.iter().filter_map(|(key, _)| state.i(key))
}

/// Unrepaired heavy damage in `state`: a bodywork zone at 2, or parts detached
fn heavy(state: &Row) -> bool {
    state.b("parts_detached") || zones(state).any(|zone| zone >= 2)
}

/// The bodywork damage a repair mends, summed over the zones (1 some, 2 more): the one measure
/// of damage for whether a stop repaired it, what repairing costs, and whether its pace loss is
/// measured
fn severity(state: &Row) -> i64 {
    zones(state).sum()
}

/// The tables of how things are now, as the feed reads them on a send
struct Now {
    session: SessionId,
    session_type: String,
    track: String,
    track_length_m: Option<f64>,
    max_laps: Option<i64>,
    at_s: f64,
    time_left_s: Option<f64>,
    track_c: Option<f64>,
    air_c: Option<f64>,
    pit_window: Option<(u32, u32)>,
    us: i64,
    /// Every car in `cars_now`, with its current stint's columns
    cars: Vec<Row>,
    /// By car, its `wheels_now` rows: each wheel's life left, wear a lap, compound index, and
    /// whether it's flat or detached
    wheels: BTreeMap<i64, Vec<Row>>,
    fuel_multiplier: Option<f64>,
    tyre_multiplier: Option<f64>,
    tire_warmers: Option<bool>,
    compound_change_required: bool,
    game_build: Option<i64>,
    extra_lap: bool,
    /// The race's start (session time), when seen
    green_s: Option<f64>,
    /// (session time, track °C) at each change
    track_temps: Arc<Vec<(f64, f64)>>,
    /// The water's wetness (0 to 1) as the derived thread followed it (`Stream::water_wetness`)
    water_wetness: Arc<Vec<(f64, Option<f64>)>>,
}

impl Now {
    /// `None` without the player's car or the session's state
    fn read(
        conn: &Connection,
        followed: &Followed,
        water_wetness: Arc<Vec<(f64, Option<f64>)>>,
    ) -> rusqlite::Result<Option<Self>> {
        let Some(race) = row(conn, "SELECT * FROM race_state", [])? else {
            return Ok(None);
        };
        let (Some(us), Some(at_s)) = (race.i("player_vehicle_id"), race.f("session_time_s")) else {
            return Ok(None);
        };
        let cars = rows(
            conn,
            "SELECT c.*, s.start_lap AS stint_start_lap, s.tank_capacity_l, s.avg_lap_s, \
             s.fuel_per_lap_l, s.energy_per_lap_pct, s.game_fuel_per_lap_l, \
             s.game_energy_per_lap_pct \
             FROM cars_now c LEFT JOIN stints s ON s.stint_id = c.current_stint_id \
             ORDER BY c.vehicle_id",
            [],
        )?;
        let mut wheels: BTreeMap<i64, Vec<Row>> = BTreeMap::new();
        for r in rows(
            conn,
            "SELECT vehicle_id, wheel, life_left_pct, stint_wear_pct_per_lap, compound, flat, \
             detached, carcass_c, optimal_c FROM wheels_now ORDER BY vehicle_id, wheel",
            [],
        )? {
            if let Some(vehicle) = r.i("vehicle_id") {
                wheels.entry(vehicle).or_default().push(r);
            }
        }
        let session_type = race.text("session_type").unwrap_or("").to_owned();
        let rules = rows(conn, "SELECT name, session_type, value FROM rules_now", [])?;
        let rule_value = |name: &str| {
            // The session's own before the event's
            (rules.iter())
                .filter(|r| r.text("name") == Some(name))
                .filter(|r| r.text("session_type").is_none_or(|t| t == session_type))
                .min_by_key(|r| r.text("session_type").is_none())
                .and_then(|r| r.text("value"))
        };
        let (fuel_multiplier, tyre_multiplier) = (
            rule_value("fuel_use_multiplier").and_then(parse_rule_multiplier),
            rule_value("tire_wear_multiplier").and_then(parse_rule_multiplier),
        );
        let tire_warmers = rule_value("tire_warmers").and_then(parse_tire_warmers);
        let compound_change_required = scalar::<i64>(
            conn,
            "SELECT compound_change_required FROM sessions_now WHERE status = 'current'",
            [],
        )?
        .is_some_and(|required| required != 0);
        let session = row(
            conn,
            &format!(
                "SELECT {}, {} FROM session ORDER BY id DESC LIMIT 1",
                history::session_column(conn, "game_build")?,
                history::session_column(conn, "extra_lap")?,
            ),
            [],
        )?;
        let pit_window = race
            .f("pit_window_start_lap")
            .zip(race.f("pit_window_end_lap"))
            .filter(|(first, last)| *first >= 0.0 && last >= first && last.is_finite())
            .map(|(first, last)| (first as u32, last as u32));
        Ok(Some(Self {
            session: SessionId {
                session_type: session_type.clone(),
                number: race.i("session_number").unwrap_or(0),
            },
            session_type,
            track: race.text("track").unwrap_or("").to_owned(),
            track_length_m: race.f("track_length_m").filter(|l| *l > 0.0),
            max_laps: race.i("max_laps").filter(|n| *n > 0),
            at_s,
            time_left_s: race
                .f("time_left_s")
                .filter(|t| t.is_finite() && *t <= MAX_RACE_TIME_LEFT),
            track_c: race.f("track_c"),
            air_c: race.f("air_c"),
            pit_window,
            us,
            cars,
            wheels,
            fuel_multiplier,
            tyre_multiplier,
            tire_warmers,
            compound_change_required,
            game_build: session.as_ref().and_then(|s| s.i("game_build")),
            extra_lap: session.as_ref().is_some_and(|s| s.b("extra_lap")),
            green_s: followed.green_s,
            track_temps: followed.track_c.clone(),
            water_wetness,
        }))
    }

    fn car(&self, vehicle: i64) -> Option<&Row> {
        self.cars
            .iter()
            .find(|car| car.i("vehicle_id") == Some(vehicle))
    }

    fn our_car(&self) -> Option<&Row> {
        self.car(self.us)
    }

    fn our_class(&self) -> Option<&str> {
        self.our_car()?.text("vehicle_class")
    }

    fn track_c_at(&self, t: f64) -> Option<f64> {
        let first = self.track_temps.first().map(|(_, c)| *c);
        (self.track_temps.iter().rev())
            .find(|(at, _)| *at <= t)
            .map(|(_, c)| *c)
            .or(first)
            .or(self.track_c)
    }

    /// The water's wetness (%) over `start` to `end`, when it was followed then
    fn water_wetness_pct(&self, start: f64, end: f64) -> Option<f64> {
        percent(time_weighted(&self.water_wetness, start, end))
    }

    /// Cars of `class` still racing: not finished or out, nor in the garage
    fn cars_of_class(&self, class: &str) -> Vec<&Row> {
        (self.cars.iter())
            .filter(|car| car.text("vehicle_class") == Some(class))
            .filter(|car| car.text("finish_status").is_none_or(|s| s == "none"))
            .filter(|car| !car.b("in_garage"))
            .collect()
    }

    /// Our class's cars still racing: not finished or out, nor in the garage
    fn class_cars(&self) -> Vec<&Row> {
        self.our_class()
            .map_or_else(Vec::new, |class| self.cars_of_class(class))
    }

    /// Every distinct non-empty racing class other than ours, sorted deterministically
    fn other_classes(&self) -> Vec<String> {
        let our = self.our_class();
        let mut classes = BTreeSet::new();
        for car in &self.cars {
            if car.b("in_garage") || car.text("finish_status").is_some_and(|s| s != "none") {
                continue;
            }
            if let Some(c) = car.text("vehicle_class").filter(|c| !c.is_empty())
                && Some(c) != our
            {
                classes.insert(c.to_owned());
            }
        }
        classes.into_iter().collect()
    }
}

/// Maximum start-of-lap S/F gap (s) to consider a same-class car directly ahead (matches
/// `strategy::offline::car_ahead`)
const CLASS_CAR_AHEAD_MAX_GAP_S: f64 = 3.0;

/// The laps noted since the last send, as the pool takes them: complete laps of the cars in
/// `cars_now`. When a car completes `lap` in a race, any same-class car that started `lap` behind
/// it and already finished `lap` is re-emitted too so its `class_car_ahead.passed` updates once
/// the passed car crosses the line. The notes stay until the sender clears them
fn noted_laps(conn: &Connection, now: &Now) -> rusqlite::Result<Vec<LapRow>> {
    noted_laps_with_saving(conn, now, &BTreeSet::new())
}

fn noted_laps_with_saving(
    conn: &Connection,
    now: &Now,
    saving_laps: &BTreeSet<i64>,
) -> rusqlite::Result<Vec<LapRow>> {
    let initial = conn
        .prepare_cached("SELECT vehicle_id, lap FROM temp.strategy_laps")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut keys: BTreeSet<(i64, i64)> = initial.iter().copied().collect();
    if now.session_type == "race" {
        for &(ahead, lap) in &initial {
            if lap < 2 {
                continue;
            }
            let Some(ahead_class) = now.car(ahead).and_then(|c| c.text("vehicle_class")) else {
                continue;
            };
            let Some(crossed) = lap_end_s(conn, ahead, lap - 1)? else {
                continue;
            };
            for r in rows(
                conn,
                "SELECT p.vehicle_id FROM lap_stats p JOIN lap_stats c \
                 ON c.vehicle_id = p.vehicle_id AND c.lap = ?2 \
                 WHERE p.lap = ?1 AND p.complete = 1 AND c.complete = 1 \
                 AND p.vehicle_id <> ?3 AND p.start_s IS NOT NULL AND p.time_s IS NOT NULL \
                 AND (p.start_s + p.time_s) BETWEEN ?4 AND ?5",
                params![
                    lap - 1,
                    lap,
                    ahead,
                    crossed,
                    crossed + CLASS_CAR_AHEAD_MAX_GAP_S
                ],
            )? {
                if let Some(follower) = r.i("vehicle_id")
                    && now.car(follower).and_then(|c| c.text("vehicle_class")) == Some(ahead_class)
                {
                    keys.insert((follower, lap));
                }
            }
        }
    }
    // Walk in chronological (`first_id`) order (matching `replay.rs`) so multi-car re-emits
    // sweep BONOVFS1 chunks once instead of car-by-car.
    let mut ordered = Vec::with_capacity(keys.len());
    {
        let mut first_id_stmt =
            conn.prepare_cached("SELECT first_id FROM lap_stats WHERE vehicle_id = ?1 AND lap = ?2")?;
        for (vehicle, lap) in keys {
            let first_id = first_id_stmt
                .query_row(params![vehicle, lap], |r| r.get::<_, Option<i64>>(0))
                .optional()?
                .flatten()
                .unwrap_or(i64::MAX);
            ordered.push((first_id, vehicle, lap));
        }
    }
    ordered.sort_unstable();
    let mut laps = Vec::with_capacity(ordered.len());
    for (_, vehicle, lap) in ordered {
        if let Some(row) = lap_row_with_saving(conn, now, vehicle, lap, saving_laps)? {
            laps.push(row);
        }
    }
    Ok(laps)
}

/// Session time when `(vehicle, lap)` completed (`start_s + time_s`), if complete.
fn lap_end_s(conn: &Connection, vehicle: i64, lap: i64) -> rusqlite::Result<Option<f64>> {
    let Some(r) = row(
        conn,
        "SELECT start_s, time_s FROM lap_stats WHERE vehicle_id = ? AND lap = ? AND complete = 1",
        params![vehicle, lap],
    )?
    else {
        return Ok(None);
    };
    Ok(r.f("start_s")
        .zip(r.f("time_s"))
        .map(|(s, t)| s + t)
        .filter(|t| t.is_finite()))
}

/// Same-lap, same-class car directly ahead at the start of `(vehicle, lap)` within
/// [`CLASS_CAR_AHEAD_MAX_GAP_S`], and whether `vehicle` beat it to the line at the end of `lap`
/// (matching `strategy::offline::car_ahead`). Restricted to same-lap same-class battles because
/// `fit_passing` indexes clear lap times by `(ahead.vehicle_id, fact.row.lap)`.
fn live_class_car_ahead(
    conn: &Connection,
    now: &Now,
    vehicle: i64,
    lap: i64,
    class: Option<&str>,
    ended: Option<f64>,
) -> rusqlite::Result<Option<CarAhead>> {
    if now.session_type != "race" || lap < 2 {
        return Ok(None);
    }
    let (Some(class), Some(ended)) = (class, ended.filter(|t| t.is_finite())) else {
        return Ok(None);
    };
    let Some(began) = lap_end_s(conn, vehicle, lap - 1)? else {
        return Ok(None);
    };
    let mut best: Option<(i64, f64)> = None;
    for r in rows(
        conn,
        "SELECT vehicle_id, start_s + time_s AS end_s FROM lap_stats \
         WHERE lap = ?1 AND complete = 1 AND vehicle_id <> ?2 \
         AND start_s IS NOT NULL AND time_s IS NOT NULL \
         AND (start_s + time_s) <= ?3 AND (start_s + time_s) >= ?4",
        params![lap - 1, vehicle, began, began - CLASS_CAR_AHEAD_MAX_GAP_S],
    )? {
        let (Some(other), Some(crossed)) = (r.i("vehicle_id"), r.f("end_s")) else {
            continue;
        };
        if now.car(other).and_then(|c| c.text("vehicle_class")) != Some(class) {
            continue;
        }
        if best.is_none_or(|(_, t)| crossed > t) {
            best = Some((other, crossed));
        }
    }
    let Some((ahead, crossed)) = best else {
        return Ok(None);
    };
    let gap_s = began - crossed;
    if !(gap_s.is_finite() && gap_s <= CLASS_CAR_AHEAD_MAX_GAP_S) {
        return Ok(None);
    }
    let passed = lap_end_s(conn, ahead, lap)?.is_some_and(|t| ended < t);
    Ok(Some(CarAhead {
        vehicle_id: ahead,
        gap_s,
        passed,
    }))
}

/// Car `vehicle`'s lap `lap` as the pool takes it, if it's complete and the car is in `cars_now`
#[cfg(test)]
fn lap_row(
    conn: &Connection,
    now: &Now,
    vehicle: i64,
    lap: i64,
) -> rusqlite::Result<Option<LapRow>> {
    lap_row_with_saving(conn, now, vehicle, lap, &BTreeSet::new())
}

fn lap_row_with_saving(
    conn: &Connection,
    now: &Now,
    vehicle: i64,
    lap: i64,
    saving_laps: &BTreeSet<i64>,
) -> rusqlite::Result<Option<LapRow>> {
    let (Some(car), Some(l)) = (
        now.car(vehicle),
        row(
            conn,
            "SELECT * FROM lap_stats WHERE vehicle_id = ? AND lap = ? AND complete = 1",
            params![vehicle, lap],
        )?,
    ) else {
        return Ok(None);
    };
    let is_player = vehicle == now.us;
    let compound = |key| named(l.text(key)).map(Compound::from_name);
    let start = l.f("start_s");
    let end = start.zip(l.f("time_s")).map(|(s, t)| s + t);
    // The water's wetness rises within LMU's steps, which hold while the track wets or dries
    let wetness_avg_pct = (start.zip(end))
        .and_then(|(start, end)| now.water_wetness_pct(start, end))
        .or(l.f("wetness_avg_pct"));
    // Heavy damage carried into the lap or taken during it (including damage repaired in the pit
    // box before the start/finish line on tracks like Imola)
    let mut heavy_damage = None;
    let first = l.i("first_id");
    let last = l.i("last_id");
    if let Some(id) = first.or(last)
        && let Some(state) = car_state(conn, vehicle, id)?
    {
        heavy_damage = Some(heavy(&state));
    }
    if heavy_damage != Some(true)
        && let (Some(from), Some(to)) = (first, last)
    {
        for state in rows(
            conn,
            "SELECT * FROM car_state WHERE vehicle_id = ? AND telemetry_id BETWEEN ? AND ?",
            params![vehicle, from, to],
        )? {
            heavy_damage = Some(heavy_damage.unwrap_or(false) || heavy(&state));
            if heavy_damage == Some(true) {
                break;
            }
        }
    }
    let wear_pct = match is_player {
        true => scalar::<f64>(
            conn,
            "SELECT MAX(life_start_pct - life_end_pct) FROM lap_wheel_stats \
             WHERE vehicle_id = ? AND lap = ?",
            params![vehicle, lap],
        )?,
        false => None,
    };
    // Whether we left the circuit, had a flat or were held up, from our own rows over the lap. The
    // rows come evenly, so a share of them is a share of the lap's time. LMU's gaps ahead are
    // negative, and 0 is no car. Pit-lane samples are excluded from `close_share` so pit queuing
    // never inflates `held_up`.
    let incidents = match is_player {
        true => row(
            conn,
            "SELECT MAX(flat) AS flat, AVG(off >= 2) AS off_share, \
             AVG(CASE WHEN pit = 0 THEN close END) AS close_share FROM \
             (SELECT MAX(w.tire_flat OR w.wheel_detached) AS flat, \
              SUM(w.surface_type IN (2, 3, 4)) AS off, \
              COALESCE(t.in_pit_lane, 0) <> 0 AS pit, \
              COALESCE(ABS(NULLIF(t.gap_to_car_ahead, 0)) < ?4, 0) AS close \
              FROM telemetry t JOIN telemetry_wheel w ON w.telemetry_id = t.id \
              WHERE t.vehicle_id = ?1 AND t.id BETWEEN ?2 AND ?3 GROUP BY t.id)",
            params![vehicle, first, last, TRAFFIC_CLOSE_S],
        )?,
        false => None,
    };
    let close_ahead_share = l
        .f("close_ahead_share")
        .or_else(|| incidents.as_ref().and_then(|i| i.f("close_share")));
    let slower_passed = l.i("slower_cars_lapped").unwrap_or(0).max(0) as u32;
    let faster_passed_by = l.i("faster_cars_passed_by").unwrap_or(0).max(0) as u32;
    let lapped_by_faster_class = l.i("faster_cars_passed_by").map(|n| n > 0);
    let same_class_close = l.b("same_class_close");
    let class_car_ahead =
        live_class_car_ahead(conn, now, vehicle, lap, car.text("vehicle_class"), end)?;
    let off_track = (incidents.as_ref())
        .and_then(|i| i.f("off_share"))
        .zip(l.f("time_s"))
        .is_some_and(|(share, time)| share * time >= OFF_TRACK_S);
    // Each of our wheels' life, grip force, and temperatures; a rival's are hidden
    let (mut wheel_life_start_pct, mut wheel_life_end_pct, mut wheel_force_n) =
        ([None; 4], [None; 4], [None; 4]);
    let (mut wheel_carcass_c, mut wheel_surface_c, mut wheel_optimal_c) =
        ([None; 4], [None; 4], [None; 4]);
    let valid_temp = |t: Option<f64>| t.filter(|v| v.is_finite() && *v > -100.0);
    if is_player {
        for w in rows(
            conn,
            "SELECT wheel, life_start_pct, life_end_pct, grip_force_avg_n, \
             carcass_avg_c, surface_avg_c, optimal_c FROM lap_wheel_stats \
             WHERE vehicle_id = ? AND lap = ?",
            params![vehicle, lap],
        )? {
            if let Some(wheel) = (w.i("wheel").and_then(|w| usize::try_from(w).ok()))
                .filter(|&w| w < 4)
            {
                wheel_life_start_pct[wheel] = w.f("life_start_pct");
                wheel_life_end_pct[wheel] = w.f("life_end_pct");
                wheel_force_n[wheel] = w.f("grip_force_avg_n");
                wheel_carcass_c[wheel] = valid_temp(w.f("carcass_avg_c"));
                wheel_surface_c[wheel] = valid_temp(w.f("surface_avg_c"));
                wheel_optimal_c[wheel] = valid_temp(w.f("optimal_c"));
            }
        }
    }
    Ok(Some(LapRow {
        session: now.session.clone(),
        track: now.track.clone(),
        vehicle_id: vehicle,
        lap,
        is_player,
        car_model: car.text("vehicle").unwrap_or("").to_owned(),
        class: car.text("vehicle_class").unwrap_or("").to_owned(),
        time_s: l.f("time_s"),
        complete: l.b("complete"),
        green: l.b("green"),
        invalid: l.b("invalid"),
        pit: l.b("pit"),
        refuelled: l.b("refuelled"),
        contact: l.b("contact"),
        off_track,
        flat: incidents.as_ref().is_some_and(|i| i.b("flat")),
        held_up: close_ahead_share.is_some_and(|share| share >= 0.5),
        close_ahead_share,
        same_class_close,
        slower_passed,
        faster_passed_by,
        front_compound: compound("front_compound"),
        rear_compound: compound("rear_compound"),
        wetness_avg_pct,
        track_temp_c: end.and_then(|end| now.track_c_at(end)),
        // A rival's fuel is stuck at half its tank online
        fuel_start_l: l.f("fuel_start_l").filter(|_| is_player),
        fuel_used_l: l.f("fuel_used_l").filter(|_| is_player),
        energy_start_pct: l.f("energy_start_pct"),
        energy_used_pct: l.f("energy_used_pct"),
        gap_ahead_end_s: l.f("gap_ahead_end_s"),
        in_garage: car.b("in_garage"),
        fuel_use_multiplier: now.fuel_multiplier,
        tyre_wear_multiplier: now.tyre_multiplier,
        game_build: now.game_build,
        heavy_damage,
        lapped_by_faster_class,
        class_car_ahead,
        wear_pct,
        start_s: l.f("start_s"),
        wheel_life_start_pct,
        wheel_life_end_pct,
        wheel_force_n,
        wheel_carcass_c,
        wheel_surface_c,
        wheel_optimal_c,
        observed_coast_save_pct: is_player
            .then(|| l.f("observed_coast_save_pct"))
            .flatten(),
        observed_short_shift: is_player && l.b("observed_short_shift"),
        fuel_saving_active: is_player && saving_laps.contains(&lap),
    }))
}

impl Followed {
    fn mark_stops_sent(&mut self, stops: &[NewStop]) {
        for s in stops {
            let key = (s.record.vehicle_id, s.record.lap + 1);
            if s.finalized {
                self.stops_sent.insert(key);
                self.provisional_stops_sent.remove(&key);
            } else {
                self.provisional_stops_sent.insert(key);
            }
        }
    }

    /// Stops ready to send: finalized once the out-lap completes, plus provisional rival stops
    /// as soon as a rival leaves its pit box/lane (`stationary_s >= MIN_PROVISIONAL_STOP_S`).
    /// The sender marks them sent via [`Self::mark_stops_sent`].
    fn new_stops(
        &self,
        conn: &Connection,
        now: &Now,
        stream: Option<&Stream>,
    ) -> rusqlite::Result<Vec<NewStop>> {
        let starts = rows(
            conn,
            "SELECT vehicle_id, start_lap FROM stints \
             WHERE start_reason LIKE 'pit stop%' AND start_lap IS NOT NULL",
            [],
        )?;
        let mut stops = Vec::new();
        for start in starts {
            let (Some(vehicle), Some(out_lap)) = (start.i("vehicle_id"), start.i("start_lap"))
            else {
                continue;
            };
            if self.stops_sent.contains(&(vehicle, out_lap)) {
                continue;
            }
            if let Some(record) = stop_record(conn, now, vehicle, out_lap, stream)? {
                stops.push(NewStop {
                    record,
                    finalized: true,
                });
            } else if vehicle != now.us
                && !self.provisional_stops_sent.contains(&(vehicle, out_lap))
                && let Some(record) =
                    provisional_rival_stop_record(conn, now, vehicle, out_lap, stream)?
            {
                stops.push(NewStop {
                    record,
                    finalized: false,
                });
            }
        }
        Ok(stops)
    }
}

/// Provisional rival `PitStopRecord` emitted on pit-box/lane exit before `out_lap` finishes.
fn provisional_rival_stop_record(
    conn: &Connection,
    now: &Now,
    vehicle: i64,
    out_lap: i64,
    stream: Option<&Stream>,
) -> rusqlite::Result<Option<PitStopRecord>> {
    let lap = |lap: i64| {
        row(
            conn,
            "SELECT * FROM lap_stats WHERE vehicle_id = ? AND lap = ?",
            params![vehicle, lap],
        )
    };
    let (Some(car), Some(out), Some(inl)) = (now.car(vehicle), lap(out_lap)?, lap(out_lap - 1)?)
    else {
        return Ok(None);
    };
    if out.b("complete") {
        return Ok(None);
    }
    // Wait until the rival has left its pit box (or exited pit lane) and is actually moving off jacks.
    let in_pit_lane = car.b("in_pit_lane");
    if in_pit_lane && pit_committed(car.text("pit_state")) {
        return Ok(None);
    }
    if in_pit_lane
        && car
            .f("speed_kmh")
            .is_none_or(|kmh| !kmh.is_finite() || kmh / 3.6 < STOPPED_MS)
    {
        return Ok(None);
    }
    let Some(from) = inl.i("first_id") else {
        return Ok(None);
    };
    let exit_id = car.i("telemetry_id").unwrap_or(i64::MAX);
    let lane = match provisional_pit_lane_from_stream(stream, vehicle, out_lap - 1, out_lap) {
        Some(lane) => lane,
        None => pit_lane(conn, vehicle, from, exit_id)?,
    };
    if lane
        .stationary_s
        .is_none_or(|s| !s.is_finite() || s < MIN_PROVISIONAL_STOP_S)
    {
        return Ok(None);
    }
    let before = lap(out_lap - 2)?;
    let severity_at = |id| -> rusqlite::Result<Option<i64>> {
        Ok(car_state(conn, vehicle, id)?.map(|state| severity(&state)))
    };
    let repaired = match lane.entry_id {
        Some(entry) => match (severity_at(entry)?, severity_at(exit_id)?) {
            (Some(before_s), Some(after_s)) => Some(before_s > 0 && after_s == 0),
            _ => None,
        },
        None => None,
    };
    Ok(Some(PitStopRecord {
        session: now.session.clone(),
        track: now.track.clone(),
        class: car.text("vehicle_class").unwrap_or("").to_owned(),
        vehicle_id: vehicle,
        is_player: false,
        lap: out_lap - 1,
        stationary_s: lane.stationary_s,
        fuel_added_l: None,
        energy_added_pct: lane.energy_added_pct,
        compound_before: named(before.as_ref().and_then(|l| l.text("front_compound")))
            .map(Compound::from_name),
        compound_after: named(car.text("front_compound")).map(Compound::from_name),
        corners_changed: None,
        repaired,
    }))
}

fn provisional_pit_lane_from_stream(
    stream: Option<&Stream>,
    vehicle: i64,
    in_lap: i64,
    out_lap: i64,
) -> Option<PitLane> {
    let car = stream?.cars.get(&vehicle)?;
    let mut combined: Option<super::PitSpan> = None;
    let mut merge = |span: Option<super::PitSpan>| {
        let Some(span) = span else {
            return;
        };
        combined = Some(match combined {
            None => span,
            Some(mut acc) => {
                if span.entry_id < acc.entry_id {
                    acc.entry_id = span.entry_id;
                    acc.fuel_in = span.fuel_in;
                    acc.energy_in = span.energy_in;
                }
                if span.exit_id > acc.exit_id {
                    acc.exit_id = span.exit_id;
                    acc.fuel_out = span.fuel_out;
                    acc.energy_out = span.energy_out;
                }
                if let Some(t) = span.stopped_first_t {
                    acc.stopped_first_t = Some(acc.stopped_first_t.map_or(t, |m| m.min(t)));
                }
                if let Some(t) = span.stopped_last_t {
                    acc.stopped_last_t = Some(acc.stopped_last_t.map_or(t, |m| m.max(t)));
                }
                acc
            }
        });
    };
    for l in &car.finished {
        if l.lap == in_lap || l.lap == out_lap {
            merge(l.pit_span);
        }
    }
    if let Some(w) = &car.waiting
        && (w.lap == in_lap || w.lap == out_lap)
    {
        merge(w.pit_span);
    }
    if let Some(c) = &car.current
        && (c.lap == in_lap || c.lap == out_lap)
    {
        merge(c.pit_span);
    }
    let span = combined?;
    let added = |before: Option<f64>, after: Option<f64>| {
        before
            .zip(after)
            .filter(|(before, after)| *before > 0.0 || *after > 0.0)
            .map(|(before, after)| after - before)
    };
    Some(PitLane {
        entry_id: Some(span.entry_id),
        stationary_s: span
            .stopped_first_t
            .zip(span.stopped_last_t)
            .map(|(a, b)| b - a)
            .filter(|s| s.is_finite() && *s >= 0.0),
        fuel_added_l: added(span.fuel_in, span.fuel_out),
        energy_added_pct: added(
            energy_percent(span.energy_in),
            energy_percent(span.energy_out),
        ),
    })
}

/// Car `vehicle`'s stop before `out_lap`, once the out lap is complete
fn stop_record(
    conn: &Connection,
    now: &Now,
    vehicle: i64,
    out_lap: i64,
    stream: Option<&Stream>,
) -> rusqlite::Result<Option<PitStopRecord>> {
    let lap = |lap: i64| {
        row(
            conn,
            "SELECT * FROM lap_stats WHERE vehicle_id = ? AND lap = ?",
            params![vehicle, lap],
        )
    };
    let (Some(car), Some(out), Some(inl)) = (now.car(vehicle), lap(out_lap)?, lap(out_lap - 1)?)
    else {
        return Ok(None);
    };
    if !out.b("complete") {
        return Ok(None);
    }
    let before = lap(out_lap - 2)?;
    let is_player = vehicle == now.us;
    let compound = |l: Option<&Row>| named(l?.text("front_compound")).map(Compound::from_name);
    let (Some(from), Some(to)) = (inl.i("first_id"), out.i("last_id")) else {
        return Ok(None);
    };
    // Ours, by corner: its wheel's life rose across the stop, or its axle's compound changed
    let corners_changed = match is_player {
        true => {
            let mut changed = [false; 4];
            for w in rows(
                conn,
                &format!(
                    "SELECT o.wheel {NEW_SET} AND o.lap = ?3 \
                     AND o.life_end_pct > i.life_start_pct + ?2"
                ),
                params![vehicle, NEW_SET_PCT, out_lap],
            )? {
                let wheel = w.i("wheel").and_then(|w| usize::try_from(w).ok());
                if let Some(c) = wheel.and_then(|w| changed.get_mut(w)) {
                    *c = true;
                }
            }
            let axle = |key: &str| {
                let name = |l: Option<&Row>| named(l?.text(key)).map(str::to_owned);
                matches!(
                    (name(before.as_ref()), name(Some(&out))),
                    (Some(a), Some(b)) if !a.eq_ignore_ascii_case(&b)
                )
            };
            let (front, rear) = (axle("front_compound"), axle("rear_compound"));
            for (c, changed) in changed.iter_mut().enumerate() {
                *changed |= if c < 2 { front } else { rear };
            }
            Some(changed)
        }
        false => None,
    };
    let lane = match pit_lane_from_stream(stream, vehicle, from, to) {
        Some(lane) => lane,
        None => pit_lane(conn, vehicle, from, to)?,
    };
    // The damage as the car came in, so damage taken on the in lap counts, and as it left
    let severity_at = |id| -> rusqlite::Result<Option<i64>> {
        Ok(car_state(conn, vehicle, id)?.map(|state| severity(&state)))
    };
    let repaired = match lane.entry_id {
        Some(entry) => match (severity_at(entry)?, severity_at(to)?) {
            (Some(before), Some(after)) => Some(before > 0 && after == 0),
            _ => None,
        },
        None => None,
    };
    Ok(Some(PitStopRecord {
        session: now.session.clone(),
        track: now.track.clone(),
        class: car.text("vehicle_class").unwrap_or("").to_owned(),
        vehicle_id: vehicle,
        is_player,
        lap: out_lap - 1,
        stationary_s: lane.stationary_s,
        fuel_added_l: lane.fuel_added_l.filter(|_| is_player),
        energy_added_pct: lane.energy_added_pct,
        compound_before: compound(before.as_ref()),
        compound_after: compound(Some(&out)),
        corners_changed,
        repaired,
    }))
}

/// A car's way through the pit lane over its telemetry rows `from` to `to`
struct PitLane {
    /// Its first row in the lane
    entry_id: Option<i64>,
    /// The time from its first row stopped in the lane to its last (see [`STOPPED_MS`]); `None`
    /// when it never stopped there
    stationary_s: Option<f64>,
    /// Fuel (L) and energy (%) from its first row in the lane to its last: the refill happens in
    /// the box, before or after the line depending on the track, so the laps' readings at the line
    /// can't see it. `None` for a car that reads none (0 at both ends)
    fuel_added_l: Option<f64>,
    energy_added_pct: Option<f64>,
}

fn pit_lane_from_stream(
    stream: Option<&Stream>,
    vehicle: i64,
    from: i64,
    to: i64,
) -> Option<PitLane> {
    let car = stream?.cars.get(&vehicle)?;
    // Every lap in `car.finished` covering `[from, to]` must be accounted for in-memory
    let first = car.finished.iter().position(|l| l.first_id == from)?;
    let last = car.finished.iter().rposition(|l| l.last_id == to)?;
    if first > last {
        return None;
    }
    let mut combined: Option<super::PitSpan> = None;
    for lap in &car.finished[first..=last] {
        let Some(span) = lap.pit_span else {
            continue;
        };
        combined = Some(match combined {
            None => span,
            Some(mut acc) => {
                if span.entry_id < acc.entry_id {
                    acc.entry_id = span.entry_id;
                    acc.fuel_in = span.fuel_in;
                    acc.energy_in = span.energy_in;
                }
                if span.exit_id > acc.exit_id {
                    acc.exit_id = span.exit_id;
                    acc.fuel_out = span.fuel_out;
                    acc.energy_out = span.energy_out;
                }
                if let Some(t) = span.stopped_first_t {
                    acc.stopped_first_t = Some(acc.stopped_first_t.map_or(t, |m| m.min(t)));
                }
                if let Some(t) = span.stopped_last_t {
                    acc.stopped_last_t = Some(acc.stopped_last_t.map_or(t, |m| m.max(t)));
                }
                acc
            }
        });
    }
    let added = |before: Option<f64>, after: Option<f64>| {
        before
            .zip(after)
            .filter(|(before, after)| *before > 0.0 || *after > 0.0)
            .map(|(before, after)| after - before)
    };
    match combined {
        None => Some(PitLane {
            entry_id: None,
            stationary_s: None,
            fuel_added_l: None,
            energy_added_pct: None,
        }),
        Some(span) => Some(PitLane {
            entry_id: Some(span.entry_id),
            stationary_s: span
                .stopped_first_t
                .zip(span.stopped_last_t)
                .map(|(a, b)| b - a)
                .filter(|s| s.is_finite() && *s >= 0.0),
            fuel_added_l: added(span.fuel_in, span.fuel_out),
            energy_added_pct: added(
                energy_percent(span.energy_in),
                energy_percent(span.energy_out),
            ),
        }),
    }
}

fn pit_lane(conn: &Connection, vehicle: i64, from: i64, to: i64) -> rusqlite::Result<PitLane> {
    let lane = row(
        conn,
        "SELECT l.entry_id, l.stationary_s, i.fuel AS fuel_in, o.fuel AS fuel_out,          i.virtual_energy AS energy_in, o.virtual_energy AS energy_out          FROM (SELECT MIN(id) AS entry_id, MAX(id) AS exit_id,          MAX(CASE WHEN speed < ?4 THEN session_time END)          - MIN(CASE WHEN speed < ?4 THEN session_time END) AS stationary_s          FROM telemetry WHERE vehicle_id = ?1 AND id BETWEEN ?2 AND ?3 AND in_pit_lane = 1) l          LEFT JOIN telemetry i ON i.id = l.entry_id LEFT JOIN telemetry o ON o.id = l.exit_id",
        params![vehicle, from, to, STOPPED_MS],
    )?;
    let added = |before: Option<f64>, after: Option<f64>| {
        before
            .zip(after)
            .filter(|(before, after)| *before > 0.0 || *after > 0.0)
            .map(|(before, after)| after - before)
    };
    let lane = lane.as_ref();
    let f = |key: &str| lane.and_then(|l| l.f(key));
    Ok(PitLane {
        entry_id: lane.and_then(|l| l.i("entry_id")),
        stationary_s: f("stationary_s").filter(|s| s.is_finite() && *s >= 0.0),
        fuel_added_l: added(f("fuel_in"), f("fuel_out")),
        energy_added_pct: added(
            energy_percent(f("energy_in")),
            energy_percent(f("energy_out")),
        ),
    })
}

impl Followed {
    /// The session now for the worker, with the race's root in a race: a repair costing
    /// `repair_s_per_severity` for each level of bodywork damage
    fn live_state(
        &mut self,
        conn: &Connection,
        now: &Now,
        shared: &Shared,
        repair_s_per_severity: f64,
    ) -> rusqlite::Result<LiveState> {
        let weather = lock(&shared.weather).clone();
        self.live_state_with_weather(conn, now, weather, repair_s_per_severity)
    }

    fn live_state_with_weather(
        &mut self,
        conn: &Connection,
        now: &Now,
        weather: Option<crate::engineer::weather::live::WeatherNow>,
        repair_s_per_severity: f64,
    ) -> rusqlite::Result<LiveState> {
        let class = now.our_class().unwrap_or("").to_owned();
        let our = now.our_car();
        if our.is_some_and(|car| car.f("energy_left_pct").is_some_and(|e| e > 0.0)) {
            self.our_uses_energy = true;
        }
        let uses_energy = self.our_uses_energy;
        let damage = self.live_damage(conn, now)?;
        let our_has_flat_or_detached = damage.as_ref().is_some_and(|d| d.parts_detached)
            || now
                .wheels
                .get(&now.us)
                .is_some_and(|wheels| wheels.iter().any(|w| w.b("flat") || w.b("detached")));
        let post_stop_stale = if let Some(car) = our {
            let stops = car.i("pit_stops").unwrap_or(0);
            let lap = car.i("lap").unwrap_or(0);
            if self.our_pit_stops.is_some_and(|prev| stops > prev) {
                self.post_stop_guard = Some(None);
            }
            self.our_pit_stops = Some(stops);
            if let Some(exit_lap_opt) = self.post_stop_guard {
                if car.b("in_pit_lane") {
                    !our_has_flat_or_detached
                } else {
                    let exit_lap = exit_lap_opt.unwrap_or(lap);
                    self.post_stop_guard = Some(Some(exit_lap));
                    let load = match uses_energy {
                        true => car.f("energy_left_pct").unwrap_or(0.0),
                        false => car.f("fuel_l").unwrap_or(0.0),
                    };
                    let refreshed = load.is_finite() && load > 0.0;
                    if lap > exit_lap || refreshed {
                        self.post_stop_guard = None;
                        false
                    } else {
                        !our_has_flat_or_detached
                    }
                }
            } else {
                false
            }
        } else {
            false
        };
        let estimated = self
            .estimated_lap_time
            .get(&now.us)
            .copied()
            .filter(|t| t.is_finite() && *t > 0.0);
        let game_use = our.and_then(|car| match uses_energy {
            true => car.f("game_energy_per_lap_pct"),
            false => car.f("game_fuel_per_lap_l"),
        });
        let cars = (now.cars.iter())
            .filter_map(|car| {
                Some(CarNow {
                    vehicle_id: car.i("vehicle_id")?,
                    is_player: car.i("vehicle_id") == Some(now.us),
                    class: car.text("vehicle_class").unwrap_or("").to_owned(),
                    car_model: car.text("vehicle").map(str::to_owned),
                    laps_completed: car.i("laps_completed").unwrap_or(0).max(0),
                    tank_capacity_l: car.f("tank_capacity_l"),
                    energy_left_pct: car.f("energy_left_pct"),
                    in_garage: car.b("in_garage"),
                    finish_status: car.text("finish_status").map(str::to_owned),
                })
            })
            .collect();
        let mut standings_compounds: Vec<Compound> = Vec::new();
        for car in now.class_cars() {
            if let Some(name) = named(car.text("front_compound"))
                && !standings_compounds
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(name))
            {
                standings_compounds.push(Compound::from_name(name));
            }
        }
        self.class = (now.class_cars().into_iter())
            .filter_map(|car| car.i("vehicle_id"))
            .filter(|vehicle| *vehicle != now.us)
            .collect();
        // The worker searches only with the weather to run its races in; build `other_races`
        // unconditionally alongside `race` so idle/coalesced ticks never drop other classes.
        // Withhold `race` during a post-stop out-lap before fuel/VE refreshes (unless a tyre is
        // flat/detached), so stale 0.0 readings never trigger a spurious immediate box-now.
        let (race, other_races) = match (now.session_type == "race" && !post_stop_stale, &weather) {
            (true, Some(weather)) => {
                let axle_compounds = read_axle_compounds(conn)?;
                let other_classes = now.other_classes();
                let race = race_root_for_class(
                    conn,
                    now,
                    &class,
                    true,
                    uses_energy,
                    &axle_compounds,
                    weather.state.clone(),
                    estimated,
                    None,
                    repair_s_per_severity,
                )?;
                let mut others = Vec::new();
                if race.is_some() && !other_classes.is_empty() {
                    let est_by_class =
                        estimated_lap_times_by_class(&self.estimated_lap_time, now);
                    let overall_leader_pace =
                        overall_leader_lap_s(now, &est_by_class, estimated);
                    for other_class in other_classes {
                        let other_cars = now.cars_of_class(&other_class);
                        // Prefer observed median pace once any car in the class has completed a
                        // lap: LMU can write the player's `estimated_lap_time` onto other-class
                        // `standings` rows. Fall back to `standings` only on Lap 1.
                        let other_est = median_class_pace(&other_cars)
                            .or_else(|| est_by_class.get(&other_class).copied());
                        let Some(root) = race_root_for_class(
                            conn,
                            now,
                            &other_class,
                            false,
                            false,
                            &axle_compounds,
                            weather.state.clone(),
                            other_est,
                            overall_leader_pace,
                            repair_s_per_severity,
                        )?
                        else {
                            continue;
                        };
                        let mut compounds: Vec<Compound> = Vec::new();
                        for car in other_cars {
                            for col in ["front_compound", "rear_compound"] {
                                if let Some(name) = named(car.text(col))
                                    && !compounds
                                        .iter()
                                        .any(|c| c.name.eq_ignore_ascii_case(name))
                                {
                                    compounds.push(Compound::from_name(name));
                                }
                            }
                        }
                        others.push(OtherClassRoot {
                            class: other_class,
                            root,
                            compounds,
                            estimated_lap_time_s: other_est,
                        });
                    }
                }
                (race, others)
            }
            _ => (None, Vec::new()),
        };
        Ok(LiveState {
            fit: FitContext {
                session: now.session.clone(),
                track: now.track.clone(),
                class,
                game_build: now.game_build,
                cars,
                compounds: Vec::new(),
                estimated_lap_time_s: estimated,
                track_temp_c: now.track_c,
                air_temp_c: now.air_c,
                tire_warmers: now.tire_warmers,
                game_use_per_lap: game_use,
                fuel_use_multiplier: now.fuel_multiplier,
                tyre_wear_multiplier: now.tyre_multiplier,
                // Only the standings carry it, as a snapshot of the stop under way
                min_stop_s: None,
                live_damage: damage,
            },
            standings_compounds,
            our_wear_left_pct: std::array::from_fn(|c| {
                let wheels = now.wheels.get(&now.us).into_iter().flatten();
                wheels
                    .filter(|w| wheel_of(w) == Some(c))
                    .find_map(|w| w.f("life_left_pct"))
            }),
            weather,
            race,
            other_races,
            our_pit_stops: our
                .and_then(|c| c.i("pit_stops"))
                .unwrap_or(0)
                .max(0) as u32,
            our_stint_start_lap: our
                .and_then(|c| c.i("stint_start_lap"))
                .unwrap_or(1)
                .max(1) as u32,
            our_in_pit_lane: our.is_some_and(|c| c.b("in_pit_lane")),
            our_live_level: our
                .and_then(|c| match uses_energy {
                    true => c.f("energy_left_pct"),
                    false => c.f("fuel_l"),
                })
                .unwrap_or(0.0),
            our_lap_fraction: our
                .map(|c| into_lap(c, now.track_length_m, estimated))
                .unwrap_or(0.0),
            at_s: now.at_s,
        })
    }

    /// Our bodywork damage for the calibration's residual, with the laps it began and last changed
    /// on: by its [`severity`], the damage a repair mends and is costed by
    fn live_damage(
        &mut self,
        conn: &Connection,
        now: &Now,
    ) -> rusqlite::Result<Option<LiveDamageInput>> {
        let Some(our) = now.our_car() else {
            return Ok(None);
        };
        let telemetry_id = our.i("telemetry_id").unwrap_or(i64::MAX);
        let Some(state) =
            car_state(conn, now.us, telemetry_id)?.filter(|s| severity(s) > 0 || s.b("parts_detached"))
        else {
            self.body_damage = None;
            return Ok(None);
        };
        let lap = our.i("lap").unwrap_or(0);
        let parts_detached = state.b("parts_detached");
        let level = (severity(&state), parts_detached);
        let damage = self.body_damage.get_or_insert(BodyDamage {
            since_lap: lap,
            changed_lap: lap,
            level,
        });
        if damage.level != level {
            damage.changed_lap = lap;
            damage.level = level;
        }
        let (since_lap, changed_lap) = (damage.since_lap, damage.changed_lap);
        let sectors = rows(
            conn,
            "SELECT best_s, current_lap_s FROM sectors_now WHERE vehicle_id = ? ORDER BY sector",
            [now.us],
        )?;
        Ok(Some(LiveDamageInput {
            has_bodywork_damage: level.0 > 0,
            body_severity: level.0.max(0) as u32,
            parts_detached,
            ignore_pace_loss: false,
            since_lap,
            changed_lap,
            clean_sector_s: sectors.iter().map_while(|s| s.f("best_s")).collect(),
            current_sector_s: sectors.iter().map_while(|s| s.f("current_lap_s")).collect(),
            impact_into_lap_s: our
                .f("lap_elapsed_s")
                .zip(our.f("last_impact_ago_s"))
                .map(|(elapsed, ago)| elapsed - ago),
        }))
    }
}

/// By car, the number of distinct compounds each axle has run in `lap_stats`
fn read_axle_compounds(conn: &Connection) -> rusqlite::Result<HashMap<i64, [i64; 2]>> {
    Ok(rows(
        conn,
        "SELECT vehicle_id, COUNT(DISTINCT NULLIF(front_compound, '')) AS fronts, \
         COUNT(DISTINCT NULLIF(rear_compound, '')) AS rears FROM lap_stats GROUP BY vehicle_id",
        [],
    )?
    .iter()
    .filter_map(|r| {
        let (fronts, rears) = (r.i("fronts").unwrap_or(0), r.i("rears").unwrap_or(0));
        let (fronts, rears) = match (fronts, rears) {
            (0, n) | (n, 0) => (n, n),
            axles => axles,
        };
        Some((r.i("vehicle_id")?, [fronts, rears]))
    })
    .collect())
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        0.5 * (values[mid - 1] + values[mid])
    })
}

/// Latest positive `estimated_lap_time` median per class from incrementally cached `standings`
fn estimated_lap_times_by_class(
    estimated_by_vehicle: &BTreeMap<i64, f64>,
    now: &Now,
) -> HashMap<String, f64> {
    let mut by_class: HashMap<String, Vec<f64>> = HashMap::new();
    for car in &now.cars {
        let Some(vid) = car.i("vehicle_id") else {
            continue;
        };
        let Some(class) = car.text("vehicle_class").filter(|c| !c.is_empty()) else {
            continue;
        };
        if let Some(&est) = estimated_by_vehicle.get(&vid)
            && est.is_finite()
            && est > 0.0
        {
            by_class.entry(class.to_owned()).or_default().push(est);
        }
    }
    by_class
        .into_iter()
        .filter_map(|(class, times)| Some((class, median(times)?)))
        .collect()
}

fn car_own_pace(car: &Row) -> Option<f64> {
    let ok = |t: &f64| t.is_finite() && *t > 0.0;
    car.f("avg_lap_s")
        .filter(ok)
        .or(car.f("last_lap_s").filter(ok))
        .or(car.f("best_lap_s").filter(ok))
}

fn median_class_pace(cars: &[&Row]) -> Option<f64> {
    median(cars.iter().filter_map(|car| car_own_pace(car)).collect())
}

/// Overall race leader's lap pace (s), used to scale `RaceLength::Laps` for slower classes
fn overall_leader_lap_s(
    now: &Now,
    est_by_class: &HashMap<String, f64>,
    our_estimated: Option<f64>,
) -> Option<f64> {
    let leader = now
        .cars
        .iter()
        .filter(|car| !car.b("in_garage"))
        .filter(|car| car.text("finish_status").is_none_or(|s| s == "none"))
        .max_by(|a, b| {
            let la = a.i("laps_completed").unwrap_or(0);
            let lb = b.i("laps_completed").unwrap_or(0);
            la.cmp(&lb).then_with(|| {
                a.f("lap_distance_m")
                    .unwrap_or(0.0)
                    .total_cmp(&b.f("lap_distance_m").unwrap_or(0.0))
            })
        })?;
    let leader_class = leader.text("vehicle_class").unwrap_or("");
    let ok = |t: &f64| t.is_finite() && *t > 0.0;
    leader
        .f("avg_lap_s")
        .filter(ok)
        .or_else(|| median_class_pace(&now.cars_of_class(leader_class)))
        .or_else(|| car_own_pace(leader))
        .or_else(|| est_by_class.get(leader_class).copied())
        .or(our_estimated)
}

/// The search's root in a race for our class (thin wrapper over [`race_root_for_class`])
#[cfg(test)]
fn race_root(
    conn: &Connection,
    now: &Now,
    weather: WeatherState,
    estimated: Option<f64>,
    repair_s_per_severity: f64,
) -> rusqlite::Result<Option<RaceState>> {
    let Some(class) = now.our_class() else {
        return Ok(None);
    };
    let axle_compounds = read_axle_compounds(conn)?;
    race_root_for_class(
        conn,
        now,
        class,
        true,
        false,
        &axle_compounds,
        weather,
        estimated,
        estimated,
        repair_s_per_severity,
    )
}

/// Builds a [`RaceState`] root for `class` (either our class with `is_our_class == true` or
/// another active class simulated for multiclass traffic). When `!is_our_class`, skips all
/// player-only SQL queries and never falls back to our tank/burn/compound, and represents cars
/// already `in_pit_lane` via `pending_outlap_s`.
#[allow(clippy::too_many_arguments)]
fn race_root_for_class(
    conn: &Connection,
    now: &Now,
    class: &str,
    is_our_class: bool,
    our_uses_energy: bool,
    axle_compounds: &HashMap<i64, [i64; 2]>,
    weather: WeatherState,
    estimated: Option<f64>,
    overall_leader_pace_s: Option<f64>,
    repair_s_per_severity: f64,
) -> rusqlite::Result<Option<RaceState>> {
    let class_cars = now.cars_of_class(class);
    if class_cars.is_empty() {
        return Ok(None);
    }
    let our = if is_our_class {
        let Some(car) = class_cars
            .iter()
            .find(|car| car.i("vehicle_id") == Some(now.us))
        else {
            return Ok(None);
        };
        Some(*car)
    } else {
        None
    };
    let uses_energy = match our {
        Some(car) => our_uses_energy || car.f("energy_left_pct").is_some_and(|e| e > 0.0),
        None => class_cars
            .iter()
            .any(|car| car.f("energy_left_pct").is_some_and(|e| e > 0.0)),
    };
    let use_of = |car: &Row| match uses_energy {
        true => car
            .f("energy_per_lap_pct")
            .or(car.f("game_energy_per_lap_pct")),
        false => car.f("fuel_per_lap_l").or(car.f("game_fuel_per_lap_l")),
    };
    let our_burn = our
        .and_then(use_of)
        .filter(|b| *b > 0.0)
        .unwrap_or(0.0);
    let our_tank = our.and_then(|car| car.f("tank_capacity_l"));
    let class_tank = class_cars
        .iter()
        .find_map(|car| car.f("tank_capacity_l").filter(|t| t.is_finite() && *t > 0.0));
    let class_pace = median_class_pace(&class_cars).or(estimated);

    let mut our_first = [None::<i64>; 4];
    let mut our_fitted_used_pct = [None; 4];
    if is_our_class {
        // Our first lap on each corner's tyre: after the last stop its wheel's life rose across or its
        // axle's compound changed, as a stop record reads a change
        for w in rows(
            conn,
            &format!(
                "SELECT o.wheel, MAX(o.lap) AS lap {NEW_SET} \
                 AND o.life_end_pct > i.life_start_pct + ?2 GROUP BY o.wheel"
            ),
            params![now.us, NEW_SET_PCT],
        )? {
            if let Some(c) = wheel_of(&w) {
                our_first[c] = w.i("lap");
            }
        }
        for (corners, key) in [(0..2, "front_compound"), (2..4, "rear_compound")] {
            let changed = scalar::<i64>(
                conn,
                &format!(
                    "SELECT MAX(o.lap) FROM lap_stats o JOIN lap_stats b \
                     ON b.vehicle_id = o.vehicle_id AND b.lap = o.lap - 1 \
                     WHERE o.vehicle_id = ?1 AND NULLIF(o.{key}, '') IS NOT NULL \
                     AND NULLIF(b.{key}, '') IS NOT NULL AND o.{key} <> b.{key} COLLATE NOCASE"
                ),
                [now.us],
            )?;
            for c in corners {
                our_first[c] = our_first[c].max(changed);
            }
        }
        // A used tyre fitted at that change: its life on the out lap was below a new one's. With the
        // box after the line (as at Monza) the out lap starts on the tyre that came off, at 0 after a
        // puncture, and ends on the one that went on
        for (c, first) in our_first.iter().enumerate() {
            let Some(first) = first else { continue };
            let life = row(
                conn,
                "SELECT life_start_pct, life_end_pct FROM lap_wheel_stats \
                 WHERE vehicle_id = ? AND lap = ? AND wheel = ?",
                params![now.us, first, c as i64],
            )?
            .and_then(|w| fitted_life(w.f("life_start_pct"), w.f("life_end_pct")));
            our_fitted_used_pct[c] = life.filter(|life| *life < NEW_TYRE_LIFE_PCT);
        }
    }

    let compound_of = |car: &Row| -> rusqlite::Result<Option<String>> {
        match named(car.text("front_compound")) {
            Some(name) => Ok(Some(name.to_owned())),
            None => last_compound(conn, car.i("vehicle_id").unwrap_or(-1)),
        }
    };
    let default_compound = if let Some(our) = our {
        let Some(our_compound) = compound_of(our)? else {
            return Ok(None);
        };
        our_compound
    } else {
        let mut found = None;
        for car in &class_cars {
            if let Some(name) = compound_of(car)? {
                found = Some(name);
                break;
            }
        }
        found.unwrap_or_else(|| "Dry".to_owned())
    };
    let race_start = now.green_s.unwrap_or(0.0);

    let mut cars = Vec::new();
    for car in &class_cars {
        let Some(vehicle) = car.i("vehicle_id") else {
            continue;
        };
        let is_us = is_our_class && vehicle == now.us;
        let other_in_pit = !is_our_class && car.b("in_pit_lane");
        // Share `class_pace` across the class and project remaining time from distance (`1 - frac`)
        // rather than `lap_elapsed_s` so spins and per-car stint-pace differences cannot invert
        // on-track car ordering at the root.
        let pace = class_pace;
        let frac = into_lap(car, now.track_length_m, pace);
        let to_line_s = pace.map_or(0.0, |pace| (1.0 - frac) * pace);
        // At the line, telemetry and the standings can be on different laps: it's on the later,
        // as `race_need` reckons it
        let counted = car.i("laps_completed").unwrap_or(0).max(0);
        let driven = car.i("lap").map_or(counted, |lap| lap - 1);
        let (laps, race_time_s, pending_outlap_s, pit_requested, left) = if other_in_pit {
            let now_race_s = now.at_s - race_start;
            let remaining = match car.text("pit_state") {
                Some("entering" | "stopped" | "exiting") => ROOT_PIT_BOX_REMAINING_S,
                _ => ROOT_PIT_EXIT_REMAINING_S,
            };
            (
                counted.max(driven) as u32,
                now_race_s,
                Some(now_race_s + remaining),
                false,
                0.0,
            )
        } else {
            // Bridge the brief pre-S/F pit-exit window on box-before-S/F tracks where a rival's
            // `pit_state` returns to `"none"` while still in pit lane before crossing S/F into
            // `out_lap` (so `stints` has not created the new stint yet).
            let pre_sf_pit_exit = !is_us
                && car.b("in_pit_lane")
                && car.i("stint_start_lap").is_none_or(|start| {
                    car.i("lap").is_some_and(|lap_no| start != lap_no)
                });
            (
                counted.max(driven) as u32 + 1,
                now.at_s + to_line_s - race_start,
                None,
                pit_committed(car.text("pit_state")) || pre_sf_pit_exit,
                1.0 - frac,
            )
        };
        let state = car_state(conn, vehicle, car.i("telemetry_id").unwrap_or(i64::MAX))?;
        let severity = state.as_ref().map_or(0, severity);
        let wheels = now.wheels.get(&vehicle).map_or(&[][..], Vec::as_slice);
        let wheel = |c: usize| wheels.iter().find(|w| wheel_of(w) == Some(c));
        let energy = car.f("energy_left_pct").filter(|e| *e > 0.0);
        let fuel = match uses_energy {
            true => energy,
            false => car.f("fuel_l"),
        };
        let burn = match (is_us, is_our_class) {
            (true, _) => our_burn,
            (false, true) => use_of(car).filter(|b| *b > 0.0).unwrap_or(our_burn),
            (false, false) => use_of(car).filter(|b| *b > 0.0).unwrap_or(0.0),
        };
        let tank = match uses_energy {
            true => 100.0,
            false => car
                .f("tank_capacity_l")
                .or(if is_our_class { our_tank } else { class_tank })
                .unwrap_or(UNKNOWN_TANK_L),
        };
        // Laps on a tyre at the line: ours since the lap after its corner last changed, a rival's
        // since its stint began (the worker's seeds replace it)
        let first_on = |c: usize| match is_us {
            true => our_first[c],
            false => car.i("stint_start_lap"),
        };
        let tyre_age =
            |c: usize| first_on(c).map_or(laps as f64, |first| (laps as i64 - first + 1) as f64);
        // Each wheel's compound index, named through the axles' names: the index on an axle's
        // first wheel is its name, and an index matching neither axle takes its own axle's
        let front = compound_of(car)?.unwrap_or_else(|| default_compound.clone());
        let rear = named(car.text("rear_compound")).map_or_else(|| front.clone(), str::to_owned);
        let index = |c: usize| wheel(c).and_then(|w| w.i("compound"));
        let compound = |c: usize| {
            let (own, other) = match c < 2 {
                true => ((&front, index(0)), (&rear, index(2))),
                false => ((&rear, index(2)), (&front, index(0))),
            };
            let name = match index(c) {
                Some(i) if Some(i) != own.1 && Some(i) == other.1 => other.0,
                _ => own.0,
            };
            Compound::from_name(name)
        };
        let tread = |c: usize| {
            let w = wheel(c).filter(|_| is_us)?;
            let life = w.f("life_left_pct")?;
            Some(life - w.f("stint_wear_pct_per_lap").unwrap_or(0.0).max(0.0) * left)
        };
        let warmup_deficit = |c: usize| -> f64 {
            // Only apply live root cold deficit during the first 5 laps of a tyre's stint;
            // steady-state tyres can run 10-15 C below `optimal_c` without being cold from the rack.
            if tyre_age(c) > 5.0 {
                return 0.0;
            }
            let Some(w) = wheel(c).filter(|_| is_us) else {
                return 0.0;
            };
            match (w.f("carcass_c"), w.f("optimal_c")) {
                (Some(carcass), Some(optimal))
                    if carcass.is_finite()
                        && optimal.is_finite()
                        && carcass > -100.0
                        && optimal > 20.0 =>
                {
                    (optimal - carcass).max(0.0)
                }
                _ => 0.0,
            }
        };
        let tyres: [CornerTyre; 4] = std::array::from_fn(|c| CornerTyre {
            compound: compound(c),
            laps: tyre_age(c).max(0.0),
            tread_pct: tread(c),
            flat: wheel(c).is_some_and(|w| w.b("flat")),
            detached: wheel(c).is_some_and(|w| w.b("detached")),
            warmup_deficit_c: warmup_deficit(c),
        });
        let axles = axle_compounds.get(&vehicle).copied().unwrap_or([0, 0]);
        let must_change_off = std::array::from_fn(|c| {
            let owes = now.compound_change_required && axles[c / 2] <= 1;
            owes.then(|| tyres[c].compound.clone())
        });
        cars.push(CarSimState {
            vehicle_id: vehicle,
            is_us,
            tyres,
            fuel: fuel.map_or(0.0, |fuel| (fuel - burn * left).max(0.0)),
            burn_per_lap: burn,
            tank,
            heavy_damage: state.as_ref().is_some_and(heavy),
            parts_detached: state.as_ref().is_some_and(|s| s.b("parts_detached")),
            // The worker sets ours from the calibration it fits
            damage_residual_s: 0.0,
            repair_s: severity as f64 * repair_s_per_severity,
            pit_requested,
            pitted_this_lap: false,
            must_change_off,
            race_time_s,
            pending_outlap_s,
            laps,
            active_save: None,
        });
    }
    let Some(mut length) = race_length(now, &cars, class_pace) else {
        return Ok(None);
    };
    if !is_our_class
        && let RaceLength::Laps { total } = &mut length
        && let (Some(leader_lap_s), Some(other_lap_s)) = (overall_leader_pace_s, class_pace)
        && leader_lap_s > 0.0
        && other_lap_s > 0.0
    {
        *total = (f64::from(*total) * leader_lap_s / other_lap_s)
            .round()
            .clamp(1.0, f64::from(*total)) as u32;
    }
    Ok(Some(RaceState {
        length,
        pit_window: now.pit_window,
        weather,
        cars,
        inventory: TyreInventory::default(),
        our_fitted_used_pct,
    }))
}

/// A `wheels_now` or `lap_wheel_stats` row's corner, FL FR RL RR
fn wheel_of(row: &Row) -> Option<usize> {
    (row.i("wheel").and_then(|w| usize::try_from(w).ok())).filter(|&w| w < 4)
}

/// How far into its lap `car` is (0–1): by its lap distance, else by its time into the lap at
/// `pace`; 0 when neither is known
fn into_lap(car: &Row, length: Option<f64>, pace: Option<f64>) -> f64 {
    let by_distance = (car.f("lap_distance_m").zip(length)).map(|(d, length)| d / length);
    let by_time = (car.f("lap_elapsed_s").zip(pace)).map(|(t, pace)| t / pace);
    let frac = by_distance.or(by_time).unwrap_or(0.0);
    if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The compound on `vehicle`'s last lap with one
fn last_compound(conn: &Connection, vehicle: i64) -> rusqlite::Result<Option<String>> {
    scalar(
        conn,
        "SELECT front_compound FROM lap_stats WHERE vehicle_id = ? AND front_compound <> '' \
         ORDER BY lap DESC LIMIT 1",
        [vehicle],
    )
}

/// A compound's name, if it has one: a nameless compound is none the engine could fit
fn named(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.is_empty())
}

/// The race's length for the root: its laps, or its clock as the class leader crosses the line at
/// the end of its lap in progress, whichever ends it first by `pace`. `None` with neither
fn race_length(now: &Now, cars: &[CarSimState], pace: Option<f64>) -> Option<RaceLength> {
    let leader = (cars.iter())
        .min_by(|a, b| (b.laps.cmp(&a.laps)).then(a.race_time_s.total_cmp(&b.race_time_s)))?;
    let race_start = now.green_s.unwrap_or(0.0);
    let clock = now.time_left_s.map(|left| RaceLength::Timed {
        // The clock now, less the time until the leader's line
        time_left_s: left - (leader.race_time_s + race_start - now.at_s),
        extra_lap: now.extra_lap,
    });
    let laps = now.max_laps.and_then(|total| u32::try_from(total).ok());
    match (laps, clock) {
        (Some(total), Some(clock)) => {
            let RaceLength::Timed { time_left_s, .. } = clock else {
                return None;
            };
            let by_laps = f64::from(total.saturating_sub(leader.laps));
            let by_clock = pace.map_or(f64::INFINITY, |pace| (time_left_s / pace).ceil());
            Some(match by_laps <= by_clock {
                true => RaceLength::Laps { total },
                false => clock,
            })
        }
        (Some(total), None) => Some(RaceLength::Laps { total }),
        (None, clock) => clock,
    }
}

// --------------------------------------------------------------------------- strategy_now

/// Mirrors the worker's latest snapshots into `strategy_now`, a row each: the calibration's reads
/// (`calibration`, then `pace` by compound) in every session; in races the search's header
/// (`search`), its plans (`plan`, by rank) and each class rival's next stop (`rival`). Every row
/// has a `summary` in words, besides its numbers
pub(super) fn write_strategy_now(conn: &Connection, handle: &Handle) -> rusqlite::Result<()> {
    if let Some(cal) = handle.calibration() {
        write_calibration(conn, &cal)?;
    }
    if let Some(strategy) = handle.strategy() {
        write_strategy(conn, &strategy)?;
    }
    Ok(())
}

/// One `strategy_now` row: its kind and summary, and the columns it has
fn strategy_row(
    conn: &Connection,
    kind: &str,
    summary: String,
    mut columns: Columns,
) -> rusqlite::Result<()> {
    columns.push(("kind", Value::Text(kind.to_owned())));
    columns.push(("summary", Value::Text(summary)));
    insert(conn, "strategy_now", columns)
}

fn write_calibration(conn: &Connection, cal: &CalibrationSnapshot) -> rusqlite::Result<()> {
    let unit = if cal.uses_energy { "% energy" } else { " L" };
    let costs = &cal.pit_costs;
    let lane_source = match costs.lane_loss_same_class_stops {
        0 => "prior".to_owned(),
        1 => "1 class stop observed".to_owned(),
        n => format!("{n} class stops observed"),
    };
    let mut summary = format!(
        "use {:.2}{unit} a lap (±{:.2}); lap noise ±{:.2} s; pit lane loss {:.1} s (±{:.1}, \
         {lane_source}), four tyres {:.1} s",
        cal.use_per_lap.mean,
        cal.use_per_lap.sd,
        cal.lap_noise_sd_s,
        costs.lane_loss_s,
        costs.lane_loss_sd_s,
        costs.tyre_change_s,
    );
    if let Some(laps) = cal.tyre_laps_to_floor {
        summary.push_str(&format!("; this set lasts {laps:.0} more laps"));
        if let Some(c) = cal.tyre_floor_corner {
            summary.push_str(&format!(" ({} first)", CORNER_NAMES[c]));
        }
    }
    let per_corner = |values: &[f64; 4]| values.map(|v| format!("{v:.2}")).join("/");
    summary.push_str(&format!(
        "; corners FL/FR/RL/RR take pace weight {} and wear {} of the most worn's",
        per_corner(&cal.corner_weight),
        per_corner(&cal.corner_wear_ratio),
    ));
    if let Some(residual) = cal.recent_residual_s {
        summary.push_str(&format!("; recent laps {residual:+.2} s off the fit"));
    }
    if cal.damage_residual_s > 0.0 {
        summary.push_str(&format!(
            "; damage costs {:.2} s a lap",
            cal.damage_residual_s
        ));
    }
    if cal.low_confidence {
        summary.push_str("; low confidence: our pace isn't from our own laps this weekend");
    }
    if let Some(left) = cal.new_tyres_left {
        summary.push_str(&format!(
            "; {left} new dry tyres left of the weekend's allocation (a new set takes 4; wets \
             don't count)"
        ));
    }
    strategy_row(
        conn,
        "calibration",
        summary,
        vec![
            ("subject", Value::Text("us".into())),
            ("use_per_lap", real(Some(cal.use_per_lap.mean))),
            ("use_unit", Value::Text(unit.trim().into())),
            ("laps_to_floor", real(cal.tyre_laps_to_floor)),
            ("residual_s", real(cal.recent_residual_s)),
            ("damage_s", real(Some(cal.damage_residual_s))),
            ("lane_loss_s", real(Some(costs.lane_loss_s))),
        ],
    )?;
    for pace in &cal.pace {
        let source = match pace.source {
            PaceSource::Weekend => "this weekend's laps",
            PaceSource::History => "earlier weekends' laps",
            PaceSource::OtherWetness { weekend: true } => {
                "this weekend's laps at other wetness, carried here by the wetness curve"
            }
            PaceSource::OtherWetness { weekend: false } => {
                "earlier weekends' laps at other wetness, carried here by the wetness curve"
            }
            PaceSource::Prior => "no class laps on it yet: the shipped prior",
        };
        strategy_row(
            conn,
            "pace",
            format!(
                "{}: {:.2} s (±{:.2}) clear lap on fresh tyres, from {source} ({:.0} of ours at \
                 this wetness, {:.0} at any); a fresh set lasts {:.0} laps",
                pace.compound.name,
                pace.lap_s.mean,
                pace.lap_s.sd,
                pace.own_laps,
                pace.own_laps_any_wetness,
                pace.fresh_laps_to_floor,
            ),
            vec![
                ("subject", Value::Text(pace.compound.name.clone())),
                ("lap_s", real(Some(pace.lap_s.mean))),
                ("lap_sd_s", real(Some(pace.lap_s.sd))),
                ("laps_to_floor", real(Some(pace.fresh_laps_to_floor))),
            ],
        )?;
    }
    Ok(())
}

pub(super) fn write_fuel_plan_now(
    conn: &Connection,
    plan: &crate::engineer::strategy::fuel_plan::FuelPlan,
    live_level: Option<f64>,
    current_lap: u32,
    lap_fraction: f64,
) -> rusqlite::Result<()> {
    let live_margin = live_level
        .filter(|l| l.is_finite())
        .map(|l| plan.live_margin_laps(l, current_lap, lap_fraction));
    insert(
        conn,
        "fuel_plan_now",
        vec![
            ("at_s", real(Some(plan.at_s))),
            ("root_lap", Value::Integer(i64::from(plan.root_lap))),
            ("uses_energy", flag(plan.uses_energy)),
            ("push_burn", real(Some(plan.push_burn))),
            (
                "nominal_laps_to_flag",
                Value::Integer(i64::from(plan.nominal_laps_to_flag)),
            ),
            ("extra_lap_prob", real(Some(plan.extra_lap_prob))),
            ("nominal_save_pct", real(Some(plan.nominal_save_pct))),
            ("extra_lap_save_pct", real(Some(plan.extra_lap_save_pct))),
            (
                "active_target",
                Value::Text(crate::engineer::strategy::orders::target_text(
                    plan.active_target,
                )),
            ),
            ("live_level", real(live_level)),
            ("live_push_margin_laps", real(live_margin)),
            (
                "exit_level_to_finish",
                real(plan.live_exit_level_to_finish(current_lap)),
            ),
        ],
    )
}

fn write_strategy(conn: &Connection, strategy: &StrategySnapshot) -> rusqlite::Result<()> {
    strategy_row(
        conn,
        "search",
        format!(
            "{} races of {} moves, from the state at {:.0} s, re-rooted on {}",
            strategy.races_simulated,
            strategy.moves_evaluated,
            strategy.at_s,
            wake_text(&strategy.wake_event),
        ),
        vec![
            ("subject", Value::Text(wake_text(&strategy.wake_event))),
            ("at_s", real(Some(strategy.at_s))),
        ],
    )?;
    for plan in &strategy.plans {
        write_plan(conn, plan)?;
    }
    for rival in &strategy.rivals {
        let stop = rival.next_stop.as_ref();
        strategy_row(
            conn,
            "rival",
            rival_text(rival),
            vec![
                (
                    "subject",
                    Value::Text(format!("vehicle {}", rival.vehicle_id)),
                ),
                ("vehicle_id", Value::Integer(rival.vehicle_id)),
                ("stop_lap", integer(stop.map(|s| i64::from(s.lap_median)))),
                ("stop_lap_p10", integer(stop.map(|s| i64::from(s.lap_p10)))),
                ("stop_lap_p90", integer(stop.map(|s| i64::from(s.lap_p90)))),
                ("stop_pct", real(stop.map(|s| s.share * 100.0))),
                (
                    "stop_compound",
                    text_or_null(stop.map(|s| s.compound.name.as_str())),
                ),
                (
                    "surprise_pct",
                    real(rival.last_actual_stop_prob.map(|p| p * 100.0)),
                ),
            ],
        )?;
    }
    Ok(())
}

fn write_plan(conn: &Connection, plan: &PlanSummary) -> rusqlite::Result<()> {
    let e = &plan.expected;
    let summary = plan_text(plan);
    let lead = plan.lead_over_next.as_ref();
    let target = match &plan.r#move {
        Move::BoxOpposite {
            target_vehicle_id, ..
        }
        | Move::Mirror {
            target_vehicle_id, ..
        } => Some(*target_vehicle_id),
        Move::StayOut | Move::StayOutSave { .. } | Move::BoxNow(_) => None,
    };
    strategy_row(
        conn,
        "plan",
        summary,
        vec![
            ("rank", Value::Integer(plan.rank as i64)),
            ("subject", Value::Text(move_text(&plan.r#move))),
            ("vehicle_id", integer(target)),
            ("position", real(Some(e.pos_mean))),
            ("position_p10", real(Some(e.pos_p10))),
            ("position_p90", real(Some(e.pos_p90))),
            ("time_s", real(Some(e.time_s_mean))),
            ("dry_pct", real(Some(e.p_dry * 100.0))),
            ("lead_position", real(lead.map(|l| l.pos_mean))),
            ("lead_position_err", real(lead.map(|l| l.pos_se))),
            ("lead_s", real(lead.map(|l| l.time_s_mean))),
            ("lead_err_s", real(lead.map(|l| l.time_s_se))),
            ("held_for", Value::Integer(i64::from(plan.held_for))),
            (
                "stop_lap",
                integer(plan.follows.as_ref().map(|s| i64::from(s.lap_median))),
            ),
        ],
    )
}

/// A plan in words, as its `plan` row's summary and `STRATEGY_NOW` give it: "#1 stay out: P3.2
/// (P2–P5) in class, 41.0 laps; ahead of the next by ..."
fn plan_text(plan: &PlanSummary) -> String {
    let mut summary = format!(
        "#{} {}: {}",
        plan.rank,
        move_text(&plan.r#move),
        expected_text(&plan.expected)
    );
    if let Some(lead) = &plan.lead_over_next {
        let stay_out_tie = plan.rank == 1
            && plan.r#move == Move::StayOut
            && lead.time_s_mean < 0.0
            && lead.time_s_mean >= -DEFAULT_STAY_OUT_MIN_TIME_S
            && lead.pos_mean.abs() <= lead.pos_se.max(MIN_POS_DIFF);
        if stay_out_tie {
            summary.push_str(&format!(
                "; held over next within {:.1} s tie margin (next: {})",
                DEFAULT_STAY_OUT_MIN_TIME_S,
                lead_text(lead)
            ));
        } else {
            summary.push_str(&format!("; ahead of the next by {}", lead_text(lead)));
        }
    }
    if plan.held_for > 0 {
        summary.push_str(&format!("; has led {} restarts in a row", plan.held_for));
    }
    for hinge in &plan.hinges_on {
        let trigger = match &hinge.trigger {
            Trigger::RainLevel2 { median_lap } => {
                format!("rain reaching level 2 (by our lap {median_lap})")
            }
            Trigger::RivalAheadStops { vehicle_id } => {
                format!("vehicle {vehicle_id} ahead stopping this lap")
            }
        };
        summary.push_str(&format!(
            "; hinges on {trigger} ({:.0}% of races): {:+.1} s if so, {:+.1} s if not",
            hinge.share * 100.0,
            hinge.lead_if.time_s_mean,
            hinge.lead_otherwise.time_s_mean,
        ));
    }
    if let Some(follows) = &plan.follows {
        summary.push_str(&format!("; then {}", stop_text("we stop", follows)));
    }
    if let Some(traffic) = &plan.outlap_traffic
        && (traffic.slower_passed_mean >= 1.0 || traffic.blocked_laps_mean >= 0.2)
    {
        summary.push_str(&format!(
            "; out-lap traffic ~{:.1} slower, {:.1} blocked laps (priced in)",
            traffic.slower_passed_mean, traffic.blocked_laps_mean
        ));
    }
    summary
}

/// A rival's next stop in words, as its `rival` row's summary gives it
fn rival_text(rival: &RivalStopSummary) -> String {
    let mut summary = format!("vehicle {}: ", rival.vehicle_id);
    match &rival.next_stop {
        Some(stop) => summary.push_str(&stop_text("stops", stop)),
        None => summary.push_str("no stop seen in the races"),
    }
    if let Some(p) = rival.last_actual_stop_prob {
        summary.push_str(&format!(
            "; the stop it just made had a {:.0}% chance",
            p * 100.0
        ));
    }
    summary
}

/// The most rivals `STRATEGY_NOW` names: the ones stopping soonest
const STRATEGY_NOW_RIVALS: usize = 3;

/// `quick`'s `STRATEGY_NOW`, on one line: the root lap and age; the search's plans, best first;
/// the rivals stopping soonest; and `stint`, the stint's fuel and energy outlook (`STRATEGY`'s or
/// `FuelPlan`'s), for the levels a stop leaves with, which the search doesn't give
pub(super) fn strategy_now_line(
    strategy: &StrategySnapshot,
    now_s: Option<f64>,
    stint: Option<&str>,
) -> String {
    let root_header = match now_s.filter(|t| t.is_finite()) {
        Some(now) => {
            let age = (now - strategy.at_s).max(0.0);
            format!("root L{}, {:.0}s old", strategy.root_lap, age)
        }
        None => format!("root L{}", strategy.root_lap),
    };
    let mut parts = Vec::with_capacity(strategy.plans.len() + 3);
    parts.push(root_header);
    parts.extend(strategy.plans.iter().map(plan_text));
    if let Some(adv) = &strategy.advisory_save {
        parts.push(format!("advisory save: {}", plan_text(adv)));
    }
    let mut stopping = (strategy.rivals.iter())
        .filter_map(|rival| Some((rival.next_stop.as_ref()?.lap_median, rival)))
        .collect::<Vec<_>>();
    stopping.sort_by_key(|(lap, rival)| (*lap, rival.vehicle_id));
    if !stopping.is_empty() {
        let rivals = (stopping.iter().take(STRATEGY_NOW_RIVALS))
            .map(|(_, rival)| rival_text(rival))
            .collect::<Vec<_>>();
        parts.push(format!("next rival stops: {}", rivals.join("; ")));
    }
    if let Some(stint) = stint {
        parts.push(format!("stint now: {stint}"));
    }
    parts.join(" | ")
}

/// A plan's figures, as a `plan` row's summary gives them: "P3.2 (P2–P5) in class, 41.0 laps,
/// runs dry in 1.5% of races"
fn expected_text(e: &Expected) -> String {
    let mut text = format!(
        "P{:.1} (P{:.0}–P{:.0}) in class, {:.1} laps",
        e.pos_mean, e.pos_p10, e.pos_p90, e.laps_mean,
    );
    if e.p_dry > 0.0 {
        text.push_str(&format!(", runs dry in {:.1}% of races", e.p_dry * 100.0));
    }
    if e.p_out_of_tyres > 0.0 {
        text.push_str(&format!(
            ", out of tyres in {:.1}%",
            e.p_out_of_tyres * 100.0
        ));
    }
    text
}

/// "+0.40 places (±0.10) and +3.2 s (±1.1)"
fn lead_text(lead: &LeadDelta) -> String {
    format!(
        "{:+.2} places (±{:.2}) and {:+.1} s (±{:.1})",
        lead.pos_mean, lead.pos_se, lead.time_s_mean, lead.time_s_se,
    )
}

/// `score_custom_plan`'s answer, the analyst's and Hard's, with the figures of a `plan` row of `strategy_now` and its race
/// time: "stay out to lap 30, then box: new Wet, full tank: P3.2 (P2–P5) in class, 41.0 laps,
/// 3712.4 s (3700.1–3725.0 s) at the flag; ahead of the leading move (stay out) by -0.20 places
/// (±0.10) and -2.1 s (±0.9), over 256 races"
pub(crate) fn custom_plan_text(result: &CustomPlanResult) -> String {
    let e = &result.expected;
    let plan = custom_plan_label(&result.plan);
    let mut text = format!("{plan}: {}", expected_text(e));
    if e.time_s_mean > 0.0 {
        text.push_str(&format!(
            ", {:.1} s ({:.1}–{:.1} s) at the flag",
            e.time_s_mean, e.time_s_p10, e.time_s_p90
        ));
    }
    match &result.vs_leader {
        Some((leader, lead)) => text.push_str(&format!(
            "; ahead of the leading move ({}) by {}",
            move_text(leader),
            lead_text(lead)
        )),
        None => text.push_str("; no leading move to compare with"),
    }
    text.push_str(&format!(", over {} races", e.races));
    text
}

fn custom_plan_label(plan: &CustomPlan) -> String {
    match plan {
        CustomPlan::Move(m) => move_text(m),
        CustomPlan::StopOnLap { lap, service } => {
            format!("stay out to lap {lap}, then box: {}", service_text(service))
        }
        CustomPlan::WithFuelTarget { plan, schedule } => format!(
            "{} ({})",
            custom_plan_label(plan),
            crate::engineer::strategy::orders::schedule_text(schedule)
        ),
    }
}

/// "stops ~L31 (L29–L33) in 80% of races, Wet 70%" (or "keep tyres (Medium 100%)" when fuel-only)
fn stop_text(who: &str, stop: &StopForecast) -> String {
    match stop.tyre_action {
        StopTyreAction::Keep => format!(
            "{who} ~L{} (L{}–L{}) in {:.0}% of races, keep tyres ({} {:.0}%)",
            stop.lap_median,
            stop.lap_p10,
            stop.lap_p90,
            stop.share * 100.0,
            stop.compound.name,
            stop.compound_share * 100.0,
        ),
        StopTyreAction::FullSet | StopTyreAction::Partial => format!(
            "{who} ~L{} (L{}–L{}) in {:.0}% of races, {} {:.0}%",
            stop.lap_median,
            stop.lap_p10,
            stop.lap_p90,
            stop.share * 100.0,
            stop.compound.name,
            stop.compound_share * 100.0,
        ),
    }
}

/// A move in words: "stay out", "stay out (save: cut a stop — stint 1: -4.0%, stint 2: push)",
/// "box now: new Medium, fuel to the flag", "box opposite vehicle 4 (if it stays out): ..."
fn move_text(m: &Move) -> String {
    move_with(m, service_text, true)
}

/// A move's call, as the engine counts how long one leads (`held_for`, `search::same_call`): its
/// kind, target, compound (in any case), tyres and repair, whatever the fuel: "box now: new
/// medium, repair". Saving moves key strictly on their coarse [`SaveGoal`] so small `save_pct`
/// drift never triggers flip churn.
pub(crate) fn call_text(m: &Move) -> String {
    let service =
        |service: &PitServiceChoice| format!("{}{}", service.tyres_text(), repair_text(service));
    move_with(m, service, false).to_lowercase()
}

/// Whether `call`, as [`call_text`] words it, is a box now
pub(crate) fn call_boxes_now(call: &str) -> bool {
    call.starts_with("box now: ")
}

fn stint_plan_text(plan: &crate::engineer::strategy::StintFuelPlan) -> String {
    use crate::engineer::strategy::{StintSaveSchedule, orders::PhaseBound};
    let fmt_pct = |pct: f64| {
        if pct > 0.05 {
            format!("-{pct:.1}%")
        } else {
            "push".into()
        }
    };
    plan.by_stint
        .iter()
        .map(|(&stint, sched)| match sched {
            StintSaveSchedule::Constant(pct) => format!("stint {stint}: {}", fmt_pct(*pct)),
            StintSaveSchedule::Phases(phases) => {
                let chain = phases
                    .iter()
                    .map(|p| {
                        let base = fmt_pct(p.save_pct);
                        match p.bound {
                            Some(PhaseBound::UntilRaceLap(lap)) => format!("{base} until L{lap}"),
                            Some(PhaseBound::StintLaps(laps)) => format!("{base} for {laps}L"),
                            None => base,
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" -> ");
                format!("stint {stint}: {chain}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A move in words, its stop as `service` words it
fn move_with(
    m: &Move,
    service: impl Fn(&PitServiceChoice) -> String,
    include_save_details: bool,
) -> String {
    match m {
        Move::StayOut => "stay out".into(),
        Move::StayOutSave { goal, plan } => {
            if include_save_details && !plan.by_stint.is_empty() {
                format!(
                    "stay out (save: {} — {})",
                    goal.label(),
                    stint_plan_text(plan)
                )
            } else {
                format!("stay out save: {}", goal.label())
            }
        }
        Move::BoxNow(stop) => format!("box now: {}", service(stop)),
        Move::BoxOpposite {
            target_vehicle_id,
            service: stop,
        } => format!(
            "box opposite vehicle {target_vehicle_id} (if it stays out): {}",
            service(stop)
        ),
        Move::Mirror {
            target_vehicle_id,
            service: stop,
        } => format!(
            "mirror vehicle {target_vehicle_id} (if it pits): {}",
            service(stop)
        ),
    }
}

fn service_text(service: &PitServiceChoice) -> String {
    let fuel = match &service.fuel {
        FuelTarget::ToFlag => "fuel to the flag".to_owned(),
        FuelTarget::Full => "full tank".to_owned(),
        FuelTarget::ShortFillLaps(laps) => format!("fuel for {laps:.0} laps"),
    };
    let post_save = service
        .post_stop_plan
        .as_ref()
        .filter(|p| p.has_any_saving())
        .map(|p| format!(", then save ({})", stint_plan_text(p)))
        .unwrap_or_default();
    format!(
        "{}, {fuel}{}{post_save}",
        service.tyres_text(),
        repair_text(service)
    )
}

fn repair_text(service: &PitServiceChoice) -> &'static str {
    if service.repair_bodywork {
        ", repair"
    } else {
        ""
    }
}

fn wake_text(wake: &WakeEvent) -> String {
    match wake {
        WakeEvent::LapFinished => "our lap finishing".into(),
        WakeEvent::Damage => "our damage".into(),
        WakeEvent::PhaseChanged => "the session phase".into(),
        WakeEvent::WeatherChanged => "the rain or wetness changing".into(),
        WakeEvent::RivalPitStateChanged { vehicle_id, pit } => {
            let what = match pit {
                RivalPit::Requested => "requesting a stop",
                RivalPit::Entered => "entering the pits",
                RivalPit::Left => "leaving the pits",
            };
            format!("vehicle {vehicle_id} {what}")
        }
        WakeEvent::OurStopFinished => "our stop finishing".into(),
        WakeEvent::PitMenuChanged => "the pit menu not taking a stop".into(),
        WakeEvent::OrdersChanged => "pilot strategy orders changing".into(),
        WakeEvent::WeatherSurprise => "a weather surprise".into(),
    }
}

#[cfg(test)]
pub(crate) mod replay;

#[cfg(test)]
mod tests {
    use super::*;

    /// The derived tables, with the few of the recording's the feed reads, of a race 300 s in with
    /// 1500 s left on a 1000 m track: the player (1) and a rival (2) of one class on their fourth
    /// lap, the player a quarter round and the rival halfway, both at 100 s a lap. As in LMU's
    /// recordings, no pit speed limit
    fn tables() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id INTEGER PRIMARY KEY, session_time REAL, phase TEXT, \
                 full_course_yellow TEXT, track_temperature REAL);
             CREATE TABLE telemetry (id INTEGER PRIMARY KEY, vehicle_id INTEGER, \
                 session_time REAL, lap_distance REAL, in_pit_lane INTEGER, speed REAL, fuel REAL, \
                 virtual_energy REAL, gap_to_car_ahead REAL);
             CREATE TABLE car_state (id INTEGER PRIMARY KEY, telemetry_id INTEGER, \
                 vehicle_id INTEGER, body_damage_front INTEGER, parts_detached INTEGER);
             CREATE TABLE telemetry_wheel (telemetry_id INTEGER, wheel INTEGER, tire_flat INTEGER, \
                 wheel_detached INTEGER, surface_type INTEGER);
             INSERT INTO race_state (session_type, session_number, track, track_length_m, \
                 session_time_s, time_left_s, player_vehicle_id, track_c) \
                 VALUES ('race', 1, 'Test Ring', 1000, 300, 1500, 1, 30);
             INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, vehicle, \
                 vehicle_class, lap, laps_completed, lap_distance_m, lap_elapsed_s, last_lap_s, \
                 energy_left_pct, front_compound, finish_status, pit_state, telemetry_id) VALUES \
                 (1, 1, 1, 'Car A', 'Hypercar', 4, 3, 250, 25, 100, 60, 'Medium', 'none', \
                     'none', 1000), \
                 (2, 0, 2, 'Car B', 'Hypercar', 4, 3, 500, 50, 100, 70, 'Medium', 'none', \
                     'requested', 1000);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_lap, energy_per_lap_pct) \
                 VALUES (1, 1, 1, 1, 10), (2, 2, 1, 1, NULL);",
        )
        .unwrap();
        conn
    }

    fn read_now(conn: &Connection) -> Now {
        Now::read(conn, &Followed::default(), Arc::default())
            .unwrap()
            .unwrap()
    }

    fn pit(states: &[(i64, &str)]) -> BTreeMap<i64, String> {
        (states.iter())
            .map(|(vehicle, state)| (*vehicle, (*state).to_owned()))
            .collect()
    }

    #[test]
    fn a_call_is_its_move_whatever_the_fuel() {
        let stop = |compound: &str, fuel, change_tyres| {
            let service = match change_tyres {
                true => PitServiceChoice::new_set(Compound::from_name(compound), fuel),
                false => PitServiceChoice::keep(fuel),
            };
            PitServiceChoice {
                repair_bodywork: true,
                ..service
            }
        };
        let call = |service| call_text(&Move::BoxNow(service));
        let short = call(stop("Medium", FuelTarget::ShortFillLaps(12.0), true));
        assert_eq!(short, "box now: new medium, repair");
        // As `same_call` counts them: the fuel and the compound's case don't change the call
        for same in [
            stop("Medium", FuelTarget::ShortFillLaps(11.0), true),
            stop("MEDIUM", FuelTarget::ToFlag, true),
        ] {
            assert_eq!(call(same), short);
        }
        // The tyres, the compound and the target do
        assert_ne!(call(stop("Medium", FuelTarget::ToFlag, false)), short);
        assert_ne!(call(stop("Hard", FuelTarget::ToFlag, true)), short);
        let service = stop("Medium", FuelTarget::Full, true);
        assert_ne!(
            call_text(&Move::Mirror {
                target_vehicle_id: 4,
                service: service.clone()
            }),
            call_text(&Move::Mirror {
                target_vehicle_id: 5,
                service
            })
        );
        assert_eq!(call_text(&Move::StayOut), "stay out");
        // Only a box now boxes whatever the rivals do
        assert!(call_boxes_now(&short));
        for other in [
            Move::StayOut,
            Move::BoxOpposite {
                target_vehicle_id: 4,
                service: stop("Medium", FuelTarget::Full, true),
            },
        ] {
            assert!(!call_boxes_now(&call_text(&other)), "{other:?}");
        }
    }

    #[test]
    fn wakes_follow_what_changed() {
        let class = BTreeSet::from([2]);
        let before = Signals {
            our_lap: Some(3),
            pit: pit(&[(1, "exiting"), (2, "none"), (3, "none")]),
            ..Signals::default()
        };
        assert_eq!(wakes(&before, &before, 1, &class), []);

        // Our first lap seen is no lap finishing
        let first = Signals {
            our_lap: None,
            ..before.clone()
        };
        assert_eq!(wakes(&first, &before, 1, &class), []);

        let mut now = before.clone();
        now.our_lap = Some(4);
        now.damage.flat = true;
        now.phase = (Some("green".into()), Some("pending".into()));
        now.rain_level = Some(1);
        now.surprise_at = Some(250.0);
        // Our stop done, back on track; the rival's requested; a car of another class isn't
        // followed
        now.pit = pit(&[(1, "none"), (2, "requested"), (3, "requested")]);
        assert_eq!(
            wakes(&before, &now, 1, &class),
            [
                WakeEvent::LapFinished,
                WakeEvent::Damage,
                WakeEvent::PhaseChanged,
                WakeEvent::WeatherChanged,
                WakeEvent::WeatherSurprise,
                WakeEvent::OurStopFinished,
                WakeEvent::RivalPitStateChanged {
                    vehicle_id: 2,
                    pit: RivalPit::Requested,
                },
            ]
        );

        // LMU never reports `stopped`: our stop is done as we're back to none from the lane
        let ours = |old, new| {
            let before = Signals {
                pit: pit(&[(1, old)]),
                ..Signals::default()
            };
            let now = Signals {
                pit: pit(&[(1, new)]),
                ..Signals::default()
            };
            wakes(&before, &now, 1, &class) == [WakeEvent::OurStopFinished]
        };
        assert!(ours("entering", "none") && ours("exiting", "none"));
        assert!(!ours("entering", "exiting") && !ours("requested", "none"));

        // After the leader's flag (`over`), rival pit toggles don't re-root the strategy engine
        let mut over_before = before.clone();
        over_before.phase = (Some("over".into()), None);
        let mut over_now = over_before.clone();
        over_now.pit = pit(&[(1, "exiting"), (2, "requested"), (3, "none")]);
        assert_eq!(wakes(&over_before, &over_now, 1, &class), []);

        // Damage wakes as it gets worse, not as it stays or mends
        let damaged = |body, steps| Signals {
            damage: Damage {
                body,
                steps,
                ..Damage::default()
            },
            ..Signals::default()
        };
        let wake = |a: &Signals, b: &Signals| wakes(a, b, 1, &class) == [WakeEvent::Damage];
        assert!(wake(&damaged(0, 0), &damaged(1, 0)));
        assert!(wake(&damaged(1, 1), &damaged(1, 2)));
        // A hit to another zone, with one already at 2
        assert!(wake(&damaged(2, 0), &damaged(4, 0)));
        assert!(!wake(&damaged(2, 2), &damaged(2, 2)));
        assert!(!wake(&damaged(2, 2), &damaged(0, 0)));
        // The same surprise is woken for once
        let surprised = Signals {
            surprise_at: Some(250.0),
            ..Signals::default()
        };
        assert_eq!(wakes(&surprised, &surprised, 1, &class), []);
    }

    #[test]
    fn a_rival_requesting_and_cancelling_within_the_hold_wakes_nothing() {
        let rival = |vehicle_id, pit| WakeEvent::RivalPitStateChanged { vehicle_id, pit };
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut hold = RequestHold::default();
        // Two rivals flapping `none` <-> `requested` over 15 s
        for (s, pit) in [
            (0, RivalPit::Requested),
            (3, RivalPit::Left),
            (5, RivalPit::Requested),
            (14, RivalPit::Left),
        ] {
            assert_eq!(hold.filter(vec![rival(12, pit)], at(s), false), []);
            assert_eq!(hold.filter(vec![rival(42, pit)], at(s), false), []);
        }
        // Nothing waiting, so nothing comes due later
        assert_eq!(hold.filter(vec![], at(120), false), []);
    }

    #[test]
    fn a_rival_requesting_past_the_hold_wakes_once_and_its_cancelling_wakes() {
        let rival = |pit| WakeEvent::RivalPitStateChanged {
            vehicle_id: 7,
            pit,
        };
        let t0 = Instant::now();
        let mut hold = RequestHold::default();
        assert_eq!(hold.filter(vec![rival(RivalPit::Requested)], t0, false), []);
        let before = t0 + REQUEST_HOLD - Duration::from_secs(1);
        assert_eq!(hold.filter(vec![], before, false), []);
        let due = t0 + REQUEST_HOLD;
        assert_eq!(
            hold.filter(vec![], due, false),
            [rival(RivalPit::Requested)]
        );
        // Told once
        assert_eq!(hold.filter(vec![], due + REQUEST_HOLD, false), []);
        // A cancelling of a request that was woken for goes on, so the worker drops its stop
        // surprise
        assert_eq!(
            hold.filter(vec![rival(RivalPit::Left)], due + REQUEST_HOLD, false),
            [rival(RivalPit::Left)]
        );
    }

    #[test]
    fn a_rivals_stop_wakes_at_once_whether_or_not_its_request_was_held() {
        let rival = |pit| WakeEvent::RivalPitStateChanged {
            vehicle_id: 7,
            pit,
        };
        let t0 = Instant::now();
        let mut hold = RequestHold::default();
        // The entry within the hold: it goes at once, and the request isn't woken for after it
        assert_eq!(hold.filter(vec![rival(RivalPit::Requested)], t0, false), []);
        let entry = t0 + Duration::from_secs(5);
        assert_eq!(
            hold.filter(vec![rival(RivalPit::Entered)], entry, false),
            [rival(RivalPit::Entered)]
        );
        assert_eq!(hold.filter(vec![], t0 + REQUEST_HOLD * 2, false), []);
        // Back on track from the lane: the stop done goes at once, and leaves nothing waiting
        assert_eq!(
            hold.filter(vec![rival(RivalPit::Left)], t0 + REQUEST_HOLD * 3, false),
            [rival(RivalPit::Left)]
        );
        // A stop entered with no request seen
        assert_eq!(
            hold.filter(vec![rival(RivalPit::Entered)], t0, false),
            [rival(RivalPit::Entered)]
        );
        // Other wakes pass through untouched
        assert_eq!(
            hold.filter(vec![WakeEvent::LapFinished], t0, false),
            [WakeEvent::LapFinished]
        );
    }

    #[test]
    fn laps_are_sent_complete_with_what_the_pool_may_trust() {
        let conn = tables();
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, \
                 complete, green, fuel_start_l, fuel_used_l, energy_start_pct, energy_used_pct, \
                 front_compound, rear_compound) VALUES \
                 (1, 2, 10, 19, 100, 100, 1, 1, 50, 2, 80, 10, 'Medium', 'Medium'), \
                 (2, 2, 11, 20, 100, 99.5, 1, 1, 30, 2, 85, 10, '', ''), \
                 (1, 3, 21, NULL, 200, NULL, 0, 1, 48, NULL, 70, NULL, 'Medium', 'Medium'), \
                 (3, 2, 12, 22, 100, 101, 1, 1, NULL, NULL, NULL, NULL, 'Medium', 'Medium');
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, life_start_pct, life_end_pct) \
                 VALUES (1, 2, 0, 90, 88), (1, 2, 1, 90, 87.5), (2, 2, 0, 90, 80);
             INSERT INTO car_state (telemetry_id, vehicle_id, body_damage_front) VALUES (15, 2, 2);",
        )
        .unwrap();
        let now = read_now(&conn);

        let ours = lap_row(&conn, &now, 1, 2).unwrap().unwrap();
        assert!(ours.is_player);
        assert_eq!(
            (ours.class.as_str(), ours.car_model.as_str()),
            ("Hypercar", "Car A")
        );
        assert_eq!((ours.time_s, ours.fuel_start_l), (Some(100.0), Some(50.0)));
        // The most worn tyre's wear
        assert_eq!(ours.wear_pct, Some(2.5));
        // No temperature series: the track's now
        assert_eq!(ours.track_temp_c, Some(30.0));
        assert_eq!(ours.heavy_damage, None);
        assert_eq!(ours.front_compound, Some(Compound::from_name("Medium")));

        // A rival's fuel and wear aren't to be trusted; its energy is
        let rival = lap_row(&conn, &now, 2, 2).unwrap().unwrap();
        assert!(!rival.is_player);
        assert_eq!((rival.fuel_start_l, rival.wear_pct), (None, None));
        assert_eq!(rival.energy_start_pct, Some(85.0));
        // Its front bodywork at 2 by the lap's end
        assert_eq!(rival.heavy_damage, Some(true));
        // A nameless compound is none
        assert_eq!(rival.front_compound, None);

        // A lap under way, and a car no longer in the session
        assert!(lap_row(&conn, &now, 1, 3).unwrap().is_none());
        assert!(lap_row(&conn, &now, 3, 2).unwrap().is_none());

        // Mid-lap heavy damage repaired in the pit box before the line still counts on the in lap
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, \
                 complete, green, pit, front_compound, rear_compound) VALUES \
                 (1, 4, 30, 40, 300, 140, 1, 1, 1, 'Medium', 'Medium');
             INSERT INTO car_state (telemetry_id, vehicle_id, body_damage_front) VALUES \
                 (29, 1, 0), (35, 1, 2), (39, 1, 0);",
        )
        .unwrap();
        let repaired_in_lap = lap_row(&conn, &now, 1, 4).unwrap().unwrap();
        assert_eq!(repaired_in_lap.heavy_damage, Some(true));
    }

    #[test]
    fn our_lap_rows_mark_an_excursion_a_flat_and_traffic() {
        // A 100 s lap of 100 rows, two wheels on `surface` and a flat RL for some of them, the car
        // ahead `gap` away on the first half
        let read = |surface: i64, off_rows: i64, flat_rows: i64, gap: f64| {
            let conn = tables();
            conn.execute_batch(
                "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, \
                     complete, green) VALUES (1, 2, 1, 100, 100, 100, 1, 1), \
                     (2, 2, 1, 100, 100, 100, 1, 1);",
            )
            .unwrap();
            for id in 1..=100 {
                conn.execute(
                    "INSERT INTO telemetry (id, vehicle_id, gap_to_car_ahead) VALUES (?, 1, ?)",
                    params![id, if id <= 50 { gap } else { -20.0 }],
                )
                .unwrap();
                for wheel in 0..4 {
                    let off = wheel < 2 && id <= off_rows;
                    conn.execute(
                        "INSERT INTO telemetry_wheel VALUES (?, ?, ?, 0, ?)",
                        params![id, wheel, wheel == 2 && id <= flat_rows, surface * i64::from(off)],
                    )
                    .unwrap();
                }
            }
            let now = read_now(&conn);
            let rival = lap_row(&conn, &now, 2, 2).unwrap().unwrap();
            assert!(!rival.off_track && !rival.flat && !rival.held_up);
            let ours = lap_row(&conn, &now, 1, 2).unwrap().unwrap();
            (ours.off_track, ours.flat, ours.held_up)
        };
        assert_eq!(read(4, 0, 0, -3.0), (false, false, false));
        assert_eq!(read(4, 9, 0, -3.0), (true, false, false));
        // A kerb is the circuit's
        assert_eq!(read(5, 9, 0, -3.0), (false, false, false));
        assert_eq!(read(4, 0, 1, -3.0), (false, true, false));
        // LMU's gaps are negative, other sims' positive, and 0 is to no car
        assert_eq!(read(4, 0, 0, -0.8), (false, false, true));
        assert_eq!(read(4, 0, 0, 0.8), (false, false, true));
        assert_eq!(read(4, 0, 0, 0.0), (false, false, false));
    }

    #[test]
    fn our_damage_notes_the_laps_it_began_and_last_changed_on() {
        let conn = tables();
        let mut followed = Followed::default();
        // Each lap's front bodywork zone, and the laps the damage began and last changed on
        for (lap, zone, expected) in [
            (4, 0, None),
            (5, 1, Some((5, 5))),
            (6, 1, Some((5, 5))),
            (7, 2, Some((5, 7))),
            (8, 2, Some((5, 7))),
            (9, 0, None),
            (10, 1, Some((10, 10))),
        ] {
            conn.execute("UPDATE cars_now SET lap = ? WHERE vehicle_id = 1", [lap])
                .unwrap();
            conn.execute(
                "INSERT INTO car_state (telemetry_id, vehicle_id, body_damage_front) \
                 VALUES (?, 1, ?)",
                [lap, zone],
            )
            .unwrap();
            let damage = followed.live_damage(&conn, &read_now(&conn)).unwrap();
            let laps = damage.map(|d| (d.since_lap, d.changed_lap));
            assert_eq!(laps, expected, "lap {lap}");
        }
    }

    #[test]
    fn a_fronts_only_stop_records_the_fronts_changed() {
        let conn = tables();
        // In on lap 21, out on lap 22 on two new fronts, the rears kept, one compound
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, complete, \
                 front_compound, rear_compound) VALUES \
                 (1, 20, 10, 29, 1, 'Medium', 'Medium'), \
                 (1, 21, 30, 49, 1, 'Medium', 'Medium'), \
                 (1, 22, 50, 69, 1, 'Medium', 'Medium');
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, life_start_pct, life_end_pct) \
                 VALUES (1, 21, 0, 73, 71), (1, 21, 1, 88, 87), (1, 21, 2, 78, 77), \
                 (1, 21, 3, 81, 80), (1, 22, 0, 100, 99), (1, 22, 1, 100, 99.5), \
                 (1, 22, 2, 77, 76), (1, 22, 3, 80, 79);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_reason, start_lap) \
                 VALUES (3, 1, 2, 'pit stop', 22);",
        )
        .unwrap();
        let stops = Followed::default()
            .new_stops(&conn, &read_now(&conn), None)
            .unwrap();
        let [stop] = stops.as_slice() else {
            panic!("{stops:?}");
        };
        assert_eq!(stop.record.corners_changed, Some([true, true, false, false]));
    }

    #[test]
    fn a_lap_reads_the_waters_wetness_over_it_else_the_steps() {
        let conn = tables();
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s,                  complete, green, wetness_avg_pct, front_compound, rear_compound) VALUES                  (1, 2, 10, 19, 100, 100, 1, 1, 5, 'Medium', 'Medium');",
        )
        .unwrap();
        // LMU's step held at 5% while the water's wetness rose from 6% to 10% halfway round
        let water = Arc::new(vec![(50.0, Some(0.06)), (150.0, Some(0.10))]);
        let now = Now::read(&conn, &Followed::default(), water).unwrap().unwrap();
        let lap = lap_row(&conn, &now, 1, 2).unwrap().unwrap();
        assert!((lap.wetness_avg_pct.unwrap() - 8.0).abs() < 1e-9);
        // Without the water followed (an earlier session's laps): LMU's step
        let lap = lap_row(&conn, &read_now(&conn), 1, 2).unwrap().unwrap();
        assert_eq!(lap.wetness_avg_pct, Some(5.0));
    }

    #[test]
    fn laps_noted_stay_noted_until_sent() {
        let conn = tables();
        Feed::new(&conn).unwrap();
        let now = read_now(&conn);
        let noted = |conn: &Connection| -> Vec<(i64, i64)> {
            (noted_laps(conn, &now).unwrap().iter())
                .map(|lap| (lap.vehicle_id, lap.lap))
                .collect()
        };
        let sent = |conn: &Connection| conn.execute("DELETE FROM temp.strategy_laps", []).unwrap();
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, time_s, complete) VALUES \
                 (1, 1, 100, 1), (2, 1, 99, 1), (1, 2, NULL, 0);",
        )
        .unwrap();
        assert_eq!(noted(&conn), [(1, 1), (2, 1)]);
        // Read again, as after a send that failed: still there
        assert_eq!(noted(&conn), [(1, 1), (2, 1)]);
        sent(&conn);
        assert_eq!(noted(&conn), []);
        // Turned invalid, and its tyres read
        conn.execute_batch(
            "UPDATE lap_stats SET invalid = 1 WHERE vehicle_id = 2 AND lap = 1;
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel) VALUES (1, 1, 0);",
        )
        .unwrap();
        assert_eq!(noted(&conn), [(1, 1), (2, 1)]);
        sent(&conn);
        // Our lap 2 noted, once complete it's sent
        conn.execute(
            "UPDATE lap_stats SET complete = 1, time_s = 101 WHERE lap = 2",
            [],
        )
        .unwrap();
        assert_eq!(noted(&conn), [(1, 2)]);
    }

    #[test]
    fn a_stop_is_read_once_its_out_lap_is_done() {
        let conn = tables();
        // In on lap 3, damaged on the way in after the lap began; out on lap 4 on new softs,
        // refuelled and mended. Stopped in its box from 335 s to 360 s, the speed jittering. The box
        // is before the line, as at Imola: lap 3 already ends refilled, so only the lane's own
        // rows show what went in
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, complete, fuel_end_l, \
                 fuel_start_l, energy_end_pct, energy_start_pct, front_compound) VALUES \
                 (1, 2, 10, 29, 1, 10, 12, 10, 20, 'Medium'), \
                 (1, 3, 30, 49, 1, 60, 10, 100, 10, 'Medium'), \
                 (1, 4, 50, NULL, 0, 50, 60, 90, 100, 'Soft');
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, life_start_pct, life_end_pct) \
                 VALUES (1, 3, 0, 45, 99.9), (1, 4, 0, 99.9, 98);
             INSERT INTO car_state (telemetry_id, vehicle_id, body_damage_front) \
                 VALUES (25, 1, 0), (33, 1, 1), (55, 1, 0);
             INSERT INTO telemetry (id, vehicle_id, session_time, lap_distance, in_pit_lane, \
                 speed, fuel, virtual_energy) VALUES \
                 (32, 1, 320, 850, 0, 50, 5.2, 0.081), (35, 1, 330, 900, 1, 16, 5, 0.08), \
                 (40, 1, 335, 950, 1, 0.5, 5, 0.08), (42, 1, 340, 950, 1, 0, 30, 0.5), \
                 (45, 1, 345, 950, 1, 0.6, 50, 0.8), (48, 1, 360, 950, 1, 0.2, 60, 1.0), \
                 (52, 1, 362, 980, 1, 16, 60, 1.0), (58, 1, 365, 200, 0, 50, 60, 1.0);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_reason, start_lap) \
                 VALUES (3, 1, 2, 'pit stop', 4);",
        )
        .unwrap();
        let mut followed = Followed::default();
        assert!(
            followed
                .new_stops(&conn, &read_now(&conn), None)
                .unwrap()
                .is_empty()
        );

        conn.execute(
            "UPDATE lap_stats SET complete = 1, last_id = 60 WHERE lap = 4",
            [],
        )
        .unwrap();
        let now = read_now(&conn);
        let stops = followed.new_stops(&conn, &now, None).unwrap();
        let [new_stop] = stops.as_slice() else {
            panic!("{stops:?}");
        };
        assert!(new_stop.finalized);
        let stop = &new_stop.record;
        assert!(stop.is_player);
        assert_eq!((stop.vehicle_id, stop.lap), (1, 3));
        assert_eq!(stop.compound_before, Some(Compound::from_name("Medium")));
        assert_eq!(stop.compound_after, Some(Compound::from_name("Soft")));
        assert_eq!(
            (stop.fuel_added_l, stop.energy_added_pct),
            (Some(55.0), Some(92.0))
        );
        // The damage taken on the in lap counts: it was there at pit entry
        assert_eq!(
            (stop.corners_changed.map(|c| c.contains(&true)), stop.repaired),
            (Some(true), Some(true))
        );
        // Without a pit speed limit: from its first row stopped to its last
        assert_eq!(stop.stationary_s, Some(25.0));
        // Not read again until sent, then not again
        assert_eq!(followed.new_stops(&conn, &now, None).unwrap().len(), 1);
        followed.mark_stops_sent(&stops);
        assert!(followed.new_stops(&conn, &now, None).unwrap().is_empty());
    }

    #[test]
    fn the_race_root_puts_each_car_at_its_line() {
        let conn = tables();
        // Telemetry has us over the line into lap 5 while the standings still count 3 laps; the
        // rival on its way to its box, its compound not read yet; our front bodywork at 2
        conn.execute_batch(
            "INSERT INTO wheels_now (vehicle_id, wheel, life_left_pct, stint_wear_pct_per_lap, \
                 flat) VALUES (1, 0, 80, 2, 1), (1, 1, 90, 1, 0);
             UPDATE cars_now SET lap = 5 WHERE vehicle_id = 1;
             UPDATE cars_now SET pit_state = 'entering', front_compound = NULL \
                 WHERE vehicle_id = 2;
             INSERT INTO car_state (telemetry_id, vehicle_id, body_damage_front) \
                 VALUES (900, 1, 2);",
        )
        .unwrap();
        let weather = WeatherState {
            t: 300.0,
            level: 0,
            water: 0.0,
            step: 0,
            track_c: 30.0,
        };
        let now = read_now(&conn);
        let race = race_root(&conn, &now, weather.clone(), None, 7.5)
            .unwrap()
            .unwrap();
        let [us, rival] = race.cars.as_slice() else {
            panic!("{:?}", race.cars);
        };
        assert!(us.is_us && !rival.is_us);
        // A quarter round, by distance and time alike: 75 s to the line, on telemetry's lap
        assert_eq!((us.laps, us.race_time_s), (5, 375.0));
        assert_eq!((rival.laps, rival.race_time_s), (4, 350.0));
        // Energy, at 10% a lap for the rest of the lap; the rival's burn taken as ours
        assert_eq!((us.fuel, us.burn_per_lap, us.tank), (52.5, 10.0, 100.0));
        assert_eq!((rival.fuel, rival.burn_per_lap), (65.0, 10.0));
        // Each of our tyres, a lap's wear on for the rest of the lap; a wheel without a row unknown
        let treads = us.tyres.each_ref().map(|t| t.tread_pct);
        assert_eq!(treads, [Some(78.5), Some(89.25), None, None]);
        assert!(rival.tyres.iter().all(|t| t.tread_pct.is_none()));
        let flats = us.tyres.each_ref().map(|t| t.flat);
        assert_eq!(flats, [true, false, false, false]);
        assert!(!rival.tyres.iter().any(|t| t.flat));
        // Entering the pit lane is stopping
        assert!(rival.pit_requested && !us.pit_requested);
        assert_eq!(rival.compound(), &Compound::from_name("Medium"));
        // Two levels of bodywork damage to repair
        assert!(us.heavy_damage);
        assert_eq!((us.repair_s, rival.repair_s), (15.0, 0.0));
        // The clock as the leader (us, a lap up) crosses its line, 75 s from now
        assert_eq!(
            race.length,
            RaceLength::Timed {
                time_left_s: 1425.0,
                extra_lap: false,
            }
        );

        // A race by laps
        conn.execute(
            "UPDATE race_state SET max_laps = 10, time_left_s = NULL",
            [],
        )
        .unwrap();
        let race = race_root(&conn, &read_now(&conn), weather, None, 7.5)
            .unwrap()
            .unwrap();
        assert_eq!(race.length, RaceLength::Laps { total: 10 });
    }

    fn weather_now() -> WeatherState {
        WeatherState {
            t: 300.0,
            level: 0,
            water: 0.0,
            step: 0,
            track_c: 30.0,
        }
    }

    #[test]
    fn the_root_reads_each_wheel() {
        let conn = tables();
        // The rival on Hard fronts and Medium rears, by index; we're on lap 25, our FL changed for
        // a new tyre and our FR for a used one at the stop before lap 22, our RR flat
        conn.execute_batch(
            "UPDATE cars_now SET front_compound = 'Hard', rear_compound = 'Medium' \
                 WHERE vehicle_id = 2;
             UPDATE cars_now SET lap = 25, laps_completed = 24 WHERE vehicle_id = 1;
             INSERT INTO wheels_now (vehicle_id, wheel, life_left_pct, compound, flat) VALUES \
                 (2, 0, NULL, 1, 0), (2, 1, NULL, 1, 0), (2, 2, NULL, 0, 0), (2, 3, NULL, 0, 0), \
                 (1, 0, 90, 0, 0), (1, 1, 80, 0, 0), (1, 2, 50, 0, 0), (1, 3, 50, 0, 1);
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, life_start_pct, life_end_pct) \
                 VALUES (1, 21, 0, 60, 58), (1, 22, 0, 100, 98), \
                 (1, 21, 1, 50, 48), (1, 22, 1, 89, 87), \
                 (1, 21, 2, 60, 58), (1, 22, 2, 58, 56), \
                 (1, 21, 3, 60, 58), (1, 22, 3, 58, 56);",
        )
        .unwrap();
        let race = race_root(&conn, &read_now(&conn), weather_now(), None, 7.5)
            .unwrap()
            .unwrap();
        let [us, rival] = race.cars.as_slice() else {
            panic!("{:?}", race.cars);
        };
        let (hard, medium) = (Compound::from_name("Hard"), Compound::from_name("Medium"));
        let compounds = rival.tyres.each_ref().map(|t| t.compound.clone());
        assert_eq!(compounds, [hard.clone(), hard, medium.clone(), medium]);
        // Lap 25 is our fourth on the FL and FR tyres, our 25th on the rears
        let laps = us.tyres.each_ref().map(|t| t.laps);
        assert_eq!(laps, [4.0, 4.0, 25.0, 25.0]);
        assert_eq!(race.our_fitted_used_pct, [None, Some(89.0), None, None]);
        let flats = us.tyres.each_ref().map(|t| t.flat);
        assert_eq!(flats, [false, false, false, true]);
    }

    #[test]
    fn a_new_tyre_for_a_punctured_one_is_not_taken_as_used() {
        // The box after the line, as at Monza: the RL punctured on lap 11, so the out lap (12)
        // starts on it at 0 and ends on the new one. The FL went for a used one at 80%
        let conn = tables();
        conn.execute_batch(
            "UPDATE cars_now SET lap = 13, laps_completed = 12 WHERE vehicle_id = 1;
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, life_start_pct, life_end_pct) \
                 VALUES (1, 11, 0, 60, 58), (1, 12, 0, 58, 79.7), \
                 (1, 11, 2, 96.7, 0), (1, 12, 2, 0, 99.5);",
        )
        .unwrap();
        let race = race_root(&conn, &read_now(&conn), weather_now(), None, 7.5)
            .unwrap()
            .unwrap();
        assert_eq!(race.our_fitted_used_pct, [Some(79.7), None, None, None]);
        assert_eq!(race.cars[0].tyres[2].laps, 2.0);
    }

    #[test]
    fn the_compound_debt_is_owed_per_axle() {
        let conn = tables();
        // The rules want a change; our fronts went Medium to Hard, the rears stayed on Medium
        conn.execute_batch(
            "INSERT INTO sessions_now (status, compound_change_required) VALUES ('current', 1);
             UPDATE cars_now SET front_compound = 'Hard', rear_compound = 'Medium' \
                 WHERE vehicle_id = 1;
             INSERT INTO lap_stats (vehicle_id, lap, front_compound, rear_compound) VALUES \
                 (1, 1, 'Medium', 'Medium'), (1, 2, 'Medium', 'Medium'), (1, 3, 'Hard', 'Medium');",
        )
        .unwrap();
        let race = race_root(&conn, &read_now(&conn), weather_now(), None, 7.5)
            .unwrap()
            .unwrap();
        let us = race.cars.iter().find(|car| car.is_us).unwrap();
        let medium = Compound::from_name("Medium");
        assert_eq!(
            us.must_change_off,
            [None, None, Some(medium.clone()), Some(medium)]
        );
        // The rival ran one compound on both axles: it owes the change on every corner
        let rival = race.cars.iter().find(|car| !car.is_us).unwrap();
        assert!(rival.must_change_off.iter().all(Option::is_some));
    }

    /// `STRATEGY_NOW`: every plan as its `plan` row says it, the rivals stopping soonest (three
    /// at most, any not seen stopping left out), and last the stint's outlook, whose levels to
    /// leave a stop with the search doesn't give
    #[test]
    fn strategy_now_line_gives_the_plans_the_next_rival_stops_and_the_stint() {
        let medium = Compound::from_name("Medium");
        let expected = |pos_mean: f64, p_dry: f64| Expected {
            races: 64,
            pos_mean,
            pos_p10: pos_mean.floor(),
            pos_p90: pos_mean.floor() + 2.0,
            laps_mean: 41.0,
            stops_mean: 1.0,
            time_s_mean: 3712.4,
            time_s_p10: 3700.1,
            time_s_p90: 3725.0,
            p_dry,
            p_out_of_tyres: 0.0,
        };
        let stop = |lap_median: u32| StopForecast {
            share: 0.8,
            lap_p10: lap_median - 2,
            lap_median,
            lap_p90: lap_median + 2,
            compound: medium.clone(),
            compound_share: 0.7,
            tyre_action: StopTyreAction::FullSet,
        };
        let rival = |vehicle_id: i64, next_stop: Option<StopForecast>| RivalStopSummary {
            vehicle_id,
            next_stop,
            last_actual_stop_prob: None,
        };
        let strategy = StrategySnapshot {
            at_s: 1200.0,
            root_lap: 12,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 3,
            plans: vec![
                PlanSummary {
                    r#move: Move::StayOut,
                    rank: 1,
                    expected: expected(3.2, 0.0),
                    lead_over_next: Some(LeadDelta {
                        pos_mean: 0.4,
                        pos_se: 0.1,
                        time_s_mean: 3.2,
                        time_s_se: 1.1,
                    }),
                    lead_over_distinct_call: None,
                    leaves_on_wets: None,
                    lead_over_stay_out: None,
                    stay_out_over_dry_cap: false,
                    lead_over_other_kind: None,
                    held_for: 2,
                    hinges_on: Vec::new(),
                    follows: Some(stop(31)),
                    outlap_traffic: None,
                },
                PlanSummary {
                    r#move: Move::BoxNow(PitServiceChoice::new_set(
                        medium.clone(),
                        FuelTarget::ToFlag,
                    )),
                    rank: 2,
                    expected: expected(3.6, 0.015),
                    lead_over_next: None,
                    lead_over_distinct_call: None,
                    leaves_on_wets: None,
                    lead_over_stay_out: None,
                    stay_out_over_dry_cap: false,
                    lead_over_other_kind: None,
                    held_for: 0,
                    hinges_on: Vec::new(),
                    follows: None,
                    outlap_traffic: None,
                },
            ],
            advisory_save: None,
            rivals: vec![
                rival(5, Some(stop(33))),
                rival(4, None),
                rival(7, Some(stop(29))),
                rival(9, Some(stop(35))),
                rival(2, Some(stop(29))),
            ],
        };
        let stint = "fuel 2.50 L/lap, 20.0 laps left, out during lap 31 | to the flag 13.8 laps, \
                     34.5 L: 8.8 laps short on fuel, boxing at the end of this lap leave with 30.0 L";
        assert_eq!(
            strategy_now_line(&strategy, Some(strategy.at_s), Some(stint)),
            format!(
                "root L12, 0s old | #1 stay out: P3.2 (P3–P5) in class, 41.0 laps; ahead of the next by +0.40 places \
                 (±0.10) and +3.2 s (±1.1); has led 2 restarts in a row; then we stop ~L31 \
                 (L29–L33) in 80% of races, Medium 70% \
                 | #2 box now: new Medium, fuel to the flag: P3.6 (P3–P5) in class, 41.0 laps, \
                 runs dry in 1.5% of races \
                 | next rival stops: vehicle 2: stops ~L29 (L27–L31) in 80% of races, Medium 70%; \
                 vehicle 7: stops ~L29 (L27–L31) in 80% of races, Medium 70%; vehicle 5: stops \
                 ~L33 (L31–L35) in 80% of races, Medium 70% \
                 | stint now: {stint}"
            )
        );
        // Without the stint's outlook (no use per lap known yet), nor rivals stopping
        let strategy = StrategySnapshot {
            rivals: vec![rival(4, None)],
            ..strategy
        };
        let line = strategy_now_line(&strategy, None, None);
        assert!(line.starts_with("root L12 | "), "{line}");
        assert!(line.ends_with("runs dry in 1.5% of races"), "{line}");
        assert!(!line.contains("rival") && !line.contains("stint"), "{line}");
    }

    #[test]
    fn strategy_now_line_includes_root_lap_and_age() {
        let strategy = StrategySnapshot {
            at_s: 3000.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![PlanSummary {
                rank: 1,
                r#move: Move::StayOut,
                expected: Expected {
                    races: 512,
                    pos_mean: 3.0,
                    pos_p10: 2.0,
                    pos_p90: 4.0,
                    laps_mean: 56.0,
                    stops_mean: 1.0,
                    time_s_mean: 5400.0,
                    time_s_p10: 5390.0,
                    time_s_p90: 5410.0,
                    p_dry: 0.0,
                    p_out_of_tyres: 0.0,
                },
                lead_over_next: None,
                lead_over_distinct_call: None,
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
        let line = strategy_now_line(&strategy, Some(strategy.at_s + 14.2), Some("fuel 2.60 L/lap"));
        assert!(
            line.starts_with("root L30, 14s old | "),
            "STRATEGY_NOW must prefix root lap and age: {line}"
        );
    }

    #[test]
    fn pit_lane_queuing_does_not_inflate_held_up_and_rivals_read_lap_stats_traffic() {
        let conn = tables();
        // Player lap 2: 80 rows in pit lane at -0.2 s gap, 20 rows on track clear (-10 s)
        conn.execute_batch(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, \
                 complete, green, pit) VALUES (1, 2, 1, 100, 100, 100, 1, 0, 1);
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, \
                 complete, green, close_ahead_share, slower_cars_lapped, faster_cars_passed_by, \
                 same_class_close) VALUES (2, 2, 1, 100, 100, 100, 1, 1, 0.65, 2, 1, 1);",
        )
        .unwrap();
        for id in 1..=100 {
            let (in_pit, gap) = if id <= 80 { (1, -0.2) } else { (0, -10.0) };
            conn.execute(
                "INSERT INTO telemetry (id, vehicle_id, in_pit_lane, gap_to_car_ahead) \
                 VALUES (?, 1, ?, ?)",
                params![id, in_pit, gap],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO telemetry_wheel VALUES (?, 0, 0, 0, 0)",
                [id],
            )
            .unwrap();
        }
        let now = read_now(&conn);
        let ours = lap_row(&conn, &now, 1, 2).unwrap().unwrap();
        assert!(!ours.held_up, "pit lane queuing must not set held_up");
        assert_eq!(ours.close_ahead_share, Some(0.0));

        // Rival reads non-pit `close_ahead_share` and multiclass traffic columns directly
        let rival = lap_row(&conn, &now, 2, 2).unwrap().unwrap();
        assert!(rival.held_up);
        assert_eq!(rival.close_ahead_share, Some(0.65));
        assert_eq!(rival.slower_passed, 2);
        assert_eq!(rival.faster_passed_by, 1);
        assert_eq!(rival.lapped_by_faster_class, Some(true));
        assert!(rival.same_class_close);
    }

    #[test]
    fn live_class_car_ahead_tracks_same_lap_same_class_battles_and_updates_on_pass() {
        let conn = tables();
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, vehicle, \
                 vehicle_class, lap, laps_completed, lap_distance_m, lap_elapsed_s, last_lap_s, \
                 energy_left_pct, front_compound, finish_status, pit_state, telemetry_id) VALUES \
                 (3, 0, 3, 'GT3 Car', 'GT3', 4, 3, 200, 20, 110, 80, 'Medium', 'none', 'none', 1000), \
                 (4, 0, 4, 'Lapped Hyper', 'Hypercar', 3, 2, 260, 26, 100, 70, 'Medium', 'none', 'none', 1000);
             -- Lap 1 S/F crossings: car 2 (Hypercar) at 199.4, car 1 (Hypercar) at 200.0;
             -- car 3 (GT3) at 199.8 (closer, different class -> ignored);
             -- car 4 (Hypercar, 1 lap down: lap 1 ended at 299.6 -> not on lap 2 with car 1)
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, complete, green) VALUES \
                 (1, 1, 1, 10, 100.0, 100.0, 1, 1), \
                 (2, 1, 1, 10, 99.4, 100.0, 1, 1), \
                 (3, 1, 1, 10, 99.8, 100.0, 1, 1), \
                 (4, 1, 1, 10, 199.6, 100.0, 1, 1);
             -- Lap 2: car 1 overtakes car 2 and crosses first at 299.0; car 2 finishes later at 299.8
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, complete, green) VALUES \
                 (1, 2, 11, 20, 200.0, 99.0, 1, 1);",
        )
        .unwrap();
        let _feed = Feed::new(&conn).unwrap();
        let now = read_now(&conn);
        // Before car 2 finishes lap 2: car 1 sees car 2 (not GT3 car 3, not lapped car 4)
        let row_before = lap_row(&conn, &now, 1, 2).unwrap().unwrap();
        let ahead = row_before.class_car_ahead.expect("same-class rival ahead");
        assert_eq!(ahead.vehicle_id, 2);
        assert!((ahead.gap_s - 0.6).abs() < 1e-9);
        assert!(!ahead.passed);

        // Once car 2 finishes lap 2 after car 1, `noted_laps` re-emits car 1's lap 2 with passed=true
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, complete, green) \
             VALUES (2, 2, 11, 20, 199.4, 100.4, 1, 1)",
            [],
        )
        .unwrap();
        let emitted = noted_laps(&conn, &now).unwrap();
        let ours = emitted
            .iter()
            .find(|r| r.vehicle_id == 1 && r.lap == 2)
            .expect("follower re-emitted once passed rival finished");
        let after = ours
            .class_car_ahead
            .as_ref()
            .expect("same-class rival ahead after pass");
        assert_eq!(after.vehicle_id, 2);
        assert!((after.gap_s - 0.6).abs() < 1e-9, "{after:?}");
        assert!(after.passed);
    }

    #[test]
    fn plan_text_formats_stay_out_tie_margin_without_negative_ahead_of_next() {
        let make_plan = |rank: usize, lead: LeadDelta| PlanSummary {
            r#move: Move::StayOut,
            rank,
            expected: Expected {
                races: 64,
                pos_mean: 3.0,
                pos_p10: 2.0,
                pos_p90: 4.0,
                laps_mean: 40.0,
                stops_mean: 0.0,
                time_s_mean: 3600.0,
                time_s_p10: 3590.0,
                time_s_p90: 3610.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: Some(lead),
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 1,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };

        // #1 StayOut held within 0.5 s tie margin with tied positions
        let tie = make_plan(
            1,
            LeadDelta {
                pos_mean: 0.0,
                pos_se: 0.02,
                time_s_mean: -0.4,
                time_s_se: 0.1,
            },
        );
        let text = plan_text(&tie);
        assert!(
            text.contains("; held over next within 0.5 s tie margin (next: "),
            "{text}"
        );
        assert!(!text.contains("ahead of the next by"), "{text}");

        // #1 StayOut with conditional move dropped for large SE (-1.2 s outside 0.5 s margin)
        let se_held = make_plan(
            1,
            LeadDelta {
                pos_mean: 0.0,
                pos_se: 0.02,
                time_s_mean: -1.2,
                time_s_se: 1.5,
            },
        );
        let text = plan_text(&se_held);
        assert!(text.contains("; ahead of the next by "), "{text}");

        // #2 StayOut keeps standard phrasing
        let second = make_plan(
            2,
            LeadDelta {
                pos_mean: 0.0,
                pos_se: 0.02,
                time_s_mean: -0.2,
                time_s_se: 0.1,
            },
        );
        let text = plan_text(&second);
        assert!(text.contains("; ahead of the next by "), "{text}");
    }

    #[test]
    fn multiclass_live_state_builds_other_races_with_root_pit_state_and_scaled_laps() {
        let conn = tables();
        conn.execute_batch(
            "CREATE TABLE standings (id INTEGER PRIMARY KEY, vehicle_id INTEGER, \
                 estimated_lap_time REAL, pit_state TEXT);
             UPDATE race_state SET max_laps = 30, time_left_s = NULL;
             UPDATE cars_now SET vehicle_class = 'LMP2', energy_left_pct = NULL, \
                 fuel_l = 50.0, last_lap_s = 90.0 WHERE vehicle_id IN (1, 2);
             UPDATE stints SET energy_per_lap_pct = NULL, fuel_per_lap_l = 2.5 WHERE stint_id = 1;
             INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, vehicle, \
                 vehicle_class, lap, laps_completed, lap_distance_m, lap_elapsed_s, last_lap_s, \
                 energy_left_pct, front_compound, finish_status, in_pit_lane, pit_state, \
                 telemetry_id) VALUES \
                 (20, 0, 20, 'Ferrari 296', 'GT3', 3, 2, 400, 44, 110, 82, 'Medium', 'none', \
                     0, 'none', 1000), \
                 (21, 0, 21, 'Porsche 911', 'GT3', 3, 2, 950, 105, 112, 3, 'Medium', 'none', \
                     1, 'exiting', 1000);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_lap, \
                 energy_per_lap_pct) VALUES (20, 20, 1, 1, 3.5), (21, 21, 1, 1, 3.6);
             INSERT INTO standings (id, vehicle_id, estimated_lap_time, pit_state) VALUES \
                 (1, 1, 90.0, 'none'), (2, 20, 108.0, 'none'), (3, 21, 112.0, 'exiting');",
        )
        .unwrap();
        let mut feed = Feed::new(&conn).unwrap();
        let weather = crate::engineer::weather::live::WeatherNow {
            state: crate::engineer::weather::scenario::WeatherState {
                t: 300.0,
                level: 0,
                water: 0.0,
                step: 0,
                track_c: 30.0,
            },
            forecast: crate::engineer::weather::test_model::flat_forecast(0.0, 1, 3600.0),
            model: Arc::new(crate::engineer::weather::test_model::fitted()),
            surprise: None,
            outlook: None,
            at: 300.0,
        };
        let now = read_now(&conn);
        let live = feed
            .followed
            .live_state_with_weather(&conn, &now, Some(weather), 5.0)
            .unwrap();
        assert!(live.race.is_some());
        assert_eq!(live.other_races.len(), 1);
        let gt3 = &live.other_races[0];
        assert_eq!(gt3.class, "GT3");
        // Observed median of GT3 last_lap_s (110, 112) = 111.0 s
        assert_eq!(gt3.estimated_lap_time_s, Some(111.0));
        assert_eq!(gt3.root.cars.len(), 2);
        let car20 = gt3
            .root
            .cars
            .iter()
            .find(|c| c.vehicle_id == 20)
            .expect("on-track GT3");
        assert!(car20.pending_outlap_s.is_none());
        let car21 = gt3
            .root
            .cars
            .iter()
            .find(|c| c.vehicle_id == 21)
            .expect("pit-lane GT3");
        assert!(!car21.pit_requested);
        assert!(car21.pending_outlap_s.is_some());
        assert_eq!(car21.laps, 2);
        // RaceLength::Laps scaled from 30 LMP2 laps (90 s) to GT3 median pace (111 s): round(30*90/111) = 24
        assert_eq!(gt3.root.length, RaceLength::Laps { total: 24 });
    }

    #[test]
    fn multiclass_estimated_lap_time_uses_followed_incrementally_and_prefers_median_observed_pace() {
        let conn = tables();
        conn.execute_batch(
            "CREATE TABLE standings (id INTEGER PRIMARY KEY, vehicle_id INTEGER, \
                 estimated_lap_time REAL, pit_state TEXT);
             INSERT INTO session (id, session_time, phase, track_temperature) VALUES \
                 (1, 0.0, 'green', 30.0);
             UPDATE race_state SET max_laps = 30, time_left_s = NULL;
             UPDATE cars_now SET vehicle_class = 'LMP2', energy_left_pct = NULL, \
                 fuel_l = 50.0, last_lap_s = 90.0 WHERE vehicle_id IN (1, 2);
             UPDATE stints SET energy_per_lap_pct = NULL, fuel_per_lap_l = 2.5 WHERE stint_id = 1;
             INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, vehicle, \
                 vehicle_class, lap, laps_completed, lap_distance_m, lap_elapsed_s, last_lap_s, \
                 energy_left_pct, front_compound, finish_status, in_pit_lane, pit_state, \
                 telemetry_id) VALUES \
                 (20, 0, 20, 'Ferrari 296', 'GT3', 1, 0, 400, 44, NULL, 98, 'Medium', 'none', \
                     0, 'none', 1000), \
                 (21, 0, 21, 'Porsche 911', 'GT3', 1, 0, 380, 44, NULL, 98, 'Medium', 'none', \
                     0, 'none', 1000), \
                 (22, 0, 22, 'BMW M4', 'GT3', 1, 0, 360, 44, NULL, 98, 'Medium', 'none', \
                     0, 'none', 1000);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_lap, \
                 energy_per_lap_pct) VALUES \
                 (20, 20, 1, 1, 3.5), (21, 21, 1, 1, 3.5), (22, 22, 1, 1, 3.5);
             INSERT INTO standings (id, vehicle_id, estimated_lap_time, pit_state) VALUES \
                 (1, 1, 90.0, 'none'), (2, 20, 108.0, 'none'), (3, 21, 112.0, 'none');",
        )
        .unwrap();
        let weather = crate::engineer::weather::live::WeatherNow {
            state: crate::engineer::weather::scenario::WeatherState {
                t: 300.0,
                level: 0,
                water: 0.0,
                step: 0,
                track_c: 30.0,
            },
            forecast: crate::engineer::weather::test_model::flat_forecast(0.0, 1, 3600.0),
            model: Arc::new(crate::engineer::weather::test_model::fitted()),
            surprise: None,
            outlook: None,
            at: 300.0,
        };
        let epoch = Epoch {
            id: Some(1),
            session_from: 1,
            standings_from: 1,
            telemetry_from: 1,
        };
        let mut followed = Followed::start(&conn, epoch).unwrap();
        // Incremental standings row read via read_rows
        conn.execute(
            "INSERT INTO standings (id, vehicle_id, estimated_lap_time, pit_state) VALUES \
             (4, 22, 116.0, 'none')",
            [],
        )
        .unwrap();
        followed.read_rows(&conn).unwrap();
        // Wipe standings rows after Followed cached them: live_state_with_weather must NOT rescan
        // standings for other classes (proves O(1)/in-memory tracking, zero full-table scan).
        conn.execute("DELETE FROM standings WHERE vehicle_id >= 20", [])
            .unwrap();

        // Lap 1 (no completed GT3 laps): falls back to Followed's cached standings median (112.0)
        let now = read_now(&conn);
        let lap1 = followed
            .live_state_with_weather(&conn, &now, Some(weather.clone()), 5.0)
            .unwrap();
        assert_eq!(lap1.other_races[0].estimated_lap_time_s, Some(112.0));

        // Lap 2+: LMU pollutes standings with player's 90.0 s while GT3 car 20 spun (180 s) and
        // cars 21/22 ran 110/112 s. Must prefer observed median (112.0 s) over both polluted 90 s
        // and spun lowest-ID car 180 s, scaling RaceLength::Laps to round(30*90/112) = 24.
        conn.execute_batch(
            "INSERT INTO standings (id, vehicle_id, estimated_lap_time, pit_state) VALUES \
                 (5, 20, 90.0, 'none'), (6, 21, 90.0, 'none'), (7, 22, 90.0, 'none');
             UPDATE cars_now SET lap = 2, laps_completed = 1, last_lap_s = 180.0 WHERE vehicle_id = 20;
             UPDATE cars_now SET lap = 2, laps_completed = 1, last_lap_s = 110.0 WHERE vehicle_id = 21;
             UPDATE cars_now SET lap = 2, laps_completed = 1, last_lap_s = 112.0 WHERE vehicle_id = 22;",
        )
        .unwrap();
        followed.read_rows(&conn).unwrap();
        let now2 = read_now(&conn);
        let lap2 = followed
            .live_state_with_weather(&conn, &now2, Some(weather.clone()), 5.0)
            .unwrap();
        let gt3 = &lap2.other_races[0];
        assert_eq!(gt3.estimated_lap_time_s, Some(112.0));
        assert_eq!(gt3.root.length, RaceLength::Laps { total: 24 });

        // If a slower GT3 momentarily leads on the road (e.g. faster class mid-pit-cycle),
        // scaled `RaceLength::Laps` for another class must stay clamped <= `max_laps` (30).
        conn.execute_batch(
            "UPDATE cars_now SET laps_completed = 5, lap = 6 WHERE vehicle_id = 21;
             UPDATE cars_now SET last_lap_s = 120.0 WHERE vehicle_id IN (20, 21, 22);
             UPDATE cars_now SET vehicle_class = 'HYP', last_lap_s = 80.0 WHERE vehicle_id = 2;",
        )
        .unwrap();
        let now3 = read_now(&conn);
        let lap3 = followed
            .live_state_with_weather(&conn, &now3, Some(weather), 5.0)
            .unwrap();
        let hyp = lap3
            .other_races
            .iter()
            .find(|o| o.class == "HYP")
            .expect("HYP class");
        assert_eq!(hyp.root.length, RaceLength::Laps { total: 30 });
    }

    #[test]
    fn race_root_preserves_track_order_after_spin_and_pace_mismatch() {
        // Case 1: Spin-inflated `lap_elapsed_s` within 0.1 of `frac` must not teleport us ahead
        // of a car physically ahead on track (`d = 540 m` vs our `494 m`, `track_length_m = 1000`).
        let conn = tables();
        conn.execute_batch(
            "UPDATE cars_now SET lap = 18, laps_completed = 17, lap_distance_m = 494, \
                 lap_elapsed_s = 54.5, last_lap_s = 96.5 WHERE vehicle_id = 1;
             UPDATE cars_now SET lap = 18, laps_completed = 17, lap_distance_m = 540, \
                 lap_elapsed_s = 47.7, last_lap_s = 96.5 WHERE vehicle_id = 2;",
        )
        .unwrap();
        let spin_race = race_root(&conn, &read_now(&conn), weather_now(), None, 7.5)
            .unwrap()
            .unwrap();
        let us = spin_race.cars.iter().find(|c| c.is_us).unwrap();
        let ahead = spin_race.cars.iter().find(|c| c.vehicle_id == 2).unwrap();
        assert_eq!(us.laps, ahead.laps);
        assert!(
            ahead.race_time_s < us.race_time_s,
            "physically ahead car ({:.3} s) must stay ahead of spun player ({:.3} s)",
            ahead.race_time_s,
            us.race_time_s
        );

        // Case 2: A trailing car with a faster `stints.avg_lap_s` must not project ahead of us
        // across a small on-track gap (`d = 485 m` vs our `500 m`, avg 95 s vs our 100 s).
        conn.execute_batch(
            "UPDATE cars_now SET lap_distance_m = 500, lap_elapsed_s = 50.0, last_lap_s = 100.0 \
                 WHERE vehicle_id = 1;
             UPDATE cars_now SET lap_distance_m = 485, lap_elapsed_s = 46.1, last_lap_s = 95.0 \
                 WHERE vehicle_id = 2;
             UPDATE stints SET avg_lap_s = 100.0 WHERE stint_id = 1;
             UPDATE stints SET avg_lap_s = 95.0 WHERE stint_id = 2;",
        )
        .unwrap();
        let pace_race = race_root(&conn, &read_now(&conn), weather_now(), None, 7.5)
            .unwrap()
            .unwrap();
        let us = pace_race.cars.iter().find(|c| c.is_us).unwrap();
        let behind = pace_race.cars.iter().find(|c| c.vehicle_id == 2).unwrap();
        assert_eq!(us.laps, behind.laps);
        assert!(
            us.race_time_s < behind.race_time_s,
            "trailing faster-stint car ({:.3} s) must stay behind player ({:.3} s)",
            behind.race_time_s,
            us.race_time_s
        );
    }

    #[test]
    fn feed_parses_off_multipliers_and_tire_warmers_and_wheel_temps() {
        let conn = tables();
        conn.execute_batch(
            "UPDATE race_state SET air_c = 21.5;
             INSERT INTO rules_now (name, session_type, value) VALUES
                 ('tire_wear_multiplier', NULL, 'off'),
                 ('fuel_use_multiplier', NULL, '×2'),
                 ('tire_warmers', NULL, 'Off');
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s,
                 complete, green, front_compound, rear_compound) VALUES
                 (1, 3, 10, 19, 120.5, 95.0, 1, 1, 'Hard', 'Hard');
             INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, life_start_pct, life_end_pct,
                 carcass_avg_c, surface_avg_c, optimal_c, grip_force_avg_n) VALUES
                 (1, 3, 0, 99, 98, 62.0, 68.0, 92.0, 3400),
                 (1, 3, 1, 99, 98, 63.0, 69.0, 92.0, 2800),
                 (1, 3, 2, 99, 98, 61.0, 67.0, 92.0, 4200),
                 (1, 3, 3, 99, 98, 60.0, 66.0, 92.0, 3900);",
        )
        .unwrap();
        let now = read_now(&conn);
        assert_eq!(now.tyre_multiplier, Some(0.0));
        assert_eq!(now.fuel_multiplier, Some(2.0));
        assert_eq!(now.tire_warmers, Some(false));
        assert_eq!(now.air_c, Some(21.5));

        let mut followed = Followed::default();
        let live = followed
            .live_state_with_weather(&conn, &now, None, 5.0)
            .unwrap();
        assert_eq!(live.fit.tire_warmers, Some(false));
        assert_eq!(live.fit.air_temp_c, Some(21.5));
        assert_eq!(live.fit.tyre_wear_multiplier, Some(0.0));
        assert_eq!(live.fit.fuel_use_multiplier, Some(2.0));

        let row = lap_row(&conn, &now, 1, 3).unwrap().unwrap();
        assert_eq!(row.start_s, Some(120.5));
        assert_eq!(
            row.wheel_carcass_c,
            [Some(62.0), Some(63.0), Some(61.0), Some(60.0)]
        );
        assert_eq!(
            row.wheel_surface_c,
            [Some(68.0), Some(69.0), Some(67.0), Some(66.0)]
        );
        assert_eq!(row.wheel_optimal_c, [Some(92.0); 4]);
    }

    fn dry_weather_now() -> crate::engineer::weather::live::WeatherNow {
        crate::engineer::weather::live::WeatherNow {
            state: crate::engineer::weather::scenario::WeatherState {
                t: 300.0,
                level: 0,
                water: 0.0,
                step: 0,
                track_c: 30.0,
            },
            forecast: crate::engineer::weather::test_model::flat_forecast(0.0, 1, 3600.0),
            model: Arc::new(crate::engineer::weather::test_model::fitted()),
            surprise: None,
            outlook: None,
            at: 300.0,
        }
    }

    #[test]
    fn post_stop_outlap_with_zero_fuel_does_not_publish_empty_root() {
        let conn = tables();
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        // Normal lap before pit stop
        let now1 = read_now(&conn);
        let live1 = followed
            .live_state_with_weather(&conn, &now1, Some(weather.clone()), 5.0)
            .unwrap();
        assert!(live1.race.is_some());

        // Pit stop count increments on pit-exit out-lap, with stale 0.0 energy reading
        conn.execute_batch(
            "UPDATE cars_now SET lap = 5, laps_completed = 4, pit_stops = 1, \
             in_pit_lane = 0, pit_state = 'none', energy_left_pct = 0.0 WHERE vehicle_id = 1;",
        )
        .unwrap();
        let now2 = read_now(&conn);
        let live2 = followed
            .live_state_with_weather(&conn, &now2, Some(weather.clone()), 5.0)
            .unwrap();
        assert!(
            live2.race.is_none(),
            "stale 0.0 load on post-stop out-lap must not publish an empty root"
        );

        // Once energy refreshes post-refuel on the same out-lap, root publishes normally
        conn.execute_batch("UPDATE cars_now SET energy_left_pct = 98.0 WHERE vehicle_id = 1;")
            .unwrap();
        let now3 = read_now(&conn);
        let live3 = followed
            .live_state_with_weather(&conn, &now3, Some(weather), 5.0)
            .unwrap();
        let us = live3
            .race
            .expect("refreshed fuel should resume publishing")
            .cars
            .into_iter()
            .find(|c| c.is_us)
            .unwrap();
        assert!(us.fuel > 80.0);
    }

    #[test]
    fn post_stop_outlap_flat_tyre_still_publishes_immediately() {
        let conn = tables();
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        let now1 = read_now(&conn);
        let _ = followed
            .live_state_with_weather(&conn, &now1, Some(weather.clone()), 5.0)
            .unwrap();

        // Post-stop out-lap with stale 0.0 energy AND a flat rear-right tyre
        conn.execute_batch(
            "UPDATE cars_now SET lap = 5, laps_completed = 4, pit_stops = 1, \
             in_pit_lane = 0, pit_state = 'none', energy_left_pct = 0.0 WHERE vehicle_id = 1;
             INSERT INTO wheels_now (vehicle_id, wheel, wheel_name, life_left_pct, flat, detached) \
             VALUES (1, 3, 'RR', 0.0, 1, 0);",
        )
        .unwrap();
        let now2 = read_now(&conn);
        let live2 = followed
            .live_state_with_weather(&conn, &now2, Some(weather), 5.0)
            .unwrap();
        let us = live2
            .race
            .expect("flat tyre on post-stop out-lap must still publish immediately")
            .cars
            .into_iter()
            .find(|c| c.is_us)
            .unwrap();
        assert!(us.tyres[3].flat);
    }

    #[test]
    fn dnf_player_suppresses_race_root() {
        let conn = tables();
        conn.execute_batch("UPDATE cars_now SET finish_status = 'dnf' WHERE vehicle_id = 1;")
            .unwrap();
        let now = read_now(&conn);
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        let live = followed
            .live_state_with_weather(&conn, &now, Some(weather), 5.0)
            .unwrap();
        assert!(live.race.is_none());
    }

    #[test]
    fn latched_energy_class_stays_energy_when_ve_hits_zero() {
        let conn = tables();
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        // Tick 1: energy car with 15% VE left and 12 L fuel
        conn.execute_batch(
            "UPDATE cars_now SET energy_left_pct = 15.0, fuel_l = 12.0 WHERE vehicle_id = 1;",
        )
        .unwrap();
        let now1 = read_now(&conn);
        let live1 = followed
            .live_state_with_weather(&conn, &now1, Some(weather.clone()), 5.0)
            .unwrap();
        let us1 = live1.race.unwrap().cars.into_iter().find(|c| c.is_us).unwrap();
        assert_eq!(us1.tank, 100.0);

        // Tick 2: VE drops to 0.0% while ICE fuel still has 12 L — must remain an energy car!
        conn.execute_batch("UPDATE cars_now SET energy_left_pct = 0.0 WHERE vehicle_id = 1;")
            .unwrap();
        let now2 = read_now(&conn);
        let live2 = followed
            .live_state_with_weather(&conn, &now2, Some(weather), 5.0)
            .unwrap();
        let us2 = live2.race.unwrap().cars.into_iter().find(|c| c.is_us).unwrap();
        assert_eq!(us2.tank, 100.0, "VE-empty car must not flip back to litres");
        assert_eq!(us2.fuel, 0.0, "VE-empty car must report 0.0% VE, not spare ICE litres");
    }

    #[test]
    fn post_stop_guard_holds_across_pit_box_before_sf_line_and_releases_on_low_keep_fuel() {
        let conn = tables();
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        let now1 = read_now(&conn);
        assert!(followed
            .live_state_with_weather(&conn, &now1, Some(weather.clone()), 5.0)
            .unwrap()
            .race
            .is_some());

        // Pit box BEFORE S/F line (Imola/Spa): pit_stops increments on lap 4 while still in pit lane
        conn.execute_batch(
            "UPDATE cars_now SET lap = 4, laps_completed = 3, pit_stops = 1, \
             in_pit_lane = 1, pit_state = 'exiting', energy_left_pct = 0.0 WHERE vehicle_id = 1;",
        )
        .unwrap();
        let now2 = read_now(&conn);
        assert!(followed
            .live_state_with_weather(&conn, &now2, Some(weather.clone()), 5.0)
            .unwrap()
            .race
            .is_none());

        // Crosses S/F line while STILL in pit lane (lap increments 4 -> 5, energy still 0.0)
        conn.execute_batch(
            "UPDATE cars_now SET lap = 5, laps_completed = 4, in_pit_lane = 1, \
             energy_left_pct = 0.0 WHERE vehicle_id = 1;",
        )
        .unwrap();
        let now3 = read_now(&conn);
        assert!(
            followed
                .live_state_with_weather(&conn, &now3, Some(weather.clone()), 5.0)
                .unwrap()
                .race
                .is_none(),
            "crossing S/F inside pit lane must not drop post_stop guard while still in_pit_lane"
        );

        // Exits pit lane on lap 5 with genuine low non-zero fuel (2.0% < 10.0% burn, e.g. Keep fuel
        // flat-tyre stop): must publish immediately so fuel must-box is not delayed a full lap.
        conn.execute_batch(
            "UPDATE cars_now SET in_pit_lane = 0, pit_state = 'none', \
             energy_left_pct = 2.0 WHERE vehicle_id = 1;",
        )
        .unwrap();
        let now4 = read_now(&conn);
        assert!(
            followed
                .live_state_with_weather(&conn, &now4, Some(weather), 5.0)
                .unwrap()
                .race
                .is_some(),
            "genuine non-zero low fuel after pit exit must resume publishing immediately"
        );
    }

    #[test]
    fn race_root_sets_parts_detached_on_car_sim_state() {
        let conn = tables();
        conn.execute_batch(
            "INSERT INTO car_state (vehicle_id, telemetry_id, body_damage_front, parts_detached) \
             VALUES (1, 1000, 1, 1);",
        )
        .unwrap();
        let now = read_now(&conn);
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        let live = followed
            .live_state_with_weather(&conn, &now, Some(weather), 5.0)
            .unwrap();
        let us = live.race.unwrap().cars.into_iter().find(|c| c.is_us).unwrap();
        assert!(us.parts_detached, "CarSimState must carry parts_detached from car_state");
    }

    #[test]
    fn parts_detached_with_zero_body_severity_propagates_live_damage_and_bypasses_post_stop_guard() {
        let conn = tables();
        let mut followed = Followed::default();
        let weather = dry_weather_now();
        let now1 = read_now(&conn);
        assert!(followed
            .live_state_with_weather(&conn, &now1, Some(weather.clone()), 5.0)
            .unwrap()
            .race
            .is_some());

        // Post-stop out-lap with stale 0.0 energy AND parts_detached = 1 with body_damage_front = 0
        conn.execute_batch(
            "UPDATE cars_now SET lap = 5, laps_completed = 4, pit_stops = 1, \
             in_pit_lane = 0, pit_state = 'none', energy_left_pct = 0.0 WHERE vehicle_id = 1;
             INSERT INTO car_state (vehicle_id, telemetry_id, body_damage_front, parts_detached) \
             VALUES (1, 1000, 0, 1);",
        )
        .unwrap();
        let now2 = read_now(&conn);
        let live2 = followed
            .live_state_with_weather(&conn, &now2, Some(weather), 5.0)
            .unwrap();
        assert!(
            live2.fit.live_damage.as_ref().is_some_and(|d| d.parts_detached && !d.has_bodywork_damage),
            "parts_detached with 0 body severity must still populate live_damage for worker auto-clear: {:?}",
            live2.fit.live_damage
        );
        assert!(
            live2.race.is_some(),
            "parts_detached on post-stop out-lap must bypass post_stop_stale guard immediately"
        );
    }

    #[test]
    fn noted_laps_walks_in_chronological_first_id_order() {
        let conn = tables();
        let _feed = Feed::new(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, vehicle, \
                 vehicle_class, lap, laps_completed, lap_distance_m, lap_elapsed_s, last_lap_s, \
                 energy_left_pct, front_compound, finish_status, pit_state, telemetry_id) VALUES \
                 (10, 0, 10, 'Car C', 'Hypercar', 4, 3, 400, 40, 100, 70, 'Medium', 'none', \
                     'none', 1000);
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, start_s, time_s, complete, green, front_compound, rear_compound) VALUES \
                 (10, 1, 100, 149, 0.0, 100.0, 1, 1, 'Medium', 'Medium'), \
                 (2,  1, 120, 169, 20.0, 100.0, 1, 1, 'Medium', 'Medium'), \
                 (10, 2, 200, 249, 100.0, 100.0, 1, 1, 'Medium', 'Medium'), \
                 (2,  2, 210, 259, 120.0, 100.0, 1, 1, 'Medium', 'Medium');",
        )
        .unwrap();
        let now = read_now(&conn);
        let rows = noted_laps_with_saving(&conn, &now, &BTreeSet::new()).unwrap();
        let order: Vec<(i64, i64)> = rows.iter().map(|r| (r.vehicle_id, r.lap)).collect();
        assert_eq!(
            order,
            vec![(10, 1), (2, 1), (10, 2), (2, 2)],
            "noted_laps must sweep chronologically by first_id instead of car-by-car"
        );
    }

    #[test]
    fn provisional_rival_stop_emits_on_pit_exit_both_sf_layouts_and_overwrites_on_finalize() {
        // Layout 1: box before S/F (PitSpan on in-lap 3, out-lap 4 incomplete).
        let conn = tables();
        conn.execute_batch(
            "UPDATE cars_now SET lap = 4, laps_completed = 3, in_pit_lane = 0, pit_state = 'none', \
             speed_kmh = 180.0, front_compound = 'Soft', telemetry_id = 58 WHERE vehicle_id = 2;
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, complete, front_compound) VALUES \
                 (2, 2, 10, 29, 1, 'Medium'), \
                 (2, 3, 30, 49, 1, 'Medium'), \
                 (2, 4, 50, NULL, 0, 'Soft');
             INSERT INTO car_state (telemetry_id, vehicle_id, body_damage_front) \
                 VALUES (35, 2, 1), (58, 2, 0);
             INSERT INTO telemetry (id, vehicle_id, session_time, lap_distance, in_pit_lane, \
                 speed, fuel, virtual_energy) VALUES \
                 (35, 2, 330, 900, 1, 16, 0, 0.10), \
                 (40, 2, 335, 950, 1, 0.2, 0, 0.10), \
                 (48, 2, 375, 950, 1, 0.1, 0, 1.00), \
                 (52, 2, 378, 980, 1, 16, 0, 1.00), \
                 (58, 2, 382, 200, 0, 50, 0, 1.00);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_reason, start_lap) \
                 VALUES (4, 2, 2, 'pit stop', 4);",
        )
        .unwrap();
        let mut followed = Followed::default();
        let now = read_now(&conn);
        let first = followed.new_stops(&conn, &now, None).unwrap();
        assert_eq!(first.len(), 1, "provisional rival stop must emit on pit exit");
        assert!(!first[0].finalized, "stop before out-lap completes must be provisional");
        assert_eq!((first[0].record.vehicle_id, first[0].record.lap), (2, 3));
        assert_eq!(first[0].record.stationary_s, Some(40.0));
        assert_eq!(first[0].record.compound_after, Some(Compound::from_name("Soft")));
        assert_eq!(first[0].record.repaired, Some(true));
        followed.mark_stops_sent(&first);
        // Not re-emitted while out-lap stays incomplete
        assert!(followed.new_stops(&conn, &now, None).unwrap().is_empty());

        // Out-lap completes -> finalized stop emits with identical (vehicle_id, lap) key
        conn.execute(
            "UPDATE lap_stats SET complete = 1, last_id = 60 WHERE vehicle_id = 2 AND lap = 4",
            [],
        )
        .unwrap();
        let now_done = read_now(&conn);
        let second = followed.new_stops(&conn, &now_done, None).unwrap();
        assert_eq!(second.len(), 1, "finalized stop must emit once out-lap completes");
        assert!(second[0].finalized);
        assert_eq!((second[0].record.vehicle_id, second[0].record.lap), (2, 3));
        followed.mark_stops_sent(&second);
        assert!(followed.new_stops(&conn, &now_done, None).unwrap().is_empty());

        // Layout 2: box after S/F (PitSpan sits on in-progress `car.current` out-lap in Stream)
        let mut stream = Stream::default();
        let mut track_car = super::Car::default();
        let mut current = super::LapBuild::new(&super::Sample::default(), 6, None);
        current.pit_span = Some(super::PitSpan {
            entry_id: 200,
            exit_id: 220,
            stopped_first_t: Some(600.0),
            stopped_last_t: Some(642.5),
            fuel_in: Some(0.0),
            fuel_out: Some(0.0),
            energy_in: Some(0.10),
            energy_out: Some(1.00),
        });
        track_car.current = Some(current);
        stream.cars.insert(2, track_car);
        let lane = provisional_pit_lane_from_stream(Some(&stream), 2, 5, 6)
            .expect("box-after-S/F PitSpan in car.current must be read");
        assert_eq!(lane.stationary_s, Some(42.5));
        assert_eq!(lane.energy_added_pct, Some(90.0));
    }

    #[test]
    fn provisional_rival_stop_skips_drive_through_and_still_stopped_car() {
        let conn = tables();
        // Drive-through (stationary_s = 0.4 s < 1.0 s) must NOT emit a provisional stop
        conn.execute_batch(
            "UPDATE cars_now SET lap = 4, laps_completed = 3, in_pit_lane = 0, pit_state = 'none', \
             speed_kmh = 180.0, front_compound = 'Medium', telemetry_id = 58 WHERE vehicle_id = 2;
             INSERT INTO lap_stats (vehicle_id, lap, first_id, last_id, complete, front_compound) VALUES \
                 (2, 2, 10, 29, 1, 'Medium'), \
                 (2, 3, 30, 49, 1, 'Medium'), \
                 (2, 4, 50, NULL, 0, 'Medium');
             INSERT INTO telemetry (id, vehicle_id, session_time, lap_distance, in_pit_lane, \
                 speed, fuel, virtual_energy) VALUES \
                 (35, 2, 330, 900, 1, 16, 0, 0.50), \
                 (40, 2, 335.0, 950, 1, 0.5, 0, 0.50), \
                 (41, 2, 335.4, 950, 1, 0.5, 0, 0.50), \
                 (58, 2, 345, 200, 0, 50, 0, 0.50);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, start_reason, start_lap) \
                 VALUES (4, 2, 2, 'pit stop', 4);",
        )
        .unwrap();
        let followed = Followed::default();
        assert!(
            followed.new_stops(&conn, &read_now(&conn), None).unwrap().is_empty(),
            "drive-through (< 1.0 s stationary) must not emit provisional stop"
        );

        // Rival still stopped on jacks in pit box (in_pit_lane = 1, speed < STOPPED_MS) must wait
        conn.execute_batch(
            "UPDATE cars_now SET in_pit_lane = 1, pit_state = 'none', speed_kmh = 0.0, telemetry_id = 48 \
             WHERE vehicle_id = 2;
             INSERT INTO telemetry (id, vehicle_id, session_time, lap_distance, in_pit_lane, \
                 speed, fuel, virtual_energy) VALUES \
                 (48, 2, 360.0, 950, 1, 0.0, 0, 0.80);",
        )
        .unwrap();
        assert!(
            followed.new_stops(&conn, &read_now(&conn), None).unwrap().is_empty(),
            "rival still stationary in pit box must not emit premature provisional stop"
        );

        // Pre-S/F pit exit bridge: rival has in_pit_lane = 1, pit_state = 'none', stint_start_lap != lap
        conn.execute_batch(
            "UPDATE cars_now SET lap = 5, laps_completed = 4, in_pit_lane = 1, pit_state = 'none', \
             speed_kmh = 60.0 WHERE vehicle_id = 2;",
        )
        .unwrap();
        let mut followed_root = Followed::default();
        let live = followed_root
            .live_state_with_weather(&conn, &read_now(&conn), Some(dry_weather_now()), 5.0)
            .unwrap();
        let rival = live
            .race
            .unwrap()
            .cars
            .into_iter()
            .find(|c| c.vehicle_id == 2)
            .unwrap();
        assert!(
            rival.pit_requested,
            "pre-S/F pit-exit rival with in_pit_lane=1, pit_state='none', stint_start_lap!=lap must keep pit_requested=true"
        );
    }

    #[test]
    fn move_text_formats_multi_phase_stint_while_call_text_stays_goal_keyed() {
        use crate::engineer::strategy::{
            Move, SaveGoal, SavePhase, StintFuelPlan, StintSaveSchedule, orders::PhaseBound,
        };
        let save_then_push = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan {
                by_stint: std::collections::BTreeMap::from([(
                    1,
                    StintSaveSchedule::phases(vec![
                        SavePhase {
                            save_pct: 8.0,
                            bound: Some(PhaseBound::UntilRaceLap(20)),
                        },
                        SavePhase {
                            save_pct: 0.0,
                            bound: None,
                        },
                    ]),
                )]),
                stop_saving_when_banked: true,
            },
        };
        let text1 = move_text(&save_then_push);
        assert!(
            text1.contains("stint 1: -8.0% until L20 -> push"),
            "unexpected move_text: {text1}"
        );
        assert_eq!(call_text(&save_then_push), "stay out save: cut a stop");

        let push_then_save = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan {
                by_stint: std::collections::BTreeMap::from([(
                    1,
                    StintSaveSchedule::phases(vec![
                        SavePhase {
                            save_pct: 0.0,
                            bound: Some(PhaseBound::UntilRaceLap(8)),
                        },
                        SavePhase {
                            save_pct: 6.0,
                            bound: None,
                        },
                    ]),
                )]),
                stop_saving_when_banked: true,
            },
        };
        let text2 = move_text(&push_then_save);
        assert!(
            text2.contains("stint 1: push until L8 -> -6.0%"),
            "unexpected move_text: {text2}"
        );
        assert_eq!(call_text(&push_then_save), "stay out save: cut a stop");
    }
}
