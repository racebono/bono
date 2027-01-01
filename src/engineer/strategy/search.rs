//! Stage 2's search: our legal moves for the end of this lap, each run on the same simulated
//! races, ranked by the run-dry gate, then class position, then race time, and summarised for the
//! analyst with what each hinges on, what follows it and when each rival stops under the leading
//! move.
//!
//! Plain CPU work: the worker thread calls it between messages, never the UI thread.

use std::sync::Arc;

use super::{
    Compound, DEFAULT_SAVE_CUSHION_LAPS, FuelTarget, LeadDelta, Move, PitServiceChoice, SaveGoal,
    StintFuelPlan, TyreFit, WakeEvent,
    calibration::{DRAWS, FittedCalibration, LapConditions, MEAN_DRAW, WEAR_FLOOR_PCT},
    math::{KeyedRng, RngPurpose},
    orders::{self, CompoundOrder, DriverStrategyOrders, StintFuelTarget, StopLapOrder},
    priors::{ShippedPriors, StopModelPrior},
    simulator::{
        CarSimState, DecisionHook, KeepDefault, LapContext, OtherClassModel, RaceOutcome,
        RaceSeedBundle, RaceState, SharedLookahead, Simulator, car_ahead_of_us,
        fuel_for_laps_with_margin, laps_of_with_margin, pays, plan_times_s, race_gap_s,
        required_save_pct_for_laps, same_name,
    },
};
use crate::engineer::{
    tool::derived::fuel_save::FuelSaveProfile,
    weather::{Fitted as WeatherFitted, Forecast, scenario::Scenario},
};

/// The most mixed stops (neither a matched new set nor keeping the set) at the root: the
/// closed form's best for as many corners changed, the quickest first
pub const MAX_MIXED_PLANS: usize = 2;

/// The most targeted fuel-saving moves generated per root, keeping MC batch time bounded.
pub const MAX_SAVING_MOVES: usize = 6;
/// Minimum paired time gain (s) a multi-phase automatic saving move must clear over a steady
/// same-goal saving move (with tied class positions) to outrank it.
pub(crate) const MULTIPHASE_MIN_GAIN_S: f64 = 1.0;

/// A race we run dry in counts this many places below last in class
const DNF_PENALTY_PLACES: usize = 10;
/// ...and this long (s) behind the slowest move that didn't, at their common lap
const DRY_PENALTY_S: f64 = 600.0;
/// Two moves' paired positions differ only by more than this many places on average
pub(crate) const MIN_POS_DIFF: f64 = 0.05;
/// Default deterministic time margin (s) a `box now` must beat `stay out` by when positions tie
pub(crate) const DEFAULT_STAY_OUT_MIN_TIME_S: f64 = 0.5;
/// A trigger splits the races only when it happens in at least this share of them, and fails to
/// in as many: for a hinge, and for the target of a conditional move to stop on its root lap
/// before the move may be promoted. Below 10% a conditional move is rarely more than its plain
/// twin, and its gain comes from a handful of races
const MIN_SPLIT_SHARE: f64 = 0.1;
/// The most races an analyst's query replays: the first of the races run, so an answer takes
/// about 2 × this many races' simulation however long the search has run. About 1 s in release,
/// estimated from 2 × 1024 races measured at about 4 s, while the worker's search waits for it
const MAX_QUERY_RACES: usize = 256;
/// The most cars we `box opposite` or `mirror`: each adds up to 6 moves, and in a pit wave
/// (rain, a full-course yellow) most of the field requests its stop at once
const MAX_CONDITIONAL_TARGETS: usize = 2;
/// A forecast point with this rain chance or more counts as rain, for the short fill to the
/// forecast's next change
const RAINY_CHANCE: f64 = 0.5;

/// Configuration parameters for the strategy search
#[derive(Clone, Debug)]
pub struct SearchConfig {
    /// Races a batch runs every move on. The worker runs one between messages, so it stays short:
    /// with 20 to 36 moves a race takes about 18 to 31 ms in release (measured), so 16 races keep
    /// a batch under about 0.5 s, and a wake-up or query waits no longer
    pub batch_size: usize,
    /// The most races a root runs, after which the search waits for the next wake-up
    pub max_races: usize,
    /// A move that runs dry in more of its races than this is disqualified while another isn't
    pub max_run_dry_prob: f64,
    /// Two moves' paired class positions differ when the mean is more than this many standard
    /// errors (and [`MIN_POS_DIFF`]); otherwise race time decides
    pub pos_tie_z: f64,
    /// A conditional move is promoted ahead of staying out and the best `box now` only on a
    /// paired gain over both of more than this (s), and a standard error, or on position
    pub conditional_min_time_s: f64,
    /// When `stay out` is legal and within `max_run_dry_prob`, a `box now` with tied positions
    /// must beat `stay out` by strictly more than this deterministic margin (s, no SE) to rank
    /// above it
    pub stay_out_min_time_s: f64,
    /// The class car directly ahead is a `box opposite` / `mirror` target within this gap (s)
    pub reaction_gap_s: f64,
    /// The most races an analyst's query replays (see [`SearchSession::score_custom_plan`])
    pub max_query_races: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            batch_size: 16,
            max_races: 4_096,
            max_run_dry_prob: 0.015,
            pos_tie_z: 1.0,
            conditional_min_time_s: 0.5,
            stay_out_min_time_s: DEFAULT_STAY_OUT_MIN_TIME_S,
            reaction_gap_s: 5.0,
            max_query_races: MAX_QUERY_RACES,
        }
    }
}

/// The search's output for the analyst and `strategy_now` ("Outputs & connections", 1 and 2)
#[derive(Clone, Debug, PartialEq)]
pub struct StrategySnapshot {
    /// Session time it was taken at (s)
    pub at_s: f64,
    /// 1-based player lap at which this search was rooted (matches `RaceNow::lap`)
    pub root_lap: u32,
    /// Player completed pit stops at which this search was rooted (matches `RaceNow::pit_stops`)
    pub root_pit_stops: u32,
    /// Whether the player was in pit lane when this search was rooted
    pub root_in_pit_lane: bool,
    /// What re-rooted the search
    pub wake_event: WakeEvent,
    pub races_simulated: usize,
    pub moves_evaluated: usize,
    /// The top 3 moves, staying out (when legal) and the best `box now`, best first
    pub plans: Vec<PlanSummary>,
    /// Best unadopted fuel/VE saving candidate evaluated on the same races (`None` once adopted,
    /// when an explicit saving order is active, or when no saving move is generated).
    pub advisory_save: Option<PlanSummary>,
    /// Each class rival's next stop under the leading move
    pub rivals: Vec<RivalStopSummary>,
}

/// Mean out-lap traffic encountered after an immediate root pit stop (`BoxNow`)
#[derive(Clone, Debug, PartialEq)]
pub struct OutlapTrafficSummary {
    /// Mean slower-class cars overtaken on our root-stop out-lap
    pub slower_passed_mean: f64,
    /// Mean consecutive laps starting from our root-stop out-lap blocked by same-class traffic
    pub blocked_laps_mean: f64,
}

/// One move's results over the races simulated
#[derive(Clone, Debug, PartialEq)]
pub struct PlanSummary {
    pub r#move: Move,
    /// Its place in the ranking of every move, from 1
    pub rank: usize,
    pub expected: Expected,
    /// Its paired lead over the move ranked next; `None` for the last move or when the next move
    /// is a conditional move demoted below this one by the simplicity guard
    pub lead_over_next: Option<LeadDelta>,
    /// On the leading plan only: its paired lead over the best plain move (staying out or a box
    /// now) that's a different call (see `same_call`), skipping fuel-only siblings and conditional
    /// moves held below it; `None` when no other call can be made, and on the other plans
    pub lead_over_distinct_call: Option<LeadDelta>,
    /// On the leading plan only, when it's a box now: whether it leaves on wet tyres; `None`
    /// otherwise
    pub leaves_on_wets: Option<bool>,
    /// On the leading plan only, when it's a box now: its paired lead over staying out. `None`
    /// means we can't stay out, so boxing is certain and only what the stop does is open. When a
    /// fuel save leads, its paired lead over staying out without saving
    pub lead_over_stay_out: Option<LeadDelta>,
    /// On the leading plan only, when it's a box now: staying out is legal, within the ranking,
    /// and disqualified by the run-dry cap while this stop is within it
    pub stay_out_over_dry_cap: bool,
    /// On the leading plan only, when it's a box now: its paired lead over the best box now that
    /// leaves on the other kind of tyre (wets against slicks); `None` without one
    pub lead_over_other_kind: Option<LeadDelta>,
    /// Restarts in a row this move has led, this one included; 0 when it doesn't lead
    pub held_for: u32,
    /// Where its lead over the move ranked next (as for `lead_over_next`) comes from
    pub hinges_on: Vec<Hinge>,
    /// Our next stop after it, as the default policy makes it
    pub follows: Option<StopForecast>,
    /// Mean pit-exit traffic on immediate `BoxNow` moves (populated on `#1` and the best `BoxNow`)
    pub outlap_traffic: Option<OutlapTrafficSummary>,
}

/// What one plan does over the races simulated
#[derive(Clone, Debug, PartialEq)]
pub struct Expected {
    pub races: usize,
    /// Class position, from 1, last when we ran dry
    pub pos_mean: f64,
    pub pos_p10: f64,
    pub pos_p90: f64,
    /// Our laps at the flag
    pub laps_mean: f64,
    /// Mean total remaining pit stops from the root over races we did not run dry in (counting a
    /// root `BoxNow` / resolved conditional root stop plus `our_later_stops`).
    pub stops_mean: f64,
    /// Our race time at the flag (s), over the races we didn't run dry in; 0 when we ran dry in
    /// every one
    pub time_s_mean: f64,
    pub time_s_p10: f64,
    pub time_s_p90: f64,
    /// The share of races we ran dry in, out of tyres included
    pub p_dry: f64,
    /// The share of races we ran out of tyres in
    pub p_out_of_tyres: f64,
}

/// A pilot-visible trigger a plan's lead hinges on: its lead over the next move in the races
/// where it happened, and in the rest
#[derive(Clone, Debug, PartialEq)]
pub struct Hinge {
    pub trigger: Trigger,
    /// The share of races where it happened
    pub share: f64,
    pub lead_if: LeadDelta,
    pub lead_otherwise: LeadDelta,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Trigger {
    /// The rain reached level 2, typically by the end of this lap of ours
    RainLevel2 { median_lap: u32 },
    /// The class car ahead of us at the root stopped at the end of its root lap
    RivalAheadStops { vehicle_id: i64 },
}

/// Whether a projected stop fits a full tyre set, keeps all four tyres (fuel-only), or changes
/// only a subset of corners (e.g. under limited weekend tyre allocation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopTyreAction {
    #[default]
    FullSet,
    Keep,
    Partial,
}

/// When a car's next stop comes, over the simulated races that reached the flag
#[derive(Clone, Debug, PartialEq)]
pub struct StopForecast {
    /// The share of those races it stops in
    pub share: f64,
    /// The lap it stops at the end of, by its own count, over the races it stops in
    pub lap_p10: u32,
    pub lap_median: u32,
    pub lap_p90: u32,
    /// The compound it most often runs from there, and the share of its stops that fit it
    pub compound: Compound,
    pub compound_share: f64,
    /// Dominant tyre action across simulated stops (`FullSet`, `Keep`, or `Partial`).
    pub tyre_action: StopTyreAction,
}

/// A class rival's next stop under our leading move
#[derive(Clone, Debug, PartialEq)]
pub struct RivalStopSummary {
    pub vehicle_id: i64,
    pub next_stop: Option<StopForecast>,
    /// The modelled chance it stopped at the end of the lap it just pitted on, from the search
    /// before that re-root (see [`SearchSession::actual_rival_stop_probability`]); the worker
    /// fills it
    pub last_actual_stop_prob: Option<f64>,
}

/// A plan the analyst asks to score against the races already simulated
#[derive(Clone, Debug, PartialEq)]
pub enum CustomPlan {
    /// A move for the end of this lap, then the default policy
    Move(Move),
    /// Stay out until the end of lap `lap` (our own count), box there with `service`, then the
    /// default policy. A lap already run boxes at the end of this one
    StopOnLap { lap: u32, service: PitServiceChoice },
    /// Score `plan` under a read-only fuel schedule override for the current stint (never mutates
    /// active `DriverStrategyOrders`).
    WithFuelTarget {
        plan: Box<CustomPlan>,
        schedule: orders::StintFuelSchedule,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CustomPlanResult {
    pub plan: CustomPlan,
    pub expected: Expected,
    /// The leading move and the plan's paired lead over it (positive: the plan does better)
    pub vs_leader: Option<(Move, LeadDelta)>,
}

/// Number of trailing lap crossings stored on each [`RaceRow`] so [`lead`] times any pair of
/// moves at their own common lap rather than truncating to the slowest unrelated move in the root.
const CROSSING_TAIL: usize = 4;

/// One simulated race's result for one move
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RaceRow {
    /// Class position, [`DNF_PENALTY_PLACES`] below last when we ran dry: what the ranking reads
    pos: f64,
    /// Fallback race time at the root-wide common lap (see [`common_lap_times`]), used when two
    /// moves finished at least [`CROSSING_TAIL`] laps apart or on synthetic test rows (s)
    time_s: f64,
    /// Number of crossings recorded in `our_crossings_s` (`0` on synthetic test rows)
    crossings_len: u16,
    /// Last [`CROSSING_TAIL`] race-time crossings, newest first (`[0]` is the final crossing)
    crossings_tail: [f64; CROSSING_TAIL],
    dry: bool,
    /// We ran out of tyres (`dry` too)
    out_of_tyres: bool,
    /// As reported: last when we ran dry
    place: f64,
    laps: u32,
    stops: u32,
    total_time_s: f64,
    /// Our lap (own count) by whose end the rain reached level 2
    rain_lap: Option<u32>,
    ahead_stopped: bool,
}

/// A car's next stops over the races, as counts
#[derive(Clone, Debug, Default)]
struct StopTally {
    /// Races that reached the flag
    races: u32,
    /// Its stops in those races by lap since the root (0: its root lap)
    by_lap: Vec<u32>,
    by_compound: Vec<(Compound, u32)>,
    /// Stops in races reaching the flag that kept all four tyres (fuel-only)
    kept_tyres: u32,
    /// Stops in races reaching the flag that changed 1–3 corners (partial set)
    partial_tyres: u32,
    /// Its stops in every race, at the flag or not, by lap since the root
    all_by_lap: Vec<u32>,
}

/// What one move's races came to
#[derive(Clone, Debug, Default)]
struct MoveRecord {
    /// Race `i` at index `i`
    rows: Vec<RaceRow>,
    /// Our first stop after the root lap
    next_stop: StopTally,
    /// Each rival's first stop, in [`SearchSession`]'s `rivals` order
    rivals: Vec<StopTally>,
    /// Sum of slower-class cars passed on our root-stop out-lap across simulated races
    outlap_slower_sum: u64,
    /// Sum of consecutive blocked laps starting from our root-stop out-lap across simulated races
    outlap_blocked_sum: u64,
}

/// The depth-1 search from one root: every legal move on the same races, a batch at a time.
/// Race `i` is seeded by its id alone, so the races a session ran can be replayed exactly
pub struct SearchSession {
    root: RaceState,
    cal: Arc<FittedCalibration>,
    weather_model: Arc<WeatherFitted>,
    forecast: Forecast,
    mountable: Vec<Compound>,
    /// The last root's leading move and its `held_for`
    prev_best: Option<(Move, u32)>,
    config: SearchConfig,
    stop_model: &'static StopModelPrior,
    /// Our clear lap at the root (s), averaged over the parameter draws, for the laps to the
    /// flag, gaps across a lap and the short fill to the forecast's change; 0 when it isn't a
    /// usable number, reading a timed race as a lap from its flag, gaps on the lap count alone,
    /// and no such short fill. The ranking never reads it
    ref_lap_s: f64,
    /// The class rivals' vehicle ids, and laps, at the root
    rivals: Vec<(i64, u32)>,
    /// The class car ahead of us at the root
    ahead_id: Option<i64>,
    /// Our laps at the root, counting the lap in progress
    our_laps: u32,
    /// Unscaled push burn per lap of our car at the root
    root_base_burn: f64,
    /// Posterior SD of our push burn per lap across `0..DRAWS` at the root wetness, used to size
    /// saving targets at ~84th percentile burn so MC draws actually cut the pit stop.
    root_burn_sd: f64,
    /// Pilot strategy orders active on this root
    orders: DriverStrategyOrders,
    /// Our 1-based race stint number at this root
    current_stint: u32,
    /// 1-based race lap on which our current stint started
    stint_start_lap: u32,
    /// Car/track LiCo physics profile for generating & evaluating targeted saving moves
    fuel_profile: Option<FuelSaveProfile>,
    /// True once engine-initiated (`Auto`) saving has been adopted into `plans`
    auto_save_adopted: bool,
    /// Previous root's best unadopted advisory saving move and its `held_for` count
    prev_advisory: Option<(Move, u32)>,
    moves: Vec<Move>,
    /// By move
    records: Vec<MoveRecord>,
    races_done: usize,
    /// Other active racing classes simulated once per race inside [`Simulator`]
    other_classes: Vec<OtherClassModel>,
}

impl SearchSession {
    pub fn new(
        root: RaceState,
        cal: Arc<FittedCalibration>,
        weather_model: Arc<WeatherFitted>,
        forecast: Forecast,
        mountable_compounds: Vec<Compound>,
        prev_best: Option<(Move, u32)>,
        config: SearchConfig,
    ) -> Self {
        let us = root.cars.iter().find(|car| car.is_us);
        let ref_lap_s = us.map_or(0.0, |us| {
            let lap = LapConditions {
                compound: us.compound(),
                wetness: root.weather.wetness(&weather_model.water),
                tyre_age: us.tyres[0].laps.max(0.0) * cal.tyre_wear_multiplier(),
                load: us.fuel.max(0.0),
                faster_passed_by: 0.0,
                slower_passed: 0.0,
                track_c: root.weather.track_c,
            };
            let sum: f64 = (0..DRAWS)
                .map(|draw| cal.lap_time_s(draw, us.vehicle_id, &lap))
                .sum();
            sum / DRAWS as f64
        });
        let rivals = root
            .cars
            .iter()
            .filter(|car| !car.is_us)
            .map(|car| (car.vehicle_id, car.laps))
            .collect::<Vec<_>>();
        let root_base_burn = us.map_or(0.0, |us| us.burn_per_lap);
        let root_burn_sd = us.map_or(0.0, |us| {
            let wetness = root.weather.wetness(&weather_model.water);
            let burns: Vec<f64> = (0..DRAWS)
                .map(|draw| cal.use_per_lap(draw, us.vehicle_id, us.compound(), wetness))
                .filter(|b| b.is_finite() && *b > 0.0)
                .collect();
            if burns.len() < 2 {
                0.0
            } else {
                let n = burns.len() as f64;
                let mean = burns.iter().sum::<f64>() / n;
                (burns.iter().map(|b| (b - mean).powi(2)).sum::<f64>() / n).sqrt()
            }
        });
        let mut session = Self {
            ahead_id: car_ahead_of_us(&root),
            our_laps: us.map_or(0, |us| us.laps),
            root_base_burn,
            root_burn_sd,
            orders: DriverStrategyOrders::default(),
            current_stint: 1,
            stint_start_lap: 1,
            fuel_profile: None,
            auto_save_adopted: false,
            prev_advisory: None,
            root,
            cal,
            weather_model,
            forecast,
            mountable: mountable_compounds,
            prev_best,
            config,
            stop_model: &ShippedPriors::shipped().stop_model,
            ref_lap_s: if ref_lap_s > 0.0 && ref_lap_s.is_finite() {
                ref_lap_s
            } else {
                0.0
            },
            rivals,
            moves: Vec::new(),
            records: Vec::new(),
            races_done: 0,
            other_classes: Vec::new(),
        };
        session.moves = session.generate_root_moves();
        session.records = vec![
            MoveRecord {
                rivals: vec![StopTally::default(); session.rivals.len()],
                ..MoveRecord::default()
            };
            session.moves.len()
        ];
        session
    }

    /// Attaches other active racing classes simulated once per race in [`Self::run_batch`] and
    /// [`Self::score_custom_plan`]
    pub fn with_other_classes(mut self, other_classes: Vec<OtherClassModel>) -> Self {
        self.other_classes = other_classes;
        self
    }

    /// Attaches the car/track [`FuelSaveProfile`] to generate and evaluate targeted saving moves.
    pub fn with_fuel_profile(mut self, profile: Option<FuelSaveProfile>) -> Self {
        self.fuel_profile = profile;
        self.rebuild_moves();
        self
    }

    /// Sets whether engine-initiated (`Auto`) fuel saving has been adopted into `plans`.
    pub fn with_auto_save_adopted(mut self, adopted: bool) -> Self {
        self.auto_save_adopted = adopted;
        self
    }

    /// Sets the 1-based race lap on which our current stint started (`1` for stint 1).
    /// Refreshes root burn and moves if non-default orders are already loaded so builder chaining
    /// order (`with_orders` then `with_stint_start_lap` or vice versa) cannot shift phases.
    pub fn with_stint_start_lap(mut self, start_lap: u32) -> Self {
        let next = start_lap.max(1);
        if self.stint_start_lap != next {
            self.stint_start_lap = next;
            if !self.orders.is_default() {
                self.refresh_root_burn_from_orders();
                self.rebuild_moves();
            }
        }
        self
    }

    fn refresh_root_burn_from_orders(&mut self) {
        if let Some(us_idx) = self.root.cars.iter().position(|car| car.is_us) {
            let tank = self.root.cars[us_idx].tank;
            let our_margin = LapContext::clamp_fuel_margin(
                self.orders.fuel_margin_laps,
                tank,
                self.root_base_burn,
            );
            let laps_left = self.root.laps_left(&self.root.cars[us_idx], self.ref_lap_s);
            let fuel = self.root.cars[us_idx].fuel;
            let is_final =
                laps_left <= laps_of_with_margin(fuel * 1.15, self.root_base_burn, our_margin);
            let next_race_lap = self.our_laps.saturating_add(1);
            let next_stint_lap = next_race_lap
                .saturating_sub(self.stint_start_lap.max(1))
                .saturating_add(1);
            let (_, target) = self.orders.resolve_target_at(
                self.current_stint,
                next_race_lap,
                next_stint_lap,
                is_final,
            );
            self.root.cars[us_idx].burn_per_lap =
                orders::effective_burn(target, self.root_base_burn);
        }
    }

    /// Carries the previous root's best unadopted advisory saving move and its `held_for` count.
    pub fn with_prev_advisory(mut self, prev_advisory: Option<(Move, u32)>) -> Self {
        self.prev_advisory = prev_advisory;
        self
    }

    fn rebuild_moves(&mut self) {
        self.moves = self.generate_root_moves();
        self.records = vec![
            MoveRecord {
                rivals: vec![StopTally::default(); self.rivals.len()],
                ..MoveRecord::default()
            };
            self.moves.len()
        ];
        self.races_done = 0;
    }

    /// True when the current root stint can reach the chequered flag (allowing up to +15% stretch
    /// via saving), matching the simulator's root-stint `is_final` check.
    fn current_stint_is_final(&self) -> bool {
        let Some(us) = self.root.cars.iter().find(|car| car.is_us) else {
            return false;
        };
        let push_margin = LapContext::clamp_fuel_margin(
            self.orders.fuel_margin_laps,
            us.tank,
            self.root_base_burn,
        );
        let laps_left = self.root.laps_left(us, self.ref_lap_s);
        laps_left <= laps_of_with_margin(us.fuel * 1.15, self.root_base_burn, push_margin)
    }

    /// True when the driver has an explicit saving order (`TargetBurn`/`SavePct`) active on the
    /// current stint from the next simulated lap onward (including schedules with an opening
    /// `Push` phase followed by a saving phase).
    fn has_explicit_saving_order_now(&self) -> bool {
        let is_final = self.current_stint_is_final();
        let next_race_lap = self.our_laps.saturating_add(1);
        let next_stint_lap = next_race_lap
            .saturating_sub(self.stint_start_lap.max(1))
            .saturating_add(1);
        self.orders
            .resolve_stint_schedule(self.current_stint, is_final)
            .has_explicit_saving_from(next_race_lap, next_stint_lap)
    }

    /// Whether `m` is an unadopted fuel-saving move that must stay in `advisory_save` rather than
    /// competing in `plans`.
    fn is_unadopted_save_move(&self, m: &Move) -> bool {
        let adopted = self.auto_save_adopted || self.orders.accept_save_plan;
        let next_race_lap = self.our_laps.saturating_add(1);
        let next_stint_lap = next_race_lap
            .saturating_sub(self.stint_start_lap.max(1))
            .saturating_add(1);
        match m {
            Move::StayOutSave {
                goal: SaveGoal::DriverOrder,
                ..
            } => false,
            Move::StayOutSave { goal, .. } => {
                super::fuel_tracker::goal_blocked_by_push(
                    &self.orders,
                    self.current_stint,
                    next_race_lap,
                    next_stint_lap,
                    *goal,
                ) || (!adopted && !self.has_explicit_saving_order_now())
            }
            Move::BoxNow(s) if s.post_stop_plan.is_some() => !adopted,
            _ => false,
        }
    }

    /// Applies driver strategy orders for `current_stint` and rebuilds root moves.
    pub fn with_orders(mut self, orders: DriverStrategyOrders, current_stint: u32) -> Self {
        self.current_stint = current_stint.max(1);
        self.orders = orders;
        self.refresh_root_burn_from_orders();
        self.rebuild_moves();
        self
    }

    /// Our legal moves for the end of this lap (2.1), by the default policy's hard limits:
    /// - staying out, unless the fuel won't last a lap, our tread would wear past the floor on
    ///   the next lap, a wheel is flat or off, or a compound change the rules want is still owed
    ///   with one lap to go. Alone on the final lap, or while the pit window is closed and it's
    ///   legal;
    /// - boxing now with each matched set we can fit that our inventory allows (or our own
    ///   compound when none is known; not our own while a change is owed), and keeping our set
    ///   (no flat, not worn out, no change owed) when the stop still serves the fuel or a repair;
    ///   fuel to the flag when the tank holds it, else full, and with two stops or more to go,
    ///   short fills of half a tank and to the forecast's next change between rain and dry; with
    ///   and without a repair when we have bodywork damage;
    /// - with a per-corner pit menu, up to [`MAX_MIXED_PLANS`] mixed stops (see
    ///   [`Self::screen_plans`]), each with the first fuel above and a repair when the damage
    ///   to the flag outweighs it;
    /// - `box opposite` and `mirror` the class car directly ahead within the reaction gap, then
    ///   the closest within a pit loss whose stop is requested, up to
    ///   [`MAX_CONDITIONAL_TARGETS`] in all, each with a fuel stop keeping our set (when
    ///   that's legal and wanted), a new dry set and a new wet one (our own compound when it's of
    ///   that kind and may be fitted; when the inventory allows no such dry set, the best mixed
    ///   dry stop). Never when staying out isn't legal: either may resolve to it.
    ///
    /// Typically 5 to 20 moves; at most `6 × (compounds + 1) + 1 + MAX_MIXED_PLANS + 6 ×
    /// targets`, 45 with four compounds, damage, two stops or more to go and every target
    pub fn generate_root_moves(&self) -> Vec<Move> {
        let root = &self.root;
        let Some(us) = root.cars.iter().find(|car| car.is_us) else {
            return Vec::new();
        };
        let laps_left = root.laps_left(us, self.ref_lap_s);
        let wheel_off = us.tyres.iter().any(|t| t.flat || t.detached);
        // Each corner's tread left after another lap at the wetness now, worn as the draws
        // average
        let wetness = root.weather.wetness(&self.weather_model.water);
        let worn = us.tyres.iter().enumerate().any(|(c, tyre)| {
            tyre.tread_pct.is_some_and(|tread| {
                let wear: f64 = (0..DRAWS)
                    .map(|draw| {
                        self.cal
                            .corner_wear_pct_per_lap(draw, &tyre.compound, wetness, c)
                    })
                    .sum();
                let left = tread - WEAR_FLOOR_PCT - (wear / DRAWS as f64).max(0.0);
                left.is_nan() || left <= 0.0
            })
        });
        // A new set of another compound clears a change the rules still want
        let fresh = self.fresh_compounds();
        let owes = us.owes() && fresh.iter().any(|c| pays(us, c));
        let fresh = fresh
            .into_iter()
            .filter(|c| !(owes && !pays(us, c)))
            .collect::<Vec<_>>();
        let keep_legal = !wheel_off && !worn && !owes;
        // Clamp oversized fuel_margin_laps to tank capacity so a full tank can always stay out,
        // and evaluate safety empty-tank legality against measured burn (`max(target, base)`) so
        // an optimistic `SavePct` / `TargetBurn` order cannot mask an imminent dry tank.
        let safety_burn = us.burn_per_lap.max(self.root_base_burn);
        let safety_margin =
            LapContext::clamp_fuel_margin(self.orders.fuel_margin_laps, us.tank, safety_burn);
        let safety_fuel_laps = laps_of_with_margin(us.fuel, safety_burn, safety_margin);
        let our_margin =
            LapContext::clamp_fuel_margin(self.orders.fuel_margin_laps, us.tank, us.burn_per_lap);
        let fuel_laps = laps_of_with_margin(us.fuel, us.burn_per_lap, our_margin);
        let stay_legal = laps_left == 0
            || (safety_fuel_laps > 0
                && !worn
                && !wheel_off
                && !us.parts_detached
                && !(owes && laps_left <= 1));
        let mut moves = Vec::new();
        if stay_legal {
            moves.push(Move::StayOut);
            if laps_left == 0 {
                return moves;
            }
            if !root.pit_window_open(us.laps) {
                let saving = self.generate_saving_moves(
                    us,
                    laps_left,
                    true,
                    wheel_off,
                    worn,
                    &[],
                    false,
                    false,
                );
                if saving.iter().any(|m| {
                    matches!(
                        m,
                        Move::StayOutSave {
                            goal: SaveGoal::DriverOrder,
                            ..
                        }
                    )
                }) {
                    moves.retain(|m| !matches!(m, Move::StayOut));
                }
                moves.extend(saving);
                return moves;
            }
        }

        // Fuel: to the flag or full, and short fills with two stops or more to go
        let tank_laps = laps_of_with_margin(us.tank, us.burn_per_lap, our_margin).max(1);
        let primary = if fuel_for_laps_with_margin(laps_left, us.burn_per_lap, our_margin) <= us.tank
        {
            FuelTarget::ToFlag
        } else {
            FuelTarget::Full
        };
        let stops_left = laps_left.saturating_sub(fuel_laps).div_ceil(tank_laps);
        let mut fuels = vec![primary.clone()];
        if stops_left >= 2 {
            let to_change = forecast_change_s(&self.forecast, root.weather.t)
                .filter(|_| self.ref_lap_s > 0.0)
                .map(|s| (s / self.ref_lap_s).ceil() as usize);
            for laps in [Some(tank_laps / 2), to_change].into_iter().flatten() {
                let short = FuelTarget::ShortFillLaps(laps as f64);
                if laps > fuel_laps && laps < laps_left.min(tank_laps) && !fuels.contains(&short) {
                    fuels.push(short);
                }
            }
        }

        // Tyres: each new set we can fit and the inventory allows, then keeping ours (`None`)
        let inventory = &root.inventory;
        let allowed = fresh
            .iter()
            .filter(|&k| {
                let set = PitServiceChoice::new_set(k.clone(), primary.clone());
                inventory.allows(&set.tyres).is_ok()
            })
            .collect::<Vec<_>>();
        let mut sets: Vec<Option<&Compound>> = allowed.iter().copied().map(Some).collect();
        if keep_legal {
            sets.push(None);
        }
        let repairs: &[bool] = if us.parts_detached {
            &[true]
        } else if us.damage_residual_s > 0.0 || us.heavy_damage {
            &[false, true]
        } else {
            &[false]
        };
        for set in &sets {
            for fuel in &fuels {
                for &repair_bodywork in repairs {
                    // A stop that keeps the set must still be wanted for fuel or a repair
                    if set.is_none() && !repair_bodywork && stops_left == 0 && safety_fuel_laps > 0
                    {
                        continue;
                    }
                    let service = match set {
                        Some(compound) => {
                            PitServiceChoice::new_set((*compound).clone(), fuel.clone())
                        }
                        None => PitServiceChoice::keep(fuel.clone()),
                    };
                    moves.push(Move::BoxNow(PitServiceChoice {
                        repair_bodywork,
                        ..service
                    }));
                }
            }
        }
        // Mixed stops: the best for each count of corners changed, the quickest first
        let repair_bodywork =
            us.parts_detached || us.damage_residual_s * laps_left as f64 > us.repair_s;
        let screened = self.screen_plans(us, &fresh, laps_left, tank_laps);
        let mut counts = Vec::new();
        for plan in &screened {
            let count = plan.iter().flatten().count();
            if counts.len() < MAX_MIXED_PLANS && !counts.contains(&count) {
                counts.push(count);
                moves.push(Move::BoxNow(PitServiceChoice {
                    tyres: plan.clone(),
                    fuel: primary.clone(),
                    repair_bodywork,
                    post_stop_plan: None,
                }));
            }
        }

        // Conditional moves on the car ahead, and on the closest cars whose stop is requested
        // (only when staying out is legal; either conditional move may resolve to StayOut).
        if stay_legal {
            let mut targets = Vec::new();
            if let Some(ahead) = root
                .cars
                .iter()
                .find(|car| Some(car.vehicle_id) == self.ahead_id && !car.is_us)
                && (0.0..=self.config.reaction_gap_s)
                    .contains(&race_gap_s(us, ahead, self.ref_lap_s))
            {
                targets.push(ahead.vehicle_id);
            }
            let pit_loss_s = self.cal.pit_costs.lane_loss_s;
            let mut pitting = root
                .cars
                .iter()
                .filter(|car| !car.is_us && car.pit_requested && !targets.contains(&car.vehicle_id))
                .map(|car| {
                    let gap_s = race_gap_s(car, us, self.ref_lap_s).abs();
                    (gap_s, car.vehicle_id)
                })
                .filter(|&(gap_s, _)| gap_s <= pit_loss_s)
                .collect::<Vec<_>>();
            pitting.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            let free = MAX_CONDITIONAL_TARGETS - targets.len();
            targets.extend(pitting.into_iter().take(free).map(|(_, id)| id));
            let ours = us.compound();
            let services = [false, true].into_iter().filter_map(|wet| {
                let new_set = |k: &Compound| PitServiceChoice::new_set(k.clone(), primary.clone());
                let tyres = if ours.wet == wet && allowed.iter().any(|c| same_name(c, ours)) {
                    new_set(ours).tyres
                } else if let Some(k) = allowed.iter().find(|c| c.wet == wet) {
                    new_set(k).tyres
                } else {
                    screened
                        .iter()
                        .find(|plan| plan.iter().flatten().all(|t| t.compound.wet == wet))?
                        .clone()
                };
                Some(PitServiceChoice {
                    tyres,
                    fuel: primary.clone(),
                    repair_bodywork,
                    post_stop_plan: None,
                })
            });
            let mut services = services.collect::<Vec<_>>();
            // A stop that keeps the set must still be wanted for fuel or a repair
            if keep_legal && (stops_left > 0 || repair_bodywork) {
                services.insert(
                    0,
                    PitServiceChoice {
                        repair_bodywork,
                        ..PitServiceChoice::keep(primary.clone())
                    },
                );
            }
            for &target_vehicle_id in &targets {
                for service in &services {
                    moves.push(Move::BoxOpposite {
                        target_vehicle_id,
                        service: service.clone(),
                    });
                    moves.push(Move::Mirror {
                        target_vehicle_id,
                        service: service.clone(),
                    });
                }
            }
        }

        // Targeted physics-backed fuel/VE saving moves (at most 4 per root).
        let repair_for_save =
            us.parts_detached || us.damage_residual_s * laps_left as f64 > us.repair_s;
        let saving = self.generate_saving_moves(
            us,
            laps_left,
            stay_legal,
            wheel_off,
            worn,
            &allowed,
            primary == FuelTarget::Full || stops_left >= 2,
            repair_for_save,
        );
        if saving.iter().any(|m| {
            matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    ..
                }
            )
        }) {
            moves.retain(|m| !matches!(m, Move::StayOut));
        }
        moves.extend(saving);

        // Apply `stop_lap` unless safety overrides (flat/detached/worn/empty measured tank).
        let stop_lap_safety_override =
            !stay_legal || wheel_off || us.parts_detached || safety_fuel_laps == 0;
        if !stop_lap_safety_override
            && let Some(stop_lap) = self.orders.stop_lap
        {
            match stop_lap {
                StopLapOrder::MinLap(min_lap) if us.laps < min_lap => {
                    if moves.iter().any(Move::stays_out) {
                        moves.retain(Move::stays_out);
                    }
                }
                StopLapOrder::ExactLap(target) if us.laps < target => {
                    if moves.iter().any(Move::stays_out) {
                        moves.retain(Move::stays_out);
                    }
                }
                StopLapOrder::ExactLap(target) if us.laps == target => {
                    if moves.iter().any(|m| matches!(m, Move::BoxNow(_))) {
                        moves.retain(|m| matches!(m, Move::BoxNow(_)));
                    }
                }
                _ => {}
            }
        }

        // Apply `compound_preference` even on normal fuel-limited stops (`!stay_legal`), bypassing
        // only on terminal damage (`wheel_off || parts_detached`) and always keeping `moves`
        // non-empty if the preferred compound is unavailable.
        if !wheel_off
            && !us.parts_detached
            && let Some(pref) = &self.orders.compound_preference
        {
            fn service_of(m: &Move) -> Option<&PitServiceChoice> {
                match m {
                    Move::StayOut | Move::StayOutSave { .. } => None,
                    Move::BoxNow(s)
                    | Move::BoxOpposite { service: s, .. }
                    | Move::Mirror { service: s, .. } => Some(s),
                }
            }
            let service_matches_prefer = |s: &PitServiceChoice, prefer: &Compound| {
                if s.tyres.iter().all(Option::is_none) {
                    same_name(us.compound(), prefer)
                } else {
                    s.tyres
                        .iter()
                        .flatten()
                        .any(|t| same_name(&t.compound, prefer))
                }
            };
            let filtered: Vec<Move> = match pref {
                CompoundOrder::AvoidWet => moves
                    .iter()
                    .filter(|m| service_of(m).is_none_or(|s| !self.leaves_on_wets(s)))
                    .cloned()
                    .collect(),
                CompoundOrder::Avoid(avoid) => moves
                    .iter()
                    .filter(|m| {
                        service_of(m).is_none_or(|s| {
                            !s.tyres
                                .iter()
                                .flatten()
                                .any(|t| same_name(&t.compound, avoid))
                        })
                    })
                    .cloned()
                    .collect(),
                CompoundOrder::Prefer(prefer) => {
                    let has_match = moves
                        .iter()
                        .any(|m| service_of(m).is_some_and(|s| service_matches_prefer(s, prefer)));
                    if has_match {
                        moves
                            .iter()
                            .filter(|m| {
                                service_of(m).is_none_or(|s| service_matches_prefer(s, prefer))
                            })
                            .cloned()
                            .collect()
                    } else {
                        moves.clone()
                    }
                }
            };
            if !filtered.is_empty() {
                moves = filtered;
            }
        }
        moves
    }

