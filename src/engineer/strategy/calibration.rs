//! Stage 1: one pool of every car's laps and stops, this weekend's and Bono Cloud's, what a stop
//! costs, each class rival's hidden state (its fuel or energy, its burn, and whether its last
//! stop changed tyres), and the fits the simulator runs on: lap time, fuel or energy use, our
//! tyre wear and the passing chance.
//!
//! An energy car's energy is read: LMU sends rivals' virtual energy online. A fuel car's fuel
//! isn't (it's stuck at half the tank), so it's inferred from its stops on a small grid over its
//! burn and its fuel where that was last unknown (see [`hidden_fuel`]): no particle filter, as the
//! hidden part is one number per stop.
//!
//! The lap-time fit is one robust ridge regression on log lap time, centred on the shipped priors
//! (see [`Layout`] and [`fit_ridge`]). Each simulated race picks one of its [`DRAWS`] posterior
//! draws, so how fast Wets really are stays the same for every car and lap of that race.
//!
//! Plain Rust over the rows passed in; the derived thread feeds them.

use super::{
    Compound, CornerTyre,
    math::{
        Cholesky, KeyedRng, RngPurpose, cholesky_decompose, cholesky_sample_draws, cholesky_solve,
        huber_weight, sigmoid,
    },
    priors::{KNOT_COUNT, KNOTS, ShippedPriors, WetnessPriorCurve},
};
use crate::engineer::{
    tool::derived::fuel_save::FuelSaveProfile,
    weather::{history::step_of, scenario::normal},
};
use rand::RngExt;
use std::collections::BTreeMap;

/// A fuel car's grid: burns across its prior's ±`BURN_SPAN_SD`, never under `MIN_BURN_SHARE`
/// of its mean, by fuels from empty to full. 41 × 26 points, times 2 for each ambiguous stop
const BURN_STEPS: usize = 41;
const BURN_SPAN_SD: f64 = 4.0;
const MIN_BURN_SHARE: f64 = 0.1;
const FUEL_STEPS: usize = 26;
/// The stops replayed in full, so the grid's tyre cases stay at most 2⁴
const MAX_FOLLOWED_STOPS: usize = 4;
/// How softly "didn't run dry" cuts off, in laps of fuel: a stint's laps don't burn exactly its
/// average
const DRY_SOFTNESS_LAPS: f64 = 0.25;
/// A rival's burn spread around ours, relative: "a few percent" in the same car, wider in another
/// car of the class
const SAME_CAR_BURN_SD: f64 = 0.04;
const OTHER_CAR_BURN_SD: f64 = 0.12;
/// Without a use of ours: a tank lasting this many laps, with this relative spread. Guesses
const GUESSED_LAPS_PER_TANK: f64 = 25.0;
const GUESSED_BURN_SD: f64 = 0.3;
/// Start fuel's spread around a full tank, or around ours when we started near one, as a share of
/// the tank: in a race with stops, a rival may start well short of full
const START_FUEL_SD: f64 = 0.25;
/// Starting under this share of the tank, we fuelled for the race's distance
const PART_LOAD_SHARE: f64 = 0.85;
/// Start fuel's spread around our part load, as a share of it: the class fuels for the same
/// distance. Wider than the AI's, whose loads in 15-minute races were within about 3%
const PART_LOAD_SD: f64 = 0.08;
/// When LMU sends no tank for a car or for us. A guess: it sent rivals' at Spa
pub(crate) const UNKNOWN_TANK_L: f64 = 100.0;
/// Virtual energy's reading step: 1/255 (measured at Spa)
const ENERGY_STEP_PCT: f64 = 100.0 / 255.0;
/// The least spread of the fuel a stop adds (L), so a stop of no stationary time still weighs
const MIN_FILL_SD_L: f64 = 1.0;
/// Cross-class prior spread on refuel rate (L/s) before same-class stops are observed;
/// per-stop observation spread stays on the shipped prior (`p.refuel_rate_sd_l_per_s`).
const REFUEL_RATE_PRIOR_SD_L_PER_S: f64 = 0.25;
/// Cross-class prior spread on a 4-tyre change (s) before same-class stops are observed;
/// per-stop observation spread stays on the shipped prior (`tyre_change_sd_s`).
const TYRE_CHANGE_PRIOR_SD_S: f64 = 4.5;
/// Prior probability that a non-repair rival stop targets a full tank (`room`) rather than an
/// arbitrary partial/splash fill in `[0, room]`.
const FULL_FILL_PRIOR_WEIGHT: f64 = 0.65;
/// Prior weight on an unflagged extra stationary hold (e.g. AFK/penalty delay) beyond a full
/// tank: negligible for normal stops (`|z| <= 5`), smoothly dominates extreme unflagged stops
/// (`z > 6`) so burn inference is not pulled high by a quadratic tail or a discontinuity cliff.
const HOLD_PRIOR_WEIGHT: f64 = 1e-6;
/// Minimum stationary duration (s) for a `repaired = true` stop to use the upper-weighted
/// post-repair fuel prior instead of a uniform `[0, cap]` reset.
const REPAIR_FUEL_PRIOR_MIN_STOP_S: f64 = 20.0;
/// Post-repair fuel prior spread as a fraction of tank capacity (centred on a full tank).
const REPAIR_FUEL_SD: f64 = 0.30;
/// Shorter refuels don't give a rate
const MIN_FILL_TIME_S: f64 = 1.0;
/// A stop's pace reference: the car's clean laps within this many laps of it
const LANE_LOSS_REFERENCE_LAPS: i64 = 5;
/// Shortest plausible pit-lane loss (s): anything below this is a misread stop or damaged ref
const MIN_LANE_LOSS_S: f64 = 10.0;
/// A stop losing more than the prior plus this many of its spreads is taken as a bad reading
/// (a caution, a spin on the out lap), not as the pit lane's cost
const LANE_LOSS_MOST_SDS: f64 = 4.0;
/// Single same-class stop observation spread (s) for pit-lane loss: moderate so one unflagged
/// rival out-lap spin cannot overpower the prior
const LANE_LOSS_OBS_SD_S: f64 = 7.0;
/// Cross-class pit-lane loss spread (s): pooling other classes' stops into one summary observation
/// with variance `σ_cross² + σ_obs² / n_other` keeps uncertainty bounded even with many GT3 stops
const LANE_LOSS_CROSS_CLASS_SD_S: f64 = 6.0;
/// Floor (s) on the robust spread for lane-loss outlier rejection (`n >= 3`), wide enough to keep
/// fuel-only vs cold-tyre 4-tyre out-lap bimodality (~7–8 s) intact
const LANE_LOSS_OUTLIER_FLOOR_S: f64 = 8.0;
const LANE_LOSS_OUTLIER_SDS: f64 = 3.0;
/// Dry-slick aquaplaning cliff zone (%) in `shipped_priors.json` (5–12.5% cliff, padded to 4–15%)
const WETNESS_CLIFF_MIN_PCT: f64 = 4.0;
const WETNESS_CLIFF_MAX_PCT: f64 = 15.0;
/// Wetness tolerance (%) for `Batch::lane_loss` inside/near the dry-slick cliff vs flat stretches
const LANE_LOSS_WETNESS_CLIFF_TOL_PCT: f64 = 2.0;
const LANE_LOSS_WETNESS_FLAT_TOL_PCT: f64 = 5.0;
/// A stop this close to the rules' minimum time is taken as held to it: the minimum, not the
/// fill, set its length
const MIN_STOP_TOLERANCE_S: f64 = 1.0;

/// A session of a recording, as `race_state` names it
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub struct SessionId {
    /// `race_state.session_type`: test, practice, qualifying, warmup or race
    pub session_type: String,
    /// `race_state.session_number`
    pub number: i64,
}

/// One lap of one car. Each field names the column it comes from; the derived thread fills them
/// as `lap_stats` gains rows
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LapRow {
    pub session: SessionId,
    /// `race_state.track`
    pub track: String,
    /// `lap_stats.vehicle_id`
    pub vehicle_id: i64,
    /// `lap_stats.lap`
    pub lap: i64,
    /// `cars_now.is_player`
    pub is_player: bool,
    /// `cars_now.vehicle`
    pub car_model: String,
    /// `cars_now.vehicle_class`
    pub class: String,
    /// `lap_stats.time_s`
    pub time_s: Option<f64>,
    /// `lap_stats.complete`, `green`, `invalid`, `pit`, `refuelled` and `contact`
    pub complete: bool,
    pub green: bool,
    pub invalid: bool,
    pub pit: bool,
    pub refuelled: bool,
    pub contact: bool,
    /// Off the circuit for a second or more: at least two wheels on grass, dirt or gravel
    /// (`telemetry_wheel.surface_type`). Ours only
    pub off_track: bool,
    /// A tyre flat or a wheel detached at any time on the lap (`telemetry_wheel`). Ours only
    pub flat: bool,
    /// Within [`TRAFFIC_CLOSE_S`] of the car ahead on track, of any class, for half the lap or
    /// more (`lap_stats.close_ahead_share`, strictly over `in_pit_lane == 0` samples), for all cars
    pub held_up: bool,
    /// Non-pit-lane share of the lap within [`TRAFFIC_CLOSE_S`] of any car ahead (0–1)
    pub close_ahead_share: Option<f64>,
    /// Closely followed a same-class car on this lap (`lap_stats.same_class_close`)
    pub same_class_close: bool,
    /// Slower-class cars overtaken on track during this lap (`lap_stats.slower_cars_lapped`)
    pub slower_passed: u32,
    /// Faster-class cars that lapped this car during this lap (`lap_stats.faster_cars_passed_by`)
    pub faster_passed_by: u32,
    /// `lap_stats.front_compound` and `rear_compound`. v1 fits matched sets, so the front stands
    /// for both
    pub front_compound: Option<Compound>,
    pub rear_compound: Option<Compound>,
    /// The lap's average wetness (%): the water model's as the derived thread followed it over the
    /// lap, which rises within LMU's steps, else `lap_stats.wetness_avg_pct` (LMU's steps)
    pub wetness_avg_pct: Option<f64>,
    /// `race_state.track_c` (`session.track_temperature`) as the lap ends
    pub track_temp_c: Option<f64>,
    /// `lap_stats.fuel_start_l` and `fuel_used_l`. Only ours is read: online, a rival's is stuck
    /// at half its tank
    pub fuel_start_l: Option<f64>,
    pub fuel_used_l: Option<f64>,
    /// `lap_stats.energy_start_pct` and `energy_used_pct`. A car without virtual energy reads 0
    pub energy_start_pct: Option<f64>,
    pub energy_used_pct: Option<f64>,
    /// `lap_stats.gap_ahead_end_s`, negative in LMU's recordings and positive in other sims'. The
    /// gap at the lap's start is the car's previous lap's
    pub gap_ahead_end_s: Option<f64>,
    /// `cars_now.in_garage` as the row is written. A car in the garage reads its start energy
    pub in_garage: bool,
    /// `rules_now`'s `fuel_use_multiplier` and `tire_wear_multiplier` (`event_rule`)
    pub fuel_use_multiplier: Option<f64>,
    pub tyre_wear_multiplier: Option<f64>,
    /// `session.game_build`
    pub game_build: Option<i64>,
    /// Heavy damage at any time since the car's last stop: a `car_state.body_damage_*` zone at 2
    /// or `parts_detached`. Not a column yet; `None` when not read
    pub heavy_damage: Option<bool>,
    /// A car of a faster class passed this one during the lap, by the standings' track order.
    /// Not a column yet; `None` when not read
    pub lapped_by_faster_class: Option<bool>,
    /// The same-class car directly ahead on track as the lap began (the standings' track order
    /// and `gap_ahead`), for the passing chance. Not a column yet; `None` when not read or when
    /// there's no such car
    pub class_car_ahead: Option<CarAhead>,
    /// Our most-worn tyre's wear over the lap (%): the largest `life_start_pct − life_end_pct`
    /// of the car's four `lap_wheel_stats` rows. Ours only: a rival's wear is hidden
    pub wear_pct: Option<f64>,
    /// `lap_stats.start_s`: session time when this lap started
    pub start_s: Option<f64>,
    /// Each wheel's `lap_wheel_stats.life_start_pct` and `life_end_pct`, FL FR RL RR. Ours only
    pub wheel_life_start_pct: [Option<f64>; 4],
    pub wheel_life_end_pct: [Option<f64>; 4],
    /// Each wheel's `lap_wheel_stats.grip_force_avg_n`, FL FR RL RR. Ours only
    pub wheel_force_n: [Option<f64>; 4],
    /// Each wheel's `lap_wheel_stats.carcass_avg_c`, `surface_avg_c`, and `optimal_c`, FL FR RL RR.
    /// Ours only
    pub wheel_carcass_c: [Option<f64>; 4],
    pub wheel_surface_c: [Option<f64>; 4],
    pub wheel_optimal_c: [Option<f64>; 4],
    /// Clean-lap straight-line coast saving (%) from `lap_stats.observed_coast_save_pct`. Ours only
    pub observed_coast_save_pct: Option<f64>,
    /// True when our median upshift RPM dropped >= 400 RPM across >= 3 upshifts (`lap_stats.observed_short_shift`)
    pub observed_short_shift: bool,
    /// True when Bono fuel saving (adopted auto-save or explicit driver saving order) was active on this lap
    pub fuel_saving_active: bool,
}

/// The same-class car directly ahead of a car as a lap began
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CarAhead {
    pub vehicle_id: i64,
    /// How far behind it the car was on track
    pub gap_s: f64,
    /// Whether the car was ahead of it by the lap's end
    pub passed: bool,
}

/// One pit stop of one car
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PitStopRecord {
    pub session: SessionId,
    /// `race_state.track`
    pub track: String,
    /// `cars_now.vehicle_class`
    pub class: String,
    /// `lap_stats.vehicle_id`
    pub vehicle_id: i64,
    /// `cars_now.is_player`
    pub is_player: bool,
    /// The lap it came in on, so the laps it ran before the stop: the `stints.start_lap` of the
    /// stint it began, less one
    pub lap: i64,
    /// Time stationary: from the car's first telemetry row in the pit lane below 1 m/s to its
    /// last. The span, not the time summed under the threshold, which the speed's jitter on the
    /// jacks cuts short. LMU records no pit speed limit, so the lane's drive-through can't be
    /// taken off the pit-lane time instead. `None` when the car's rows don't show it stopped
    pub stationary_s: Option<f64>,
    /// Fuel added: the out lap's `lap_stats.fuel_start_l` less the in lap's `fuel_end_l`. Ours
    /// only: a rival's fuel is hidden
    pub fuel_added_l: Option<f64>,
    /// Energy added, the same way from `energy_start_pct` and `energy_end_pct`, for any energy car
    pub energy_added_pct: Option<f64>,
    /// The compound before the stop: `lap_stats.front_compound` of the lap before the in lap.
    /// Not the in lap's own, which is the compound at the lap's end: the standings can name the
    /// new compound as soon as the stop begins (measured at Imola), and a stop before the line
    /// falls within the in lap, so a real change would read as none
    pub compound_before: Option<Compound>,
    /// The compound after it: `lap_stats.front_compound` of the out lap
    pub compound_after: Option<Compound>,
    /// Which corners' tyres were changed, FL FR RL RR, where that's known: ours, each from its
    /// wheel's `lap_wheel_stats.life_start_pct` rising across the stop or its axle's compound
    /// changing. `None` for rivals, whose wear is stuck at 1
    pub corners_changed: Option<[bool; 4]>,
    /// Whether the stop repaired bodywork: the body damage zones (`car_state.body_damage_*`)
    /// damaged at pit entry and at 0 by the out lap's end
    pub repaired: Option<bool>,
}

/// Laps and stops from one saved recording in Bono Cloud, fetched off the UI thread
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LapDigest {
    /// The recording it came from: a digest ingested again replaces the one before
    pub source: String,
    #[serde(default)]
    pub laps: Vec<LapRow>,
    #[serde(default)]
    pub stops: Vec<PitStopRecord>,
}

impl Default for SessionId {
    fn default() -> Self {
        Self {
            session_type: String::new(),
            number: 0,
        }
    }
}

impl Default for LapRow {
    fn default() -> Self {
        Self {
            session: SessionId::default(),
            track: String::new(),
            vehicle_id: 0,
            lap: 0,
            is_player: false,
            car_model: String::new(),
            class: String::new(),
            time_s: None,
            complete: false,
            green: false,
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
            front_compound: None,
            rear_compound: None,
            wetness_avg_pct: None,
            track_temp_c: None,
            fuel_start_l: None,
            fuel_used_l: None,
            energy_start_pct: None,
            energy_used_pct: None,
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
        }
    }
}

impl Default for PitStopRecord {
    fn default() -> Self {
        Self {
            session: SessionId::default(),
            track: String::new(),
            class: String::new(),
            vehicle_id: 0,
            is_player: false,
            lap: 0,
            stationary_s: None,
            fuel_added_l: None,
            energy_added_pct: None,
            compound_before: None,
            compound_after: None,
            corners_changed: None,
            repaired: None,
        }
    }
}

/// A car as it is now, from `cars_now`
#[derive(Clone, Debug, PartialEq)]
pub struct CarNow {
    pub vehicle_id: i64,
    pub is_player: bool,
    /// `cars_now.vehicle_class`
    pub class: String,
    /// `cars_now.vehicle`
    pub car_model: Option<String>,
    /// `cars_now.laps_completed`
    pub laps_completed: i64,
    /// `stints.tank_capacity_l` (`car_state.fuel_capacity`, sent for rivals)
    pub tank_capacity_l: Option<f64>,
    /// `cars_now.energy_left_pct`; 0 for a car without virtual energy
    pub energy_left_pct: Option<f64>,
    /// `cars_now.in_garage`
    pub in_garage: bool,
    /// `cars_now.finish_status`: none while racing
    pub finish_status: Option<String>,
}

/// A value's mean and spread
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    pub mean: f64,
    pub sd: f64,
}

/// A rival's fuel (L) or energy (%) at the start of its lap in progress, and its use per lap
#[derive(Clone, Debug, PartialEq)]
pub struct RivalFuelEstimate {
    pub now: Estimate,
    pub burn_per_lap: Estimate,
    /// When its last stop may or may not have changed tyres, its fuel now in each case: the
    /// fuel a stop adds depends on how much of its time went on tyres. `None` otherwise, and for
    /// energy cars, whose energy is read
    pub now_if_tyres_kept: Option<Estimate>,
    pub now_if_tyres_changed: Option<Estimate>,
}

/// How old a rival's tyres are. Its wear is hidden, so this goes by its stops
#[derive(Clone, Debug, PartialEq)]
pub struct RivalTyreAgeEstimate {
    /// Laps since its last stop, or since the session's start with no stop seen
    pub laps_if_changed: i64,
    /// Laps since the stop before, or the session's start, for when the last stop kept them
    pub laps_if_kept: i64,
    /// The chance the last stop changed them: 1 after a compound change, or with no stop seen
    pub p_changed: f64,
}

/// A class rival's state for the simulator to start from
#[derive(Clone, Debug, PartialEq)]
pub struct RivalStartingState {
    pub vehicle_id: i64,
    /// Its fuel is virtual energy (%), read directly, else litres, inferred
    pub uses_energy: bool,
    pub fuel: RivalFuelEstimate,
    /// Its hidden fuel dates from the race's start: seen from lap 1, with no stop since
    pub on_start_fuel: bool,
    pub tyres: RivalTyreAgeEstimate,
    /// Part of its state was never seen: Bono joined after its start, a stop's fill couldn't be
    /// read, or there's no burn to start from
    pub low_confidence: bool,
}

/// Live-calibrated cold-tyre warmup parameters for this session
#[derive(Clone, Debug, PartialEq)]
pub struct WarmupModel {
    /// Per-lap deficit retention (`D_{k+1} = rho * D_k`)
    pub rho: f64,
    /// Steady-state operating temperature (°C) on dry slicks and wets
    pub t_ss_dry_c: f64,
    pub t_ss_wet_c: f64,
    /// Rack/blanket temperature (°C) of a newly fitted tyre
    pub rack_c: f64,
    /// Initial cold deficit (°C) of a newly fitted dry slick or wet tyre
    pub d0_dry_c: f64,
    pub d0_wet_c: f64,
}

impl WarmupModel {
    pub fn zero() -> Self {
        Self {
            rho: 0.70,
            t_ss_dry_c: 90.0,
            t_ss_wet_c: 52.0,
            rack_c: 90.0,
            d0_dry_c: 0.0,
            d0_wet_c: 0.0,
        }
    }

    pub fn d0_for(&self, wet: bool) -> f64 {
        if wet { self.d0_wet_c } else { self.d0_dry_c }
    }

    pub fn t_ss_for(&self, wet: bool) -> f64 {
        if wet { self.t_ss_wet_c } else { self.t_ss_dry_c }
    }

    /// Operating-window deadband (°C below `t_ss`): racing tyres reach their grip plateau around
    /// 75% of steady-state carcass temperature (`~65 C` for an `87 C` slick, `~39 C` for a `52 C`
    /// wet), so warm tyres and warmers-On blankets (`80 C`) incur zero cold-tyre penalty while
    /// genuinely cold tyres below the window lose grip steeply.
    pub fn window_c(&self, wet: bool) -> f64 {
        0.25 * self.t_ss_for(wet).max(0.0)
    }

    /// Effective cold-grip deficit (°C below the operating window) for a raw temperature deficit
    /// `deficit_c = (t_ss - carcass_c).max(0.0)`.
    pub fn cold_grip_deficit_c(&self, deficit_c: f64, wet: bool) -> f64 {
        (finite_or(Some(deficit_c), 0.0) - self.window_c(wet)).max(0.0)
    }
}

/// What a stop costs on this track in this class
#[derive(Clone, Debug, PartialEq)]
pub struct PitCosts {
    /// Pit-lane time beyond what the lap would have taken, less the time stationary, cold-tyre
    /// out lap included
    pub lane_loss_s: f64,
    /// Its spread: the shipped prior's, narrowed by this track's stops via two-tier shrinkage
    pub lane_loss_sd_s: f64,
    /// Same-class stops on this track that entered the pit-lane loss posterior
    pub lane_loss_same_class_stops: u32,
    pub refuel_rate_l_per_s: f64,
    /// One stop's spread of it
    pub refuel_rate_sd_l_per_s: f64,
    pub energy_rate_pct_per_s: f64,
    /// All four tyres, and one stop's spread of it: the class's, a fuel or an energy car's
    pub tyre_change_s: f64,
    pub tyre_change_sd_s: f64,
    /// Tyres fitted once refuelling (or recharging) ends, else during it
    pub tyres_after_fuel: bool,
    pub repair_s_per_severity: f64,
    /// The rules' shortest stop (`pit_min_duration_*`), when the session has one
    pub min_stop_s: Option<f64>,
}

type RowKey = (SessionId, i64, i64);

/// One source's laps and stops, by session, car and lap, so a row written again replaces the old
#[derive(Default)]
struct Batch {
    laps: BTreeMap<RowKey, LapRow>,
    stops: BTreeMap<RowKey, PitStopRecord>,
}

/// Every lap and stop Stage 1 learns from: this weekend's, streamed from the derived thread, and
/// Bono Cloud's digests
#[derive(Default)]
pub struct LapPool {
    weekend: Batch,
    /// By source
    history: BTreeMap<String, Batch>,
}

impl LapPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_lap(&mut self, row: LapRow) {
        let key = (row.session.clone(), row.vehicle_id, row.lap);
        self.weekend.laps.insert(key, row);
    }

    /// Inserts or updates a pit stop record. Returns `true` when the stop is new or materially
    /// changed (`repaired`, `compound_after`, `stationary_s` by > 1.5 s, or `energy_added_pct`
    /// by > 1.5%) compared to an earlier (e.g. provisional) record at the same key.
    pub fn push_stop(&mut self, stop: PitStopRecord) -> bool {
        let key = (stop.session.clone(), stop.vehicle_id, stop.lap);
        let shifted = |a: Option<f64>, b: Option<f64>, tol: f64| match (a, b) {
            (Some(x), Some(y)) => (x - y).abs() > tol,
            (None, None) => false,
            _ => true,
        };
        let material = match self.weekend.stops.get(&key) {
            None => true,
            Some(prev) => {
                prev.repaired != stop.repaired
                    || prev.compound_after != stop.compound_after
                    || shifted(prev.stationary_s, stop.stationary_s, 1.5)
                    || shifted(prev.energy_added_pct, stop.energy_added_pct, 1.5)
            }
        };
        self.weekend.stops.insert(key, stop);
        material
    }

    pub fn ingest_digest(&mut self, digest: LapDigest) {
        let mut batch = Batch::default();
        for row in digest.laps {
            batch
                .laps
                .insert((row.session.clone(), row.vehicle_id, row.lap), row);
        }
        for stop in digest.stops {
            batch
                .stops
                .insert((stop.session.clone(), stop.vehicle_id, stop.lap), stop);
        }
        self.history.insert(digest.source, batch);
    }

    /// Snapshot this weekend's live laps and stops as a persistable [`LapDigest`]
    pub fn weekend_digest(&self, source: String) -> LapDigest {
        LapDigest {
            source,
            laps: self.weekend.laps.values().cloned().collect(),
            stops: self.weekend.stops.values().cloned().collect(),
        }
    }

    /// The shipped pit costs, moved by every stop in the pool, history included: the pit-lane
    /// loss by this track's stops, and the refuel and recharge rates and the tyre time by this
    /// class's. Each is the normal posterior mean, with one stop weighed as much as the prior, so
    /// the prior counts as one more stop. (The shipped refuel and tyre spreads come from one stop;
    /// the lane loss's is wider than one stop's, but a single bad reading shouldn't outweigh the
    /// prior.) Whether tyres go on after refuelling, and the repair time, stay the prior's. The
    /// tyre time and order are the fuel cars' or, when the class `uses_energy`, the energy cars'
    pub fn estimate_pit_costs(
        &self,
        track: &str,
        class: &str,
        uses_energy: bool,
        min_stop_s: Option<f64>,
        priors: &ShippedPriors,
    ) -> PitCosts {
        self.estimate_pit_costs_with(
            track,
            class,
            uses_energy,
            min_stop_s,
            priors,
            &CornerModel::EVEN,
            &WarmupModel::zero(),
            0.0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn estimate_pit_costs_with(
        &self,
        track: &str,
        class: &str,
        uses_energy: bool,
        min_stop_s: Option<f64>,
        priors: &ShippedPriors,
        corners: &CornerModel,
        warmup: &WarmupModel,
        g_log_per_c: f64,
    ) -> PitCosts {
        let p = &priors.pit;
        let (tyre_change_s, tyre_change_sd_s, tyres_after_fuel) = match uses_energy {
            true => (
                p.energy_tyre_change_s,
                p.energy_tyre_change_sd_s,
                p.energy_tyres_after_fill,
            ),
            false => (p.tyre_change_s, p.tyre_change_sd_s, p.tyres_after_fuel),
        };
        // No spread is shipped for the recharge rate: it's taken as the refuel rate's, relative
        let energy_sd = p.energy_rate_pct_per_s * p.refuel_rate_sd_l_per_s / p.refuel_rate_l_per_s;
        let stops = || {
            self.batches()
                .flat_map(|batch| batch.stops.values().map(move |stop| (batch, stop)))
        };
        // A stop losing more than this is taken as a bad reading, not a slow pit lane
        let most_lane_loss = p.lane_loss_s + LANE_LOSS_MOST_SDS * p.lane_loss_sd_s;
        let (mut same_lane, mut other_lane) = (Vec::new(), Vec::new());
        for (batch, stop) in stops().filter(|(_, stop)| stop.track == track) {
            let Some(loss) = batch
                .lane_loss_net(stop, corners, warmup, g_log_per_c)
                .filter(|loss| *loss <= most_lane_loss)
            else {
                continue;
            };
            if stop.class == class {
                same_lane.push(loss);
            } else {
                other_lane.push(loss);
            }
        }
        let same_lane = filter_lane_loss_outliers(same_lane);
        let other_lane = filter_lane_loss_outliers(other_lane);
        let prior_prec = p.lane_loss_sd_s.powi(-2);
        let obs_var = LANE_LOSS_OBS_SD_S.powi(2);
        let obs_prec = obs_var.recip();
        let mut lane_prec = prior_prec + (same_lane.len() as f64) * obs_prec;
        let mut lane_weighted =
            prior_prec * p.lane_loss_s + obs_prec * same_lane.iter().sum::<f64>();
        if !other_lane.is_empty() {
            let n_other = other_lane.len() as f64;
            let other_mean = other_lane.iter().sum::<f64>() / n_other;
            let other_var = LANE_LOSS_CROSS_CLASS_SD_S.powi(2) + obs_var / n_other;
            let other_prec = other_var.recip();
            lane_prec += other_prec;
            lane_weighted += other_prec * other_mean;
        }
        let lane_loss_s = lane_weighted / lane_prec;
        let lane_loss_sd_s = lane_prec.sqrt().recip();

        // Stops of this class that say how long the car stood and whether it changed tyres. A
        // repair's time can't be told apart from the rest, and a stop held to the rules' minimum
        // time says nothing of how long its fill took
        let min_stop_s = min_stop_s.filter(|s| s.is_finite() && *s > 0.0);
        let read: Vec<(&PitStopRecord, f64, bool)> = stops()
            .map(|(_, stop)| stop)
            .filter(|stop| stop.class == class && stop.repaired != Some(true))
            .filter_map(|stop| Some((stop, stationary(stop)?, tyre_case(stop)?)))
            .filter(|&(_, stationary, _)| !at_minimum(stationary, min_stop_s))
            .collect();
        // The rates come from stops that kept their tyres, so all their time went on the fill
        let rate_of = |added: fn(&PitStopRecord) -> Option<f64>| -> Vec<f64> {
            read.iter()
                .filter(|&&(_, stationary, changed)| !changed && stationary >= MIN_FILL_TIME_S)
                .filter_map(|&(stop, stationary, _)| Some(added(stop)? / stationary))
                .filter(|rate| rate.is_finite() && *rate > 0.0)
                .collect()
        };
        let (refuel_rate, refuel_rate_pred_sd) = shrink_estimate(
            p.refuel_rate_l_per_s,
            REFUEL_RATE_PRIOR_SD_L_PER_S,
            &rate_of(|stop| stop.fuel_added_l),
            p.refuel_rate_sd_l_per_s,
        );
        let energy_prior_sd =
            p.energy_rate_pct_per_s * REFUEL_RATE_PRIOR_SD_L_PER_S / p.refuel_rate_l_per_s.max(1e-6);
        let (energy_rate, _energy_rate_pred_sd) = shrink_estimate(
            p.energy_rate_pct_per_s,
            energy_prior_sd,
            &rate_of(|stop| stop.energy_added_pct),
            energy_sd,
        );
        // When tyres go on after refuelling, a stop that changed them took its fill's time and
        // then the tyres'. A stop that added nothing was all tyres
        let tyres: Vec<f64> = read
            .iter()
            .filter(|&&(_, _, changed)| changed && tyres_after_fuel)
            .filter_map(|&(stop, stationary, _)| {
                let fill_time = match (stop.energy_added_pct, stop.fuel_added_l) {
                    (Some(energy), _) if energy > 0.0 => energy / energy_rate,
                    (_, Some(litres)) if litres >= 0.0 => litres / refuel_rate,
                    (Some(energy), None) if energy >= 0.0 => 0.0,
                    _ => return None,
                };
                // A stop changing some corners took that share of a whole set's time
                let corners = (stop.corners_changed)
                    .map(|c| c.iter().filter(|c| **c).count())
                    .filter(|&n| n > 0)
                    .unwrap_or(4);
                Some((stationary - fill_time) * 4.0 / corners as f64).filter(|t| *t > 0.0)
            })
            .collect();
        let (tyre_change_mean_s, tyre_change_pred_sd_s) =
            shrink_estimate(tyre_change_s, TYRE_CHANGE_PRIOR_SD_S, &tyres, tyre_change_sd_s);

        PitCosts {
            lane_loss_s,
            lane_loss_sd_s,
            lane_loss_same_class_stops: same_lane.len() as u32,
            refuel_rate_l_per_s: refuel_rate,
            refuel_rate_sd_l_per_s: refuel_rate_pred_sd,
            energy_rate_pct_per_s: energy_rate,
            tyre_change_s: tyre_change_mean_s,
            tyre_change_sd_s: tyre_change_pred_sd_s,
            tyres_after_fuel,
            repair_s_per_severity: p.repair_s_per_severity,
            min_stop_s,
        }
    }

    /// The state of each of our class rivals in `cars` that's still racing, from this weekend's
    /// laps and stops in `session`. `our_use_per_lap` is our fuel (L) or energy (%) per lap; when
    /// `None`, it's taken from our clean laps in the session
    pub fn infer_rival_states(
        &self,
        session: &SessionId,
        class: &str,
        our_use_per_lap: Option<f64>,
        costs: &PitCosts,
        cars: &[CarNow],
    ) -> Vec<RivalStartingState> {
        let ours: Vec<&LapRow> = self
            .weekend
            .laps
            .values()
            .filter(|row| row.session == *session && row.is_player && row.class == class)
            .collect();
        let us = cars
            .iter()
            .find(|car| car.is_player && car.class == class);
        let our_model = us
            .and_then(|car| car.car_model.clone())
            .or_else(|| ours.last().map(|row| row.car_model.clone()));
        let our_use = our_use_per_lap
            .filter(|u| u.is_finite() && *u > 0.0)
            .or_else(|| our_clean_use(&ours));
        let our_tank = us.and_then(|car| tank(car.tank_capacity_l));
        // Our own start, the best guess at the class's
        let our_start = ours
            .iter()
            .find(|row| row.lap == 1)
            .and_then(|row| row.fuel_start_l)
            .filter(|f| f.is_finite());

        cars.iter()
            .filter(|car| !car.is_player && car.class == class && car.racing())
            .map(|car| {
                let laps: Vec<&LapRow> = of_car(&self.weekend.laps, session, car.vehicle_id)
                    .into_iter()
                    .filter(|row| !row.in_garage)
                    .collect();
                let stops = of_car(&self.weekend.stops, session, car.vehicle_id);
                let now = car.laps_completed.max(0);
                let first_seen = laps.first().map(|row| row.lap);
                let joined_late = first_seen.map_or(now > 0, |lap| lap > 1);
                let same_car = our_model.is_some() && car.car_model == our_model;
                let uses_energy = car.energy_left_pct.is_some_and(|e| e > 0.0)
                    || laps
                        .iter()
                        .any(|row| row.energy_start_pct.is_some_and(|e| e > 0.0));

                let (fuel, p_changed, unsure) = if uses_energy {
                    let (burn, guessed) = burn_prior(our_use, same_car, 100.0);
                    let (fuel, unsure) = energy(car, &laps, burn, guessed);
                    (fuel, energy_p_changed(&stops, costs), unsure)
                } else {
                    let car_tank = tank(car.tank_capacity_l).or(our_tank);
                    let cap = car_tank.unwrap_or(UNKNOWN_TANK_L);
                    let (burn, guessed) = burn_prior(our_use, same_car, cap);
                    let start = start_prior(our_start, cap);
                    let seen_from = if joined_late {
                        first_seen.map_or(now, |lap| lap - 1)
                    } else {
                        0
                    };
                    let hidden = hidden_fuel(&stops, seen_from, now, cap, start, burn, costs);
                    let unsure = hidden.from_unknown || guessed || car_tank.is_none();
                    (hidden.fuel, hidden.p_changed, unsure)
                };
                RivalStartingState {
                    vehicle_id: car.vehicle_id,
                    uses_energy,
                    fuel,
                    on_start_fuel: !uses_energy && !joined_late && stops.is_empty(),
                    tyres: tyre_ages(&stops, now, p_changed),
                    low_confidence: unsure || joined_late,
                }
            })
            .collect()
    }

    fn batches(&self) -> impl Iterator<Item = &Batch> {
        std::iter::once(&self.weekend).chain(self.history.values())
    }
}

impl Batch {
    /// A stop's pit-lane transit loss from its in and out laps: how much longer they took than
    /// two of the car's clean warm laps around the stop, less stationary service time and less
    /// the single out-lap cold-tyre warmup cost so fuel-only and tyre-change stops measure the
    /// same pure transit loss.
    ///
    /// Read only from an ordinary stop: repaired bodywork, contact, heavy damage, garage visits,
    /// traffic hold-ups, excursions, flats, wet/dry tyre-kind switches, wetness shifts across the
    /// dry-slick aquaplaning cliff, or back-to-back stops are rejected. A pit lap never counts as
    /// green (`lap_stats`), so a caution is told from the laps either side: the lap before the in
    /// lap and the one after the out lap must both be clean and green
    fn lane_loss_net(
        &self,
        stop: &PitStopRecord,
        corners: &CornerModel,
        warmup: &WarmupModel,
        g_log_per_c: f64,
    ) -> Option<f64> {
        if stop.repaired == Some(true) {
            return None;
        }
        let stationary = stationary(stop)?;
        let row = |lap| self.laps.get(&(stop.session.clone(), stop.vehicle_id, lap));
        let stop_on = |lap| {
            self.stops
                .contains_key(&(stop.session.clone(), stop.vehicle_id, lap))
        };
        if stop_on(stop.lap - 1) || stop_on(stop.lap + 1) {
            return None;
        }
        let ordinary = |lap| {
            row(lap).filter(|r| {
                r.complete
                    && !r.in_garage
                    && !r.contact
                    && r.heavy_damage != Some(true)
                    && !r.held_up
                    && !r.off_track
                    && !r.flat
                    && r.time_s.is_some_and(|t| t.is_finite() && t > 0.0)
            })
        };
        let (in_row, out_row) = (ordinary(stop.lap)?, ordinary(stop.lap + 1)?);
        let (in_lap, out_lap) = (in_row.time_s?, out_row.time_s?);
        if !row(stop.lap - 1).is_some_and(clean_pace) || !row(stop.lap + 2).is_some_and(clean_pace)
        {
            return None;
        }
        // Require the same wet/dry tyre kind across in-lap, out-lap, and reference laps.
        // `compound_before` uses the lap before the in-lap because LMU updates standings once
        // tyres go on in a pit box before start/finish.
        let in_wet = stop
            .compound_before
            .as_ref()
            .or(in_row.front_compound.as_ref())
            .map(|c| c.wet);
        let out_wet = stop
            .compound_after
            .as_ref()
            .or(out_row.front_compound.as_ref())
            .map(|c| c.wet);
        if let (Some(a), Some(b)) = (in_wet, out_wet)
            && a != b
        {
            return None;
        }
        if let (Some(a), Some(b)) = (
            in_row.front_compound.as_ref(),
            out_row.front_compound.as_ref(),
        ) && a.wet != b.wet
        {
            return None;
        }
        let stop_wet = out_wet.or(in_wet);
        let wet_tyre = stop_wet.unwrap_or(false);
        let w_in = in_row.wetness_avg_pct.filter(|w| w.is_finite());
        let w_out = out_row.wetness_avg_pct.filter(|w| w.is_finite());
        if let (Some(wi), Some(wo)) = (w_in, w_out)
            && !wetness_compatible(wi, wo, wet_tyre)
        {
            return None;
        }
        let d0 = warmup.d0_for(wet_tyre).max(0.0);
        let d0_eff = warmup.cold_grip_deficit_c(d0, wet_tyre);
        let tyre_change_weight: f64 = match stop.corners_changed {
            Some(changed) => {
                let w = if stop.is_player {
                    &corners.weight
                } else {
                    &[0.25; 4]
                };
                (0..4).filter(|&c| changed[c]).map(|c| w[c]).sum()
            }
            None => tyre_case(stop).map_or(UNREAD_TYRE_P, f64::from),
        };
        let exclude_cold_refs = tyre_change_weight > 0.0 && d0_eff > 15.0;
        let mut clean: Vec<f64> = of_car(&self.laps, &stop.session, stop.vehicle_id)
            .into_iter()
            .filter(|row| {
                row.lap != stop.lap
                    && row.lap != stop.lap + 1
                    && (!exclude_cold_refs
                        || (row.lap != stop.lap + 2 && row.lap != stop.lap + 3))
                    && (row.lap - stop.lap).abs() <= LANE_LOSS_REFERENCE_LAPS
                    && clean_pace(row)
                    && no_incident(row)
                    && !row.held_up
                    && row.heavy_damage != Some(true)
                    && stop_wet.zip(row.front_compound.as_ref().map(|c| c.wet))
                        .is_none_or(|(a, b)| a == b)
                    && row
                        .wetness_avg_pct
                        .filter(|w| w.is_finite())
                        .is_none_or(|wr| {
                            w_in.is_none_or(|wi| wetness_compatible(wi, wr, wet_tyre))
                                && w_out.is_none_or(|wo| wetness_compatible(wo, wr, wet_tyre))
                        })
            })
            .filter_map(|row| row.time_s)
            .collect();
        let reference = median(&mut clean)?;
        let outlap_warmup_s = if g_log_per_c > 0.0 && d0_eff > 0.0 && tyre_change_weight > 0.0 {
            reference * (g_log_per_c * d0_eff * tyre_change_weight).exp_m1()
        } else {
            0.0
        };
        Some(in_lap + out_lap - 2.0 * reference - stationary - outlap_warmup_s)
            .filter(|loss| loss.is_finite() && *loss >= MIN_LANE_LOSS_S)
    }
}

/// Whether two wetness readings (%) are close enough for a pit-lane loss comparison. On dry
/// slicks, wetness inside or straddling the 4–15% aquaplaning cliff uses a tight 2% band; flat
/// dry/wet stretches and wet tyres use 5%.
fn wetness_compatible(a: f64, b: f64, wet_tyre: bool) -> bool {
    let diff = (a - b).abs();
    if wet_tyre {
        return diff <= LANE_LOSS_WETNESS_FLAT_TOL_PCT;
    }
    let in_cliff = |w: f64| (WETNESS_CLIFF_MIN_PCT..=WETNESS_CLIFF_MAX_PCT).contains(&w);
    let straddles =
        a.min(b) < WETNESS_CLIFF_MIN_PCT && a.max(b) > WETNESS_CLIFF_MAX_PCT;
    if in_cliff(a) || in_cliff(b) || straddles {
        diff <= LANE_LOSS_WETNESS_CLIFF_TOL_PCT
    } else {
        diff <= LANE_LOSS_WETNESS_FLAT_TOL_PCT
    }
}

/// Rejects extreme lane-loss outliers when `n >= 3` using a wide MAD floor so cold-tyre vs
/// fuel-only out-lap bimodality (~7–8 s) is never truncated.
fn filter_lane_loss_outliers(values: Vec<f64>) -> Vec<f64> {
    if values.len() < 3 {
        return values;
    }
    let mut sorted = values.clone();
    let Some(med) = median(&mut sorted) else {
        return values;
    };
    let mut devs: Vec<f64> = values.iter().map(|v| (v - med).abs()).collect();
    let mad = median(&mut devs).unwrap_or(0.0);
    let scale = (MAD_TO_SD * mad).max(LANE_LOSS_OUTLIER_FLOOR_S);
    let limit = LANE_LOSS_OUTLIER_SDS * scale;
    values
        .into_iter()
        .filter(|v| (v - med).abs() <= limit)
        .collect()
}

impl CarNow {
    /// Neither retired nor finished: a car retiring to the garage resets its energy
    fn racing(&self) -> bool {
        !self.in_garage && self.finish_status.as_deref().is_none_or(|s| s == "none")
    }
}

/// A fuel car's hidden fuel, and the chance its last stop changed tyres
struct HiddenFuel {
    fuel: RivalFuelEstimate,
    p_changed: f64,
    /// Its fuel wasn't seen where the grid starts: Bono joined after the session's start, or a
    /// stop's fill couldn't be read
    from_unknown: bool,
}

/// One grid point and tyre case of a fuel car's history
struct Cell {
    log_weight: f64,
    burn: f64,
    /// At the start of its lap in progress
    fuel: f64,
    /// The variance of the fuel the last replayed stop added, as the refuel rate isn't exact. A
    /// full tank is full whatever the rate, so it's 0 there
    fill_var: f64,
    /// Whether its last replayed stop changed tyres
    changed: bool,
}

/// What a fuel car's stop added, as `fill` reads it
struct Fill {
    added: f64,
    /// Of its stationary time, given the fuel it came in with and its tyre case
    log_likelihood: f64,
    /// The variance of `added` from the refuel rate's spread, no wider than the room it left in
    /// the tank: 0 for a full tank
    var: f64,
}

/// Infers a fuel car's fuel and burn on a grid: `BURN_STEPS` burns around `burn`, by
/// `FUEL_STEPS` fuels from empty to `cap` at the grid's origin. The origin is where the car's fuel
/// was last unknown: the session's start (`seen_from` = 0), the lap before Bono first saw it, or a
/// later stop whose fill can't be read (`fill_unknown`). From the session's start the fuel has the
/// prior `start`; from anywhere else it's uniform.
///
/// Each grid point replays the stops since the origin. A stop that kept its compound is replayed
/// both ways, tyres changed or not. A point is weighed by how well it fits what was seen:
/// - the car can't have run out of fuel before any stop, nor before now (a soft limit, within
///   `DRY_SOFTNESS_LAPS` of a lap's fuel);
/// - each stop's stationary time fits its tyre case and the fuel it added (see `fill`).
///
/// A grid rather than closed-form bounds, because each stop's fill depends on both the burn and
/// the fuel the car came in with. To keep it small, only the last `MAX_FOLLOWED_STOPS` stops are
/// replayed; the origin moves past older ones. Stints before the origin still cap the burn, as
/// none can have lasted longer than a full tank
fn hidden_fuel(
    stops: &[&PitStopRecord],
    seen_from: i64,
    now: i64,
    cap: f64,
    start: Estimate,
    burn: Estimate,
    costs: &PitCosts,
) -> HiddenFuel {
    // The origin moves to each stop that can't be read, and past stops too old to replay
    let followed_from = stops.len().saturating_sub(MAX_FOLLOWED_STOPS);
    let mut origin = seen_from;
    let mut origin_unread = false;
    let mut origin_stop: Option<&PitStopRecord> = None;
    for (i, stop) in stops.iter().enumerate() {
        if stop.lap <= origin {
            continue;
        }
        let unread = fill_unknown(stop, costs.min_stop_s);
        if i < followed_from || unread {
            origin = stop.lap;
            origin_unread = unread;
            origin_stop = Some(*stop);
        }
    }
    // Only the session's start has a fuel to go by. Long repair stops (stationary >= 20 s)
    // typically refuel alongside repairs, so use an upper-weighted full-tank prior while keeping
    // `from_unknown = true` so low confidence is still flagged. Elsewhere the fuel starts uniform.
    let from_start = origin == 0;
    let from_unknown = seen_from > 0 || origin_unread;
    let repair_prior = origin_stop.and_then(|stop| {
        (stop.repaired == Some(true)
            && stationary(stop).is_some_and(|s| s >= REPAIR_FUEL_PRIOR_MIN_STOP_S))
        .then_some(Estimate {
            mean: cap,
            sd: REPAIR_FUEL_SD * cap,
        })
    });
    let mut capped = Vec::new();
    let mut stint_start = seen_from;
    for stop in stops
        .iter()
        .filter(|s| s.lap > seen_from && s.lap <= origin)
    {
        capped.push((stop.lap - stint_start) as f64);
        stint_start = stop.lap;
    }
    let followed: Vec<(&PitStopRecord, Option<bool>)> = stops
        .iter()
        .filter(|stop| stop.lap > origin)
        .map(|stop| (*stop, tyre_case(stop)))
        .collect();
    let ambiguous = followed.iter().filter(|(_, case)| case.is_none()).count();

    let low = (burn.mean - BURN_SPAN_SD * burn.sd).max(MIN_BURN_SHARE * burn.mean);
    let high = burn.mean + BURN_SPAN_SD * burn.sd;
    let mut cells = Vec::new();
    for b in grid(low, high, BURN_STEPS) {
        let soft = DRY_SOFTNESS_LAPS * b;
        let burn_weight = log_normal(b, burn)
            + capped
                .iter()
                .map(|laps| log_sigmoid((cap - b * laps) / soft))
                .sum::<f64>();
        for f in grid(0.0, cap, FUEL_STEPS) {
            let start_weight = if from_start {
                start_log_weight(f, cap, start)
            } else if let Some(prior) = repair_prior {
                start_log_weight(f, cap, prior)
            } else {
                0.0
            };
            // A stop that kept its compound may have changed tyres or not: each combination of
            // those cases is one bit pattern of `cases`, all taken as equally likely before the fit
            for cases in 0..1u32 << ambiguous {
                let (mut log_weight, mut fuel, mut at) = (burn_weight + start_weight, f, origin);
                let (mut next_case, mut changed, mut fill_var) = (0, false, 0.0);
                for &(stop, case) in &followed {
                    let before = fuel - b * (stop.lap - at) as f64;
                    log_weight += log_sigmoid(before / soft);
                    changed = case.unwrap_or_else(|| {
                        next_case += 1;
                        (cases >> (next_case - 1)) & 1 == 1
                    });
                    let before = before.max(0.0);
                    let stop_fill =
                        fill(stationary(stop).unwrap_or(0.0), before, cap, changed, costs);
                    log_weight += stop_fill.log_likelihood;
                    fuel = (before + stop_fill.added).min(cap);
                    fill_var = stop_fill.var;
                    at = stop.lap;
                }
                let left = fuel - b * (now - at).max(0) as f64;
                log_weight += log_sigmoid(left / soft);
                cells.push(Cell {
                    log_weight,
                    burn: b,
                    fuel: left.clamp(0.0, cap),
                    fill_var,
                    changed,
                });
            }
        }
    }

    let top = cells
        .iter()
        .map(|c| c.log_weight)
        .fold(f64::NEG_INFINITY, f64::max);
    let weights: Vec<f64> = cells.iter().map(|c| (c.log_weight - top).exp()).collect();
    let fuel_where = |keep: bool| -> Option<Estimate> {
        over_cells(&cells, &weights, |c| {
            (c.changed == keep).then_some((c.fuel, c.fill_var))
        })
    };
    let now_fuel = over_cells(&cells, &weights, |c| Some((c.fuel, c.fill_var))).unwrap_or(start);
    let burn_per_lap = over_cells(&cells, &weights, |c| Some((c.burn, 0.0))).unwrap_or(burn);
    let last_ambiguous = followed.last().is_some_and(|(_, case)| case.is_none());
    let (kept, changed) = if last_ambiguous {
        (fuel_where(false), fuel_where(true))
    } else {
        (None, None)
    };
    let p_changed = match (followed.last(), stops.last()) {
        (Some((_, Some(known))), _) => f64::from(*known),
        (Some((_, None)), _) => over_cells(&cells, &weights, |c| Some((f64::from(c.changed), 0.0)))
            .map_or(0.5, |e| e.mean),
        // The last stop set the origin: its fill, and so its tyres, couldn't be read
        (None, Some(stop)) => tyre_case(stop).map_or(0.5, f64::from),
        (None, None) => 1.0,
    };
    HiddenFuel {
        fuel: RivalFuelEstimate {
            now: now_fuel,
            burn_per_lap,
            now_if_tyres_kept: kept.filter(|_| changed.is_some()),
            now_if_tyres_changed: changed.filter(|_| kept.is_some()),
        },
        p_changed,
        from_unknown,
    }
}

/// A fuel car's start fuel before anything is seen of it: around ours, or a full tank when ours
/// isn't known
fn start_prior(our_start: Option<f64>, cap: f64) -> Estimate {
    let mean = our_start.map_or(cap, |f| f.clamp(0.0, cap));
    let sd = if mean < PART_LOAD_SHARE * cap {
        // No narrower than half a step of the fuel grid, or a small load would snap to its
        // nearest point
        (PART_LOAD_SD * mean).max(cap / (FUEL_STEPS - 1) as f64 / 2.0)
    } else {
        START_FUEL_SD * cap
    };
    Estimate { mean, sd }
}

/// A start-fuel grid point's prior weight (log, less a constant shared by every point): the
/// prior's density over the point's share of the grid. A car can't start with more than its tank
/// holds, so the prior's mass above the tank is a full tank: it all goes to the top point. Cut off
/// at the tank instead, a prior centred on a full tank would read every car's start well short of
/// full
fn start_log_weight(f: f64, cap: f64, start: Estimate) -> f64 {
    let step = cap / (FUEL_STEPS - 1) as f64;
    let density = log_normal(f, start);
    if f < cap {
        return density + step.ln();
    }
    // The top point's half cell, and everything above it, in the same units as the density
    let sd = start.sd.max(f64::MIN_POSITIVE);
    let above = log_phi((start.mean - cap) / sd) + (sd * (2.0 * std::f64::consts::PI).sqrt()).ln();
    let half_cell = density + (step / 2.0).ln();
    let top = half_cell.max(above);
    top + ((half_cell - top).exp() + (above - top).exp()).ln()
}

/// Reads a fuel car's stop, given the fuel it came in with (`before`) and whether it changed
/// tyres, via a two-component generative mixture over fuel added:
/// - Component 1 (`FULL_FILL_PRIOR_WEIGHT`): driver targets a full tank (`room`), so observed
///   fuel added is `Normal(room, sd)`.
/// - Component 2 (`1 - FULL_FILL_PRIOR_WEIGHT`): driver targets a partial/splash fill
///   `u ~ Uniform(0, room)` convolved with `Normal(0, sd)`.
///
/// When `changed && costs.tyres_after_fuel`, tyre-change timing uncertainty (`tyre_change_sd_s`)
/// propagates directly into `sd`.
fn fill(stationary: f64, before: f64, cap: f64, changed: bool, costs: &PitCosts) -> Fill {
    let ll_tyre = if changed {
        log_phi((stationary - costs.tyre_change_s) / costs.tyre_change_sd_s.max(1e-6))
    } else {
        0.0
    };
    let fuel_time = if changed && costs.tyres_after_fuel {
        stationary - costs.tyre_change_s
    } else {
        stationary
    };
    let rate = costs.refuel_rate_l_per_s.max(1e-6);
    let ft_pos = fuel_time.max(0.0);
    let added_obs = fuel_time * rate;
    let var_rate = (ft_pos * costs.refuel_rate_sd_l_per_s).powi(2);
    let var_tyre = if changed && costs.tyres_after_fuel {
        (costs.tyre_change_sd_s * rate).powi(2)
    } else {
        0.0
    };
    let sd = (var_rate + var_tyre).sqrt().max(MIN_FILL_SD_L);
    let room = (cap - before).max(0.0);
    let norm_const = (sd * (2.0 * std::f64::consts::PI).sqrt()).ln();
    let hold_scale = cap.max(MIN_FILL_SD_L);
    let log_c3 = HOLD_PRIOR_WEIGHT.ln()
        - hold_scale.ln()
        - (added_obs - room).max(0.0) / hold_scale
        + log_norm_cdf((added_obs - room) / sd);
    if room <= 1e-3 {
        let log_c1 = log_normal(added_obs, Estimate { mean: 0.0, sd }) - norm_const;
        return Fill {
            added: 0.0,
            log_likelihood: ll_tyre + logsumexp2(log_c1, log_c3),
            var: 0.0,
        };
    }
    let log_c1 = FULL_FILL_PRIOR_WEIGHT.ln()
        + log_normal(added_obs, Estimate { mean: room, sd })
        - norm_const;
    let log_p_in = log_norm_cdf_diff((room - added_obs) / sd, -added_obs / sd);
    let log_c2 = (1.0 - FULL_FILL_PRIOR_WEIGHT).ln() - room.ln() + log_p_in;
    let log_full = logsumexp2(log_c1, log_c3);
    let log_mix = logsumexp2(log_full, log_c2);
    let p_full_post = (log_full - log_mix).exp().clamp(0.0, 1.0);
    let mu_1 = room;
    let mu_2 = added_obs.clamp(0.0, room);
    let spread_2 = sd.min(room - mu_2).min(mu_2).max(0.0);
    let added = (p_full_post * mu_1 + (1.0 - p_full_post) * mu_2).clamp(0.0, room);
    let var = p_full_post * (mu_1 - added).powi(2)
        + (1.0 - p_full_post) * ((mu_2 - added).powi(2) + spread_2 * spread_2);
    Fill {
        added,
        log_likelihood: ll_tyre + log_mix,
        var: var.max(0.0),
    }
}

/// An energy car's energy, read directly: at the end of its last completed lap when that lap's
/// row is in, else the live reading. Its use per lap is the mean of its clean laps', else
/// `prior`. Also whether the estimate is unsure: there's no reading at all, or no clean lap and
/// the prior is a guess
fn energy(
    car: &CarNow,
    laps: &[&LapRow],
    prior: Estimate,
    guessed: bool,
) -> (RivalFuelEstimate, bool) {
    let used: Vec<f64> = laps
        .iter()
        .filter(|row| clean_use(row))
        .filter_map(|row| row.energy_used_pct)
        .filter(|u| u.is_finite() && *u > 0.0)
        .collect();
    let burn_per_lap = match estimate(used.iter().map(|&u| (1.0, u, 0.0))) {
        Some(e) => {
            let n = used.len() as f64;
            Estimate {
                mean: e.mean,
                // A reading's step spreads over the laps
                sd: (e.sd / n.sqrt()).max(ENERGY_STEP_PCT / n),
            }
        }
        None => prior,
    };
    // An older row would be laps out of date
    let last_lap = laps
        .iter()
        .find(|row| row.lap == car.laps_completed)
        .and_then(|row| Some(row.energy_start_pct? - row.energy_used_pct?))
        .filter(|e| e.is_finite());
    let reading = last_lap.or(car.energy_left_pct.filter(|e| e.is_finite()));
    let fuel = RivalFuelEstimate {
        now: Estimate {
            mean: reading.unwrap_or(100.0).clamp(0.0, 100.0),
            sd: if reading.is_some() {
                ENERGY_STEP_PCT
            } else {
                START_FUEL_SD * 100.0
            },
        },
        burn_per_lap,
        now_if_tyres_kept: None,
        now_if_tyres_changed: None,
    };
    (fuel, reading.is_none() || used.is_empty() && guessed)
}

/// The chance an energy car's last stop changed tyres. The energy it added is read, so its fill
/// time is known, and whatever time is left over went on tyres. Each case's expected stationary
/// time is compared with the measured one, within one stop's tyre spread. A repair or the rules'
/// minimum stop time also take up time, so such a stop says nothing either way
fn energy_p_changed(stops: &[&PitStopRecord], costs: &PitCosts) -> f64 {
    let Some(stop) = stops.last() else {
        return 1.0;
    };
    if let Some(known) = tyre_case(stop) {
        return f64::from(known);
    }
    if fill_unknown(stop, costs.min_stop_s) {
        return 0.5;
    }
    let (Some(stationary), Some(added)) = (stationary(stop), stop.energy_added_pct) else {
        return 0.5;
    };
    let fill_time = added.max(0.0) / costs.energy_rate_pct_per_s;
    let with_tyres = if costs.tyres_after_fuel {
        fill_time + costs.tyre_change_s
    } else {
        fill_time.max(costs.tyre_change_s)
    };
    let log_density =
        |expected: f64| -0.5 * ((stationary - expected) / costs.tyre_change_sd_s).powi(2);
    sigmoid(log_density(with_tyres) - log_density(fill_time))
}

fn tyre_ages(stops: &[&PitStopRecord], now: i64, p_changed: f64) -> RivalTyreAgeEstimate {
    let mut laps = stops.iter().rev().map(|stop| stop.lap);
    let (last, before) = (laps.next(), laps.next());
    RivalTyreAgeEstimate {
        laps_if_changed: (now - last.unwrap_or(0)).max(0),
        laps_if_kept: (now - before.unwrap_or(0)).max(0),
        p_changed,
    }
}

/// Whether a stop changed tyres, where that's known: told, or the compound changed
fn tyre_case(stop: &PitStopRecord) -> Option<bool> {
    stop.corners_changed
        .map(|c| c.contains(&true))
        .or(match (&stop.compound_before, &stop.compound_after) {
            (Some(before), Some(after)) if before.name != after.name => Some(true),
            _ => None,
        })
}

fn stationary(stop: &PitStopRecord) -> Option<f64> {
    stop.stationary_s
        .filter(|s| s.is_finite())
        .map(|s| s.max(0.0))
}

/// A stop whose fill can't be read from its stationary time: there's none, a repair took part
/// of it, or the car was held for the rules' minimum stop time, however little it took on
fn fill_unknown(stop: &PitStopRecord, min_stop_s: Option<f64>) -> bool {
    stationary(stop).is_none_or(|s| at_minimum(s, min_stop_s)) || stop.repaired == Some(true)
}

/// Whether a stop's stationary time is the rules' minimum, within `MIN_STOP_TOLERANCE_S`
fn at_minimum(stationary: f64, min_stop_s: Option<f64>) -> bool {
    min_stop_s.is_some_and(|min| stationary <= min + MIN_STOP_TOLERANCE_S)
}

/// A rival's burn prior: ours, a few percent either way in the same car and wider in another.
/// Without ours, a guess from the tank (`full`), and whether it's that guess
fn burn_prior(our_use: Option<f64>, same_car: bool, full: f64) -> (Estimate, bool) {
    match our_use {
        Some(mean) => {
            let share = if same_car {
                SAME_CAR_BURN_SD
            } else {
                OTHER_CAR_BURN_SD
            };
            (
                Estimate {
                    mean,
                    sd: share * mean,
                },
                false,
            )
        }
        None => {
            let mean = full / GUESSED_LAPS_PER_TANK;
            (
                Estimate {
                    mean,
                    sd: GUESSED_BURN_SD * mean,
                },
                true,
            )
        }
    }
}

/// Our use per lap from our clean push laps: energy (%) on an energy car, else fuel (L).
/// Excludes observed saving / short-shift laps when push laps exist; otherwise reconstructs a
/// push-equivalent burn capped at 15% observed coast saving.
fn our_clean_use(ours: &[&LapRow]) -> Option<f64> {
    let energy_car = ours
        .iter()
        .any(|row| row.energy_start_pct.is_some_and(|e| e > 0.0));
    let extract = |row: &LapRow| {
        if energy_car {
            row.energy_used_pct
        } else {
            row.fuel_used_l
        }
        .filter(|u| u.is_finite() && *u > 0.0)
    };
    let mut push: Vec<f64> = ours
        .iter()
        .filter(|row| clean_use(row) && !is_saving_lap(row))
        .filter_map(|row| extract(row))
        .collect();
    if let Some(med) = median(&mut push) {
        return Some(med);
    }
    let mut reconstructed: Vec<f64> = ours
        .iter()
        .filter(|row| clean_use(row) && is_saving_lap(row))
        .filter_map(|row| {
            let used = extract(row)?;
            let frac = row
                .observed_coast_save_pct
                .filter(|v| v.is_finite() && *v > 0.0)
                .map_or(0.0, |v| (v / 100.0).min(RECONSTRUCT_MAX_SAVE_FRAC));
            Some(used / (1.0 - frac))
        })
        .collect();
    median(&mut reconstructed)
}

/// Prior mean and SD of driver lift-and-coast execution efficiency `η ∈ [0, 1]`.
pub const ETA_PRIOR_MEAN: f64 = 0.5;
pub const ETA_PRIOR_SD: f64 = 0.3;
/// Straight-line coast save (%) above which an unrequested lap counts as silent driver saving.
const SILENT_SAVE_COAST_PCT: f64 = 1.5;
/// Straight-line coast save (%) below which a `fuel_saving_active` lap counts as unheeded push.
const UNHEEDED_SAVE_COAST_PCT: f64 = 1.0;
/// Minimum clean straight-line coast save (%) required to update driver execution efficiency `η`.
const ETA_MIN_COAST_SAVE_PCT: f64 = 1.5;
/// Maximum observed coast-saving fraction used when reconstructing Lap-1 push burn.
const RECONSTRUCT_MAX_SAVE_FRAC: f64 = 0.15;
/// Weight for reconstructed Lap-1 saving laps in `fit_use` when no push laps or game burn exist.
const RECONSTRUCT_USE_WEIGHT: f64 = 0.25;
/// Fallback LiCo time cost (s per % saved) for `η` shrinkage when no `FuelSaveProfile` is passed.
const FALLBACK_IDEAL_S_PER_PCT: f64 = 0.04;
const FALLBACK_FIXED_S_PER_PCT: f64 = 0.16;
const ETA_OBS_SD_MIN: f64 = 0.25;

/// Whether a player lap shows observed fuel/VE saving (straight-line coasting or short-shifting)
/// that must be excluded from push `fit_use`, `fit_laps`, and `damage_residual_s`.
///
/// - Silent driver saving (`observed_coast_save_pct > 1.5%` or `observed_short_shift`, even when
///   `fuel_saving_active == false`) is excluded.
/// - Unheeded Bono saving (`fuel_saving_active == true`, `observed_coast_save_pct < 1.0%` and
///   `!observed_short_shift`) is NOT excluded so it counts as a push lap.
pub(crate) fn is_saving_lap(row: &LapRow) -> bool {
    if !row.is_player {
        return false;
    }
    if row.observed_short_shift {
        return true;
    }
    let coast = row
        .observed_coast_save_pct
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    if row.fuel_saving_active {
        coast >= UNHEEDED_SAVE_COAST_PCT
    } else {
        coast > SILENT_SAVE_COAST_PCT
    }
}

fn tank(capacity: Option<f64>) -> Option<f64> {
    capacity.filter(|c| c.is_finite() && *c > 0.0)
}

/// A lap whose fuel or energy use is the car's own: complete, out of the pits and garage
fn clean_use(row: &LapRow) -> bool {
    row.complete && !row.pit && !row.refuelled && !row.in_garage
}

/// A lap whose time is the car's pace
fn clean_pace(row: &LapRow) -> bool {
    clean_use(row) && row.green && !row.invalid && row.time_s.is_some()
}

/// A lap without a knock, an excursion or a flat tyre, any of which costs time and tread that
/// aren't the car's usual
fn no_incident(row: &LapRow) -> bool {
    !row.contact && !row.off_track && !row.flat
}

/// One of our laps whose tyre wear is the tyres' own: a puncture empties a tyre in one lap
fn clean_wear(row: &LapRow) -> bool {
    row.is_player && clean_use(row) && row.green && no_incident(row)
}

/// One car's rows of a session, by lap
fn of_car<'a, T>(map: &'a BTreeMap<RowKey, T>, session: &SessionId, vehicle: i64) -> Vec<&'a T> {
    let key = |lap| (session.clone(), vehicle, lap);
    map.range(key(i64::MIN)..=key(i64::MAX))
        .map(|(_, value)| value)
        .collect()
}

/// The normal posterior mean of a prior and observations with one spread each; the prior where
/// there are none
fn shrink(prior: f64, prior_sd: f64, observed: &[f64], observed_sd: f64) -> f64 {
    let observed: Vec<f64> = observed.iter().copied().filter(|x| x.is_finite()).collect();
    if observed.is_empty() {
        return prior;
    }
    let (wp, wo) = (prior_sd.powi(-2), observed_sd.powi(-2));
    (wp * prior + wo * observed.iter().sum::<f64>()) / (wp + wo * observed.len() as f64)
}

/// Normal-normal posterior mean and predictive SD for a new observation given cross-class
/// `prior_sd` and per-observation `obs_sd`.
fn shrink_estimate(prior_mean: f64, prior_sd: f64, observed: &[f64], obs_sd: f64) -> (f64, f64) {
    let observed: Vec<f64> = observed.iter().copied().filter(|x| x.is_finite()).collect();
    let (wp, wo) = (prior_sd.powi(-2), obs_sd.powi(-2));
    let post_prec = wp + wo * observed.len() as f64;
    let mean = if observed.is_empty() {
        prior_mean
    } else {
        (wp * prior_mean + wo * observed.iter().sum::<f64>()) / post_prec
    };
    let pred_sd = (post_prec.recip() + obs_sd.powi(2)).sqrt();
    (mean, pred_sd)
}

/// The weighted mean and spread of `(weight, value, variance)` points, where each point's value
/// itself has a spread: the total variance is the values' spread about the mean plus the mean of
/// their own variances. `None` without weight
fn estimate(points: impl Iterator<Item = (f64, f64, f64)>) -> Option<Estimate> {
    let (mut sw, mut sx, mut sxx, mut sv) = (0.0, 0.0, 0.0, 0.0);
    for (w, x, var) in points {
        sw += w;
        sx += w * x;
        sxx += w * x * x;
        sv += w * var;
    }
    (sw > 0.0).then(|| {
        let mean = sx / sw;
        Estimate {
            mean,
            sd: ((sxx / sw - mean * mean).max(0.0) + sv / sw).sqrt(),
        }
    })
}

/// The estimate of a value over the grid's cells, each weighed by its likelihood. `value` gives a
/// cell's value and its own variance, or `None` to leave the cell out
fn over_cells(
    cells: &[Cell],
    weights: &[f64],
    value: impl Fn(&Cell) -> Option<(f64, f64)>,
) -> Option<Estimate> {
    estimate(
        cells
            .iter()
            .zip(weights)
            .filter_map(|(cell, &w)| value(cell).map(|(x, var)| (w, x, var))),
    )
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    })
}

/// `n` evenly spaced points from `low` to `high`
fn grid(low: f64, high: f64, n: usize) -> impl Iterator<Item = f64> {
    (0..n).map(move |i| low + (high - low) * i as f64 / (n - 1) as f64)
}

/// A normal log density, less its constant
fn log_normal(x: f64, e: Estimate) -> f64 {
    -0.5 * ((x - e.mean) / e.sd.max(f64::MIN_POSITIVE)).powi(2)
}

/// `ln(sigmoid(x))`, without underflow far out
fn log_sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        -(-x).exp().ln_1p()
    } else {
        x - x.exp().ln_1p()
    }
}

/// `ln Φ(z)`, the normal CDF taken as the logistic `sigmoid(1.702 z)` (off by under 0.01)
fn log_phi(z: f64) -> f64 {
    log_sigmoid(1.702 * z)
}

/// Scaled complementary error function `erfcx(x) = exp(x^2) * erfc(x)` for `x >= 0`.
/// Uses Abramowitz & Stegun 7.1.26 for `x < 2` and the Laplace continued fraction for `x >= 2`,
/// remaining finite and accurate across the entire real half-line without tail underflow.
fn erfcx(x: f64) -> f64 {
    let x = x.max(0.0);
    if x < 2.0 {
        let t = 1.0 / (1.0 + 0.3275911 * x);
        t * (0.254829592
            + t * (-0.284496736
                + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))))
    } else {
        let mut cf = x;
        for k in (1..=20).rev() {
            cf = x + (0.5 * k as f64) / cf;
        }
        0.5 * std::f64::consts::FRAC_2_SQRT_PI / cf
    }
}

/// `ln Φ(z)` for the standard normal CDF with true Gaussian tail decay (no underflow far out).
fn log_norm_cdf(z: f64) -> f64 {
    if z <= 0.0 {
        let x = -z * std::f64::consts::FRAC_1_SQRT_2;
        -std::f64::consts::LN_2 - 0.5 * z * z + erfcx(x).max(f64::MIN_POSITIVE).ln()
    } else {
        let x = z * std::f64::consts::FRAC_1_SQRT_2;
        let tail = 0.5 * (-0.5 * z * z).exp() * erfcx(x);
        (-tail.min(1.0 - f64::EPSILON)).ln_1p()
    }
}

/// `ln(Φ(hi) - Φ(lo))` for `hi > lo` under the standard normal CDF, cancellation-free in both
/// tails and across `0`.
fn log_norm_cdf_diff(hi: f64, lo: f64) -> f64 {
    if hi <= lo {
        return f64::NEG_INFINITY;
    }
    if lo >= 0.0 {
        return log_norm_cdf_diff(-lo, -hi);
    }
    if hi <= 0.0 {
        let lhi = log_norm_cdf(hi);
        let llo = log_norm_cdf(lo);
        let d = llo - lhi;
        if d >= 0.0 {
            return f64::NEG_INFINITY;
        }
        lhi + (-d.exp_m1()).ln()
    } else {
        let p_out = log_norm_cdf(-hi).exp() + log_norm_cdf(lo).exp();
        (-p_out.min(1.0 - f64::EPSILON)).ln_1p()
    }
}

fn logsumexp2(a: f64, b: f64) -> f64 {
    let top = a.max(b);
    if top.is_infinite() {
        return top;
    }
    top + ((a - top).exp() + (b - top).exp()).ln()
}

// Stage 1.3: the fits

/// Draws of the fitted parameters; each simulated race picks one and keeps it for every car and
/// lap
pub const DRAWS: usize = 32;
/// Our tyres are changed before the most-worn one's tread left (`life_left_pct`) falls to this.
/// A guess until it's tuned
pub const WEAR_FLOOR_PCT: f64 = 10.0;
/// The draw index that reads the posterior mean instead of a draw
pub const MEAN_DRAW: usize = usize::MAX;
/// A corner's pace weight and wear ratio are shrunk toward even by this many laps' worth
const CORNER_PSEUDO_LAPS: f64 = 5.0;
/// Below this wetness (%) a lap's wear is a dry one, for a used tyre's laps in the lap-time fit
const DRY_WEAR_WETNESS_PCT: f64 = 5.0;
/// A wheel whose life starts the out lap at or above this (%) took a new tyre
pub(crate) const NEW_TYRE_LIFE_PCT: f64 = 99.0;

/// How a track uses each corner, FL FR RL RR, from our laps this weekend
#[derive(Clone, Debug, PartialEq)]
pub struct CornerModel {
    /// Pace weight: each corner's share of the four tyres' grip force, summing to 1. Grip lost at
    /// a corner costs lap time in proportion
    pub weight: [f64; 4],
    /// Each corner's wear over the most-worn corner's, the largest exactly 1
    pub wear_ratio: [f64; 4],
}

impl CornerModel {
    /// Every corner alike: a matched set as one tyre
    pub const EVEN: Self = Self {
        weight: [0.25; 4],
        wear_ratio: [1.0; 4],
    };

    /// Laps of grip age each corner gains per lap: its wear ratio over the weighted mean ratio,
    /// so a matched set ages one lap a lap
    pub fn age_rate(&self) -> [f64; 4] {
        let mean: f64 = (0..4).map(|c| self.weight[c] * self.wear_ratio[c]).sum();
        if !(mean.is_finite() && mean > 0.0) {
            return [1.0; 4];
        }
        self.wear_ratio.map(|r| r / mean)
    }
}

/// A lap on a set that may be mixed, as [`FittedCalibration::set_lap_time_s`] reads it
#[derive(Clone, Copy, Debug)]
pub struct SetConditions<'a> {
    pub tyres: &'a [CornerTyre; 4],
    /// The track's wetness, 0 to 1
    pub wetness: f64,
    /// Fuel (L), or energy (%), at the lap's start
    pub load: f64,
    /// Faster-class cars that lapped this car during the lap (non-negative count)
    pub faster_passed_by: f64,
    /// Slower-class cars overtaken during the lap (non-negative count)
    pub slower_passed: f64,
    pub track_c: f64,
}

/// A set's corners by compound: each distinct compound with its corners' summed pace weight `W`
/// (over all four's) and their weighted grip age `ā` (laps, each corner's at `rate`), in corner
/// order. A lap's log time is `Σ W·ln T(compound, ā)`, as `ln T` is linear in a compound's terms
pub(crate) fn compound_groups<'a>(
    tyres: &'a [CornerTyre; 4],
    weight: &[f64; 4],
    rate: &[f64; 4],
) -> Vec<(&'a Compound, f64, f64)> {
    let total: f64 = weight.iter().sum();
    let even = !(total.is_finite() && total > 0.0);
    let w = |c: usize| if even { 0.25 } else { weight[c] / total };
    let mut groups: Vec<(&Compound, f64, f64, f64, usize)> = Vec::with_capacity(2);
    for (c, tyre) in tyres.iter().enumerate() {
        let age = rate[c] * age_laps(tyre.laps);
        let same = |k: &Compound| {
            k.wet == tyre.compound.wet && k.name.eq_ignore_ascii_case(&tyre.compound.name)
        };
        match groups.iter_mut().find(|g| same(g.0)) {
            Some(g) => {
                g.1 += w(c);
                g.2 += w(c) * age;
                g.3 += age;
                g.4 += 1;
            }
            None => groups.push((&tyre.compound, w(c), w(c) * age, age, 1)),
        }
    }
    groups
        .into_iter()
        .map(|(k, weight, weighted_age, age, n)| {
            let mean = if weight > 0.0 {
                weighted_age / weight
            } else {
                age / n as f64
            };
            (k, weight, mean)
        })
        .collect()
}

/// A tyre's laps as an age: 0 when it isn't a finite number of laps or more
fn age_laps(laps: f64) -> f64 {
    if laps.is_finite() { laps.max(0.0) } else { 0.0 }
}

/// What the fit needs besides the pool
#[derive(Clone, Debug)]
pub struct FitContext {
    /// The session predicted for: each car's pace is its level in it
    pub session: SessionId,
    /// `race_state.track`: other tracks' laps weigh less
    pub track: String,
    /// Our class (`cars_now.vehicle_class`): only its laps are fitted
    pub class: String,
    /// `session.game_build`: other builds' laps weigh less
    pub game_build: Option<i64>,
    /// `cars_now`: who we are, our tank, and our class rivals' hidden state
    pub cars: Vec<CarNow>,
    /// The compounds we can fit (`LmuPit::read()`), fitted whether the pool has laps on them or not
    pub compounds: Vec<Compound>,
    /// Our `mEstimatedLapTime`: the dry base pace while our class has no laps on this track. Taken
    /// (our assumption) as a clear lap on fresh tyres at half a tank and the current track
    /// temperature
    pub estimated_lap_time_s: Option<f64>,
    /// `race_state.track_c` now
    pub track_temp_c: Option<f64>,
    /// `race_state.air_c` now
    pub air_temp_c: Option<f64>,
    /// `rules_now`'s `tire_warmers` rule (`Some(true)` on, `Some(false)` off, `None` unknown)
    pub tire_warmers: Option<bool>,
    /// `stints.game_fuel_per_lap_l`, or `game_energy_per_lap_pct` in an energy class: our use while
    /// there are no laps to read it from
    pub game_use_per_lap: Option<f64>,
    /// `rules_now`'s multipliers this session
    pub fuel_use_multiplier: Option<f64>,
    pub tyre_wear_multiplier: Option<f64>,
    /// The rules' shortest stop (`pit_min_duration_*`)
    pub min_stop_s: Option<f64>,
    pub live_damage: Option<LiveDamageInput>,
}

/// Our damage as the derived thread sees it now
#[derive(Clone, Debug, PartialEq)]
pub struct LiveDamageInput {
    /// Bodywork damage a repair mends: a `car_state.body_damage_*` zone at 1 or more
    pub has_bodywork_damage: bool,
    /// Summed bodywork damage severity across reported zones (0 when undamaged)
    pub body_severity: u32,
    /// `car_state.parts_detached`: our damaged laps are too far from our pace to fit
    pub parts_detached: bool,
    /// Pilot order (`DriverStrategyOrders::ignore_damage_pace_loss`) suppressing `damage_residual_s`
    pub ignore_pace_loss: bool,
    /// The lap it began on. Later complete laps are damaged laps; this one is only partly
    pub since_lap: i64,
    /// The lap it last got worse (or was partly repaired) on, `since_lap` until then: only laps
    /// after it show what today's damage costs
    pub changed_lap: i64,
    /// Our clean time in each sector of the lap (`sectors_now.best_s`)
    pub clean_sector_s: Vec<f64>,
    /// This lap's sectors completed so far (`standing_sector.current_lap`)
    pub current_sector_s: Vec<f64>,
    /// How far into this lap the impact came (s), negative when before it:
    /// `cars_now.lap_elapsed_s − last_impact_ago_s`. Only the sectors started after it are read
    pub impact_into_lap_s: Option<f64>,
}

/// What a lap's time depends on besides its car. A negative or non-finite load or tyre age is
/// read as 0, and a non-finite track temperature as [`TRACK_REF_C`]
#[derive(Clone, Debug)]
pub struct LapConditions<'a> {
    pub compound: &'a Compound,
    /// The track's wetness, 0 to 1 (`weather::STEPS`' scale)
    pub wetness: f64,
    /// Laps on the set at the lap's start × the tyre-wear multiplier
    pub tyre_age: f64,
    /// Fuel (L), or energy (%) in an energy class, at the lap's start
    pub load: f64,
    /// Faster-class cars that lapped this car during the lap (non-negative count)
    pub faster_passed_by: f64,
    /// Slower-class cars overtaken during the lap (non-negative count)
    pub slower_passed: f64,
    pub track_c: f64,
}

/// `P(pass this lap) = sigmoid(intercept + per_pace_delta_s × pace delta)` on this track, for a
/// car close behind a same-class car, the pace delta in seconds per lap in its favour
#[derive(Clone, Debug, PartialEq)]
pub struct PassingModel {
    pub intercept: f64,
    /// Never negative: a faster car is never less likely to pass
    pub per_pace_delta_s: f64,
    /// Lost by both cars when a pass succeeds
    pub duel_loss_s: f64,
    /// How close a car is held behind when a pass fails
    pub min_blocked_gap_s: f64,
    /// The close-gap laps on this track it was fitted on
    pub battles: usize,
}

/// Where our pace on a compound at a wetness comes from
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaceSource {
    /// Our class's laps this weekend on it at about this wetness
    Weekend,
    /// Only Bono Cloud's
    History,
    /// None at about this wetness, only at others (this weekend's among them when `weekend`):
    /// carried here by the fitted wetness curve, which between laps follows the shipped one
    OtherWetness { weekend: bool },
    /// No laps on it: the shipped prior
    Prior,
}

/// Our pace on one compound at the current wetness
#[derive(Clone, Debug, PartialEq)]
pub struct CompoundPace {
    pub compound: Compound,
    /// Clear-road lap time on fresh tyres at our last lap's load and track temperature; the
    /// spread is over the parameter draws
    pub lap_s: Estimate,
    /// Our own laps on it at this wetness step, other tracks' and builds' counted at their weight
    pub own_laps: f64,
    /// The same at any wetness
    pub own_laps_any_wetness: f64,
    pub source: PaceSource,
    /// Laps a fresh set lasts to [`WEAR_FLOOR_PCT`] at this wetness
    pub fresh_laps_to_floor: f64,
}

/// Calibration's reads for the analyst and `strategy_now`, in every session
#[derive(Clone, Debug, PartialEq)]
pub struct CalibrationSnapshot {
    /// By compound we can fit or have laps on
    pub pace: Vec<CompoundPace>,
    /// Our fuel (L), or energy (%) when `uses_energy`, per lap at the current wetness
    pub use_per_lap: Estimate,
    pub uses_energy: bool,
    /// Laps until our first corner reaches [`WEAR_FLOOR_PCT`] at the current wetness; `None`
    /// without a lap of ours to tell the compound, or without our tread
    pub tyre_laps_to_floor: Option<f64>,
    /// That corner, FL FR RL RR
    pub tyre_floor_corner: Option<usize>,
    /// Each corner's pace weight and wear ratio ([`CornerModel`])
    pub corner_weight: [f64; 4],
    pub corner_wear_ratio: [f64; 4],
    /// Our recent laps' error against the fit (positive: slower), weighed towards the latest
    pub recent_residual_s: Option<f64>,
    /// Our bodywork damage's pace loss per lap, from the live sectors until a damaged lap completes
    pub damage_residual_s: f64,
    /// One lap's own spread, on our clear-road pace
    pub lap_noise_sd_s: f64,
    pub pit_costs: PitCosts,
    /// Our pace isn't from our own laps this weekend
    pub low_confidence: bool,
    /// The new dry tyres left of the weekend's allocation, as the strategy worker last read them
    /// (`PitService::new_tyres_left`); `None` when unknown or unlimited
    pub new_tyres_left: Option<u32>,
}

/// One draw of every fitted parameter, for one simulated race
#[derive(Clone, Debug)]
pub struct ParamDraw {
    /// Lap time: the shared parameters as [`Layout`] lays them out, and each car's log level
    lap: LevelDraw,
    /// Fuel or energy use: the shared log curves (see [`USE_CURVES`]), and each car's log level
    fuel: LevelDraw,
    /// Our log wear (% per lap at multiplier 1) at the knots, six per compound of [`Layout`]
    wear: Vec<f64>,
    /// The passing logistic's `[intercept, slope]`, the slope never negative
    passing: [f64; 2],
}

/// A fit's shared parameters, and each current car's level given them
#[derive(Clone, Debug)]
struct LevelDraw {
    shared: Vec<f64>,
    /// By vehicle: its offset for this weekend plus its deviation in the current session
    levels: BTreeMap<i64, f64>,
    /// A car without laps of its own is drawn around this by `default_sd`, keyed by its id and
    /// `seed`, so each such car has its own level, the same on every lap. 0 at the posterior mean
    default_level: f64,
    default_sd: f64,
    seed: u64,
}

impl LevelDraw {
    /// `None` is a car whose id isn't known, drawn as id -1
    fn level(&self, vehicle: Option<i64>) -> f64 {
        if let Some(level) = vehicle.and_then(|v| self.levels.get(&v)) {
            return *level;
        }
        let mut rng = KeyedRng::new(self.seed, vehicle.unwrap_or(-1), 0, RngPurpose::ParamDraw);
        self.default_level + self.default_sd * normal(&mut rng)
    }

    /// Every level moved by `by`
    fn shift(&mut self, by: f64) {
        self.default_level += by;
        for level in self.levels.values_mut() {
            *level += by;
        }
    }
}

/// Stage 1.3's fits, read by the simulator and published as a [`CalibrationSnapshot`]
#[derive(Clone, Debug)]
pub struct FittedCalibration {
    layout: Layout,
    /// At the posterior mean
    mean: ParamDraw,
    /// [`DRAWS`] of them
    draws: Vec<ParamDraw>,
    our_vehicle_id: Option<i64>,
    pub uses_energy: bool,
    fuel_use_multiplier: f64,
    tyre_wear_multiplier: f64,
    /// One lap's own spread, on log lap time: a clear-road time is multiplied by `exp(σ·z)`
    pub lap_noise_sd: f64,
    /// At the posterior mode; each draw has its own intercept and slope
    pub passing: PassingModel,
    pub pit_costs: PitCosts,
    /// Our class rivals' hidden state, as [`LapPool::infer_rival_states`] reads it
    pub rivals: Vec<RivalStartingState>,
    /// Dry per-lap use prior (L or %) passed into [`LapPool::infer_rival_states`] when this
    /// calibration was fitted, kept so [`Self::refresh_rivals`] stays consistent with `fit`
    rivals_use_prior: Option<f64>,
    /// By vehicle, seconds
    recent_residual_s: BTreeMap<i64, f64>,
    /// Our bodywork damage's pace loss per lap (s), never trimmed as an outlier. The simulator
    /// adds it to our clear-road time until a repair
    pub damage_residual_s: f64,
    /// Posterior mean of driver lift-and-coast execution efficiency `η ∈ [0, 1]`
    /// (`1.0` = ideal brake shift, `0.0` = fixed brake board; prior `0.5 ± 0.3`).
    pub eta_mean: f64,
    /// Posterior SD of driver lift-and-coast execution efficiency `η`.
    pub eta_sd: f64,
    /// Our pace isn't from our own laps this weekend
    pub low_confidence: bool,
    /// Our last lap this session, for the snapshot's conditions
    our_last: OurLastLap,
    /// The fitted laps, for the snapshot's lap counts and sources
    seen: Vec<SeenLap>,
    /// How the track uses each of our corners
    corners: CornerModel,
    /// Live-calibrated cold-tyre warmup model
    warmup: WarmupModel,
}

#[derive(Clone, Debug)]
struct OurLastLap {
    compound: Option<Compound>,
    load: f64,
    track_c: f64,
}

#[derive(Clone, Debug)]
struct SeenLap {
    /// In `layout`
    compound: usize,
    step: u8,
    /// The lap's wetness, 0 to 1
    wetness: f64,
    weekend: bool,
    ours: bool,
    weight: f64,
}

impl FittedCalibration {
    /// A car's clear-road lap time (s) under draw `draw_idx`: without traffic close ahead (the
    /// simulator blocks by track order), lap noise or damage. A car without laps draws its own
    /// level around the class's (see [`fit_laps`])
    pub fn lap_time_s(&self, draw_idx: usize, vehicle_id: i64, lap: &LapConditions) -> f64 {
        self.lap_time_with(self.draw(draw_idx), Some(vehicle_id), lap)
    }

    /// A class car's clear-road lap time (s) under draw `draw_idx`, at the class's mean level and
    /// without our own deviations (tyre age, wetness): the simulator reads rivals' stops at it
    pub fn class_lap_time_s(&self, draw_idx: usize, lap: &LapConditions) -> f64 {
        let p = self.draw(draw_idx);
        (p.lap.default_level + self.layout.log_offset(&p.lap.shared, lap, false, false)).exp()
    }

    /// A car's fuel (L), or energy (%) when `uses_energy`, per lap under draw `draw_idx`, at the
    /// current fuel-use multiplier. A car without its own readings (a rival whose fuel is hidden)
    /// draws its own around the class's: the simulator takes such a rival's burn from its
    /// [`RivalStartingState`]
    pub fn use_per_lap(
        &self,
        draw_idx: usize,
        vehicle_id: i64,
        compound: &Compound,
        wetness: f64,
    ) -> f64 {
        self.use_with(self.draw(draw_idx), Some(vehicle_id), compound.wet, wetness)
    }

    /// Our fuel (L), or energy (%) when `uses_energy`, per lap on `compound` at `wetness` (0–1), at
    /// the posterior mean and the current fuel-use multiplier: the burn the search's root starts
    /// from, as the races draw around it
    pub fn our_mean_use_per_lap(&self, compound: &Compound, wetness: f64) -> f64 {
        self.use_with(&self.mean, None, compound.wet, wetness)
    }

    /// Our most-worn tyre's wear (% per lap) under draw `draw_idx`, at the current tyre-wear
    /// multiplier: that draw's value, log-normal over the draws. Positive: it's fitted in log
    /// space. A compound the fit has no laps on takes its wet or dry prior
    pub fn our_wear_pct_per_lap(&self, draw_idx: usize, compound: &Compound, wetness: f64) -> f64 {
        self.wear_with(self.draw(draw_idx), compound, wetness)
    }

    /// The chance a car close behind a same-class car passes it this lap, `pace_delta_s` per lap
    /// faster, under draw `draw_idx`
    pub fn passing_chance(&self, draw_idx: usize, pace_delta_s: f64) -> f64 {
        self.passing_with(self.draw(draw_idx), pace_delta_s)
    }

    /// Log lap-time penalty per slower-class car overtaken on track under draw `draw_idx` (`>= 0`)
    pub fn slower_pass_log_offset(&self, draw_idx: usize) -> f64 {
        self.draw(draw_idx).lap.shared[self.layout.slower_passed()].max(0.0)
    }

    /// Log lap-time penalty per faster-class car lapping this car under draw `draw_idx` (`>= 0`)
    pub fn faster_passed_by_log_offset(&self, draw_idx: usize) -> f64 {
        self.draw(draw_idx).lap.shared[self.layout.faster_passed_by()].max(0.0)
    }

    /// Re-infers `rivals` from live `cars` and `pool` without re-running the ridge regressions
    pub fn refresh_rivals(
        &mut self,
        pool: &LapPool,
        session: &SessionId,
        class: &str,
        cars: &[CarNow],
    ) {
        self.rivals =
            pool.infer_rival_states(session, class, self.rivals_use_prior, &self.pit_costs, cars);
    }

    /// The tyre-wear multiplier the wear is scaled by
    pub fn tyre_wear_multiplier(&self) -> f64 {
        self.tyre_wear_multiplier
    }

    /// How the track uses each of our corners
    pub fn corners(&self) -> &CornerModel {
        &self.corners
    }

    /// Live-calibrated cold-tyre warmup parameters
    pub fn warmup(&self) -> &WarmupModel {
        &self.warmup
    }

    pub fn warmup_rho(&self) -> f64 {
        self.warmup.rho
    }

    /// Initial cold temperature deficit (°C) when fitting a tyre of `compound` from the rack
    pub fn fitted_deficit_c(&self, compound: &Compound) -> f64 {
        self.warmup.d0_for(compound.wet).max(0.0)
    }

    /// Additive log lap-time warmup penalty for one lap given each corner's raw temperature
    /// deficit (°C below `t_ss`) and compound kind (`wet[c]`). Applies the per-kind thermal
    /// operating-window deadband so tyres already inside their operating window incur zero penalty.
    pub fn warmup_log_penalty(
        &self,
        draw_idx: usize,
        deficits: &[f64; 4],
        wet: &[bool; 4],
        is_us: bool,
    ) -> f64 {
        let g = self.draw(draw_idx).lap.shared[self.layout.warmup_g()].max(0.0);
        if g <= 0.0 {
            return 0.0;
        }
        let weight = if is_us {
            &self.corners.weight
        } else {
            &[0.25; 4]
        };
        let weighted_d: f64 = (0..4)
            .map(|c| weight[c] * self.warmup.cold_grip_deficit_c(deficits[c], wet[c]))
            .sum();
        g * weighted_d
    }

    /// Closed-form warmup time cost (s) over a finite stint of `laps` laps, applying each
    /// corner's per-kind thermal operating-window deadband as its raw deficit decays by `rho`.
    pub fn warmup_stint_s(
        &self,
        draw_idx: usize,
        deficits: &[f64; 4],
        wet: &[bool; 4],
        laps: usize,
        weight: &[f64; 4],
        ref_lap_s: f64,
    ) -> f64 {
        if laps == 0 || !(ref_lap_s.is_finite() && ref_lap_s > 0.0) {
            return 0.0;
        }
        let g = self.draw(draw_idx).lap.shared[self.layout.warmup_g()].max(0.0);
        if g <= 0.0 {
            return 0.0;
        }
        let rho = self.warmup.rho.clamp(0.0, 0.99);
        let mut cur = deficits.map(|d| finite_or(Some(d), 0.0).max(0.0));
        let mut factor = 0.0;
        for _ in 0..laps.min(20) {
            let weighted_eff: f64 = (0..4)
                .map(|c| weight[c] * self.warmup.cold_grip_deficit_c(cur[c], wet[c]))
                .sum();
            if weighted_eff <= 0.0 {
                break;
            }
            factor += (g * weighted_eff).exp_m1();
            for d in &mut cur {
                *d *= rho;
            }
        }
        ref_lap_s * factor
    }

    #[cfg(test)]
    pub(crate) fn set_corners(&mut self, corners: CornerModel) {
        self.corners = corners;
    }

    /// A car's clear-road lap time (s) under draw `draw_idx` on a set that may be mixed: each
    /// compound's time at its corners' weighted grip age, blended geometrically by their pace
    /// weight. Our corners age at the corner model's rates, a rival's at one lap a lap (its wear
    /// is hidden). A matched set's is [`Self::lap_time_s`]'s
    pub fn set_lap_time_s(&self, draw_idx: usize, vehicle_id: i64, set: &SetConditions) -> f64 {
        let first = &set.tyres[0];
        if set
            .tyres
            .iter()
            .all(|t| t.compound == first.compound && age_laps(t.laps) == age_laps(first.laps))
        {
            let lap = LapConditions {
                compound: &first.compound,
                wetness: set.wetness,
                tyre_age: age_laps(first.laps) * self.tyre_wear_multiplier,
                load: set.load,
                faster_passed_by: set.faster_passed_by,
                slower_passed: set.slower_passed,
                track_c: set.track_c,
            };
            return self.lap_time_s(draw_idx, vehicle_id, &lap);
        }
        let p = self.draw(draw_idx);
        let ours = Some(vehicle_id) == self.our_vehicle_id;
        let rate = if ours { self.corners.age_rate() } else { [1.0; 4] };
        let offset: f64 = compound_groups(set.tyres, &self.corners.weight, &rate)
            .into_iter()
            .map(|(compound, weight, age)| {
                let lap = LapConditions {
                    compound,
                    wetness: set.wetness,
                    tyre_age: age * self.tyre_wear_multiplier,
                    load: set.load,
                    faster_passed_by: set.faster_passed_by,
                    slower_passed: set.slower_passed,
                    track_c: set.track_c,
                };
                weight * self.layout.log_offset(&p.lap.shared, &lap, ours, false)
            })
            .sum();
        (p.lap.level(Some(vehicle_id)) + offset).exp()
    }

    /// Our `corner`'s wear (% per lap) on `compound` under draw `draw_idx`: the most-worn
    /// tyre's, [`Self::our_wear_pct_per_lap`], at the corner's wear ratio
    pub fn corner_wear_pct_per_lap(
        &self,
        draw_idx: usize,
        compound: &Compound,
        wetness: f64,
        corner: usize,
    ) -> f64 {
        self.our_wear_pct_per_lap(draw_idx, compound, wetness) * self.corners.wear_ratio[corner]
    }

    /// The laps a used tyre with `tread_pct` left on our `corner` is worth: those the corner
    /// takes to wear it that far, dry, at the posterior mean
    pub fn used_tyre_laps(&self, compound: &Compound, tread_pct: f64, corner: usize) -> f64 {
        let wear = self.corner_wear_pct_per_lap(MEAN_DRAW, compound, 0.0, corner);
        let worn = (100.0 - tread_pct).max(0.0);
        if worn > 0.0 && wear > 0.0 && wear.is_finite() {
            worn / wear
        } else {
            0.0
        }
    }

    /// A car's recent laps' error against the fit this session (s, positive: slower), weighed
    /// towards the latest. Each lap's is clipped at the fit's outlier threshold. Not part of
    /// [`Self::lap_time_s`]
    pub fn recent_residual_s(&self, vehicle_id: i64) -> Option<f64> {
        self.recent_residual_s.get(&vehicle_id).copied()
    }

    /// The reads for the analyst at the current wetness (0 to 1), with our current set's tread
    /// left (%). The wear and the laps it lasts are at the posterior mean of the log wear (its
    /// median)
    pub fn snapshot(
        &self,
        current_wetness: f64,
        our_wear_left_pct: [Option<f64>; 4],
    ) -> CalibrationSnapshot {
        let step = step_of(current_wetness);
        let now = |compound| LapConditions {
            compound,
            wetness: current_wetness,
            tyre_age: 0.0,
            load: self.our_last.load,
            faster_passed_by: 0.0,
            slower_passed: 0.0,
            track_c: self.our_last.track_c,
        };
        let pace = self
            .layout
            .compounds
            .iter()
            .enumerate()
            .filter(|(_, compound)| !compound.name.is_empty())
            .map(|(c, compound)| {
                let lap = now(compound);
                let on: Vec<&SeenLap> = self.seen.iter().filter(|s| s.compound == c).collect();
                let here: Vec<&SeenLap> = on.iter().copied().filter(|s| s.step == step).collect();
                let source = if here.iter().any(|s| s.weekend) {
                    PaceSource::Weekend
                } else if !here.is_empty() {
                    PaceSource::History
                } else if !on.is_empty() {
                    PaceSource::OtherWetness {
                        weekend: on.iter().any(|s| s.weekend),
                    }
                } else {
                    PaceSource::Prior
                };
                // An empty sum is -0, which would print as "-0"
                let ours = |laps: &[&SeenLap]| {
                    laps.iter().filter(|s| s.ours).map(|s| s.weight).sum::<f64>() + 0.0
                };
                CompoundPace {
                    compound: compound.clone(),
                    lap_s: self.over_draws(|p| self.lap_time_with(p, None, &lap)),
                    own_laps: ours(&here),
                    own_laps_any_wetness: ours(&on),
                    source,
                    fresh_laps_to_floor: (100.0 - WEAR_FLOOR_PCT)
                        / self.wear_with(&self.mean, compound, current_wetness),
                }
            })
            .collect();
        let ours = self
            .our_last
            .compound
            .clone()
            .unwrap_or_else(|| generic(false));
        // The corner that reaches the floor first, each wearing at its ratio
        let floor = self.our_last.compound.as_ref().and_then(|compound| {
            let rate = self.wear_with(&self.mean, compound, current_wetness);
            (0..4)
                .filter_map(|c| {
                    let left = our_wear_left_pct[c].filter(|w| w.is_finite())?;
                    let laps = (left - WEAR_FLOOR_PCT) / (rate * self.corners.wear_ratio[c]);
                    Some((c, laps.max(0.0)))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
        });
        CalibrationSnapshot {
            pace,
            use_per_lap: self.over_draws(|p| self.use_with(p, None, ours.wet, current_wetness)),
            uses_energy: self.uses_energy,
            tyre_laps_to_floor: floor.map(|(_, laps)| laps),
            tyre_floor_corner: floor.map(|(c, _)| c),
            corner_weight: self.corners.weight,
            corner_wear_ratio: self.corners.wear_ratio,
            recent_residual_s: self.our_vehicle_id.and_then(|v| self.recent_residual_s(v)),
            damage_residual_s: self.damage_residual_s,
            lap_noise_sd_s: self.lap_noise_sd * self.lap_time_with(&self.mean, None, &now(&ours)),
            pit_costs: self.pit_costs.clone(),
            low_confidence: self.low_confidence,
            // The worker's to fill: the fit doesn't know
            new_tyres_left: None,
        }
    }

    /// A value at the posterior mean, with its spread over the draws
    fn over_draws(&self, value: impl Fn(&ParamDraw) -> f64) -> Estimate {
        let values: Vec<f64> = self.draws.iter().map(&value).collect();
        let n = values.len() as f64;
        let mean = values.iter().sum::<f64>() / n;
        Estimate {
            mean: value(&self.mean),
            sd: (values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt(),
        }
    }

    fn draw(&self, idx: usize) -> &ParamDraw {
        if idx == MEAN_DRAW {
            return &self.mean;
        }
        &self.draws[idx % self.draws.len()]
    }

    /// `vehicle` `None` is us
    fn lap_time_with(&self, p: &ParamDraw, vehicle: Option<i64>, lap: &LapConditions) -> f64 {
        let vehicle = vehicle.or(self.our_vehicle_id);
        let ours = vehicle == self.our_vehicle_id;
        (p.lap.level(vehicle) + self.layout.log_offset(&p.lap.shared, lap, ours, false)).exp()
    }

    fn use_with(&self, p: &ParamDraw, vehicle: Option<i64>, wet: bool, wetness: f64) -> f64 {
        let vehicle = vehicle.or(self.our_vehicle_id);
        let curve: [f64; KNOT_COUNT] =
            std::array::from_fn(|k| p.fuel.shared[USE_CURVES * usize::from(wet) + k]);
        (p.fuel.level(vehicle) + at(&curve, wetness)).exp() * self.fuel_use_multiplier
    }

    fn wear_with(&self, p: &ParamDraw, compound: &Compound, wetness: f64) -> f64 {
        let c = self.layout.index(compound);
        let curve: [f64; KNOT_COUNT] = std::array::from_fn(|k| p.wear[KNOT_COUNT * c + k]);
        at(&curve, wetness).exp() * self.tyre_wear_multiplier
    }

    fn passing_with(&self, p: &ParamDraw, pace_delta_s: f64) -> f64 {
        let delta = if pace_delta_s.is_finite() {
            pace_delta_s
        } else {
            0.0
        };
        sigmoid(p.passing[0] + p.passing[1] * delta)
    }
}

/// The lap-time fit's terms for one compound, for the offline fit of the shipped priors
/// (`strategy::offline`)
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct FittedLapTerms {
    /// Log pace offset and log lap time per lap of tyre age at each of [`KNOTS`]: the posterior
    /// mean, and the spread over the draws
    pub pace: [Estimate; KNOT_COUNT],
    pub age: [Estimate; KNOT_COUNT],
    /// Log lap time per litre, or per % of energy
    pub load: Estimate,
    /// The fitted laps on it at each knot, each lap weighed and shared between the knots around
    /// its wetness
    pub laps: [f64; KNOT_COUNT],
    /// The passing logistic's intercept and slope, at the mode and over the draws
    pub passing: [Estimate; 2],
}

#[cfg(test)]
impl FittedCalibration {
    pub(crate) fn fitted_lap_terms(&self, compound: &Compound) -> FittedLapTerms {
        let c = self.layout.index(compound);
        let shared = |i: usize| self.over_draws(|p| p.lap.shared[i]);
        let mut laps = [0.0; KNOT_COUNT];
        for seen in self.seen.iter().filter(|s| s.compound == c) {
            for (sum, h) in laps.iter_mut().zip(hats(seen.wetness)) {
                *sum += h * seen.weight;
            }
        }
        let passing = |i: usize| Estimate {
            mean: self.mean.passing[i],
            sd: self.over_draws(|p| p.passing[i]).sd,
        };
        FittedLapTerms {
            pace: std::array::from_fn(|k| shared(self.layout.pace(c) + k)),
            age: std::array::from_fn(|k| {
                let slope =
                    |p: &ParamDraw| self.layout.age_slope(&p.lap.shared, c, KNOTS[k], false);
                self.over_draws(slope)
            }),
            load: shared(self.layout.load()),
            laps,
            passing: [passing(0), passing(1)],
        }
    }
}

impl LapPool {
    /// Stage 1.3's fits for `ctx`'s session over every lap of our class in the pool: lap time,
    /// fuel or energy use, our tyre wear and the passing chance, with the pit costs and our
    /// rivals' hidden state from Stage 1.2. Each fit is a ridge regression centred on the shipped
    /// priors, so an empty pool gives the priors (and our `mEstimatedLapTime`), flagged as low
    /// confidence
    pub fn fit(
        &self,
        ctx: &FitContext,
        priors: &ShippedPriors,
        rng: &mut impl rand::Rng,
    ) -> FittedCalibration {
        self.fit_with_fuel_profile(ctx, priors, None, rng)
    }

    /// Like [`Self::fit`], supplying the current [`FuelSaveProfile`] so driver lift-and-coast
    /// execution efficiency `η` shrinks against the car/track's exact ideal vs fixed-board costs.
    pub fn fit_with_fuel_profile(
        &self,
        ctx: &FitContext,
        priors: &ShippedPriors,
        fuel_profile: Option<&FuelSaveProfile>,
        rng: &mut impl rand::Rng,
    ) -> FittedCalibration {
        let uses_energy = self
            .batches()
            .flat_map(|batch| batch.laps.values())
            .any(|row| row.class == ctx.class && row.energy_start_pct.is_some_and(|e| e > 0.0))
            || ctx
                .cars
                .iter()
                .any(|car| car.class == ctx.class && car.energy_left_pct.is_some_and(|e| e > 0.0));
        let corners = self.fit_corners(ctx);
        let warmup = self.fit_warmup(ctx, priors);
        let g_init = priors.warmup.g_log_per_c.max(0.0);
        let mut pit_costs = self.estimate_pit_costs_with(
            &ctx.track,
            &ctx.class,
            uses_energy,
            ctx.min_stop_s,
            priors,
            &corners,
            &warmup,
            g_init,
        );
        let us = ctx
            .cars
            .iter()
            .find(|car| car.is_player && car.class == ctx.class);
        let our_vehicle_id = us.map(|car| car.vehicle_id).or_else(|| {
            self.weekend
                .laps
                .values()
                .find(|row| row.session == ctx.session && row.is_player && row.class == ctx.class)
                .map(|row| row.vehicle_id)
        });
        let full = if uses_energy {
            100.0
        } else {
            us.and_then(|car| tank(car.tank_capacity_l))
                .or_else(|| {
                    ctx.cars
                        .iter()
                        .filter(|car| car.class == ctx.class)
                        .find_map(|car| tank(car.tank_capacity_l))
                })
                .unwrap_or(UNKNOWN_TANK_L)
        };
        let fuel_use_multiplier = non_neg_multiplier(ctx.fuel_use_multiplier);

        let (use_mean, use_draws) = self.fit_use(ctx, uses_energy, full, rng);
        // Ours, dry, for our rivals' burn prior and their hidden load. Read from our laps or the
        // game, or from the class's fitted energy burn for an energy other class, else a guess
        // that Stage 1.2 makes itself
        let our_use =
            (use_mean.level(our_vehicle_id) + use_mean.shared[0]).exp() * fuel_use_multiplier;
        let our_use_read = our_vehicle_id.is_some_and(|v| use_mean.levels.contains_key(&v))
            || valid(ctx.game_use_per_lap).is_some()
            || (uses_energy && our_vehicle_id.is_none() && !use_mean.levels.is_empty());
        let rivals_use_prior = our_use_read.then_some(our_use);
        let rivals = self.infer_rival_states(
            &ctx.session,
            &ctx.class,
            rivals_use_prior,
            &pit_costs,
            &ctx.cars,
        );

        let facts = self.lap_facts(ctx, uses_energy, our_use, full, &rivals, &corners, &warmup);
        let load_prior = self.load_prior(ctx, uses_energy, priors);
        let laps = fit_laps(&facts, ctx, load_prior, full, priors, rng);
        let g_post = laps.mean.shared[laps.layout.warmup_g()].max(0.0);
        if (g_post - g_init).abs() > 1e-4 && (warmup.d0_dry_c > 0.0 || warmup.d0_wet_c > 0.0) {
            pit_costs = self.estimate_pit_costs_with(
                &ctx.track,
                &ctx.class,
                uses_energy,
                ctx.min_stop_s,
                priors,
                &corners,
                &warmup,
                g_post,
            );
        }
        let (wear_mean, wear_draws) = self.fit_wear(ctx, &laps.layout, priors, rng);
        let (passing, passing_draws) = fit_passing(&facts, &laps, ctx, priors, rng);
        let recent_residual_s = recent_residuals(&facts, &laps, ctx);
        let damage_residual_s = damage_residual(&facts, &laps, ctx);
        let (eta_mean, eta_sd) = fit_eta(&facts, &laps, ctx, fuel_profile);

        let current_ours =
            |f: &&LapFacts| f.source.is_none() && f.row.session == ctx.session && f.row.is_player;
        let our_last = facts.iter().rev().find(current_ours).map_or(
            // The reference conditions our `mEstimatedLapTime` is taken at
            OurLastLap {
                compound: None,
                load: full / 2.0,
                track_c: finite_or(ctx.track_temp_c, TRACK_REF_C),
            },
            |f| OurLastLap {
                compound: Some(f.compound.clone()),
                load: f.load,
                track_c: f.track_c,
            },
        );
        let seen = facts
            .iter()
            .filter(|f| f.in_fit)
            .map(|f| SeenLap {
                compound: laps.layout.index(f.compound),
                step: step_of(f.wetness),
                wetness: f.wetness,
                weekend: f.source.is_none(),
                ours: f.row.is_player,
                weight: f.weight,
            })
            .collect();
        let low_confidence = our_vehicle_id.is_none_or(|v| !laps.mean.levels.contains_key(&v));

        FittedCalibration {
            mean: ParamDraw {
                lap: laps.mean,
                fuel: use_mean,
                wear: wear_mean,
                passing: [passing.intercept, passing.per_pace_delta_s],
            },
            draws: laps
                .draws
                .into_iter()
                .zip(use_draws)
                .zip(wear_draws)
                .zip(passing_draws)
                .map(|(((lap, fuel), wear), passing)| ParamDraw {
                    lap,
                    fuel,
                    wear,
                    passing,
                })
                .collect(),
            layout: laps.layout,
            our_vehicle_id,
            uses_energy,
            fuel_use_multiplier,
            tyre_wear_multiplier: non_neg_multiplier(ctx.tyre_wear_multiplier),
            lap_noise_sd: laps.ridge.sigma,
            passing,
            pit_costs,
            rivals,
            rivals_use_prior,
            recent_residual_s,
            damage_residual_s,
            eta_mean,
            eta_sd,
            low_confidence,
            our_last,
            seen,
            corners,
            warmup,
        }
    }

    /// Our clean green laps of the class this weekend, without an incident
    fn our_weekend_laps<'a>(&'a self, ctx: &'a FitContext) -> impl Iterator<Item = &'a LapRow> {
        (self.weekend.laps.values()).filter(|row| row.class == ctx.class && clean_wear(row))
    }

    /// Live-calibrated cold-tyre warmup model: steady-state operating temperatures per compound
    /// kind (`t_ss_dry_c` / `t_ss_wet_c`), rack/blanket temperature (`rack_c`), initial deficit
    /// `d0 = (t_ss - rack_c).max(0)`, and per-lap deficit retention `rho` shrunk from consecutive
    /// warming player carcass laps toward `priors.warmup.rho`.
    fn fit_warmup(&self, ctx: &FitContext, priors: &ShippedPriors) -> WarmupModel {
        let wp = &priors.warmup;
        let mut opt_dry = Vec::new();
        let mut opt_wet = Vec::new();
        let mut steady_dry = Vec::new();
        let mut steady_wet = Vec::new();
        let mut min_cold_carcass: Option<f64> = None;

        for batch in self.batches() {
            for row in batch
                .laps
                .values()
                .filter(|r| r.class == ctx.class && r.is_player)
            {
                let wet = row.front_compound.as_ref().is_some_and(|c| c.wet);
                for v in row.wheel_optimal_c.into_iter().flatten() {
                    if v.is_finite() && (20.0..=160.0).contains(&v) {
                        if wet {
                            opt_wet.push(v);
                        } else {
                            opt_dry.push(v);
                        }
                    }
                }
                let stops = of_car(&batch.stops, &row.session, row.vehicle_id);
                let last_stop = stops
                    .iter()
                    .rev()
                    .find(|s| s.lap < row.lap)
                    .map_or(0, |s| s.lap);
                let since_fit = (row.lap - 1 - last_stop).max(0);
                for v in row.wheel_carcass_c.into_iter().flatten() {
                    if v.is_finite() && (10.0..=160.0).contains(&v) {
                        if since_fit <= 2 {
                            min_cold_carcass =
                                Some(min_cold_carcass.map_or(v, |cur: f64| cur.min(v)));
                        }
                        if since_fit >= 6 && clean_pace(row) {
                            if wet {
                                steady_wet.push(v);
                            } else {
                                steady_dry.push(v);
                            }
                        }
                    }
                }
            }
        }

        // Prefer measured steady-state carcass temperature (`>= 8` wheel readings from laps >= 6
        // since fit) over `wheel_optimal_c`: LMU's `optimal_c` can sit 10-15 C above real steady
        // carcass temp on Hard slicks, which would leave a fake steady-state deficit collinear
        // with tyre age. Fall back to `optimal_c` before steady laps exist, else prior defaults.
        let t_ss_dry_c = (steady_dry.len() >= 8)
            .then(|| median(&mut steady_dry))
            .flatten()
            .or_else(|| median(&mut opt_dry))
            .or_else(|| median(&mut steady_dry))
            .unwrap_or(wp.default_t_ss_dry_c);
        let t_ss_wet_c = (steady_wet.len() >= 8)
            .then(|| median(&mut steady_wet))
            .flatten()
            .or_else(|| median(&mut opt_wet))
            .or_else(|| median(&mut steady_wet))
            .unwrap_or(wp.default_t_ss_wet_c);

        let ambient_c = ctx
            .air_temp_c
            .filter(|t| t.is_finite())
            .or_else(|| ctx.track_temp_c.filter(|t| t.is_finite()))
            .unwrap_or(25.0);

        let rack_c = match ctx.tire_warmers {
            Some(true) => wp.blanket_c,
            Some(false) => ambient_c,
            None => {
                if let Some(cold_c) = min_cold_carcass.filter(|&c| c < t_ss_dry_c - 15.0) {
                    ctx.air_temp_c
                        .filter(|t| t.is_finite())
                        .or_else(|| ctx.track_temp_c.filter(|t| t.is_finite()))
                        .unwrap_or((cold_c - 10.0).max(15.0))
                } else if self.has_cold_start_residuals(ctx) {
                    ambient_c
                } else {
                    t_ss_dry_c.max(t_ss_wet_c)
                }
            }
        };

        let d0_dry_c = (t_ss_dry_c - rack_c).max(0.0);
        let d0_wet_c = (t_ss_wet_c - rack_c).max(0.0);

        // Estimate `rho` from consecutive player warming laps (`since_fit <= 4`) with live carcass temps.
        let mut ratios = Vec::new();
        for batch in self.batches() {
            for row in batch
                .laps
                .values()
                .filter(|r| r.class == ctx.class && r.is_player)
            {
                let stops = of_car(&batch.stops, &row.session, row.vehicle_id);
                let last_stop = stops
                    .iter()
                    .rev()
                    .find(|s| s.lap < row.lap)
                    .map_or(0, |s| s.lap);
                let since_fit = (row.lap - 1 - last_stop).max(0);
                if since_fit > 4 {
                    continue;
                }
                let Some(next) =
                    batch
                        .laps
                        .get(&(row.session.clone(), row.vehicle_id, row.lap + 1))
                else {
                    continue;
                };
                if next.pit || next.in_garage || !next.complete {
                    continue;
                }
                let wet = row.front_compound.as_ref().is_some_and(|c| c.wet);
                if next.front_compound.as_ref().is_some_and(|c| c.wet) != wet {
                    continue;
                }
                let t_ss = if wet { t_ss_wet_c } else { t_ss_dry_c };
                let mean_deficit = |r: &LapRow| -> Option<f64> {
                    let (mut sum, mut n) = (0.0, 0.0);
                    for v in r.wheel_carcass_c.into_iter().flatten() {
                        if v.is_finite() && (10.0..=160.0).contains(&v) {
                            sum += (t_ss - v).max(0.0);
                            n += 1.0;
                        }
                    }
                    (n > 0.0).then(|| sum / n)
                };
                if let (Some(d_k), Some(d_next)) = (mean_deficit(row), mean_deficit(next))
                    && d_k >= 10.0
                    && d_next > 0.0
                    && d_next < d_k
                {
                    ratios.push(d_next / d_k);
                }
            }
        }
        let rho = shrink(wp.rho, 0.15, &ratios, 0.15).clamp(0.45, 0.85);
        WarmupModel {
            rho,
            t_ss_dry_c,
            t_ss_wet_c,
            rack_c,
            d0_dry_c,
            d0_wet_c,
        }
    }

    /// Detects cold-tyre warmup when `tire_warmers` and carcass telemetry are both unavailable
    /// (e.g., iRacing) by checking whether clean `since_fit == 1` laps are systematically slower
    /// (`>= 1.5%`) than same-car, same-stint, same-wetness steady laps (`since_fit >= 4`).
    fn has_cold_start_residuals(&self, ctx: &FitContext) -> bool {
        let mut excesses = Vec::new();
        for batch in self.batches() {
            let mut stints: BTreeMap<(&SessionId, i64, i64), Vec<(i64, f64, f64, bool)>> =
                BTreeMap::new();
            for row in batch.laps.values().filter(|r| {
                r.class == ctx.class
                    && clean_pace(r)
                    && no_incident(r)
                    && !r.held_up
                    && r.heavy_damage != Some(true)
            }) {
                let (Some(time), Some(wetness)) = (
                    row.time_s.filter(|t| t.is_finite() && *t > 0.0),
                    row.wetness_avg_pct.filter(|w| w.is_finite()),
                ) else {
                    continue;
                };
                let stops = of_car(&batch.stops, &row.session, row.vehicle_id);
                let last_stop = stops
                    .iter()
                    .rev()
                    .find(|s| s.lap < row.lap)
                    .map_or(0, |s| s.lap);
                // Only inspect post-stop stints: Stint 1 follows a formation lap whose warmup
                // state is unknown.
                if last_stop == 0 {
                    continue;
                }
                let since = (row.lap - 1 - last_stop).max(0);
                let wet = row.front_compound.as_ref().is_some_and(|c| c.wet);
                stints
                    .entry((&row.session, row.vehicle_id, last_stop))
                    .or_default()
                    .push((since, time.ln(), wetness, wet));
            }
            for laps in stints.values() {
                for &(_, y_early, w_early, wet_early) in laps.iter().filter(|l| l.0 == 1) {
                    let mut steady: Vec<f64> = laps
                        .iter()
                        .filter(|&&(s, _, w, wet)| {
                            s >= 4 && wet == wet_early && (w - w_early).abs() <= 5.0
                        })
                        .map(|&(_, y, _, _)| y)
                        .collect();
                    if let Some(med_steady) = median(&mut steady) {
                        excesses.push(y_early - med_steady);
                    }
                }
            }
        }
        median(&mut excesses).is_some_and(|m| m >= 0.015)
    }

    /// How the track uses our corners, from this weekend's laps (see [`CornerModel`]). Pace
    /// weights from laps with all four wheels' grip force, wear ratios from laps with all four
    /// wheels' life on one compound; each shrunk toward even by [`CORNER_PSEUDO_LAPS`]
    fn fit_corners(&self, ctx: &FitContext) -> CornerModel {
        let (mut shares, mut n) = ([0.0; 4], 0.0);
        for row in self.our_weekend_laps(ctx) {
            let Some(force) = all_four(&row.wheel_force_n).filter(|f| f.iter().all(|f| *f >= 0.0))
            else {
                continue;
            };
            let total: f64 = force.iter().sum();
            if total > 0.0 && total.is_finite() {
                for c in 0..4 {
                    shares[c] += force[c] / total;
                }
                n += 1.0;
            }
        }
        let k = CORNER_PSEUDO_LAPS;
        let weight = shares.map(|share| (share + k * 0.25) / (n + k));

        // Each corner's wear over the most-worn's, averaged over laps weighed by the most-worn's
        let (mut worn, mut top_sum, mut m) = ([0.0; 4], 0.0, 0.0);
        for row in self.our_weekend_laps(ctx).filter(|row| one_compound(row)) {
            let (Some(start), Some(end)) = (
                all_four(&row.wheel_life_start_pct),
                all_four(&row.wheel_life_end_pct),
            ) else {
                continue;
            };
            let wear: [f64; 4] = std::array::from_fn(|c| (start[c] - end[c]).max(0.0));
            let top = wear.iter().copied().fold(0.0, f64::max);
            if top > 0.0 && top.is_finite() {
                for c in 0..4 {
                    worn[c] += wear[c];
                }
                top_sum += top;
                m += 1.0;
            }
        }
        let ratio = std::array::from_fn(|c| {
            let mean = if top_sum > 0.0 { worn[c] / top_sum } else { 1.0 };
            (m * mean + k) / (m + k)
        });
        let most = ratio.iter().copied().fold(0.0, f64::max);
        CornerModel {
            weight,
            wear_ratio: ratio.map(|r: f64| if most > 0.0 { r / most } else { 1.0 }),
        }
    }

    /// Our most-worn tyre's mean wear per lap on dry laps this weekend, by compound name (lower
    /// case), and over all compounds: for a used tyre's laps in the lap-time fit, which runs
    /// before the wear fit
    fn dry_wear(&self, ctx: &FitContext) -> (BTreeMap<String, f64>, Option<f64>) {
        let mut sums: BTreeMap<String, (f64, f64)> = BTreeMap::new();
        for row in self.our_weekend_laps(ctx).filter(|row| one_compound(row)) {
            let (Some(compound), Some(wear), Some(wetness)) = (
                row.front_compound.as_ref(),
                row.wear_pct.filter(|w| w.is_finite() && *w > 0.0),
                row.wetness_avg_pct.filter(|w| w.is_finite()),
            ) else {
                continue;
            };
            if wetness <= DRY_WEAR_WETNESS_PCT {
                let sum = sums.entry(compound.name.to_lowercase()).or_default();
                *sum = (sum.0 + wear, sum.1 + 1.0);
            }
        }
        let (all, n) = sums.values().fold((0.0, 0.0), |a, s| (a.0 + s.0, a.1 + s.1));
        let means = (sums.into_iter()).map(|(k, (s, n))| (k, s / n)).collect();
        (means, (n > 0.0).then(|| all / n))
    }

    /// Our ratio `Σ fuel_used_l / Σ energy_used_pct` over clean green player laps in `ctx.class`,
    /// preferring this weekend's laps over history. Summing before dividing telescopes LMU's
    /// `100/255 ≈ 0.392%` virtual-energy quantization across laps.
    fn player_litres_per_energy_pct(&self, ctx: &FitContext) -> Option<f64> {
        let sum_batch = |batch: &Batch, exclude_saving: bool| -> (f64, f64) {
            batch
                .laps
                .values()
                .filter(|row| {
                    row.class == ctx.class
                        && row.is_player
                        && clean_use(row)
                        && row.green
                        && (!exclude_saving || !is_saving_lap(row))
                })
                .filter_map(|row| {
                    let f = row.fuel_used_l.filter(|v| v.is_finite() && *v > 0.0)?;
                    let e = row.energy_used_pct.filter(|v| v.is_finite() && *v > 0.0)?;
                    Some((f, e))
                })
                .fold((0.0, 0.0), |(sf, se), (f, e)| (sf + f, se + e))
        };
        let (wf, we) = sum_batch(&self.weekend, true);
        if we >= 2.0 {
            return Some(wf / we);
        }
        let (wf_all, we_all) = sum_batch(&self.weekend, false);
        if we_all >= 2.0 {
            return Some(wf_all / we_all);
        }
        let (hf, he) = self
            .history
            .values()
            .map(|b| sum_batch(b, true))
            .fold((0.0, 0.0), |(sf, se), (f, e)| (sf + f, se + e));
        (he >= 2.0).then(|| hf / he)
    }

    /// Prior on `beta[load]` in the fit's active load unit (`L` or `%VE`): fuel cars use the
    /// universal pure-litre prior; energy cars scale it by our live `L / VE%` ratio, falling back
    /// to `per_energy_pct` until our first clean green laps measure the ratio.
    fn load_prior(&self, ctx: &FitContext, uses_energy: bool, priors: &ShippedPriors) -> Estimate {
        if !uses_energy {
            return Estimate {
                mean: priors.load.per_litre,
                sd: priors.load.per_litre_sd,
            };
        }
        match self.player_litres_per_energy_pct(ctx) {
            Some(r) => Estimate {
                mean: priors.load.per_litre * r,
                sd: priors.load.per_litre_sd * r,
            },
            None => Estimate {
                mean: priors.load.per_energy_pct,
                sd: priors.load.per_energy_pct_sd,
            },
        }
    }

    /// Every lap of our class the lap-time fit can place: with a time, a compound and a wetness
    #[allow(clippy::too_many_arguments)]
    fn lap_facts<'a>(
        &'a self,
        ctx: &FitContext,
        uses_energy: bool,
        our_use: f64,
        full: f64,
        rivals: &[RivalStartingState],
        corners: &CornerModel,
        warmup: &WarmupModel,
    ) -> Vec<LapFacts<'a>> {
        let live_damage = ctx.live_damage.as_ref().filter(|d| d.has_bodywork_damage);
        let dry_wear = self.dry_wear(ctx);
        let end_close = |row: &LapRow| {
            row.gap_ahead_end_s
                .is_some_and(|g| g.is_finite() && g.abs() < TRAFFIC_CLOSE_S)
        };
        let rival_of: BTreeMap<i64, &RivalStartingState> =
            rivals.iter().map(|r| (r.vehicle_id, r)).collect();
        let completed: BTreeMap<i64, i64> = ctx
            .cars
            .iter()
            .map(|car| (car.vehicle_id, car.laps_completed))
            .collect();
        let mut facts = Vec::new();
        for (source, batch) in self.sources() {
            let temps = session_track_temps(batch);
            let session_t0 = session_start_times(batch);
            for row in batch.laps.values().filter(|row| row.class == ctx.class) {
                let (Some(time), Some(compound), Some(wetness)) = (
                    row.time_s.filter(|t| t.is_finite() && *t > 0.0),
                    row.front_compound.as_ref(),
                    row.wetness_avg_pct.filter(|w| w.is_finite()),
                ) else {
                    continue;
                };
                let current = source.is_none() && row.session == ctx.session;
                // A rival this session, as Stage 1.2 reads it
                let rival = rival_of
                    .get(&row.vehicle_id)
                    .filter(|_| current && !row.is_player);
                let stops = of_car(&batch.stops, &row.session, row.vehicle_id);
                let last_stop = stops.last().map_or(0, |stop| stop.lap);
                // Ambiguous only for a rival: Stage 1.2 weighs its last stop this session
                let p_changed = |stop: &PitStopRecord| {
                    tyre_case(stop).map_or_else(
                        || {
                            rival
                                .filter(|_| stop.lap == last_stop)
                                .map_or(UNREAD_TYRE_P, |r| r.tyres.p_changed)
                        },
                        f64::from,
                    )
                };
                let before: Vec<&PitStopRecord> = stops
                    .into_iter()
                    .filter(|stop| stop.lap < row.lap)
                    .collect();
                let tyre_multiplier = non_neg_multiplier(row.tyre_wear_multiplier);
                // Ours by corner where every stop says which corners it changed; else as one set
                let ours = row.is_player.then(|| {
                    our_corners(batch, row, compound, &before, corners, &dry_wear)
                });
                let cases = match ours.flatten() {
                    Some(tyres) => {
                        let groups = compound_groups(&tyres, &corners.weight, &corners.age_rate());
                        let groups = (groups.into_iter())
                            .map(|(k, w, age)| (k.clone(), w, age * tyre_multiplier))
                            .collect();
                        vec![(1.0, groups)]
                    }
                    None => tyre_laps(row.lap, &before, p_changed)
                        .into_iter()
                        .map(|(p, laps)| (p, vec![(compound.clone(), 1.0, laps * tyre_multiplier)]))
                        .collect(),
                };
                // Read where it's sent. Else a rival's in its current stint is back from its fuel
                // now by its burn (Stage 1.2's), and any other's is as burnt from a full tank at
                // its last stop: a rival's at its burn, ours at ours
                let read = if uses_energy {
                    row.energy_start_pct
                } else if row.is_player {
                    row.fuel_start_l
                } else {
                    None
                };
                let burn = rival
                    .and_then(|r| valid(Some(r.fuel.burn_per_lap.mean)))
                    .unwrap_or(our_use);
                let since_stop = (row.lap - 1 - before.last().map_or(0, |s| s.lap)).max(0);
                let from_full = (full - burn * since_stop as f64).max(0.0);
                let back_from_now = rival
                    .zip(completed.get(&row.vehicle_id))
                    .filter(|_| row.lap > last_stop)
                    .map(|(r, &done)| r.fuel.now.mean + burn * (done + 1 - row.lap) as f64)
                    .filter(|l| l.is_finite())
                    .map(|l| l.clamp(0.0, full));
                let load = read
                    .filter(|l| l.is_finite() && *l >= 0.0)
                    .or(back_from_now)
                    .unwrap_or(from_full);
                let previous = batch
                    .laps
                    .get(&(row.session.clone(), row.vehicle_id, row.lap - 1));
                // Ours since the damage. The impact lap is only partly damaged, and a lap with
                // parts off is too far from our pace to read; the rest are fitted with the damage
                // offset, so they read our pace whatever their heavy damage
                let damage =
                    live_damage.filter(|d| current && row.is_player && row.lap >= d.since_lap);
                let damaged = damage.is_some_and(|d| row.lap > d.since_lap && !d.parts_detached);
                let slower_passed = f64::from(row.slower_passed);
                let faster_passed_by = if row.faster_passed_by > 0 {
                    f64::from(row.faster_passed_by)
                } else if row.lapped_by_faster_class == Some(true) {
                    1.0
                } else {
                    0.0
                };
                let any_class_close = row.held_up
                    || (end_close(row) && previous.is_some_and(end_close))
                    || row
                        .close_ahead_share
                        .is_some_and(|s| s.is_finite() && s >= CLOSE_SHARE_MIN);
                let close = row.same_class_close || (slower_passed == 0.0 && any_class_close);
                let evo_x = if source.is_none() {
                    let mins = match (row.start_s.filter(|t| t.is_finite()), session_t0.get(&row.session)) {
                        (Some(t), Some(&t0)) => (t - t0).max(0.0) / 60.0,
                        _ => (row.lap - 1).max(0) as f64 * 1.5,
                    };
                    (mins / EVO_TAU_MIN).ln_1p()
                } else {
                    0.0
                };
                let cold_deficit_c = {
                    let t_ss = warmup.t_ss_for(compound.wet);
                    let carcass_deficit = if row.is_player && since_stop <= 6 {
                        let (mut sum, mut w_sum) = (0.0, 0.0);
                        for (c, temp) in row.wheel_carcass_c.into_iter().enumerate() {
                            if let Some(temp) = temp.filter(|t| t.is_finite() && (10.0..=160.0).contains(t)) {
                                let w = corners.weight[c];
                                sum += w * warmup.cold_grip_deficit_c((t_ss - temp).max(0.0), compound.wet);
                                w_sum += w;
                            }
                        }
                        (w_sum > 0.0).then(|| sum / w_sum)
                    } else {
                        None
                    };
                    carcass_deficit.unwrap_or_else(|| {
                        // Without live carcass telemetry (rivals or sims without carcass temps),
                        // only assign synthetic post-stop warmup deficits: Stint 1 follows a
                        // rolling formation lap whose warmup state is unknown, so assuming cold
                        // tyres on L2-L6 rivals falsely drives `warmup_g` toward zero.
                        let Some(last) = before.last() else {
                            return 0.0;
                        };
                        let d0 = warmup.d0_for(compound.wet);
                        if d0 <= 0.0 || since_stop > 6 {
                            return 0.0;
                        }
                        let frac = match last.corners_changed {
                            Some(changed) => {
                                let w = if row.is_player {
                                    &corners.weight
                                } else {
                                    &[0.25; 4]
                                };
                                (0..4).filter(|&c| changed[c]).map(|c| w[c]).sum()
                            }
                            None => p_changed(last),
                        };
                        let raw = d0 * warmup.rho.powi(since_stop as i32);
                        frac * warmup.cold_grip_deficit_c(raw, compound.wet)
                    })
                };
                facts.push(LapFacts {
                    row,
                    source,
                    y: time.ln(),
                    weight: similarity(row, ctx),
                    compound,
                    wetness: (wetness / 100.0).clamp(0.0, 1.0),
                    load,
                    track_c: row
                        .track_temp_c
                        .filter(|t| t.is_finite())
                        .or_else(|| temps.get(&row.session).copied())
                        .unwrap_or(TRACK_REF_C),
                    evo_x,
                    post_stop: !before.is_empty(),
                    cold_deficit_c,
                    close,
                    faster_passed_by,
                    slower_passed,
                    cases,
                    damaged,
                    in_fit: clean_pace(row)
                        && row.lap > 1
                        && !is_saving_lap(row)
                        && match damage {
                            Some(_) => damaged,
                            None => row.heavy_damage != Some(true),
                        },
                });
            }
        }
        facts
    }

    /// Fuel or energy use per lap, in log, by car and by a wet and a dry compound curve over the
    /// wetness knots, normalised by the fuel-use multiplier. Read from our fuel, or any car's
    /// energy: a rival's fuel is hidden
    fn fit_use(
        &self,
        ctx: &FitContext,
        uses_energy: bool,
        full: f64,
        rng: &mut impl rand::Rng,
    ) -> (LevelDraw, Vec<LevelDraw>) {
        let mut cars = Cars::default();
        let mut rows = Vec::new();
        let mut has_player_weekend_push = false;
        let extract_used = |row: &LapRow| {
            if uses_energy {
                row.energy_used_pct
            } else if row.is_player {
                row.fuel_used_l
            } else {
                None
            }
            .filter(|u| u.is_finite() && *u > 0.0)
        };
        for (source, batch) in self.sources() {
            for row in batch.laps.values() {
                let (true, Some(used), Some(compound), Some(wetness)) = (
                    row.class == ctx.class && clean_use(row) && !is_saving_lap(row),
                    extract_used(row),
                    row.front_compound.as_ref(),
                    row.wetness_avg_pct.filter(|w| w.is_finite()),
                ) else {
                    continue;
                };
                let Some(mult) = positive_multiplier(row.fuel_use_multiplier) else {
                    continue;
                };
                if source.is_none() && row.is_player {
                    has_player_weekend_push = true;
                }
                let y = (used / mult).ln();
                let (g, j) = cars.slot(source, row, ctx, y);
                let curve = USE_CURVES * usize::from(compound.wet);
                rows.push(DesignRow {
                    y,
                    weight: similarity(row, ctx),
                    shared: knot_entries(curve, wetness / 100.0).collect(),
                    group: Some((g, vec![(0, 1.0), (j, 1.0)])),
                });
            }
        }
        // Lap-1 saving fallback: when we have zero weekend push laps and no game burn prior,
        // reconstruct down-weighted (`0.25`) push-burn rows from observed saving laps rather than
        // falling back to `GUESSED_LAPS_PER_TANK`.
        if !has_player_weekend_push && valid(ctx.game_use_per_lap).is_none() {
            for row in self.weekend.laps.values() {
                let (true, Some(used), Some(compound), Some(wetness)) = (
                    row.class == ctx.class
                        && row.is_player
                        && clean_use(row)
                        && is_saving_lap(row),
                    extract_used(row),
                    row.front_compound.as_ref(),
                    row.wetness_avg_pct.filter(|w| w.is_finite()),
                ) else {
                    continue;
                };
                let Some(mult) = positive_multiplier(row.fuel_use_multiplier) else {
                    continue;
                };
                let obs_frac = row
                    .observed_coast_save_pct
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map_or(0.0, |v| (v / 100.0).min(RECONSTRUCT_MAX_SAVE_FRAC));
                let reconstructed = used / (1.0 - obs_frac);
                let y = (reconstructed / mult).ln();
                let (g, j) = cars.slot(None, row, ctx, y);
                let curve = USE_CURVES * usize::from(compound.wet);
                rows.push(DesignRow {
                    y,
                    weight: similarity(row, ctx) * RECONSTRUCT_USE_WEIGHT,
                    shared: knot_entries(curve, wetness / 100.0).collect(),
                    group: Some((g, vec![(0, 1.0), (j, 1.0)])),
                });
            }
        }
        let flat = WetnessPriorCurve {
            mean: [0.0; KNOT_COUNT],
            sd: [USE_CURVE_SD; KNOT_COUNT],
        };
        let mut prior = Gaussian::new(2 * USE_CURVES);
        prior.curve(0, &flat);
        prior.curve(USE_CURVES, &flat);
        let ridge = fit_ridge(
            &rows,
            &prior,
            &cars.priors(CAR_USE_SD, CAR_SESSION_USE_SD),
            USE_SIGMA_START,
            USE_SIGMA_MIN,
        );
        let fallback = valid(ctx.game_use_per_lap).map_or(full / GUESSED_LAPS_PER_TANK, |u| {
            u / multiplier(ctx.fuel_use_multiplier)
        });
        let current = cars.current(&ctx.session);
        let base: Vec<(usize, Vec<usize>)> =
            current.iter().map(|(_, g, e)| (*g, e.clone())).collect();
        level_draws(&ridge, &current, &base, |_| fallback.ln(), COLD_USE_SD, rng)
    }

    /// Our most-worn tyre's log wear per lap at the knots, [`KNOT_COUNT`] per compound of `layout`,
    /// normalised by the tyre-wear multiplier: the posterior mean and [`DRAWS`] draws
    fn fit_wear(
        &self,
        ctx: &FitContext,
        layout: &Layout,
        priors: &ShippedPriors,
        rng: &mut impl rand::Rng,
    ) -> (Vec<f64>, Vec<Vec<f64>>) {
        let mut prior = Gaussian::new(KNOT_COUNT * layout.n());
        for (c, compound) in layout.compounds.iter().enumerate() {
            prior.curve(KNOT_COUNT * c, priors.wear_curve(&ctx.class, compound));
        }
        let rows: Vec<DesignRow> = self
            .batches()
            .flat_map(|batch| batch.laps.values())
            .filter(|row| row.class == ctx.class && clean_wear(row))
            // A lap on two compounds can't say which one wore its most-worn tyre
            .filter(|row| one_compound(row))
            .filter_map(|row| {
                let c = layout.index(row.front_compound.as_ref()?);
                let wear = row.wear_pct.filter(|w| w.is_finite() && *w > 0.0)?;
                let wetness = row.wetness_avg_pct.filter(|w| w.is_finite())? / 100.0;
                let mult = positive_multiplier(row.tyre_wear_multiplier)?;
                Some(DesignRow {
                    y: (wear / mult).ln(),
                    weight: similarity(row, ctx),
                    shared: knot_entries(KNOT_COUNT * c, wetness).collect(),
                    group: None,
                })
            })
            .collect();
        let ridge = fit_ridge(&rows, &prior, &[], WEAR_SIGMA_START, WEAR_SIGMA_MIN);
        let draws = cholesky_sample_draws(&ridge.factor, &ridge.shared, DRAWS, rng);
        (ridge.shared, draws)
    }

    /// Each batch with its Bono Cloud recording, or `None` for this weekend's
    fn sources(&self) -> impl Iterator<Item = (Option<&str>, &Batch)> {
        std::iter::once((None, &self.weekend)).chain(
            self.history
                .iter()
                .map(|(source, batch)| (Some(source.as_str()), batch)),
        )
    }
}

/// Where each shared lap-time parameter sits in the fit's vector, with `n` compounds and `k` a
/// knot of [`KNOTS`] (seven of them):
///
/// | index         | parameter                                                         |
/// |---------------|-------------------------------------------------------------------|
/// | `7c + k`      | compound `c`'s log pace offset at knot `k`                        |
/// | `7n + c`      | compound `c`'s tyre-age scale: on the shipped age-slope curve     |
/// | `8n + c`      | our own extra tyre-age slope on compound `c`                      |
/// | `9n`          | load: log lap time per litre, or per % of energy                  |
/// | `9n + 1`      | close behind a car (fitted, then left out: the simulator blocks)  |
/// | `9n + 2`      | faster-class cars that lapped this car (log time per pass, >= 0)  |
/// | `9n + 3`      | slower-class cars overtaken on track (log time per pass, >= 0)    |
/// | `9n + 4`      | track temperature: log lap time per °C from [`TRACK_REF_C`]       |
/// | `9n + 5`      | our own extra log pace per unit of wetness                        |
/// | `9n + 6`      | our bodywork damage's log pace loss (fitted, then left out)       |
/// | `9n + 7 + s`  | this weekend's session `s`'s log level, shared by every car       |
///
/// The last two compounds are a generic dry slick and generic Wets, standing for any compound
/// the fit has no laps on. Between knots a curve is linear. A compound's log lap time per lap of
/// effective tyre age is its scale times its shipped curve (`ages`): one number for every wetness,
/// set where its laps' tyre ages vary most. A wetness step's laps are mostly of one stint, their
/// tyre age rising with the session clock, so a slope of the step's own would read anything that
/// changes with time there (the water rising under a reported step, the whole field slowing) as
/// the tyres ageing. Each car's level (its offset for its weekend plus its deviation in each
/// session) isn't here: those are eliminated before the dense solve (see [`fit_ridge`]). Our own base pace is our car's offset. Bono Cloud's sessions have
/// no shared level: their shifts stay in each car's deviations
#[derive(Clone, Debug)]
struct Layout {
    compounds: Vec<Compound>,
    sessions: Vec<SessionId>,
    /// Each compound's shipped age-slope curve (its means), which its scale multiplies
    ages: Vec<[f64; KNOT_COUNT]>,
}

impl Layout {
    /// `named` with the generic compounds after them, in `class`
    fn new(
        named: Vec<Compound>,
        sessions: Vec<SessionId>,
        class: &str,
        priors: &ShippedPriors,
    ) -> Self {
        let mut compounds = named;
        compounds.extend([generic(false), generic(true)]);
        let ages = (compounds.iter())
            .map(|compound| priors.age_slope_curve(class, compound).mean)
            .collect();
        Self {
            compounds,
            sessions,
            ages,
        }
    }

    fn n(&self) -> usize {
        self.compounds.len()
    }

    fn pace(&self, c: usize) -> usize {
        KNOT_COUNT * c
    }

    fn age(&self, c: usize) -> usize {
        KNOT_COUNT * self.n() + c
    }

    /// Our own extra tyre-age slope by kind (`wet: false` for all dry slicks, `wet: true` for all
    /// wets). Shared across compounds of the same kind as an additive offset per lap (not scaled by
    /// `at(ages[c], wetness)`), eliminating unseen-compound rectification bias once we have laps on
    /// any compound of that kind.
    fn our_age(&self, wet: bool) -> usize {
        (KNOT_COUNT + 1) * self.n() + usize::from(wet)
    }

    fn load(&self) -> usize {
        (KNOT_COUNT + 1) * self.n() + 2
    }

    /// Compound `c`'s log lap time per lap of tyre age at a wetness under `beta`, ours with our
    /// own extra
    fn age_slope(&self, beta: &[f64], c: usize, wetness: f64, ours: bool) -> f64 {
        beta[self.age(c)] * at(&self.ages[c], wetness)
            + if ours {
                beta[self.our_age(self.compounds[c].wet)]
            } else {
                0.0
            }
    }

    fn close(&self) -> usize {
        self.load() + 1
    }

    fn faster_passed_by(&self) -> usize {
        self.load() + 2
    }

    fn slower_passed(&self) -> usize {
        self.load() + 3
    }

    fn temp(&self) -> usize {
        self.load() + 4
    }

    fn our_wet(&self) -> usize {
        self.load() + 5
    }

    /// On our laps since our bodywork damage only: the simulator adds the damage residual instead
    fn damage(&self) -> usize {
        self.load() + 6
    }

    /// Field-shared saturating within-session track evolution (`ln(1 + t_min / EVO_TAU_MIN)`):
    /// de-confounds rubbering-in from tyre degradation during fitting; current level is absorbed
    /// into session levels so simulated future laps start at current grip without extrapolating.
    fn evo(&self) -> usize {
        self.load() + 7
    }

    /// Cold-tyre warmup log lap-time sensitivity per °C of force-weighted cold-grip deficit
    /// (`>= 0`). Fitted alongside lap-time slopes so cold laps do not bias `age_slope`, and
    /// queried lap-by-lap by the simulator and `StopOptions`.
    fn warmup_g(&self) -> usize {
        self.load() + 8
    }

    /// A session of this weekend's level, when it's in the fit
    fn session(&self, session: &SessionId) -> Option<usize> {
        let s = self.sessions.iter().position(|s| s == session)?;
        Some(self.load() + 9 + s)
    }

    fn len(&self) -> usize {
        self.load() + 9 + self.sessions.len()
    }

    /// A compound's place: the fitted one of its name in any case, else the generic one of its
    /// kind
    fn index(&self, compound: &Compound) -> usize {
        self.compounds
            .iter()
            .position(|c| !c.name.is_empty() && c.name.eq_ignore_ascii_case(&compound.name))
            .unwrap_or(self.n() - 2 + usize::from(compound.wet))
    }

    /// A lap's non-zero entries in the shared parameters, its session's level aside
    fn entries(&self, lap: &LapConditions, ours: bool, close: bool) -> Vec<(usize, f64)> {
        let tyre_age = finite_or(Some(lap.tyre_age), 0.0).max(0.0);
        let load = finite_or(Some(lap.load), 0.0).max(0.0);
        let faster_passed_by = finite_or(Some(lap.faster_passed_by), 0.0).max(0.0);
        let slower_passed = finite_or(Some(lap.slower_passed), 0.0).max(0.0);
        let track_c = finite_or(Some(lap.track_c), TRACK_REF_C);
        let c = self.index(lap.compound);
        let mut x = Vec::with_capacity(13);
        x.extend(knot_entries(self.pace(c), lap.wetness));
        x.push((self.age(c), at(&self.ages[c], lap.wetness) * tyre_age));
        if ours {
            x.push((self.our_age(self.compounds[c].wet), tyre_age));
        }
        x.push((self.load(), load));
        if close {
            x.push((self.close(), 1.0));
        }
        if faster_passed_by > 0.0 {
            x.push((self.faster_passed_by(), faster_passed_by));
        }
        if slower_passed > 0.0 {
            x.push((self.slower_passed(), slower_passed));
        }
        x.push((self.temp(), track_c - TRACK_REF_C));
        if ours {
            x.push((self.our_wet(), knot_wetness(lap.wetness)));
        }
        x
    }

    /// A lap's log time beyond its car's level under `beta`. Ageing tyres, heavier fuel, and
    /// multiclass traffic never make a car faster, so their slopes are clamped at 0 on every draw.
    fn log_offset(&self, beta: &[f64], lap: &LapConditions, ours: bool, close: bool) -> f64 {
        let tyre_age = finite_or(Some(lap.tyre_age), 0.0).max(0.0);
        let load = finite_or(Some(lap.load), 0.0).max(0.0);
        let faster_passed_by = finite_or(Some(lap.faster_passed_by), 0.0).max(0.0);
        let slower_passed = finite_or(Some(lap.slower_passed), 0.0).max(0.0);
        let track_c = finite_or(Some(lap.track_c), TRACK_REF_C);
        let c = self.index(lap.compound);
        let pace: f64 = knot_entries(self.pace(c), lap.wetness)
            .map(|(i, h)| beta[i] * h)
            .sum();
        let mut total = pace
            + self.age_slope(beta, c, lap.wetness, ours).max(0.0) * tyre_age
            + beta[self.load()].max(0.0) * load
            + beta[self.temp()] * (track_c - TRACK_REF_C);
        if close {
            total += beta[self.close()];
        }
        if faster_passed_by > 0.0 {
            total += beta[self.faster_passed_by()].max(0.0) * faster_passed_by;
        }
        if slower_passed > 0.0 {
            total += beta[self.slower_passed()].max(0.0) * slower_passed;
        }
        if ours {
            total += beta[self.our_wet()] * knot_wetness(lap.wetness);
        }
        total
    }
}

/// A compound standing for its whole wet or dry class, to read the priors with
fn generic(wet: bool) -> Compound {
    Compound {
        name: String::new(),
        wet,
    }
}

/// A wetness as the knots read it: 0 to 1, 0 when it isn't finite
fn knot_wetness(wetness: f64) -> f64 {
    if wetness.is_finite() {
        wetness.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The weights of [`KNOTS`] at a wetness: linear between the two around it
pub(super) fn hats(wetness: f64) -> [f64; KNOT_COUNT] {
    let w = knot_wetness(wetness);
    let i = (0..KNOT_COUNT - 2)
        .find(|&i| w <= KNOTS[i + 1])
        .unwrap_or(KNOT_COUNT - 2);
    let t = (w - KNOTS[i]) / (KNOTS[i + 1] - KNOTS[i]);
    let mut h = [0.0; KNOT_COUNT];
    h[i] = 1.0 - t;
    h[i + 1] = t;
    h
}

/// The spread of a compound's tyre-age scale: its shipped curve's tightest knot's, relative to
/// the knot's mean, so no knot's slope is looser than shipped. 1 when no knot's mean is positive
fn age_scale_sd(curve: &WetnessPriorCurve) -> f64 {
    let tightest = (curve.mean.iter().zip(&curve.sd))
        .filter(|(mean, _)| **mean > 0.0)
        .map(|(mean, sd)| sd / mean)
        .fold(f64::INFINITY, f64::min);
    if tightest.is_finite() { tightest } else { 1.0 }
}

/// A curve over the knots at a wetness
fn at(curve: &[f64; KNOT_COUNT], wetness: f64) -> f64 {
    hats(wetness).iter().zip(curve).map(|(h, c)| h * c).sum()
}

/// The non-zero entries of a curve over the knots starting at `offset`, at a wetness
fn knot_entries(offset: usize, wetness: f64) -> impl Iterator<Item = (usize, f64)> {
    hats(wetness)
        .into_iter()
        .enumerate()
        .filter(|(_, h)| *h > 0.0)
        .map(move |(k, h)| (offset + k, h))
}

/// How many times the lap-time and other fits are solved, reweighing laps by their residual
/// between solves
const PASSES: usize = 3;
/// Huber's threshold in residual spreads (the usual 1.345, 95% efficient on clean laps)
const HUBER_K: f64 = 1.345;
/// A normal spread per median absolute deviation
const MAD_TO_SD: f64 = 1.4826;
/// Lap noise on log lap time: the first pass's guess, and the least (so a few identical laps
/// don't make every other lap an outlier)
const LAP_SIGMA_START: f64 = 0.005;
const LAP_SIGMA_MIN: f64 = 0.001;
/// A car's offset for its weekend: centred on its laps' median, practically flat. Its deviation
/// in a session, shrunk to 0
const CAR_OFFSET_SD: f64 = 0.5;
const CAR_SESSION_SD: f64 = 0.01;
/// The prior correlation of a curve's adjacent knots' departures from the shipped means (see
/// [`Gaussian::curve`]): a knot without laps follows a neighbour's within its own shipped spread.
/// A guess: knots two apart correlate 0.49, three apart 0.34
const KNOT_CORRELATION: f64 = 0.7;
/// The traffic and temperature terms: close and temperature centred on 0; multiclass traffic
/// terms have small positive priors (~0.4% yielding to a faster class, ~0.3% lapping a slower one)
const CLOSE_SD: f64 = 0.01;
const LAPPED_MEAN: f64 = 0.004;
const LAPPED_SD: f64 = 0.004;
const SLOWER_PASS_MEAN: f64 = 0.003;
const SLOWER_PASS_SD: f64 = 0.003;
/// Non-pit share within [`TRAFFIC_CLOSE_S`] of any car ahead that marks an unfinished close lap
const CLOSE_SHARE_MIN: f64 = 0.15;
const TEMP_SD: f64 = 0.0005;
/// A session of this weekend's shared level, centred on 0: how far the whole field may shift
/// from one session to another (rubber, a time of day). A guess
const SESSION_LEVEL_SD: f64 = 0.02;
/// Our own deviations from the class, centred on 0. Guesses
const OUR_WET_SD: f64 = 0.02;
const OUR_AGE_SD: f64 = 0.0003;
/// Within-session saturating track evolution time scale (minutes), prior SD (log lap time per
/// unit of `ln(1 + t_min / EVO_TAU_MIN)`; non-positive: rubbering-in only improves grip), and
/// minimum post-stop overlap required before activating `evo` so a single crashed car pitting
/// early in a no-stop sprint cannot create a collinear `evo < 0` vs `age > 0` tug-of-war.
const EVO_TAU_MIN: f64 = 20.0;
const EVO_SD: f64 = 0.005;
const EVO_MIN_POST_STOP_CARS: usize = 3;
const EVO_MIN_POST_STOP_LAPS: usize = 15;
/// Our bodywork damage's log pace loss, centred on 0 and never negative: weakly informative, so
/// our damaged laps set it wherever a clean lap of ours sets our level, and otherwise it shares
/// their slowness with our level in the session. A guess: two spreads (~6%) cover most damage
/// still driven on, short of [`DAMAGE_MOST_SHARE`]
const DAMAGE_SD: f64 = 0.03;
/// Closer than this behind a car at both ends of a lap, it was held up
pub(crate) const TRAFFIC_CLOSE_S: f64 = 1.0;
/// Track temperature's reference, °C: its term is 0 here
const TRACK_REF_C: f64 = 25.0;
/// Similarity weights for another track's and another game build's laps. Guesses until tuned on
/// held-out history
const OTHER_TRACK_WEIGHT: f64 = 0.3;
const OTHER_BUILD_WEIGHT: f64 = 0.5;
/// The chance a stop that kept its compound changed tyres, when Stage 1.2 hasn't weighed it
const UNREAD_TYRE_P: f64 = 0.5;
/// A car without laps: its log level's spread around the class's mean level, or around our
/// `mEstimatedLapTime`. A guess at the class's spread (~3 s on a 100 s lap)
const COLD_LEVEL_SD: f64 = 0.03;
/// Without laps or an estimate. A guess
const GUESSED_LAP_S: f64 = 100.0;
/// How fast the recent residual follows the latest lap
const RECENT_ALPHA: f64 = 0.3;
/// The damage residual's most, as a share of our clean lap: a guess at the worst bodywork damage
/// that's still driven on. It bounds a residual read from a lap or from the live sectors (a spin
/// in a sector whose impact time isn't known would otherwise read as damage)
const DAMAGE_MOST_SHARE: f64 = 0.1;
/// Where a use curve starts in the use fit's shared parameters: the dry slicks' at 0, the
/// Wets' at this
const USE_CURVES: usize = KNOT_COUNT;
/// The use fit: log noise, the curves' spread around no wetness effect, a car's offset and
/// session deviation, and a car without readings' spread
const USE_SIGMA_START: f64 = 0.05;
const USE_SIGMA_MIN: f64 = 0.005;
const USE_CURVE_SD: f64 = 0.1;
const CAR_USE_SD: f64 = 0.5;
const CAR_SESSION_USE_SD: f64 = 0.03;
const COLD_USE_SD: f64 = 0.15;
/// The wear fit's log noise
const WEAR_SIGMA_START: f64 = 0.3;
const WEAR_SIGMA_MIN: f64 = 0.05;
/// A battle: this close behind a same-class car as the lap began
const PASS_GAP_S: f64 = 1.0;
const NEWTON_STEPS: usize = 8;
/// A Newton step halved below this share is given up on: the fit has converged
const MIN_NEWTON_SCALE: f64 = 1e-3;

/// One lap as the lap-time fit reads it
struct LapFacts<'a> {
    row: &'a LapRow,
    /// Its Bono Cloud recording, or `None` for this weekend's
    source: Option<&'a str>,
    /// `ln(time_s)`
    y: f64,
    /// Another track's or build's lap counts for less
    weight: f64,
    compound: &'a Compound,
    /// 0 to 1
    wetness: f64,
    load: f64,
    track_c: f64,
    /// Saturating session-time evolution coordinate `ln(1 + t_min / EVO_TAU_MIN)` (0 for history)
    evo_x: f64,
    /// True when this lap occurred after at least one recorded pit stop in this session
    post_stop: bool,
    /// Force-weighted cold-tyre temperature deficit (°C) on this lap
    cold_deficit_c: f64,
    close: bool,
    faster_passed_by: f64,
    slower_passed: f64,
    /// Its tyres at the start, with each case's chance: one case, or two after a stop that may
    /// have kept the tyres. A case is its set's compound groups (see [`compound_groups`]): each
    /// compound with its pace weight and effective tyre age
    cases: Vec<(f64, Vec<(Compound, f64, f64)>)>,
    /// One of our laps this session completed wholly after our bodywork damage, fitted with the
    /// damage's offset
    damaged: bool,
    /// In the fit: clean, green and past lap 1; a rival's (or ours from before) without heavy
    /// damage, ours since our damage only when `damaged` and no parts are off
    in_fit: bool,
}

impl LapFacts<'_> {
    fn conditions<'c>(&self, compound: &'c Compound, tyre_age: f64) -> LapConditions<'c> {
        LapConditions {
            compound,
            wetness: self.wetness,
            tyre_age,
            load: self.load,
            faster_passed_by: self.faster_passed_by,
            slower_passed: self.slower_passed,
            track_c: self.track_c,
        }
    }

    /// A tyre case's non-zero entries in the shared parameters: its compound groups' entries,
    /// each at its pace weight. The terms every group shares sum to their own, as the weights sum
    /// to 1
    fn entries(&self, layout: &Layout, groups: &[(Compound, f64, f64)]) -> Vec<(usize, f64)> {
        let mut x: Vec<(usize, f64)> = Vec::with_capacity(12);
        for (compound, weight, age) in groups {
            let lap = self.conditions(compound, *age);
            for (i, v) in layout.entries(&lap, self.row.is_player, self.close) {
                match x.iter_mut().find(|e| e.0 == i) {
                    Some(e) => e.1 += weight * v,
                    None => x.push((i, weight * v)),
                }
            }
        }
        x
    }

    /// Its log time beyond its car's level under `beta`, over its tyre cases: on a clear road
    /// when `clear`, else in the traffic it had
    fn log_offset(&self, layout: &Layout, beta: &[f64], clear: bool) -> f64 {
        self.cases
            .iter()
            .map(|(p, groups)| {
                let offset: f64 = (groups.iter())
                    .map(|(compound, weight, age)| {
                        let mut lap = self.conditions(compound, *age);
                        if clear {
                            lap.faster_passed_by = 0.0;
                            lap.slower_passed = 0.0;
                        }
                        let close = self.close && !clear;
                        weight * layout.log_offset(beta, &lap, self.row.is_player, close)
                    })
                    .sum();
                p * offset
            })
            .sum()
    }
}

/// All four wheels' values, when every one is a number
fn all_four(values: &[Option<f64>; 4]) -> Option<[f64; 4]> {
    let mut out = [0.0; 4];
    for (o, v) in out.iter_mut().zip(values) {
        *o = v.filter(|v| v.is_finite())?;
    }
    Some(out)
}

/// A lap on one compound front and rear, or without a rear compound read
fn one_compound(row: &LapRow) -> bool {
    match (&row.front_compound, &row.rear_compound) {
        (Some(front), Some(rear)) => front.name.eq_ignore_ascii_case(&rear.name),
        _ => true,
    }
}

/// Our tyres by corner at the start of `row`, its fronts on `front` and its rears on the lap's
/// rear compound: each corner's laps since its last change, plus the laps a used tyre fitted
/// then was worth (its life as it went on, see [`fitted_life`], worn at the corner's share of
/// `dry_wear`). `None` when a stop before it doesn't say which corners it changed
fn our_corners(
    batch: &Batch,
    row: &LapRow,
    front: &Compound,
    before: &[&PitStopRecord],
    corners: &CornerModel,
    dry_wear: &(BTreeMap<String, f64>, Option<f64>),
) -> Option<[CornerTyre; 4]> {
    let changed: Vec<[bool; 4]> = (before.iter())
        .map(|stop| stop.corners_changed)
        .collect::<Option<_>>()?;
    let rear = row.rear_compound.as_ref().unwrap_or(front);
    Some(std::array::from_fn(|c| {
        let compound = if c < 2 { front } else { rear };
        let last = (before.iter().zip(&changed))
            .rev()
            .find(|(_, changed)| changed[c])
            .map(|(stop, _)| stop.lap);
        let since = (row.lap - 1 - last.unwrap_or(0)).max(0) as f64;
        let life_at = |lap: i64| {
            let key = (row.session.clone(), row.vehicle_id, lap);
            (batch.laps.get(&key)).and_then(|l| l.wheel_life_start_pct[c])
        };
        let life = match last {
            Some(stop_lap) => fitted_life(life_at(stop_lap + 1), life_at(stop_lap + 2)),
            None => life_at(1),
        };
        let wear = (dry_wear.0.get(&compound.name.to_lowercase()).copied())
            .or(dry_wear.1)
            .map(|w| w * corners.wear_ratio[c]);
        let used = match (life, wear) {
            (Some(life), Some(wear)) if life < NEW_TYRE_LIFE_PCT && wear > 0.0 => {
                (100.0 - life).max(0.0) / wear
            }
            _ => 0.0,
        };
        CornerTyre {
            compound: compound.clone(),
            laps: since + used,
            tread_pct: None,
            flat: false,
            detached: false,
            warmup_deficit_c: 0.0,
        }
    }))
}

/// A changed tyre's life as it went on at a stop: the out lap's at its start, or, when the box
/// comes after the line (as at Monza), the next lap's (or the out lap's at its end), the out lap
/// having started on the old tyre. The higher of the two, as a tyre that went on has more life than
/// the one that came off and wears on the out lap
pub(crate) fn fitted_life(out_lap: Option<f64>, next_lap: Option<f64>) -> Option<f64> {
    match (out_lap, next_lap) {
        (Some(out), Some(next)) => Some(out.max(next)),
        (out, next) => out.or(next),
    }
}

/// A car's tyre laps at the start of `lap`, from its stops before it and the chance each changed
/// tyres, with each case's chance. Only the last stop branches; an earlier one is taken as its
/// likelier case. With no stop, the set dates from the session's start
fn tyre_laps(
    lap: i64,
    before: &[&PitStopRecord],
    p_changed: impl Fn(&PitStopRecord) -> f64,
) -> Vec<(f64, f64)> {
    let since = |stop_lap: i64| (lap - 1 - stop_lap).max(0) as f64;
    let Some((last, earlier)) = before.split_last() else {
        return vec![(1.0, since(0))];
    };
    let p = p_changed(last).clamp(0.0, 1.0);
    let kept_since = earlier
        .iter()
        .rev()
        .find(|stop| p_changed(stop) >= 0.5)
        .map_or(0, |stop| stop.lap);
    [(p, since(last.lap)), (1.0 - p, since(kept_since))]
        .into_iter()
        .filter(|&(p, _)| p > 0.0)
        .collect()
}

/// The lap-time fit
struct LapFit {
    layout: Layout,
    ridge: Ridge,
    mean: LevelDraw,
    draws: Vec<LevelDraw>,
    /// Each fact's car level in its session at the mean, its session's shared level included,
    /// where its car is in the fit
    levels: Vec<Option<f64>>,
}

/// The lap-time fit. A car without laps in the current session draws its level around the mean
/// level of this weekend's cars; without any, of Bono Cloud's on this track (ours when it's
/// there, else the class's); without those, our `mEstimatedLapTime` at its reference conditions
fn fit_laps<'a>(
    facts: &[LapFacts<'a>],
    ctx: &'a FitContext,
    load_prior: Estimate,
    full: f64,
    priors: &ShippedPriors,
    rng: &mut impl rand::Rng,
) -> LapFit {
    // The fitted laps' compounds and those we can fit, and this weekend's sessions
    let mut compounds: Vec<Compound> = Vec::new();
    let fitted = (facts.iter().filter(|f| f.in_fit)).flat_map(|f| {
        let groups = f.cases.iter().flat_map(|(_, groups)| groups);
        std::iter::once(f.compound).chain(groups.map(|(compound, _, _)| compound))
    });
    for compound in fitted.chain(&ctx.compounds) {
        let known = compounds
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&compound.name));
        if !compound.name.is_empty() && !known {
            compounds.push(compound.clone());
        }
    }
    let mut sessions = vec![ctx.session.clone()];
    for fact in facts.iter().filter(|f| f.in_fit && f.source.is_none()) {
        if !sessions.contains(&fact.row.session) {
            sessions.push(fact.row.session.clone());
        }
    }
    let layout = Layout::new(compounds, sessions, &ctx.class, priors);
    let session_level = |f: &LapFacts| {
        f.source
            .is_none()
            .then(|| layout.session(&f.row.session))
            .flatten()
    };

    let mut post_stop_cars = std::collections::BTreeSet::new();
    let mut post_stop_laps = 0usize;
    for f in facts
        .iter()
        .filter(|f| f.in_fit && f.source.is_none() && f.row.session == ctx.session && f.post_stop)
    {
        post_stop_cars.insert(f.row.vehicle_id);
        post_stop_laps += 1;
    }
    let has_post_stop =
        post_stop_cars.len() >= EVO_MIN_POST_STOP_CARS && post_stop_laps >= EVO_MIN_POST_STOP_LAPS;
    let mut cars = Cars::default();
    let mut rows = Vec::new();
    let mut our_fitted_compounds = vec![false; layout.n()];
    for fact in facts.iter().filter(|f| f.in_fit) {
        let (g, j) = cars.slot(fact.source, fact.row, ctx, fact.y);
        for (p, groups) in &fact.cases {
            let p = *p;
            if fact.row.is_player {
                for (compound, _, _) in groups {
                    our_fitted_compounds[layout.index(compound)] = true;
                }
            }
            let mut shared = fact.entries(&layout, groups);
            shared.extend(session_level(fact).map(|s| (s, 1.0)));
            if has_post_stop && fact.source.is_none() && fact.evo_x > 0.0 {
                shared.push((layout.evo(), fact.evo_x));
            }
            if fact.cold_deficit_c > 0.0 {
                shared.push((layout.warmup_g(), fact.cold_deficit_c));
            }
            if fact.damaged {
                shared.push((layout.damage(), 1.0));
            }
            rows.push(DesignRow {
                y: fact.y,
                weight: fact.weight * p,
                shared,
                group: Some((g, vec![(0, 1.0), (j, 1.0)])),
            });
        }
    }
    let mut prior = layout.prior(&ctx.class, load_prior, priors);
    let car_priors = cars.priors(CAR_OFFSET_SD, CAR_SESSION_SD);
    let mut ridge = fit_ridge(&rows, &prior, &car_priors, LAP_SIGMA_START, LAP_SIGMA_MIN);
    // Tyre ageing and fuel load cannot make a car faster; on a drying track, track evolution can
    // pull an unconstrained age slope negative and bias car levels upward. Pin any negative slope
    // at 0 and refit so car levels and pace offsets stay consistent.
    let mut pinned = vec![false; layout.len()];
    for _ in 0..3 {
        let mut any = false;
        let mut pin = |i: usize| {
            if !pinned[i] {
                pinned[i] = true;
                prior.pin_zero(i);
                any = true;
            }
        };
        // Neither load, damage, warmup deficit, nor multiclass traffic can make a car faster
        for i in [
            layout.load(),
            layout.damage(),
            layout.faster_passed_by(),
            layout.slower_passed(),
            layout.warmup_g(),
        ] {
            if ridge.shared[i] < 0.0 {
                pin(i);
            }
        }
        // Track rubbering-in only improves grip (non-positive); rising water or slowing traffic
        // must not pull `evo` positive and shift dry pace baselines.
        if ridge.shared[layout.evo()] > 0.0 {
            pin(layout.evo());
        }
        for c in 0..layout.n() {
            let i = layout.age(c);
            if ridge.shared[i] < 0.0 {
                pin(i);
            }
        }
        // Only pin a kind-shared `our_age(wet)` if it drives a compound of that kind *with fitted
        // laps of ours* negative; unseen or 0-deg compounds are floored individually by `.max(0.0)`
        // at evaluation time so they cannot erase a valid human-vs-AI offset on observed compounds.
        for wet in [false, true] {
            let oi = layout.our_age(wet);
            if ridge.shared[oi] < 0.0 {
                let drives_observed_neg = (0..layout.n()).any(|c| {
                    layout.compounds[c].wet == wet
                        && our_fitted_compounds[c]
                        && (0..KNOT_COUNT).any(|k| {
                            ridge.shared[layout.age(c)].max(0.0) * layout.ages[c][k]
                                + ridge.shared[oi]
                                < 0.0
                        })
                });
                if drives_observed_neg {
                    pin(oi);
                }
            }
        }
        if !any {
            break;
        }
        ridge = fit_ridge(&rows, &prior, &car_priors, LAP_SIGMA_START, LAP_SIGMA_MIN);
    }
    // Every level in the current session includes its shared level. Our estimate is taken at half
    // a tank and the current track temperature, so in each draw the level puts it there
    let now = layout
        .session(&ctx.session)
        .expect("the current session is laid out");
    let current_evo_x = if has_post_stop {
        facts
            .iter()
            .filter(|f| f.source.is_none() && f.row.session == ctx.session)
            .map(|f| f.evo_x)
            .fold(0.0_f64, f64::max)
    } else {
        0.0
    };
    let estimate = valid(ctx.estimated_lap_time_s)
        .unwrap_or(GUESSED_LAP_S)
        .ln();
    let track_c = finite_or(ctx.track_temp_c, TRACK_REF_C);
    let anchor = |shared: &[f64]| {
        estimate
            - shared[layout.load()].max(0.0) * full / 2.0
            - shared[layout.temp()] * (track_c - TRACK_REF_C)
            - shared[now]
            - shared[layout.evo()] * current_evo_x
    };
    let current = cars.current(&ctx.session);
    let (mut mean, mut draws) = level_draws(
        &ridge,
        &current,
        &cars.base(&ctx.session),
        anchor,
        COLD_LEVEL_SD,
        rng,
    );
    for draw in std::iter::once(&mut mean).chain(&mut draws) {
        let by = draw.shared[now] + draw.shared[layout.evo()] * current_evo_x;
        draw.shift(by);
    }
    let group_means: Vec<Vec<f64>> = ridge.groups.iter().map(|g| g.mean(&ridge.shared)).collect();
    let levels = facts
        .iter()
        .map(|f| {
            let (g, j) = cars.find(f.source, f.row.vehicle_id, &f.row.session)?;
            let session = session_level(f).map_or(0.0, |s| ridge.shared[s]);
            let evo = if has_post_stop && f.source.is_none() {
                ridge.shared[layout.evo()] * f.evo_x
            } else {
                0.0
            };
            let warmup = ridge.shared[layout.warmup_g()].max(0.0) * f.cold_deficit_c;
            Some(group_means[g][0] + group_means[g][j] + session + evo + warmup)
        })
        .collect();
    LapFit {
        layout,
        ridge,
        mean,
        draws,
        levels,
    }
}

impl Layout {
    /// The prior: each compound's pace curve centred on the shipped one and its tyre-age scale on
    /// 1, load on the shipped coefficient, the rest on 0
    fn prior(&self, class: &str, load_prior: Estimate, priors: &ShippedPriors) -> Gaussian {
        let mut prior = Gaussian::new(self.len());
        for (c, compound) in self.compounds.iter().enumerate() {
            prior.curve(self.pace(c), priors.pace_curve(class, compound));
            let age = priors.age_slope_curve(class, compound);
            prior.single(self.age(c), 1.0, age_scale_sd(age));
        }
        prior.single(self.our_age(false), 0.0, OUR_AGE_SD);
        prior.single(self.our_age(true), 0.0, OUR_AGE_SD);
        prior.single(self.load(), load_prior.mean, load_prior.sd);
        prior.single(self.close(), 0.0, CLOSE_SD);
        prior.single(self.faster_passed_by(), LAPPED_MEAN, LAPPED_SD);
        prior.single(self.slower_passed(), SLOWER_PASS_MEAN, SLOWER_PASS_SD);
        prior.single(self.temp(), 0.0, TEMP_SD);
        prior.single(self.our_wet(), 0.0, OUR_WET_SD);
        prior.single(self.damage(), 0.0, DAMAGE_SD);
        prior.single(self.evo(), 0.0, EVO_SD);
        prior.single(
            self.warmup_g(),
            priors.warmup.g_log_per_c,
            priors.warmup.g_log_per_c_sd,
        );
        for session in &self.sessions {
            let s = self.session(session).expect("a laid-out session");
            prior.single(s, 0.0, SESSION_LEVEL_SD);
        }
        prior
    }
}

/// The cars of a fit, each a group of the ridge's: its offset for its weekend (entry 0), then a
/// deviation for each session it has laps in (entries 1 on). A car of this weekend always has one
/// for the current session, which is the one predicted
#[derive(Default)]
struct Cars<'a> {
    index: BTreeMap<(Option<&'a str>, i64), usize>,
    sessions: Vec<Vec<&'a SessionId>>,
    /// Each car's responses, to centre its offset on
    ys: Vec<Vec<f64>>,
    /// Each car is ours, and has all its laps on this track
    ours: Vec<bool>,
    here: Vec<bool>,
}

impl<'a> Cars<'a> {
    /// A row's car's group and its session's entry, made as needed, with one more response
    fn slot(
        &mut self,
        source: Option<&'a str>,
        row: &'a LapRow,
        ctx: &'a FitContext,
        y: f64,
    ) -> (usize, usize) {
        let g = *self
            .index
            .entry((source, row.vehicle_id))
            .or_insert_with(|| {
                self.sessions.push(if source.is_none() {
                    vec![&ctx.session]
                } else {
                    vec![]
                });
                self.ys.push(Vec::new());
                self.ours.push(false);
                self.here.push(true);
                self.sessions.len() - 1
            });
        self.ys[g].push(y);
        self.ours[g] |= row.is_player;
        self.here[g] &= row.track == ctx.track;
        let sessions = &mut self.sessions[g];
        let j = sessions
            .iter()
            .position(|s| **s == row.session)
            .unwrap_or_else(|| {
                sessions.push(&row.session);
                sessions.len() - 1
            });
        (g, 1 + j)
    }

    fn find(
        &self,
        source: Option<&str>,
        vehicle: i64,
        session: &SessionId,
    ) -> Option<(usize, usize)> {
        let g = *self.index.get(&(source, vehicle))?;
        let j = self.sessions[g].iter().position(|s| *s == session)?;
        Some((g, 1 + j))
    }

    fn priors(&self, offset_sd: f64, session_sd: f64) -> Vec<GroupPrior> {
        self.ys
            .iter()
            .zip(&self.sessions)
            .map(|(ys, sessions)| {
                let centre = median(&mut ys.clone()).unwrap_or(0.0);
                let n = sessions.len();
                GroupPrior {
                    mean: std::iter::once(centre).chain(vec![0.0; n]).collect(),
                    sd: std::iter::once(offset_sd)
                        .chain(vec![session_sd; n])
                        .collect(),
                }
            })
            .collect()
    }

    /// This weekend's cars, each with its group and the entries whose sum is its level in the
    /// current session
    fn current(&self, current: &SessionId) -> Vec<(i64, usize, Vec<usize>)> {
        self.index
            .iter()
            .filter(|((source, _), _)| source.is_none())
            .filter_map(|(&(_, vehicle), &g)| {
                let j = self.sessions[g].iter().position(|s| *s == current)?;
                Some((vehicle, g, vec![0, 1 + j]))
            })
            .collect()
    }

    /// The groups whose mean level a car without laps is drawn around, with their level's
    /// entries: this weekend's cars in the current session; without any, Bono Cloud's cars with
    /// every lap on this track, by their offset, ours alone when it's among them
    fn base(&self, current: &SessionId) -> Vec<(usize, Vec<usize>)> {
        let now: Vec<(usize, Vec<usize>)> = self
            .current(current)
            .into_iter()
            .map(|(_, g, entries)| (g, entries))
            .collect();
        if !now.is_empty() {
            return now;
        }
        let history = |ours_only: bool| -> Vec<(usize, Vec<usize>)> {
            self.index
                .iter()
                .filter(|&(&(source, _), &g)| {
                    source.is_some() && self.here[g] && (self.ours[g] || !ours_only)
                })
                .map(|(_, &g)| (g, vec![0]))
                .collect()
        };
        let ours = history(true);
        if ours.is_empty() {
            history(false)
        } else {
            ours
        }
    }
}

/// The posterior mean and [`DRAWS`] draws of a fit's shared parameters with each of `cars`'
/// level: the sum of its group's listed entries. A car without laps draws its own level, by
/// `spread`, around the mean level of `base`'s groups, or `anchor`'s given the shared parameters
/// when there are none
fn level_draws(
    ridge: &Ridge,
    cars: &[(i64, usize, Vec<usize>)],
    base: &[(usize, Vec<usize>)],
    anchor: impl Fn(&[f64]) -> f64,
    spread: f64,
    rng: &mut impl rand::Rng,
) -> (LevelDraw, Vec<LevelDraw>) {
    // Every group drawn, once each
    let mut groups: Vec<usize> = cars.iter().map(|(_, g, _)| *g).collect();
    for (g, _) in base {
        if !groups.contains(g) {
            groups.push(*g);
        }
    }
    let draw = |shared: Vec<f64>, us: &[Vec<f64>], default_sd: f64, seed: u64| {
        let level = |g: usize, entries: &[usize]| {
            let u = &us[groups.iter().position(|x| *x == g).expect("a drawn group")];
            entries.iter().map(|&k| u[k]).sum::<f64>()
        };
        let levels: BTreeMap<i64, f64> = cars
            .iter()
            .map(|(vehicle, g, entries)| (*vehicle, level(*g, entries)))
            .collect();
        let default_level = if base.is_empty() {
            anchor(&shared)
        } else {
            base.iter().map(|(g, e)| level(*g, e)).sum::<f64>() / base.len() as f64
        };
        LevelDraw {
            shared,
            levels,
            default_level,
            default_sd,
            seed,
        }
    };
    let means: Vec<Vec<f64>> = groups
        .iter()
        .map(|&g| ridge.groups[g].mean(&ridge.shared))
        .collect();
    let mean = draw(ridge.shared.clone(), &means, 0.0, 0);
    let draws = ridge
        .draws(&groups, DRAWS, rng)
        .into_iter()
        .map(|(shared, us)| draw(shared, &us, spread, rng.random()))
        .collect();
    (mean, draws)
}

/// A normal prior over a fit's shared parameters, its precision dense
struct Gaussian {
    mean: Vec<f64>,
    /// Row-major
    precision: Vec<f64>,
}

impl Gaussian {
    fn new(n: usize) -> Self {
        Self {
            mean: vec![0.0; n],
            precision: vec![0.0; n * n],
        }
    }

    fn n(&self) -> usize {
        self.mean.len()
    }

    fn single(&mut self, i: usize, mean: f64, sd: f64) {
        let n = self.n();
        self.mean[i] = mean;
        self.precision[i * n + i] += sd.powi(-2);
    }

    /// Pins parameter `i` to 0 independently of its neighbours so the remaining precision matrix
    /// stays symmetric positive definite and neighbour means are untouched.
    fn pin_zero(&mut self, i: usize) {
        let n = self.n();
        for j in 0..n {
            self.precision[i * n + j] = 0.0;
            self.precision[j * n + i] = 0.0;
        }
        self.mean[i] = 0.0;
        self.precision[i * n + i] = 1e12;
    }

    /// A curve over the knots from `offset`, each knot centred on the prior's mean with the
    /// prior's spread, adjacent knots' standardised departures correlated by
    /// [`KNOT_CORRELATION`] `ρ` (an AR(1) over the knots, so knots `k` apart correlate `ρᵏ`). Its
    /// precision is tridiagonal: `1/(1−ρ²)` on the ends of the diagonal, `(1+ρ²)/(1−ρ²)` inside
    /// and `−ρ/(1−ρ²)` beside it, each entry divided by its two knots' spreads
    fn curve(&mut self, offset: usize, prior: &WetnessPriorCurve) {
        let (n, rho) = (self.n(), KNOT_CORRELATION);
        let scale = 1.0 / (1.0 - rho * rho);
        for k in 0..KNOT_COUNT {
            let i = offset + k;
            self.mean[i] = prior.mean[k];
            let inside = if k == 0 || k == KNOT_COUNT - 1 {
                1.0
            } else {
                1.0 + rho * rho
            };
            self.precision[i * n + i] += scale * inside / prior.sd[k].powi(2);
            if k < KNOT_COUNT - 1 {
                let side = -scale * rho / (prior.sd[k] * prior.sd[k + 1]);
                self.precision[i * n + i + 1] += side;
                self.precision[(i + 1) * n + i] += side;
            }
        }
    }
}

/// A group's prior: independent normals on its entries
struct GroupPrior {
    mean: Vec<f64>,
    sd: Vec<f64>,
}

/// One row of a ridge fit: its response, its weight before the Huber passes, its entries in
/// the shared parameters and, when it has one, its group (a car) with its entries there
struct DesignRow {
    y: f64,
    weight: f64,
    shared: Vec<(usize, f64)>,
    group: Option<(usize, Vec<(usize, f64)>)>,
}

/// A group's part of the solved normal equations: its precision `M` (factored), its cross terms
/// with the shared parameters `C` (shared × group, row-major) and its right-hand side `b`. Given
/// the shared parameters `β`, the group's posterior is normal with mean `M⁻¹(b − Cᵀβ)` and
/// precision `M`
struct Group {
    factor: Cholesky,
    cross: Vec<f64>,
    rhs: Vec<f64>,
}

impl Group {
    fn mean(&self, shared: &[f64]) -> Vec<f64> {
        let m = self.factor.n;
        let rhs: Vec<f64> = (0..m)
            .map(|k| {
                let cross: f64 = shared
                    .iter()
                    .enumerate()
                    .map(|(i, b)| self.cross[i * m + k] * b)
                    .sum();
                self.rhs[k] - cross
            })
            .collect();
        cholesky_solve(&self.factor, &rhs)
    }
}

/// A solved ridge fit: the shared parameters' posterior (mean, and its precision factored) after
/// the groups are eliminated, each group's part, and the residuals' spread and Huber threshold
struct Ridge {
    shared: Vec<f64>,
    factor: Cholesky,
    groups: Vec<Group>,
    sigma: f64,
    delta: f64,
}

impl Ridge {
    /// `count` draws of the shared parameters, each with the listed groups drawn from their
    /// posterior given it: together, draws from the joint posterior
    fn draws(
        &self,
        groups: &[usize],
        count: usize,
        rng: &mut impl rand::Rng,
    ) -> Vec<(Vec<f64>, Vec<Vec<f64>>)> {
        let mut draws = Vec::with_capacity(count);
        for shared in cholesky_sample_draws(&self.factor, &self.shared, count, rng) {
            let mut drawn = Vec::with_capacity(groups.len());
            for &g in groups {
                let group = &self.groups[g];
                let mean = group.mean(&shared);
                drawn.extend(cholesky_sample_draws(&group.factor, &mean, 1, rng));
            }
            draws.push((shared, drawn));
        }
        draws
    }
}

/// A robust ridge regression centred on `prior`, with each row's group eliminated by its Schur
/// complement, so the dense solve is only as large as the shared parameters however many cars
/// and sessions there are. Each row has weight `weight × huber / σ²`; between passes `σ` is
/// re-estimated from the residuals' median absolute deviation and the rows reweighed by Huber's
/// weight at [`HUBER_K`] `σ`, so a spin pulls the fit by a bounded amount. The last pass's `σ`
/// is returned with its solve
fn fit_ridge(
    rows: &[DesignRow],
    prior: &Gaussian,
    group_priors: &[GroupPrior],
    sigma_start: f64,
    sigma_min: f64,
) -> Ridge {
    let mut sigma = sigma_start;
    let mut huber = vec![1.0; rows.len()];
    let mut pass = 1;
    loop {
        let (shared, factor, groups) = solve_ridge(rows, &huber, sigma, prior, group_priors);
        if pass == PASSES {
            return Ridge {
                shared,
                factor,
                groups,
                sigma,
                delta: HUBER_K * sigma,
            };
        }
        let means: Vec<Vec<f64>> = groups.iter().map(|g| g.mean(&shared)).collect();
        let residuals: Vec<f64> = rows
            .iter()
            .map(|row| row.y - predict(row, &shared, &means))
            .collect();
        if !rows.is_empty() {
            sigma = robust_sd(&residuals, rows).max(sigma_min);
        }
        huber = residuals
            .iter()
            .map(|r| huber_weight(*r, HUBER_K * sigma))
            .collect();
        pass += 1;
    }
}

/// One pass: the normal equations `[A Cᵀ; C M][β; u] = [b; b_u]` with the priors' precisions
/// added, each group's `u` eliminated (`A − C·M⁻¹·Cᵀ`, `b − C·M⁻¹·b_u`, summed over groups, each
/// of which only touches its own `M`), then solved for `β`
fn solve_ridge(
    rows: &[DesignRow],
    huber: &[f64],
    sigma: f64,
    prior: &Gaussian,
    group_priors: &[GroupPrior],
) -> (Vec<f64>, Cholesky, Vec<Group>) {
    let p = prior.n();
    let mut a = prior.precision.clone();
    let mut b: Vec<f64> = (0..p)
        .map(|i| dot(&prior.precision[i * p..(i + 1) * p], &prior.mean))
        .collect();
    // Each group's (M, C, b_u)
    let mut parts: Vec<(Vec<f64>, Vec<f64>, Vec<f64>)> = group_priors
        .iter()
        .map(|g| {
            let m = g.mean.len();
            let mut precision = vec![0.0; m * m];
            for k in 0..m {
                precision[k * m + k] = g.sd[k].powi(-2);
            }
            let rhs = (0..m).map(|k| g.mean[k] * g.sd[k].powi(-2)).collect();
            (precision, vec![0.0; p * m], rhs)
        })
        .collect();
    for (row, h) in rows.iter().zip(huber) {
        let w = row.weight * h / (sigma * sigma);
        for &(i, xi) in &row.shared {
            b[i] += w * xi * row.y;
            for &(j, xj) in &row.shared {
                a[i * p + j] += w * xi * xj;
            }
        }
        if let Some((g, z)) = &row.group {
            let (precision, cross, rhs) = &mut parts[*g];
            let m = rhs.len();
            for &(k, zk) in z {
                rhs[k] += w * zk * row.y;
                for &(l, zl) in z {
                    precision[k * m + l] += w * zk * zl;
                }
                for &(i, xi) in &row.shared {
                    cross[i * m + k] += w * xi * zk;
                }
            }
        }
    }
    let groups = parts
        .into_iter()
        .map(|(precision, cross, rhs)| {
            let m = rhs.len();
            let factor = factor_spd(&precision, m);
            // Only the shared parameters the group's rows touch
            let touched: Vec<usize> = (0..p)
                .filter(|&i| cross[i * m..(i + 1) * m].iter().any(|c| *c != 0.0))
                .collect();
            let solved: Vec<Vec<f64>> = touched
                .iter()
                .map(|&i| cholesky_solve(&factor, &cross[i * m..(i + 1) * m]))
                .collect();
            let solved_rhs = cholesky_solve(&factor, &rhs);
            for &i in &touched {
                let row = &cross[i * m..(i + 1) * m];
                b[i] -= dot(row, &solved_rhs);
                for (&j, solved_j) in touched.iter().zip(&solved) {
                    a[i * p + j] -= dot(row, solved_j);
                }
            }
            Group { factor, cross, rhs }
        })
        .collect();
    let factor = factor_spd(&a, p);
    let shared = cholesky_solve(&factor, &b);
    (shared, factor, groups)
}

fn predict(row: &DesignRow, shared: &[f64], group_means: &[Vec<f64>]) -> f64 {
    let fixed: f64 = row.shared.iter().map(|&(i, x)| shared[i] * x).sum();
    let group: f64 = row.group.as_ref().map_or(0.0, |(g, z)| {
        z.iter().map(|&(k, x)| group_means[*g][k] * x).sum()
    });
    fixed + group
}

/// The residuals' spread from their weighted median absolute value, which a few spins don't move
fn robust_sd(residuals: &[f64], rows: &[DesignRow]) -> f64 {
    let mut pairs: Vec<(f64, f64)> = residuals
        .iter()
        .zip(rows)
        .map(|(r, row)| (r.abs(), row.weight))
        .filter(|(r, w)| r.is_finite() && *w > 0.0)
        .collect();
    pairs.sort_by(|x, y| x.0.total_cmp(&y.0));
    let half = pairs.iter().map(|(_, w)| w).sum::<f64>() / 2.0;
    let mut sum = 0.0;
    for (r, w) in pairs {
        sum += w;
        if sum >= half {
            return MAD_TO_SD * r;
        }
    }
    0.0
}

/// Factors a posterior precision. Every parameter has a prior, so it's positive definite in exact
/// arithmetic; should rounding break that for a near-collinear design, the diagonal is
/// strengthened, a stronger prior, tenfold each try until it factors, rather than panic
fn factor_spd(matrix: &[f64], n: usize) -> Cholesky {
    let scale = (0..n)
        .map(|i| matrix[i * n + i].abs())
        .filter(|d| d.is_finite())
        .fold(1.0, f64::max);
    let mut strengthened = matrix.to_vec();
    for attempt in 0..16 {
        if let Some(factor) = cholesky_decompose(&strengthened, n) {
            return factor;
        }
        let ridge = scale * 1e-12 * 10f64.powi(attempt);
        strengthened = matrix.to_vec();
        for i in 0..n {
            strengthened[i * n + i] += ridge;
        }
    }
    // Only a non-finite entry gets here, which the fits filter out
    log::warn!("strategy: a ridge fit's precision didn't factor; using its diagonal's scale");
    let mut identity = vec![0.0; n * n];
    for i in 0..n {
        identity[i * n + i] = scale;
    }
    cholesky_decompose(&identity, n).expect("a positive diagonal factors")
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// The passing chance on this track: a logistic fit over the battles on other tracks, centred on
/// the shipped prior, then over this track's, centred on that. A track with few battles keeps
/// close to every other track's. With [`DRAWS`] draws of `[intercept, slope]` from the normal
/// (Laplace) approximation at its mode, the slope floored at 0
fn fit_passing(
    facts: &[LapFacts],
    laps: &LapFit,
    ctx: &FitContext,
    priors: &ShippedPriors,
    rng: &mut impl rand::Rng,
) -> (PassingModel, Vec<[f64; 2]>) {
    // Each fitted lap's clear-road time, to read pace deltas from
    let mut clear = BTreeMap::new();
    for (fact, level) in facts.iter().zip(&laps.levels) {
        if let (true, Some(level)) = (fact.in_fit, level) {
            let offset = fact.log_offset(&laps.layout, &laps.mean.shared, true);
            let key = (
                fact.source,
                &fact.row.session,
                fact.row.vehicle_id,
                fact.row.lap,
            );
            clear.insert(key, (level + offset).exp());
        }
    }
    let (mut here, mut elsewhere) = (Vec::new(), Vec::new());
    for fact in facts.iter().filter(|f| f.in_fit) {
        let Some(ahead) = &fact.row.class_car_ahead else {
            continue;
        };
        let session = &fact.row.session;
        let (Some(own), Some(theirs), true) = (
            clear.get(&(fact.source, session, fact.row.vehicle_id, fact.row.lap)),
            clear.get(&(fact.source, session, ahead.vehicle_id, fact.row.lap)),
            ahead.gap_s.is_finite() && ahead.gap_s <= PASS_GAP_S,
        ) else {
            continue;
        };
        let battle = (theirs - own, ahead.passed);
        if fact.row.track == ctx.track {
            here.push(battle);
        } else {
            elsewhere.push(battle);
        }
    }
    let p = &priors.passing;
    let sd = [p.intercept_sd, p.per_pace_delta_sd];
    let (all_tracks, _) = map_logistic(&elsewhere, [p.intercept, p.per_pace_delta_s], sd);
    let (mode, [h00, h01, h11]) = map_logistic(&here, all_tracks, sd);
    let factor = factor_spd(&[h00, h01, h01, h11], 2);
    let draws = cholesky_sample_draws(&factor, &mode, DRAWS, rng)
        .into_iter()
        .map(|d| [d[0], d[1].max(0.0)])
        .collect();
    let model = PassingModel {
        intercept: mode[0],
        per_pace_delta_s: mode[1].max(0.0),
        duel_loss_s: p.duel_loss_s,
        min_blocked_gap_s: p.min_blocked_gap_s,
        battles: here.len(),
    };
    (model, draws)
}

/// The most likely `[intercept, slope]` of `P(pass) = sigmoid(intercept + slope × delta)` over
/// `(delta, passed)` battles and a normal prior on each, by Newton–Raphson, each step halved
/// until it raises the posterior (a full step from far off overshoots), with the log
/// posterior's negated Hessian there, `[h00, h01, h11]`: its precision. The prior keeps the
/// Hessian definite; without battles it's the prior's mean and precision
fn map_logistic(battles: &[(f64, bool)], mean: [f64; 2], sd: [f64; 2]) -> ([f64; 2], [f64; 3]) {
    let precision = sd.map(|s| s.powi(-2));
    let log_posterior = |t: [f64; 2]| {
        let prior: f64 = (0..2)
            .map(|i| -0.5 * precision[i] * (t[i] - mean[i]).powi(2))
            .sum();
        let fit: f64 = battles
            .iter()
            .map(|&(delta, passed)| {
                let x = t[0] + t[1] * delta;
                log_sigmoid(if passed { x } else { -x })
            })
            .sum();
        prior + fit
    };
    // The log posterior's gradient and its negated Hessian
    let derivatives = |t: [f64; 2]| {
        let mut g = [0, 1].map(|i| -precision[i] * (t[i] - mean[i]));
        let mut h = [precision[0], 0.0, precision[1]];
        for &(delta, passed) in battles {
            let p = sigmoid(t[0] + t[1] * delta);
            let e = f64::from(u8::from(passed)) - p;
            g[0] += e;
            g[1] += e * delta;
            let v = p * (1.0 - p);
            h[0] += v;
            h[1] += v * delta;
            h[2] += v * delta * delta;
        }
        (g, h)
    };
    let mut theta = mean;
    for _ in 0..NEWTON_STEPS {
        let (g, h) = derivatives(theta);
        let det = h[0] * h[2] - h[1] * h[1];
        let step = [
            (h[2] * g[0] - h[1] * g[1]) / det,
            (h[0] * g[1] - h[1] * g[0]) / det,
        ];
        let at = |scale: f64| [theta[0] + scale * step[0], theta[1] + scale * step[1]];
        let now = log_posterior(theta);
        let mut scale = 1.0;
        while scale > MIN_NEWTON_SCALE && log_posterior(at(scale)) < now {
            scale /= 2.0;
        }
        if scale > MIN_NEWTON_SCALE {
            theta = at(scale);
        }
    }
    (theta, derivatives(theta).1)
}

/// Each car's recent error this session against the fit (s), on its fitted laps, each clipped at
/// the Huber threshold so a spin doesn't swamp it, weighed towards the latest
fn recent_residuals(facts: &[LapFacts], laps: &LapFit, ctx: &FitContext) -> BTreeMap<i64, f64> {
    let mut recent = BTreeMap::new();
    for (fact, level) in facts.iter().zip(&laps.levels) {
        let current = fact.in_fit && fact.source.is_none() && fact.row.session == ctx.session;
        let (true, Some(level)) = (current, level) else {
            continue;
        };
        let mut log_predicted = level + fact.log_offset(&laps.layout, &laps.mean.shared, false);
        if fact.damaged {
            log_predicted += laps.mean.shared[laps.layout.damage()];
        }
        let predicted = log_predicted.exp();
        let most = laps.ridge.delta * predicted;
        let r = (fact.y.exp() - predicted).clamp(-most, most);
        recent
            .entry(fact.row.vehicle_id)
            .and_modify(|e: &mut f64| *e += RECENT_ALPHA * (r - *e))
            .or_insert(r);
    }
    recent
}

/// Our bodywork damage's loss per lap, from 0 to [`DAMAGE_MOST_SHARE`] of our clean lap: the
/// median, against the fit without its damage offset, of our clean green laps since the damage
/// last changed, without an incident and not held up in traffic. Damage slows every lap, a
/// mistake or a slower car only some. The median counts one more lap that lost nothing, so a first
/// slow lap reads as half its loss and two that agree read in full. Before such a lap completes,
/// the live sectors' loss so far against our clean lap now
fn damage_residual(facts: &[LapFacts], laps: &LapFit, ctx: &FitContext) -> f64 {
    let Some(damage) = ctx
        .live_damage
        .as_ref()
        .filter(|d| d.has_bodywork_damage && !d.ignore_pace_loss)
    else {
        return 0.0;
    };
    let mut ours = facts
        .iter()
        .zip(&laps.levels)
        .filter(|(f, _)| f.source.is_none() && f.row.session == ctx.session && f.row.is_player);
    let predicted = |f: &LapFacts, level: &Option<f64>, clear: bool| {
        let level = level.unwrap_or(laps.mean.default_level);
        (level + f.log_offset(&laps.layout, &laps.mean.shared, clear)).exp()
    };
    let post_change_lap_done = ours.clone().any(|(f, _)| f.row.lap > damage.changed_lap);
    let mut lost: Vec<f64> = ours
        .clone()
        .filter(|(f, _)| {
            f.row.lap > damage.changed_lap
                && clean_pace(f.row)
                && no_incident(f.row)
                && !f.row.held_up
                && !is_saving_lap(f.row)
        })
        .map(|(f, level)| f.y.exp() - predicted(f, level, false))
        .collect();
    // Our clean lap now: at our last lap's conditions, else our best sectors'
    let clean_lap_s = ours
        .next_back()
        .map(|(f, level)| predicted(f, level, true))
        .filter(|t| t.is_finite())
        .unwrap_or_else(|| damage.clean_sector_s.iter().sum());
    let loss = if lost.is_empty() {
        if post_change_lap_done {
            0.0
        } else {
            sector_loss(damage, clean_lap_s)
        }
    } else {
        lost.push(0.0);
        median(&mut lost).unwrap_or(0.0)
    };
    let most = DAMAGE_MOST_SHARE * clean_lap_s;
    if loss.is_finite() && most.is_finite() && most > 0.0 {
        loss.clamp(0.0, most)
    } else {
        0.0
    }
}

/// The loss over this lap's completed sectors started after the impact (all of them when its
/// time isn't known), each against `clean_lap_s` split by our best sectors' shares: averaged per
/// lap over their share of one and one more lap that lost nothing, as [`damage_residual`] counts.
/// So a whole lap's sectors read as half their loss, as that lap does once complete
fn sector_loss(damage: &LiveDamageInput, clean_lap_s: f64) -> f64 {
    let best_lap_s: f64 = damage.clean_sector_s.iter().sum();
    let (mut started, mut lost, mut share) = (0.0, 0.0, 0.0);
    for (current, best) in damage.current_sector_s.iter().zip(&damage.clean_sector_s) {
        if damage.impact_into_lap_s.is_none_or(|t| started >= t) {
            let part = best / best_lap_s;
            lost += current - clean_lap_s * part;
            share += part;
        }
        started += current;
    }
    let per_lap = lost / (share + 1.0);
    if per_lap.is_finite() { per_lap } else { 0.0 }
}

/// Posterior `(eta_mean, eta_sd)` of driver lift-and-coast execution efficiency `η ∈ [0, 1]`,
/// starting from prior `0.5 ± 0.3` and updating strictly on clean green, non-traffic,
/// non-short-shift player laps with `observed_coast_save_pct >= 1.5%`.
fn fit_eta(
    facts: &[LapFacts],
    laps: &LapFit,
    ctx: &FitContext,
    fuel_profile: Option<&FuelSaveProfile>,
) -> (f64, f64) {
    let mut prec = ETA_PRIOR_SD.powi(-2);
    let mut weighted = ETA_PRIOR_MEAN * prec;
    for (fact, level) in facts.iter().zip(&laps.levels) {
        let Some(level) = level else {
            continue;
        };
        let row = fact.row;
        if fact.source.is_some()
            || row.session != ctx.session
            || !row.is_player
            || row.lap <= 1
            || !clean_pace(row)
            || !no_incident(row)
            || row.held_up
            || row.same_class_close
            || row.observed_short_shift
            || row.heavy_damage == Some(true)
            || fact.damaged
        {
            continue;
        }
        let Some(obs_save) = row
            .observed_coast_save_pct
            .filter(|v| v.is_finite() && *v >= ETA_MIN_COAST_SAVE_PCT)
        else {
            continue;
        };
        let predicted_push =
            (level + fact.log_offset(&laps.layout, &laps.mean.shared, false)).exp();
        if !(predicted_push.is_finite() && predicted_push > 0.0) {
            continue;
        }
        let obs_dt_s = fact.y.exp() - predicted_push;
        if !obs_dt_s.is_finite() {
            continue;
        }
        let (ideal_s, fixed_s) = match fuel_profile {
            Some(profile) if profile.s_max > 1e-3 => {
                let s = obs_save.min(profile.s_max);
                match (profile.lap_cost_s(s, 1.0), profile.lap_cost_s(s, 0.0)) {
                    (Some(ideal), Some(fixed)) => {
                        let scale = if obs_save > profile.s_max {
                            obs_save / s
                        } else {
                            1.0
                        };
                        (ideal * scale, fixed * scale)
                    }
                    _ => (
                        FALLBACK_IDEAL_S_PER_PCT * obs_save,
                        FALLBACK_FIXED_S_PER_PCT * obs_save,
                    ),
                }
            }
            _ => (
                FALLBACK_IDEAL_S_PER_PCT * obs_save,
                FALLBACK_FIXED_S_PER_PCT * obs_save,
            ),
        };
        let span = fixed_s - ideal_s;
        if !(span.is_finite() && span > 0.02) {
            continue;
        }
        let obs_eta = ((fixed_s - obs_dt_s) / span).clamp(0.0, 1.0);
        let lap_sd_s = (laps.ridge.sigma * predicted_push).max(0.15);
        let obs_sd = (lap_sd_s / span).max(ETA_OBS_SD_MIN);
        let w = obs_sd.powi(-2);
        prec += w;
        weighted += w * obs_eta;
    }
    ((weighted / prec).clamp(0.0, 1.0), prec.sqrt().recip())
}

/// A finite reading, else `or`
fn finite_or(x: Option<f64>, or: f64) -> f64 {
    x.filter(|x| x.is_finite()).unwrap_or(or)
}

/// A multiplier the rules gave, else 1 (strictly positive; `0` falls back to 1)
fn multiplier(m: Option<f64>) -> f64 {
    valid(m).unwrap_or(1.0)
}

/// A non-negative multiplier the rules gave (`0.0` when `"off"`), else 1
pub(crate) fn non_neg_multiplier(m: Option<f64>) -> f64 {
    m.filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(1.0)
}

/// Positive multiplier for dividing a per-lap rate back to 1×: `None` when the rule is `0` (`"off"`)
fn positive_multiplier(m: Option<f64>) -> Option<f64> {
    match m {
        Some(x) if x.is_finite() && x > 0.0 => Some(x),
        Some(_) => None,
        None => Some(1.0),
    }
}

/// A finite, positive reading
fn valid(x: Option<f64>) -> Option<f64> {
    x.filter(|x| x.is_finite() && *x > 0.0)
}

/// Another track's or game build's lap counts for less
fn similarity(row: &LapRow, ctx: &FitContext) -> f64 {
    let track = if row.track == ctx.track {
        1.0
    } else {
        OTHER_TRACK_WEIGHT
    };
    let build = match (row.game_build, ctx.game_build) {
        (Some(a), Some(b)) if a != b => OTHER_BUILD_WEIGHT,
        _ => 1.0,
    };
    track * build
}

/// Each session's earliest finite lap start time (s), for saturating within-session evolution
fn session_start_times(batch: &Batch) -> BTreeMap<SessionId, f64> {
    let mut mins: BTreeMap<SessionId, f64> = BTreeMap::new();
    for row in batch.laps.values() {
        if let Some(t) = row.start_s.filter(|t| t.is_finite()) {
            mins.entry(row.session.clone())
                .and_modify(|m| *m = m.min(t))
                .or_insert(t);
        }
    }
    mins
}

/// Each session's mean track temperature, for a lap without a reading
fn session_track_temps(batch: &Batch) -> BTreeMap<SessionId, f64> {
    let mut sums: BTreeMap<SessionId, (f64, f64)> = BTreeMap::new();
    for row in batch.laps.values() {
        if let Some(t) = row.track_temp_c.filter(|t| t.is_finite()) {
            let sum = sums.entry(row.session.clone()).or_default();
            *sum = (sum.0 + t, sum.1 + 1.0);
        }
    }
    sums.into_iter().map(|(s, (t, n))| (s, t / n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn race() -> SessionId {
        SessionId {
            session_type: "race".into(),
            number: 1,
        }
    }

    /// A clean dry lap of an LMP2 rival on Mediums, its fuel and energy read as LMU sends them
    /// online: stuck at half the tank, and 0
    fn lap(vehicle: i64, lap: i64) -> LapRow {
        LapRow {
            session: race(),
            track: "Imola".into(),
            vehicle_id: vehicle,
            lap,
            is_player: false,
            car_model: "Oreca 07".into(),
            class: "LMP2".into(),
            time_s: Some(94.0),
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
            front_compound: Some(Compound::from_name("Medium")),
            rear_compound: Some(Compound::from_name("Medium")),
            wetness_avg_pct: Some(0.0),
            track_temp_c: Some(25.0),
            fuel_start_l: Some(37.5),
            fuel_used_l: Some(0.0),
            energy_start_pct: Some(0.0),
            energy_used_pct: Some(0.0),
            gap_ahead_end_s: None,
            in_garage: false,
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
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
        }
    }

    fn push_laps(pool: &mut LapPool, vehicle: i64, laps: std::ops::RangeInclusive<i64>) {
        for l in laps {
            pool.push_lap(lap(vehicle, l));
        }
    }

    /// A rival's stop: its fuel added is hidden, and so is whether it changed tyres
    fn stop(vehicle: i64, lap: i64, stationary_s: f64, before: &str, after: &str) -> PitStopRecord {
        PitStopRecord {
            session: race(),
            track: "Imola".into(),
            class: "LMP2".into(),
            vehicle_id: vehicle,
            is_player: false,
            lap,
            stationary_s: Some(stationary_s),
            fuel_added_l: None,
            energy_added_pct: None,
            compound_before: Some(Compound::from_name(before)),
            compound_after: Some(Compound::from_name(after)),
            corners_changed: None,
            repaired: Some(false),
        }
    }

    /// An LMP2 rival with a 75 L tank, racing
    fn car(vehicle: i64, laps_completed: i64) -> CarNow {
        CarNow {
            vehicle_id: vehicle,
            is_player: false,
            class: "LMP2".into(),
            car_model: Some("Oreca 07".into()),
            laps_completed,
            tank_capacity_l: Some(75.0),
            energy_left_pct: Some(0.0),
            in_garage: false,
            finish_status: Some("none".into()),
        }
    }

    /// Us, in the same car
    fn us() -> CarNow {
        CarNow {
            is_player: true,
            ..car(0, 0)
        }
    }

    /// A Hypercar rival's lap: its energy is sent
    fn hyper(vehicle: i64, lap_no: i64, start: f64, used: f64, in_garage: bool) -> LapRow {
        LapRow {
            class: "Hypercar".into(),
            energy_start_pct: Some(start),
            energy_used_pct: Some(used),
            in_garage,
            ..lap(vehicle, lap_no)
        }
    }

    /// A Hypercar rival reading 87% live
    fn hypercar(vehicle: i64, laps_completed: i64) -> CarNow {
        CarNow {
            class: "Hypercar".into(),
            energy_left_pct: Some(87.0),
            ..car(vehicle, laps_completed)
        }
    }

    /// Our clean 94 s laps from 5 before a stop at `lap_no` to 6 after, and the stop, which loses
    /// `loss` in the lane beyond its stationary time
    fn our_stop_laps(pool: &mut LapPool, lap_no: i64, stationary_s: f64, loss: f64) {
        for l in lap_no - 5..=lap_no + 6 {
            let mut row = LapRow {
                is_player: true,
                ..lap(1, l)
            };
            if l == lap_no {
                row.time_s = Some(94.0 + loss);
            } else if l == lap_no + 1 {
                row.time_s = Some(94.0 + stationary_s);
            }
            pool.push_lap(row);
        }
        pool.push_stop(PitStopRecord {
            is_player: true,
            ..stop(1, lap_no, stationary_s, "Medium", "Medium")
        });
    }

    /// The priors these tests' numbers were worked out on: the shipped ones with the pit costs and
    /// passing chance first hand-seeded (1.85 L/s and 15 s of tyres after the fuel, a 30 s lane;
    /// passing -3 + 2 per second of pace), so refitting the shipped file doesn't move them
    fn fixture_priors() -> &'static ShippedPriors {
        static PRIORS: std::sync::OnceLock<ShippedPriors> = std::sync::OnceLock::new();
        PRIORS.get_or_init(|| {
            let mut v: serde_json::Value =
                serde_json::from_str(include_str!("shipped_priors.json")).unwrap();
            v["pit"] = serde_json::json!({
                "lane_loss_s": 30.0, "lane_loss_sd_s": 10.0,
                "refuel_rate_l_per_s": 1.85, "refuel_rate_sd_l_per_s": 0.3,
                "energy_rate_pct_per_s": 2.5, "tyre_change_s": 15.0, "tyre_change_sd_s": 5.0,
                "tyres_after_fuel": true, "energy_tyre_change_s": 15.0,
                "energy_tyre_change_sd_s": 5.0, "energy_tyres_after_fill": true,
                "repair_s_per_severity": 5.0,
            });
            v["passing"] = serde_json::json!({
                "intercept": -3.0, "intercept_sd": 1.5, "per_pace_delta_s": 2.0,
                "per_pace_delta_sd": 1.0, "duel_loss_s": 0.4, "min_blocked_gap_s": 0.35,
            });
            serde_json::from_value(v).unwrap()
        })
    }

    fn shipped_costs() -> PitCosts {
        LapPool::new().estimate_pit_costs("Imola", "LMP2", false, None, fixture_priors())
    }

    fn state(states: &[RivalStartingState], vehicle: i64) -> &RivalStartingState {
        states
            .iter()
            .find(|s| s.vehicle_id == vehicle)
            .unwrap_or_else(|| panic!("no state for car {vehicle}"))
    }

    /// A rival's fuel one lap into a race we started with `our_start` litres of a 121 L tank, both
    /// using 2.5 L a lap
    fn rival_fuel_after_our_start(our_start: Option<f64>) -> Estimate {
        let mut pool = LapPool::new();
        pool.push_lap(LapRow {
            is_player: true,
            fuel_start_l: our_start,
            fuel_used_l: Some(2.5),
            ..lap(0, 1)
        });
        push_laps(&mut pool, 1, 1..=1);
        let cars = [car(1, 1), CarNow { laps_completed: 1, ..us() }].map(|car| CarNow {
            tank_capacity_l: Some(121.0),
            ..car
        });
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.5), &shipped_costs(), &cars);
        state(&states, 1).fuel.now
    }

    #[test]
    fn a_part_load_start_puts_rivals_near_ours_not_a_quarter_tank_off() {
        // A sprint started on 67 L of a 121 L tank: the class fuels for the same distance, so
        // rivals are a few litres off ours, not 30 L
        let fuel = rival_fuel_after_our_start(Some(67.0));
        assert!((fuel.mean - 64.5).abs() < 1.0, "{fuel:?}");
        assert!(fuel.sd > 4.0 && fuel.sd < 7.0, "{fuel:?}");
        // A load between two of the grid's fuels (14.5 and 19.4 L) still reads as it is
        let fuel = rival_fuel_after_our_start(Some(17.0));
        assert!((fuel.mean - 14.5).abs() < 0.5, "{fuel:?}");
        // Near a full tank, or with our start unknown, a rival may have fuelled well short
        for start in [Some(110.0), Some(121.0), None] {
            let fuel = rival_fuel_after_our_start(start);
            assert!(fuel.sd > 14.0, "{start:?}: {fuel:?}");
        }
    }

    #[test]
    fn hidden_fuel_rival_narrows_burn_rate_when_stint_exceeds_our_burn() {
        // 75 L tank and our burn 2.51 L/lap, which runs dry at lap 29.9. Car 1 ran 31 laps
        // before its stop for Wets (55 s: a full tank and tyres), so it can't burn more than
        // 75 / 31 = 2.42 L/lap. Car 2 stopped at lap 25, which 2.51 L/lap reaches
        let mut pool = LapPool::new();
        push_laps(&mut pool, 1, 1..=35);
        pool.push_stop(stop(1, 31, 55.0, "Medium", "Wet"));
        push_laps(&mut pool, 2, 1..=35);
        pool.push_stop(stop(2, 25, 55.0, "Medium", "Wet"));

        let cars = [us(), car(1, 35), car(2, 35)];
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.51), &shipped_costs(), &cars);
        let (r1, r2) = (state(&states, 1), state(&states, 2));

        assert!(!r1.uses_energy && !r1.low_confidence);
        assert!(!r1.on_start_fuel);
        let burn = r1.fuel.burn_per_lap.mean;
        assert!(burn <= 75.0 / 31.0 + 0.02 && burn > 2.2, "burn {burn}");
        assert!((r2.fuel.burn_per_lap.mean - 2.51).abs() < 0.05);
        // Filled to the tank at lap 31, four laps burnt since
        let fuel = r1.fuel.now.mean;
        assert!(fuel > 50.0 && fuel <= 75.0, "fuel {fuel}");
        // The compound changed, so its tyres did
        assert_eq!(r1.tyres.p_changed, 1.0);
        assert_eq!(r1.tyres.laps_if_changed, 4);
    }

    #[test]
    fn ambiguous_short_stop_carries_both_tyre_change_and_fuel_only_branches() {
        // Car 3 came in nearly empty after 30 laps and stood 41 s on the same compound: about a
        // full tank (41 s × 1.85 L/s), or 26 s of fuel and 15 s of tyres. Four laps on, either
        // still fits. Car 4 made the same stop but has run 28 laps since, which only a full
        // tank reaches
        let mut pool = LapPool::new();
        push_laps(&mut pool, 3, 1..=34);
        pool.push_stop(stop(3, 30, 41.0, "Medium", "Medium"));
        push_laps(&mut pool, 4, 1..=58);
        pool.push_stop(stop(4, 30, 41.0, "Medium", "Medium"));

        let cars = [us(), car(3, 34), car(4, 58)];
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.45), &shipped_costs(), &cars);
        let r = state(&states, 3);

        let p = r.tyres.p_changed;
        assert!(p > 0.05 && p < 0.95, "p {p}");
        let kept = r.fuel.now_if_tyres_kept.expect("fuel-only branch");
        let changed = r.fuel.now_if_tyres_changed.expect("tyre branch");
        // Under the two-component full/partial fill mixture, the tyre-change branch blends the
        // partial-fill (~28 L below kept) and lower-burn full-tank interpretations, leaving a
        // meaningful separation (> 8 L) between branches.
        let gap = kept.mean - changed.mean;
        assert!(gap > 8.0 && gap < 33.0, "gap {gap}");
        assert!(r.fuel.now.mean > changed.mean && r.fuel.now.mean < kept.mean);
        assert_eq!((r.tyres.laps_if_changed, r.tyres.laps_if_kept), (4, 34));

        // With uncalibrated cross-class tyre SD (~4.68 s), a 28-lap post-stop stint still
        // strongly favours fuel-only (p4 < 0.15); once tyre time is calibrated, p4 < 0.05.
        let p4 = state(&states, 4).tyres.p_changed;
        assert!(p4 < 0.15, "p4 {p4}");
        let mut cal_costs = shipped_costs();
        cal_costs.tyre_change_sd_s = 1.5;
        let cal_states = pool.infer_rival_states(&race(), "LMP2", Some(2.45), &cal_costs, &cars);
        let p4_cal = state(&cal_states, 4).tyres.p_changed;
        assert!(p4_cal < 0.05, "p4_cal {p4_cal}");
    }

    #[test]
    fn mid_race_join_partial_history_widens_fuel_spread_without_panicking() {
        // Review Focus #1: Bono joined at lap 18, so car 5's laps 1-17 and any stop before are
        // missing. A full tank at lap 18 would leave 75 - 8 × 2.51 = 54.9 L now; the fuel then
        // isn't known, so the estimate stays wide
        let mut pool = LapPool::new();
        push_laps(&mut pool, 5, 18..=25);
        // Car 6 seen from the start, car 7 never seen at all, car 8 in another class
        push_laps(&mut pool, 6, 1..=8);
        let mut gt3 = car(8, 25);
        gt3.class = "GT3".into();
        // Car 9 served a drive-through (a stop of no stationary time) at lap 5, then made a
        // stop at lap 12 whose stationary time wasn't measured
        push_laps(&mut pool, 9, 1..=20);
        pool.push_stop(stop(9, 5, 0.0, "Medium", "Medium"));
        pool.push_stop(PitStopRecord {
            stationary_s: None,
            ..stop(9, 12, 0.0, "Medium", "Medium")
        });
        // Car 10 served only the drive-through, at lap 5
        push_laps(&mut pool, 10, 1..=10);
        pool.push_stop(stop(10, 5, 0.0, "Medium", "Medium"));

        let cars = [
            us(),
            car(5, 25),
            car(6, 8),
            car(7, 25),
            gt3,
            car(9, 20),
            car(10, 10),
        ];
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.51), &shipped_costs(), &cars);
        assert_eq!(states.len(), 5);
        let r = state(&states, 5);

        let fuel = r.fuel.now;
        assert!(fuel.mean >= 0.0 && fuel.mean <= 75.0);
        assert!(fuel.mean < 45.0, "mean {}", fuel.mean);
        assert!(fuel.sd >= 10.0, "sd {}", fuel.sd);
        assert!(r.low_confidence);
        // Its burn still comes from ours
        assert!((r.fuel.burn_per_lap.mean - 2.51).abs() < 0.1);

        // Car 6's fuel is still what it started with; car 5's may not be
        assert!(state(&states, 6).on_start_fuel && !r.on_start_fuel);
        assert!(!state(&states, 6).low_confidence);
        let unseen = state(&states, 7);
        assert!(unseen.low_confidence);
        assert!(unseen.fuel.now.mean.is_finite() && unseen.fuel.now.sd.is_finite());

        // The unmeasured stop's fill is unknown, so the fuel restarts wide from it
        let r9 = state(&states, 9);
        assert!(r9.low_confidence);
        assert!(r9.fuel.now.mean.is_finite() && r9.fuel.now.sd >= 10.0);
        assert_eq!(r9.tyres.laps_if_changed, 8);
        // No time to fit tyres or add fuel: 10 laps burnt from the start
        let r10 = state(&states, 10);
        assert!(!r10.low_confidence && r10.tyres.p_changed < 0.05);
        assert!(r10.fuel.now.mean < 75.0 - 10.0 * 2.51 + 1.0);
    }

    #[test]
    fn empty_pool_and_garage_retired_energy_rival_handle_gracefully() {
        // Review Focus #2: an empty pool gives the shipped pit costs and no rivals
        let pool = LapPool::new();
        let priors = ShippedPriors::shipped();
        let costs = pool.estimate_pit_costs("Unknown", "LMP2", false, Some(25.0), priors);
        assert!(costs.lane_loss_s > 0.0 && costs.refuel_rate_l_per_s > 0.0);
        assert_eq!(costs.lane_loss_s, priors.pit.lane_loss_s);
        assert_eq!(costs.refuel_rate_l_per_s, priors.pit.refuel_rate_l_per_s);
        assert_eq!(costs.min_stop_s, Some(25.0));
        assert!(
            pool.infer_rival_states(&race(), "LMP2", None, &costs, &[])
                .is_empty()
        );
        // Zero rivals: only us
        assert!(
            pool.infer_rival_states(&race(), "LMP2", None, &costs, &[us()])
                .is_empty()
        );
        // Cold start: the grid at lap 0, no laps and no burn of ours
        let states = pool.infer_rival_states(&race(), "LMP2", None, &costs, &[us(), car(2, 0)]);
        let cold = state(&states, 2);
        assert!(cold.low_confidence);
        assert!(cold.fuel.now.mean > 0.0 && cold.fuel.now.mean <= 75.0);
        assert!(cold.fuel.now.sd.is_finite() && cold.fuel.burn_per_lap.mean > 0.0);

        // Hypercars use 4% a lap. Car 10 went to the garage on lap 7, where its energy read its
        // start value (100%) and barely moved, then ran on from 100%. Car 11 retired to the garage
        let mut pool = LapPool::new();
        for l in 1..=6 {
            pool.push_lap(hyper(10, l, 100.0 - 4.0 * (l - 1) as f64, 4.0, false));
        }
        pool.push_lap(hyper(10, 7, 100.0, 0.3, true));
        for l in 8..=10 {
            pool.push_lap(hyper(10, l, 100.0 - 4.0 * (l - 8) as f64, 4.0, false));
        }
        for l in 1..=5 {
            pool.push_lap(hyper(11, l, 100.0 - 4.0 * (l - 1) as f64, 4.0, false));
        }
        pool.push_lap(hyper(11, 6, 100.0, 0.0, true));
        let retired = CarNow {
            in_garage: true,
            finish_status: Some("dnf".into()),
            ..hypercar(11, 6)
        };
        let states = pool.infer_rival_states(
            &race(),
            "Hypercar",
            None,
            &costs,
            &[hypercar(10, 10), retired],
        );
        assert_eq!(states.len(), 1);
        let r = state(&states, 10);
        // Read, not inferred: no use of ours is needed
        assert!(r.uses_energy && !r.low_confidence && !r.on_start_fuel);
        let burn = r.fuel.burn_per_lap.mean;
        assert!((burn - 4.0).abs() < 0.05, "burn {burn}");
        // Lap 10 began at 92% and used 4
        assert!(
            (r.fuel.now.mean - 88.0).abs() < 0.5,
            "energy {}",
            r.fuel.now.mean
        );
        assert!(r.fuel.now_if_tyres_kept.is_none());
    }

    #[test]
    fn our_stops_move_pit_costs_from_the_prior_by_their_weight() {
        // Two fuel-only stops of ours at Imola: 75 L in 37.5 s (2.0 L/s), each losing 20 s in the
        // lane beyond its stationary time. Then one with tyres: 52 s for 75 L
        let priors = fixture_priors();
        let mut pool = LapPool::new();
        let ours = |lap_no| LapRow {
            is_player: true,
            ..lap(1, lap_no)
        };
        let mut our_stop = |lap_no: i64, stationary_s: f64, tyres: bool, track: &str| {
            for l in lap_no - 5..=lap_no + 6 {
                let mut row = ours(l);
                row.track = track.into();
                if l == lap_no {
                    row.time_s = Some(if track == "Spa" { 185.0 } else { 125.0 });
                } else if l == lap_no + 1 {
                    row.time_s = Some(83.0 + stationary_s);
                }
                pool.push_lap(row);
            }
            pool.push_stop(PitStopRecord {
                track: track.into(),
                is_player: true,
                fuel_added_l: Some(75.0),
                corners_changed: Some([tyres; 4]),
                ..stop(1, lap_no, stationary_s, "Medium", "Medium")
            });
        };
        our_stop(10, 37.5, false, "Imola");
        our_stop(30, 37.5, false, "Imola");
        our_stop(50, 52.0, true, "Imola");
        // A stop at Spa refuels the same, as the rate goes by class, but loses 80 s in another
        // pit lane. A rival's hidden fill says nothing
        our_stop(70, 37.5, false, "Spa");
        pool.push_stop(stop(2, 30, 30.0, "Medium", "Medium"));

        let costs = pool.estimate_pit_costs("Imola", "LMP2", false, None, priors);
        // Cross-class prior SD (0.25 L/s) vs per-stop obs SD shrinks strongly toward the 3 stops at 2.0 L/s.
        let (expected_rate, _) = shrink_estimate(
            priors.pit.refuel_rate_l_per_s,
            REFUEL_RATE_PRIOR_SD_L_PER_S,
            &[2.0, 2.0, 2.0],
            priors.pit.refuel_rate_sd_l_per_s,
        );
        assert!((costs.refuel_rate_l_per_s - expected_rate).abs() < 1e-9);
        // 125 + 83 + stationary - 2 × 94 - stationary = 20 s at all three Imola stops, each
        // weighed at `LANE_LOSS_OBS_SD_S` against the 30 s ± 10 s prior
        let wp = priors.pit.lane_loss_sd_s.powi(-2);
        let wo = LANE_LOSS_OBS_SD_S.powi(-2);
        let expected_lane = (wp * 30.0 + 3.0 * wo * 20.0) / (wp + 3.0 * wo);
        assert!((costs.lane_loss_s - expected_lane).abs() < 1e-9);
        assert_eq!(costs.lane_loss_same_class_stops, 3);
        // 52 s less 75 L at expected_rate is ~14.4 s of tyres, against the 15 s prior
        assert!(costs.tyre_change_s > 13.8 && costs.tyre_change_s < 15.0);

        // A tyre-only stop (no fuel added) was all tyres: 12 s
        let mut pool = LapPool::new();
        pool.push_stop(PitStopRecord {
            is_player: true,
            fuel_added_l: Some(0.0),
            corners_changed: Some([true; 4]),
            ..stop(1, 10, 12.0, "Medium", "Medium")
        });
        let tyres = pool
            .estimate_pit_costs("Imola", "LMP2", false, None, priors)
            .tyre_change_s;
        let (expected_tyres, _) = shrink_estimate(
            priors.pit.tyre_change_s,
            TYRE_CHANGE_PRIOR_SD_S,
            &[12.0],
            priors.pit.tyre_change_sd_s,
        );
        assert!((tyres - expected_tyres).abs() < 1e-9, "tyres {tyres}");
    }

    #[test]
    fn lane_loss_ignores_cautions_contact_back_to_back_and_implausible_stops() {
        let priors = fixture_priors();
        let prior = priors.pit.lane_loss_s;
        let lane = |pool: &LapPool| {
            pool.estimate_pit_costs("Imola", "LMP2", false, None, priors)
                .lane_loss_s
        };

        // One ordinary same-class stop losing 20 s, weighed at `LANE_LOSS_OBS_SD_S` against the
        // 30 s ± 10 s prior
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 20.0);
        let wp = priors.pit.lane_loss_sd_s.powi(-2);
        let wo = LANE_LOSS_OBS_SD_S.powi(-2);
        assert!((lane(&pool) - (wp * prior + wo * 20.0) / (wp + wo)).abs() < 1e-9);

        // Under a full-course yellow the laps either side of the stop aren't green, so its 62 s
        // says nothing of the pit lane
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 62.0);
        for l in [9, 12] {
            pool.push_lap(LapRow {
                is_player: true,
                green: false,
                ..lap(1, l)
            });
        }
        assert_eq!(lane(&pool), prior);

        // Contact on the out lap
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 62.0);
        pool.push_lap(LapRow {
            is_player: true,
            contact: true,
            time_s: Some(134.0),
            ..lap(1, 11)
        });
        assert_eq!(lane(&pool), prior);

        // Back-to-back stops: each one's in or out lap holds part of the other
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 62.0);
        pool.push_stop(PitStopRecord {
            is_player: true,
            ..stop(1, 11, 10.0, "Medium", "Medium")
        });
        assert_eq!(lane(&pool), prior);

        // A green stop losing 200 s, past the prior plus four of its spreads, is a bad reading
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 200.0);
        assert_eq!(lane(&pool), prior);
    }

    #[test]
    fn stops_held_to_the_minimum_time_say_nothing_of_their_fill() {
        // The rules hold every stop 40 s. Car 3 came in nearly empty after 29 laps and stood the
        // 40 s on the same compound: the minimum set that, not its fill, so it may have taken a
        // little fuel and kept its tyres, or anything up to 40 s of either
        let priors = fixture_priors();
        let mut pool = LapPool::new();
        push_laps(&mut pool, 3, 1..=33);
        pool.push_stop(stop(3, 29, 40.0, "Medium", "Medium"));
        let cars = [us(), car(3, 33)];
        let held = LapPool::new().estimate_pit_costs("Imola", "LMP2", false, Some(40.0), priors);
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.51), &held, &cars);
        let r = state(&states, 3);
        assert_eq!(r.tyres.p_changed, 0.5);
        assert!(r.low_confidence && r.fuel.now.sd >= 10.0, "{r:?}");
        // Without the minimum, the same stop is read as a fill
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.51), &shipped_costs(), &cars);
        assert!(!state(&states, 3).low_confidence);

        // Our 25 L in a stop held to 40 s doesn't make the refuel rate 0.625 L/s
        let mut pool = LapPool::new();
        pool.push_stop(PitStopRecord {
            is_player: true,
            fuel_added_l: Some(25.0),
            corners_changed: Some([false; 4]),
            ..stop(1, 10, 40.0, "Medium", "Medium")
        });
        let rate = |min| {
            pool.estimate_pit_costs("Imola", "LMP2", false, min, priors)
                .refuel_rate_l_per_s
        };
        assert_eq!(rate(Some(40.0)), priors.pit.refuel_rate_l_per_s);
        assert!(rate(None) < priors.pit.refuel_rate_l_per_s);
    }

    #[test]
    fn stops_past_the_replayed_four_keep_full_confidence() {
        // Car 2 stopped every 12 laps for new tyres and the 30 L it had used (31.2 s: 16.2 s of
        // fuel at 1.85 L/s, then 15 s of tyres), five times. Only the last four are replayed;
        // leaving the first behind keeps the grid small, but nothing went unseen
        let mut pool = LapPool::new();
        push_laps(&mut pool, 2, 1..=64);
        for (i, lap_no) in [12, 24, 36, 48, 60].into_iter().enumerate() {
            let (before, after) = if i % 2 == 0 {
                ("Medium", "Wet")
            } else {
                ("Wet", "Medium")
            };
            pool.push_stop(stop(2, lap_no, 31.2, before, after));
        }
        let cars = [us(), car(2, 64)];
        let states = pool.infer_rival_states(&race(), "LMP2", Some(2.51), &shipped_costs(), &cars);
        let r = state(&states, 2);
        assert!(!r.low_confidence);
        assert_eq!((r.tyres.p_changed, r.tyres.laps_if_changed), (1.0, 4));
        // Four repeated 30 L stops matching 12 laps of burn (~30.1 L) favour repeated top-ups to a
        // full tank (~65 L remaining after 4 laps), while keeping full confidence (`!low_confidence`).
        let fuel = r.fuel.now;
        assert!(
            fuel.mean > 55.0 && fuel.mean < 75.0 && fuel.sd > 0.0,
            "{fuel:?}"
        );
    }

    #[test]
    fn non_finite_inputs_keep_every_estimate_finite() {
        // Our lap 1 reads NaN fuel and time; car 2's stop, tank and live energy read NaN. Car 3
        // hasn't stopped, so its fuel rests on our NaN start
        let mut pool = LapPool::new();
        pool.push_lap(LapRow {
            is_player: true,
            fuel_start_l: Some(f64::NAN),
            fuel_used_l: Some(f64::NAN),
            time_s: Some(f64::NAN),
            ..lap(0, 1)
        });
        push_laps(&mut pool, 2, 1..=20);
        push_laps(&mut pool, 3, 1..=20);
        pool.push_stop(PitStopRecord {
            stationary_s: Some(f64::NAN),
            fuel_added_l: Some(f64::NAN),
            ..stop(2, 10, 0.0, "Medium", "Medium")
        });
        let rival = CarNow {
            tank_capacity_l: Some(f64::NAN),
            energy_left_pct: Some(f64::NAN),
            ..car(2, 20)
        };
        let us = CarNow {
            tank_capacity_l: Some(f64::INFINITY),
            ..us()
        };
        let priors = ShippedPriors::shipped();
        let costs = pool.estimate_pit_costs("Imola", "LMP2", false, Some(f64::NAN), priors);
        assert!(costs.lane_loss_s.is_finite() && costs.refuel_rate_l_per_s.is_finite());
        assert!(costs.tyre_change_s.is_finite() && costs.min_stop_s.is_none());

        let finite = |e: Estimate| e.mean.is_finite() && e.sd.is_finite();
        for our_use in [None, Some(f64::NAN)] {
            let cars = [us.clone(), rival.clone(), car(3, 20)];
            let states = pool.infer_rival_states(&race(), "LMP2", our_use, &costs, &cars);
            let r = state(&states, 2);
            assert!(finite(r.fuel.now) && finite(r.fuel.burn_per_lap), "{r:?}");
            assert!(r.tyres.p_changed.is_finite() && r.low_confidence);
            let r = state(&states, 3);
            assert!(finite(r.fuel.now) && finite(r.fuel.burn_per_lap), "{r:?}");
        }
    }

    // Stage 1.3

    use crate::engineer::strategy::math::{KeyedRng, RngPurpose};

    /// Racing at Imola in LMP2 on Mediums or Wets, the multipliers at 1
    fn fit_ctx() -> FitContext {
        FitContext {
            session: race(),
            track: "Imola".into(),
            class: "LMP2".into(),
            game_build: None,
            cars: Vec::new(),
            compounds: vec![Compound::from_name("Medium"), Compound::from_name("Wet")],
            estimated_lap_time_s: None,
            track_temp_c: None,
            air_temp_c: None,
            tire_warmers: None,
            game_use_per_lap: None,
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
            min_stop_s: None,
            live_damage: None,
        }
    }

    fn fit(pool: &LapPool, ctx: &FitContext) -> FittedCalibration {
        let mut rng = KeyedRng::new(1, 0, 0, RngPurpose::ParamDraw);
        pool.fit(ctx, fixture_priors(), &mut rng)
    }

    /// A clear lap at 25 °C
    fn cond(compound: &Compound, wetness: f64, tyre_age: f64, load: f64) -> LapConditions<'_> {
        LapConditions {
            compound,
            wetness,
            tyre_age,
            load,
            faster_passed_by: 0.0,
            slower_passed: 0.0,
            track_c: 25.0,
        }
    }

    /// A car's lap time at the posterior mean
    fn mean_lap(cal: &FittedCalibration, vehicle: i64, lap: &LapConditions) -> f64 {
        cal.lap_time_with(&cal.mean, Some(vehicle), lap)
    }

    /// The passing chance at the posterior mode
    fn mode_pass(cal: &FittedCalibration, pace_delta_s: f64) -> f64 {
        cal.passing_with(&cal.mean, pace_delta_s)
    }

    /// The spread of a car's lap time over the draws
    fn spread_s(cal: &FittedCalibration, vehicle: i64, lap: &LapConditions) -> f64 {
        let times: Vec<f64> = (0..DRAWS)
            .map(|i| cal.lap_time_s(i, vehicle, lap))
            .collect();
        let mean = times.iter().sum::<f64>() / DRAWS as f64;
        (times.iter().map(|t| (t - mean).powi(2)).sum::<f64>() / DRAWS as f64).sqrt()
    }

    #[test]
    fn ridge_fit_decouples_fuel_and_tyre_age_and_extrapolates_unseen_wetness_from_priors() {
        // The truth, on log lap time: +0.0013 per lap of tyre age (~0.12 s/lap) and +0.00055 per
        // litre (~0.05 s/L), away from the shipped priors so they can't pass for a fit. Within a
        // stint both move with the lap, so a rival's stint can't tell them apart. Our fuel-only
        // stop at lap 20 refills the tank on old tyres, and our stop at lap 40 fits new tyres,
        // which does. Every lap is dry
        const AGE: f64 = 0.0013;
        const FUEL: f64 = 0.00055;
        let truth = |offset: f64, age: f64, fuel: f64| {
            (94f64.ln() + offset + AGE * age + FUEL * fuel).exp()
        };
        let mut noise = KeyedRng::new(7, 0, 0, RngPurpose::LapNoise);
        let mut noisy = |t: f64| t * (0.002 * normal(&mut noise)).exp();

        let mut pool = LapPool::new();
        for l in 2..=60 {
            let stint_from = if l > 40 {
                41
            } else if l > 20 {
                21
            } else {
                1
            };
            let tyres_from = if l > 40 { 41 } else { 1 };
            let fuel = 75.0 - 2.5 * (l - stint_from) as f64;
            let age = (l - tyres_from) as f64;
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(noisy(truth(0.0, age, fuel))),
                fuel_start_l: Some(fuel),
                fuel_used_l: Some(2.5),
                pit: matches!(l, 20 | 21 | 40 | 41),
                ..lap(1, l)
            });
        }
        for (lap_no, tyres) in [(20, false), (40, true)] {
            pool.push_stop(PitStopRecord {
                is_player: true,
                fuel_added_l: Some(47.5),
                corners_changed: Some([tyres; 4]),
                ..stop(1, lap_no, 25.0, "Medium", "Medium")
            });
        }
        // Five rivals a few tenths apart run one stint each from a full tank, their fuel hidden
        for (vehicle, offset) in [(2, -0.004), (3, -0.002), (4, 0.0), (5, 0.002), (6, 0.004)] {
            for l in 2..=30 {
                let age = (l - 1) as f64;
                pool.push_lap(LapRow {
                    time_s: Some(noisy(truth(offset, age, 75.0 - 2.5 * age))),
                    ..lap(vehicle, l)
                });
            }
        }
        let mut cars = vec![CarNow {
            is_player: true,
            ..car(1, 60)
        }];
        cars.extend((2..=6).map(|v| car(v, 30)));
        let cal = fit(&pool, &FitContext { cars, ..fit_ctx() });

        let (medium, wet) = (Compound::from_name("Medium"), Compound::from_name("Wet"));
        let ours = |c, w, age, load| mean_lap(&cal, 1, &cond(c, w, age, load));
        let slope = (ours(&medium, 0.0, 20.0, 40.0) - ours(&medium, 0.0, 0.0, 40.0)) / 20.0;
        let true_slope = (truth(0.0, 20.0, 40.0) - truth(0.0, 0.0, 40.0)) / 20.0;
        assert!(
            (slope - true_slope).abs() < 0.015,
            "{slope} s/lap, true {true_slope}"
        );
        let per_litre = (ours(&medium, 0.0, 10.0, 70.0) - ours(&medium, 0.0, 10.0, 10.0)) / 60.0;
        let true_per_litre = (truth(0.0, 10.0, 70.0) - truth(0.0, 10.0, 10.0)) / 60.0;
        assert!(
            (per_litre - true_per_litre).abs() < 0.01,
            "{per_litre} s/L, true {true_per_litre}"
        );
        // A rival's level is its own
        let rival = mean_lap(&cal, 6, &cond(&medium, 0.0, 0.0, 40.0));
        assert!(
            (rival - truth(0.004, 0.0, 40.0)).abs() < 0.2,
            "rival {rival}"
        );

        // No wet laps: the priors put Wets ahead of slicks at 0.4, and spread it wider than the
        // dry pace the laps pin down
        assert!(ours(&wet, 0.4, 0.0, 40.0) < ours(&medium, 0.4, 0.0, 40.0));
        let wet_sd = spread_s(&cal, 1, &cond(&wet, 0.4, 0.0, 40.0));
        let dry_sd = spread_s(&cal, 1, &cond(&medium, 0.0, 0.0, 40.0));
        assert!(wet_sd > 1.5 * dry_sd, "wet {wet_sd} dry {dry_sd}");
        assert!(!cal.low_confidence);

        let snap = cal.snapshot(0.0, [Some(60.0); 4]);
        let pace = |c: &Compound| snap.pace.iter().find(|p| p.compound == *c).unwrap();
        assert_eq!(pace(&medium).source, PaceSource::Weekend);
        assert!(pace(&medium).own_laps > 40.0);
        assert_eq!(pace(&wet).source, PaceSource::Prior);
        assert_eq!(pace(&wet).own_laps, 0.0);
        assert!(
            (snap.use_per_lap.mean - 2.5).abs() < 0.05,
            "{:?}",
            snap.use_per_lap
        );
        assert!(
            snap.tyre_laps_to_floor
                .is_some_and(|l| l.is_finite() && l > 0.0)
        );
    }

    #[test]
    fn huber_irls_resists_right_skewed_spin_outliers_while_damage_residual_keeps_them() {
        // Our clean laps alternate 93.9 and 94.1 s; laps 10 and 20 are 109 s spins, still green
        let mut pool = LapPool::new();
        for l in 2..=31 {
            let time = match l {
                10 | 20 => 109.0,
                _ if l % 2 == 0 => 93.9,
                _ => 94.1,
            };
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(time),
                ..lap(1, l)
            });
        }
        let medium = Compound::from_name("Medium");
        let clean = |cal: &FittedCalibration| mean_lap(cal, 1, &cond(&medium, 0.0, 15.0, 37.5));
        // Bodywork damage on lap 32, whose first sector of three came in 1.8 s down
        let damage = LiveDamageInput {
            has_bodywork_damage: true,
            body_severity: 1,
            parts_detached: false,
            ignore_pace_loss: false,
            since_lap: 32,
            changed_lap: 32,
            clean_sector_s: vec![31.3, 31.4, 31.3],
            current_sector_s: vec![33.1],
            impact_into_lap_s: None,
        };
        let damaged = FitContext {
            live_damage: Some(damage),
            ..fit_ctx()
        };
        let cal = fit(&pool, &damaged);
        assert!((clean(&cal) - 94.0).abs() < 0.3, "clean {}", clean(&cal));
        let noise_s = cal.lap_noise_sd * 94.0;
        assert!(noise_s < 1.2, "noise {noise_s}");
        let recent = cal.recent_residual_s(1).unwrap();
        assert!(recent.abs() < 0.5, "recent {recent}");
        // Before a damaged lap completes, the sector seeds the loss: 1.8 s over a third of a lap,
        // averaged with a whole lap that lost nothing
        assert!(
            (cal.damage_residual_s - 1.8 / (4.0 / 3.0)).abs() < 0.3,
            "{}",
            cal.damage_residual_s
        );

        // The incident lap, then two damaged laps 4 s down (past the outlier threshold): they
        // count in full, and leave the clean pace alone
        pool.push_lap(LapRow {
            is_player: true,
            time_s: Some(96.0),
            ..lap(1, 32)
        });
        for l in [33, 34] {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(98.0),
                ..lap(1, l)
            });
        }
        let cal = fit(&pool, &damaged);
        assert!(
            (cal.damage_residual_s - 4.0).abs() < 0.5,
            "{}",
            cal.damage_residual_s
        );
        assert!((clean(&cal) - 94.0).abs() < 0.3, "clean {}", clean(&cal));
        // Undamaged, they're slow laps, not a damage loss
        assert_eq!(fit(&pool, &fit_ctx()).damage_residual_s, 0.0);
    }

    #[test]
    fn zero_lap_cold_start_uses_estimated_lap_time_plus_shipped_wetness_priors() {
        // Review Focus #2: no laps at all, our mEstimatedLapTime 93.75 s, taken at half our 75 L
        // tank and the current track temperature
        let pool = LapPool::new();
        let ctx = FitContext {
            estimated_lap_time_s: Some(93.75),
            track_temp_c: Some(31.0),
            cars: vec![us()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let (medium, wet) = (Compound::from_name("Medium"), Compound::from_name("Wet"));
        let at = |c, w| {
            mean_lap(
                &cal,
                0,
                &LapConditions {
                    track_c: 31.0,
                    ..cond(c, w, 0.0, 37.5)
                },
            )
        };
        assert!(
            (at(&medium, 0.0) - 93.75).abs() < 0.01,
            "{}",
            at(&medium, 0.0)
        );
        assert!(at(&medium, 0.4) > 93.75 + 10.0, "{}", at(&medium, 0.4));
        assert!(at(&wet, 0.4) < at(&medium, 0.4));
        assert!(cal.low_confidence);
        // A full tank is slower by the shipped load coefficient
        let full = mean_lap(&cal, 0, &cond(&medium, 0.0, 0.0, 75.0));
        assert!(full > 93.75 + 0.5 && full < 93.75 + 1.5, "{full}");
        // Unknown pace spreads wide
        assert!(spread_s(&cal, 0, &cond(&medium, 0.0, 0.0, 0.0)) > 1.0);
        // A compound the fit never heard of takes its class's prior
        let soft = Compound::from_name("Soft");
        assert!((at(&soft, 0.0) - 93.75).abs() < 0.01);

        let snap = cal.snapshot(0.0, [Some(80.0); 4]);
        let medium_now = snap.pace.iter().find(|p| p.compound == medium).unwrap();
        assert!(
            (medium_now.lap_s.mean - 93.75).abs() < 0.01,
            "{medium_now:?}"
        );
        assert_eq!(snap.pace.len(), 2, "the generic compounds aren't listed");
        let snap = cal.snapshot(0.4, [Some(80.0); 4]);
        assert!(snap.low_confidence && snap.tyre_laps_to_floor.is_none());
        assert!(
            snap.pace
                .iter()
                .all(|p| p.source == PaceSource::Prior && p.own_laps == 0.0)
        );

        // Without the estimate either, everything stays finite
        for cal in [
            cal,
            fit(
                &pool,
                &FitContext {
                    estimated_lap_time_s: None,
                    ..fit_ctx()
                },
            ),
        ] {
            for i in 0..DRAWS {
                for (c, w) in [(&medium, 0.0), (&wet, 0.4), (&soft, 1.0)] {
                    let t = cal.lap_time_s(i, 0, &cond(c, w, 10.0, 50.0));
                    assert!(t.is_finite() && t > 0.0, "{t}");
                    let u = cal.use_per_lap(i, 0, c, w);
                    assert!(u.is_finite() && u > 0.0, "{u}");
                    let wear = cal.our_wear_pct_per_lap(i, c, w);
                    assert!(wear.is_finite() && wear > 0.0, "{wear}");
                    let p = cal.passing_chance(i, 0.5);
                    assert!(p > 0.0 && p < 1.0, "{p}");
                }
            }
            // Wear and passing are uncertain draw to draw
            let wears: Vec<f64> = (0..DRAWS)
                .map(|i| cal.our_wear_pct_per_lap(i, &medium, 0.0))
                .collect();
            assert!(
                wears.iter().any(|w| (w - wears[0]).abs() > 0.01),
                "{wears:?}"
            );
            let passes: Vec<f64> = (0..DRAWS).map(|i| cal.passing_chance(i, 0.5)).collect();
            assert!(
                passes.iter().any(|p| (p - passes[0]).abs() > 0.01),
                "{passes:?}"
            );
            let snap = cal.snapshot(0.0, [Some(80.0); 4]);
            assert!(snap.lap_noise_sd_s.is_finite() && snap.use_per_lap.sd.is_finite());
            for pace in &snap.pace {
                assert!(pace.lap_s.mean.is_finite() && pace.lap_s.sd.is_finite());
                assert!(pace.fresh_laps_to_floor.is_finite());
            }
        }
    }

    #[test]
    fn passing_chance_shrinks_toward_all_tracks_prior_when_track_has_no_battles() {
        let prior = &fixture_priors().passing;
        let shipped = |delta: f64| sigmoid(prior.intercept + prior.per_pace_delta_s * delta);
        // Car 2 runs half a second behind car 3, as fast, for 40 laps, passing it on `passes`
        let battles = |track: &str, passes: i64| -> Vec<LapRow> {
            (2..=41)
                .flat_map(|l| {
                    let follower = LapRow {
                        track: track.into(),
                        class_car_ahead: Some(CarAhead {
                            vehicle_id: 3,
                            gap_s: 0.5,
                            passed: l - 2 < passes,
                        }),
                        ..lap(2, l)
                    };
                    let leader = LapRow {
                        track: track.into(),
                        ..lap(3, l)
                    };
                    [follower, leader]
                })
                .collect()
        };
        let smooth = |cal: &FittedCalibration| {
            let p: Vec<f64> = (-20..=20)
                .map(|i| mode_pass(cal, f64::from(i) * 0.1))
                .collect();
            p.iter().all(|p| *p > 0.0 && *p < 1.0) && p.windows(2).all(|w| w[1] > w[0])
        };

        // No battles anywhere: the shipped prior
        let mut pool = LapPool::new();
        push_laps(&mut pool, 2, 1..=20);
        let cal = fit(&pool, &fit_ctx());
        assert!(smooth(&cal));
        assert!((mode_pass(&cal, 0.5) - shipped(0.5)).abs() < 1e-9);

        // Passes at Spa on 30 laps of 40: Imola, with no battles of its own, follows Spa
        pool.ingest_digest(LapDigest {
            source: "spa".into(),
            laps: battles("Spa", 30),
            stops: Vec::new(),
        });
        let cal = fit(&pool, &fit_ctx());
        assert!(smooth(&cal));
        assert_eq!(cal.passing.battles, 0);
        assert!(mode_pass(&cal, 0.0) > 0.3, "{}", mode_pass(&cal, 0.0));

        // Imola's own 40 battles without a pass pull its chance below the prior
        let mut pool = LapPool::new();
        for row in battles("Imola", 0) {
            pool.push_lap(row);
        }
        let cal = fit(&pool, &fit_ctx());
        assert_eq!(cal.passing.battles, 40);
        assert!(smooth(&cal));
        assert!(mode_pass(&cal, 0.0) < shipped(0.0) / 2.0);
    }

    #[test]
    fn knot_priors_keep_the_shipped_marginal_spreads_with_correlated_neighbours() {
        // The lap-time prior alone, sampled: each knot keeps its shipped spread however many
        // neighbours it has, and adjacent knots move together
        let priors = ShippedPriors::shipped();
        let medium = Compound::from_name("Medium");
        let layout = Layout::new(vec![medium.clone()], vec![race()], "LMP2", priors);
        let prior = layout.prior(
            "LMP2",
            Estimate {
                mean: priors.load.per_litre,
                sd: priors.load.per_litre_sd,
            },
            priors,
        );
        let factor = factor_spd(&prior.precision, prior.n());
        let mut rng = KeyedRng::new(3, 0, 0, RngPurpose::ParamDraw);
        let draws = cholesky_sample_draws(&factor, &prior.mean, 4000, &mut rng);
        let n = draws.len() as f64;
        let mean = |i: usize| draws.iter().map(|d| d[i]).sum::<f64>() / n;
        let cov = |i: usize, j: usize| {
            let (mi, mj) = (mean(i), mean(j));
            draws.iter().map(|d| (d[i] - mi) * (d[j] - mj)).sum::<f64>() / n
        };
        let generic_wet = layout.index(&generic(true));
        for (offset, curve) in [
            (layout.pace(0), priors.pace_curve("LMP2", &medium)),
            (
                layout.pace(generic_wet),
                priors.pace_curve("LMP2", &generic(true)),
            ),
        ] {
            for k in 0..KNOT_COUNT {
                let sd = cov(offset + k, offset + k).sqrt();
                assert!(
                    (sd / curve.sd[k] - 1.0).abs() < 0.1,
                    "knot {k} at {offset}: {sd}, shipped {}",
                    curve.sd[k]
                );
                assert!((mean(offset + k) - curve.mean[k]).abs() < 0.1 * curve.sd[k]);
            }
            for k in 0..KNOT_COUNT - 1 {
                let (i, j) = (offset + k, offset + k + 1);
                let corr = cov(i, j) / (cov(i, i) * cov(j, j)).sqrt();
                assert!((corr - KNOT_CORRELATION).abs() < 0.05, "{k}: {corr}");
            }
        }
        // The tyre-age scale is centred on the shipped curve, its slope on a dry track (the
        // curve's tightest knot) as spread as shipped and no knot's looser
        let curve = priors.age_slope_curve("LMP2", &medium);
        let i = layout.age(0);
        assert!((mean(i) - 1.0).abs() < 0.1 * age_scale_sd(curve));
        let sd = cov(i, i).sqrt();
        assert!((sd * curve.mean[0] / curve.sd[0] - 1.0).abs() < 0.1, "{sd}");
        for k in 0..KNOT_COUNT {
            assert!(age_scale_sd(curve) * curve.mean[k] <= curve.sd[k] + 1e-12, "knot {k}");
        }
    }

    #[test]
    fn damage_residual_reads_green_laps_and_sectors_after_the_impact_and_is_capped() {
        // Our clean dry laps alternate 93.9 and 94.1 s; bodywork damage on lap 32
        let mut pool = LapPool::new();
        for l in 2..=31 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(if l % 2 == 0 { 93.9 } else { 94.1 }),
                ..lap(1, l)
            });
        }
        let damaged = |current_sector_s: Vec<f64>, impact_into_lap_s: Option<f64>| FitContext {
            live_damage: Some(LiveDamageInput {
                has_bodywork_damage: true,
                body_severity: 1,
                parts_detached: false,
                ignore_pace_loss: false,
                since_lap: 32,
                changed_lap: 32,
                clean_sector_s: vec![31.3, 31.4, 31.3],
                current_sector_s,
                impact_into_lap_s,
            }),
            ..fit_ctx()
        };
        // A spin 10 s into the lap costs 14 s in sector 1; sector 2, after it, is 0.9 s down: over
        // a third of a lap, averaged with a whole lap that lost nothing
        let spun = vec![45.3, 32.3];
        let cal = fit(&pool, &damaged(spun.clone(), Some(10.0)));
        let after = (32.3 - 31.4) / (1.0 + 31.4 / 94.0);
        assert!(
            (cal.damage_residual_s - after).abs() < 0.2,
            "{} against {after}",
            cal.damage_residual_s
        );
        // Without the impact's time the spin counts, up to the cap
        let cal = fit(&pool, &damaged(vec![55.3, 32.3], None));
        let most = DAMAGE_MOST_SHARE * 94.0;
        assert!(
            (cal.damage_residual_s - most).abs() < 0.2,
            "{}",
            cal.damage_residual_s
        );
        // No sector has started since the impact yet: nothing to read
        let cal = fit(&pool, &damaged(vec![45.3], Some(10.0)));
        assert_eq!(cal.damage_residual_s, 0.0);

        // The incident lap, a safety-car lap at 140 s, then a green lap 4 s down: only that, and
        // as a first lap it reads as half its loss
        pool.push_lap(LapRow {
            is_player: true,
            time_s: Some(96.0),
            ..lap(1, 32)
        });
        pool.push_lap(LapRow {
            is_player: true,
            time_s: Some(140.0),
            green: false,
            ..lap(1, 33)
        });
        pool.push_lap(LapRow {
            is_player: true,
            time_s: Some(98.0),
            ..lap(1, 34)
        });
        let cal = fit(&pool, &damaged(Vec::new(), None));
        assert!(
            (cal.damage_residual_s - 2.0).abs() < 0.3,
            "{}",
            cal.damage_residual_s
        );

        // Our last lap was at 40% wetness, 114 s: the live sector is read against the wet lap,
        // not the dry best sectors
        let mut pool = LapPool::new();
        for l in 2..=31 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(if l == 31 { 114.0 } else { 94.0 }),
                wetness_avg_pct: Some(if l == 31 { 40.0 } else { 0.0 }),
                ..lap(1, l)
            });
        }
        let sector = 114.0 * 31.3 / 94.0 + 1.8;
        let cal = fit(&pool, &damaged(vec![sector], None));
        assert!(
            cal.damage_residual_s > 0.9 && cal.damage_residual_s < 2.0,
            "{}",
            cal.damage_residual_s
        );
    }

    #[test]
    fn history_on_this_track_sets_base_pace_before_the_estimate() {
        // No laps this weekend; our mEstimatedLapTime says 90 s
        let ctx = FitContext {
            estimated_lap_time_s: Some(90.0),
            cars: vec![us()],
            ..fit_ctx()
        };
        let medium = Compound::from_name("Medium");
        let at = cond(&medium, 0.0, 0.0, 37.5);
        let practice = SessionId {
            session_type: "practice".into(),
            number: 1,
        };
        let digest =
            |source: &str, track: &str, vehicle: i64, is_player: bool, time: f64| LapDigest {
                source: source.into(),
                laps: (2..=20)
                    .map(|l| LapRow {
                        session: practice.clone(),
                        track: track.into(),
                        is_player,
                        time_s: Some(time),
                        ..lap(vehicle, l)
                    })
                    .collect(),
                stops: Vec::new(),
            };
        // Our laps at Spa say nothing of Imola's pace; a rival's at Imola is the class's
        let mut pool = LapPool::new();
        pool.ingest_digest(digest("spa", "Spa", 0, true, 130.0));
        pool.ingest_digest(digest("imola-rival", "Imola", 5, false, 97.0));
        let cal = fit(&pool, &ctx);
        let ours = mean_lap(&cal, 0, &at);
        assert!((ours - 97.0).abs() < 1.5, "{ours}");
        // Our own at Imola come first
        pool.ingest_digest(digest("imola-ours", "Imola", 0, true, 100.0));
        let cal = fit(&pool, &ctx);
        let ours = mean_lap(&cal, 0, &at);
        assert!((ours - 100.0).abs() < 1.5, "{ours}");
        assert!(cal.low_confidence);
    }

    #[test]
    fn drying_stint_keeps_tyre_age_slope_non_negative() {
        // Laps get faster over a damp Wet stint as the track evolves; the fit must not turn
        // ageing Wets faster than fresh Wets or bias their dry pace below slicks.
        let mut pool = LapPool::new();
        let wet = Compound::from_name("Wet");
        for l in 2..=15 {
            let fuel = 75.0 - 2.5 * (l - 1) as f64;
            let time = 104.0 - 0.5 * (l - 2) as f64;
            for (v, is_player) in [(0, true), (2, false), (3, false)] {
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(wet.clone()),
                    rear_compound: Some(wet.clone()),
                    wetness_avg_pct: Some(5.0),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.5),
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            cars: vec![
                CarNow { laps_completed: 15, ..us() },
                car(2, 15),
                car(3, 15),
            ],
            compounds: vec![Compound::from_name("Medium"), wet.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let terms = cal.fitted_lap_terms(&wet);
        for (k, slope) in terms.age.iter().enumerate() {
            assert!(slope.mean >= -1e-5, "wet age knot {k} went negative: {slope:?}");
        }
        let fresh = cond(&wet, 0.0, 0.0, 20.0);
        let aged = cond(&wet, 0.0, 20.0, 20.0);
        for d in 0..DRAWS {
            assert!(
                cal.lap_time_s(d, 0, &aged) >= cal.lap_time_s(d, 0, &fresh) - 1e-9,
                "draw {d}: aged {} < fresh {}",
                cal.lap_time_s(d, 0, &aged),
                cal.lap_time_s(d, 0, &fresh),
            );
        }
    }

    /// Bodywork damage on lap `since_lap`, no sector of the lap in progress read yet
    fn bodywork(since_lap: i64, parts_detached: bool) -> FitContext {
        FitContext {
            live_damage: Some(LiveDamageInput {
                has_bodywork_damage: true,
                body_severity: 1,
                parts_detached,
                ignore_pace_loss: false,
                since_lap,
                changed_lap: since_lap,
                clean_sector_s: vec![31.3, 31.4, 31.3],
                current_sector_s: Vec::new(),
                impact_into_lap_s: None,
            }),
            ..fit_ctx()
        }
    }

    #[test]
    fn traffic_and_a_second_crash_are_not_read_as_the_damages_loss() {
        // As recorded in an LMP2 race at Monza: three qualifying laps, light damage on lap 1, lap 2
        // behind GTEs all round, a second and worse crash and a trip through the gravel on lap 3,
        // two more laps catching traffic, then clean laps on our old pace, still damaged
        let qualifying = SessionId {
            session_type: "qualifying".into(),
            number: 1,
        };
        let mut pool = LapPool::new();
        for (l, time) in [(2, 103.96), (3, 102.62), (4, 101.79)] {
            pool.push_lap(LapRow {
                session: qualifying.clone(),
                is_player: true,
                time_s: Some(time),
                ..lap(1, l)
            });
        }
        let times = [
            137.40, 106.56, 116.84, 105.83, 107.43, 103.71, 102.82, 103.25, 102.76, 103.22,
        ];
        let mut losses = Vec::new();
        for (l, time) in (1..).zip(times) {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(time),
                contact: l == 1 || l == 3,
                off_track: l == 1 || l == 3,
                held_up: matches!(l, 1 | 2 | 3 | 5),
                heavy_damage: Some(l >= 3),
                ..lap(1, l)
            });
            let mut ctx = bodywork(1, false);
            let live = ctx.live_damage.as_mut().unwrap();
            live.changed_lap = if l < 3 { 1 } else { 3 };
            // Once a post-damage lap has completed (even if excluded for traffic), slow live
            // sectors from the next lap must not fall back to unfiltered `sector_loss`
            if l == 2 {
                live.clean_sector_s = vec![34.0, 34.0, 34.0];
                live.current_sector_s = vec![38.0, 38.0];
            }
            losses.push(fit(&pool, &ctx).damage_residual_s);
        }
        // Laps 1 to 3 say nothing of the damage: a crash or traffic all round each
        assert_eq!(losses[..3], [0.0; 3], "{losses:?}");
        // Lap 4, slow but in traffic for less than half of it, reads as half its loss
        assert!(losses.iter().all(|loss| *loss < 2.2), "{losses:?}");
        // The clean laps bring it down at once
        assert!(losses[6..].iter().all(|loss| *loss < 0.8), "{losses:?}");
    }

    #[test]
    fn water_rising_within_a_step_is_not_read_as_tyre_age() {
        // 24 cars on one set of Mediums: dry laps, then six laps at a constant reported 5% while
        // the water rises under it, every car slowing lap by lap (ours by 8 s, the rivals' by 6
        // s). Only the tyre age changes on those laps; the pace of a fresh set is not faster for it
        let mut pool = LapPool::new();
        for v in 1..=24 {
            let ours = v == 1;
            for l in 2..=19 {
                let dry =
                    93.5 + 0.05 * v as f64 + 0.06 * l as f64 + if l % 2 == 0 { 0.1 } else { -0.1 };
                let (slowing, wetness) = match l {
                    ..=13 => (0.0, 0.0),
                    _ => ((l - 13) as f64 * if ours { 1.4 } else { 1.0 }, 5.0),
                };
                pool.push_lap(LapRow {
                    is_player: ours,
                    time_s: Some(dry + slowing),
                    wetness_avg_pct: Some(wetness),
                    ..lap(v, l)
                });
            }
        }
        let cal = fit(&pool, &fit_ctx());
        let medium = Compound::from_name("Medium");
        let fresh = |wetness: f64| {
            let snap = cal.snapshot(wetness, [Some(60.0); 4]);
            snap.pace.iter().find(|p| p.compound == medium).unwrap().lap_s.mean
        };
        let (dry, damp) = (fresh(0.0), fresh(0.05));
        assert!((dry - 93.6).abs() < 0.8, "dry {dry}");
        assert!(damp > dry - 0.3, "fresh at 5% {damp}, dry {dry}");
        let age = cal.fitted_lap_terms(&medium).age;
        assert!(age[1].mean < age[0].mean + 0.0005, "{age:?}");
    }

    #[test]
    fn mildly_damp_slick_laps_leave_the_12_5_percent_knot_on_the_cliff() {
        // 24 cars on Mediums: dry laps, then six laps from 5% to 9% wet losing 1% to 3%
        let mut pool = LapPool::new();
        let push = |pool: &mut LapPool, l: i64, wetness: f64, loss: f64| {
            for v in 1..=24 {
                let jitter = if l % 2 == 0 { 0.1 } else { -0.1 };
                pool.push_lap(LapRow {
                    is_player: v == 1,
                    time_s: Some((94.0 + 0.05 * v as f64 + jitter) * (1.0 + loss)),
                    wetness_avg_pct: Some(wetness),
                    ..lap(v, l)
                });
            }
        };
        for l in 2..=13 {
            push(&mut pool, l, 0.0, 0.0);
        }
        for l in 14..=19 {
            let t = (l - 14) as f64 / 5.0;
            push(&mut pool, l, 5.0 + 4.0 * t, 0.01 + 0.02 * t);
        }
        let medium = Compound::from_name("Medium");
        let knots = |pool: &LapPool| fit(pool, &fit_ctx()).fitted_lap_terms(&medium).pace;
        let damp = knots(&pool);
        assert!(damp[1].mean < 0.025 && damp[2].mean < 0.045, "{damp:?}");
        assert!(damp[3].mean > 0.1, "12.5% knot {}", damp[3].mean);

        // Then the cliff: from 3% lost at 9% wet to 15% (log 0.14) at 12.5%
        for (l, wetness) in [(20, 10.0), (21, 11.0), (22, 12.0), (23, 12.5)] {
            let loss = 0.03 + (wetness - 9.0) / 3.5 * 0.12;
            push(&mut pool, l, wetness, loss);
        }
        let cliff = knots(&pool);
        assert!((cliff[2].mean - 0.03).abs() < 0.015, "9% knot {}", cliff[2].mean);
        assert!((cliff[3].mean - 0.14).abs() < 0.02, "12.5% knot {}", cliff[3].mean);
    }

    /// Monza's corners in `v2-5`: force shares and wear ratios
    const MONZA: CornerModel = CornerModel {
        weight: [0.24, 0.157, 0.326, 0.277],
        wear_ratio: [1.0, 0.456, 0.868, 0.763],
    };

    /// Our clean dry Medium laps 2..=20
    fn our_pool() -> LapPool {
        let mut pool = LapPool::new();
        for l in 2..=20 {
            pool.push_lap(LapRow {
                is_player: true,
                ..lap(1, l)
            });
        }
        pool
    }

    fn set_conditions(tyres: &[CornerTyre; 4]) -> SetConditions<'_> {
        SetConditions {
            tyres,
            wetness: 0.0,
            load: 40.0,
            faster_passed_by: 0.0,
            slower_passed: 0.0,
            track_c: 25.0,
        }
    }

    #[test]
    fn a_front_rear_split_is_the_weighted_geometric_mean_of_its_compounds() {
        let mut cal = fit(&our_pool(), &fit_ctx());
        cal.set_corners(MONZA);
        let (hard, medium) = (Compound::from_name("Hard"), Compound::from_name("Medium"));
        let mut set = CornerTyre::matched(&medium, 5.0, None);
        set[0].compound = hard.clone();
        set[1].compound = hard.clone();
        let groups = compound_groups(&set, &MONZA.weight, &MONZA.age_rate());
        let [(_, w_front, a_front), (_, w_rear, a_rear)] = groups.as_slice() else {
            panic!("{groups:?}");
        };
        assert!((w_front - 0.397).abs() < 1e-12 && (w_rear - 0.603).abs() < 1e-12);
        let time = |c: &Compound, age: f64| cal.lap_time_s(0, 1, &cond(c, 0.0, age, 40.0)).ln();
        let expected = w_front * time(&hard, *a_front) + w_rear * time(&medium, *a_rear);
        let mixed = cal.set_lap_time_s(0, 1, &set_conditions(&set));
        assert!((mixed.ln() / expected - 1.0).abs() < 1e-12);
    }

    /// Our green Medium laps with each wheel's force and wear
    fn corner_laps(forces: [Option<f64>; 4], wear: [f64; 4]) -> LapPool {
        let mut pool = LapPool::new();
        for l in 2..=21 {
            let start = 100.0 - l as f64 * 2.0;
            pool.push_lap(LapRow {
                is_player: true,
                wear_pct: Some(2.0),
                wheel_force_n: forces,
                wheel_life_start_pct: [Some(start); 4],
                wheel_life_end_pct: wear.map(|w| Some(start - w)),
                ..lap(1, l)
            });
        }
        pool
    }

    #[test]
    fn corner_model_reads_force_shares_and_wear_ratios_from_our_laps() {
        let forces = [3417.0, 2242.0, 4639.0, 3939.0].map(Some);
        let cal = fit(
            &corner_laps(forces, [2.0, 0.912, 1.736, 1.526]),
            &fit_ctx(),
        );
        let m = cal.corners();
        let share = 3417.0 / (3417.0 + 2242.0 + 4639.0 + 3939.0);
        assert!((m.weight[0] - (20.0 * share + 5.0 * 0.25) / 25.0).abs() < 1e-9);
        assert!((m.weight.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert_eq!(m.wear_ratio[0], 1.0);
        assert!((m.wear_ratio[1] - (20.0 * 0.456 + 5.0) / 25.0).abs() < 1e-9);
    }

    #[test]
    fn a_puncture_a_crash_or_an_excursion_stays_out_of_the_wear_fits() {
        // Our RL goes from 96.5% to 0 on a lap that ends on track, as no pit lap would count
        let medium = Compound::from_name("Medium");
        let worn = [0.3, 0.2, 0.3, 0.3];
        let clean = corner_laps([Some(3000.0); 4], worn);
        let incident = |row: LapRow| {
            let mut pool = corner_laps([Some(3000.0); 4], worn);
            pool.push_lap(LapRow {
                is_player: true,
                wear_pct: Some(96.5),
                wheel_force_n: [Some(3000.0), Some(3000.0), Some(100.0), Some(3000.0)],
                wheel_life_start_pct: [Some(96.8), Some(97.3), Some(96.5), Some(96.7)],
                wheel_life_end_pct: [Some(89.4), Some(93.2), Some(0.0), Some(92.6)],
                ..row
            });
            pool
        };
        let wear = |pool: &LapPool| {
            let cal = fit(pool, &fit_ctx());
            let rate = cal.our_wear_pct_per_lap(MEAN_DRAW, &medium, 0.0);
            (rate, cal.corners().clone(), pool.dry_wear(&fit_ctx()))
        };
        let expected = wear(&clean);
        for row in [
            LapRow {
                flat: true,
                ..lap(1, 22)
            },
            LapRow {
                contact: true,
                ..lap(1, 22)
            },
            LapRow {
                off_track: true,
                ..lap(1, 22)
            },
        ] {
            assert_eq!(wear(&incident(row)), expected);
        }
        // Unmarked, it would have passed for wear
        assert_ne!(wear(&incident(lap(1, 22))), expected);
    }

    #[test]
    fn a_mixed_set_lap_enters_the_fit_as_its_corner_blend() {
        // Our Mediums to lap 15, then new Hard fronts on the Medium rears: each compound's pace and
        // age, blended by corner weight, make the laps' times
        let (hard, medium) = (Compound::from_name("Hard"), Compound::from_name("Medium"));
        let forces = [3417.0, 2242.0, 4639.0, 3939.0].map(Some);
        let truth = |c: &Compound, age: f64| match c.name.as_str() {
            "Hard" => 94.6 + 0.03 * age,
            _ => 94.0 + 0.06 * age,
        };
        let mut pool = LapPool::new();
        for l in 2..=30 {
            let (time, front) = if l <= 15 {
                (truth(&medium, (l - 1) as f64), &medium)
            } else {
                let w_front = 0.240 + 0.157;
                let mixed = w_front * truth(&hard, (l - 16) as f64).ln()
                    + (1.0 - w_front) * truth(&medium, (l - 1) as f64).ln();
                (mixed.exp(), &hard)
            };
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(time),
                front_compound: Some(front.clone()),
                wheel_force_n: forces,
                ..lap(1, l)
            });
        }
        pool.push_stop(PitStopRecord {
            is_player: true,
            fuel_added_l: Some(0.0),
            corners_changed: Some([true, true, false, false]),
            ..stop(1, 15, 12.0, "Medium", "Hard")
        });
        let cal = fit(&pool, &fit_ctx());
        let mut set = CornerTyre::matched(&medium, 24.0, None);
        set[0] = CornerTyre::matched(&hard, 9.0, None)[0].clone();
        set[1] = set[0].clone();
        let conditions = SetConditions {
            load: 37.5,
            ..set_conditions(&set)
        };
        let predicted = cal.set_lap_time_s(MEAN_DRAW, 1, &conditions);
        let row = pool.weekend.laps.values().find(|r| r.lap == 25).unwrap();
        let actual = row.time_s.unwrap();
        assert!((predicted / actual - 1.0).abs() < 0.002, "{predicted} {actual}");
    }

    #[test]
    fn new_tyres_fitted_after_the_line_are_read_new() {
        // As at Monza: the box comes after the line, so the out lap (16) still starts on the old
        // fronts (70%) and the new ones (99.5%) show from lap 17. They aren't used tyres
        let (hard, medium) = (Compound::from_name("Hard"), Compound::from_name("Medium"));
        let truth = |c: &Compound, age: f64| match c.name.as_str() {
            "Hard" => 94.6 + 0.03 * age,
            _ => 94.0 + 0.06 * age,
        };
        let mut pool = LapPool::new();
        for l in 2..=30 {
            let (time, front, front_life) = if l <= 15 {
                let life = 100.0 - 2.0 * (l - 1) as f64;
                (truth(&medium, (l - 1) as f64), &medium, life)
            } else {
                let mixed = 0.5 * truth(&hard, (l - 16) as f64).ln()
                    + 0.5 * truth(&medium, (l - 1) as f64).ln();
                let life = if l == 16 {
                    70.0
                } else {
                    99.5 - 2.0 * (l - 17) as f64
                };
                (mixed.exp(), &hard, life)
            };
            let rear_life = 100.0 - 1.5 * (l - 1) as f64;
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(time),
                wear_pct: Some(2.0),
                front_compound: Some(front.clone()),
                wheel_life_start_pct: [front_life, front_life, rear_life, rear_life].map(Some),
                ..lap(1, l)
            });
        }
        pool.push_stop(PitStopRecord {
            is_player: true,
            fuel_added_l: Some(0.0),
            corners_changed: Some([true, true, false, false]),
            ..stop(1, 15, 12.0, "Medium", "Hard")
        });
        let cal = fit(&pool, &fit_ctx());
        let mut set = CornerTyre::matched(&medium, 24.0, None);
        set[0] = CornerTyre::matched(&hard, 9.0, None)[0].clone();
        set[1] = set[0].clone();
        let conditions = SetConditions {
            load: 37.5,
            ..set_conditions(&set)
        };
        let predicted = cal.set_lap_time_s(MEAN_DRAW, 1, &conditions);
        let row = pool.weekend.laps.values().find(|r| r.lap == 25).unwrap();
        let actual = row.time_s.unwrap();
        assert!(
            (predicted / actual - 1.0).abs() < 0.002,
            "{predicted} {actual}"
        );
    }

    #[test]
    fn multiclass_traffic_terms_stay_non_negative_and_do_not_mask_damage() {
        // Clean baseline laps at 94.0 s, plus lapping laps (`slower_passed > 0`) that lose 0.8 s per
        // slower car passed, plus a lap caught behind a GT3 in S2-S3 (`close_ahead_share = 0.25`,
        // `slower_passed == 0`) that loses 1.5 s. Clear pace must stay ~94.0 s, lapping loss must be
        // positive, and passing GT3s while damaged must not inflate `damage_residual_s`.
        let mut pool = LapPool::new();
        for l in 2..=12 {
            let (time, slower, share) = match l {
                4 => (94.8, 1, Some(0.25)),
                6 => (95.6, 2, Some(0.35)),
                8 => (95.5, 0, Some(0.25)), // unfinished S2-S3 GT3 hold-up -> absorbed by `close`
                _ => (94.0, 0, Some(0.0)),
            };
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(time),
                slower_passed: slower,
                close_ahead_share: share,
                ..lap(1, l)
            });
        }
        let cal = fit(&pool, &fit_ctx());
        let medium = Compound::from_name("Medium");
        let clear = mean_lap(&cal, 1, &cond(&medium, 0.0, 0.0, 37.5));
        let lapping_two = mean_lap(
            &cal,
            1,
            &LapConditions {
                slower_passed: 2.0,
                ..cond(&medium, 0.0, 0.0, 37.5)
            },
        );
        let lapped_once = mean_lap(
            &cal,
            1,
            &LapConditions {
                faster_passed_by: 1.0,
                ..cond(&medium, 0.0, 0.0, 37.5)
            },
        );
        assert!((clear - 94.0).abs() < 0.3, "clear {clear}");
        assert!(lapping_two > clear + 0.8, "lapping_two {lapping_two} vs {clear}");
        assert!(lapped_once > clear, "positive lapped prior: {lapped_once} vs {clear}");

        // Negative-slope guard (`pin_zero`): if noisy lapping laps happen to run slightly faster
        // than baseline, `pin_zero` pins `slower_passed` at 0 instead of inflating car level and
        // masking bodywork damage.
        let mut noisy = LapPool::new();
        for l in 2..=12 {
            let (time, slower) = if l % 2 == 0 { (94.0, 0) } else { (93.4, 2) };
            noisy.push_lap(LapRow {
                is_player: true,
                time_s: Some(time),
                slower_passed: slower,
                ..lap(1, l)
            });
        }
        // Bodywork damage on lap 13, costing +1.5 s on laps 14-16 (with 1 GT3 lapped on lap 15)
        for l in 13..=16 {
            noisy.push_lap(LapRow {
                is_player: true,
                time_s: Some(if l == 13 { 95.0 } else { 95.5 }),
                slower_passed: u32::from(l == 15),
                ..lap(1, l)
            });
        }
        let mut ctx = fit_ctx();
        ctx.live_damage = Some(LiveDamageInput {
            has_bodywork_damage: true,
            body_severity: 1,
            parts_detached: false,
            ignore_pace_loss: false,
            since_lap: 13,
            changed_lap: 13,
            clean_sector_s: vec![31.0, 31.0, 32.0],
            current_sector_s: vec![],
            impact_into_lap_s: None,
        });
        let cal_noisy = fit(&noisy, &ctx);
        let clear_noisy = mean_lap(&cal_noisy, 1, &cond(&medium, 0.0, 0.0, 37.5));
        let lap_with_slower = mean_lap(
            &cal_noisy,
            1,
            &LapConditions {
                slower_passed: 2.0,
                ..cond(&medium, 0.0, 0.0, 37.5)
            },
        );
        assert!(
            lap_with_slower >= clear_noisy - 1e-9,
            "slower_passed must never make laps faster: {lap_with_slower} < {clear_noisy}"
        );
        assert!(
            cal_noisy.damage_residual_s > 1.0,
            "pinned traffic must not mask real damage: {}",
            cal_noisy.damage_residual_s
        );
        // Setting `ignore_pace_loss` zeroes `damage_residual_s` without dropping the live damage state
        ctx.live_damage.as_mut().unwrap().ignore_pace_loss = true;
        let cal_ignored = fit(&noisy, &ctx);
        assert_eq!(cal_ignored.damage_residual_s, 0.0);
    }

    #[test]
    fn lane_loss_rejects_repairs_incidents_compound_switches_wetness_cliff_and_sub_10s() {
        let priors = fixture_priors();
        let prior = priors.pit.lane_loss_s;
        let lane = |pool: &LapPool| {
            pool.estimate_pit_costs("Imola", "LMP2", false, None, priors)
                .lane_loss_s
        };

        // Repaired bodywork stop rejected
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 20.0);
        pool.push_stop(PitStopRecord {
            is_player: true,
            repaired: Some(true),
            ..stop(1, 10, 40.0, "Medium", "Medium")
        });
        assert_eq!(lane(&pool), prior);

        // Held-up out-lap, off-track in-lap, flat out-lap, heavy-damage in-lap all rejected
        for mutate in [
            |r: &mut LapRow| r.held_up = true,
            |r: &mut LapRow| r.off_track = true,
            |r: &mut LapRow| r.flat = true,
            |r: &mut LapRow| r.heavy_damage = Some(true),
        ] {
            let mut pool = LapPool::new();
            our_stop_laps(&mut pool, 10, 40.0, 20.0);
            let mut row = pool.weekend.laps[&(race(), 1, 11)].clone();
            mutate(&mut row);
            pool.push_lap(row);
            assert_eq!(lane(&pool), prior);
        }

        // Dry <-> Wet compound switch rejected
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 20.0);
        pool.push_stop(PitStopRecord {
            is_player: true,
            ..stop(1, 10, 40.0, "Medium", "Wet")
        });
        assert_eq!(lane(&pool), prior);

        // Wetness crossing the 5–12.5% dry-slick aquaplaning cliff (3% -> 7%) rejected
        let mut pool = LapPool::new();
        our_stop_laps(&mut pool, 10, 40.0, 20.0);
        for l in 5..=16 {
            let mut row = pool.weekend.laps[&(race(), 1, l)].clone();
            row.wetness_avg_pct = Some(if l <= 10 { 3.0 } else { 7.0 });
            pool.push_lap(row);
        }
        assert_eq!(lane(&pool), prior);

        // Flat dry drift (0% -> 3%) and None wetness are both accepted
        let mut flat_dry = LapPool::new();
        our_stop_laps(&mut flat_dry, 10, 40.0, 20.0);
        for l in 5..=16 {
            let mut row = flat_dry.weekend.laps[&(race(), 1, l)].clone();
            row.wetness_avg_pct = Some(if l <= 10 { 0.0 } else { 3.0 });
            flat_dry.push_lap(row);
        }
        assert!(lane(&flat_dry) < prior);

        let mut no_wetness = LapPool::new();
        our_stop_laps(&mut no_wetness, 10, 40.0, 20.0);
        for l in 5..=16 {
            let mut row = no_wetness.weekend.laps[&(race(), 1, l)].clone();
            row.wetness_avg_pct = None;
            no_wetness.push_lap(row);
        }
        assert!(lane(&no_wetness) < prior);

        // Sub-10 s lane loss rejected (MIN_LANE_LOSS_S = 10.0)
        let mut too_short = LapPool::new();
        our_stop_laps(&mut too_short, 10, 40.0, 8.5);
        assert_eq!(lane(&too_short), prior);
    }

    #[test]
    fn two_tier_lane_loss_bounds_other_class_precision_and_keeps_bimodal_same_class() {
        let priors = fixture_priors();
        let mut pool = LapPool::new();
        let push_stop_class = |pool: &mut LapPool, vehicle: i64, class: &str, lap_no: i64, loss: f64| {
            for l in lap_no - 5..=lap_no + 6 {
                let mut row = LapRow {
                    class: class.into(),
                    ..lap(vehicle, l)
                };
                if l == lap_no {
                    row.time_s = Some(94.0 + loss);
                } else if l == lap_no + 1 {
                    row.time_s = Some(94.0 + 30.0);
                }
                pool.push_lap(row);
            }
            pool.push_stop(PitStopRecord {
                class: class.into(),
                ..stop(vehicle, lap_no, 30.0, "Medium", "Medium")
            });
        };

        // 20 GT3 stops all losing 22 s: LMP2 posterior shifts toward 22 s, but SD stays > 5 s
        // because all 20 GT3 stops pool into one cross-class observation, and same_class_stops == 0
        for v in 10..30 {
            push_stop_class(&mut pool, v, "GT3", 10, 22.0);
        }
        let gt3_only = pool.estimate_pit_costs("Imola", "LMP2", false, None, priors);
        assert_eq!(gt3_only.lane_loss_same_class_stops, 0);
        assert!(gt3_only.lane_loss_s < 26.0 && gt3_only.lane_loss_s > 22.0);
        assert!(
            gt3_only.lane_loss_sd_s > 5.0,
            "20 GT3 stops must not collapse LMP2 SD: {}",
            gt3_only.lane_loss_sd_s
        );

        // Same-class bimodality (fuel-only 21 s vs cold-tyre 29 s) stays intact while a wild 65 s
        // out-lap spin is rejected when n_same >= 3
        let mut bimodal = LapPool::new();
        push_stop_class(&mut bimodal, 2, "LMP2", 10, 21.0);
        push_stop_class(&mut bimodal, 3, "LMP2", 10, 22.0);
        push_stop_class(&mut bimodal, 4, "LMP2", 10, 29.0);
        push_stop_class(&mut bimodal, 5, "LMP2", 10, 65.0); // wild spin > med + 24 s
        let costs = bimodal.estimate_pit_costs("Imola", "LMP2", false, None, priors);
        assert_eq!(costs.lane_loss_same_class_stops, 3);
        assert!(
            costs.lane_loss_s < 26.5,
            "wild 65 s spin must be trimmed while keeping 29 s cold-tyre stop: {}",
            costs.lane_loss_s
        );
    }

    #[test]
    fn other_class_fuel_fit_uses_class_tank_and_energy_fit_uses_class_mean_burn() {
        // 1) Fuel-only other class (LMP2, 75 L tank) alongside player GT3 (120 L tank)
        let mut pool = LapPool::new();
        for l in 1..=3 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "GT3".into(),
                time_s: Some(109.0),
                fuel_start_l: Some(120.0 - 4.0 * (l - 1) as f64),
                fuel_used_l: Some(4.0),
                ..lap(1, l)
            });
        }
        let lmp2_ctx = FitContext {
            class: "LMP2".into(),
            cars: vec![
                CarNow {
                    vehicle_id: 1,
                    is_player: true,
                    class: "GT3".into(),
                    car_model: Some("Ferrari 296".into()),
                    laps_completed: 3,
                    tank_capacity_l: Some(120.0),
                    energy_left_pct: None,
                    in_garage: false,
                    finish_status: None,
                },
                CarNow {
                    vehicle_id: 10,
                    is_player: false,
                    class: "LMP2".into(),
                    car_model: Some("Oreca 07".into()),
                    laps_completed: 3,
                    tank_capacity_l: Some(75.0),
                    energy_left_pct: None,
                    in_garage: false,
                    finish_status: None,
                },
            ],
            ..fit_ctx()
        };
        let lmp2_cal = fit(&pool, &lmp2_ctx);
        assert!(!lmp2_cal.uses_energy);
        assert_eq!(lmp2_cal.our_vehicle_id, None);
        assert_eq!(lmp2_cal.rivals.len(), 1);
        // Must infer fuel from LMP2's 75 L tank (burn prior = 75 / 25 = 3.0 L/lap), NOT GT3's 4.0 or 120 L
        assert!(
            (lmp2_cal.rivals[0].fuel.burn_per_lap.mean - 3.0).abs() < 0.25,
            "unexpected LMP2 burn prior: {:?}",
            lmp2_cal.rivals[0].fuel.burn_per_lap
        );

        // 2) Energy other class (GT3) with 5 clean GT3 laps burning 3.5%/lap -> rivals use ~3.5%/lap
        //    and `refresh_rivals` updates live energy while preserving the class-mean burn prior
        let mut gt3_pool = LapPool::new();
        for l in 2..=6 {
            gt3_pool.push_lap(LapRow {
                is_player: false,
                class: "GT3".into(),
                time_s: Some(109.0),
                energy_start_pct: Some(100.0 - 3.5 * (l - 1) as f64),
                energy_used_pct: Some(3.5),
                ..lap(20, l)
            });
        }
        let mut cars = vec![
            CarNow {
                vehicle_id: 1,
                is_player: true,
                class: "LMP2".into(),
                car_model: Some("Oreca 07".into()),
                laps_completed: 6,
                tank_capacity_l: Some(75.0),
                energy_left_pct: None,
                in_garage: false,
                finish_status: None,
            },
            CarNow {
                vehicle_id: 20,
                is_player: false,
                class: "GT3".into(),
                car_model: Some("Ferrari 296".into()),
                laps_completed: 6,
                tank_capacity_l: Some(120.0),
                energy_left_pct: Some(79.0),
                in_garage: false,
                finish_status: None,
            },
            CarNow {
                vehicle_id: 21,
                is_player: false,
                class: "GT3".into(),
                car_model: Some("Porsche 911".into()),
                laps_completed: 0,
                tank_capacity_l: Some(120.0),
                energy_left_pct: Some(85.0),
                in_garage: false,
                finish_status: None,
            },
        ];
        let gt3_ctx = FitContext {
            class: "GT3".into(),
            cars: cars.clone(),
            ..fit_ctx()
        };
        let mut gt3_cal = fit(&gt3_pool, &gt3_ctx);
        assert!(gt3_cal.uses_energy);
        let r21 = gt3_cal
            .rivals
            .iter()
            .find(|r| r.vehicle_id == 21)
            .expect("car 21");
        assert!(
            (r21.fuel.burn_per_lap.mean - 3.5).abs() < 0.25,
            "car 21 should use fitted GT3 class-mean burn (~3.5%/lap), got {:?}",
            r21.fuel.burn_per_lap
        );

        // Live mid-lap refuel on car 21 -> refresh_rivals updates live energy without full refit
        cars[2].energy_left_pct = Some(99.0);
        gt3_cal.refresh_rivals(&gt3_pool, &race(), "GT3", &cars);
        let r21_after = gt3_cal
            .rivals
            .iter()
            .find(|r| r.vehicle_id == 21)
            .expect("car 21 refreshed");
        assert!((r21_after.fuel.now.mean - 99.0).abs() < 1e-6);
        assert!((r21_after.fuel.burn_per_lap.mean - 3.5).abs() < 0.25);
    }

    #[test]
    fn energy_class_scales_load_prior_from_player_litre_ratio() {
        let mut pool = LapPool::new();
        let hard = Compound::from_name("Hard");
        let step = ENERGY_STEP_PCT;
        let mut cars = Vec::new();
        for v in 1..=16_i64 {
            let is_player = v == 1;
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                class: "Hyper".into(),
                car_model: Some("Ferrari 499P".into()),
                laps_completed: 20,
                tank_capacity_l: Some(90.0),
                energy_left_pct: Some(12.0),
                in_garage: false,
                finish_status: Some("none".into()),
            });
            for l in 2..=20_i64 {
                let e_start = ((100.0 - 4.40 * (l - 1) as f64) / step).round() * step;
                let e_end = ((100.0 - 4.40 * l as f64) / step).round() * step;
                let e_used = (e_start - e_end).max(step);
                let f_start = 80.0 - 2.34 * (l - 1) as f64;
                pool.push_lap(LapRow {
                    is_player,
                    class: "Hyper".into(),
                    car_model: "Ferrari 499P".into(),
                    time_s: Some(95.0),
                    front_compound: Some(hard.clone()),
                    rear_compound: Some(hard.clone()),
                    fuel_start_l: is_player.then_some(f_start),
                    fuel_used_l: is_player.then_some(2.34),
                    energy_start_pct: Some(e_start),
                    energy_used_pct: Some(e_used),
                    start_s: Some((l - 1) as f64 * 95.0),
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            class: "Hyper".into(),
            cars,
            compounds: vec![hard.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let terms = cal.fitted_lap_terms(&hard);
        let expected_load = 0.000255 * (2.34 / 4.40);
        assert!(
            (terms.load.mean - expected_load).abs() < 0.00008,
            "load mean {:.6} should reflect pure-litre ratio (~{expected_load:.6}), not 0.0003",
            terms.load.mean
        );
        assert!(
            terms.age[0].sd < 0.00030,
            "Stint-1 dry age SD {:.6} should be tight under physical pure-litre prior",
            terms.age[0].sd
        );

        // Lap 0 fallback: empty energy pool stays finite and falls back cleanly
        let empty = LapPool::new();
        let cal0 = fit(&empty, &ctx);
        let t0 = cal0.lap_time_s(MEAN_DRAW, 1, &cond(&hard, 0.0, 0.0, 50.0));
        assert!(t0.is_finite() && t0 > 0.0);
    }

    #[test]
    fn unseen_dry_compound_shares_our_age_without_rectification_penalty() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        let hard = Compound::from_name("Hard");
        let true_a = 0.0001;
        let load_b = 0.000255;
        let mut cars = Vec::new();
        for v in 1..=11_i64 {
            let is_player = v == 1;
            let comp = if is_player || v <= 6 { &med } else { &hard };
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                laps_completed: 20,
                ..car(v, 20)
            });
            for l in 2..=20_i64 {
                let age = (l - 1) as f64;
                let fuel = 75.0 - 2.5 * age;
                let time = (95.0_f64.ln() + true_a * age + load_b * fuel).exp();
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(comp.clone()),
                    rear_compound: Some(comp.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.5),
                    start_s: Some(age * 95.0),
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            cars,
            compounds: vec![med.clone(), hard.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        // Over a 25-lap stint on unseen Hard (Σ age = 300), an unnarrowed per-compound
        // OUR_AGE_SD = 0.0005 adds > 2.5 s of rectified penalty; sharing our_age(dry) removes it.
        let stint_delta = |f: &dyn Fn(usize, f64) -> f64| -> f64 {
            (0..DRAWS)
                .map(|d| (0..25).map(|k| f(d, k as f64) - f(d, 0.0)).sum::<f64>())
                .sum::<f64>()
                / DRAWS as f64
        };
        let ours_stint = stint_delta(&|d, a| cal.lap_time_s(d, 1, &cond(&hard, 0.0, a, 40.0)));
        let class_stint = stint_delta(&|d, a| cal.class_lap_time_s(d, &cond(&hard, 0.0, a, 40.0)));
        assert!(
            (ours_stint - class_stint).abs() < 1.2,
            "unseen Hard 25-lap stint deg (ours {ours_stint:.2} s vs class {class_stint:.2} s) has excessive unseen-compound bias"
        );
    }

    #[test]
    fn shared_our_age_pin_zero_ignores_unseen_zero_deg_compound() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        let hard = Compound::from_name("Hard");
        let load_b = 0.000255;
        let mut cars = Vec::new();
        // Player runs Medium with 0.0001/lap deg; 10 rivals run Medium with 0.0008/lap deg;
        // 5 rivals run Hard with 0.0/lap deg (never driven by player).
        for v in 1..=16_i64 {
            let is_player = v == 1;
            let (comp, a) = if is_player {
                (&med, 0.0001)
            } else if v <= 11 {
                (&med, 0.0008)
            } else {
                (&hard, 0.0)
            };
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                laps_completed: 22,
                ..car(v, 22)
            });
            for l in 2..=22_i64 {
                let age = (l - 1) as f64;
                let fuel = 75.0 - 2.5 * age;
                let time = (95.0_f64.ln() + a * age + load_b * fuel).exp();
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(comp.clone()),
                    rear_compound: Some(comp.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.5),
                    start_s: Some(age * 95.0),
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            cars,
            compounds: vec![med.clone(), hard.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        // Our Medium slope must stay well below rivals' 0.0008 (~1.52 s over 20 laps),
        // not snapped back to rivals' slope because unseen Hard had 0 deg.
        let our_med_20 = cal.lap_time_s(MEAN_DRAW, 1, &cond(&med, 0.0, 20.0, 40.0))
            - cal.lap_time_s(MEAN_DRAW, 1, &cond(&med, 0.0, 0.0, 40.0));
        let class_med_20 = cal.class_lap_time_s(MEAN_DRAW, &cond(&med, 0.0, 20.0, 40.0))
            - cal.class_lap_time_s(MEAN_DRAW, &cond(&med, 0.0, 0.0, 40.0));
        assert!(
            our_med_20 < class_med_20 - 0.5,
            "our Medium 20-lap deg ({our_med_20:.3} s) should stay well below rivals' ({class_med_20:.3} s)"
        );
        // Every draw on unseen Hard must still satisfy aged >= fresh
        for d in 0..DRAWS {
            assert!(
                cal.lap_time_s(d, 1, &cond(&hard, 0.0, 20.0, 40.0))
                    >= cal.lap_time_s(d, 1, &cond(&hard, 0.0, 0.0, 40.0)) - 1e-9
            );
        }
    }

    #[test]
    fn staggered_stints_separate_track_evolution_from_tyre_age() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        let hard = Compound::from_name("Hard");
        let true_a = 0.00045;
        let load_l = 0.000255;
        let true_evo = -0.018;
        let mut cars = Vec::new();
        // 12 energy cars (rival VE% visible online, as in LMU Hypercar/GT3) with staggered
        // compound-switch stops at L10 and L18 so session time decouples from tyre age.
        for v in 1..=12_i64 {
            let is_player = v == 1;
            let stop_lap = if v <= 6 { 10 } else { 18 };
            let (c1, c2) = if v <= 6 { (&med, &hard) } else { (&hard, &med) };
            let e_added = 4.0 * stop_lap as f64;
            let f_added = 2.4 * stop_lap as f64;
            let stat_s = e_added / 2.38 + 14.0;
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                class: "Hyper".into(),
                car_model: Some("Ferrari 499P".into()),
                laps_completed: 26,
                tank_capacity_l: Some(90.0),
                energy_left_pct: Some(100.0 - 4.0 * (26 - stop_lap) as f64),
                in_garage: false,
                finish_status: Some("none".into()),
            });
            pool.push_stop(PitStopRecord {
                is_player,
                class: "Hyper".into(),
                corners_changed: is_player.then_some([true; 4]),
                fuel_added_l: is_player.then_some(f_added),
                energy_added_pct: Some(e_added),
                ..stop(v, stop_lap, stat_s, &c1.name, &c2.name)
            });
            for l in 1..=26_i64 {
                if l == stop_lap || l == stop_lap + 1 {
                    continue;
                }
                let (comp, age) = if l > stop_lap {
                    (c2, (l - 1 - stop_lap) as f64)
                } else {
                    (c1, (l - 1) as f64)
                };
                let energy = 100.0 - 4.0 * age;
                let fuel = 60.0 - 2.4 * age;
                let start_s = (l - 1) as f64 * 95.0;
                let evo_x = (start_s / 60.0 / 20.0).ln_1p();
                let time = (95.0_f64.ln() + true_a * age + load_l * fuel + true_evo * evo_x).exp();
                pool.push_lap(LapRow {
                    is_player,
                    class: "Hyper".into(),
                    car_model: "Ferrari 499P".into(),
                    time_s: Some(time),
                    front_compound: Some(comp.clone()),
                    rear_compound: Some(comp.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.4),
                    energy_start_pct: Some(energy),
                    energy_used_pct: Some(4.0),
                    start_s: Some(start_s),
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            class: "Hyper".into(),
            cars,
            compounds: vec![med.clone(), hard.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let terms = cal.fitted_lap_terms(&med);
        assert!(
            cal.mean.lap.shared[cal.layout.evo()] < -0.010,
            "evo should recover track rubbering-in, got {:.5}",
            cal.mean.lap.shared[cal.layout.evo()]
        );
        assert!(
            (terms.age[0].mean - true_a).abs() < 0.00018,
            "staggered stints should recover true age_slope {true_a:.5}, got {:.5}",
            terms.age[0].mean
        );
    }

    #[test]
    fn warmup_learns_rho_and_g_from_cold_carcass_laps_without_biasing_age_slope() {
        let mut pool = LapPool::new();
        let hard = Compound::from_name("Hard");
        let true_rho = 0.70_f64;
        let true_g = 0.0020_f64;
        let load_b = 0.000255;
        let t_ss = 92.0_f64;
        let mut cars = Vec::new();
        for v in 1..=12_i64 {
            let is_player = v == 1;
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                laps_completed: 18,
                ..car(v, 18)
            });
            for l in 1..=18_i64 {
                let k = (l - 1) as f64;
                let fuel = 75.0 - 2.5 * k;
                let deficit = 55.0 * true_rho.powf(k);
                let carcass = t_ss - deficit;
                let eff_deficit = (deficit - 0.25 * t_ss).max(0.0);
                let time = (95.0_f64.ln() + load_b * fuel + true_g * eff_deficit).exp();
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(hard.clone()),
                    rear_compound: Some(hard.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.5),
                    start_s: Some(k * 95.0),
                    wheel_carcass_c: if is_player { [Some(carcass); 4] } else { [None; 4] },
                    wheel_optimal_c: if is_player { [Some(t_ss); 4] } else { [None; 4] },
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            cars,
            compounds: vec![hard.clone()],
            tire_warmers: Some(false),
            air_temp_c: Some(25.0),
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        assert!(
            (cal.warmup_rho() - true_rho).abs() < 0.08,
            "expected rho near {true_rho}, got {:.3}",
            cal.warmup_rho()
        );
        assert!(
            (cal.fitted_deficit_c(&hard) - 67.0).abs() < 2.0,
            "expected d0 near 67 C (92 - 25), got {:.2}",
            cal.fitted_deficit_c(&hard)
        );
        let pen = cal.warmup_log_penalty(MEAN_DRAW, &[67.0; 4], &[false; 4], true);
        let eff_d0 = cal.warmup().cold_grip_deficit_c(67.0, false);
        let expected_pen = true_g * eff_d0;
        assert!(
            (pen - expected_pen).abs() / expected_pen < 0.35,
            "expected warmup penalty near {expected_pen:.4}, got {pen:.4}"
        );
        let terms = cal.fitted_lap_terms(&hard);
        assert!(
            terms.age[0].mean < 0.00035,
            "cold L2-L4 should not bias steady-state age_slope high: {:.5}",
            terms.age[0].mean
        );
    }

    #[test]
    fn stint1_rivals_without_carcass_do_not_collapse_warmup_g() {
        // Stint-1 rivals have already run a rolling formation lap and have no carcass telemetry;
        // their flat L2-L6 pace must NOT be tagged with synthetic cold deficits that crush `g`.
        let mut pool = LapPool::new();
        let hard = Compound::from_name("Hard");
        let load_b = 0.000255;
        let mut cars = Vec::new();
        for v in 1..=16_i64 {
            let is_player = v == 1;
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                laps_completed: 16,
                ..car(v, 16)
            });
            for l in 1..=16_i64 {
                let k = (l - 1) as f64;
                let fuel = 75.0 - 2.5 * k;
                // Flat pace on warm tyres (formation lap warmed them into the operating window)
                let time = (95.0_f64.ln() + load_b * fuel).exp();
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(hard.clone()),
                    rear_compound: Some(hard.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.5),
                    start_s: Some(k * 95.0),
                    wheel_carcass_c: if is_player {
                        [Some((72.0 + 2.5 * k).min(88.0)); 4]
                    } else {
                        [None; 4]
                    },
                    wheel_optimal_c: if is_player { [Some(99.0); 4] } else { [None; 4] },
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            cars,
            compounds: vec![hard.clone()],
            tire_warmers: Some(false),
            air_temp_c: Some(28.0),
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        // Steady-state carcass (88 C) must be preferred over optimal_c (99 C)
        assert!(
            (cal.warmup().t_ss_dry_c - 88.0).abs() < 1.0,
            "expected measured steady-state t_ss ~88 C, got {:.1}",
            cal.warmup().t_ss_dry_c
        );
        // Warm L2 tyres (72 C, inside 25% of 88 C = 66 C window) must incur zero cold penalty
        assert_eq!(
            cal.warmup_log_penalty(MEAN_DRAW, &[16.0; 4], &[false; 4], true),
            0.0
        );
        // Cold rack tyres (d0 ~60 C) must keep substantial warmup cost (not collapsed to 0)
        let d0 = cal.fitted_deficit_c(&hard);
        let warmup4_s = cal.warmup_stint_s(MEAN_DRAW, &[d0; 4], &[false; 4], 8, &[0.25; 4], 95.0);
        assert!(
            warmup4_s > 8.0,
            "Stint-1 rivals must not crush cold 4-tyre warmup, got {warmup4_s:.2} s"
        );
    }

    #[test]
    fn single_pitted_car_in_no_stop_race_does_not_activate_evo() {
        // One early-pitting rival in a no-stop sprint must not enable `evo` and trigger a
        // collinear `evo < 0` vs `age > 0` tug-of-war across the remaining Stint-1 field.
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        let load_b = 0.000255;
        let mut cars = Vec::new();
        for v in 1..=20_i64 {
            let is_player = v == 1;
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                laps_completed: 18,
                ..car(v, 18)
            });
            if v == 2 {
                pool.push_stop(PitStopRecord {
                    is_player: false,
                    corners_changed: Some([true; 4]),
                    ..stop(v, 5, 25.0, "Medium", "Medium")
                });
            }
            for l in 1..=18_i64 {
                if v == 2 && (l == 5 || l == 6) {
                    continue;
                }
                let age = if v == 2 && l > 6 { l - 6 } else { l - 1 } as f64;
                let fuel = 60.0 - 2.4 * age;
                let start_s = (l - 1) as f64 * 70.0;
                // Flat pace (zero real tyre deg) with slight noise-free physical fuel burn
                let time = (70.0_f64.ln() + load_b * fuel).exp();
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(med.clone()),
                    rear_compound: Some(med.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.4),
                    start_s: Some(start_s),
                    ..lap(v, l)
                });
            }
        }
        let ctx = FitContext {
            cars,
            compounds: vec![med.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        assert_eq!(
            cal.mean.lap.shared[cal.layout.evo()],
            0.0,
            "single pitted car must not activate track evolution"
        );
        let terms = cal.fitted_lap_terms(&med);
        assert!(
            terms.age[0].mean < 0.0002,
            "age slope must stay near zero, got {:.5}",
            terms.age[0].mean
        );
    }

    #[test]
    fn warmup_falls_back_to_residual_decay_without_carcass_temps() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        let load_b = 0.000255;
        let mut cars = Vec::new();
        for v in 1..=8_i64 {
            let is_player = v == 1;
            cars.push(CarNow {
                vehicle_id: v,
                is_player,
                laps_completed: 22,
                ..car(v, 22)
            });
            pool.push_stop(PitStopRecord {
                is_player,
                corners_changed: is_player.then_some([true; 4]),
                fuel_added_l: is_player.then_some(30.0),
                ..stop(v, 10, 34.0, "Medium", "Medium")
            });
            for l in 1..=22_i64 {
                if l == 10 || l == 11 {
                    continue;
                }
                let since = if l > 10 { (l - 1 - 10) as f64 } else { (l - 1) as f64 };
                let fuel = 75.0 - 2.5 * since;
                let cold_s = match since as i64 {
                    1 => 4.0,
                    2 => 2.8,
                    3 => 2.0,
                    _ => 0.0,
                };
                let time = (95.0_f64.ln() + load_b * fuel).exp() + cold_s;
                pool.push_lap(LapRow {
                    is_player,
                    time_s: Some(time),
                    front_compound: Some(med.clone()),
                    rear_compound: Some(med.clone()),
                    fuel_start_l: is_player.then_some(fuel),
                    fuel_used_l: is_player.then_some(2.5),
                    start_s: Some((l - 1) as f64 * 95.0),
                    ..lap(v, l)
                });
            }
        }
        // iRacing-style: tire_warmers = None, carcass temps = None
        let ctx = FitContext {
            cars,
            compounds: vec![med.clone()],
            tire_warmers: None,
            air_temp_c: Some(25.0),
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let d0 = cal.fitted_deficit_c(&med);
        let stint_s = cal.warmup_stint_s(MEAN_DRAW, &[d0; 4], &[false; 4], 4, &[0.25; 4], 95.0);
        assert!(
            stint_s.is_finite() && stint_s > 3.0,
            "residual fallback should infer meaningful warmup loss (> 3 s), got {stint_s:.2} s (d0={d0:.1})"
        );
    }

    #[test]
    fn wet_tyre_warmup_uses_wet_operating_window_not_dry() {
        let hard = Compound::from_name("Hard");
        let wet = Compound::from_name("Wet");
        let ctx = FitContext {
            compounds: vec![hard, wet.clone()],
            tire_warmers: Some(false),
            air_temp_c: Some(25.0),
            ..fit_ctx()
        };
        let cal = fit(&LapPool::new(), &ctx);
        // Wet t_ss=52 C, rack=25 C -> d0=27 C; wet window = 0.25*52 = 13 C -> eff = 14 C
        // (dry window would be 22.5 C -> only 4.5 C, undercounting by > 60%).
        let d0_wet = cal.fitted_deficit_c(&wet);
        assert!((d0_wet - 27.0).abs() < 1e-6, "got {d0_wet}");
        let pen_wet = cal.warmup_log_penalty(MEAN_DRAW, &[d0_wet; 4], &[true; 4], true);
        let pen_as_dry = cal.warmup_log_penalty(MEAN_DRAW, &[d0_wet; 4], &[false; 4], true);
        assert!(
            pen_wet > pen_as_dry * 2.5,
            "wet warmup penalty ({pen_wet:.5}) must use wet window, not dry ({pen_as_dry:.5})"
        );
        let stint_wet = cal.warmup_stint_s(MEAN_DRAW, &[d0_wet; 4], &[true; 4], 6, &[0.25; 4], 100.0);
        let stint_as_dry =
            cal.warmup_stint_s(MEAN_DRAW, &[d0_wet; 4], &[false; 4], 6, &[0.25; 4], 100.0);
        assert!(
            stint_wet > stint_as_dry * 2.5,
            "wet stint warmup ({stint_wet:.2} s) must use wet window, not dry ({stint_as_dry:.2} s)"
        );
    }

    #[test]
    fn lane_loss_subtracts_outlap_warmup_and_excludes_cold_reference_laps() {
        let mut pool = LapPool::new();
        let hard = Compound::from_name("Hard");
        // True pit-lane transit loss = 25.0 s; clean steady-state lap = 95.0 s;
        // Stop 1 (fuel-only, lap 10): stationary 15 s, in+out = 230 s -> 230 - 190 - 15 = 25.0 s.
        // Stop 2 (4 cold tyres, lap 20): stationary 30 s, out-lap warmup = +5.0 s, L22 = +3.5 s, L23 = +2.0 s.
        // Without subtracting warmup & excluding cold refs, Stop 2 reads ~30 s and biases lane_loss up.
        for l in 5..=26_i64 {
            let (pit, time_s) = match l {
                10 => (true, 115.0),       // in-lap
                11 => (true, 115.0),       // out-lap (fuel-only: 115+115 - 190 - 15 = 25)
                20 => (true, 122.0),       // in-lap
                21 => (true, 128.0),       // out-lap (4 cold tyres: 122+128 - 190 - 30 = 30 -> 25 + 5 warmup)
                22 => (false, 98.5),       // cold flying lap (+3.5 s)
                23 => (false, 97.0),       // warming lap (+2.0 s)
                _ => (false, 95.0),
            };
            let carcass = match l {
                21 => 27.0,
                22 => 46.0,
                23 => 60.0,
                _ => 92.0,
            };
            pool.push_lap(LapRow {
                is_player: true,
                pit,
                time_s: Some(time_s),
                front_compound: Some(hard.clone()),
                rear_compound: Some(hard.clone()),
                fuel_start_l: Some(50.0),
                fuel_used_l: Some(2.5),
                wheel_carcass_c: [Some(carcass); 4],
                wheel_optimal_c: [Some(92.0); 4],
                ..lap(1, l)
            });
        }
        pool.push_stop(PitStopRecord {
            is_player: true,
            corners_changed: Some([false; 4]),
            fuel_added_l: Some(30.0),
            ..stop(1, 10, 15.0, "Hard", "Hard")
        });
        pool.push_stop(PitStopRecord {
            is_player: true,
            corners_changed: Some([true; 4]),
            fuel_added_l: Some(30.0),
            ..stop(1, 20, 30.0, "Hard", "Hard")
        });
        let ctx = FitContext {
            cars: vec![CarNow { laps_completed: 26, ..us() }],
            compounds: vec![hard.clone()],
            tire_warmers: Some(false),
            air_temp_c: Some(27.0),
            ..fit_ctx()
        };
        let corners = pool.fit_corners(&ctx);
        let warmup = pool.fit_warmup(&ctx, fixture_priors());
        let d0_eff = warmup.cold_grip_deficit_c(warmup.d0_dry_c, false).max(1.0);
        let g = 5.0 / (95.0 * d0_eff);
        let loss_fuel = pool
            .weekend
            .lane_loss_net(
                &pool.weekend.stops[&(race(), 1, 10)],
                &corners,
                &warmup,
                g,
            )
            .expect("fuel-only lane loss");
        let loss_tyres = pool
            .weekend
            .lane_loss_net(
                &pool.weekend.stops[&(race(), 1, 20)],
                &corners,
                &warmup,
                g,
            )
            .expect("4-tyre lane loss");
        assert!(
            (loss_fuel - 25.0).abs() < 0.2,
            "fuel-only lane loss {loss_fuel:.2} should be ~25.0 s"
        );
        assert!(
            (loss_tyres - 25.0).abs() < 0.5,
            "4-tyre net lane loss {loss_tyres:.2} should subtract out-lap warmup and match ~25.0 s"
        );
    }

    #[test]
    fn silent_lico_and_short_shift_excluded_from_push_fit_use_and_damage_residual() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        // 5 clean push laps at 3.50% VE/lap, 90.0 s.
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.0),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(100.0 - 3.5 * (l - 2) as f64),
                energy_used_pct: Some(3.50),
                ..lap(1, l)
            });
        }
        // 3 silent LiCo laps (fuel_saving_active = false, observed_coast_save_pct = Some(4.0))
        // burning 3.36%/lap and 0.4 s slower.
        for l in 7..=9_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.4),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(80.0 - 3.36 * (l - 7) as f64),
                energy_used_pct: Some(3.36),
                observed_coast_save_pct: Some(4.0),
                fuel_saving_active: false,
                ..lap(1, l)
            });
        }
        // 2 short-shift laps burning 3.38%/lap and 0.5 s slower.
        for l in 10..=11_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.5),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(68.0 - 3.38 * (l - 10) as f64),
                energy_used_pct: Some(3.38),
                observed_short_shift: true,
                fuel_saving_active: false,
                ..lap(1, l)
            });
        }
        let ctx = FitContext {
            class: "Hypercar".into(),
            cars: vec![CarNow {
                class: "Hypercar".into(),
                laps_completed: 11,
                energy_left_pct: Some(60.0),
                ..us()
            }],
            compounds: vec![med.clone()],
            live_damage: Some(LiveDamageInput {
                has_bodywork_damage: true,
                body_severity: 1,
                parts_detached: false,
                ignore_pace_loss: false,
                since_lap: 6,
                changed_lap: 6,
                clean_sector_s: vec![30.0, 30.0, 30.0],
                current_sector_s: vec![],
                impact_into_lap_s: None,
            }),
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let burn = cal.our_mean_use_per_lap(&med, 0.0);
        assert!(
            (burn - 3.50).abs() < 0.03,
            "silent saving & short-shift laps must not bias push burn {burn:.4} away from 3.50"
        );
        assert_eq!(
            cal.damage_residual_s, 0.0,
            "silent saving & short-shift laps must not be read as aero damage"
        );
    }

    #[test]
    fn unheeded_saving_lap_counts_as_push_and_skips_eta_update() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        // 3 push laps at 3.50%/lap, 90.0 s.
        for l in 2..=4_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.0),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(95.0 - 3.5 * (l - 2) as f64),
                energy_used_pct: Some(3.50),
                ..lap(1, l)
            });
        }
        // 3 unheeded saving laps: Bono asked to save (`fuel_saving_active = true`),
        // driver actually pushed (`observed_coast_save_pct = Some(0.2)`), burning 3.80%/lap.
        for l in 5..=7_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.6),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(80.0 - 3.8 * (l - 5) as f64),
                energy_used_pct: Some(3.80),
                observed_coast_save_pct: Some(0.2),
                observed_short_shift: false,
                fuel_saving_active: true,
                ..lap(1, l)
            });
        }
        let ctx = FitContext {
            class: "Hypercar".into(),
            cars: vec![CarNow {
                class: "Hypercar".into(),
                laps_completed: 7,
                energy_left_pct: Some(68.0),
                ..us()
            }],
            compounds: vec![med.clone()],
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let burn = cal.our_mean_use_per_lap(&med, 0.0);
        assert!(
            burn > 3.60,
            "unheeded saving laps must count as push laps in fit_use (got {burn:.4})"
        );
        assert!(
            (cal.eta_mean - 0.5).abs() < 1e-9 && (cal.eta_sd - 0.3).abs() < 1e-9,
            "unheeded saving laps must leave eta at prior 0.5 +- 0.3 (got {} +- {})",
            cal.eta_mean,
            cal.eta_sd
        );

        // Now add a genuinely clean 4.0% coasting lap with ideal brake-shift pace loss (+0.16 s):
        // eta must move upward and its SD must narrow.
        pool.push_lap(LapRow {
            is_player: true,
            class: "Hypercar".into(),
            time_s: Some(90.16),
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            energy_start_pct: Some(68.0),
            energy_used_pct: Some(3.36),
            observed_coast_save_pct: Some(4.0),
            observed_short_shift: false,
            fuel_saving_active: true,
            ..lap(1, 8)
        });
        let cal_after = fit(&pool, &ctx);
        assert!(
            cal_after.eta_mean > 0.52 && cal_after.eta_sd < 0.3,
            "clean LiCo lap must update eta above prior (got {} +- {})",
            cal_after.eta_mean,
            cal_after.eta_sd
        );
    }

    #[test]
    fn lap1_saving_with_zero_push_laps_reconstructs_low_weight_push_burn() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        // 0 push laps and no game_use_per_lap: 2 saving laps from Lap 1 with 5.0% coasting.
        for l in 1..=2_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(91.0),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(100.0 - 3.32 * (l - 1) as f64),
                energy_used_pct: Some(3.32),
                observed_coast_save_pct: Some(5.0),
                fuel_saving_active: true,
                ..lap(1, l)
            });
        }
        let ctx = FitContext {
            class: "Hypercar".into(),
            cars: vec![CarNow {
                class: "Hypercar".into(),
                laps_completed: 2,
                energy_left_pct: Some(93.36),
                ..us()
            }],
            compounds: vec![med.clone()],
            game_use_per_lap: None,
            live_damage: Some(LiveDamageInput {
                has_bodywork_damage: true,
                body_severity: 1,
                parts_detached: false,
                ignore_pace_loss: false,
                since_lap: 1,
                changed_lap: 1,
                clean_sector_s: vec![30.0, 30.0, 30.0],
                current_sector_s: vec![],
                impact_into_lap_s: None,
            }),
            ..fit_ctx()
        };
        let cal = fit(&pool, &ctx);
        let burn = cal.our_mean_use_per_lap(&med, 0.0);
        // Reconstructed push burn = 3.32 / (1 - 0.05) = 3.4947% (not 3.32% and not 4.0% GUESSED_LAPS_PER_TANK).
        assert!(
            (burn - 3.4947).abs() < 0.06,
            "Lap-1 saving must reconstruct push burn ~3.49%, got {burn:.4}"
        );
        assert_eq!(
            cal.damage_residual_s, 0.0,
            "Lap-1 saving must keep damage_residual_s at 0.0"
        );
    }

    #[test]
    fn eta_shrinkage_ignores_traffic_and_short_shift_laps() {
        let mut pool = LapPool::new();
        let med = Compound::from_name("Medium");
        // Establish clean push pace at 90.0 s.
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.0),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(100.0 - 3.5 * (l - 2) as f64),
                energy_used_pct: Some(3.50),
                ..lap(1, l)
            });
        }
        // Contaminated saving laps that MUST be ignored by eta shrinkage:
        // Lap 7: held_up in traffic
        pool.push_lap(LapRow {
            is_player: true,
            class: "Hypercar".into(),
            time_s: Some(92.0),
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            energy_start_pct: Some(80.0),
            energy_used_pct: Some(3.36),
            observed_coast_save_pct: Some(4.0),
            held_up: true,
            fuel_saving_active: true,
            ..lap(1, 7)
        });
        // Lap 8: same_class_close (slipstream/battle)
        pool.push_lap(LapRow {
            is_player: true,
            class: "Hypercar".into(),
            time_s: Some(89.8),
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            energy_start_pct: Some(76.6),
            energy_used_pct: Some(3.36),
            observed_coast_save_pct: Some(4.0),
            same_class_close: true,
            fuel_saving_active: true,
            ..lap(1, 8)
        });
        // Lap 9: observed_short_shift
        pool.push_lap(LapRow {
            is_player: true,
            class: "Hypercar".into(),
            time_s: Some(91.5),
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            energy_start_pct: Some(73.2),
            energy_used_pct: Some(3.36),
            observed_coast_save_pct: Some(4.0),
            observed_short_shift: true,
            fuel_saving_active: true,
            ..lap(1, 9)
        });
        // Lap 10: below 1.5% coast threshold (1.2%)
        pool.push_lap(LapRow {
            is_player: true,
            class: "Hypercar".into(),
            time_s: Some(90.5),
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            energy_start_pct: Some(69.8),
            energy_used_pct: Some(3.45),
            observed_coast_save_pct: Some(1.2),
            fuel_saving_active: true,
            ..lap(1, 10)
        });
        let ctx = FitContext {
            class: "Hypercar".into(),
            cars: vec![CarNow {
                class: "Hypercar".into(),
                laps_completed: 10,
                energy_left_pct: Some(66.0),
                ..us()
            }],
            compounds: vec![med.clone()],
            ..fit_ctx()
        };
        let cal_ignored = fit(&pool, &ctx);
        assert!(
            (cal_ignored.eta_mean - 0.5).abs() < 1e-9 && (cal_ignored.eta_sd - 0.3).abs() < 1e-9,
            "traffic, same_class_close, short-shift, and <1.5% coast laps must not move eta (got {} +- {})",
            cal_ignored.eta_mean,
            cal_ignored.eta_sd
        );

        // Now add 3 clean fixed-board LiCo laps (+0.64 s at 4.0% save -> eta ~ 0.0).
        for l in 11..=13_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                class: "Hypercar".into(),
                time_s: Some(90.64),
                front_compound: Some(med.clone()),
                rear_compound: Some(med.clone()),
                energy_start_pct: Some(66.0 - 3.36 * (l - 11) as f64),
                energy_used_pct: Some(3.36),
                observed_coast_save_pct: Some(4.0),
                observed_short_shift: false,
                fuel_saving_active: true,
                ..lap(1, l)
            });
        }
        let cal_shrunk = fit(&pool, &ctx);
        assert!(
            cal_shrunk.eta_mean < 0.42 && cal_shrunk.eta_sd < 0.28,
            "clean fixed-board LiCo laps must shrink eta downward (got {} +- {})",
            cal_shrunk.eta_mean,
            cal_shrunk.eta_sd
        );
    }

    #[test]
    fn estimate_pit_costs_decouples_cross_class_prior_from_obs_sd() {
        let mut pool = LapPool::new();
        let empty = pool.estimate_pit_costs("Imola", "LMP2", false, None, ShippedPriors::shipped());
        assert!(
            empty.tyre_change_sd_s > 4.0,
            "uncalibrated tyre_change_sd_s should reflect cross-class uncertainty (> 4.0 s), got {}",
            empty.tyre_change_sd_s
        );
        assert!(
            empty.refuel_rate_sd_l_per_s > 0.20,
            "uncalibrated refuel_rate_sd_l_per_s should reflect cross-class uncertainty (> 0.20 L/s), got {}",
            empty.refuel_rate_sd_l_per_s
        );

        // Two fuel-only stops at ~1.705 L/s should pull refuel_rate close to 1.71 L/s and tighten pred_sd.
        pool.push_stop(PitStopRecord {
            is_player: true,
            fuel_added_l: Some(68.0),
            corners_changed: Some([false; 4]),
            ..stop(1, 28, 40.0, "Medium", "Medium")
        });
        pool.push_stop(PitStopRecord {
            is_player: true,
            fuel_added_l: Some(68.4),
            corners_changed: Some([false; 4]),
            ..stop(1, 56, 40.0, "Medium", "Medium")
        });
        let learned =
            pool.estimate_pit_costs("Imola", "LMP2", false, None, ShippedPriors::shipped());
        assert!(
            (1.69..=1.73).contains(&learned.refuel_rate_l_per_s),
            "2 fuel-only stops at 1.705 L/s should pull refuel_rate to ~1.71, got {}",
            learned.refuel_rate_l_per_s
        );
        assert!(
            learned.refuel_rate_sd_l_per_s < 0.12,
            "predictive SD should tighten below 0.12 L/s after 2 stops, got {}",
            learned.refuel_rate_sd_l_per_s
        );
    }

    #[test]
    fn fill_two_component_mixture_distinguishes_full_tyres_fuel_only_and_splash() {
        let costs = PitCosts {
            lane_loss_s: 32.0,
            lane_loss_sd_s: 2.0,
            lane_loss_same_class_stops: 2,
            refuel_rate_l_per_s: 1.71,
            refuel_rate_sd_l_per_s: 0.083,
            energy_rate_pct_per_s: 2.5,
            tyre_change_s: 18.5,
            tyre_change_sd_s: 4.68,
            tyres_after_fuel: true,
            repair_s_per_severity: 10.0,
            min_stop_s: None,
        };
        let p_changed = |stationary: f64, before: f64| {
            let f_keep = fill(stationary, before, 75.0, false, &costs);
            let f_chg = fill(stationary, before, 75.0, true, &costs);
            let top = f_keep.log_likelihood.max(f_chg.log_likelihood);
            let wk = (f_keep.log_likelihood - top).exp();
            let wc = (f_chg.log_likelihood - top).exp();
            (wc / (wk + wc), f_keep, f_chg)
        };

        // Full-tank fuel-only (Owens 43.0 s)
        let (p_owens, _, _) = p_changed(43.0, 2.0);
        assert!(
            p_owens < 0.20,
            "43.0 s full fuel-only stop should favor kept tyres (p_changed < 0.20), got {p_owens}"
        );

        // Full-tank 4-tyres (Rabin 56.5 s): changed fill credits ~full tank (>= 71 L)
        let (_, _, f_rabin_chg) = p_changed(56.5, 2.0);
        assert!(
            f_rabin_chg.added >= 71.0,
            "56.5 s full+tyres stop should credit >= 71 L added, got {}",
            f_rabin_chg.added
        );

        // Mid-range fuel-only (Findu 38.8 s, ~66 L room)
        let (p_findu, _, _) = p_changed(38.8, 8.0);
        assert!(
            p_findu < 0.35,
            "38.8 s fuel-only stop with 67 L room should favor kept tyres (< 0.35), got {p_findu}"
        );

        // Late short splash (10.0 s, 25 L room)
        let (p_splash, f_splash, _) = p_changed(10.0, 50.0);
        assert!(
            p_splash < 0.05,
            "10.0 s short splash should strongly reject tyre change (< 0.05), got {p_splash}"
        );
        assert!(
            (f_splash.added - 17.1).abs() < 2.0,
            "10.0 s short splash should credit ~17.1 L, got {}",
            f_splash.added
        );
    }

    #[test]
    fn fill_handles_extreme_long_stop_and_zero_room_without_nan() {
        let costs = PitCosts {
            lane_loss_s: 32.0,
            lane_loss_sd_s: 2.0,
            lane_loss_same_class_stops: 1,
            refuel_rate_l_per_s: 1.71,
            refuel_rate_sd_l_per_s: 0.083,
            energy_rate_pct_per_s: 2.5,
            tyre_change_s: 18.5,
            tyre_change_sd_s: 4.68,
            tyres_after_fuel: true,
            repair_s_per_severity: 10.0,
            min_stop_s: None,
        };
        for changed in [false, true] {
            let long = fill(187.9, 5.0, 75.0, changed, &costs);
            assert!(
                long.log_likelihood.is_finite() && long.added.is_finite() && long.var.is_finite(),
                "187.9 s extreme stop (changed={changed}) must stay finite: added={} ll={} var={}",
                long.added, long.log_likelihood, long.var
            );
            assert!(
                (long.added - 70.0).abs() < 1e-6,
                "187.9 s extreme stop must fill room=70 L, got {}",
                long.added
            );
            let full = fill(18.5, 75.0, 75.0, changed, &costs);
            assert!(
                full.log_likelihood.is_finite() && full.added == 0.0 && full.var == 0.0,
                "zero-room stop (changed={changed}) must stay finite with 0 added: added={} ll={} var={}",
                full.added, full.log_likelihood, full.var
            );
        }
        // Extreme long stop with tyres_after_fuel should still distinguish changed=true over false
        // because 187.9 - 18.5 is closer to room than 187.9.
        let long_keep = fill(187.9, 5.0, 75.0, false, &costs);
        let long_chg = fill(187.9, 5.0, 75.0, true, &costs);
        assert!(
            long_chg.log_likelihood > long_keep.log_likelihood,
            "extreme long stop should preserve relative likelihood ordering"
        );
    }

    #[test]
    fn hidden_fuel_post_repair_prior_weights_full_tank_for_long_repair_and_keeps_low_confidence() {
        let costs = PitCosts {
            lane_loss_s: 32.0,
            lane_loss_sd_s: 2.0,
            lane_loss_same_class_stops: 1,
            refuel_rate_l_per_s: 1.71,
            refuel_rate_sd_l_per_s: 0.083,
            energy_rate_pct_per_s: 2.5,
            tyre_change_s: 18.5,
            tyre_change_sd_s: 4.68,
            tyres_after_fuel: true,
            repair_s_per_severity: 10.0,
            min_stop_s: None,
        };
        let long_repair = PitStopRecord {
            repaired: Some(true),
            ..stop(7, 29, 70.2, "Medium", "Medium")
        };
        let hf_long = hidden_fuel(
            &[&long_repair],
            0,
            29,
            75.0,
            Estimate { mean: 75.0, sd: 18.75 },
            Estimate { mean: 2.60, sd: 0.10 },
            &costs,
        );
        assert!(
            hf_long.from_unknown,
            "long repair stop must keep low_confidence / from_unknown = true"
        );
        assert!(
            hf_long.fuel.now.mean >= 0.70 * 75.0,
            "70.2 s repair stop should weight post-stop fuel toward full tank (>= 52.5 L), got {}",
            hf_long.fuel.now.mean
        );

        let brief_repair = PitStopRecord {
            repaired: Some(true),
            ..stop(7, 29, 12.0, "Medium", "Medium")
        };
        let hf_brief = hidden_fuel(
            &[&brief_repair],
            0,
            29,
            75.0,
            Estimate { mean: 75.0, sd: 18.75 },
            Estimate { mean: 2.60, sd: 0.10 },
            &costs,
        );
        assert!(
            (hf_brief.fuel.now.mean - 37.5).abs() < 4.0,
            "brief <20 s repair should keep uniform [0, cap] prior (~37.5 L), got {}",
            hf_brief.fuel.now.mean
        );
    }

    #[test]
    fn fill_is_smooth_at_room_zero_and_above_8_sd_without_tail_inversion() {
        let costs = PitCosts {
            lane_loss_s: 32.0,
            lane_loss_sd_s: 2.0,
            lane_loss_same_class_stops: 1,
            refuel_rate_l_per_s: 1.71,
            refuel_rate_sd_l_per_s: 0.083,
            energy_rate_pct_per_s: 2.5,
            tyre_change_s: 18.5,
            tyre_change_sd_s: 4.68,
            tyres_after_fuel: true,
            repair_s_per_severity: 10.0,
            min_stop_s: None,
        };
        // 1. Continuity across room = 0.0 -> 0.002 both near added_obs ~= 0 (tyre-only stop)
        // and far in the tail (no scale mismatch or ln(0.65) jump).
        let t0 = fill(18.5, 75.0, 75.0, true, &costs);
        let t_eps = fill(18.5, 74.998, 75.0, true, &costs);
        assert!(
            (t0.log_likelihood - t_eps.log_likelihood).abs() < 0.05,
            "room -> 0+ at added_obs ~= 0 must be continuous: room=0 ll={} vs room=0.002 ll={}",
            t0.log_likelihood,
            t_eps.log_likelihood
        );
        let f0 = fill(20.0, 75.0, 75.0, false, &costs);
        let f_eps = fill(20.0, 74.998, 75.0, false, &costs);
        assert!(
            (f0.log_likelihood - f_eps.log_likelihood).abs() < 0.05,
            "room -> 0+ in tail must be continuous: room=0 ll={} vs room=0.002 ll={}",
            f0.log_likelihood,
            f_eps.log_likelihood
        );

        // 2. No discontinuity cliff across added_obs ~= room + 8*sd on a 115 s stop
        let f_b0 = fill(115.0, 0.0, 75.0, true, &costs);
        let f_b2 = fill(115.0, 2.0, 75.0, true, &costs);
        assert!(
            (f_b0.log_likelihood - f_b2.log_likelihood).abs() < 1.0,
            "must have no 8*sd cliff between before=0 ({}) and before=2 ({})",
            f_b0.log_likelihood,
            f_b2.log_likelihood
        );

        // 3. Rabin 56.5 s stop under changed=false (z ~= 5.04): full fill must beat partial
        // (p_full_post near 1.0, added near room) and changed=true must decisively beat changed=false.
        let rabin_chg = fill(56.5, 2.0, 75.0, true, &costs);
        let rabin_keep = fill(56.5, 2.0, 75.0, false, &costs);
        assert!(
            rabin_keep.added > 72.0,
            "stop longer than full tank must keep added near room (73 L), got {}",
            rabin_keep.added
        );
        assert!(
            rabin_chg.log_likelihood - rabin_keep.log_likelihood > 10.0,
            "changed=true ({}) must strongly beat changed=false ({}) on 56.5 s stop",
            rabin_chg.log_likelihood,
            rabin_keep.log_likelihood
        );
    }

    #[test]
    fn hidden_fuel_unrepaired_long_stop_does_not_bias_burn_high() {
        let costs = PitCosts {
            lane_loss_s: 32.0,
            lane_loss_sd_s: 2.0,
            lane_loss_same_class_stops: 1,
            refuel_rate_l_per_s: 1.71,
            refuel_rate_sd_l_per_s: 0.083,
            energy_rate_pct_per_s: 2.5,
            tyre_change_s: 18.5,
            tyre_change_sd_s: 4.68,
            tyres_after_fuel: true,
            repair_s_per_severity: 10.0,
            min_stop_s: None,
        };
        for stationary_s in [115.0, 150.0, 187.9] {
            let long_stop = stop(7, 27, stationary_s, "Medium", "Medium");
            let hf = hidden_fuel(
                &[&long_stop],
                0,
                27,
                75.0,
                Estimate { mean: 75.0, sd: 1.0 },
                Estimate { mean: 2.50, sd: 0.10 },
                &costs,
            );
            assert!(
                hf.fuel.burn_per_lap.mean < 2.56,
                "unrepaired {stationary_s} s stop must not pull burn high (got {:.3} L/lap vs 2.50 prior)",
                hf.fuel.burn_per_lap.mean
            );
        }
    }
}