    /// Generates up to [`MAX_SAVING_MOVES`] (4) targeted physics-backed fuel/VE saving moves:
    /// 1. `SkipFinalSplash` (stretch current tank to flag)
    /// 2. `CutStopAcrossRace` (uniform save across `Auto` stints respecting pinned stints)
    /// 3. `BridgeToEvent` (stretch current stint to forecast rain/dry crossover, pit window, or `stop_lap`)
    /// 4. Optional `BoxNow(Full, post_stop_plan)` (when boxing now with full tank still cuts a later stop)
    #[allow(clippy::too_many_arguments)]
    fn generate_saving_moves(
        &self,
        us: &CarSimState,
        laps_left: usize,
        stay_legal: bool,
        wheel_off: bool,
        worn: bool,
        allowed: &[&Compound],
        allow_box_post_save: bool,
        repair_bodywork: bool,
    ) -> Vec<Move> {
        let Some(profile) = &self.fuel_profile else {
            return Vec::new();
        };
        if laps_left == 0
            || wheel_off
            || us.parts_detached
            || worn
            || profile.s_max <= 0.1
            || !(self.root_base_burn.is_finite() && self.root_base_burn > 0.0)
            || !(us.tank.is_finite() && us.tank > 0.0)
        {
            return Vec::new();
        }
        let base_burn = self.root_base_burn;
        // Size saving targets at `base_burn + 1 SD` (capped at +2%) so ~84% of posterior burn
        // draws actually stretch the stint and cut the pit stop rather than splashing on 50% of
        // draws; fall back to `base_burn` if the buffered target exceeds `cap`.
        let buffered_burn = (base_burn + self.root_burn_sd.max(0.0)).min(base_burn * 1.02);
        let push_margin =
            LapContext::clamp_fuel_margin(self.orders.fuel_margin_laps, us.tank, base_burn);
        let save_cushion = self
            .orders
            .fuel_margin_laps
            .filter(|m| m.is_finite() && *m >= 0.0)
            .unwrap_or(DEFAULT_SAVE_CUSHION_LAPS);
        let s0 = self.current_stint;
        let push_fuel_laps = laps_of_with_margin(us.fuel, base_burn, push_margin);
        let push_tank_laps = laps_of_with_margin(us.tank, base_burn, push_margin).max(1);
        let push_stops = laps_left
            .saturating_sub(push_fuel_laps)
            .div_ceil(push_tank_laps);

        let next_race_lap = self.our_laps.saturating_add(1);
        let next_stint_lap = next_race_lap
            .saturating_sub(self.stint_start_lap.max(1))
            .saturating_add(1);
        let resolve_cap = |stint: u32, is_final: bool| -> Option<f64> {
            let target = if stint == s0 {
                self.orders
                    .resolve_target_at(stint, next_race_lap, next_stint_lap, is_final)
                    .1
            } else {
                self.orders.resolve_stint_target(stint, is_final)
            };
            match target {
                StintFuelTarget::Auto { max_save_pct } => Some(
                    max_save_pct
                        .filter(|c| c.is_finite() && *c > 0.0)
                        .map_or(profile.s_max, |c| c.min(profile.s_max)),
                ),
                StintFuelTarget::Push => Some(0.0),
                StintFuelTarget::SavePct(_) | StintFuelTarget::TargetBurn(_) => None,
            }
        };
        let target_pct_of = |t: StintFuelTarget, ref_burn: f64| -> f64 {
            match t {
                StintFuelTarget::Push | StintFuelTarget::Auto { .. } => 0.0,
                StintFuelTarget::SavePct(p) if p.is_finite() => p.clamp(0.0, 95.0),
                StintFuelTarget::TargetBurn(b) if b.is_finite() && b > 0.0 => {
                    ((1.0 - b / ref_burn.max(1e-6)) * 100.0).clamp(0.0, 95.0)
                }
                _ => 0.0,
            }
        };
        let schedule_to_save_sched =
            |sched: &orders::StintFuelSchedule, ref_burn: f64| -> super::StintSaveSchedule {
                match sched {
                    orders::StintFuelSchedule::Constant(t) => {
                        super::StintSaveSchedule::Constant(target_pct_of(*t, ref_burn))
                    }
                    orders::StintFuelSchedule::Phases(phases) => super::StintSaveSchedule::Phases(
                        phases
                            .iter()
                            .map(|p| super::SavePhase {
                                save_pct: target_pct_of(p.target, ref_burn),
                                bound: p.bound,
                            })
                            .collect(),
                    ),
                }
            };
        let schedule_fixed_laps = |sched: &orders::StintFuelSchedule,
                                   start_race_lap: u32,
                                   start_stint_lap: u32,
                                   avail: f64,
                                   ref_burn: f64|
         -> usize {
            match sched {
                orders::StintFuelSchedule::Constant(t) => {
                    let pct = target_pct_of(*t, ref_burn);
                    let burn = ref_burn * (1.0 - pct / 100.0);
                    let m = if pct > 1e-3 {
                        LapContext::clamp_fuel_margin(Some(save_cushion), us.tank, burn)
                    } else {
                        push_margin
                    };
                    laps_of_with_margin(avail, burn, m)
                }
                orders::StintFuelSchedule::Phases(_) => {
                    let mut used = 0.0;
                    let mut laps = 0usize;
                    for d in 0..super::simulator::MAX_SIM_LAPS as u32 {
                        let (_, t) = sched.resolve_at(
                            start_race_lap.saturating_add(d),
                            start_stint_lap.saturating_add(d),
                        );
                        let pct = target_pct_of(t, ref_burn);
                        let burn = ref_burn * (1.0 - pct / 100.0);
                        if !(burn.is_finite() && burn > 0.0) {
                            break;
                        }
                        let m = if pct > 1e-3 {
                            LapContext::clamp_fuel_margin(Some(save_cushion), us.tank, burn)
                        } else {
                            push_margin
                        };
                        if used + burn + m * burn <= avail + 1e-9 {
                            used += burn;
                            laps += 1;
                        } else {
                            break;
                        }
                    }
                    laps
                }
            }
        };
        let solve_multi_stint = |start_stint: u32,
                                 first_fuel: f64,
                                 total_laps: usize,
                                 total_stints: usize,
                                 ref_burn: f64,
                                 lift_first_push: bool|
         -> Option<StintFuelPlan> {
            if total_stints == 0 || total_laps == 0 {
                return None;
            }
            let mut fixed_laps = 0usize;
            let mut auto_slots: Vec<(u32, f64, f64)> = Vec::new();
            let mut plan = StintFuelPlan::new();
            for k in 0..total_stints {
                let stint_no = start_stint + k as u32;
                let is_final = k + 1 == total_stints;
                let avail = if k == 0 { first_fuel } else { us.tank };
                let (slot_race_lap, slot_stint_lap) = if stint_no == s0 {
                    (next_race_lap, next_stint_lap)
                } else {
                    (1, 1)
                };
                let cur_target = self
                    .orders
                    .resolve_target_at(stint_no, slot_race_lap, slot_stint_lap, is_final)
                    .1;
                let sched = self.orders.resolve_stint_schedule(stint_no, is_final);
                if lift_first_push && k == 0 && matches!(cur_target, StintFuelTarget::Push) {
                    if profile.s_max > 0.1 {
                        auto_slots.push((stint_no, avail, profile.s_max));
                    } else {
                        fixed_laps += laps_of_with_margin(avail, ref_burn, push_margin);
                        plan.by_stint.insert(stint_no, 0.0.into());
                    }
                } else if matches!(
                    sched,
                    orders::StintFuelSchedule::Constant(StintFuelTarget::Auto { .. })
                ) {
                    let cap = resolve_cap(stint_no, is_final).unwrap_or(0.0);
                    if cap > 0.1 {
                        auto_slots.push((stint_no, avail, cap));
                    } else {
                        fixed_laps += laps_of_with_margin(avail, ref_burn, push_margin);
                        plan.by_stint.insert(stint_no, 0.0.into());
                    }
                } else {
                    fixed_laps += schedule_fixed_laps(
                        sched,
                        slot_race_lap,
                        slot_stint_lap,
                        avail,
                        ref_burn,
                    );
                    plan.by_stint
                        .insert(stint_no, schedule_to_save_sched(sched, ref_burn));
                }
            }
            let needed = total_laps.saturating_sub(fixed_laps);
            if needed == 0 || auto_slots.is_empty() {
                return None;
            }
            let max_cap = auto_slots
                .iter()
                .map(|(_, _, c)| *c)
                .fold(0.0_f64, f64::max);
            let laps_at = |s: f64| -> usize {
                auto_slots
                    .iter()
                    .map(|&(_, avail, cap)| {
                        let pct = s.min(cap);
                        let burn = ref_burn * (1.0 - pct / 100.0);
                        let m = if pct > 1e-3 {
                            LapContext::clamp_fuel_margin(Some(save_cushion), us.tank, burn)
                        } else {
                            push_margin
                        };
                        laps_of_with_margin(avail, burn, m)
                    })
                    .sum()
            };
            if laps_at(max_cap) < needed {
                return None;
            }
            let mut lo = 0.0;
            let mut hi = max_cap;
            for _ in 0..24 {
                let mid = 0.5 * (lo + hi);
                if laps_at(mid) >= needed {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            let chosen = hi;
            if chosen <= 0.1 {
                return None;
            }
            for (stint_no, _, cap) in auto_slots {
                plan.by_stint.insert(stint_no, chosen.min(cap).into());
            }
            Some(plan)
        };
        let req_buffered = |avail: f64, laps: usize, cap: f64| -> Option<f64> {
            let clamped_cushion =
                LapContext::clamp_fuel_margin(Some(save_cushion), us.tank, base_burn);
            required_save_pct_for_laps(avail, buffered_burn, laps, clamped_cushion)
                .filter(|&r| r > 0.1 && r <= cap)
                .or_else(|| {
                    required_save_pct_for_laps(avail, base_burn, laps, clamped_cushion)
                        .filter(|&r| r > 0.1 && r <= cap)
                })
        };

        let mut out = Vec::new();
        let mut seen_s0_pcts: Vec<f64> = Vec::new();
        let target_to_pct = |t: StintFuelTarget| -> f64 {
            match t {
                StintFuelTarget::Push | StintFuelTarget::Auto { .. } => 0.0,
                StintFuelTarget::SavePct(p) if p.is_finite() => p.clamp(0.0, 95.0),
                StintFuelTarget::TargetBurn(b) if b.is_finite() && b > 0.0 => {
                    ((1.0 - b / base_burn) * 100.0).clamp(0.0, 95.0)
                }
                _ => 0.0,
            }
        };
        let schedule_to_save =
            |sched: &orders::StintFuelSchedule| -> Option<super::StintSaveSchedule> {
                match sched {
                    orders::StintFuelSchedule::Constant(StintFuelTarget::Auto { .. }) => None,
                    orders::StintFuelSchedule::Constant(t) => {
                        Some(super::StintSaveSchedule::constant(target_to_pct(*t)))
                    }
                    orders::StintFuelSchedule::Phases(phases) => {
                        let mapped = phases
                            .iter()
                            .map(|p| super::SavePhase {
                                save_pct: target_to_pct(p.target),
                                bound: p.bound,
                            })
                            .collect();
                        Some(super::StintSaveSchedule::phases(mapped))
                    }
                }
            };

        // Explicit driver saving order on the current stint takes precedence as an active move
        // (including multi-phase schedules with an opening Push phase followed by saving).
        if stay_legal && self.has_explicit_saving_order_now() {
            let mut plan = StintFuelPlan::new();
            let total_stints = push_stops + 1;
            let root_is_final = self.current_stint_is_final();
            for k in 0..total_stints {
                let stint_no = s0 + k as u32;
                let is_final = k + 1 == total_stints || (k == 0 && root_is_final);
                let sched = self.orders.resolve_stint_schedule(stint_no, is_final);
                if let Some(save_sched) = schedule_to_save(sched) {
                    plan.by_stint.insert(stint_no, save_sched);
                }
            }
            if plan.has_any_saving_in(s0) {
                out.push(Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan,
                });
                return out;
            }
        }

        let cap_s0_final = resolve_cap(s0, true).unwrap_or(0.0);
        let cap_s0_mid = resolve_cap(s0, false).unwrap_or(0.0);
        let s0_push_final = matches!(
            self.orders
                .resolve_target_at(s0, next_race_lap, next_stint_lap, true)
                .1,
            StintFuelTarget::Push
        );
        let s0_push_mid = matches!(
            self.orders
                .resolve_target_at(s0, next_race_lap, next_stint_lap, false)
                .1,
            StintFuelTarget::Push
        );
        // Under an explicit `Push` order, still score stop-avoiding moves (`SkipFinalSplash` /
        // `CutStopAcrossRace`) as strictly advisory-only (`is_unadopted_save_move` keeps them out
        // of `plans`) so `FuelSaveTracker` can warn the pilot once via `OrderConflict`.
        let advisory_cap_s0_final = if s0_push_final {
            profile.s_max
        } else {
            cap_s0_final
        };
        let advisory_cap_s0_mid = if s0_push_mid {
            profile.s_max
        } else {
            cap_s0_mid
        };

        // Pre-compute BridgeToEvent candidate so reserving 1 slot ensures dual-lap
        // SkipFinalSplash / CutStopAcrossRace candidates never starve BridgeToEvent under
        // MAX_SAVING_MOVES.
        let bridge_req = if stay_legal && cap_s0_mid > 0.1 {
            let to_weather = forecast_change_s(&self.forecast, self.root.weather.t)
                .filter(|_| self.ref_lap_s > 0.0)
                .map(|s| (s / self.ref_lap_s).ceil() as usize);
            let to_window = self
                .root
                .pit_window
                .and_then(|(first, _)| first.checked_sub(us.laps))
                .map(|d| d as usize);
            let to_order = self.orders.stop_lap.and_then(|order| {
                let lap = match order {
                    StopLapOrder::MinLap(l) | StopLapOrder::ExactLap(l) => l,
                };
                lap.checked_sub(us.laps).map(|d| d as usize)
            });
            let bridge = [to_weather, to_window, to_order]
                .into_iter()
                .flatten()
                .filter(|&d| d > push_fuel_laps && d < laps_left)
                .min();
            bridge.and_then(|bridge_laps| req_buffered(us.fuel, bridge_laps, cap_s0_mid))
        } else {
            None
        };
        let pre_bridge_cap = MAX_SAVING_MOVES - usize::from(bridge_req.is_some());
        let clamped_cushion =
            LapContext::clamp_fuel_margin(Some(save_cushion), us.tank, base_burn);
        let mut primary_steady: Option<(SaveGoal, StintFuelPlan, usize, usize, f64, f64)> = None;

        // 1) SkipFinalSplash: stretch current tank to the flag on this stint, offering both
        // `laps_left` and `laps_left + 1` so borderline timed races have a +1-lap safety move.
        if stay_legal && advisory_cap_s0_final > 0.1 {
            for target_laps in [laps_left, laps_left.saturating_add(1)] {
                if out.len() >= pre_bridge_cap {
                    break;
                }
                if push_fuel_laps >= target_laps {
                    continue;
                }
                if let Some(req) = req_buffered(us.fuel, target_laps, advisory_cap_s0_final)
                    && seen_s0_pcts.iter().all(|p| (p - req).abs() > 0.3)
                {
                    seen_s0_pcts.push(req);
                    let mut plan = StintFuelPlan::single_stint(s0, req);
                    plan.stop_saving_when_banked = true;
                    if primary_steady.is_none() {
                        primary_steady = Some((
                            SaveGoal::SkipFinalSplash,
                            plan.clone(),
                            target_laps,
                            target_laps,
                            advisory_cap_s0_final,
                            req,
                        ));
                    }
                    out.push(Move::StayOutSave {
                        goal: SaveGoal::SkipFinalSplash,
                        plan,
                    });
                }
            }
        }

        // 2) CutStopAcrossRace: cut 1 full pit stop across remaining stints, offering both
        // `laps_left` and `laps_left + 1` so the simulator can prefer a +1-lap cushioned save
        // instead of oscillating when timed race length sits on an integer lap boundary.
        if stay_legal && advisory_cap_s0_mid > 0.1 {
            for target_laps in [laps_left, laps_left.saturating_add(1)] {
                if out.len() >= pre_bridge_cap {
                    break;
                }
                let target_push_stops = target_laps
                    .saturating_sub(push_fuel_laps)
                    .div_ceil(push_tank_laps);
                if target_push_stops < 2 {
                    continue;
                }
                let target_stints = target_push_stops; // 1 fewer stop than `target_push_stops + 1` stints
                let solved = solve_multi_stint(
                    s0,
                    us.fuel,
                    target_laps,
                    target_stints,
                    buffered_burn,
                    s0_push_mid,
                )
                .map(|p| (p, buffered_burn))
                .or_else(|| {
                    solve_multi_stint(
                        s0,
                        us.fuel,
                        target_laps,
                        target_stints,
                        base_burn,
                        s0_push_mid,
                    )
                    .map(|p| (p, base_burn))
                });
                if let Some((mut plan, ref_burn_used)) = solved {
                    plan.stop_saving_when_banked = true;
                    let s0_pct = plan.save_pct_for(s0);
                    if s0_pct > 0.1
                        && seen_s0_pcts.iter().all(|p| (p - s0_pct).abs() > 0.3)
                    {
                        seen_s0_pcts.push(s0_pct);
                        if primary_steady.is_none() {
                            let s0_burn = ref_burn_used * (1.0 - s0_pct / 100.0);
                            let s0_m = LapContext::clamp_fuel_margin(
                                Some(save_cushion),
                                us.tank,
                                s0_burn,
                            );
                            let stint_laps_target =
                                laps_of_with_margin(us.fuel, s0_burn, s0_m).min(target_laps);
                            primary_steady = Some((
                                SaveGoal::CutStopAcrossRace,
                                plan.clone(),
                                target_laps,
                                stint_laps_target,
                                advisory_cap_s0_mid,
                                s0_pct,
                            ));
                        }
                        out.push(Move::StayOutSave {
                            goal: SaveGoal::CutStopAcrossRace,
                            plan,
                        });
                    }
                }
            }
        }

        // 2b) Automatic multi-phase candidates anchored on the primary steady stop-cutting move:
        // - Front-loaded save-then-push (at most 1)
        // - Rival-gated push-then-save (at most 1; 0 in clean air)
        if let Some((goal, base_plan, target_laps, stint_laps_target, cap, req_steady)) =
            primary_steady
        {
            // Front-loaded save-then-push
            if out.len() < pre_bridge_cap && stint_laps_target >= 8 && cap > req_steady + 1.5 {
                let front_pct = (req_steady * 1.6).max(req_steady + 2.0).min(cap);
                let solve_front_laps = |ref_burn: f64| -> Option<usize> {
                    let denom = ref_burn * (front_pct / 100.0);
                    if denom <= 1e-9 {
                        return None;
                    }
                    let deficit =
                        (stint_laps_target as f64 + clamped_cushion) * ref_burn - us.fuel;
                    let k = if deficit <= 0.0 {
                        3
                    } else {
                        (deficit / denom).ceil() as usize
                    }
                    .max(3);
                    if k > stint_laps_target.saturating_sub(3) {
                        return None;
                    }
                    let needed = k as f64 * ref_burn * (1.0 - front_pct / 100.0)
                        + ((stint_laps_target - k) as f64 + clamped_cushion) * ref_burn;
                    (needed <= us.fuel + 1e-6).then_some(k)
                };
                if let Some(save_laps) =
                    solve_front_laps(buffered_burn).or_else(|| solve_front_laps(base_burn))
                {
                    let mut mp_plan = base_plan.clone();
                    mp_plan.by_stint.insert(
                        s0,
                        super::StintSaveSchedule::phases(vec![
                            super::SavePhase {
                                save_pct: front_pct,
                                bound: Some(orders::PhaseBound::UntilRaceLap(
                                    next_race_lap.saturating_add(save_laps as u32),
                                )),
                            },
                            super::SavePhase {
                                save_pct: 0.0,
                                bound: None,
                            },
                        ]),
                    );
                    mp_plan.stop_saving_when_banked = true;
                    out.push(Move::StayOutSave {
                        goal,
                        plan: mp_plan,
                    });
                }
            }

            // Rival-gated push-then-save (only when a same-class rival is within battle range)
            let push_laps: usize = 3;
            let has_close_rival = self.ref_lap_s > 0.0
                && self.root.cars.iter().any(|c| {
                    if c.is_us {
                        return false;
                    }
                    let gap_ahead = race_gap_s(us, c, self.ref_lap_s);
                    let gap_behind = race_gap_s(c, us, self.ref_lap_s);
                    (gap_ahead > 0.0 && gap_ahead <= 2.5)
                        || (gap_behind > 0.0 && gap_behind <= 1.5)
                });
            if has_close_rival
                && out.len() < pre_bridge_cap
                && stint_laps_target >= 7
                && us.fuel > (push_laps as f64 + push_margin) * buffered_burn
            {
                let after_push_fuel = us.fuel - push_laps as f64 * buffered_burn;
                let rem_stint_laps = stint_laps_target.saturating_sub(push_laps);
                let post_push_plan: Option<StintFuelPlan> = match goal {
                    SaveGoal::SkipFinalSplash => req_buffered(after_push_fuel, rem_stint_laps, cap)
                        .filter(|&pct| (pct - req_steady).abs() >= 0.5)
                        .map(|pct| {
                            let mut p = base_plan.clone();
                            p.by_stint.insert(
                                s0,
                                super::StintSaveSchedule::phases(vec![
                                    super::SavePhase {
                                        save_pct: 0.0,
                                        bound: Some(orders::PhaseBound::UntilRaceLap(
                                            next_race_lap.saturating_add(push_laps as u32),
                                        )),
                                    },
                                    super::SavePhase {
                                        save_pct: pct,
                                        bound: None,
                                    },
                                ]),
                            );
                            p.stop_saving_when_banked = true;
                            p
                        }),
                    SaveGoal::CutStopAcrossRace => {
                        let target_stints = base_plan.by_stint.len().max(2);
                        let rem_total = target_laps.saturating_sub(push_laps);
                        solve_multi_stint(
                            s0,
                            after_push_fuel,
                            rem_total,
                            target_stints,
                            buffered_burn,
                            s0_push_mid,
                        )
                        .or_else(|| {
                            solve_multi_stint(
                                s0,
                                (us.fuel - push_laps as f64 * base_burn).max(0.0),
                                rem_total,
                                target_stints,
                                base_burn,
                                s0_push_mid,
                            )
                        })
                        .and_then(|mut p| {
                            let pct = p.save_pct_for(s0);
                            (pct > 0.1 && pct <= cap && (pct - req_steady).abs() >= 0.5).then(
                                || {
                                    p.by_stint.insert(
                                        s0,
                                        super::StintSaveSchedule::phases(vec![
                                            super::SavePhase {
                                                save_pct: 0.0,
                                                bound: Some(orders::PhaseBound::UntilRaceLap(
                                                    next_race_lap.saturating_add(push_laps as u32),
                                                )),
                                            },
                                            super::SavePhase {
                                                save_pct: pct,
                                                bound: None,
                                            },
                                        ]),
                                    );
                                    p.stop_saving_when_banked = true;
                                    p
                                },
                            )
                        })
                    }
                    _ => None,
                };
                if let Some(mp_plan) = post_push_plan {
                    out.push(Move::StayOutSave {
                        goal,
                        plan: mp_plan,
                    });
                }
            }
        }

        // 3) BridgeToEvent: stretch current stint to forecast weather crossover, pit window, or stop_lap.
        if let Some(req) = bridge_req
            && out.len() < MAX_SAVING_MOVES
            && seen_s0_pcts.iter().all(|p| (p - req).abs() > 0.3)
        {
            seen_s0_pcts.push(req);
            out.push(Move::StayOutSave {
                goal: SaveGoal::BridgeToEvent,
                plan: StintFuelPlan::single_stint(s0, req),
            });
        }

        // 4) Optional BoxNow(Full, post_stop_plan): box now with full tank and save across post-stop
        // stints to cut a later stop.
        if allow_box_post_save && out.len() < MAX_SAVING_MOVES && !allowed.is_empty() {
            let post_push_stops = laps_left.saturating_sub(push_tank_laps).div_ceil(push_tank_laps);
            if post_push_stops >= 1 {
                let target_post_stints = post_push_stops; // 1 fewer post-stop stint than `post_push_stops + 1`
                if let Some(mut post_plan) =
                    solve_multi_stint(s0 + 1, us.tank, laps_left, target_post_stints, buffered_burn, false)
                        .or_else(|| {
                            solve_multi_stint(s0 + 1, us.tank, laps_left, target_post_stints, base_burn, false)
                        })
                    && post_plan.has_any_saving()
                {
                    post_plan.stop_saving_when_banked = true;
                    let compound = allowed
                        .iter()
                        .copied()
                        .find(|c| same_name(c, us.compound()))
                        .unwrap_or(allowed[0]);
                    out.push(Move::BoxNow(PitServiceChoice {
                        repair_bodywork,
                        post_stop_plan: Some(post_plan),
                        ..PitServiceChoice::new_set(compound.clone(), FuelTarget::Full)
                    }));
                }
            }
        }

        out.truncate(MAX_SAVING_MOVES);
        out
    }

    /// Our stops now other than a matched new set, with a per-corner pit menu: each corner keeps
    /// its tyre, takes a new one of a `fresh` compound or its freshest used one of a compound, as
    /// the inventory allows, with no wet/dry mix on the car after it and every flat or detached corner
    /// changed. Timed to the flag in closed form ([`plan_times_s`]) at the mean draw on one
    /// look-ahead under the neutral scenario, the quickest first; empty without the menu
    fn screen_plans(
        &self,
        us: &CarSimState,
        fresh: &[Compound],
        laps_left: usize,
        tank_laps: usize,
    ) -> Vec<[Option<TyreFit>; 4]> {
        let inventory = &self.root.inventory;
        if !inventory.per_corner {
            return Vec::new();
        }
        let options: [Vec<Option<TyreFit>>; 4] = std::array::from_fn(|c| {
            let new = fresh.iter().map(|k| TyreFit {
                compound: k.clone(),
                used_tread_pct: None,
            });
            let mut used: Vec<TyreFit> = Vec::new();
            for tyre in &inventory.used[c] {
                match used
                    .iter_mut()
                    .find(|t| same_name(&t.compound, &tyre.compound))
                {
                    Some(known) if known.used_tread_pct < tyre.used_tread_pct => {
                        *known = tyre.clone();
                    }
                    Some(_) => {}
                    None => used.push(tyre.clone()),
                }
            }
            std::iter::once(None)
                .chain(new.chain(used).map(Some))
                .collect()
        });
        let total: usize = options.iter().map(Vec::len).product();
        let mut plans = Vec::new();
        for i in 0..total {
            let mut pick = i;
            let plan: [Option<TyreFit>; 4] = std::array::from_fn(|c| {
                let corner = &options[c];
                let tyre = corner[pick % corner.len()].clone();
                pick /= corner.len();
                tyre
            });
            let wet = |c: usize| {
                plan[c]
                    .as_ref()
                    .map_or(&us.tyres[c].compound, |t| &t.compound)
                    .wet
            };
            let first = plan[0].as_ref();
            let matched = plan.iter().all(|t| {
                t.as_ref().is_some_and(|t| {
                    t.used_tread_pct.is_none()
                        && first.is_some_and(|first| same_name(&t.compound, &first.compound))
                })
            });
            let off_kept =
                (0..4).any(|c| (us.tyres[c].flat || us.tyres[c].detached) && plan[c].is_none());
            if !matched
                && !off_kept
                && (1..4).all(|c| wet(c) == wet(0))
                && inventory.allows(&plan).is_ok()
            {
                plans.push(plan);
            }
        }
        if plans.is_empty() {
            return plans;
        }
        let mut compounds: Vec<Compound> = fresh.to_vec();
        let on = us.tyres.iter().map(|t| &t.compound);
        for k in on.chain(inventory.used.iter().flatten().map(|t| &t.compound)) {
            if !compounds.iter().any(|known| same_name(known, k)) {
                compounds.push(k.clone());
            }
        }
        let lookahead = SharedLookahead::compute(
            &self.cal,
            MEAN_DRAW,
            us.vehicle_id,
            &self.weather_model,
            &self.forecast,
            &Scenario {
                inflow: 1.0,
                drying: 1.0,
                rain: 1.0,
            },
            &self.root.weather,
            laps_left.max(1),
            self.ref_lap_s,
            tank_laps,
            &compounds,
            &mut KeyedRng::new(0, us.vehicle_id, 0, RngPurpose::Lookahead),
        );
        let ctx = LapContext {
            cal: &self.cal,
            draw_idx: MEAN_DRAW,
            lookahead: &lookahead,
            remaining_laps: laps_left,
            lap_idx: 0,
            pit_window_open: true,
            inventory,
            our_orders: Some(&self.orders),
            stint_orders_active: true,
            our_fuel_laps: None,
        };
        let times = plan_times_s(us, ctx, &plans);
        let mut order = (0..plans.len()).collect::<Vec<_>>();
        order.sort_by(|&a, &b| times[a].total_cmp(&times[b]));
        order.into_iter().map(|i| plans[i].clone()).collect()
    }

    /// The compounds a new set can be: the mountable ones, or our own when none is known
    fn fresh_compounds(&self) -> Vec<Compound> {
        let mut fresh: Vec<Compound> = Vec::new();
        let ours = self.root.cars.iter().filter(|car| car.is_us);
        let mut candidates = self.mountable.iter().collect::<Vec<_>>();
        if candidates.is_empty() {
            candidates.extend(ours.map(|car| car.compound()));
        }
        for compound in candidates {
            if !fresh.iter().any(|known| same_name(known, compound)) {
                fresh.push(compound.clone());
            }
        }
        fresh
    }

    /// Runs every move on the next `batch_size` races, up to the config's `max_races`: all of
    /// one race's moves before the next, as the simulator keeps one race's weather
    pub fn run_batch(&mut self, batch_size: usize) {
        let end = (self.races_done + batch_size).min(self.config.max_races);
        if end <= self.races_done || self.moves.is_empty() {
            return;
        }
        let mut sim = Simulator::new(
            &self.cal,
            &self.weather_model,
            &self.forecast,
            &self.root,
            &self.mountable,
        )
        .with_other_classes(&self.other_classes)
        .with_orders(self.orders.clone(), self.current_stint)
        .with_stint_start_lap(self.stint_start_lap)
        .with_fuel_profile(self.fuel_profile.clone());
        let mut outcomes = Vec::with_capacity(self.moves.len());
        for race_id in self.races_done..end {
            let seed = RaceSeedBundle::new(
                race_id as u64,
                &self.cal,
                &self.weather_model,
                self.stop_model,
            );
            outcomes.clear();
            for root_move in &self.moves {
                outcomes.push(sim.simulate_from_root(root_move, &seed, &mut KeepDefault));
            }
            let times = common_lap_times(&outcomes);
            for (m, (outcome, time_s)) in outcomes.iter().zip(times).enumerate() {
                let row = self.row_of(outcome, time_s);
                self.records[m].add(row, outcome, &self.rivals);
            }
        }
        self.races_done = end;
    }

    pub fn races_done(&self) -> usize {
        self.races_done
    }

    pub fn moves(&self) -> &[Move] {
        &self.moves
    }

    /// The moves' indices, best first (see [`rank_with_demoted`])
    fn ranking(&self) -> Vec<usize> {
        self.ranking_with_demoted().0
    }

    /// The active moves' indices, best first, and the index where conditional moves demoted by
    /// the simplicity guard begin (if any). Unadopted saving moves are excluded from `plans` and
    /// ranked separately for `advisory_save`.
    fn ranking_with_demoted(&self) -> (Vec<usize>, Option<usize>) {
        let active: Vec<usize> = (0..self.moves.len())
            .filter(|&m| !self.is_unadopted_save_move(&self.moves[m]))
            .collect();
        if active.is_empty() {
            return (Vec::new(), None);
        }
        let sub_moves: Vec<Move> = active.iter().map(|&m| self.moves[m].clone()).collect();
        let all_rows = self.rows();
        let sub_rows: Vec<&[RaceRow]> = active.iter().map(|&m| all_rows[m]).collect();
        let sub_shares: Vec<Option<f64>> = active
            .iter()
            .map(|&m| self.target_stop_share(m))
            .collect();
        let (sub_order, demoted_at) = rank_with_demoted(
            &sub_moves,
            &sub_rows,
            &sub_shares,
            &self.config,
            self.current_stint,
        );
        let order = sub_order.into_iter().map(|i| active[i]).collect();
        (order, demoted_at)
    }

    /// For a conditional move, the share of its races in which its target stopped at the end of
    /// its root lap; `None` for a plain move
    fn target_stop_share(&self, m: usize) -> Option<f64> {
        let (Move::BoxOpposite {
            target_vehicle_id, ..
        }
        | Move::Mirror {
            target_vehicle_id, ..
        }) = &self.moves[m]
        else {
            return None;
        };
        let stops = self
            .rivals
            .iter()
            .position(|(id, _)| id == target_vehicle_id)
            .map_or(0, |r| self.records[m].rivals[r].stops_on(0));
        Some(f64::from(stops) / self.races_done.max(1) as f64)
    }

    fn rows(&self) -> Vec<&[RaceRow]> {
        self.records.iter().map(|r| r.rows.as_slice()).collect()
    }

    /// The search so far: the top 3 moves, staying out and the best `box now`, and each rival's
    /// next stop under the leading move. No plans before a race has run
    pub fn snapshot(&self, wake_event: WakeEvent, at_s: f64) -> StrategySnapshot {
        self.snapshot_for_root(wake_event, at_s, 0, false)
    }

    /// Snapshot stamped with the exact root pit-stop count and pit-lane flag from [`LiveState`].
    pub fn snapshot_for_root(
        &self,
        wake_event: WakeEvent,
        at_s: f64,
        root_pit_stops: u32,
        root_in_pit_lane: bool,
    ) -> StrategySnapshot {
        let (order, demoted_at) = if self.races_done > 0 {
            self.ranking_with_demoted()
        } else {
            (Vec::new(), None)
        };
        let rows = self.rows();
        // Places in the ranking
        let stay = order.iter().position(|&m| self.moves[m].stays_out());
        let plain_stay = order
            .iter()
            .position(|&m| matches!(self.moves[m], Move::StayOut));
        let plain_stops_mean = plain_stay.map(|at| Expected::of(rows[order[at]]).stops_mean);
        let stay_save = order
            .iter()
            .position(|&m| {
                matches!(
                    self.moves[m],
                    Move::StayOutSave {
                        goal: SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash,
                        ..
                    }
                ) && p_dry(rows[m]) <= super::fuel_tracker::MAX_P_DRY_GATE
                    && plain_stops_mean.is_none_or(|ps| {
                        ps - Expected::of(rows[m]).stops_mean
                            >= super::fuel_tracker::ACCEPT_SAVE_MIN_STOPS_CUT
                    })
            })
            .or_else(|| {
                order.iter().position(|&m| {
                    matches!(
                        self.moves[m],
                        Move::StayOutSave {
                            goal: SaveGoal::CutStopAcrossRace
                                | SaveGoal::SkipFinalSplash
                                | SaveGoal::DriverOrder,
                            ..
                        }
                    )
                })
            });
        let boxing = order
            .iter()
            .position(|&m| matches!(self.moves[m], Move::BoxNow(_)));
        let picked = (0..order.len()).filter(|&at| {
            at < 3
                || Some(at) == stay
                || Some(at) == plain_stay
                || Some(at) == stay_save
                || Some(at) == boxing
        });
        let held_for = |m: usize| match &self.prev_best {
            Some((best, held)) if same_call(best, &self.moves[m]) => held + 1,
            _ => 1,
        };
        let boxes_on = |m: usize| match &self.moves[m] {
            Move::BoxNow(service) => Some(self.leaves_on_wets(service)),
            _ => None,
        };
        let plans = picked
            .map(|at| {
                let m = order[at];
                // The kind of tyre the leading plan boxes for, if it boxes now
                let top_boxes_on = boxes_on(m).filter(|_| at == 0);
                // Don't report a lead or hinge against a conditional move that the simplicity
                // guard demoted below this anchor (it typically beat the anchor in raw pace).
                let next = (Some(at + 1) != demoted_at)
                    .then(|| order.get(at + 1).map(|&n| rows[n]))
                    .flatten();
                PlanSummary {
                    r#move: self.moves[m].clone(),
                    rank: at + 1,
                    expected: Expected::of(rows[m]),
                    lead_over_next: next.map(|next| lead(rows[m], next, |_| true)),
                    lead_over_distinct_call: match at {
                        0 => distinct_call_lead(&self.moves, &order, &rows),
                        _ => None,
                    },
                    leaves_on_wets: top_boxes_on,
                    lead_over_stay_out: match &self.moves[m] {
                        Move::BoxNow(_) if at == 0 => {
                            lead_over_best(&order, &rows, |n| self.moves[n].stays_out())
                        }
                        Move::StayOutSave { .. } if at == 0 => lead_over_best(&order, &rows, |n| {
                            matches!(self.moves[n], Move::StayOut)
                        }),
                        _ => None,
                    },
                    stay_out_over_dry_cap: top_boxes_on.is_some()
                        && stay.is_some_and(|stay_at| {
                            let cap = self.config.max_run_dry_prob;
                            p_dry(rows[m]) <= cap && p_dry(rows[order[stay_at]]) > cap
                        }),
                    lead_over_other_kind: top_boxes_on.and_then(|wets| {
                        lead_over_best(&order, &rows, |n| boxes_on(n) == Some(!wets))
                    }),
                    held_for: if at == 0 { held_for(m) } else { 0 },
                    hinges_on: next.map_or_else(Vec::new, |next| self.hinges(rows[m], next)),
                    follows: self.records[m].next_stop.forecast(self.our_laps),
                    outlap_traffic: ((at == 0 || Some(at) == boxing)
                        && matches!(self.moves[m], Move::BoxNow(_))
                        && self.races_done > 0)
                        .then(|| OutlapTrafficSummary {
                            slower_passed_mean: self.records[m].outlap_slower_sum as f64
                                / self.races_done as f64,
                            blocked_laps_mean: self.records[m].outlap_blocked_sum as f64
                                / self.races_done as f64,
                        }),
                }
            })
            .collect();
        let rivals = self
            .rivals
            .iter()
            .enumerate()
            .map(|(r, &(vehicle_id, laps))| RivalStopSummary {
                vehicle_id,
                next_stop: order
                    .first()
                    .and_then(|&leader| self.records[leader].rivals[r].forecast(laps)),
                last_actual_stop_prob: None,
            })
            .collect();
        let advisory_save = if self.races_done > 0 {
            let stay_save_advisory: Vec<usize> = (0..self.moves.len())
                .filter(|&m| {
                    self.is_unadopted_save_move(&self.moves[m])
                        && matches!(self.moves[m], Move::StayOutSave { .. })
                })
                .collect();
            let advisory: Vec<usize> = if !stay_save_advisory.is_empty() {
                stay_save_advisory
            } else {
                (0..self.moves.len())
                    .filter(|&m| self.is_unadopted_save_move(&self.moves[m]))
                    .collect()
            };
            if advisory.is_empty() {
                None
            } else {
                let mut best = advisory[0];
                for &m in &advisory[1..] {
                    if beats(rows[m], rows[best], &self.config) {
                        best = m;
                    }
                }
                // Apply the same multi-phase simplicity guard to `advisory_save` so noisy
                // multi-phase candidates do not displace steady same-goal saving on MC noise.
                if let Move::StayOutSave { goal, plan } = &self.moves[best]
                    && *goal != SaveGoal::DriverOrder
                    && plan.is_multi_phase_in(self.current_stint)
                    && p_dry(rows[best]) <= self.config.max_run_dry_prob
                {
                    let steady_same_goal: Vec<usize> = advisory
                        .iter()
                        .copied()
                        .filter(|&m| {
                            m != best
                                && p_dry(rows[m]) <= self.config.max_run_dry_prob
                                && matches!(
                                    &self.moves[m],
                                    Move::StayOutSave { goal: g2, plan: p2 }
                                        if g2 == goal && !p2.is_multi_phase_in(self.current_stint)
                                )
                        })
                        .collect();
                    if let Some(&best_steady) = steady_same_goal.iter().max_by(|&&a, &&b| {
                        if beats(rows[a], rows[b], &self.config) {
                            std::cmp::Ordering::Greater
                        } else if beats(rows[b], rows[a], &self.config) {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    }) && !multiphase_clearly_beats(rows[best], rows[best_steady], &self.config)
                    {
                        best = best_steady;
                    }
                }
                let active_leader = order.first().copied();
                let beats_leader = active_leader
                    .is_none_or(|leader| beats(rows[best], rows[leader], &self.config));
                let held_for = if beats_leader {
                    match &self.prev_advisory {
                        Some((prev, held)) if same_call(prev, &self.moves[best]) => held + 1,
                        _ => 1,
                    }
                } else {
                    0
                };
                Some(PlanSummary {
                    r#move: self.moves[best].clone(),
                    rank: 1,
                    expected: Expected::of(rows[best]),
                    lead_over_next: active_leader.map(|leader| lead(rows[best], rows[leader], |_| true)),
                    lead_over_distinct_call: None,
                    leaves_on_wets: boxes_on(best),
                    lead_over_stay_out: None,
                    stay_out_over_dry_cap: false,
                    lead_over_other_kind: None,
                    held_for,
                    hinges_on: Vec::new(),
                    follows: self.records[best].next_stop.forecast(self.our_laps),
                    outlap_traffic: None,
                })
            }
        } else {
            None
        };
        StrategySnapshot {
            at_s,
            root_lap: self.our_laps,
            root_pit_stops,
            root_in_pit_lane,
            wake_event,
            races_simulated: self.races_done,
            moves_evaluated: self.moves.len(),
            plans,
            advisory_save,
            rivals,
        }
    }

    /// Builds the unified strategy-owned [`FuelPlan`](super::fuel_plan::FuelPlan) from the same
    /// simulated race outcomes as [`Self::snapshot_for_root`].
    pub fn fuel_plan(
        &self,
        at_s: f64,
        root_pit_stops: u32,
        live_level: f64,
        lap_fraction: f64,
        snapshot: &StrategySnapshot,
    ) -> Option<super::fuel_plan::FuelPlan> {
        if self.races_done == 0 {
            return None;
        }
        let us = self.root.cars.iter().find(|c| c.is_us)?;
        let (order, _) = self.ranking_with_demoted();
        let is_usable_stay_out = |m: usize| {
            if !self.moves[m].stays_out() {
                return false;
            }
            let rows = &self.records[m].rows;
            if rows.is_empty() {
                return false;
            }
            let p_dry = rows.iter().filter(|r| r.dry).count() as f64 / rows.len() as f64;
            p_dry <= self.config.max_run_dry_prob
        };
        let ref_move = order
            .iter()
            .copied()
            .find(|&m| is_usable_stay_out(m))
            .or_else(|| order.first().copied())?;
        let record = &self.records[ref_move];
        let base_laps = self.our_laps.saturating_sub(1);
        let rem_laps: Vec<u32> = record
            .rows
            .iter()
            .filter(|r| !r.dry)
            .map(|r| r.laps.saturating_sub(base_laps))
            .collect();
        if rem_laps.is_empty() {
            return None;
        }
        let stay_plan = snapshot.plans.iter().find(|p| p.r#move.stays_out());
        let is_final_stint = stay_plan.is_some_and(super::fuel_tracker::plan_reaches_flag);
        let box_plan = snapshot
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::BoxNow(_)));
        let is_next_stint_final =
            is_final_stint || box_plan.is_some_and(super::fuel_tracker::plan_reaches_flag);

        super::fuel_plan::FuelPlan::build(super::fuel_plan::FuelPlanInput {
            at_s,
            root_lap: self.our_laps,
            root_stint_start_lap: self.stint_start_lap,
            root_pit_stops,
            uses_energy: self.cal.uses_energy,
            tank_capacity: us.tank,
            push_burn: self.root_base_burn,
            live_level,
            lap_fraction,
            simulated_remaining_laps: &rem_laps,
            orders: &self.orders,
            is_final_stint,
            is_next_stint_final,
            default_margin_laps: 1.0,
        })
    }

    /// Whether we leave a stop with `service` on wets: a stop never mixes wets and slicks, so any
    /// tyre it fits tells, or ours when it keeps them all
    fn leaves_on_wets(&self, service: &PitServiceChoice) -> bool {
        match service.tyres.iter().flatten().next() {
            Some(tyre) => tyre.compound.wet,
            None => (self.root.cars.iter())
                .find(|car| car.is_us)
                .is_some_and(|us| us.compound().wet),
        }
    }

    /// Where `plan`'s lead over `next` comes from: the races split by the rain reaching level 2,
    /// and by the car ahead stopping at the end of its root lap, where each split has
    /// [`MIN_SPLIT_SHARE`] of the races on either side
    fn hinges(&self, plan: &[RaceRow], next: &[RaceRow]) -> Vec<Hinge> {
        let n = plan.len().max(1) as f64;
        let mut hinges = Vec::new();
        let mut split = |trigger: Trigger, happened: &dyn Fn(&RaceRow) -> bool| {
            let share = plan.iter().filter(|row| happened(row)).count() as f64 / n;
            if (MIN_SPLIT_SHARE..=1.0 - MIN_SPLIT_SHARE).contains(&share) {
                hinges.push(Hinge {
                    trigger,
                    share,
                    lead_if: lead(plan, next, happened),
                    lead_otherwise: lead(plan, next, |row| !happened(row)),
                });
            }
        };
        let mut rain_laps = plan
            .iter()
            .filter_map(|row| row.rain_lap)
            .collect::<Vec<_>>();
        rain_laps.sort_unstable();
        if let Some(&median_lap) = rain_laps.get(rain_laps.len() / 2) {
            split(Trigger::RainLevel2 { median_lap }, &|row| {
                row.rain_lap.is_some()
            });
        }
        if let Some(vehicle_id) = self.ahead_id {
            split(Trigger::RivalAheadStops { vehicle_id }, &|row| {
                row.ahead_stopped
            });
        }
        hinges
    }

    /// Scores `plan` on the first of the races run (at most the config's `max_query_races`),
    /// against the leading move, which it runs again on them: the two are timed at their own
    /// common lap (see [`common_lap_times`]). A stop our tyres left can't cover is refused, with
    /// the rule it breaks
    pub fn score_custom_plan(&self, plan: &CustomPlan) -> Result<CustomPlanResult, String> {
        let (inner, custom_fuel) = match plan {
            CustomPlan::WithFuelTarget { plan, schedule } => {
                // Convert root-relative `StintLaps(N)` bounds into `UntilRaceLap` anchored at
                // the first simulated lap (`our_laps + 1`) so `laps: N` simulates N full laps.
                let normalized = match schedule {
                    orders::StintFuelSchedule::Constant(t) => {
                        orders::StintFuelSchedule::Constant(*t)
                    }
                    orders::StintFuelSchedule::Phases(phases) => {
                        let next_race_lap = self.our_laps.saturating_add(1);
                        let mut cursor = next_race_lap;
                        let mut mapped = Vec::with_capacity(phases.len());
                        for p in phases {
                            let bound = match p.bound {
                                Some(orders::PhaseBound::StintLaps(dur)) => {
                                    cursor = cursor.saturating_add(dur);
                                    Some(orders::PhaseBound::UntilRaceLap(cursor))
                                }
                                Some(orders::PhaseBound::UntilRaceLap(end)) => {
                                    if end <= next_race_lap {
                                        return Err(format!(
                                            "until_lap ({end}) must be greater than current lap ({next_race_lap})"
                                        ));
                                    }
                                    cursor = cursor.max(end);
                                    Some(orders::PhaseBound::UntilRaceLap(end))
                                }
                                None => None,
                            };
                            mapped.push(orders::FuelPhase {
                                target: p.target,
                                bound,
                            });
                        }
                        orders::StintFuelSchedule::Phases(mapped)
                    }
                };
                (plan.as_ref(), Some(normalized))
            }
            other => (other, None),
        };
        let service = match inner {
            CustomPlan::Move(Move::StayOut | Move::StayOutSave { .. }) => None,
            CustomPlan::Move(
                Move::BoxNow(service)
                | Move::BoxOpposite { service, .. }
                | Move::Mirror { service, .. },
            )
            | CustomPlan::StopOnLap { service, .. } => Some(service),
            CustomPlan::WithFuelTarget { .. } => {
                return Err("nested fuel target plans are not supported".into());
            }
        };
        if let Some(service) = service.filter(|service| service.corners_changed() > 0) {
            self.root.inventory.allows(&service.tyres)?;
        }
        struct FixedStop {
            lap_idx: usize,
            service: PitServiceChoice,
        }
        impl DecisionHook for FixedStop {
            fn decide(&mut self, _state: &RaceState, lap_idx: usize, default_move: Move) -> Move {
                match lap_idx.cmp(&self.lap_idx) {
                    std::cmp::Ordering::Less => Move::StayOut,
                    std::cmp::Ordering::Equal => Move::BoxNow(self.service.clone()),
                    std::cmp::Ordering::Greater => default_move,
                }
            }
        }
        let (root_move, mut hook): (Move, Box<dyn DecisionHook>) = match inner {
            CustomPlan::Move(root_move) => (root_move.clone(), Box::new(KeepDefault)),
            CustomPlan::StopOnLap { lap, service } => {
                let lap_idx = lap.saturating_sub(self.our_laps) as usize;
                let root_move = if lap_idx == 0 {
                    Move::BoxNow(service.clone())
                } else {
                    Move::StayOut
                };
                let hook = FixedStop {
                    lap_idx,
                    service: service.clone(),
                };
                (root_move, Box::new(hook))
            }
            CustomPlan::WithFuelTarget { .. } => unreachable!(),
        };
        let has_custom_fuel = custom_fuel.is_some();
        let mut custom_sim = Simulator::new(
            &self.cal,
            &self.weather_model,
            &self.forecast,
            &self.root,
            &self.mountable,
        )
        .with_other_classes(&self.other_classes)
        .with_orders(self.orders.clone(), self.current_stint)
        .with_stint_start_lap(self.stint_start_lap)
        .with_fuel_profile(self.fuel_profile.clone())
        .with_custom_fuel(custom_fuel);
        let mut leader_sim = has_custom_fuel.then(|| {
            Simulator::new(
                &self.cal,
                &self.weather_model,
                &self.forecast,
                &self.root,
                &self.mountable,
            )
            .with_other_classes(&self.other_classes)
            .with_orders(self.orders.clone(), self.current_stint)
            .with_stint_start_lap(self.stint_start_lap)
            .with_fuel_profile(self.fuel_profile.clone())
        });
        let leader = (self.races_done > 0)
            .then(|| self.ranking().first().copied())
            .flatten();
        let races = self.races_done.min(self.config.max_query_races);
        let (mut rows, mut leader_rows) = (Vec::with_capacity(races), Vec::with_capacity(races));
        for race_id in 0..races {
            let seed = RaceSeedBundle::new(
                race_id as u64,
                &self.cal,
                &self.weather_model,
                self.stop_model,
            );
            let mut outcomes = vec![custom_sim.simulate_from_root(&root_move, &seed, hook.as_mut())];
            if let Some(leader) = leader {
                let leader_move = &self.moves[leader];
                let sim = leader_sim.as_mut().unwrap_or(&mut custom_sim);
                outcomes.push(sim.simulate_from_root(leader_move, &seed, &mut KeepDefault));
            }
            let times = common_lap_times(&outcomes);
            rows.push(self.row_of(&outcomes[0], times[0]));
            if let Some(outcome) = outcomes.get(1) {
                leader_rows.push(self.row_of(outcome, times[1]));
            }
        }
        let vs_leader = leader.map(|leader| {
            let delta = lead(&rows, &leader_rows, |_| true);
            (self.moves[leader].clone(), delta)
        });
        Ok(CustomPlanResult {
            plan: plan.clone(),
            expected: Expected::of(&rows),
            vs_leader,
        })
    }

    /// What the model gave a stop `vehicle_id` then made at the end of its lap in progress, its
    /// laps now being `laps_now` (counting that lap, as [`CarSimState::laps`] does): over the
    /// races so far under the leading move, the share of those that hadn't stopped it before that
    /// lap which stopped it there. A car behind us can be a lap on from its root lap by now.
    /// `None` before a race has run, for a car that isn't a class rival, for a lap before its root
    /// lap, or when every race had already stopped it
    ///
    /// [`CarSimState::laps`]: super::simulator::CarSimState::laps
    pub fn actual_rival_stop_probability(&self, vehicle_id: i64, laps_now: u32) -> Option<f64> {
        let r = self.rivals.iter().position(|&(id, _)| id == vehicle_id)?;
        let lap_idx = laps_now.checked_sub(self.rivals[r].1)? as usize;
        if self.races_done == 0 {
            return None;
        }
        let leader = *self.ranking().first()?;
        let tally = &self.records[leader].rivals[r];
        let earlier: u32 = (0..lap_idx).map(|k| tally.stops_on(k)).sum();
        let open = self.races_done as u32 - earlier;
        (open > 0).then(|| f64::from(tally.stops_on(lap_idx)) / f64::from(open))
    }

    /// `outcome`'s row, timed `time_s` at its race's common lap
    fn row_of(&self, outcome: &RaceOutcome, time_s: f64) -> RaceRow {
        let dry = outcome.ran_dry;
        let pos = if dry {
            outcome.class_size + DNF_PENALTY_PLACES
        } else {
            outcome.class_position
        };
        let crossings_len = outcome.our_crossings_s.len().min(u16::MAX as usize) as u16;
        let mut crossings_tail = [0.0; CROSSING_TAIL];
        for (slot, &crossing) in crossings_tail.iter_mut().zip(outcome.our_crossings_s.iter().rev()) {
            *slot = crossing;
        }
        RaceRow {
            pos: pos as f64,
            time_s,
            crossings_len,
            crossings_tail,
            dry,
            out_of_tyres: outcome.ran_out_of_tyres,
            place: outcome.class_position as f64,
            laps: outcome.laps_completed,
            stops: u32::from(outcome.our_root_boxed) + outcome.our_later_stops.len() as u32,
            total_time_s: outcome.total_time_s,
            rain_lap: outcome
                .rain_reached_level2_by_lap
                .map(|lap| self.our_laps + lap as u32),
            ahead_stopped: outcome.rival_ahead_pitted_lap1,
        }
    }
}

impl MoveRecord {
    fn add(&mut self, row: RaceRow, outcome: &RaceOutcome, rivals: &[(i64, u32)]) {
        self.rows.push(row);
        self.outlap_slower_sum += u64::from(outcome.outlap_slower_passed);
        self.outlap_blocked_sum += u64::from(outcome.outlap_blocked_laps);
        let reached = outcome.reached_flag;
        let ours = outcome.our_later_stops.first();
        self.next_stop.add(
            reached,
            ours.map(|stop| {
                let changed = stop.service.tyres.iter().flatten().count();
                let action = match changed {
                    0 => StopTyreAction::Keep,
                    4 => StopTyreAction::FullSet,
                    _ => StopTyreAction::Partial,
                };
                (stop.lap_idx, &stop.compound, action)
            }),
        );
        for (tally, &(id, _)) in self.rivals.iter_mut().zip(rivals) {
            let stop = outcome
                .rival_first_stops
                .iter()
                .find(|stop| stop.vehicle_id == id);
            tally.add(
                reached,
                stop.map(|stop| (stop.lap_idx, &stop.compound, StopTyreAction::FullSet)),
            );
        }
    }
}

impl StopTally {
    /// Counts one race's first stop (lap since the root, compound, tyre action), if any
    fn add(&mut self, reached_flag: bool, stop: Option<(usize, &Compound, StopTyreAction)>) {
        if let Some((lap_idx, _, _)) = stop {
            if self.all_by_lap.len() <= lap_idx {
                self.all_by_lap.resize(lap_idx + 1, 0);
            }
            self.all_by_lap[lap_idx] += 1;
        }
        if !reached_flag {
            return;
        }
        self.races += 1;
        let Some((lap_idx, compound, action)) = stop else {
            return;
        };
        if self.by_lap.len() <= lap_idx {
            self.by_lap.resize(lap_idx + 1, 0);
        }
        self.by_lap[lap_idx] += 1;
        match action {
            StopTyreAction::Keep => self.kept_tyres += 1,
            StopTyreAction::Partial => self.partial_tyres += 1,
            StopTyreAction::FullSet => {}
        }
        match self
            .by_compound
            .iter_mut()
            .find(|(known, _)| same_name(known, compound))
        {
            Some((_, count)) => *count += 1,
            None => self.by_compound.push((compound.clone(), 1)),
        }
    }

    /// Races, at the flag or not, in which its first stop came at the end of lap `lap_idx` since
    /// the root
    fn stops_on(&self, lap_idx: usize) -> u32 {
        self.all_by_lap.get(lap_idx).copied().unwrap_or(0)
    }

    /// The stop's laps by the car's own count, its laps at the root being `root_laps`; `None`
    /// when it stopped in none of the races at the flag
    fn forecast(&self, root_laps: u32) -> Option<StopForecast> {
        let stopped: u32 = self.by_lap.iter().sum();
        if stopped == 0 {
            return None;
        }
        // The lap below which a share `q` of the stops came
        let lap_at = |q: f64| {
            let wanted = (q * f64::from(stopped)).ceil().max(1.0) as u32;
            let mut seen = 0;
            let lap_idx = self
                .by_lap
                .iter()
                .position(|&count| {
                    seen += count;
                    seen >= wanted
                })
                .unwrap_or(0);
            root_laps + lap_idx as u32
        };
        let (compound, count) = self.by_compound.iter().fold(
            None,
            |best: Option<&(Compound, u32)>, entry| match best {
                Some(best) if best.1 >= entry.1 => Some(best),
                _ => Some(entry),
            },
        )?;
        let full_set = stopped.saturating_sub(self.kept_tyres + self.partial_tyres);
        let tyre_action = if self.kept_tyres >= full_set && self.kept_tyres >= self.partial_tyres {
            StopTyreAction::Keep
        } else if self.partial_tyres > full_set {
            StopTyreAction::Partial
        } else {
            StopTyreAction::FullSet
        };
        Some(StopForecast {
            share: f64::from(stopped) / f64::from(self.races.max(1)),
            lap_p10: lap_at(0.1),
            lap_median: lap_at(0.5),
            lap_p90: lap_at(0.9),
            compound: compound.clone(),
            compound_share: f64::from(*count) / f64::from(stopped),
            tyre_action,
        })
    }
}

impl Expected {
    fn of(rows: &[RaceRow]) -> Self {
        let pos = spread(rows.iter().map(|row| row.place));
        let time = spread(
            rows.iter()
                .filter(|row| !row.dry)
                .map(|row| row.total_time_s),
        );
        Self {
            races: rows.len(),
            pos_mean: pos.0,
            pos_p10: pos.1,
            pos_p90: pos.2,
            laps_mean: mean(rows.iter().map(|row| f64::from(row.laps))),
            stops_mean: mean(
                rows.iter()
                    .filter(|row| !row.dry)
                    .map(|row| f64::from(row.stops)),
            ),
            time_s_mean: time.0,
            time_s_p10: time.1,
            time_s_p90: time.2,
            p_dry: p_dry(rows),
            p_out_of_tyres: if rows.is_empty() {
                0.0
            } else {
                rows.iter().filter(|row| row.out_of_tyres).count() as f64 / rows.len() as f64
            },
        }
    }
}

/// Mean, 10th and 90th percentile; 0 for none
fn spread(values: impl Iterator<Item = f64>) -> (f64, f64, f64) {
    let mut values = values.collect::<Vec<_>>();
    if values.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    values.sort_unstable_by(f64::total_cmp);
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    (mean(values.iter().copied()), at(0.1), at(0.9))
}

fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (sum, n) = values.fold((0.0, 0), |(sum, n), x| (sum + x, n + 1));
    if n == 0 { 0.0 } else { sum / n as f64 }
}

/// The share of races run dry; 0 for none
fn p_dry(rows: &[RaceRow]) -> f64 {
    if rows.is_empty() {
        return 0.0;
    }
    rows.iter().filter(|row| row.dry).count() as f64 / rows.len() as f64
}

/// `x`'s time lead over `y` in one race (positive: `x` is faster) at the last lap both completed,
/// as [`common_lap_times`] would time just the two of them. Falls back to the root-wide `time_s`
/// when that lap is more than [`CROSSING_TAIL`] crossings back, or on synthetic test rows
fn pairwise_time_diff(x: &RaceRow, y: &RaceRow) -> f64 {
    let root_wide = y.time_s - x.time_s;
    if x.crossings_len == 0 || y.crossings_len == 0 {
        return root_wide;
    }
    if x.dry && !y.dry {
        return -pairwise_time_diff(y, x);
    }
    let only_y_dry = y.dry && !x.dry;
    let common = if only_y_dry {
        x.crossings_len
    } else {
        x.crossings_len.min(y.crossings_len)
    };
    let at = |row: &RaceRow| {
        let back = row.crossings_len.checked_sub(common)?;
        row.crossings_tail.get(usize::from(back)).copied()
    };
    let gap = match (at(x), at(y)) {
        (Some(x_s), Some(y_s)) => y_s - x_s,
        // `y` ran dry before the common lap, so only the penalty counts
        (Some(_), None) if y.crossings_len < common => 0.0,
        _ => return root_wide,
    };
    if only_y_dry {
        gap.max(0.0) + DRY_PENALTY_S
    } else {
        gap
    }
}

/// `a`'s paired lead over `b` (positive: `a` does better) over the races `keep` picks by `a`'s
/// row: the mean of the per-race differences and its standard error, infinite under two races
fn lead(a: &[RaceRow], b: &[RaceRow], keep: impl Fn(&RaceRow) -> bool) -> LeadDelta {
    let pairs = a.iter().zip(b).filter(|(x, _)| keep(x));
    let diffs = pairs
        .map(|(x, y)| (y.pos - x.pos, pairwise_time_diff(x, y)))
        .collect::<Vec<_>>();
    let n = diffs.len() as f64;
    let stats = |pick: fn(&(f64, f64)) -> f64| {
        if diffs.is_empty() {
            return (0.0, f64::INFINITY);
        }
        let mean = diffs.iter().map(pick).sum::<f64>() / n;
        if diffs.len() < 2 {
            return (mean, f64::INFINITY);
        }
        let var = diffs.iter().map(|d| (pick(d) - mean).powi(2)).sum::<f64>() / (n - 1.0);
        (mean, (var / n).sqrt())
    };
    let (pos_mean, pos_se) = stats(|d| d.0);
    let (time_s_mean, time_s_se) = stats(|d| d.1);
    LeadDelta {
        pos_mean,
        pos_se,
        time_s_mean,
        time_s_se,
    }
}

/// The run-dry gate between `a` and `b`, when it decides: within the cap beats over it, and two
/// over it go by the lower chance
fn gate(a: &[RaceRow], b: &[RaceRow], config: &SearchConfig) -> Option<bool> {
    let (dry_a, dry_b) = (p_dry(a), p_dry(b));
    let cap = config.max_run_dry_prob;
    if (dry_a <= cap) != (dry_b <= cap) {
        Some(dry_a <= cap)
    } else if dry_a > cap && dry_a != dry_b {
        Some(dry_a < dry_b)
    } else {
        None
    }
}

/// Paired positions differ beyond the noise
fn positions_differ(lead: &LeadDelta, config: &SearchConfig) -> bool {
    lead.pos_mean.abs() > (config.pos_tie_z * lead.pos_se).max(MIN_POS_DIFF)
}

/// `a` ranks above `b` (2.2.6): the run-dry gate, then paired class position, then paired race
/// time when the positions tie within the noise
fn beats(a: &[RaceRow], b: &[RaceRow], config: &SearchConfig) -> bool {
    if let Some(a_wins) = gate(a, b, config) {
        return a_wins;
    }
    let lead = lead(a, b, |_| true);
    if positions_differ(&lead, config) {
        lead.pos_mean > 0.0
    } else {
        lead.time_s_mean > 0.0
    }
}

/// Whether a `box now` move clears the deterministic margin over `stay out`: the run-dry gate,
/// a position gain beyond the noise, or a deterministic time gain strictly above
/// `config.stay_out_min_time_s` (no SE)
fn box_clears_stay_out(box_rows: &[RaceRow], stay_rows: &[RaceRow], config: &SearchConfig) -> bool {
    if let Some(wins) = gate(box_rows, stay_rows, config) {
        return wins;
    }
    let lead = lead(box_rows, stay_rows, |_| true);
    if positions_differ(&lead, config) {
        lead.pos_mean > 0.0
    } else {
        lead.time_s_mean > config.stay_out_min_time_s
    }
}

/// The simplicity guard: conditional move `c` may rank above unconditional `u` only when it does
/// meaningfully better: the run-dry gate, a position gain beyond the noise, or a time gain of
/// more than the config's margin and a standard error with positions tied
fn clearly_beats(c: &[RaceRow], u: &[RaceRow], config: &SearchConfig) -> bool {
    if let Some(c_wins) = gate(c, u, config) {
        return c_wins;
    }
    let lead = lead(c, u, |_| true);
    if positions_differ(&lead, config) {
        lead.pos_mean > 0.0
    } else {
        lead.time_s_mean > config.conditional_min_time_s.max(lead.time_s_se)
    }
}

/// Simplicity guard for automatic multi-phase saving moves: a multi-phase move may rank above
/// a steady same-goal move only when it wins the dry gate, improves paired class position beyond
/// noise, or improves paired race time by more than `max(MULTIPHASE_MIN_GAIN_S, SE)`.
fn multiphase_clearly_beats(mp: &[RaceRow], steady: &[RaceRow], config: &SearchConfig) -> bool {
    if let Some(wins) = gate(mp, steady, config) {
        return wins;
    }
    let lead = lead(mp, steady, |_| true);
    if positions_differ(&lead, config) {
        lead.pos_mean > 0.0
    } else {
        lead.time_s_mean > MULTIPHASE_MIN_GAIN_S.max(lead.time_s_se)
    }
}

/// The moves' indices, best first. Each place goes to the winner of a knockout over the moves
/// left, in move order: each challenges the one standing and takes its place if it [`beats`] it.
/// That's the move no other beats when the comparison is transitive; in a cycle the pick depends
/// on move order. Then the simplicity guard: a conditional move above staying out or the best
/// `box now` drops to just below the lower of them unless it clearly beats both and its target
/// stopped on its root lap (`target_shares`, by move) in [`MIN_SPLIT_SHARE`] to
/// `1 − MIN_SPLIT_SHARE` of its races
#[cfg(test)]
fn rank(
    moves: &[Move],
    rows: &[&[RaceRow]],
    target_shares: &[Option<f64>],
    config: &SearchConfig,
) -> Vec<usize> {
    rank_with_demoted(moves, rows, target_shares, config, 1).0
}

fn rank_with_demoted(
    moves: &[Move],
    rows: &[&[RaceRow]],
    target_shares: &[Option<f64>],
    config: &SearchConfig,
    current_stint: u32,
) -> (Vec<usize>, Option<usize>) {
    let mut left = (0..moves.len()).collect::<Vec<_>>();
    let mut order = Vec::with_capacity(moves.len());
    while !left.is_empty() {
        let mut best = 0;
        for k in 1..left.len() {
            if beats(rows[left[k]], rows[left[best]], config) {
                best = k;
            }
        }
        order.push(left.remove(best));
    }

    // Multi-phase simplicity guard: promote a steady same-goal StayOutSave ahead of an
    // automatic multi-phase StayOutSave (both within run-dry cap) unless the multi-phase plan
    // clearly beats it — promoting `steady` instead of demoting `mp` avoids elevating an
    // unrelated move sitting between them.
    let mut idx = 0;
    while idx < order.len() {
        let m = order[idx];
        if let Move::StayOutSave { goal, plan } = &moves[m]
            && *goal != SaveGoal::DriverOrder
            && plan.is_multi_phase_in(current_stint)
            && p_dry(rows[m]) <= config.max_run_dry_prob
            && let Some(steady_pos) = ((idx + 1)..order.len()).find(|&pos| {
                let s = order[pos];
                p_dry(rows[s]) <= config.max_run_dry_prob
                    && matches!(
                        &moves[s],
                        Move::StayOutSave { goal: g2, plan: p2 }
                            if g2 == goal && !p2.is_multi_phase_in(current_stint)
                    )
            })
            && !multiphase_clearly_beats(rows[m], rows[order[steady_pos]], config)
        {
            let steady = order.remove(steady_pos);
            order.insert(idx, steady);
            idx += 1;
            continue;
        }
        idx += 1;
    }

    // StayOut tie-break (before the conditional simplicity guard): when StayOut (or StayOutSave)
    // is legal and within the run-dry cap, promote it ahead of any BoxNow that fails
    // `box_clears_stay_out` while preserving the relative order among BoxNow moves.
    if let Some(stay_pos) = order.iter().position(|&m| moves[m].stays_out())
        && p_dry(rows[order[stay_pos]]) <= config.max_run_dry_prob
    {
        let stay_rows = rows[order[stay_pos]];
        let is_box = |idx: usize| matches!(moves[order[idx]], Move::BoxNow(_));
        let last_clearing = (0..stay_pos)
            .rev()
            .find(|&k| is_box(k) && box_clears_stay_out(rows[order[k]], stay_rows, config));
        let insert_at = match last_clearing {
            Some(k) => Some(k + 1),
            None => (0..stay_pos).find(|&k| is_box(k)),
        };
        if let Some(target) = insert_at
            && target < stay_pos
        {
            let stay_move = order.remove(stay_pos);
            order.insert(target, stay_move);
        }
    }

    let first = |f: fn(&Move) -> bool| order.iter().copied().find(|&m| f(&moves[m]));
    let anchors = [
        first(Move::stays_out),
        first(|m| matches!(m, Move::BoxNow(_))),
    ];
    let anchors = anchors.into_iter().flatten().collect::<Vec<_>>();
    let Some(last_anchor) = order.iter().rposition(|m| anchors.contains(m)) else {
        return (order, None);
    };
    let conditional = |m: usize| matches!(moves[m], Move::BoxOpposite { .. } | Move::Mirror { .. });
    let (mut ranked, mut held) = (Vec::with_capacity(order.len()), Vec::new());
    let mut demoted_at = None;
    for (at, &m) in order.iter().enumerate() {
        let splits = target_shares[m]
            .is_none_or(|share| (MIN_SPLIT_SHARE..=1.0 - MIN_SPLIT_SHARE).contains(&share));
        if at < last_anchor
            && conditional(m)
            && !(splits
                && anchors
                    .iter()
                    .all(|&u| clearly_beats(rows[m], rows[u], config)))
        {
            held.push(m);
            continue;
        }
        ranked.push(m);
        if at == last_anchor {
            if !held.is_empty() {
                demoted_at = Some(ranked.len());
            }
            ranked.append(&mut held);
        }
    }
    (ranked, demoted_at)
}

/// Each outcome's race time (s) at the race's common lap: the most crossings of the line every
/// outcome that didn't run dry made (every outcome's, when all ran dry). So two moves that
/// finish a lap apart in a timed race are timed over the same distance. One that ran dry counts
/// [`DRY_PENALTY_S`] behind the slowest that didn't there, or behind its own time there if later
fn common_lap_times(outcomes: &[RaceOutcome]) -> Vec<f64> {
    let crossings = |o: &RaceOutcome| o.our_crossings_s.len();
    let finished = outcomes.iter().filter(|o| !o.ran_dry);
    let common = (finished.clone().map(crossings).min())
        .or_else(|| outcomes.iter().map(crossings).min())
        .unwrap_or(0);
    let at = |o: &RaceOutcome| {
        common
            .checked_sub(1)
            .and_then(|k| o.our_crossings_s.get(k))
            .copied()
    };
    let slowest = finished.filter_map(at).fold(f64::NEG_INFINITY, f64::max);
    outcomes
        .iter()
        .map(|o| {
            let own = at(o).unwrap_or(f64::NEG_INFINITY);
            let time = if o.ran_dry {
                own.max(slowest) + DRY_PENALTY_S
            } else {
                own
            };
            // Without a car of ours there's no crossing to time
            if time.is_finite() { time } else { 0.0 }
        })
        .collect()
}

/// The leading move's (`order[0]`) paired lead over the best-ranked plain move that's a
/// different call: `None` when there's none
fn distinct_call_lead(moves: &[Move], order: &[usize], rows: &[&[RaceRow]]) -> Option<LeadDelta> {
    let top = *order.first()?;
    let plain = |m: &Move| matches!(m, Move::StayOut | Move::StayOutSave { .. } | Move::BoxNow(_));
    lead_over_best(order, rows, |m| {
        plain(&moves[m]) && !same_call(&moves[top], &moves[m])
    })
}

/// The leading move's (`order[0]`) paired lead over the best-ranked other move `is_alt` takes:
/// `None` when it takes none
fn lead_over_best(
    order: &[usize],
    rows: &[&[RaceRow]],
    is_alt: impl Fn(usize) -> bool,
) -> Option<LeadDelta> {
    let (&top, rest) = order.split_first()?;
    let alt = rest.iter().copied().find(|&m| is_alt(m))?;
    Some(lead(rows[top], rows[alt], |_| true))
}

/// The same call for `held_for`: the same kind of move, target, compound, tyres and repair,
/// whatever the fuel, as a short fill shrinks or a full tank becomes one to the flag
fn same_call(a: &Move, b: &Move) -> bool {
    let same = |a: &PitServiceChoice, b: &PitServiceChoice| {
        let tyres = a.tyres.iter().zip(&b.tyres).all(|pair| match pair {
            (None, None) => true,
            (Some(a), Some(b)) => {
                same_name(&a.compound, &b.compound) && a.used_tread_pct == b.used_tread_pct
            }
            _ => false,
        });
        tyres && a.repair_bodywork == b.repair_bodywork
    };
    match (a, b) {
        (Move::StayOut, Move::StayOut) => true,
        (Move::StayOutSave { goal: x, .. }, Move::StayOutSave { goal: y, .. }) => x == y,
        (Move::BoxNow(a), Move::BoxNow(b)) => {
            same(a, b) && a.post_stop_plan.is_some() == b.post_stop_plan.is_some()
        }
        (
            Move::BoxOpposite {
                target_vehicle_id: x,
                service: a,
            },
            Move::BoxOpposite {
                target_vehicle_id: y,
                service: b,
            },
        )
        | (
            Move::Mirror {
                target_vehicle_id: x,
                service: a,
            },
            Move::Mirror {
                target_vehicle_id: y,
                service: b,
            },
        ) => x == y && same(a, b),
        _ => false,
    }
}

/// Seconds from forecast time `t` to the forecast's next change between rain and dry, where two
/// points' stretches meet
fn forecast_change_s(forecast: &Forecast, t: f64) -> Option<f64> {
    let rainy = |chance: f64| chance >= RAINY_CHANCE;
    forecast.points.windows(2).find_map(|pair| {
        let at = (pair[0].fraction + pair[1].fraction) / 2.0 * forecast.length_s;
        let changes = rainy(pair[0].rain_chance) != rainy(pair[1].rain_chance);
        (changes && at > t).then_some(at - t)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            TyreInventory,
            calibration::{CarAhead, LapPool, LapRow},
            priors::StopModelParams,
            simulator::{
                CarSimState, RaceLength, fuel_for_laps, laps_of,
                tests::{
                    US, calibration, calibration_from, calibration_with, dry, dry_forecast, medium,
                    new_set, new_set_of, pool_lap, race, rain_forecast, rival, treaded, us, wet,
                },
            },
        },
        weather::{ForecastPoint, test_model::fitted},
    };

    fn session(root: RaceState, cal: FittedCalibration, forecast: Forecast) -> SearchSession {
        session_on(root, cal, forecast, vec![medium(), wet()])
    }

    fn session_on(
        root: RaceState,
        cal: FittedCalibration,
        forecast: Forecast,
        mountable: Vec<Compound>,
    ) -> SearchSession {
        SearchSession::new(
            root,
            Arc::new(cal),
            Arc::new(fitted()),
            forecast,
            mountable,
            None,
            SearchConfig::default(),
        )
    }

    /// A race's row for the ranking: class position `pos` (penalised when `dry`), and `time_s`
    fn row(pos: f64, time_s: f64, dry: bool) -> RaceRow {
        RaceRow {
            pos: if dry {
                6.0 + DNF_PENALTY_PLACES as f64
            } else {
                pos
            },
            time_s,
            dry,
            place: if dry { 6.0 } else { pos },
            total_time_s: time_s,
            ..RaceRow::default()
        }
    }

    /// Paired race noise, the same for every move on race `i`
    fn noise(i: usize) -> f64 {
        ((i * 7919) % 101) as f64 / 10.0
    }

    #[test]
    fn run_dry_safety_gate_rejects_40pct_gamble_on_six_car_grid() {
        let config = SearchConfig::default();
        let short_fill = Move::BoxNow(PitServiceChoice {
            fuel: FuelTarget::ShortFillLaps(3.0),
            ..new_set(medium())
        });
        let moves = [short_fill, Move::StayOut];
        // 6-car class: the gamble runs dry in 40% of races and is P2 otherwise (raw E[pos] 3.6);
        // the safe move never runs dry and is P4 (E[pos] 4.0)
        let gamble = (0..500)
            .map(|i| row(2.0, 3000.0 + noise(i), i % 5 < 2))
            .collect::<Vec<_>>();
        let safe = (0..500)
            .map(|i| row(4.0, 3010.0 + noise(i), false))
            .collect::<Vec<_>>();
        assert_eq!(
            rank(&moves, &[&gamble, &safe], &[None, None], &config),
            [1, 0]
        );
        let risky = Expected::of(&gamble);
        assert!(risky.p_dry > 0.30 && (risky.pos_mean - 3.6).abs() < 1e-9);

        // Under the cap the gamble's places count (1 dry race in 125, 0.8%)...
        let rare = (0..500)
            .map(|i| row(2.0, 3000.0 + noise(i), i % 125 == 0))
            .collect::<Vec<_>>();
        assert_eq!(
            rank(&moves, &[&rare, &safe], &[None, None], &config),
            [0, 1]
        );
        // ...and with every move over it, the lower chance leads
        let less = (0..500)
            .map(|i| row(5.0, 3000.0 + noise(i), i % 5 == 0))
            .collect::<Vec<_>>();
        assert_eq!(
            rank(&moves, &[&gamble, &less], &[None, None], &config),
            [1, 0]
        );
    }

    #[test]
    fn clean_air_tied_positions_fall_back_to_race_time_and_report_both_units() {
        let config = SearchConfig::default();
        let moves = [Move::StayOut, Move::BoxNow(new_set(medium()))];
        // Both P3 in every race; the stop is 4.2 s faster, give or take 0.3 s a race
        let stay = (0..400)
            .map(|i| row(3.0, 3000.0 + noise(i), false))
            .collect::<Vec<_>>();
        let boxed = (0..400)
            .map(|i| {
                row(
                    3.0,
                    3000.0 + noise(i) - 4.2 + 0.3 * (i % 3) as f64 - 0.3,
                    false,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rank(&moves, &[&stay, &boxed], &[None, None], &config),
            [1, 0]
        );
        let lead = lead(&boxed, &stay, |_| true);
        assert_eq!((lead.pos_mean, lead.pos_se), (0.0, 0.0));
        assert!(lead.time_s_mean > 3.5 && lead.time_s_mean < 4.5, "{lead:?}");
        assert!(lead.time_s_se < 0.05, "{lead:?}");

        // A place gained beyond the noise outranks 10 s lost
        let place = (0..400)
            .map(|i| row(if i % 3 == 0 { 2.0 } else { 3.0 }, 3010.0 + noise(i), false))
            .collect::<Vec<_>>();
        assert_eq!(
            rank(&moves, &[&place, &boxed], &[None, None], &config),
            [0, 1]
        );
        // One race in 400 isn't beyond it
        let fluke = (0..400)
            .map(|i| row(if i == 0 { 2.0 } else { 3.0 }, 3010.0 + noise(i), false))
            .collect::<Vec<_>>();
        assert_eq!(
            rank(&moves, &[&fluke, &boxed], &[None, None], &config),
            [1, 0]
        );
    }

    /// The car ahead in [`blocked_session`]
    const SLOW: i64 = 50;

    /// We run 0.8 s behind car [`SLOW`] on a track where passing hardly ever works, it about 1.5 s
    /// a lap slower, on lap 10 of `total`. Fuel for 8 laps: we stop whatever we do. It has as
    /// much, so a stop of its takes as long as ours, and stops at the end of each lap with
    /// `stop_chance` until it must
    fn blocked_session(stop_chance: f64, total: u32) -> SearchSession {
        // Laps of ours and the slow car's pin each one's pace in every parameter draw
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(LapRow {
                is_player: true,
                fuel_used_l: Some(2.5),
                ..pool_lap(US, lap, 92.5, None)
            });
            pool.push_lap(pool_lap(SLOW, lap, 94.0, None));
            let ahead = CarAhead {
                vehicle_id: SLOW,
                gap_s: 0.5,
                passed: false,
            };
            pool.push_lap(pool_lap(51, lap, 92.5, Some(ahead)));
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let ours = CarSimState {
            fuel: fuel_for_laps(8, 2.5),
            race_time_s: 1000.0,
            ..us(medium())
        };
        let slow = treaded(
            CarSimState {
                vehicle_id: SLOW,
                is_us: false,
                race_time_s: 999.2,
                ..ours.clone()
            },
            None,
        );
        let at = |draw: usize, car: &CarSimState| {
            let lap = LapConditions {
                compound: car.compound(),
                wetness: 0.0,
                tyre_age: car.tyres[0].laps,
                load: car.fuel,
                faster_passed_by: 0.0,
                slower_passed: 0.0,
                track_c: 25.0,
            };
            cal.lap_time_s(draw, car.vehicle_id, &lap)
        };
        let slower_s = (0..DRAWS).map(|draw| at(draw, &slow) - at(draw, &ours));
        let slower_s = slower_s.collect::<Vec<_>>();
        assert!(
            slower_s.iter().all(|s| (1.0..2.5).contains(s)),
            "{slower_s:?}"
        );
        let root = race(RaceLength::Laps { total }, dry(), vec![ours, slow]);
        let mut session = session(root, cal, dry_forecast());
        session.stop_model = Box::leak(Box::new(StopModelPrior {
            mean: StopModelParams {
                lambda: 0.0,
                phi: 0.0,
                kappa: 0.0,
                delta: 0.0,
                bias: (stop_chance / (1.0 - stop_chance)).ln(),
                use_fuel_only_timing: false,
            },
            sd: [0.0; 5],
        }));
        session
    }

    #[test]
    fn box_opposite_promotes_when_rival_ahead_splits_50_50_and_suppresses_at_2pct() {
        let conditional = |m: &Move| matches!(m, Move::BoxOpposite { .. } | Move::Mirror { .. });
        // A car that hardly ever stops keeps the plain moves ahead, over a long race too. At 7%
        // (under `MIN_SPLIT_SHARE`) the rare shared stop costs enough to clear the margin on its
        // own, so it's the target's stop share that keeps them ahead
        for (stop_chance, total, promoted) in [
            (0.5, 24, true),
            (0.02, 24, false),
            (0.02, 40, false),
            (0.07, 24, false),
        ] {
            let mut session = blocked_session(stop_chance, total);
            let moves = session.moves().to_vec();
            assert_eq!(moves.len(), 10, "{moves:?}");
            assert_eq!(moves.iter().filter(|m| conditional(m)).count(), 6);
            session.run_batch(256);
            let modelled = session.actual_rival_stop_probability(SLOW, 10).unwrap();
            assert!((modelled - stop_chance).abs() < 0.1, "{modelled}");
            // A lap on, it's the chance of the races that hadn't stopped it yet: the same
            let next = session.actual_rival_stop_probability(SLOW, 11).unwrap();
            assert!((next - stop_chance).abs() < 0.15, "{next}");
            assert_eq!(session.actual_rival_stop_probability(SLOW, 9), None);
            let snap = session.snapshot(WakeEvent::LapFinished, 0.0);
            let leader = &snap.plans[0];
            assert_eq!(leader.held_for, 1);
            let rows = session.rows();
            let at = |m: &Move| moves.iter().position(|x| x == m).unwrap();
            let summary = |m: &Move| {
                let lead = |other: &Move| lead(rows[at(m)], rows[at(other)], |_| true);
                let others = moves.iter().map(|o| (o, lead(o).time_s_mean));
                format!("{m:?}: {:?}", others.collect::<Vec<_>>())
            };
            if promoted {
                // 1) Box when the car ahead stays out, stay out when it stops: clear air either way
                let Move::BoxOpposite {
                    target_vehicle_id: SLOW,
                    service,
                } = &leader.r#move
                else {
                    panic!("{}", summary(&leader.r#move));
                };
                assert!(service.tyres.iter().flatten().all(|t| !t.compound.wet));
                for u in [Move::StayOut, Move::BoxNow(service.clone())] {
                    let gain = lead(rows[at(&leader.r#move)], rows[at(&u)], |_| true);
                    assert!(
                        gain.time_s_mean > 0.5 && gain.time_s_mean > gain.time_s_se,
                        "{u:?}: {gain:?}"
                    );
                }
                // Its lead hinges on that car's stop
                assert!(
                    leader
                        .hinges_on
                        .iter()
                        .any(|h| h.trigger == Trigger::RivalAheadStops { vehicle_id: SLOW }),
                    "{:?}",
                    leader.hinges_on
                );
            } else {
                // 2) The car ahead hardly ever stops now: the plain moves lead
                assert!(modelled < MIN_SPLIT_SHARE);
                assert!(!conditional(&leader.r#move), "{}", summary(&leader.r#move));
                if stop_chance > 0.05 {
                    let config = SearchConfig::default();
                    let kept = PitServiceChoice::keep(FuelTarget::ToFlag);
                    let opposite = Move::BoxOpposite {
                        target_vehicle_id: SLOW,
                        service: kept.clone(),
                    };
                    let c = rows[at(&opposite)];
                    for u in [Move::StayOut, Move::BoxNow(kept)] {
                        let margin = clearly_beats(c, rows[at(&u)], &config);
                        assert!(margin, "{}", summary(&opposite));
                    }
                }
            }
            // Staying out and the best box now are always published
            assert!(snap.plans.iter().any(|p| p.r#move == Move::StayOut));
            assert!(
                snap.plans
                    .iter()
                    .any(|p| matches!(p.r#move, Move::BoxNow(_)))
            );
        }

        // The guard on its own: a conditional move a hair ahead of both plain ones drops below
        // them, one well ahead stays
        let config = SearchConfig::default();
        let service = new_set(medium());
        let moves = [
            Move::StayOut,
            Move::BoxNow(service.clone()),
            Move::BoxOpposite {
                target_vehicle_id: 2,
                service,
            },
        ];
        let at = |gain: f64| {
            (0..300)
                .map(|i| row(3.0, 3000.0 + noise(i) - gain, false))
                .collect::<Vec<_>>()
        };
        // `boxed` is only 0.1 s ahead of `stay`, so the 0.5 s StayOut tie-break keeps `stay`
        // ahead of `boxed`; the conditional guard still drops `BoxOpposite` below both when its
        // gain or split share is too small and promotes it above both at +1.0 s with 50% split.
        let (stay, boxed) = (at(0.0), at(0.1));
        let split = [None, None, Some(0.5)];
        assert_eq!(
            rank(&moves, &[&stay, &boxed, &at(0.3)], &split, &config),
            [0, 1, 2]
        );
        assert_eq!(
            rank(&moves, &[&stay, &boxed, &at(1.0)], &split, &config),
            [2, 0, 1]
        );
        // Nor one well ahead whose target hardly ever stops (or always does)
        for share in [0.05, 0.95] {
            let shares = [None, None, Some(share)];
            let order = rank(&moves, &[&stay, &boxed, &at(1.0)], &shares, &config);
            assert_eq!(order, [0, 1, 2]);
        }

        // 3) A car behind us is no target until its stop is requested, and then only within a
        // pit loss; nor is the car ahead beyond the reaction gap
        let cal = calibration(1.0);
        let lane_loss_s = cal.pit_costs.lane_loss_s;
        let ours = CarSimState {
            race_time_s: 1000.0,
            ..us(medium())
        };
        let car = |id: i64, race_time_s: f64, pit_requested: bool| CarSimState {
            vehicle_id: id,
            race_time_s,
            pit_requested,
            ..rival(medium())
        };
        let targets = |cars: Vec<CarSimState>| {
            let mut all = vec![ours.clone()];
            all.extend(cars);
            let root = race(RaceLength::Laps { total: 30 }, dry(), all);
            let session = session(root, calibration(1.0), dry_forecast());
            let mut ids = session
                .moves()
                .iter()
                .filter_map(|m| match m {
                    Move::BoxOpposite {
                        target_vehicle_id, ..
                    }
                    | Move::Mirror {
                        target_vehicle_id, ..
                    } => Some(*target_vehicle_id),
                    _ => None,
                })
                .collect::<Vec<_>>();
            ids.dedup();
            ids
        };
        assert!(targets(vec![car(3, 1001.0, false)]).is_empty());
        assert_eq!(targets(vec![car(3, 1001.0, true)]), [3]);
        assert!(targets(vec![car(3, 1000.0 + lane_loss_s + 5.0, true)]).is_empty());
        assert!(targets(vec![car(2, 1000.0 - 6.0, false)]).is_empty());
        assert_eq!(
            targets(vec![car(2, 999.0, false), car(3, 1001.0, true)]),
            [2, 3]
        );

        // 4) In a pit wave only the car ahead and the closest requested stops are targets,
        // equal gaps going to the lower id
        let wave = || {
            (10..22)
                .rev()
                .map(|id| car(id, 1000.0 + (id / 2) as f64, true))
        };
        assert_eq!(targets(wave().collect()), [10, 11]);
        let ahead = car(2, 999.0, false);
        assert_eq!(targets(wave().chain([ahead.clone()]).collect()), [2, 10]);
        let moves = |cars: Vec<CarSimState>| {
            let mut all = vec![ours.clone()];
            all.extend(cars);
            let root = race(RaceLength::Laps { total: 30 }, dry(), all);
            let session = session(root, calibration(1.0), dry_forecast());
            session.moves().len()
        };
        assert_eq!(
            moves(wave().chain([ahead.clone()]).collect()),
            moves(vec![ahead, car(10, 1005.0, true)])
        );
    }

    /// Us alone with fuel for `fuel_laps`, `laps_left` to the flag after this lap
    fn alone(fuel_laps: usize, laps_left: u32) -> RaceState {
        let ours = CarSimState {
            fuel: fuel_for_laps(fuel_laps, 2.5),
            race_time_s: 1000.0,
            ..us(medium())
        };
        let total = ours.laps + laps_left;
        race(RaceLength::Laps { total }, dry(), vec![ours])
    }

    fn fuels(moves: &[Move]) -> Vec<FuelTarget> {
        let mut fuels = Vec::new();
        for m in moves {
            if let Move::BoxNow(service) = m
                && !fuels.contains(&service.fuel)
            {
                fuels.push(service.fuel.clone());
            }
        }
        fuels
    }

    #[test]
    fn short_fill_root_moves_appear_only_when_two_plus_stops_remain_and_tire_flat_disqualifies_stay_out()
     {
        // 1) One stop to go: a fill to the flag, or full when the tank won't hold it
        let one = session(alone(20, 25), calibration(1.0), dry_forecast());
        assert_eq!(fuels(one.moves()), [FuelTarget::ToFlag]);
        let one = session(alone(20, 40), calibration(1.0), dry_forecast());
        assert_eq!(fuels(one.moves()), [FuelTarget::Full]);
        // With fuel to the flag, keeping the set stops for nothing
        let none = session(alone(30, 25), calibration(1.0), dry_forecast());
        assert_eq!(none.moves().len(), 3, "{:?}", none.moves());

        // 2) Three stops to go: full, half a tank, and to the forecast's rain at 2700 s
        let mut rain_at_half = dry_forecast();
        for point in &mut rain_at_half.points[2..] {
            *point = ForecastPoint {
                rain_chance: 1.0,
                sky: 10,
                ..point.clone()
            };
        }
        let three = session(alone(5, 70), calibration(1.0), rain_at_half.clone());
        let fills = fuels(three.moves());
        let half = (laps_of(75.0, 2.5) / 2) as f64;
        assert_eq!(
            fills[..2],
            [FuelTarget::Full, FuelTarget::ShortFillLaps(half)]
        );
        let FuelTarget::ShortFillLaps(to_rain) = fills[2] else {
            panic!("{fills:?}");
        };
        let laps = (2700.0 - 600.0) / three.ref_lap_s;
        assert_eq!(to_rain, laps.ceil(), "{fills:?}");
        // Four compounds and a car ahead: still about 20 moves
        let mut cars = alone(5, 70).cars;
        cars.push(CarSimState {
            vehicle_id: 2,
            race_time_s: 998.0,
            ..rival(medium())
        });
        let root = race(RaceLength::Laps { total: 80 }, dry(), cars);
        let compounds = ["Soft", "Medium", "Hard", "Wet"].map(Compound::from_name);
        let many = session_on(root, calibration(1.0), rain_at_half, compounds.to_vec());
        assert_eq!(many.moves().len(), 1 + 5 * 3 + 6, "{:?}", many.moves());

        // 3) A flat: no staying out, nor keeping the set, nor a move that may stay out
        let mut flat = alone(10, 12);
        for tyre in &mut flat.cars[0].tyres {
            tyre.flat = true;
        }
        let mut flat = session(flat, calibration(1.0), dry_forecast());
        assert!(
            flat.moves()
                .iter()
                .all(|m| matches!(m, Move::BoxNow(service) if service.corners_changed() == 4)),
            "{:?}",
            flat.moves()
        );
        flat.run_batch(8);
        let snap = flat.snapshot(WakeEvent::Damage, 12.5);
        assert_eq!((snap.races_simulated, snap.at_s), (8, 12.5));
        assert!(!snap.plans.is_empty());
        assert!(snap.plans.iter().all(|p| p.r#move != Move::StayOut));
        // Without one, staying out leads a race it has the fuel to finish, the best box now
        // still published
        let mut fine = session(alone(30, 12), calibration(1.0), dry_forecast());
        fine.run_batch(8);
        let snap = fine.snapshot(WakeEvent::LapFinished, 0.0);
        assert_eq!(snap.plans[0].r#move, Move::StayOut);
        assert!(
            snap.plans
                .iter()
                .any(|p| matches!(p.r#move, Move::BoxNow(_)))
        );
    }

    /// Our set at 20 laps, treads FL FR RL RR 55 80 60 65, 10 laps of fuel and 20 to go, with
    /// `inventory`
    fn worn_root(inventory: TyreInventory) -> RaceState {
        let mut root = alone(10, 20);
        for (tyre, tread) in root.cars[0].tyres.iter_mut().zip([55.0, 80.0, 60.0, 65.0]) {
            tyre.laps = 20.0;
            tyre.tread_pct = Some(tread);
        }
        root.inventory = inventory;
        root
    }

    fn used(compound: Compound, tread: f64) -> TyreFit {
        TyreFit {
            compound,
            used_tread_pct: Some(tread),
        }
    }

    fn hard() -> Compound {
        Compound::from_name("Hard")
    }

    /// The root's stops now that are neither a matched new set nor keep the set
    fn mixed(moves: &[Move]) -> Vec<&PitServiceChoice> {
        moves
            .iter()
            .filter_map(|m| match m {
                Move::BoxNow(service)
                    if service.corners_changed() > 0 && new_set_of(service).is_none() =>
                {
                    Some(service)
                }
                _ => None,
            })
            .collect()
    }

    fn new_dry(service: &PitServiceChoice) -> usize {
        service
            .tyres
            .iter()
            .flatten()
            .filter(|t| t.used_tread_pct.is_none() && !t.compound.wet)
            .count()
    }

    #[test]
    fn two_new_tyres_left_put_mixed_plans_at_the_root() {
        let inventory = TyreInventory {
            new_dry_left: Some(2),
            used: [vec![], vec![], vec![], vec![used(medium(), 89.0)]],
            per_corner: true,
            one_compound: false,
        };
        let session = session(worn_root(inventory), calibration(1.0), dry_forecast());
        let moves = session.moves();
        assert!(
            !moves
                .iter()
                .any(|m| matches!(m, Move::BoxNow(s) if new_set_of(s) == Some(&medium()))),
            "{moves:?}"
        );
        let mixed = mixed(moves);
        assert!((1..=MAX_MIXED_PLANS).contains(&mixed.len()), "{moves:?}");
        assert!(mixed.iter().all(|s| new_dry(s) <= 2), "{mixed:?}");
        assert_ne!(
            mixed[0].corners_changed(),
            mixed.get(1).map_or(0, |s| s.corners_changed())
        );
    }

    #[test]
    fn iracing_mixed_plans_fit_one_compound() {
        let inventory = TyreInventory {
            new_dry_left: Some(2),
            used: [vec![], vec![], vec![], vec![used(medium(), 89.0)]],
            per_corner: true,
            one_compound: true,
        };
        let compounds = vec![hard(), medium(), wet()];
        let session = session_on(
            worn_root(inventory),
            calibration_with(1.0, &compounds),
            dry_forecast(),
            compounds,
        );
        let mixed = mixed(session.moves());
        assert!(!mixed.is_empty(), "{:?}", session.moves());
        for service in mixed {
            let fitted: Vec<_> = service.tyres.iter().flatten().collect();
            assert!(
                fitted.iter().all(|t| t.compound == fitted[0].compound),
                "{service:?}"
            );
            assert!(
                fitted.iter().all(|t| t.used_tread_pct.is_none()),
                "{service:?}"
            );
        }
    }

    #[test]
    fn custom_plan_scores_against_exact_current_batch_seeds() {
        // Rain on the way, two rivals close by with a few laps of fuel
        let mut cars = vec![us(medium())];
        for (id, gap) in [(2, -2.0), (3, 3.0)] {
            cars.push(CarSimState {
                vehicle_id: id,
                fuel: fuel_for_laps(4, 2.5),
                race_time_s: 1200.0 + gap,
                ..rival(medium())
            });
        }
        let root = race(RaceLength::Laps { total: 22 }, dry(), cars);
        let mut session = session(root, calibration(1.0), rain_forecast());
        session.run_batch(12);
        session.run_batch(12);
        assert_eq!(session.races_done(), 24);

        // Stay out 2 laps, then box for Wets
        let wets = new_set(wet());
        let later = CustomPlan::StopOnLap {
            lap: session.our_laps + 2,
            service: wets.clone(),
        };
        let scored = session.score_custom_plan(&later).unwrap();
        assert_eq!(scored, session.score_custom_plan(&later).unwrap());
        assert_eq!(scored.expected.races, 24);
        let (leader, delta) = scored.vs_leader.clone().unwrap();
        assert!(delta.time_s_mean.is_finite() && delta.time_s_se.is_finite());
        // The leading move replays its own races exactly...
        let replay = session
            .score_custom_plan(&CustomPlan::Move(leader.clone()))
            .unwrap();
        let (_, same) = replay.vs_leader.unwrap();
        assert_eq!((same.pos_mean, same.pos_se), (0.0, 0.0));
        assert_eq!((same.time_s_mean, same.time_s_se), (0.0, 0.0));
        // ...and boxing on this lap is the `box now` move's races
        let now = session
            .score_custom_plan(&CustomPlan::StopOnLap {
                lap: session.our_laps,
                service: wets.clone(),
            })
            .unwrap();
        let m = session
            .moves()
            .iter()
            .position(|m| *m == Move::BoxNow(wets.clone()))
            .unwrap();
        assert_eq!(now.expected, Expected::of(&session.records[m].rows));

        // Every rival's next stop under the leading move is published
        let snap = session.snapshot(WakeEvent::LapFinished, 0.0);
        assert_eq!(snap.plans[0].r#move, leader);
        let ids = snap.rivals.iter().map(|r| r.vehicle_id).collect::<Vec<_>>();
        assert_eq!(ids, [2, 3]);
        for rival in &snap.rivals {
            let stop = rival.next_stop.as_ref().unwrap();
            assert!(stop.lap_p10 <= stop.lap_median && stop.lap_median <= stop.lap_p90);
            assert!(stop.lap_median >= 10 && stop.lap_median <= 14, "{stop:?}");
        }

        // A query replays at most the config's cap of races, the first ones, the leader
        // alongside on the same races
        session.config.max_query_races = 8;
        let capped = session.score_custom_plan(&later).unwrap();
        assert_eq!(capped.expected.races, 8);
        let replay = session
            .score_custom_plan(&CustomPlan::Move(leader.clone()))
            .unwrap();
        assert_eq!(replay.expected.races, 8);
        let (_, same) = replay.vs_leader.unwrap();
        assert_eq!((same.pos_mean, same.time_s_mean), (0.0, 0.0));
        let first = Expected::of(&session.records[m].rows[..8]);
        let now = session
            .score_custom_plan(&CustomPlan::StopOnLap {
                lap: session.our_laps,
                service: wets,
            })
            .unwrap();
        assert_eq!(now.expected, first);
    }

    /// Our outcome crossing the line at `crossings_s`, the first the root lap's end
    fn outcome(crossings_s: &[f64], ran_dry: bool) -> RaceOutcome {
        RaceOutcome {
            class_position: 1,
            class_size: 2,
            laps_completed: crossings_s.len() as u32,
            total_time_s: *crossings_s.last().unwrap(),
            our_crossings_s: crossings_s.to_vec(),
            ran_dry,
            ran_out_of_tyres: false,
            reached_flag: !ran_dry,
            rival_first_stops: Vec::new(),
            our_root_boxed: false,
            our_later_stops: Vec::new(),
            rain_reached_level2_by_lap: None,
            rival_ahead_pitted_lap1: false,
            outlap_slower_passed: 0,
            outlap_blocked_laps: 0,
        }
    }

    #[test]
    fn moves_are_timed_at_their_common_lap_whatever_the_reference_lap() {
        // Review: in a timed race A crosses the line 0.6 s before B and so runs a lap more; B
        // finishes a lap fewer. Crediting each lap a reference lap made B win whenever our real
        // lap ran 0.6 s or more over it (a reference taken on a wet lap of a drying track, say)
        let a = outcome(&[1000.0, 1100.0, 1199.7, 1299.0], false);
        let b = outcome(&[1000.0, 1100.0, 1200.3], false);
        // One that runs dry counts the penalty behind the slowest that didn't, short of the
        // common lap or fast up to it
        let short = outcome(&[1000.0, 1095.0], true);
        let fast = outcome(&[1000.0, 1090.0, 1180.0], true);
        let times = common_lap_times(&[a, b, short, fast]);
        assert_eq!(times[..2], [1199.7, 1200.3]);
        assert_eq!(times[2..], [1200.3 + DRY_PENALTY_S, 1200.3 + DRY_PENALTY_S]);
        // Every one dry: each at the common lap, the penalty on all
        let times = common_lap_times(&[
            outcome(&[1000.0, 1100.0, 1210.0], true),
            outcome(&[1000.0, 1105.0], true),
        ]);
        assert_eq!(times, [1100.0 + DRY_PENALTY_S, 1105.0 + DRY_PENALTY_S]);

        let config = SearchConfig::default();
        let moves = [Move::StayOut, Move::BoxNow(new_set(medium()))];
        let rows = |time_s: f64| {
            (0..100)
                .map(|i| row(3.0, time_s + noise(i), false))
                .collect::<Vec<_>>()
        };
        let (a, b) = (rows(1199.7), rows(1200.3));
        assert_eq!(rank(&moves, &[&b, &a], &[None, None], &config), [1, 0]);
    }

    #[test]
    fn pairwise_common_lap_ignores_unrelated_slow_move_finishing_a_lap_down() {
        // StayOutSave finishes 4 laps at 1299s. StayOut is 8s faster up to lap 3 (1192s vs 1200s)
        // but takes a last-lap splash stop and finishes lap 4 at 1327s (+28s behind StayOutSave).
        // An unrelated BoxNow finishes a lap down (3 crossings, 1245s). Root-wide common_lap_times
        // truncates all three to lap 3 (crediting StayOut with +8s), whereas pairwise timing in
        // `lead` compares StayOutSave and StayOut at their own common lap 4 (+28s for StayOutSave).
        let save = outcome(&[1000.0, 1100.0, 1200.0, 1299.0], false);
        let stay = outcome(&[1000.0, 1096.0, 1192.0, 1327.0], false);
        let box_now = outcome(&[1000.0, 1145.0, 1245.0], false);
        let dry_move = outcome(&[1000.0, 1090.0], true);
        let outcomes = [save, stay, box_now, dry_move];
        let times = common_lap_times(&outcomes);
        let sess = session(alone(20, 4), calibration(1.0), dry_forecast());
        let rows: Vec<RaceRow> = outcomes
            .iter()
            .zip(times)
            .map(|(o, t)| sess.row_of(o, t))
            .collect();
        let save_rows = [rows[0], rows[0]];
        let stay_rows = [rows[1], rows[1]];
        let dry_rows = [rows[3], rows[3]];

        let save_vs_stay = lead(&save_rows, &stay_rows, |_| true);
        assert!(
            (save_vs_stay.time_s_mean - 28.0).abs() < 1e-9,
            "expected StayOutSave to lead StayOut by +28s at lap 4, got {save_vs_stay:?}"
        );
        let stay_vs_save = lead(&stay_rows, &save_rows, |_| true);
        assert!(
            (stay_vs_save.time_s_mean + 28.0).abs() < 1e-9,
            "pairwise time diff must be antisymmetric, got {stay_vs_save:?}"
        );
        let save_vs_dry = lead(&save_rows, &dry_rows, |_| true);
        assert!(
            (save_vs_dry.time_s_mean - DRY_PENALTY_S).abs() < 1e-9,
            "expected dry move penalty +{DRY_PENALTY_S}s, got {save_vs_dry:?}"
        );
        let dry_vs_save = lead(&dry_rows, &save_rows, |_| true);
        assert!(
            (dry_vs_save.time_s_mean + DRY_PENALTY_S).abs() < 1e-9,
            "dry move penalty must be antisymmetric, got {dry_vs_save:?}"
        );
    }

    #[test]
    fn an_owed_compound_change_is_never_dodged_at_the_root() {
        // Review: with the change owed and a lap to go, staying out led and finished without it,
        // and a new set of the same compound was offered as the change
        let mut last = alone(30, 1);
        last.cars[0].must_change_off = std::array::from_fn(|_| Some(medium()));
        let last = session(last, calibration(1.0), dry_forecast());
        assert_eq!(
            last.moves(),
            [Move::BoxNow(PitServiceChoice {
                fuel: FuelTarget::ToFlag,
                ..new_set(wet())
            })]
        );
        // With laps to go, staying out (and the moves that may) stay legal, but neither keeping
        // the set nor a new one of the same compound counts as the change
        let mut ahead = alone(10, 20).cars;
        ahead[0].must_change_off = std::array::from_fn(|_| Some(medium()));
        ahead.push(CarSimState {
            vehicle_id: 2,
            race_time_s: 998.0,
            ..rival(medium())
        });
        let early = session(
            race(RaceLength::Laps { total: 30 }, dry(), ahead),
            calibration(1.0),
            dry_forecast(),
        );
        assert!(early.moves().contains(&Move::StayOut));
        let services = early.moves().iter().filter_map(|m| match m {
            Move::BoxNow(service)
            | Move::BoxOpposite { service, .. }
            | Move::Mirror { service, .. } => Some(service),
            Move::StayOut | Move::StayOutSave { .. } => None,
        });
        let services = services.collect::<Vec<_>>();
        assert!(!services.is_empty());
        assert!(
            services.iter().all(|s| new_set_of(s) == Some(&wet())),
            "{services:?}"
        );
        // Not owed when the only other compound can't be fitted
        let mut stuck = alone(30, 1);
        stuck.cars[0].must_change_off = std::array::from_fn(|_| Some(medium()));
        let stuck = session_on(stuck, calibration(1.0), dry_forecast(), vec![medium()]);
        assert!(stuck.moves().contains(&Move::StayOut));
    }

    /// Rows `time_s` seconds off a shared race time, with the same noise on every move
    fn timed(time_s: f64) -> Vec<RaceRow> {
        (0..200)
            .map(|i| row(3.0, 3000.0 + time_s + noise(i), false))
            .collect()
    }

    #[test]
    fn distinct_call_lead_skips_demoted_conditional_moves() {
        let moves = [
            Move::StayOut,
            Move::BoxOpposite {
                target_vehicle_id: 7,
                service: new_set(medium()),
            },
            Move::BoxNow(new_set(medium())),
        ];
        // The conditional move, held below staying out, is faster: the lead over it is negative
        let rows = [timed(0.0), timed(-3.0), timed(5.0)];
        let rows = rows.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let lead = distinct_call_lead(&moves, &[0, 1, 2], &rows).unwrap();
        assert!((lead.time_s_mean - 5.0).abs() < 1e-9, "{lead:?}");
    }

    #[test]
    fn a_leading_save_has_its_lead_over_plain_staying_out_past_other_saves() {
        let mut session = session(alone(30, 12), calibration(1.0), dry_forecast());
        session.orders.accept_save_plan = true;
        let save = |goal| Move::StayOutSave {
            goal,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        session.moves = vec![
            save(SaveGoal::CutStopAcrossRace),
            save(SaveGoal::BridgeToEvent),
            Move::StayOut,
        ];
        session.records = [0.0, 1.0, 6.0]
            .map(|time_s| MoveRecord {
                rows: timed(time_s),
                ..MoveRecord::default()
            })
            .into();
        session.races_done = 200;
        let snap = session.snapshot(WakeEvent::LapFinished, 0.0);
        assert_eq!(snap.plans[0].r#move, session.moves[0]);
        let lead = snap.plans[0].lead_over_stay_out.unwrap();
        assert!((lead.time_s_mean - 6.0).abs() < 1e-9, "{lead:?}");
    }

    #[test]
    fn a_leading_stop_has_its_lead_over_staying_out_and_over_the_other_kind_of_tyre() {
        // `moves` ranked in order, each `timed` seconds behind the first, then snapshot
        let snapshot = |moves: Vec<Move>, times: &[f64]| {
            let mut session = session(alone(30, 12), calibration(1.0), dry_forecast());
            session.records = times
                .iter()
                .map(|&time_s| MoveRecord {
                    rows: timed(time_s),
                    ..MoveRecord::default()
                })
                .collect();
            session.moves = moves;
            session.races_done = 200;
            session.snapshot(WakeEvent::LapFinished, 0.0)
        };
        let time = |lead: Option<LeadDelta>| lead.map(|lead| lead.time_s_mean.round());
        let slicks = || Move::BoxNow(new_set(medium()));
        // Our own slicks, kept
        let keep = || Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag));
        let wets = || Move::BoxNow(new_set(wet()));

        // We must stop: keeping our slicks is the same kind of tyre, the wets aren't
        let forced = snapshot(vec![slicks(), keep(), wets()], &[0.0, 1.0, 60.0]);
        let top = &forced.plans[0];
        assert_eq!(top.r#move, slicks());
        assert_eq!(top.leaves_on_wets, Some(false));
        assert_eq!(time(top.lead_over_distinct_call), Some(1.0));
        assert_eq!(top.lead_over_stay_out, None);
        assert_eq!(time(top.lead_over_other_kind), Some(60.0));
        let wet_leads = snapshot(vec![wets(), keep()], &[0.0, 5.0]);
        assert_eq!(wet_leads.plans[0].leaves_on_wets, Some(true));
        assert_eq!(time(wet_leads.plans[0].lead_over_other_kind), Some(5.0));

        // Staying out is legal, past the close tyres
        let free = snapshot(vec![slicks(), keep(), Move::StayOut], &[0.0, 1.0, 9.0]);
        let top = &free.plans[0];
        assert_eq!(top.leaves_on_wets, Some(false));
        assert_eq!(time(top.lead_over_stay_out), Some(9.0));
        assert!(!top.stay_out_over_dry_cap);
        assert_eq!(top.lead_over_other_kind, None);
        assert!(
            free.plans[1..]
                .iter()
                .all(|p| p.lead_over_stay_out.is_none()
                    && p.leaves_on_wets.is_none()
                    && !p.stay_out_over_dry_cap)
        );

        // Staying out is legal but disqualified by the run-dry cap while boxing is within it
        let mut dry_session = session(alone(30, 12), calibration(1.0), dry_forecast());
        let dry_rows = |time_s: f64, dry: usize| -> Vec<RaceRow> {
            (0..200)
                .map(|i| row(3.0, 3000.0 + time_s, i < dry))
                .collect()
        };
        dry_session.moves = vec![Move::StayOut, slicks()];
        dry_session.records = vec![
            MoveRecord {
                rows: dry_rows(0.0, 6), // 3.0% > 1.5% cap
                ..MoveRecord::default()
            },
            MoveRecord {
                rows: dry_rows(40.0, 0),
                ..MoveRecord::default()
            },
        ];
        dry_session.races_done = 200;
        let gated = dry_session.snapshot(WakeEvent::LapFinished, 0.0);
        assert_eq!(gated.plans[0].r#move, slicks());
        assert!(gated.plans[0].lead_over_stay_out.is_some());
        assert!(gated.plans[0].stay_out_over_dry_cap);
        assert!(!gated.plans[1].stay_out_over_dry_cap);

        // Staying out leads: neither says anything
        let staying = snapshot(vec![Move::StayOut, wets()], &[0.0, 9.0]);
        let top = &staying.plans[0];
        assert_eq!(
            (
                top.leaves_on_wets,
                top.lead_over_stay_out,
                top.lead_over_other_kind
            ),
            (None, None, None)
        );
    }

    #[test]
    fn stay_out_not_promoted_when_over_run_dry_cap_and_handles_multiple_box_moves() {
        let config = SearchConfig::default();

        // StayOut over run-dry cap -> BoxNow stays #1 even with 0.0 s time lead
        let moves_dry = [Move::StayOut, Move::BoxNow(new_set(medium()))];
        let stay_dry: Vec<RaceRow> = (0..64).map(|i| row(3.0, 3000.0, i < 4)).collect();
        let box_safe: Vec<RaceRow> = (0..64).map(|_| row(3.0, 3000.0, false)).collect();
        assert_eq!(
            rank(&moves_dry, &[&stay_dry, &box_safe], &[None, None], &config),
            [1, 0]
        );

        // BoxNow(A) clears +0.8 s, BoxNow(B) only +0.2 s -> [BoxNow(A), StayOut, BoxNow(B)]
        let box_a = Move::BoxNow(new_set(medium()));
        let box_b = Move::BoxNow(new_set(wet()));
        let moves = [box_a, box_b, Move::StayOut];
        let rows_a: Vec<RaceRow> = (0..64).map(|_| row(3.0, 3000.0, false)).collect();
        let rows_b: Vec<RaceRow> = (0..64).map(|_| row(3.0, 3000.6, false)).collect();
        let rows_stay: Vec<RaceRow> = (0..64).map(|_| row(3.0, 3000.8, false)).collect();
        assert_eq!(
            rank(
                &moves,
                &[&rows_a, &rows_b, &rows_stay],
                &[None, None, None],
                &config
            ),
            [0, 2, 1]
        );

        // Non-transitive triple where BoxNow(A) beats BoxNow(B) on position, BoxNow(B) clears
        // StayOut by +0.6 s while BoxNow(A) only beats StayOut by +0.4 s: StayOut lands
        // immediately after lowest-ranked clearing BoxNow (BoxNow(B)), keeping [A, B, StayOut].
        let rows_a_cycle: Vec<RaceRow> = (0..64)
            .map(|i| {
                // Pos = 2.0 on first 48, 6.0 on last 16 (mean 3.0); time mean 3000.0
                if i < 48 {
                    row(2.0, 3000.0, false)
                } else {
                    row(6.0, 3000.0, false)
                }
            })
            .collect();
        let rows_b_cycle: Vec<RaceRow> = (0..64)
            .map(|i| {
                // Pos = 2.2 on first 48, 6.2 on last 16 (mean 3.2, loses to A with SE=0); time mean 2999.8
                if i < 48 {
                    row(2.2, 2999.8, false)
                } else {
                    row(6.2, 2999.8, false)
                }
            })
            .collect();
        let rows_s_cycle: Vec<RaceRow> = (0..64)
            .map(|i| {
                // Pos = 4.0 on first 32, 2.0 on last 32 (mean 3.0, high SE vs A & B so pos ties); time 3000.4
                if i < 32 {
                    row(4.0, 3000.4, false)
                } else {
                    row(2.0, 3000.4, false)
                }
            })
            .collect();
        // A beats B (pos_mean=+0.2, se=0), A leads S by +0.4 s (does not clear 0.5 s),
        // B leads S by +0.6 s (clears 0.5 s) -> order stays [A, B, S]
        assert_eq!(
            rank(
                &moves,
                &[&rows_a_cycle, &rows_b_cycle, &rows_s_cycle],
                &[None, None, None],
                &config
            ),
            [0, 1, 2]
        );
    }

    #[test]
    fn search_session_with_other_classes_propagates_to_run_batch_snapshot_and_custom_plan() {
        use super::super::calibration::{CarNow, FitContext, LapPool, SessionId};
        use super::super::simulator::{OtherClassModel, tests::pool_lap};

        let make_cal = |class: &str, lap_s: f64, slow_pen: f64| {
            let mut pool = LapPool::new();
            for l in 2..=12 {
                let mut r = pool_lap(1, l, lap_s, None);
                r.class = class.into();
                r.is_player = class == "LMP2";
                pool.push_lap(r);
            }
            if slow_pen > 0.0 {
                for l in 13..=24 {
                    let mut r = pool_lap(1, l, lap_s + 2.0 * slow_pen, None);
                    r.class = class.into();
                    r.is_player = class == "LMP2";
                    r.slower_passed = 2;
                    pool.push_lap(r);
                }
            }
            let ctx = FitContext {
                session: SessionId {
                    session_type: "race".into(),
                    number: 1,
                },
                track: "Imola".into(),
                class: class.into(),
                game_build: None,
                cars: vec![CarNow {
                    vehicle_id: 1,
                    is_player: class == "LMP2",
                    class: class.into(),
                    car_model: Some("Car".into()),
                    laps_completed: 10,
                    tank_capacity_l: Some(75.0),
                    energy_left_pct: None,
                    in_garage: false,
                    finish_status: None,
                }],
                compounds: vec![medium(), wet()],
                estimated_lap_time_s: Some(lap_s),
                track_temp_c: Some(25.0),
                air_temp_c: None,
                tire_warmers: None,
                game_use_per_lap: (class == "LMP2").then_some(2.5),
                fuel_use_multiplier: Some(1.0),
                tyre_wear_multiplier: Some(1.0),
                min_stop_s: None,
                live_damage: None,
            };
            let mut rng = KeyedRng::new(3, 0, 0, RngPurpose::ParamDraw);
            Arc::new(pool.fit(&ctx, ShippedPriors::shipped(), &mut rng))
        };

        let lmp2_cal = make_cal("LMP2", 94.0, 0.5);
        let gt3_cal = make_cal("GT3", 110.0, 0.0);
        let ours = CarSimState {
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(10, 2.5),
            ..us(medium())
        };
        let root = race(
            RaceLength::Timed {
                time_left_s: 600.0,
                extra_lap: false,
            },
            dry(),
            vec![ours],
        );
        let gt3_cars: Vec<CarSimState> = (0..6)
            .map(|k| CarSimState {
                vehicle_id: 200 + k,
                laps: 9,
                race_time_s: 1152.0 + 2.0 * k as f64,
                fuel: fuel_for_laps(12, 2.0),
                burn_per_lap: 2.0,
                ..rival(medium())
            })
            .collect();
        let gt3_model = OtherClassModel {
            class: "GT3".into(),
            root: race(
                RaceLength::Timed {
                    time_left_s: 600.0,
                    extra_lap: false,
                },
                dry(),
                gt3_cars,
            ),
            cal: gt3_cal,
            compounds: vec![medium(), wet()],
        };

        let mut sess = SearchSession::new(
            root,
            lmp2_cal,
            Arc::new(fitted()),
            dry_forecast(),
            vec![medium(), wet()],
            None,
            SearchConfig::default(),
        )
        .with_other_classes(vec![gt3_model]);
        sess.run_batch(16);
        let snap = sess.snapshot(WakeEvent::LapFinished, 1000.0);

        // StayOut never has outlap_traffic; best BoxNow does with >= 1.0 slower passed
        let stay_plan = snap
            .plans
            .iter()
            .find(|p| p.r#move == Move::StayOut)
            .expect("StayOut published");
        assert!(stay_plan.outlap_traffic.is_none());
        let box_plan = snap
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::BoxNow(_)))
            .expect("BoxNow published");
        let traffic = box_plan
            .outlap_traffic
            .as_ref()
            .expect("best BoxNow has outlap_traffic");
        assert!(
            traffic.slower_passed_mean >= 1.0,
            "expected GT3 passes on best BoxNow out-lap, got {traffic:?}"
        );

        // score_custom_plan must replay with the exact same other_classes -> identical expected
        let custom = sess
            .score_custom_plan(&CustomPlan::Move(box_plan.r#move.clone()))
            .unwrap();
        assert!((custom.expected.time_s_mean - box_plan.expected.time_s_mean).abs() < 1e-9);
    }

    #[test]
    fn demoted_conditional_move_clears_lead_over_next_on_anchor_above_it() {
        let config = SearchConfig::default();
        let service = new_set(medium());
        let moves = [
            Move::StayOut,
            Move::BoxNow(service.clone()),
            Move::Mirror {
                target_vehicle_id: 2,
                service,
            },
        ];
        // Conditional beats BoxNow (3000.5 vs 3010.0) so it gets demoted below BoxNow -> Some(2)
        let stay = timed(0.0);
        let boxed = timed(10.0);
        let mirror_fast = timed(0.5);
        assert_eq!(
            rank_with_demoted(
                &moves,
                &[&stay, &boxed, &mirror_fast],
                &[None, None, Some(0.05)],
                &config,
                1,
            ),
            (vec![0, 1, 2], Some(2))
        );
        // Conditional is naturally slower than BoxNow (3020.0 vs 3010.0) -> not demoted -> None
        let mirror_slow = timed(20.0);
        assert_eq!(
            rank_with_demoted(
                &moves,
                &[&stay, &boxed, &mirror_slow],
                &[None, None, Some(0.5)],
                &config,
                1,
            ),
            (vec![0, 1, 2], None)
        );

        // End-to-end snapshot: with fuel to the flag and a rival directly ahead who also has
        // plenty of fuel, Mirror resolves almost identically to StayOut, beating #2 BoxNow in raw
        // time and getting demoted to #3. #2 BoxNow must NOT report a negative lead or hinge
        // against that demoted #3 conditional move.
        let mut cars = alone(20, 12).cars;
        cars.push(CarSimState {
            vehicle_id: 2,
            race_time_s: 998.0,
            fuel: fuel_for_laps(20, 2.5),
            ..rival(medium())
        });
        let root = race(RaceLength::Laps { total: 22 }, dry(), cars);
        let mut sess = session(root, calibration(1.0), dry_forecast());
        sess.run_batch(16);
        let snap = sess.snapshot(WakeEvent::LapFinished, 1000.0);
        assert!(snap.plans.len() >= 3, "{:?}", snap.plans);
        assert_eq!(snap.plans[0].r#move, Move::StayOut);
        assert!(snap.plans[0].lead_over_next.is_some());
        assert!(
            matches!(snap.plans[1].r#move, Move::BoxNow(_)),
            "expected #2 BoxNow, got {:?}",
            snap.plans[1].r#move
        );
        assert!(
            matches!(
                snap.plans[2].r#move,
                Move::Mirror { .. } | Move::BoxOpposite { .. }
            ),
            "expected demoted conditional at #3, got {:?}",
            snap.plans[2].r#move
        );
        assert_eq!(
            snap.plans[1].lead_over_next, None,
            "#2 BoxNow must not report negative lead against demoted #3 conditional"
        );
        assert!(
            snap.plans[1].hinges_on.is_empty(),
            "#2 BoxNow must not report hinges against demoted #3 conditional"
        );
    }

    #[test]
    fn stop_lap_exact_and_min_filter_moves_until_safety_overrides() {
        use crate::engineer::strategy::orders::StopLapOrder;

        // Lap 25 of 40 with 5 laps of fuel: MinLap(30) suppresses BoxNow so only StayOut runs
        let mut car = CarSimState {
            laps: 25,
            fuel: fuel_for_laps(5, 2.5),
            ..us(medium())
        };
        let root = race(RaceLength::Laps { total: 40 }, dry(), vec![car.clone()]);
        let min_orders = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::MinLap(30)),
            ..DriverStrategyOrders::default()
        };
        let sess = session(root.clone(), calibration(1.0), dry_forecast()).with_orders(min_orders.clone(), 1);
        assert_eq!(sess.moves(), &[Move::StayOut]);

        // ExactLap(25) on lap 25 removes StayOut so BoxNow leads
        let exact_now = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::ExactLap(25)),
            ..DriverStrategyOrders::default()
        };
        let sess_now = session(root, calibration(1.0), dry_forecast()).with_orders(exact_now, 1);
        assert!(!sess_now.moves().contains(&Move::StayOut));
        assert!(sess_now.moves().iter().any(|m| matches!(m, Move::BoxNow(_))));

        // Safety override: flat tyre on lap 25 restores BoxNow despite MinLap(30)
        car.tyres[2].flat = true;
        let flat_root = race(RaceLength::Laps { total: 40 }, dry(), vec![car.clone()]);
        let mut flat_sess =
            session(flat_root, calibration(1.0), dry_forecast()).with_orders(min_orders.clone(), 1);
        assert!(flat_sess.moves().iter().any(|m| matches!(m, Move::BoxNow(_))));
        flat_sess.run_batch(8);
        let snap = flat_sess.snapshot(WakeEvent::Damage, 1000.0);
        assert!(matches!(snap.plans[0].r#move, Move::BoxNow(_)));

        // Safety override: 0.8 laps of fuel left (< 1 lap) restores BoxNow despite ExactLap(30)
        car.tyres[2].flat = false;
        car.fuel = 0.8 * 2.5;
        let empty_root = race(RaceLength::Laps { total: 40 }, dry(), vec![car]);
        let exact_later = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::ExactLap(30)),
            ..DriverStrategyOrders::default()
        };
        let mut empty_sess =
            session(empty_root, calibration(1.0), dry_forecast()).with_orders(exact_later, 1);
        assert!(empty_sess.moves().iter().any(|m| matches!(m, Move::BoxNow(_))));
        empty_sess.run_batch(8);
        let snap = empty_sess.snapshot(WakeEvent::LapFinished, 1000.0);
        assert!(matches!(snap.plans[0].r#move, Move::BoxNow(_)));
    }

    #[test]
    fn compound_avoid_wet_suppresses_wet_moves_until_cleared() {
        use crate::engineer::strategy::orders::CompoundOrder;

        let root = alone(10, 20);
        let orders = DriverStrategyOrders {
            compound_preference: Some(CompoundOrder::AvoidWet),
            ..DriverStrategyOrders::default()
        };
        let sess = session(root.clone(), calibration(1.0), rain_forecast()).with_orders(orders, 1);
        assert!(
            sess.moves().iter().all(|m| !matches!(
                m,
                Move::BoxNow(s) if s.tyres.iter().flatten().any(|t| t.compound.wet)
            )),
            "wet BoxNow moves should be excluded: {:?}",
            sess.moves()
        );

        let cleared = session(root, calibration(1.0), rain_forecast())
            .with_orders(DriverStrategyOrders::default(), 1);
        assert!(cleared.moves().iter().any(|m| matches!(
            m,
            Move::BoxNow(s) if s.tyres.iter().flatten().any(|t| t.compound.wet)
        )));
    }

    #[test]
    fn fuel_margin_laps_order_overrides_push_floor_and_to_flag_fill() {
        use crate::engineer::strategy::simulator::{
            laps_of_with_margin, to_flag_fill_with_margin,
        };

        let burn = 2.5;
        // 1.3 laps in tank: 1 lap with default 0.05 margin, 0 laps with 0.5-lap margin
        assert_eq!(laps_of_with_margin(1.3 * burn, burn, 0.05), 1);
        assert_eq!(laps_of_with_margin(1.3 * burn, burn, 0.5), 0);
        // ToFlag fill for 5 laps: (5 + 1.05) * burn default vs (5 + 0.5) * burn with override
        assert!((to_flag_fill_with_margin(5, burn, None) - 6.05 * burn).abs() < 1e-9);
        assert!((to_flag_fill_with_margin(5, burn, Some(0.5)) - 5.5 * burn).abs() < 1e-9);

        // End-to-end in SearchSession: 1.3 laps of fuel allows StayOut by default, forces BoxNow with 0.5 margin
        let car = CarSimState {
            laps: 10,
            fuel: 1.3 * burn,
            burn_per_lap: burn,
            ..us(medium())
        };
        let root = race(RaceLength::Laps { total: 20 }, dry(), vec![car]);
        let default_sess = session(root.clone(), calibration(1.0), dry_forecast());
        assert!(default_sess.moves().contains(&Move::StayOut));

        let margin_orders = DriverStrategyOrders {
            fuel_margin_laps: Some(0.5),
            ..DriverStrategyOrders::default()
        };
        let margin_sess =
            session(root, calibration(1.0), dry_forecast()).with_orders(margin_orders, 1);
        assert!(!margin_sess.moves().contains(&Move::StayOut));
    }

    #[test]
    fn pr1_explicit_target_burn_scales_effective_burn_in_search() {
        use crate::engineer::strategy::orders::StintFuelTarget;
        use std::collections::BTreeMap;

        // Pin burn_per_lap tightly at 2.5 L/lap across all parameter draws
        let burn = 2.5;
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(LapRow {
                is_player: true,
                fuel_used_l: Some(burn),
                ..pool_lap(US, lap, 92.5, None)
            });
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);

        // 10 laps left with 9.85 laps of push fuel: StayOut needs a splash stop at push burn,
        // finishes non-stop at 5% save (2.375 L/lap) or explicit TargetBurn(2.35). Untracked
        // tread isolates fuel scaling from shipped-prior tyre wear draws.
        let car = treaded(
            CarSimState {
                laps: 10,
                fuel: 9.85 * burn,
                burn_per_lap: burn,
                ..us(medium())
            },
            None,
        );
        let root = race(RaceLength::Laps { total: 20 }, dry(), vec![car]);

        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let dry_model = Arc::new(dry_model);
        let make_sess = |root: RaceState, cal: FittedCalibration| {
            SearchSession::new(
                root,
                Arc::new(cal),
                dry_model.clone(),
                dry_forecast(),
                vec![medium(), wet()],
                None,
                SearchConfig::default(),
            )
        };

        let mut push_sess = make_sess(root.clone(), cal.clone());
        push_sess.run_batch(16);
        let push_snap = push_sess.snapshot(WakeEvent::LapFinished, 1000.0);
        assert!(
            push_snap.plans[0]
                .follows
                .as_ref()
                .is_some_and(|stop| stop.share > 0.8),
            "push burn should require a later stop: {:?}",
            push_snap.plans[0]
        );

        let save_orders = DriverStrategyOrders {
            stint_fuel: BTreeMap::from([(1, StintFuelTarget::SavePct(5.0).into())]),
            ..DriverStrategyOrders::default()
        };
        let mut save_sess = make_sess(root.clone(), cal.clone()).with_orders(save_orders, 1);
        save_sess.run_batch(16);
        let save_snap = save_sess.snapshot(WakeEvent::LapFinished, 1000.0);
        assert_eq!(save_snap.plans[0].r#move, Move::StayOut);
        assert_eq!(save_snap.plans[0].expected.p_dry, 0.0);
        assert!(
            save_snap.plans[0].follows.is_none(),
            "5% save should eliminate the splash stop: {:?}",
            save_snap.plans[0]
        );
        assert!(
            save_snap.plans[0].expected.time_s_mean < push_snap.plans[0].expected.time_s_mean - 5.0,
            "skipping splash should be clearly faster: save={} vs push={}",
            save_snap.plans[0].expected.time_s_mean,
            push_snap.plans[0].expected.time_s_mean
        );

        // Explicit TargetBurn(2.35) also eliminates the splash stop
        let target_orders = DriverStrategyOrders {
            stint_fuel: BTreeMap::from([(1, StintFuelTarget::TargetBurn(2.35).into())]),
            ..DriverStrategyOrders::default()
        };
        let mut target_sess = make_sess(root, cal).with_orders(target_orders, 1);
        target_sess.run_batch(16);
        let target_snap = target_sess.snapshot(WakeEvent::LapFinished, 1000.0);
        assert_eq!(target_snap.plans[0].r#move, Move::StayOut);
        assert!(target_snap.plans[0].follows.is_none());

        // Read-only CustomPlan::WithFuelTarget scores saving without mutating push_sess.orders
        let custom = push_sess
            .score_custom_plan(&CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: StintFuelTarget::SavePct(5.0).into(),
            })
            .unwrap();
        assert_eq!(custom.expected.p_dry, 0.0);
        assert!(
            custom.expected.time_s_mean < push_snap.plans[0].expected.time_s_mean - 5.0,
            "read-only saving what-if should beat push leader: custom={} vs push={}",
            custom.expected.time_s_mean,
            push_snap.plans[0].expected.time_s_mean
        );
        assert!(push_sess.orders.is_default());
    }

    #[test]
    fn parts_detached_and_measured_burn_empty_tank_override_stop_lap() {
        use crate::engineer::strategy::orders::{StintFuelTarget, StopLapOrder};
        use std::collections::BTreeMap;

        // 1. PARTS DETACHED on L25 with 5 laps fuel must override ExactLap(30) and offer BoxNow
        let detached = CarSimState {
            laps: 25,
            fuel: fuel_for_laps(5, 2.5),
            parts_detached: true,
            ..us(medium())
        };
        let root_detached = race(RaceLength::Laps { total: 40 }, dry(), vec![detached]);
        let exact_later = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::ExactLap(30)),
            ..DriverStrategyOrders::default()
        };
        let sess_detached = session(root_detached, calibration(1.0), dry_forecast())
            .with_orders(exact_later.clone(), 1);
        assert!(
            sess_detached
                .moves()
                .iter()
                .any(|m| matches!(m, Move::BoxNow(_))),
            "parts_detached must override ExactLap(30) and offer BoxNow: {:?}",
            sess_detached.moves()
        );
        assert!(
            !sess_detached.moves().contains(&Move::StayOut),
            "parts_detached should force boxing rather than staying out: {:?}",
            sess_detached.moves()
        );

        // 2. Empty tank at measured burn (0.8 laps at base 2.5) must override ExactLap(30) even
        // when SavePct(25) lowers target burn to 1.875.
        let low_fuel = CarSimState {
            laps: 25,
            fuel: 0.8 * 2.5,
            burn_per_lap: 2.5,
            ..us(medium())
        };
        let root_low = race(RaceLength::Laps { total: 40 }, dry(), vec![low_fuel]);
        let aggressive_save = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::ExactLap(30)),
            stint_fuel: BTreeMap::from([(1, StintFuelTarget::SavePct(25.0).into())]),
            ..DriverStrategyOrders::default()
        };
        let sess_low =
            session(root_low, calibration(1.0), dry_forecast()).with_orders(aggressive_save, 1);
        assert!(
            sess_low.moves().iter().any(|m| matches!(m, Move::BoxNow(_))),
            "measured empty tank must override ExactLap(30) even under SavePct(25): {:?}",
            sess_low.moves()
        );
        assert!(
            !sess_low.moves().contains(&Move::StayOut),
            "measured empty tank must not leave StayOut legal under SavePct(25): {:?}",
            sess_low.moves()
        );

        // 3. Oversized fuel_margin_laps clamped to tank capacity must not force BoxNow on a full tank
        let full_tank = CarSimState {
            laps: 2,
            fuel: 25.0,
            tank: 25.0,
            burn_per_lap: 2.5,
            ..us(medium())
        };
        let root_full = race(RaceLength::Laps { total: 40 }, dry(), vec![full_tank]);
        let huge_margin = DriverStrategyOrders {
            fuel_margin_laps: Some(15.0),
            ..DriverStrategyOrders::default()
        };
        let sess_full =
            session(root_full, calibration(1.0), dry_forecast()).with_orders(huge_margin, 1);
        assert!(
            sess_full.moves().contains(&Move::StayOut),
            "oversized margin must be clamped to tank capacity so full tank can stay out: {:?}",
            sess_full.moves()
        );
    }

    #[test]
    fn compound_preference_applies_on_fuel_limited_stop_and_prefer_keeps_current_compound() {
        use crate::engineer::strategy::orders::CompoundOrder;

        let hard = Compound::from_name("Hard");
        let dry_two = || {
            let mut pool = LapPool::new();
            for l in 2..=6 {
                pool.push_lap(LapRow {
                    is_player: true,
                    fuel_used_l: Some(2.5),
                    front_compound: Some(medium()),
                    ..pool_lap(US, l, 90.0, None)
                });
                pool.push_lap(LapRow {
                    is_player: false,
                    fuel_used_l: Some(2.5),
                    front_compound: Some(hard.clone()),
                    ..pool_lap(2, l, 90.5, None)
                });
            }
            calibration_from(&pool, 1.0, &[medium(), hard.clone()])
        };

        // Part A: fuel-limited stop (fuel_laps == 0, !stay_legal) must still apply Prefer(Hard)
        let fuel_empty = treaded(
            CarSimState {
                laps: 25,
                fuel: 0.5 * 2.5,
                burn_per_lap: 2.5,
                ..us(medium())
            },
            None,
        );
        let root_empty = race(RaceLength::Laps { total: 40 }, dry(), vec![fuel_empty]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let sess_hard = SearchSession::new(
            root_empty,
            Arc::new(dry_two()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium(), hard.clone()],
            None,
            SearchConfig::default(),
        )
        .with_orders(
            DriverStrategyOrders {
                compound_preference: Some(CompoundOrder::Prefer(hard.clone())),
                ..DriverStrategyOrders::default()
            },
            1,
        );
        assert!(
            sess_hard.moves().iter().all(|m| match m {
                Move::BoxNow(s) => s
                    .tyres
                    .iter()
                    .flatten()
                    .any(|t| t.compound.name.eq_ignore_ascii_case("Hard")),
                _ => false,
            }),
            "fuel-limited stop must still honor Prefer(Hard): {:?}",
            sess_hard.moves()
        );

        // Part B: Prefer(Medium) while already on Medium must retain fuel-only KeepTyres stop
        let on_medium = treaded(
            CarSimState {
                laps: 15,
                fuel: 5.0 * 2.5,
                burn_per_lap: 2.5,
                ..us(medium())
            },
            None,
        );
        let root_keep = race(RaceLength::Laps { total: 40 }, dry(), vec![on_medium]);
        let mut dry_model2 = fitted();
        dry_model2.rain.on.a = -100.0;
        let sess_keep = SearchSession::new(
            root_keep,
            Arc::new(dry_two()),
            Arc::new(dry_model2),
            dry_forecast(),
            vec![medium(), hard],
            None,
            SearchConfig::default(),
        )
        .with_orders(
            DriverStrategyOrders {
                compound_preference: Some(CompoundOrder::Prefer(medium())),
                ..DriverStrategyOrders::default()
            },
            1,
        );
        assert!(
            sess_keep.moves().iter().any(|m| matches!(
                m,
                Move::BoxNow(s) if s.tyres.iter().all(Option::is_none)
            )),
            "Prefer(Medium) when already on Medium must retain fuel-only KeepTyres stop: {:?}",
            sess_keep.moves()
        );
    }

    #[test]
    fn parts_detached_root_moves_always_require_bodywork_repair() {
        let detached = CarSimState {
            laps: 25,
            fuel: fuel_for_laps(5, 2.5),
            parts_detached: true,
            heavy_damage: false,
            damage_residual_s: 0.0,
            ..us(medium())
        };
        let root = race(RaceLength::Laps { total: 27 }, dry(), vec![detached]);
        let sess = session(root, calibration(1.0), dry_forecast());
        assert!(!sess.moves().is_empty());
        assert!(
            sess.moves()
                .iter()
                .all(|m| matches!(m, Move::BoxNow(s) if s.repair_bodywork)),
            "parts_detached root moves must require bodywork repair: {:?}",
            sess.moves()
        );
    }

    #[test]
    fn safety_empty_tank_under_fuel_saving_keeps_fuel_only_stop_even_when_stops_left_is_zero() {
        // Penultimate lap (laps_left = 1): measured burn = 4.0, fuel = 3.8 -> safety_fuel_laps = 0
        // (must box for fuel), while SavePct(25) lowers target burn to 3.0 -> fuel_laps = 1 ->
        // stops_left = 0. With 0 new dry tyres left, BoxNow(keep, ToFlag) must remain legal!
        let mut car = us(medium());
        car.laps = 25;
        car.fuel = 3.8;
        car.burn_per_lap = 4.0;
        let mut root = race(RaceLength::Laps { total: 26 }, dry(), vec![car]);
        root.inventory.new_dry_left = Some(0);
        let sess = session(root, calibration(1.0), dry_forecast()).with_orders(
            DriverStrategyOrders {
                default_fuel: StintFuelTarget::SavePct(25.0).into(),
                ..DriverStrategyOrders::default()
            },
            1,
        );
        assert!(
            sess.moves()
                .iter()
                .any(|m| matches!(m, Move::BoxNow(s) if s.tyres.iter().all(Option::is_none))),
            "measured safety_fuel_laps == 0 under fuel saving must retain BoxNow(keep) fuel stop: {:?}",
            sess.moves()
        );
    }

    #[test]
    fn fuel_only_approaching_stop_stages_no_change_instead_of_four_new_tyres() {
        use super::super::controller::{ControllerEvent, ControllerTick, StrategyController};
        use crate::engineer::{proactive::ProactiveThresholds, tool::RaceNow};

        // Reproduce Monza L28: car is on healthy Mediums with only 1 new dry tyre left in weekend
        // allocation and ~3 laps of fuel left -> DefaultPolicy simulates a fuel-only `Keep` stop,
        // so ApproachingStop must stage `tyres = Some("no_change")` (NOT `Some("Medium")`) and
        // speak a fuel-only phrase!
        let mut car = us(medium());
        car.laps = 28;
        car.fuel = fuel_for_laps(3, 2.5);
        car.burn_per_lap = 2.5;
        let mut root = race(RaceLength::Laps { total: 40 }, dry(), vec![car]);
        root.inventory.new_dry_left = Some(1);
        root.inventory.per_corner = true;
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut sess = SearchSession::new(
            root,
            Arc::new(calibration(0.0)),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        );
        sess.run_batch(64);
        let snap = sess.snapshot(WakeEvent::LapFinished, 2800.0);
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let tick = ControllerTick {
            epoch: 1,
            race: RaceNow {
                session_time_s: 2805.0,
                lap: 28,
                phase: Some("green".into()),
                front_compound: Some("Medium".into()),
                rear_compound: Some("Medium".into()),
                ..RaceNow::default()
            },
            wetness_step: 0,
            rain_level: 0,
            strategy: Some(snap),
            auto_prepare: true,
            strategy_calls: true,
            time_to_pit_entry_s: Some(45.0),
            past_pit_entry: false,
            lang: "en".into(),
            ..ControllerTick::default()
        };
        let ev = ctrl.tick(&tick);
        assert_eq!(ev.len(), 1, "expected single approaching-stop stage event: {ev:?}");
        match &ev[0] {
            ControllerEvent::PrepareAndSpeak {
                setup,
                speech: Some(speech),
                ..
            } => {
                assert_eq!(
                    setup.tyres.as_deref(),
                    Some("no_change"),
                    "fuel-only projected stop must stage no_change instead of 4 new tyres: {setup:?}"
                );
                assert!(
                    !speech.kind.fallback_text("en").contains("Medium"),
                    "fuel-only approaching-stop call must not announce fitting Medium tyres: {}",
                    speech.kind.fallback_text("en")
                );
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }
    }

    fn search_fuel_profile() -> FuelSaveProfile {
        use crate::engineer::tool::derived::fuel_save::{CurvePoint, FuelSaveProfile};
        FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 5.0,
                    dt_ideal_s: 0.20,
                    dt_fixed_s: 0.60,
                },
                CurvePoint {
                    save_pct: 10.0,
                    dt_ideal_s: 0.65,
                    dt_fixed_s: 1.60,
                },
            ],
            s_max: 10.0,
            ranked_zones: Vec::new(),
            uses_energy: false,
            lap_burn: 5.0,
            wot_burn_rate: 0.1,
        }
    }

    fn cal_5l_burn() -> FittedCalibration {
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(120.0),
                fuel_start_l: Some(100.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, 120.0, None)
            });
        }
        calibration_from(&pool, 0.0, &[medium()])
    }

    #[test]
    fn unadopted_stay_out_save_populates_advisory_save_without_displacing_plans_zero() {
        // 20 laps remaining, 96 L fuel at 5.0 L/lap -> push needs a splash (19 laps), saving ~4.7% skips it!
        let car = CarSimState {
            laps: 10,
            fuel: 96.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 30 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let cal = Arc::new(cal_5l_burn());
        let dry_model = Arc::new(dry_model);

        // Unadopted (auto_save_adopted = false): plans[0] stays push move, advisory_save holds StayOutSave.
        let mut unadopted = SearchSession::new(
            root.clone(),
            cal.clone(),
            dry_model.clone(),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_auto_save_adopted(false);
        unadopted.run_batch(32);
        let snap_unadopted = unadopted.snapshot(WakeEvent::LapFinished, 1200.0);
        assert!(
            !matches!(snap_unadopted.plans[0].r#move, Move::StayOutSave { .. }),
            "unadopted saving move must never displace plans[0]: {:?}",
            snap_unadopted.plans[0].r#move
        );
        let adv = snap_unadopted
            .advisory_save
            .as_ref()
            .expect("advisory_save must hold unadopted StayOutSave");
        assert!(
            matches!(
                adv.r#move,
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    ..
                }
            ),
            "expected SkipFinalSplash in advisory_save, got {:?}",
            adv.r#move
        );
        assert!(
            adv.lead_over_next
                .is_some_and(|lead| lead.time_s_mean > 10.0),
            "skipping final splash should beat push by > 10 s: {:?}",
            adv.lead_over_next
        );

        // Adopted (auto_save_adopted = true): StayOutSave enters plans[0] and advisory_save is None.
        let mut adopted = SearchSession::new(
            root,
            cal,
            dry_model,
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_auto_save_adopted(true);
        adopted.run_batch(32);
        let snap_adopted = adopted.snapshot(WakeEvent::LapFinished, 1200.0);
        assert!(
            matches!(snap_adopted.plans[0].r#move, Move::StayOutSave { .. }),
            "adopted saving move should rank #1 in plans: {:?}",
            snap_adopted.plans[0].r#move
        );
        assert!(
            snap_adopted.advisory_save.is_none(),
            "advisory_save must be None once saving is adopted"
        );
    }

    #[test]
    fn driver_pinned_final_stint_push_solves_earlier_auto_stints() {
        // 61 laps left from lap 1, tank 100 L, push burn 5.0 L/lap (19 push laps/tank -> 3 stops).
        // Driver pins final_stint_fuel = Some(Push) -> CutStopAcrossRace must solve stints 1 & 2
        // at ~6% save and leave stint 3 at 0.0% (push)!
        let car = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 62 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            final_stint_fuel: Some(StintFuelTarget::Push.into()),
            ..DriverStrategyOrders::default()
        };
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders, 1);
        let cut = sess
            .moves()
            .iter()
            .find_map(|m| match m {
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan,
                } => Some(plan),
                _ => None,
            })
            .expect("CutStopAcrossRace move must be generated");
        let s1 = cut.save_pct_for(1);
        let s2 = cut.save_pct_for(2);
        let s3 = cut.save_pct_for(3);
        assert!(
            s1 > 4.0 && s1 <= 8.0 && (s1 - s2).abs() < 0.5,
            "stints 1 & 2 should share saving ~5.9% equally, got s1={s1:.2}, s2={s2:.2}"
        );
        assert_eq!(
            s3, 0.0,
            "pinned final stint must stay flat-out push (0.0%), got {s3:.2}"
        );
    }

    #[test]
    fn generate_root_moves_adds_at_most_four_saving_moves() {
        let car = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let mut root = race(RaceLength::Laps { total: 62 }, dry(), vec![car]);
        root.pit_window = Some((21, 50));
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(fitted()),
            rain_forecast(),
            vec![medium(), wet()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()));
        let saving_count = sess
            .moves()
            .iter()
            .filter(|m| {
                matches!(m, Move::StayOutSave { .. })
                    || matches!(m, Move::BoxNow(s) if s.post_stop_plan.is_some())
            })
            .count();
        assert!(
            (1..=4).contains(&saving_count),
            "expected 1..=4 targeted saving moves, got {saving_count}: {:?}",
            sess.moves()
        );
    }

    #[test]
    fn explicit_driver_saving_order_replaces_plain_stay_out_without_duplicate() {
        let car = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 40 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(1, StintFuelTarget::SavePct(3.3).into());
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders, 1);

        assert!(
            sess.moves().iter().any(|m| matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    ..
                }
            )),
            "explicit saving order must emit StayOutSave(DriverOrder)"
        );
        assert!(
            !sess.moves().iter().any(|m| matches!(m, Move::StayOut)),
            "explicit saving order must replace plain Move::StayOut instead of emitting an identical twin: {:?}",
            sess.moves()
        );
        sess.run_batch(32);
        let snap = sess.snapshot(WakeEvent::LapFinished, 100.0);
        let top = snap.plans.first().expect("top plan");
        assert!(
            matches!(
                top.r#move,
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    ..
                }
            ),
            "top plan should be StayOutSave(DriverOrder), got {:?}",
            top.r#move
        );
        let lead = top
            .lead_over_distinct_call
            .expect("lead_over_distinct_call against BoxNow");
        assert!(
            lead.time_s_mean.abs() > 1.0,
            "distinct_call_lead must compare against BoxNow (not an identical StayOut twin), got {:?}",
            lead
        );
    }

    #[test]
    fn snapshot_retains_plain_stay_out_even_when_ranked_below_top_three() {
        // Car is on wet tyres on a dry track with 19 laps left and 90 L fuel (18 push laps), with
        // three equally fast dry compounds (`Medium`, `Hard`, `Soft`) calibrated in the pool:
        // BoxNow for Medium/Hard/Soft slicks take ranks #1..#3, adopted StayOutSave takes #4
        // (matching `stay`), and plain Move::StayOut falls to #5. Without `plain_stay` in `picked`,
        // exact `Move::StayOut` is dropped from `snap.plans`.
        let soft = Compound {
            name: "Soft".into(),
            wet: false,
        };
        let mut pool = LapPool::new();
        for (idx, comp) in [medium(), hard(), soft.clone()].into_iter().enumerate() {
            for k in 0..5_i64 {
                let l = idx as i64 * 5 + k + 2;
                pool.push_lap(LapRow {
                    is_player: true,
                    time_s: Some(120.0),
                    fuel_start_l: Some(100.0 - 5.0 * (k + 1) as f64),
                    fuel_used_l: Some(5.0),
                    front_compound: Some(comp.clone()),
                    rear_compound: Some(comp.clone()),
                    ..pool_lap(US, l, 120.0, None)
                });
            }
        }
        let cal = calibration_from(&pool, 0.0, &[medium(), hard(), soft.clone()]);
        let car = CarSimState {
            laps: 1,
            fuel: 90.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(wet()), None)
        };
        let root = race(RaceLength::Laps { total: 20 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium(), hard(), soft],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_auto_save_adopted(true);
        sess.run_batch(32);
        let snap = sess.snapshot(WakeEvent::LapFinished, 100.0);
        let stay_plan = snap
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::StayOut))
            .expect("snapshot must always retain exact Move::StayOut even when ranked below #3");
        assert!(
            stay_plan.rank > 3,
            "test setup must push plain Move::StayOut below rank 3 (got rank {})",
            stay_plan.rank
        );
    }

    #[test]
    fn advisory_save_prefers_stay_out_save_over_box_now_post_stop_plan() {
        // Car is on wet tyres on a dry track: `BoxNow(Medium, Full, post_stop_plan)` switches to
        // slicks and massively beats `StayOutSave` (which stays on wets for another lap), yet
        // `StayOutSave` is still legal and unadopted. `advisory_save` must prefer `StayOutSave`.
        let car = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(wet()), None)
        };
        let root = race(RaceLength::Laps { total: 62 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()));
        assert!(
            sess.moves().iter().any(|m| matches!(m, Move::StayOutSave { .. }))
                && sess
                    .moves()
                    .iter()
                    .any(|m| matches!(m, Move::BoxNow(s) if s.post_stop_plan.is_some())),
            "test setup needs both StayOutSave and BoxNow(post_stop_plan): {:?}",
            sess.moves()
        );
        sess.run_batch(32);
        let snap = sess.snapshot(WakeEvent::LapFinished, 100.0);
        let adv = snap.advisory_save.expect("advisory_save present");
        assert!(
            matches!(adv.r#move, Move::StayOutSave { .. }),
            "advisory_save must prefer StayOutSave over BoxNow(post_stop_plan), got {:?}",
            adv.r#move
        );
    }

    #[test]
    fn box_now_post_stop_plan_stays_advisory_even_when_current_stint_has_explicit_order() {
        // Explicit saving order on stint 1 ONLY (`stint_fuel[1] = SavePct(3.3)`), later stints
        // `Auto`, `auto_save_adopted = false`. On the final lap of stint 1 (`fuel = 4.0 L`, so
        // `!stay_legal`), `BoxNow(Full, post_stop_plan)` is generated for engine-chosen saving on
        // stint 2+. It MUST stay in `advisory_save`, NEVER entering `snap.plans`!
        let car = CarSimState {
            laps: 19,
            fuel: 4.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 80 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(1, StintFuelTarget::SavePct(3.3).into());
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders, 1);

        assert!(
            sess.moves()
                .iter()
                .any(|m| matches!(m, Move::BoxNow(s) if s.post_stop_plan.is_some())),
            "test setup must generate BoxNow(Full, post_stop_plan): {:?}",
            sess.moves()
        );
        sess.run_batch(32);
        let snap = sess.snapshot(WakeEvent::LapFinished, 1900.0);
        assert!(
            !snap
                .plans
                .iter()
                .any(|p| matches!(&p.r#move, Move::BoxNow(s) if s.post_stop_plan.is_some())),
            "unadopted BoxNow(Full, post_stop_plan) must stay in advisory_save, not enter active plans: {:?}",
            snap.plans
        );
        assert!(
            snap.advisory_save
                .as_ref()
                .is_some_and(|p| matches!(&p.r#move, Move::BoxNow(s) if s.post_stop_plan.is_some())),
            "unadopted BoxNow(Full, post_stop_plan) must appear in advisory_save"
        );
    }

    #[test]
    fn final_stint_fuel_saving_order_emits_driver_order_without_duplicate_bridge() {
        // 10 laps left (`total = 11, laps = 1`), fuel = 50 L, push burn = 5.0 L/lap -> push covers
        // 9 laps (`push_stops = 1`), while `50 * 1.15` covers 11 laps (`current_stint_is_final()`
        // is true) and `final_stint_fuel = SavePct(4.0)` reaches the flag at 4.8 L/lap.
        // `generate_root_moves` must emit a single `StayOutSave(DriverOrder)`, replacing plain
        // `StayOut` and emitting no duplicate `BridgeToEvent` even with a pit window / stop_lap.
        let car = CarSimState {
            laps: 1,
            fuel: 50.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let mut root = race(RaceLength::Laps { total: 11 }, dry(), vec![car]);
        root.pit_window = Some((10, 11));
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            final_stint_fuel: Some(StintFuelTarget::SavePct(4.0).into()),
            ..DriverStrategyOrders::default()
        };
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders, 1);

        assert!(
            sess.moves().iter().any(|m| matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    ..
                }
            )),
            "final_stint_fuel saving order must emit StayOutSave(DriverOrder) even when push_stops >= 1: {:?}",
            sess.moves()
        );
        assert!(
            !sess.moves().iter().any(|m| matches!(m, Move::StayOut)),
            "DriverOrder must replace plain StayOut: {:?}",
            sess.moves()
        );
        assert!(
            !sess.moves().iter().any(|m| matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::BridgeToEvent,
                    ..
                }
            )),
            "final_stint_fuel saving order must not also emit duplicate BridgeToEvent: {:?}",
            sess.moves()
        );
    }

    #[test]
    fn fuel_plan_skips_demoted_dry_stay_out_on_must_box_lap() {
        // 15-lap race on lap 5 (11 remaining laps including lap 5). Car has 4.5 L aboard while
        // `burn_per_lap` at root is 4.0 L/lap with 0 margin (so `safety_fuel_laps == 1` and
        // `StayOut` is legal), yet the fitted calibration burns 5.0 L/lap so `StayOut` runs dry
        // in 100% of races on lap 5/6 while `#1 BoxNow` finishes all 15 laps.
        let car = CarSimState {
            laps: 5,
            fuel: 4.5,
            tank: 100.0,
            burn_per_lap: 4.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 15 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            fuel_margin_laps: Some(0.0),
            ..DriverStrategyOrders::default()
        };
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_orders(orders, 1);
        assert!(
            sess.moves().contains(&Move::StayOut),
            "test setup must include legal StayOut move that runs dry"
        );
        sess.run_batch(32);
        let snap = sess.snapshot(WakeEvent::LapFinished, 500.0);
        assert!(
            snap.plans
                .iter()
                .any(|p| p.r#move == Move::StayOut && p.expected.p_dry >= 0.9),
            "test setup must have StayOut running dry in >=90% of races: {:?}",
            snap.plans
        );
        let plan = sess
            .fuel_plan(500.0, 0, 4.5, 0.2, &snap)
            .expect("FuelPlan must build from #1 BoxNow when StayOut runs dry");
        assert_eq!(
            plan.nominal_laps_to_flag, 11,
            "must use #1 BoxNow's 11 remaining laps, not StayOut's DNF lap"
        );
        // 10 laps after stop = 10.0 * 4.0 = 40.0 L (NOT 0.0 L!)
        let exit = plan.exit_level_to_finish.expect("exit fuel");
        assert!(
            exit >= 35.0,
            "MustBox exit fill must cover remaining race (expected ~40 L), got {exit}"
        );
    }

    #[test]
    fn push_order_populates_advisory_save_for_order_conflict_without_entering_plans() {
        use crate::{
            config::AutoFuelSaving,
            engineer::strategy::fuel_tracker::{
                FuelSaveEvent, FuelSaveTracker, FuelTrackerTick,
            },
        };
        // 11-lap race at lap 1, fuel = 50 L, push burn = 5.0 L/lap -> push requires a splash stop,
        // while ~4% saving avoids it. Driver has `default_fuel = Push`.
        let car = CarSimState {
            laps: 1,
            fuel: 50.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 11 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            default_fuel: StintFuelTarget::Push.into(),
            ..DriverStrategyOrders::default()
        };
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders.clone(), 1);
        sess.run_batch(256);
        let mut snap = sess.snapshot(WakeEvent::LapFinished, 100.0);

        assert!(
            !snap
                .plans
                .iter()
                .any(|p| matches!(p.r#move, Move::StayOutSave { .. })),
            "Push order must keep StayOutSave out of active plans: {:?}",
            snap.plans
        );
        let adv = snap
            .advisory_save
            .as_mut()
            .expect("Push order with avoidable splash stop must still populate advisory_save");
        assert!(
            matches!(
                adv.r#move,
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    ..
                }
            ),
            "expected SkipFinalSplash advisory save, got {:?}",
            adv.r#move
        );
        adv.held_for = 3;

        let profile = search_fuel_profile();
        let mut tracker = FuelSaveTracker::new();
        let events = tracker.tick(&FuelTrackerTick {
            epoch: 1,
            mode: AutoFuelSaving::Auto,
            lap: 3,
            stint_start_lap: 1,
            pit_stops: 0,
            in_pit_lane: false,
            finished_or_retired: false,
            clean_green_laps_completed: 3,
            orders: &orders,
            strategy: Some(&snap),
            profile: Some(&profile),
            capabilities: None,
            short_shift: None,
            base_push_burn: Some(5.0),
            uses_energy: false,
            push_margin_laps_to_target: Some(-1.0),
            fuel_left: None,
            lap_fraction: None,
            laps_to_flag: None,
            last_lap: None,
            last_completed_lap: Some(2),
            rival_behind_s: None,
        });
        assert!(
            events
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::OrderConflict { .. })),
            "real SearchSession snapshot under Push must trigger OrderConflict: {events:?}"
        );

        // BridgeToEvent advisory must NOT trigger OrderConflict (doesn't avoid an extra stop).
        let mut bridge_snap = snap.clone();
        if let Some(a) = bridge_snap.advisory_save.as_mut()
            && let Move::StayOutSave { goal, .. } = &mut a.r#move
        {
            *goal = SaveGoal::BridgeToEvent;
        }
        let mut tracker2 = FuelSaveTracker::new();
        let bridge_events = tracker2.tick(&FuelTrackerTick {
            epoch: 1,
            mode: AutoFuelSaving::Auto,
            lap: 3,
            stint_start_lap: 1,
            pit_stops: 0,
            in_pit_lane: false,
            finished_or_retired: false,
            clean_green_laps_completed: 3,
            orders: &orders,
            strategy: Some(&bridge_snap),
            profile: Some(&profile),
            capabilities: None,
            short_shift: None,
            base_push_burn: Some(5.0),
            uses_energy: false,
            push_margin_laps_to_target: Some(-1.0),
            fuel_left: None,
            lap_fraction: None,
            laps_to_flag: None,
            last_lap: None,
            last_completed_lap: Some(2),
            rival_behind_s: None,
        });
        assert!(
            !bridge_events
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::OrderConflict { .. })),
            "BridgeToEvent must not trigger OrderConflict: {bridge_events:?}"
        );
    }

    #[test]
    fn final_stint_push_keeps_skip_final_splash_advisory_even_when_adopted() {
        use crate::engineer::tool::derived::fuel_save::CurvePoint;
        let mut profile = search_fuel_profile();
        profile.curve.push(CurvePoint {
            save_pct: 25.0,
            dt_ideal_s: 1.4,
            dt_fixed_s: 3.0,
        });
        profile.s_max = 25.0;

        // 10 laps left (total 11, laps 1), fuel = 40 L, burn = 5 L/lap:
        // `fuel * 1.15` = 46 L -> 9.2 laps (< 10) so `current_stint_is_final()` is false,
        // while SkipFinalSplash is feasible within `s_max = 25%` (~20% save).
        let car = CarSimState {
            laps: 1,
            fuel: 40.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 11 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            final_stint_fuel: Some(StintFuelTarget::Push.into()),
            ..DriverStrategyOrders::default()
        };
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(profile))
        .with_auto_save_adopted(true)
        .with_orders(orders, 1);
        assert!(
            !sess.current_stint_is_final(),
            "test fixture must exercise non-final current_stint_is_final()"
        );
        sess.run_batch(64);
        let snap = sess.snapshot(WakeEvent::LapFinished, 100.0);
        assert!(
            !snap.plans.iter().any(|p| matches!(
                p.r#move,
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    ..
                }
            )),
            "final_stint_fuel=Push must keep SkipFinalSplash out of active plans even when auto_save_adopted=true: {:?}",
            snap.plans
        );
    }

    #[test]
    fn bridge_to_event_with_final_stint_push_is_adopted_consistently_with_tracker() {
        // `fuel = 46 L`, `burn = 5 L/lap`, 10 laps left (`total = 11, laps = 1`):
        // plain StayOut runs short (46 < 50 + margin), while `fuel * 1.15` = 52.9 L reaches the
        // flag (`current_stint_is_final() == true`). With `final_stint_fuel = Push` and
        // `default_fuel = Auto`, a `BridgeToEvent` save is NOT the final stint and must be
        // adoptable by `SearchSession` (matching `FuelSaveTracker`) so the tracker cannot wedge.
        let car = CarSimState {
            laps: 1,
            fuel: 46.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 11 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            final_stint_fuel: Some(StintFuelTarget::Push.into()),
            ..DriverStrategyOrders::default()
        };
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_auto_save_adopted(true)
        .with_orders(orders.clone(), 1);
        assert!(
            sess.current_stint_is_final(),
            "fixture must have current_stint_is_final() == true"
        );
        let bridge_move = Move::StayOutSave {
            goal: SaveGoal::BridgeToEvent,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        assert!(
            !sess.is_unadopted_save_move(&bridge_move),
            "BridgeToEvent under final_stint_fuel=Push (default Auto) must be adopted when auto_save_adopted=true"
        );
    }

    #[test]
    fn expected_stops_mean_counts_root_box_and_later_stops_over_non_dry_races() {
        let rows = vec![
            RaceRow {
                stops: 1,
                ..row(2.0, 3000.0, false)
            },
            RaceRow {
                stops: 2,
                ..row(3.0, 3020.0, false)
            },
            RaceRow {
                stops: 0,
                ..row(6.0, 3600.0, true)
            },
        ];
        let exp = Expected::of(&rows);
        assert!(
            (exp.stops_mean - 1.5).abs() < 1e-9,
            "expected stops_mean 1.5 over non-dry rows, got {}",
            exp.stops_mean
        );

        // Real simulation check: root BoxNow counts its own root stop (1.0) and StayOut needing
        // one later stop also averages ~1.0 stops.
        let car = CarSimState {
            laps: 1,
            fuel: 40.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 15 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        );
        sess.run_batch(32);
        let snap = sess.snapshot(WakeEvent::LapFinished, 100.0);
        let box_plan = snap
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::BoxNow(_)))
            .expect("BoxNow plan should exist");
        assert!(
            box_plan.expected.stops_mean >= 0.99,
            "root BoxNow must count the root stop itself, got stops_mean={}",
            box_plan.expected.stops_mean
        );
        let stay_plan = snap
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::StayOut))
            .expect("StayOut plan should exist");
        assert!(
            stay_plan.expected.stops_mean >= 0.99,
            "StayOut needing a later stop must report stops_mean >= 1.0, got {}",
            stay_plan.expected.stops_mean
        );
    }

    #[test]
    fn generate_saving_moves_offers_both_laps_left_and_laps_left_plus_one_without_starving_bridge()
    {
        use crate::engineer::tool::derived::fuel_save::CurvePoint;
        let mut profile = search_fuel_profile();
        profile.curve.push(CurvePoint {
            save_pct: 12.0,
            dt_ideal_s: 0.7,
            dt_fixed_s: 1.8,
        });
        profile.s_max = 12.0;

        // 35 laps left (total 39, laps 4), burn = 5 L/lap, tank = 100 L, fuel = 75 L:
        // push_fuel_laps = 14, push_tank_laps = 19, push_stops = 2 for both 35 and 36 laps.
        // CutStopAcrossRace (2 stints): 35 laps needs ~3.0% save, 36 laps needs ~5.9% save (>0.3% apart).
        // StopLapOrder::MinLap(20) gives BridgeToEvent to 16 laps (~7.7% save, distinct from both).
        let car = CarSimState {
            laps: 4,
            fuel: 75.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 39 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let orders = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::MinLap(20)),
            ..DriverStrategyOrders::default()
        };
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(profile.clone()))
        .with_orders(orders, 1);

        let cut_pcts: Vec<f64> = sess
            .moves()
            .iter()
            .filter_map(|m| match m {
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan,
                } if !plan.is_multi_phase_in(1) => Some(plan.save_pct_for(1)),
                _ => None,
            })
            .collect();
        assert_eq!(
            cut_pcts.len(),
            2,
            "expected dual-lap CutStopAcrossRace candidates (laps_left and laps_left+1), got {cut_pcts:?} in moves {:?}",
            sess.moves()
        );
        assert!(
            (cut_pcts[1] - cut_pcts[0]).abs() > 0.3,
            "dual-lap candidates must be distinct (>0.3% apart): {cut_pcts:?}"
        );
        assert!(
            sess.moves().iter().any(|m| matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::BridgeToEvent,
                    ..
                }
            )),
            "BridgeToEvent must not be starved by dual-lap CutStopAcrossRace moves: {:?}",
            sess.moves()
        );
        let total_saving = sess
            .moves()
            .iter()
            .filter(|m| {
                matches!(m, Move::StayOutSave { .. })
                    || matches!(m, Move::BoxNow(s) if s.post_stop_plan.is_some())
            })
            .count();
        assert!(
            total_saving <= MAX_SAVING_MOVES,
            "saving move count {total_saving} must stay within MAX_SAVING_MOVES ({MAX_SAVING_MOVES})"
        );

        // Even when SkipFinalSplash + CutStopAcrossRace could fill 4 slots, BridgeToEvent is reserved.
        let mut wide_profile = profile;
        wide_profile.s_max = 65.0;
        let car2 = CarSimState {
            laps: 4,
            fuel: 75.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root2 = race(RaceLength::Laps { total: 39 }, dry(), vec![car2]);
        let mut dry_model2 = fitted();
        dry_model2.rain.on.a = -100.0;
        let sess2 = SearchSession::new(
            root2,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model2),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(wide_profile))
        .with_orders(
            DriverStrategyOrders {
                stop_lap: Some(StopLapOrder::MinLap(20)),
                ..DriverStrategyOrders::default()
            },
            1,
        );
        assert!(
            sess2.moves().iter().any(|m| matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::BridgeToEvent,
                    ..
                }
            )),
            "BridgeToEvent must still be reserved even when SkipFinalSplash + CutStopAcrossRace both qualify: {:?}",
            sess2.moves()
        );
    }

    #[test]
    fn accept_save_plan_adopts_live_save_moves_without_explicit_pct_order() {
        let car = CarSimState {
            laps: 4,
            fuel: 75.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 39 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;

        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let sess = SearchSession::new(
            root.clone(),
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model.clone()),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(accepted, 1);

        let cut_move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        let splash_move = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        let box_post_save = Move::BoxNow(PitServiceChoice {
            post_stop_plan: Some(StintFuelPlan::single_stint(2, 4.0)),
            ..new_set(medium())
        });
        assert!(!sess.is_unadopted_save_move(&cut_move));
        assert!(!sess.is_unadopted_save_move(&splash_move));
        assert!(!sess.is_unadopted_save_move(&box_post_save));

        // accept_save_plan adopts BridgeToEvent uniformly alongside CutStopAcrossRace and
        // SkipFinalSplash (so confirming Bono's bridge offer works and never stalls advisory_save).
        let bridge_move = Move::StayOutSave {
            goal: SaveGoal::BridgeToEvent,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        assert!(
            !sess.is_unadopted_save_move(&bridge_move),
            "accept_save_plan must adopt BridgeToEvent uniformly with stop-cutting saves"
        );

        // Explicit current-stint Push overrides accept_save_plan for all live save goals.
        let mut push_override = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        push_override.stint_fuel.insert(1, StintFuelTarget::Push.into());
        let sess_push = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(push_override, 1);
        assert!(sess_push.is_unadopted_save_move(&cut_move));
        assert!(sess_push.is_unadopted_save_move(&splash_move));
        assert!(sess_push.is_unadopted_save_move(&bridge_move));
    }

    #[test]
    fn snapshot_retains_stop_cutting_stay_out_save_even_when_ranked_fourth_or_lower() {
        // Multi-compound race where StayOut + 3 BoxNow variants rank ahead of CutStopAcrossRace
        // (rank 4+): snapshot_for_root must STILL include the stop-cutting StayOutSave in plans!
        let car = CarSimState {
            laps: 15,
            fuel: 10.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 40 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![
                Compound::from_name("Soft"),
                medium(),
                Compound::from_name("Hard"),
            ],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(
            DriverStrategyOrders {
                accept_save_plan: true,
                ..DriverStrategyOrders::default()
            },
            1,
        );
        // Inject a StayOutSave move and verify snapshot_for_root retains it even when ranked >= 4th.
        let save_move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan::single_stint(1, 5.0),
        };
        let save_idx = if let Some(idx) = sess
            .moves
            .iter()
            .position(|m| matches!(m, Move::StayOutSave { goal: SaveGoal::CutStopAcrossRace, .. }))
        {
            idx
        } else {
            sess.moves.push(save_move);
            sess.records.push(MoveRecord::default());
            sess.moves.len() - 1
        };
        let n = 32;
        sess.races_done = n;
        for (i, rec) in sess.records.iter_mut().enumerate() {
            let (time_s, stops) = if i == save_idx {
                // Worse raw race time than StayOut + 3 BoxNow variants -> ranks 4th or lower,
                // yet cuts a full stop (stops=1 vs 2) with 0 dry runs.
                (4000.0, 1_u32)
            } else {
                (3900.0 + i as f64, 2_u32)
            };
            rec.rows = vec![
                RaceRow {
                    pos: 1.0,
                    place: 1.0,
                    time_s,
                    total_time_s: time_s,
                    laps: 40,
                    dry: false,
                    stops,
                    ..RaceRow::default()
                };
                n
            ];
        }
        assert!(
            sess.moves.len() >= 5,
            "need at least 4 other moves to push StayOutSave to rank >= 4, got {}",
            sess.moves.len()
        );
        let snap = sess.snapshot_for_root(WakeEvent::LapFinished, 100.0, 0, false);
        assert!(
            snap.plans.iter().any(|p| matches!(
                p.r#move,
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    ..
                }
            )),
            "snapshot_for_root must retain stop-cutting StayOutSave even when ranked >= 4th: {:?}",
            snap.plans.iter().map(|p| (&p.r#move, p.rank)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn score_custom_plan_supports_multi_phase_save_then_push_and_laps_count() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let car = CarSimState {
            laps: 5,
            fuel: 98.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 25 }, dry(), vec![car]);
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()));
        let orders_before = sess.orders.clone();
        sess.run_batch(16);

        let save_then_push = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(8.0),
                bound: Some(PhaseBound::StintLaps(14)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .unwrap();
        let steady = StintFuelSchedule::Constant(StintFuelTarget::SavePct(5.6));
        let one_lap = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(8.0),
                bound: Some(PhaseBound::StintLaps(1)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .unwrap();

        let res_mp = sess
            .score_custom_plan(&CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: save_then_push,
            })
            .unwrap();
        let res_steady = sess
            .score_custom_plan(&CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: steady,
            })
            .unwrap();
        let res_one = sess
            .score_custom_plan(&CustomPlan::WithFuelTarget {
                plan: Box::new(CustomPlan::Move(Move::StayOut)),
                schedule: one_lap,
            })
            .unwrap();

        assert_eq!(sess.orders, orders_before, "score_custom_plan must not mutate orders");
        assert!(
            res_mp.expected.time_s_mean > res_steady.expected.time_s_mean + 0.05,
            "save-then-push ({:.3}s) should differ from steady 5.6% ({:.3}s)",
            res_mp.expected.time_s_mean,
            res_steady.expected.time_s_mean
        );
        // 1 lap at 8% save saves 0.4 L vs push; with 98.0 L for 20 laps (needs 100 L), still pits once.
        assert!(
            res_one.expected.stops_mean > 0.5,
            "1 lap of 8% saving should not cover 2.0 L shortfall: stops_mean={}",
            res_one.expected.stops_mean
        );
    }

    #[test]
    fn generate_saving_moves_adds_front_load_and_rival_gated_push_then_save_within_budget() {
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let us_car = CarSimState {
            laps: 10,
            race_time_s: 1000.0,
            fuel: 97.0, // 20 laps left at 5.0 L/lap -> needs ~3.0-4.0% save to skip splash
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        // Clean air: no rivals nearby -> front-loaded save-then-push emitted, 0 push-then-save.
        let clean_root = race(RaceLength::Laps { total: 30 }, dry(), vec![us_car.clone()]);
        let clean_sess = SearchSession::new(
            clean_root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model.clone()),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()));
        let clean_saves: Vec<&StintFuelPlan> = clean_sess
            .moves
            .iter()
            .filter_map(|m| match m {
                Move::StayOutSave { plan, .. } => Some(plan),
                _ => None,
            })
            .collect();
        assert!(clean_saves.len() <= MAX_SAVING_MOVES);
        assert!(
            clean_saves.iter().any(|p| p.is_multi_phase_in(1) && p.save_pct_at(1, 11, 11) > 1.0),
            "clean air must emit a front-loaded save-then-push candidate: {clean_saves:?}"
        );
        assert!(
            !clean_saves.iter().any(|p| p.is_multi_phase_in(1) && p.save_pct_at(1, 11, 11) < 0.1),
            "clean air must NOT emit push-then-save: {clean_saves:?}"
        );

        // Rival 1.5 s ahead -> BOTH front-loaded save-then-push AND push-then-save emitted within MAX_SAVING_MOVES.
        let close_rival = CarSimState {
            vehicle_id: 2,
            is_us: false,
            laps: 10,
            race_time_s: 998.5, // 1.5 s ahead
            fuel: 97.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..rival(medium())
        };
        let traffic_root = race(
            RaceLength::Laps { total: 30 },
            dry(),
            vec![us_car, close_rival],
        );
        let traffic_sess = SearchSession::new(
            traffic_root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()));
        let traffic_saves: Vec<&StintFuelPlan> = traffic_sess
            .moves
            .iter()
            .filter_map(|m| match m {
                Move::StayOutSave { plan, .. } => Some(plan),
                _ => None,
            })
            .collect();
        assert!(traffic_saves.len() <= MAX_SAVING_MOVES);
        assert!(
            traffic_saves
                .iter()
                .any(|p| p.is_multi_phase_in(1) && p.save_pct_at(1, 11, 11) < 0.1 && p.save_pct_at(1, 14, 14) > 1.0),
            "close rival ahead must emit push-then-save (3 push laps then save): {traffic_saves:?}"
        );
    }

    #[test]
    fn cut_stop_across_race_front_load_uses_stint1_planned_laps_not_slack_difference() {
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        // 41 laps left, 100 L tank, 5 L/lap -> push = 19 laps/stint (2 stops, 3 stints).
        // Cutting 1 stop -> 2 stints covering 41 laps (~20-21 laps/stint, ~3-5% save).
        // Even with integer slack on Stint 2, Stint 1 front-load must still be generated!
        let car = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 42 }, dry(), vec![car]);
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()));
        let cut_mp = sess.moves.iter().any(|m| match m {
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan,
            } => plan.is_multi_phase_in(1) && plan.stop_saving_when_banked,
            _ => false,
        });
        assert!(
            cut_mp,
            "2-stint CutStopAcrossRace must generate a valid Stint 1 front-loaded candidate: {:?}",
            sess.moves
        );
    }

    #[test]
    fn multiphase_simplicity_guard_demotes_noisy_front_load_in_rank_and_advisory() {
        use super::orders::PhaseBound;
        use super::super::{SavePhase, StintSaveSchedule};

        let steady_move = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        let mp_move = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: StintFuelPlan {
                by_stint: std::collections::BTreeMap::from([(
                    1,
                    StintSaveSchedule::phases(vec![
                        SavePhase {
                            save_pct: 7.0,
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
        let moves = vec![steady_move.clone(), mp_move.clone()];
        let mk_rows = |time_s: f64| {
            vec![
                RaceRow {
                    pos: 2.0,
                    place: 2.0,
                    time_s,
                    total_time_s: time_s,
                    laps: 30,
                    dry: false,
                    stops: 0,
                    ..RaceRow::default()
                };
                32
            ]
        };

        // 1. Multi-phase beats steady by only +0.4 s (tied positions) -> demoted below steady!
        let steady_rows = mk_rows(3000.0);
        let mp_noisy_rows = mk_rows(2999.6);
        let cfg = SearchConfig::default();
        let (order_noisy, _) = rank_with_demoted(
            &moves,
            &[&steady_rows, &mp_noisy_rows],
            &[None, None],
            &cfg,
            1,
        );
        assert_eq!(
            order_noisy[0], 0,
            "noisy +0.4s multi-phase win must be demoted below steady same-goal save"
        );

        // 2. Multi-phase beats steady by +2.0 s (> MULTIPHASE_MIN_GAIN_S = 1.0) -> keeps #1!
        let mp_clear_rows = mk_rows(2998.0);
        let (order_clear, _) = rank_with_demoted(
            &moves,
            &[&steady_rows, &mp_clear_rows],
            &[None, None],
            &cfg,
            1,
        );
        assert_eq!(
            order_clear[0], 1,
            "clear +2.0s multi-phase win must stay ranked #1"
        );

        // 3. Same simplicity guard applies inside `snapshot_for_root` `advisory_save` selection.
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let car = CarSimState {
            laps: 10,
            fuel: 97.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 30 }, dry(), vec![car]);
        let mut sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        );
        sess.moves = vec![Move::StayOut, steady_move.clone(), mp_move.clone()];
        sess.records = vec![
            MoveRecord {
                rows: mk_rows(3015.0),
                ..MoveRecord::default()
            },
            MoveRecord {
                rows: steady_rows.clone(),
                ..MoveRecord::default()
            },
            MoveRecord {
                rows: mp_noisy_rows,
                ..MoveRecord::default()
            },
        ];
        sess.races_done = 32;
        let snap_noisy = sess.snapshot_for_root(WakeEvent::LapFinished, 1000.0, 0, false);
        assert_eq!(
            snap_noisy.advisory_save.as_ref().map(|a| &a.r#move),
            Some(&steady_move),
            "noisy +0.4s multi-phase win must pick steady move in advisory_save"
        );
        sess.records[2].rows = mp_clear_rows;
        let snap_clear = sess.snapshot_for_root(WakeEvent::LapFinished, 1000.0, 0, false);
        assert_eq!(
            snap_clear.advisory_save.as_ref().map(|a| &a.r#move),
            Some(&mp_move),
            "clear +2.0s multi-phase win must pick multi-phase move in advisory_save"
        );
    }

    #[test]
    fn explicit_driver_order_with_opening_push_phase_replaces_plain_stay_out() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let car = CarSimState {
            laps: 5,
            fuel: 98.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 25 }, dry(), vec![car]);
        let mut orders = DriverStrategyOrders::default();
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
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders, 1);

        assert!(
            !sess.moves.iter().any(|m| matches!(m, Move::StayOut)),
            "ordered opening-push multi-phase schedule must replace plain StayOut: {:?}",
            sess.moves
        );
        let drv = sess.moves.iter().find_map(|m| match m {
            Move::StayOutSave {
                goal: SaveGoal::DriverOrder,
                plan,
            } => Some(plan),
            _ => None,
        });
        let plan = drv.expect("must emit Move::StayOutSave(DriverOrder)");
        assert!(plan.save_pct_at(1, 6, 6) < 1e-6);
        assert!((plan.save_pct_at(1, 8, 8) - 6.0).abs() < 1e-6);
        assert!(!plan.stop_saving_when_banked);
    }

    #[test]
    fn multi_phase_push_tail_blocks_advisory_adoption_and_solves_from_current_lap() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let car = CarSimState {
            laps: 12,
            fuel: 40.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 40 }, dry(), vec![car]);
        let mut orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(10)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_auto_save_adopted(true)
        .with_orders(orders, 1);

        let cut_moves: Vec<&Move> = sess
            .moves
            .iter()
            .filter(|m| {
                matches!(
                    m,
                    Move::StayOutSave {
                        goal: SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash,
                        ..
                    }
                )
            })
            .collect();
        assert!(
            !cut_moves.is_empty(),
            "push tail should still generate advisory stop-cutting candidates"
        );
        for mv in &cut_moves {
            assert!(
                sess.is_unadopted_save_move(mv),
                "stop-cutting move must remain unadopted during ordered Push tail: {mv:?}"
            );
            if let Move::StayOutSave { plan, .. } = mv {
                assert!(
                    (plan.save_pct_at(1, 13, 13) - 8.0).abs() > 0.25,
                    "push-tail candidate must solve fresh save %, not pin expired phase-0 8%: {plan:?}"
                );
            }
        }
    }

    #[test]
    fn with_stint_start_lap_after_with_orders_refreshes_burn_and_moves() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let car = CarSimState {
            laps: 27,
            fuel: 80.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 45 }, dry(), vec![car]);
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            2,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(10.0),
                    bound: Some(PhaseBound::StintLaps(5)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(search_fuel_profile()))
        .with_orders(orders, 2)
        .with_stint_start_lap(26);

        let us_car = sess.root.cars.iter().find(|c| c.is_us).unwrap();
        assert!(
            (us_car.burn_per_lap - 4.5).abs() < 1e-6,
            "root burn must refresh to 4.5 after with_stint_start_lap(26), got {}",
            us_car.burn_per_lap
        );
        assert!(
            sess.moves.iter().any(|m| matches!(
                m,
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    ..
                }
            )),
            "must rebuild DriverOrder saving move after with_stint_start_lap(26)"
        );
    }

    #[test]
    fn simplicity_guard_promotes_steady_without_promoting_stay_out_between_them() {
        use super::super::{SavePhase, StintSaveSchedule};
        use super::orders::PhaseBound;

        let mp = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: StintFuelPlan {
                by_stint: std::collections::BTreeMap::from([(
                    1,
                    StintSaveSchedule::Phases(vec![
                        SavePhase {
                            save_pct: 8.0,
                            bound: Some(PhaseBound::UntilRaceLap(15)),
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
        let stay = Move::StayOut;
        let steady = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: StintFuelPlan::single_stint(1, 5.0),
        };
        let mk = |t: f64| vec![row(1.0, t, false); 64];
        let r_mp = mk(100.0);
        let r_stay = mk(100.2);
        let r_steady = mk(100.4);
        let moves = vec![mp, stay, steady];
        let rows: Vec<&[RaceRow]> = vec![&r_mp, &r_stay, &r_steady];
        let shares = vec![None, None, None];
        let order = rank_with_demoted(&moves, &rows, &shares, &SearchConfig::default(), 1).0;
        assert_eq!(
            order,
            vec![2, 0, 1],
            "steady (2) must lead ahead of mp (0) and StayOut (1)"
        );
    }

    #[test]
    fn score_custom_plan_rejects_past_until_lap() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let car = CarSimState {
            laps: 14, // next simulated lap is 15
            fuel: 80.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 30 }, dry(), vec![car]);
        let sess = SearchSession::new(
            root,
            Arc::new(cal_5l_burn()),
            Arc::new(dry_model),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        );
        let past = CustomPlan::WithFuelTarget {
            plan: Box::new(CustomPlan::Move(Move::StayOut)),
            schedule: StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(15)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        };
        assert!(
            sess.score_custom_plan(&past).is_err(),
            "score_custom_plan must reject until_lap <= next simulated lap (15)"
        );
    }
}
