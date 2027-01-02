//! Stage 2's simulator: the state a simulated race carries, the forecast look-ahead every car
//! shares on a lap, the rivals' score-and-react stops, our default policy after the root move,
//! and the full field run lap by lap in track order, with passing, from a root move on a race's
//! seed.

use std::sync::Arc;

use super::{
    ActiveSave, Compound, CornerTyre, DEFAULT_SAVE_CUSHION_LAPS, FuelTarget, Move,
    PitServiceChoice, StintFuelPlan, TyreFit, TyreInventory, USED_TREAD_MATCH_PCT,
    calibration::{
        DRAWS, FittedCalibration, LapConditions, PitCosts, RivalStartingState, SetConditions,
        WEAR_FLOOR_PCT, hats,
    },
    math::{KeyedRng, RngPurpose, sigmoid},
    orders::{self, CompoundOrder, DriverStrategyOrders, StintFuelTarget, StopLapOrder},
    priors::{KNOT_COUNT, KNOTS, StopModelParams, StopModelPrior},
};
use crate::engineer::{
    tool::derived::fuel_save::FuelSaveProfile,
    weather::{
        Fitted as WeatherFitted, Forecast,
        scenario::{Scenario, WeatherState, advance, normal, start_scenario},
    },
};

/// The look-ahead's continuation draws of the weather
const LOOKAHEAD_DRAWS: usize = 8;
/// Laps ahead the look-ahead draws the weather for at least; later laps keep the last one's
/// wetness. Each lap is one step of `advance` per draw (its first half a lap), so `8 × 30` steps a
/// simulated lap
const LOOKAHEAD_LAPS: usize = 30;
/// The most laps ahead it draws, when a full tank lasts longer than [`LOOKAHEAD_LAPS`]: `8 × 100`
/// steps at most
const MAX_LOOKAHEAD_LAPS: usize = 100;
/// The most laps to the flag the look-ahead covers, a guard against a malformed lap count: a longer
/// race is read as this long
const MAX_LAPS_AHEAD: usize = 1000;
/// Fuel or energy a car keeps in hand, in laps: it doesn't start a lap with less than the lap's
/// burn and this, so below 1.05 laps it must stop (see [`laps_of`])
pub(crate) const FUEL_MARGIN_LAPS: f64 = 0.05;
/// Whole laps a [`FuelTarget::ToFlag`] stop fills for past the flag when the tank holds them, as
/// the real stop does (`derived.rs`, `TO_FINISH_MARGIN_LAPS`). What a car needs to run on is still
/// only [`FUEL_MARGIN_LAPS`]
const TO_FLAG_FILL_MARGIN_LAPS: usize = 1;
/// Fractional pace margin reserved by a [`FuelTarget::ToFlag`] stop in a timed race while the
/// clock is running: covers faster-than-mean leader pace and lap-time noise near an integer lap
/// boundary so a fill to the flag doesn't come up a lap short for a late splash-and-dash
const TIMED_TO_FLAG_PACE_MARGIN: f64 = 0.02;
/// Slack (laps) on the fuel a load lasts, so a fill for `n` laps lasts `n` whatever the rounding
const FUEL_ROUNDING_LAPS: f64 = 1e-9;
/// The stop model reads `ln` of at least this many laps of fuel
const MIN_LOG_FUEL_LAPS: f64 = 0.1;
/// Laps of fuel when the burn is 0 or not a number: as good as endless
const ENDLESS_LAPS: f64 = 1e6;
/// Δ's bound (s), so an impossible option stays a number
const MAX_GAIN_S: f64 = 1e4;
/// Minimum Δ (s) for `DefaultPolicy` to take an optional early stop, preventing floating-point
/// ties (e.g. when fuel-weight penalty is 0) from triggering premature stops
const DEFAULT_POLICY_MIN_GAIN_S: f64 = 0.5;
/// The most leader laps one simulated race runs: a guard against a race length that isn't a
/// number or never ends, past a 24-hour race's laps. A race that reaches it isn't finished
/// (see [`RaceOutcome::reached_flag`])
pub(crate) const MAX_SIM_LAPS: usize = 600;
/// Hard ceiling on chronological wave passes per simulated race so sync and deferred-pit passes
/// cannot cut a long endurance race short while still guaranteeing termination on degenerate inputs
const MAX_SIM_PASSES: usize = MAX_SIM_LAPS * 4;
/// The leader's lap is at most this many reference laps (the class's fastest clear lap, fresh and
/// empty; see [`Simulator`]), so the look-ahead covers this share more laps of a timed race than
/// the clock counts over the reference lap at the root, and drops a lap of its horizon every this
/// many steps of the weather grid...
const HORIZON_SHARE: f64 = 1.25;
/// ...and covers this many more
const HORIZON_EXTRA_LAPS: usize = 2;
/// The weather grid's last step, which later times read: a guard against laps that never end
const MAX_GRID_STEPS: usize = 2 * MAX_SIM_LAPS;
/// Δ scores every this many laps of staying out, besides the stays where something changes (see
/// [`StopOptions::scores`])
const STAY_GRID_LAPS: usize = 4;
/// A rival's drawn burn is held at this share of its estimate or more
const MIN_BURN_SHARE: f64 = 0.5;
/// A drawn standard normal is held within this many spreads, so a rival's hidden fuel and burn
/// and the lane loss stay physical
const MAX_DRAW_SDS: f64 = 3.0;
/// Per-lap relative burn execution noise SD (0.5%) applied to our car while actively saving fuel,
/// so Monte Carlo `p_dry` prices execution variance alongside `η` and timed-race leader spread.
const SAVE_EXEC_BURN_SD: f64 = 0.005;

/// How long the race runs
#[derive(Clone, Debug, PartialEq)]
pub enum RaceLength {
    /// The leader finishes the lap it's on when the clock runs out, and one more when `extra_lap`.
    /// `time_left_s` is on the clock as the class leader crosses the line at the end of the
    /// root lap; one that isn't above 0 ran out on that lap
    Timed { time_left_s: f64, extra_lap: bool },
    /// The leader finishes after this many laps
    Laps { total: u32 },
}

/// Maximum fraction of a clear lap that other-class traffic may add in one lap
const MAX_OTHER_CLASS_DELAY_SHARE: f64 = 0.15;
/// Fallback reference lap (s) when an other class has no finite positive reference lap yet
const FALLBACK_OTHER_STEP_S: f64 = 120.0;

/// Another active racing class simulated once per race inside [`Simulator`]'s [`RaceCache`],
/// coupled one-way into our class's traffic calculations
#[derive(Clone, Debug)]
pub struct OtherClassModel {
    pub class: String,
    pub root: RaceState,
    pub cal: Arc<FittedCalibration>,
    pub compounds: Vec<Compound>,
}

/// Deterministic negative RNG car-id derived from a class name, distinct from 0 and -1
fn class_seed(class: &str) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in class.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    -(2 + (h % (i64::MAX as u64 - 2)) as i64)
}

/// One car of our class in a simulated race
#[derive(Clone, Debug, PartialEq)]
pub struct CarSimState {
    pub vehicle_id: i64,
    pub is_us: bool,
    /// Per corner, FL FR RL RR. A rival's tread is `None`: LMU hides its wear
    pub tyres: [CornerTyre; 4],
    /// Fuel (L), or energy (%) in an energy class, at the end of the current lap
    pub fuel: f64,
    /// Fuel or energy used per lap
    pub burn_per_lap: f64,
    /// What a full tank holds (L), or 100 (%)
    pub tank: f64,
    /// Unrepaired heavy damage: the stop model's `damage`
    pub heavy_damage: bool,
    /// Detached body/aero parts (`car_state.parts_detached`): safety-critical stop override
    pub parts_detached: bool,
    /// Pace lost per lap to bodywork damage (s) until a repair: ours from the calibration, a
    /// rival's 0 (LMU doesn't show it)
    pub damage_residual_s: f64,
    /// How long repairing that damage takes at a stop (s)
    pub repair_s: f64,
    /// `pit_state == requested` at the root
    pub pit_requested: bool,
    /// Pitted at the end of the lap just run, for the stop model's `cover`
    pub pitted_this_lap: bool,
    /// Per corner, the compound the rules still want it moved off; all `None` when nothing is
    /// owed
    pub must_change_off: [Option<Compound>; 4],
    /// Since the start (s): always the last completed S/F crossing
    pub race_time_s: f64,
    /// When a pit exit lands past the current wave's `until_s` (or for an other-class car already
    /// in the pit lane at root), the race time (s) when its deferred out-lap leaves pit exit
    pub pending_outlap_s: Option<f64>,
    pub laps: u32,
    /// Active fuel/VE saving schedule & per-lap cost (`is_us` full schedules; rivals final-stint stretch).
    pub active_save: Option<ActiveSave>,
}

impl CarSimState {
    /// Time at which this car enters its next chronological wave (s): its deferred pit-exit time
    /// when one is pending, else its last S/F crossing time
    pub fn wave_time_s(&self) -> f64 {
        self.pending_outlap_s.unwrap_or(self.race_time_s)
    }

    /// Laps the fuel or energy left lasts at the current burn: none when the fuel isn't a number,
    /// endless when the burn is 0 or isn't a number
    pub fn fuel_laps(&self) -> f64 {
        if !self.fuel.is_finite() {
            return 0.0;
        }
        if !(self.burn_per_lap > 0.0 && self.burn_per_lap.is_finite()) {
            return ENDLESS_LAPS;
        }
        (self.fuel.max(0.0) / self.burn_per_lap).min(ENDLESS_LAPS)
    }

    /// The front-left tyre's compound: the set's, when it's matched
    pub fn compound(&self) -> &Compound {
        &self.tyres[0].compound
    }

    /// Still owes the rules a stop onto another compound
    pub fn owes(&self) -> bool {
        self.must_change_off.iter().any(Option::is_some)
    }
}

/// A simulated race between passes: each car as it crosses the line at the end of its current lap,
/// before any stop there. At the root that's the lap in progress, projected to its end; `laps`
/// counts it. A car behind the class leader that hasn't reached the line since the leader did is
/// a lap count short of it, though on its lap (see [`Simulator`])
#[derive(Clone, Debug, PartialEq)]
pub struct RaceState {
    pub length: RaceLength,
    /// The first and last laps a stop may end, when the rules set a pit window
    pub pit_window: Option<(u32, u32)>,
    /// At the root, the weather now, taken as at the first car's crossing of the line; later, as
    /// the leader crossed it
    pub weather: WeatherState,
    /// Every car of our class, us included
    pub cars: Vec<CarSimState>,
    /// Our tyres left for the weekend
    pub inventory: TyreInventory,
    /// At the root, per corner, the tread (%) of a used tyre our last stop fitted there; `None`
    /// for a new one, or a corner not changed since the start. Its laps then count from that
    /// stop, and the worker adds the laps the tread is worth (which only the fit knows)
    pub our_fitted_used_pct: [Option<f64>; 4],
}

impl RaceState {
    /// Whether a stop may end lap `lap`
    pub fn pit_window_open(&self, lap: u32) -> bool {
        self.pit_window
            .is_none_or(|(first, last)| (first..=last).contains(&lap))
    }

    /// Laps `car` runs to the flag after its line. The leader's: in a timed race, the clock left
    /// over `lap_s` a lap, at least one lap while there's time left, an estimate re-read every
    /// pass; 0 once the flag has fallen. A car that reaches the line before the leader runs one
    /// more
    pub fn laps_left(&self, car: &CarSimState, lap_s: f64) -> usize {
        self.leader_laps_left(lap_s) + usize::from(car.race_time_s < self.leader_time_s())
    }

    /// The leader's laps to the flag after its line
    fn leader_laps_left(&self, lap_s: f64) -> usize {
        match self.length {
            RaceLength::Laps { total } => total.saturating_sub(self.leader_laps()) as usize,
            RaceLength::Timed {
                time_left_s,
                extra_lap,
            } => {
                let extra = usize::from(extra_lap);
                if !clock_running(time_left_s) {
                    return extra;
                }
                let laps = (time_left_s / lap_s).ceil();
                let laps = if laps.is_finite() {
                    (laps as usize).clamp(1, MAX_SIM_LAPS)
                } else {
                    1
                };
                laps + extra
            }
        }
    }

    /// When the flag fell: as the first car completed the race's laps. `None` before it, or in a
    /// timed race whose clock is still running
    fn flag_s(&self) -> Option<f64> {
        let RaceLength::Laps { total } = self.length else {
            return None;
        };
        self.cars
            .iter()
            .filter(|car| car.laps >= total)
            .map(|car| car.race_time_s)
            .min_by(f64::total_cmp)
    }

    /// The cars whose `wave_time_s` is before this run the next pass, the rest waiting there:
    /// after the flag, those yet to reach it (plus any pending out-lap); before, any whose
    /// `wave_time_s` is before the leader's (preserving root S/F straddler sync), else a
    /// chronological wave up to `leader_s + step_s`
    fn until_s(&self, step_s: f64) -> f64 {
        if let Some(flag_s) = self.flag_s() {
            return flag_s;
        }
        let leader_s = self.leader().map_or(0.0, CarSimState::wave_time_s);
        if self.cars.iter().any(|car| car.wave_time_s() < leader_s) {
            return leader_s;
        }
        if step_s.is_finite() && step_s > 0.0 {
            leader_s + step_s
        } else {
            f64::INFINITY
        }
    }

    /// Every car has reached the flag and no car still has a deferred out-lap pending
    fn finished(&self) -> bool {
        self.flag_s().is_some_and(|flag_s| {
            !self
                .cars
                .iter()
                .any(|car| car.race_time_s < flag_s || car.pending_outlap_s.is_some())
        })
    }

    /// A timed race whose clock ran out on the leader's lap just finished becomes a race of that
    /// lap and the extra one, if any
    fn settle_flag(&mut self) {
        if let RaceLength::Timed {
            time_left_s,
            extra_lap,
        } = self.length
            && !clock_running(time_left_s)
        {
            self.length = RaceLength::Laps {
                total: self.leader_laps() + u32::from(extra_lap),
            };
        }
    }

    /// The class leader: the most laps, then the first to the line
    fn leader(&self) -> Option<&CarSimState> {
        self.cars
            .iter()
            .min_by(|a, b| (b.laps.cmp(&a.laps)).then(a.race_time_s.total_cmp(&b.race_time_s)))
    }

    fn leader_laps(&self) -> u32 {
        self.leader().map_or(0, |car| car.laps)
    }

    /// When the class leader crossed the line (s)
    fn leader_time_s(&self) -> f64 {
        self.leader().map_or(0.0, |car| car.race_time_s)
    }

    /// Laps to the flag the look-ahead covers at the root, the reference lap being `lap_s`: the
    /// leader's, one more for a car behind it across the line, and in a timed race
    /// [`HORIZON_SHARE`] more and [`HORIZON_EXTRA_LAPS`]
    fn horizon_laps(&self, lap_s: f64) -> usize {
        let laps = self.leader_laps_left(lap_s);
        let laps = match self.length {
            RaceLength::Laps { .. } => laps,
            RaceLength::Timed { .. } => {
                (laps as f64 * HORIZON_SHARE).ceil() as usize + HORIZON_EXTRA_LAPS
            }
        };
        (laps + 1).min(MAX_SIM_LAPS)
    }

    fn our_car(&self) -> Option<&CarSimState> {
        self.cars.iter().find(|car| car.is_us)
    }
}

/// The expected clear-road pace on each lap to the flag, by compound, that every car's stop
/// decision on one simulated lap reads. Two tables over the same weather draws: ours, and a class
/// car's for every rival (the class's level, without our own deviations). A rival's own level
/// barely moves a stop decision, which compares compounds, ages and loads. Nothing in it depends
/// on our move, so a race's look-ahead on a lap can be shared across root moves
#[derive(Clone, Debug)]
pub struct SharedLookahead {
    pub compounds: Vec<Compound>,
    /// Ours, by compound
    ours: Vec<PaceSums>,
    /// A class car's, by compound
    class: Vec<PaceSums>,
    /// The expected weight of each wetness knot ([`KNOTS`]) on each lap ahead to the
    /// horizon, a lap's wetness shared between the two knots around it as the fit's curves read
    /// it; later laps keep the last
    steps: Vec<[f64; KNOT_COUNT]>,
    /// The weather wasn't drawn: the track is dry with no rain chance left in the forecast (or
    /// there are no laps or no usable lap time to draw over), so every lap keeps today's wetness
    pub skipped_weather_draws: bool,
}

/// Running sums over the laps ahead, lap 0 being the one after this: entry `k` sums laps `0..k`.
/// Lap `k`'s expected time is `fresh + age·(laps on the set) + load·(fuel at its start)`, linear in
/// both (see [`PaceSums::stint_s`])
#[derive(Clone, Debug)]
struct PaceSums {
    fresh: Vec<f64>,
    age: Vec<f64>,
    /// Each lap's `age` times its index
    age_k: Vec<f64>,
    load: Vec<f64>,
    load_k: Vec<f64>,
}

impl SharedLookahead {
    /// The tables for `remaining_laps` to the flag. Unless the track is dry with no rain chance
    /// left in the forecast, it runs [`LOOKAHEAD_DRAWS`] continuations of `scenario::advance` from
    /// `state` under the race's `sc`, a lap of `lap_s` at a time, with `rng` (the race's
    /// look-ahead stream, so no car sees the race's true weather), reading each lap's wetness
    /// halfway round. They go [`LOOKAHEAD_LAPS`] ahead, or as far as `full_tank_laps` (the laps
    /// our full tank lasts) up to [`MAX_LOOKAHEAD_LAPS`], so the stint a stop now starts is
    /// covered. Each lap's pace is then the expected time over those wetness knots under
    /// parameter draw `draw_idx`, ours as `our_vehicle_id`. A compound list left empty reads the
    /// generic dry slick
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        cal: &FittedCalibration,
        draw_idx: usize,
        our_vehicle_id: i64,
        weather_model: &WeatherFitted,
        forecast: &Forecast,
        sc: &Scenario,
        state: &WeatherState,
        remaining_laps: usize,
        lap_s: f64,
        full_tank_laps: usize,
        compounds: &[Compound],
        rng: &mut impl rand::Rng,
    ) -> Self {
        let laps = remaining_laps.min(MAX_LAPS_AHEAD);
        let (steps, skipped) = Self::compute_steps(
            weather_model,
            forecast,
            sc,
            state,
            laps,
            lap_s,
            full_tank_laps,
            rng,
        );
        Self::from_steps(
            cal,
            draw_idx,
            Some(our_vehicle_id),
            state,
            laps,
            compounds,
            steps,
            skipped,
        )
    }

    /// Runs the [`LOOKAHEAD_DRAWS`] weather continuations from `state` at step `lap_s` (s),
    /// returning the mean wetness-knot weights per lap ahead and whether draws were skipped
    #[allow(clippy::too_many_arguments)]
    fn compute_steps(
        weather_model: &WeatherFitted,
        forecast: &Forecast,
        sc: &Scenario,
        state: &WeatherState,
        laps: usize,
        lap_s: f64,
        full_tank_laps: usize,
        rng: &mut impl rand::Rng,
    ) -> (Vec<[f64; KNOT_COUNT]>, bool) {
        let water = &weather_model.water;
        let skipped = laps == 0
            || !(lap_s > 0.0 && lap_s.is_finite())
            || (state.level == 0 && state.step == 0 && no_rain_from(forecast, state.t));
        let steps = if skipped {
            vec![hats(state.wetness(water))]
        } else {
            let horizon = full_tank_laps
                .clamp(LOOKAHEAD_LAPS, MAX_LOOKAHEAD_LAPS)
                .min(laps);
            let mut steps = vec![[0.0; KNOT_COUNT]; horizon];
            for _ in 0..LOOKAHEAD_DRAWS {
                let mut ahead = state.clone();
                advance(weather_model, forecast, sc, &mut ahead, lap_s / 2.0, rng);
                for (k, lap) in steps.iter_mut().enumerate() {
                    if k > 0 {
                        advance(weather_model, forecast, sc, &mut ahead, lap_s, rng);
                    }
                    let weights = hats(ahead.wetness(water));
                    for (sum, weight) in lap.iter_mut().zip(weights) {
                        *sum += weight / LOOKAHEAD_DRAWS as f64;
                    }
                }
            }
            steps
        };
        (steps, skipped)
    }

    /// Builds pace running-sum tables from precomputed wetness-knot `steps`. When
    /// `our_vehicle_id` is `None` (other-class rollouts), skips computing the unused `ours` table
    #[allow(clippy::too_many_arguments)]
    fn from_steps(
        cal: &FittedCalibration,
        draw_idx: usize,
        our_vehicle_id: Option<i64>,
        state: &WeatherState,
        laps: usize,
        compounds: &[Compound],
        steps: Vec<[f64; KNOT_COUNT]>,
        skipped_weather_draws: bool,
    ) -> Self {
        let compounds = if compounds.is_empty() {
            vec![Compound::from_name("")]
        } else {
            compounds.to_vec()
        };
        let age_unit = cal.tyre_wear_multiplier();
        let conditions = |compound, step: usize, tyre_age, load| LapConditions {
            compound,
            wetness: KNOTS[step],
            tyre_age,
            load,
            faster_passed_by: 0.0,
            slower_passed: 0.0,
            track_c: state.track_c,
        };
        let ours = match our_vehicle_id {
            Some(our_id) => compounds
                .iter()
                .map(|compound| {
                    pace_sums(&steps, laps, age_unit, |step, age, load| {
                        let lap = conditions(compound, step, age, load);
                        cal.lap_time_s(draw_idx, our_id, &lap)
                    })
                })
                .collect(),
            None => Vec::new(),
        };
        let class = compounds
            .iter()
            .map(|compound| {
                pace_sums(&steps, laps, age_unit, |step, age, load| {
                    cal.class_lap_time_s(draw_idx, &conditions(compound, step, age, load))
                })
            })
            .collect();
        Self {
            compounds,
            ours,
            class,
            steps,
            skipped_weather_draws,
        }
    }

    /// Laps to the flag the tables cover
    pub fn laps(&self) -> usize {
        self.class[0].fresh.len() - 1
    }

    /// Our expected clear-road time (s) on lap `k` ahead, on a fresh set of `compound` with no
    /// load; past the flag, the last lap's
    #[cfg(test)]
    pub fn lap_s(&self, compound: &Compound, k: usize) -> f64 {
        self.ours[self.index(compound)].fresh_lap_s(k)
    }

    /// Our table, or a class car's
    fn table(&self, us: bool) -> &[PaceSums] {
        if us { &self.ours } else { &self.class }
    }

    /// A compound's place in the table: by name in any case, else the first of its kind (wet or
    /// dry), else the first
    fn index(&self, compound: &Compound) -> usize {
        self.compounds
            .iter()
            .position(|c| same_name(c, compound))
            .or_else(|| self.compounds.iter().position(|c| c.wet == compound.wet))
            .unwrap_or(0)
    }

    /// The wetness knots' expected weights on lap `k` ahead
    fn steps_on(&self, k: usize) -> &[f64; KNOT_COUNT] {
        &self.steps[k.min(self.steps.len() - 1)]
    }
}

/// The running sums over `laps` for one car and compound, `lap(knot, tyre age, load)` giving its
/// lap time at a wetness knot. At each knot the laps reach: fresh and empty, and the slopes per
/// lap on the set (its age counted × `age_unit`, the tyre-wear multiplier) and per unit of load
fn pace_sums(
    steps: &[[f64; KNOT_COUNT]],
    laps: usize,
    age_unit: f64,
    lap: impl Fn(usize, f64, f64) -> f64,
) -> PaceSums {
    let mut by_step = [[0.0; 3]; KNOT_COUNT];
    for (step, values) in by_step.iter_mut().enumerate() {
        if steps.iter().any(|chances| chances[step] > 0.0) {
            let fresh = lap(step, 0.0, 0.0);
            *values = [
                fresh,
                lap(step, age_unit, 0.0) - fresh,
                lap(step, 0.0, 1.0) - fresh,
            ];
        }
    }
    let mut sums = PaceSums {
        fresh: vec![0.0],
        age: vec![0.0],
        age_k: vec![0.0],
        load: vec![0.0],
        load_k: vec![0.0],
    };
    for k in 0..laps {
        let chances = &steps[k.min(steps.len() - 1)];
        let [fresh, age, load]: [f64; 3] =
            std::array::from_fn(|i| (0..KNOT_COUNT).map(|step| chances[step] * by_step[step][i]).sum());
        let i = k as f64;
        for (sum, x) in [
            (&mut sums.fresh, fresh),
            (&mut sums.age, age),
            (&mut sums.age_k, age * i),
            (&mut sums.load, load),
            (&mut sums.load_k, load * i),
        ] {
            sum.push(sum[k] + x);
        }
    }
    sums
}

impl PaceSums {
    /// Lap `k`'s expected time on a fresh set with no load; past the flag, the last lap's
    fn fresh_lap_s(&self, k: usize) -> f64 {
        self.lap_term(&self.fresh, k)
    }

    /// Lap `k`'s time per lap on the set
    fn age_per_lap_s(&self, k: usize) -> f64 {
        self.lap_term(&self.age, k)
    }

    fn lap_term(&self, sum: &[f64], k: usize) -> f64 {
        let k = k.min(sum.len().saturating_sub(2));
        match (sum.get(k), sum.get(k + 1)) {
            (Some(before), Some(after)) => after - before,
            _ => 0.0,
        }
    }

    /// The expected time (s) of laps `from..to`, starting them `age` laps of grip age into the
    /// tyre, gaining `rate` a lap, with `load` aboard and burning `burn` a lap:
    /// `Σ fresh_k + age_k·(age + rate·(k − from)) + load_k·(load − burn·(k − from))`
    fn stint_s(&self, from: usize, to: usize, age: f64, rate: f64, load: f64, burn: f64) -> f64 {
        if to <= from {
            return 0.0;
        }
        let over = |sum: &[f64]| sum[to] - sum[from];
        let start = from as f64;
        over(&self.fresh)
            + (age - rate * start) * over(&self.age)
            + rate * over(&self.age_k)
            + (load + burn * start) * over(&self.load)
            - burn * over(&self.load_k)
    }
}

/// The same compound name, in any case; an empty name (a generic compound) matches none
pub(crate) fn same_name(a: &Compound, b: &Compound) -> bool {
    !a.name.is_empty() && a.name.eq_ignore_ascii_case(&b.name)
}

/// Whether no forecast stretch in force from `t` on has a chance of rain. Each point's stretch
/// ends halfway to the next, as `weather::rain` splits them; the rain's lead only looks later, so
/// these stretches cover it
fn no_rain_from(f: &Forecast, t: f64) -> bool {
    f.points.iter().enumerate().all(|(i, point)| {
        let ends = f.points.get(i + 1).map_or(f64::INFINITY, |next| {
            (point.fraction + next.fraction) / 2.0 * f.length_s
        });
        ends <= t || point.rain_chance <= 0.0
    })
}

/// What a car's stop decision at the end of one simulated lap reads
#[derive(Clone, Copy, Debug)]
pub struct LapContext<'a> {
    pub cal: &'a FittedCalibration,
    /// The race's parameter draw
    pub draw_idx: usize,
    /// The look-ahead at the car's line
    pub lookahead: &'a SharedLookahead,
    /// The car's laps to the flag after this one: a stop at the end of this lap serves this many
    pub remaining_laps: usize,
    /// The car's laps since the root: 0 on its root lap, whose decisions are the live ones
    pub lap_idx: usize,
    /// A stop may end this lap, by the car's own count
    pub pit_window_open: bool,
    /// Our tyres left: what our stops may fit (a rival's are unlimited)
    pub inventory: &'a TyreInventory,
    /// Pilot strategy orders (present only for our car)
    pub our_orders: Option<&'a DriverStrategyOrders>,
    /// Whether stint-scoped pilot orders (`stop_lap`, `compound_preference`) still apply on this lap
    pub stint_orders_active: bool,
    /// Optional multi-phase fuel range (laps) for our car when a multi-phase fuel schedule is active
    /// on the current stint, so `DefaultPolicy` does not prematurely pit during an opening push phase.
    pub our_fuel_laps: Option<usize>,
}

impl LapContext<'_> {
    /// Effective fuel margin clamped below `(tank / burn - 1.0)` so an oversized margin can never
    /// force a pit stop on a full tank.
    pub(crate) fn clamp_fuel_margin(raw: Option<f64>, tank: f64, burn: f64) -> f64 {
        let base = raw
            .filter(|m| m.is_finite() && *m >= 0.0)
            .unwrap_or(FUEL_MARGIN_LAPS);
        if tank.is_finite() && tank > 0.0 && burn.is_finite() && burn > 0.0 {
            base.min((tank / burn - 1.0).max(0.0))
        } else {
            base
        }
    }

    fn fuel_margin(&self, car: &CarSimState) -> f64 {
        if car.is_us {
            let raw = self.our_orders.and_then(|o| o.fuel_margin_laps);
            Self::clamp_fuel_margin(raw, car.tank, car.burn_per_lap)
        } else {
            FUEL_MARGIN_LAPS
        }
    }

    fn to_flag_margin(&self, is_us: bool) -> Option<f64> {
        if is_us {
            self.our_orders
                .and_then(|o| o.fuel_margin_laps)
                .filter(|m| m.is_finite() && *m >= 0.0)
        } else {
            None
        }
    }
}

/// A rival's stop at the end of this lap
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub struct RivalDecision {
    /// 0 to 1
    pub pit_chance: f64,
    /// What it does if it stops; `None` when it can't
    pub service: Option<PitServiceChoice>,
}

/// A class rival's chance of stopping at the end of this lap, by score-and-react (2.2.3). Hard
/// limits first: no stop at the flag; a stop requested at the root, a lap's fuel left, or a flat
/// or detached wheel forces one; a closed pit window keeps it out; a compound owed to the rules
/// forces a stop before the final lap. Then the fast skip: with fuel to the flag, with fresh
/// tyres of no compound worth a lane loss to the flag, nothing to cover, no heavy damage and no
/// compound owed, it stays out. Otherwise
/// `sigmoid(λ·Δ + φ·ln(laps of fuel) + κ·cover + δ·damage + b)`, with Δ as `StopOptions` sets it
/// out, and without `λ·Δ` on fuel-only timing. A stop takes the best service now from the
/// look-ahead. `cover`: a class car within one pit loss of it, us included, stopped last lap
#[cfg(test)]
pub fn rival_stop_chance(
    params: &StopModelParams,
    car: &CarSimState,
    ctx: LapContext,
    cover: bool,
) -> RivalDecision {
    let options = StopOptions::new(car, ctx);
    match rival_stop(params, &options, cover) {
        Some(pit_chance) => RivalDecision {
            pit_chance,
            service: Some(options.service(&options.best_now().1.unwrap_or(KEEP))),
        },
        None => RivalDecision {
            pit_chance: 0.0,
            service: None,
        },
    }
}

/// What a rival's stop at the end of this lap comes down to, as [`rival_stop_chance`] reads it
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StopTerms {
    /// It can't stop there (the flag, a closed pit window), or the fast skip keeps it out
    Out,
    /// A hard limit makes it stop
    Forced,
    /// `sigmoid(λ·gain_s + φ·ln_fuel_laps + κ·cover + δ·damage + b)`; `gain_s` is 0 when it
    /// wasn't worked out (fuel-only timing)
    Scored {
        gain_s: f64,
        ln_fuel_laps: f64,
        cover: bool,
        damage: bool,
    },
}

impl StopTerms {
    /// The chance of stopping under `params`
    pub fn chance(&self, params: &StopModelParams) -> f64 {
        match *self {
            StopTerms::Out => 0.0,
            StopTerms::Forced => 1.0,
            StopTerms::Scored {
                gain_s,
                ln_fuel_laps,
                cover,
                damage,
            } => {
                let timing = if params.use_fuel_only_timing {
                    0.0
                } else {
                    params.lambda * gain_s
                };
                let x = timing
                    + params.phi * ln_fuel_laps
                    + params.kappa * f64::from(u8::from(cover))
                    + params.delta * f64::from(u8::from(damage))
                    + params.bias;
                let chance = sigmoid(x);
                if chance.is_nan() { 0.0 } else { chance }
            }
        }
    }
}

/// [`rival_stop_chance`]'s terms, and the service a stop takes (`None` when it can't stop), for the
/// offline fit of the stop model, so it fits the very terms the simulator reads
#[cfg(test)]
pub fn rival_stop_terms(
    car: &CarSimState,
    ctx: LapContext,
    cover: bool,
) -> (StopTerms, Option<PitServiceChoice>) {
    let options = StopOptions::new(car, ctx);
    let terms = stop_terms(&options, cover, true);
    let service =
        (terms != StopTerms::Out).then(|| options.service(&options.best_now().1.unwrap_or(KEEP)));
    (terms, service)
}

/// [`rival_stop_chance`] without the service: the chance, `None` when the car can't stop. The
/// tyres a stop fits are `options.best_now()`'s, worked out only for a stop the roll makes
fn rival_stop(params: &StopModelParams, options: &StopOptions, cover: bool) -> Option<f64> {
    match stop_terms(options, cover, !params.use_fuel_only_timing) {
        StopTerms::Out => None,
        terms => Some(terms.chance(params)),
    }
}

/// The hard limits, the fast skip, then the logit's terms (`gain_s` only `with_gain`: it and the
/// best stop now it's measured from are the costly ones)
fn stop_terms(options: &StopOptions, cover: bool, with_gain: bool) -> StopTerms {
    let (car, ctx) = (options.car, options.ctx);
    if options.laps == 0 {
        return StopTerms::Out;
    }
    if (ctx.lap_idx == 0 && car.pit_requested) || options.forced() {
        return StopTerms::Forced;
    }
    if !ctx.pit_window_open {
        return StopTerms::Out;
    }
    // Issue #394: never roll an optional stop (including cover) into the final lap; forced stops
    // (fuel exhaustion, owed compound, root pit request) already returned `Forced` above.
    if options.laps <= 1 {
        return StopTerms::Out;
    }
    // A tank running down is no reason to stop when it reaches the flag
    if options.max_stay >= options.laps
        && !cover
        && !car.heavy_damage
        && !options.owes
        && options.switch_gain_s() < non_neg(ctx.cal.pit_costs.lane_loss_s)
    {
        return StopTerms::Out;
    }
    StopTerms::Scored {
        gain_s: match with_gain {
            true => options.gain_s(options.best_now().0),
            false => 0.0,
        },
        ln_fuel_laps: car.fuel_laps().max(MIN_LOG_FUEL_LAPS).ln(),
        cover,
        damage: car.heavy_damage,
    }
}

/// Our moves after the root lap (2.2.4): the same hard limits as a rival's, with our tyres' wear
/// floor and a flat or detached wheel forcing new tyres, then the best of stopping now or later
/// by Δ, deterministically. Never a stop into the final lap unless forced
pub struct DefaultPolicy;

impl DefaultPolicy {
    pub fn choose(car: &CarSimState, ctx: LapContext) -> Move {
        let options = StopOptions::new(car, ctx);
        if options.laps == 0 {
            return Move::StayOut;
        }
        if options.forced() {
            return Move::BoxNow(options.service(&options.best_now().1.unwrap_or(KEEP)));
        }
        if car.is_us
            && ctx.stint_orders_active
            && let Some(stop_lap) = ctx.our_orders.and_then(|o| o.stop_lap)
        {
            match stop_lap {
                StopLapOrder::MinLap(min_lap) if car.laps < min_lap => return Move::StayOut,
                StopLapOrder::ExactLap(target) if car.laps < target => return Move::StayOut,
                StopLapOrder::ExactLap(target) if car.laps == target && ctx.pit_window_open => {
                    return Move::BoxNow(options.service(&options.best_now().1.unwrap_or(KEEP)));
                }
                _ => {}
            }
        }
        if !ctx.pit_window_open || options.laps <= 1 {
            return Move::StayOut;
        }
        let (now_s, fit) = options.best_now();
        if options.gain_s(now_s) > DEFAULT_POLICY_MIN_GAIN_S {
            Move::BoxNow(options.service(&fit.unwrap_or(KEEP)))
        } else {
            Move::StayOut
        }
    }
}

/// Where a deeper search will take our decisions over after the root lap (2.4): it sees the race,
/// the lap we're at the end of (1 is the one after the root lap) and the default policy's move,
/// and returns ours
pub trait DecisionHook {
    fn decide(&mut self, state: &RaceState, lap_idx: usize, default_move: Move) -> Move;
}

/// Depth 1: the default policy's move, always
pub struct KeepDefault;

impl DecisionHook for KeepDefault {
    fn decide(&mut self, _state: &RaceState, _lap_idx: usize, default_move: Move) -> Move {
        default_move
    }
}

/// A stop's time lost (s): the lane, then refuelling `fill` and changing tyres on `corners` of
/// the four (one after the other, or together), and any repair, the time stationary held to the
/// rules' shortest stop
pub fn stop_time_s(
    costs: &PitCosts,
    uses_energy: bool,
    fill: f64,
    corners: u8,
    repair_s: f64,
) -> f64 {
    let rate = if uses_energy {
        costs.energy_rate_pct_per_s
    } else {
        costs.refuel_rate_l_per_s
    };
    let fuel_s = if rate > 0.0 {
        non_neg(fill) / rate
    } else {
        0.0
    };
    let tyres_s = non_neg(costs.tyre_change_s) * f64::from(corners.min(4)) / 4.0;
    let service_s = if costs.tyres_after_fuel {
        fuel_s + tyres_s
    } else {
        fuel_s.max(tyres_s)
    };
    let stationary_s = (service_s + non_neg(repair_s)).max(costs.min_stop_s.map_or(0.0, non_neg));
    non_neg(costs.lane_loss_s) + stationary_s
}

/// A tyre a plan fits on one corner, as the closed form reads it
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fit {
    /// Its compound in the look-ahead
    compound: usize,
    /// A used tyre's place in the corner's pool ([`StopOptions::pool`]); `None` for a new one
    used: Option<usize>,
}

/// What a stop fits, per corner FL FR RL RR: `None` keeps the corner's tyre. All `None` keeps the
/// set
type Plan = [Option<Fit>; 4];

/// The plan that keeps every tyre
const KEEP: Plan = [None; 4];

/// One corner as the closed form runs it
#[derive(Clone, Copy, Debug)]
struct CornerRun {
    /// Its compound in the look-ahead
    compound: usize,
    /// Laps its tyre has run at the start of the stint
    laps: f64,
    /// The look-ahead lap it reaches the wear floor on: it runs the laps before it.
    /// `usize::MAX` when its tread isn't tracked
    floor: usize,
    /// Flat or detached: it can't run on
    off: bool,
    /// Remaining cold-tyre temperature deficit (°C) at the start of the stint
    deficit_c: f64,
}

/// A used tyre in one of our corners' pools, as the closed form reads it
#[derive(Clone, Copy, Debug)]
struct UsedTyre {
    /// Its compound in the look-ahead
    compound: usize,
    tread: f64,
    /// The laps its tread is worth on the corner
    laps: f64,
}

/// The most used tyres per corner the closed form reads, its freshest
const MAX_POOL: usize = 64;

/// What our inventory has left as the closed form's stops take from it
#[derive(Clone, Copy, Debug)]
struct Stock {
    /// New dry tyres; `None`: unlimited
    new_dry: Option<u32>,
    /// Per corner, the pool's tyres already fitted, by place
    taken: [u64; 4],
}

/// A car's stops at the end of this lap, compared in closed form over the look-ahead.
///
/// `Δ = time to the flag(best plan that stops later, or not at all) − time to the flag(best stop
/// now)`, positive when stopping now is better. Its assumptions, in one place:
/// - a lap's time is the look-ahead's expected clear-road time, linear in each corner's grip age
///   (its laps at the corner's age rate) and the load, blended over the corners by pace weight,
///   plus the car's damage residual until a repair;
/// - a stop fills to the flag when the tank holds it, else fills up; it repairs when the residual
///   over the laps after it outweighs the repair;
/// - any stops after it come when fuel (or, for us, a corner's wear floor) runs out, fill to the
///   flag or up, and fit a new set of the same compound, filled in where our inventory can't
///   cover it (see [`StopOptions::fill`]);
/// - the next stop can't wait past the fuel (or, for us, the wear floor), and a kept set of ours
///   must last its stint; wear is otherwise not a cost;
/// - the pit window, if open now, stays open
struct StopOptions<'a> {
    car: &'a CarSimState,
    ctx: LapContext<'a>,
    /// The look-ahead's table it reads: ours, or a class car's
    sums: &'a [PaceSums],
    /// The car's corners now
    set: [CornerRun; 4],
    /// Each corner's pace weight, and the grip age it gains a lap (ours at the corner model's
    /// rates, a rival's one)
    weight: [f64; 4],
    rate: [f64; 4],
    /// Laps to the flag after this one
    laps: usize,
    /// Laps the car can still run before it must stop
    max_stay: usize,
    /// Laps our set lasts before its first corner's wear floor; endless for a rival
    wear_laps: usize,
    /// Per look-ahead compound, our most-worn tyre's expected wear (%) summed over the look-ahead,
    /// `worn[k][n]` over laps `0..n`: a corner wears its `wear_ratio` of it. Empty when we don't
    /// track tread (rivals or unknown tread)
    worn: Vec<Vec<f64>>,
    /// Each corner's wear ratio
    wear_ratio: [f64; 4],
    /// Laps a full tank lasts
    tank_laps: usize,
    /// A flat or a detached wheel: the set can't be kept
    wheel_off: bool,
    /// The rules still want a stop onto another compound, and the look-ahead has one
    owes: bool,
    /// The look-ahead lap a stop now reaches on its fuel, or the flag: corners that can't get
    /// there take new tyres first
    reach: usize,
    /// Ours with a per-corner pit menu: a set the inventory can't cover is filled in
    fill_in: bool,
    /// Ours on a dry track with no rain chance left: wets don't cover for dry tyres
    no_wets: bool,
    /// Per corner, our used tyres in the look-ahead's compounds, the freshest first
    pool: [Vec<UsedTyre>; 4],
    /// Our inventory now; unlimited for a rival
    stock: Stock,
}

impl<'a> StopOptions<'a> {
    fn new(car: &'a CarSimState, ctx: LapContext<'a>) -> Self {
        let look = ctx.lookahead;
        let cal = ctx.cal;
        let laps = ctx.remaining_laps.min(look.laps());
        let tracked = car.is_us && car.tyres.iter().any(|t| t.tread_pct.is_some());
        let worn: Vec<Vec<f64>> = if tracked {
            (look.compounds.iter())
                .map(|k| {
                    let wear: [f64; KNOT_COUNT] = std::array::from_fn(|step| {
                        non_neg(cal.our_wear_pct_per_lap(ctx.draw_idx, k, KNOTS[step]))
                    });
                    let mut sum = 0.0;
                    let sums = (0..laps).map(|lap| {
                        let chances = look.steps_on(lap);
                        sum += (0..KNOT_COUNT).map(|s| chances[s] * wear[s]).sum::<f64>();
                        sum
                    });
                    std::iter::once(0.0).chain(sums).collect()
                })
                .collect()
        } else {
            Vec::new()
        };
        let corners = cal.corners();
        let wear_ratio = corners.wear_ratio.map(non_neg);
        let set: [CornerRun; 4] = std::array::from_fn(|c| {
            let tyre = &car.tyres[c];
            let compound = look.index(&tyre.compound);
            let floor = match (tyre.tread_pct, worn.get(compound)) {
                (Some(tread), Some(worn)) => wear_floor_lap(worn, wear_ratio[c], tread, 0),
                _ => usize::MAX,
            };
            CornerRun {
                compound,
                laps: non_neg(tyre.laps),
                floor,
                off: tyre.flat || tyre.detached,
                deficit_c: non_neg(tyre.warmup_deficit_c),
            }
        });
        let wear_laps = set.iter().map(|c| c.floor).min().unwrap_or(usize::MAX);
        let wheel_off = set.iter().any(|c| c.off);
        let fuel_margin = ctx.fuel_margin(car);
        let fuel_laps = if car.is_us {
            ctx.our_fuel_laps
                .unwrap_or_else(|| laps_of_with_margin(car.fuel, car.burn_per_lap, fuel_margin))
        } else {
            laps_of_with_margin(car.fuel, car.burn_per_lap, fuel_margin)
        };
        let max_stay = if wheel_off || car.parts_detached {
            0
        } else {
            fuel_laps.min(wear_laps).min(laps)
        };
        // A compound owed rules out the car's own, when the look-ahead has another
        let owes = car.owes() && look.compounds.iter().any(|k| pays(car, k));
        let rate = if car.is_us {
            corners.age_rate()
        } else {
            [1.0; 4]
        };
        let burn = non_neg(car.burn_per_lap);
        let fuel = non_neg(car.fuel);
        let fill =
            (fuel_for_laps_with_margin(laps, burn, fuel_margin).min(non_neg(car.tank)) - fuel)
                .max(0.0);
        let inventory = ctx.inventory;
        let fill_in = car.is_us && inventory.per_corner;
        let mut pool: [Vec<UsedTyre>; 4] = Default::default();
        if fill_in && !inventory.one_compound {
            for (c, corner) in pool.iter_mut().enumerate() {
                corner.extend(inventory.used[c].iter().filter_map(|tyre| {
                    let tread = tyre.used_tread_pct?;
                    let compound = look
                        .compounds
                        .iter()
                        .position(|k| same_name(k, &tyre.compound))?;
                    Some(UsedTyre {
                        compound,
                        tread,
                        laps: cal.used_tyre_laps(&tyre.compound, tread, c),
                    })
                }));
                corner.sort_by(|a, b| b.tread.total_cmp(&a.tread));
                corner.truncate(MAX_POOL);
            }
        }
        Self {
            car,
            ctx,
            sums: look.table(car.is_us),
            set,
            weight: corners.weight,
            rate,
            laps,
            max_stay,
            wear_laps,
            worn,
            wear_ratio,
            tank_laps: laps_of_with_margin(car.tank, car.burn_per_lap, fuel_margin),
            wheel_off,
            owes,
            reach: laps_of_with_margin(fuel + fill, burn, fuel_margin).min(laps),
            fill_in,
            no_wets: car.is_us && look.skipped_weather_draws,
            pool,
            stock: Stock {
                new_dry: if car.is_us {
                    inventory.new_dry_left
                } else {
                    None
                },
                taken: [0; 4],
            },
        }
    }

    /// The tyres a stop may fit: each look-ahead compound's new set, filled in where our
    /// inventory can't cover it, then keeping the set. A compound owed rules out the car's own,
    /// by name, and our wets are out on a dry track with no rain chance left
    fn fits(&self) -> Vec<Plan> {
        let compounds = &self.ctx.lookahead.compounds;
        let keeps = !self.wheel_off && !self.owes && self.wear_laps > 0;
        let all: Vec<Plan> = (0..compounds.len())
            .filter(|&k| !(self.owes && !pays(self.car, &compounds[k])))
            .filter(|&k| !(self.no_wets && compounds[k].wet))
            .filter_map(|k| self.fill(k, &self.set, 0, self.reach, &self.stock))
            .chain(keeps.then_some(KEEP))
            .collect();
        if !self.car.is_us
            || !self.ctx.stint_orders_active
            || self.wheel_off
            || self.car.parts_detached
        {
            return all;
        }
        let Some(pref) = self
            .ctx
            .our_orders
            .and_then(|o| o.compound_preference.as_ref())
        else {
            return all;
        };
        let plan_compound = |plan: &Plan| -> Option<&Compound> {
            plan.iter()
                .flatten()
                .next()
                .map(|fit| &compounds[fit.compound])
        };
        let filtered: Vec<Plan> = match pref {
            CompoundOrder::AvoidWet => all
                .iter()
                .copied()
                .filter(|plan| {
                    let wet = plan_compound(plan).map_or(self.car.compound().wet, |c| c.wet);
                    !wet
                })
                .collect(),
            CompoundOrder::Avoid(avoid) => all
                .iter()
                .copied()
                .filter(|plan| plan_compound(plan).is_none_or(|c| !same_name(c, avoid)))
                .collect(),
            CompoundOrder::Prefer(prefer) => all
                .iter()
                .copied()
                .filter(|plan| {
                    let c = plan_compound(plan).unwrap_or_else(|| self.car.compound());
                    same_name(c, prefer)
                })
                .collect(),
        };
        if filtered.is_empty() { all } else { filtered }
    }

    /// A new set of look-ahead compound `k` on `set` at lap `from`, from `stock`: four new tyres
    /// when it holds them. Otherwise, with a per-corner menu, it's filled in: new tyres first on
    /// the corners that must change (at the floor, flat or off, or of the other kind, wet or dry)
    /// or can't run to `reach` (the next stop or the flag), then by grip age (`w·ρ·laps`); then
    /// the freshest used tyre of `k` that lasts a lap above the floor and has run fewer laps than
    /// the one on, or relieves a corner that must change; else the corner keeps its tyre.
    /// `None` when that changes nothing or leaves a corner that must change
    fn fill(
        &self,
        k: usize,
        set: &[CornerRun; 4],
        from: usize,
        reach: usize,
        stock: &Stock,
    ) -> Option<Plan> {
        let compounds = &self.ctx.lookahead.compounds;
        let new = Some(Fit {
            compound: k,
            used: None,
        });
        let wet = compounds[k].wet;
        let new_left = if wet { None } else { stock.new_dry };
        if new_left.is_none_or(|n| n >= 4) {
            return Some([new; 4]);
        }
        if !self.fill_in {
            return None;
        }
        let must: [bool; 4] = std::array::from_fn(|c| {
            let corner = &set[c];
            corner.floor <= from || corner.off || compounds[corner.compound].wet != wet
        });
        let mut order = [0, 1, 2, 3];
        let age = |c: usize| self.weight[c] * self.rate[c] * set[c].laps;
        let first = |c: usize| must[c] || set[c].floor < reach;
        order.sort_by(|&a, &b| first(b).cmp(&first(a)).then(age(b).total_cmp(&age(a))));
        let mut plan = KEEP;
        for &c in order.iter().take(new_left.unwrap_or(0) as usize) {
            plan[c] = new;
        }
        for c in 0..4 {
            if plan[c].is_some() {
                continue;
            }
            let used = self.pool[c].iter().enumerate().find(|&(i, tyre)| {
                tyre.compound == k
                    && stock.taken[c] & (1 << i) == 0
                    && self.floor_of(k, c, tyre.tread, from) > from
                    && (must[c] || tyre.laps < set[c].laps)
            });
            plan[c] = used.map(|(i, _)| Fit {
                compound: k,
                used: Some(i),
            });
            if plan[c].is_none() && must[c] {
                return None;
            }
        }
        plan.iter().any(Option::is_some).then_some(plan)
    }

    /// The look-ahead lap corner `c` reaches the wear floor on, on a tyre of compound `k` with
    /// `tread` left at lap `from`; `usize::MAX` when tread isn't tracked
    fn floor_of(&self, k: usize, c: usize, tread: f64, from: usize) -> usize {
        match self.worn.get(k) {
            Some(worn) => wear_floor_lap(worn, self.wear_ratio[c], tread, from),
            None => usize::MAX,
        }
    }

    /// `set` after a stop at lap `from` fits `plan`
    fn after_stop(&self, set: &[CornerRun; 4], plan: &Plan, from: usize) -> [CornerRun; 4] {
        let cal = self.ctx.cal;
        let compounds = &self.ctx.lookahead.compounds;
        std::array::from_fn(|c| match plan[c] {
            None => set[c],
            Some(Fit { compound, used }) => {
                let (laps, tread) = match used {
                    None => (0.0, 100.0),
                    Some(i) => (self.pool[c][i].laps, self.pool[c][i].tread),
                };
                CornerRun {
                    compound,
                    laps,
                    floor: self.floor_of(compound, c, tread, from),
                    off: false,
                    deficit_c: cal.fitted_deficit_c(&compounds[compound]),
                }
            }
        })
    }

    /// A stop is forced: it can't run another lap, or a compound is still owed with only the
    /// final lap to go
    fn forced(&self) -> bool {
        self.max_stay == 0 || (self.owes && self.laps <= 1)
    }

    /// One of our corners can't run the next lap (at the wear floor, flat or off) and no stop
    /// relieves it: we're out of tyres
    fn stranded(&self) -> bool {
        self.laps > 0
            && self.set.iter().any(|c| c.floor == 0 || c.off)
            && !self.fits().into_iter().any(|plan| plan != KEEP)
    }

    /// Seconds to the flag of the best stop now, and the tyres it fits; `None` with nothing to fit
    fn best_now(&self) -> (f64, Option<Plan>) {
        self.fits()
            .into_iter()
            .map(|plan| (self.time_to_flag_s(0, &plan), plan))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map_or((f64::INFINITY, None), |(time, plan)| (time, Some(plan)))
    }

    /// Δ against the best stop now, taking `now_s`, over the stays [`Self::scores`] picks
    fn gain_s(&self, now_s: f64) -> f64 {
        let mut later_s = f64::INFINITY;
        for stay in (1..=self.max_stay).filter(|&stay| self.scores(stay)) {
            if stay >= self.laps {
                // To the flag without stopping, unless a compound is owed
                if !self.owes {
                    later_s = later_s.min(self.time_to_flag_s(stay, &KEEP));
                }
            } else {
                for plan in self.fits() {
                    later_s = later_s.min(self.time_to_flag_s(stay, &plan));
                }
            }
        }
        let gain = later_s - now_s;
        if gain.is_nan() {
            0.0
        } else {
            gain.clamp(-MAX_GAIN_S, MAX_GAIN_S)
        }
    }

    /// Whether Δ scores a stop after `stay` more laps. Between the stays where something changes
    /// the time to the flag moves smoothly with the stay, so Δ scores those and a coarse grid
    /// between them: the first and the last it can (the fuel limit, the wear floor or the flag),
    /// every [`STAY_GRID_LAPS`]th, where the laps after it fill whole tanks (one stop fewer
    /// later), where our set reaches its wear floor, and where the look-ahead's heaviest wetness
    /// knot changes
    fn scores(&self, stay: usize) -> bool {
        let likeliest = |k: usize| {
            let chances = self.ctx.lookahead.steps_on(k);
            (0..KNOT_COUNT).fold(0, |best, step| {
                if chances[step] > chances[best] {
                    step
                } else {
                    best
                }
            })
        };
        stay == 1
            || stay >= self.max_stay
            || stay.is_multiple_of(STAY_GRID_LAPS)
            || (stay < self.laps && (self.laps - stay).is_multiple_of(self.tank_laps.max(1)))
            || stay == self.wear_laps
            || likeliest(stay) != likeliest(stay - 1)
    }

    /// The expected time (s) of laps `from..to` on `set` with `load` aboard, burning `burn` a lap:
    /// a matched set's one stint, else each corner's at its grip age and rate, by pace weight
    fn set_stint_s(
        &self,
        set: &[CornerRun; 4],
        from: usize,
        to: usize,
        load: f64,
        burn: f64,
    ) -> f64 {
        if let Some((k, laps)) = matched(set) {
            return self.sums[k].stint_s(from, to, laps, 1.0, load, burn);
        }
        (0..4)
            .map(|c| {
                let (corner, rate) = (&set[c], self.rate[c]);
                self.weight[c]
                    * self.sums[corner.compound].stint_s(
                        from,
                        to,
                        rate * corner.laps,
                        rate,
                        load,
                        burn,
                    )
            })
            .sum()
    }

    /// Expected cold-tyre warmup time lost (s) over laps `from..to` starting from `set`'s deficits
    fn set_warmup_s(&self, set: &[CornerRun; 4], from: usize, to: usize) -> f64 {
        let laps = to.saturating_sub(from);
        if laps == 0 {
            return 0.0;
        }
        let deficits = set.map(|c| c.deficit_c);
        if deficits.iter().all(|&d| d <= 0.0) {
            return 0.0;
        }
        let ref_lap_s = self.sums[set[0].compound].fresh_lap_s(from);
        let weight = if self.car.is_us {
            &self.weight
        } else {
            &[0.25; 4]
        };
        let wet = set.map(|c| self.ctx.lookahead.compounds[c.compound].wet);
        self.ctx
            .cal
            .warmup_stint_s(self.ctx.draw_idx, &deficits, &wet, laps, weight, ref_lap_s)
    }

    /// Seconds to the flag running `stay` more laps on the set, then stopping to fit `plan`
    /// (`KEEP` keeps the set), unless `stay` reaches the flag
    fn time_to_flag_s(&self, stay: usize, plan: &Plan) -> f64 {
        let (car, cal) = (self.car, self.ctx.cal);
        let burn = non_neg(car.burn_per_lap);
        let tank = non_neg(car.tank);
        let fuel = non_neg(car.fuel);
        let residual = non_neg(car.damage_residual_s);
        let rho = cal.warmup_rho().clamp(0.0, 0.99);
        let mut time = self.set_stint_s(&self.set, 0, stay, fuel, burn)
            + self.set_warmup_s(&self.set, 0, stay)
            + residual * stay as f64;
        if stay >= self.laps {
            return time;
        }

        let after = self.laps - stay;
        let left = (fuel - burn * stay as f64).max(0.0);
        let fuel_margin = self.ctx.fuel_margin(car);
        let to_flag_margin = self.ctx.to_flag_margin(car.is_us);
        let fill = (to_flag_fill_with_margin(after, burn, to_flag_margin).min(tank) - left).max(0.0);
        let repair = self.repairs(after);
        let repair_s = if repair { non_neg(car.repair_s) } else { 0.0 };
        time += stop_time_s(
            &cal.pit_costs,
            cal.uses_energy,
            fill,
            corners_changed(plan),
            repair_s,
        );
        if !repair {
            time += residual * after as f64;
        }

        let mut set = self.set;
        let stay_decay = rho.powi(stay.min(i32::MAX as usize) as i32);
        for corner in &mut set {
            corner.laps += stay as f64;
            corner.deficit_c *= stay_decay;
        }
        // A kept corner must run the lap after the stop
        if *plan != KEEP
            && (0..4).any(|c| plan[c].is_none() && (set[c].floor <= stay || set[c].off))
        {
            return f64::INFINITY;
        }
        let mut set = self.after_stop(&set, plan, stay);
        let mut stock = self.stock;
        take(&mut stock, plan, &self.ctx.lookahead.compounds);
        // Later stops fit the plan's compound, or the car's when it keeps the set
        let later = plan
            .iter()
            .flatten()
            .next()
            .map_or(self.set[0].compound, |fit| fit.compound);
        let (mut from, mut load, mut kept) = (stay, left + fill, *plan == KEEP);
        loop {
            // At least a lap, so the stints always move on
            let fuel_laps = laps_of_with_margin(load, burn, fuel_margin).max(1);
            let stint_laps = if kept {
                fuel_laps
            } else {
                let floor = set.iter().map(|c| c.floor).min().unwrap_or(usize::MAX);
                fuel_laps.min(floor.saturating_sub(from).max(1))
            };
            let to = from.saturating_add(stint_laps).min(self.laps);
            if kept && to > self.wear_laps {
                return f64::INFINITY;
            }
            time += self.set_stint_s(&set, from, to, load, burn) + self.set_warmup_s(&set, from, to);
            if to >= self.laps {
                return time;
            }
            // A later stop, when fuel or a corner's wear runs out
            let stint_decay = rho.powi((to - from).min(i32::MAX as usize) as i32);
            for corner in &mut set {
                corner.laps += (to - from) as f64;
                corner.deficit_c *= stint_decay;
            }
            let left = (load - burn * (to - from) as f64).max(0.0);
            let target = to_flag_fill_with_margin(self.laps - to, burn, to_flag_margin).min(tank);
            let fill = (target - left).max(0.0);
            load = left.max(target);
            let reach = to
                .saturating_add(laps_of_with_margin(load, burn, fuel_margin))
                .min(self.laps);
            // Nothing to fit: a fuel stop on the tyres it has, when every corner runs on
            let next = match self.fill(later, &set, to, reach, &stock) {
                Some(next) => next,
                None if set.iter().all(|c| c.floor > to && !c.off) => KEEP,
                None => return f64::INFINITY,
            };
            time += stop_time_s(
                &cal.pit_costs,
                cal.uses_energy,
                fill,
                corners_changed(&next),
                0.0,
            );
            set = self.after_stop(&set, &next, to);
            take(&mut stock, &next, &self.ctx.lookahead.compounds);
            (from, kept) = (to, false);
        }
    }

    /// Whether a stop with `laps_after` to the flag repairs: the damage would cost more than the
    /// repair
    fn repairs(&self, laps_after: usize) -> bool {
        non_neg(self.car.damage_residual_s) * laps_after as f64 > non_neg(self.car.repair_s)
    }

    /// The stop that fits `plan`, to the flag when the tank holds it, else full
    fn service(&self, plan: &Plan) -> PitServiceChoice {
        let car = self.car;
        let need =
            fuel_for_laps_with_margin(self.laps, car.burn_per_lap, self.ctx.fuel_margin(car));
        let compounds = &self.ctx.lookahead.compounds;
        PitServiceChoice {
            tyres: std::array::from_fn(|c| {
                plan[c].map(|fit| TyreFit {
                    compound: compounds[fit.compound].clone(),
                    used_tread_pct: fit.used.map(|i| self.pool[c][i].tread),
                })
            }),
            fuel: if need <= non_neg(car.tank) {
                FuelTarget::ToFlag
            } else {
                FuelTarget::Full
            },
            repair_bodywork: self.car.parts_detached || self.repairs(self.laps),
            post_stop_plan: None,
        }
    }

    /// Our expected clear-road time (s) on lap `k` ahead on `set`, without load, its corners
    /// aged from lap 0
    fn set_lap_s(&self, set: &[CornerRun; 4], k: usize) -> f64 {
        let lap = |sums: &PaceSums, age: f64| sums.fresh_lap_s(k) + sums.age_per_lap_s(k) * age;
        if let Some((compound, laps)) = matched(set) {
            return lap(&self.sums[compound], laps + k as f64);
        }
        (0..4)
            .map(|c| {
                let (corner, rate) = (&set[c], self.rate[c]);
                self.weight[c] * lap(&self.sums[corner.compound], rate * (corner.laps + k as f64))
            })
            .sum()
    }

    /// The most a fresh set of any compound, the car's own included, could gain on the car's set
    /// to the flag: its time saved summed over the laps where it's faster. No plan of stops gains
    /// more, so below one lane loss no stop pays for itself
    fn switch_gain_s(&self) -> f64 {
        let kept: Vec<f64> = (0..self.laps)
            .map(|k| self.set_lap_s(&self.set, k))
            .collect();
        self.sums
            .iter()
            .map(|new| {
                (kept.iter().enumerate())
                    .map(|(k, kept)| {
                        let fresh = new.fresh_lap_s(k) + new.age_per_lap_s(k) * k as f64;
                        (kept - fresh).max(0.0)
                    })
                    .sum::<f64>()
            })
            .fold(0.0, f64::max)
    }
}

/// A matched set's compound and laps: every corner alike
fn matched(set: &[CornerRun; 4]) -> Option<(usize, f64)> {
    let first = &set[0];
    set.iter()
        .all(|c| c.compound == first.compound && c.laps == first.laps)
        .then_some((first.compound, first.laps))
}

/// How many corners `plan` changes
fn corners_changed(plan: &Plan) -> u8 {
    plan.iter().filter(|fit| fit.is_some()).count() as u8
}

/// Takes `plan`'s tyres from `stock`
fn take(stock: &mut Stock, plan: &Plan, compounds: &[Compound]) {
    for (c, fit) in plan.iter().enumerate() {
        match fit {
            Some(Fit { used: Some(i), .. }) => stock.taken[c] |= 1 << i,
            Some(Fit {
                compound,
                used: None,
            }) if !compounds[*compound].wet => {
                if let Some(left) = &mut stock.new_dry {
                    *left = left.saturating_sub(1);
                }
            }
            _ => {}
        }
    }
}

/// Whether fitting `compound` pays some of what `car` owes the rules: a corner owing a move off
/// another compound
pub(crate) fn pays(car: &CarSimState, compound: &Compound) -> bool {
    car.must_change_off
        .iter()
        .flatten()
        .any(|owed| !same_name(compound, owed))
}

/// Seconds to the flag boxing at the end of this lap with each of `plans` (per corner, `None`
/// keeps it), in closed form as the default policy times its stops, later stops filled in from
/// `ctx.inventory`. Infinite for a plan whose compound isn't in the look-ahead, whose used tyre
/// the inventory doesn't list, or that keeps a corner that can't run on
pub(crate) fn plan_times_s(
    car: &CarSimState,
    ctx: LapContext,
    plans: &[[Option<TyreFit>; 4]],
) -> Vec<f64> {
    let options = StopOptions::new(car, ctx);
    let compounds = &ctx.lookahead.compounds;
    let plan_of = |tyres: &[Option<TyreFit>; 4]| -> Option<Plan> {
        let mut plan = KEEP;
        for (c, tyre) in tyres.iter().enumerate() {
            let Some(tyre) = tyre else { continue };
            let compound = compounds
                .iter()
                .position(|k| same_name(k, &tyre.compound))?;
            let used = match tyre.used_tread_pct {
                None => None,
                Some(tread) => Some(options.pool[c].iter().position(|used| {
                    used.compound == compound && (used.tread - tread).abs() <= USED_TREAD_MATCH_PCT
                })?),
            };
            plan[c] = Some(Fit { compound, used });
        }
        Some(plan)
    };
    plans
        .iter()
        .map(|tyres| plan_of(tyres).map_or(f64::INFINITY, |plan| options.time_to_flag_s(0, &plan)))
        .collect()
}

/// The look-ahead lap a tyre with `tread` left at lap `from` reaches [`WEAR_FLOOR_PCT`] on, worn
/// at `ratio` of `worn` (expected wear summed over the look-ahead, `worn[n]` over laps `0..n`):
/// the lap it would cross the floor in. The look-ahead's end when it never does; tread that isn't
/// a number is already at the floor
fn wear_floor_lap(worn: &[f64], ratio: f64, tread: f64, from: usize) -> usize {
    let room = tread - WEAR_FLOOR_PCT;
    let Some(laps) = worn.get(from + 1..) else {
        return from;
    };
    let start = worn[from];
    from + laps.partition_point(|&sum| ratio * (sum - start) < room)
}

/// Whole laps `load` (fuel or energy) lasts at `burn` a lap with [`FUEL_MARGIN_LAPS`] still in
/// hand: the one rule for running dry, so a car must stop when it's 0. The inverse of
/// [`fuel_for_laps`]: a load filled for `n` laps lasts exactly `n`, whatever the rounding. Endless
/// at a burn of 0 or one that isn't a number; none for a load that isn't finite
pub fn laps_of(load: f64, burn: f64) -> usize {
    laps_of_with_margin(load, burn, FUEL_MARGIN_LAPS)
}

/// Whole laps `load` lasts at `burn` a lap with `margin_laps` still in hand at the end.
pub fn laps_of_with_margin(load: f64, burn: f64, margin_laps: f64) -> usize {
    if !load.is_finite() {
        return 0;
    }
    if !(burn > 0.0 && burn.is_finite()) {
        return usize::MAX;
    }
    (load / burn - non_neg(margin_laps) + FUEL_ROUNDING_LAPS).max(0.0) as usize
}

/// Fuel or energy to run `laps` laps at `burn` a lap with [`FUEL_MARGIN_LAPS`] in hand at the end
pub fn fuel_for_laps(laps: usize, burn: f64) -> f64 {
    fuel_for_laps_with_margin(laps, burn, FUEL_MARGIN_LAPS)
}

/// Required percentage reduction below `base_burn` (`0..100`) to stretch `available_fuel` across
/// `target_laps` laps while keeping `cushion_laps` in reserve at the end. Returns `Some(0.0)` when
/// push burn already covers `target_laps + cushion_laps`.
pub(crate) fn required_save_pct_for_laps(
    available_fuel: f64,
    base_burn: f64,
    target_laps: usize,
    cushion_laps: f64,
) -> Option<f64> {
    if target_laps == 0
        || !(available_fuel.is_finite() && available_fuel > 0.0)
        || !(base_burn.is_finite() && base_burn > 0.0)
    {
        return None;
    }
    let denom = target_laps as f64 + non_neg(cushion_laps);
    if denom <= 0.0 {
        return None;
    }
    let target_burn = available_fuel / denom;
    if target_burn >= base_burn {
        return Some(0.0);
    }
    let pct = (1.0 - target_burn / base_burn) * 100.0;
    (pct.is_finite() && pct < 95.0).then_some(pct.max(0.0))
}

/// Lap-time cost (s/lap) for saving `save_pct` (%) at execution efficiency `eta ∈ [0, 1]`.
pub(crate) fn profile_lap_cost(
    profile: Option<&FuelSaveProfile>,
    save_pct: f64,
    eta: f64,
) -> f64 {
    if !(save_pct.is_finite() && save_pct > 1e-4) {
        return 0.0;
    }
    let Some(profile) = profile else {
        return 0.0;
    };
    if profile.s_max <= 1e-4 {
        return 0.0;
    }
    let s = save_pct.min(profile.s_max);
    let base_cost = profile.lap_cost_s(s, eta).unwrap_or(0.0);
    if save_pct > profile.s_max {
        base_cost + (save_pct - profile.s_max) * 0.5
    } else {
        base_cost
    }
}

/// Fuel or energy to run `laps` laps at `burn` a lap with `margin_laps` in hand at the end.
pub fn fuel_for_laps_with_margin(laps: usize, burn: f64, margin_laps: f64) -> f64 {
    (laps as f64 + non_neg(margin_laps)) * non_neg(burn)
}

/// Fuel or energy a [`FuelTarget::ToFlag`] stop leaves with: when `margin_override` is `Some(m)`,
/// uses `m` laps of margin instead of `TO_FLAG_FILL_MARGIN_LAPS + FUEL_MARGIN_LAPS`. None with
/// the race over
pub(crate) fn to_flag_fill_with_margin(laps: usize, burn: f64, margin_override: Option<f64>) -> f64 {
    if laps == 0 {
        return 0.0;
    }
    match margin_override.filter(|m| m.is_finite() && *m >= 0.0) {
        Some(margin) => (laps as f64 + margin) * non_neg(burn),
        None => fuel_for_laps(laps + TO_FLAG_FILL_MARGIN_LAPS, burn),
    }
}

/// A timed race's clock has time left: false when it isn't a number
fn clock_running(time_left_s: f64) -> bool {
    time_left_s > 0.0
}

/// `x` when it's finite and not negative, else 0
fn non_neg(x: f64) -> f64 {
    if x.is_finite() { x.max(0.0) } else { 0.0 }
}

/// A standard normal draw held within [`MAX_DRAW_SDS`]
fn held_normal(rng: &mut KeyedRng) -> f64 {
    normal(rng).clamp(-MAX_DRAW_SDS, MAX_DRAW_SDS)
}

/// Everything one simulated race draws before its first lap (2.2), keyed by `race_id` so every
/// root move run on it sees the same race. What the race shares across moves on the way (the
/// weather and the look-ahead) the [`Simulator`] running it keeps, for its own root
#[derive(Debug)]
pub struct RaceSeedBundle {
    pub race_id: u64,
    /// The weather model's multipliers for this race
    pub scenario: Scenario,
    /// The calibration's parameter draw: `race_id` modulo [`DRAWS`], so a batch spreads evenly
    /// over them
    pub draw_idx: usize,
    /// The stop model's draw, `lambda`, `kappa` and `delta` held at 0 or more (see
    /// [`StopModelPrior`])
    pub stop_params: StopModelParams,
    /// The calibration's pit costs with this race's draw of the lane loss
    pub pit_costs: PitCosts,
    /// Driver lift-and-coast execution efficiency `η ∈ [0, 1]` drawn once per race from
    /// `Normal(cal.eta_mean, cal.eta_sd)`.
    pub eta: f64,
    /// Each class rival's hidden state as this race has it
    pub rivals: Vec<RivalSeed>,
}

/// One rival's hidden fuel and tyres as a race draws them from its [`RivalStartingState`]
#[derive(Clone, Debug, PartialEq)]
pub struct RivalSeed {
    pub vehicle_id: i64,
    /// Fuel (L) or energy (%) at the start of its lap in progress at the root
    pub fuel_now: f64,
    /// Held at [`MIN_BURN_SHARE`] of its estimate or more
    pub burn_per_lap: f64,
    /// See [`RivalStartingState::on_start_fuel`]
    pub on_start_fuel: bool,
    /// Whether its last stop changed tyres
    pub tyres_changed: bool,
    /// Laps on its set at the start of its lap in progress
    pub tyre_age_laps: f64,
}

impl RaceSeedBundle {
    /// Race `race_id`'s draws: the weather's scenario, the parameter draw, the stop model, the
    /// lane loss and each rival's hidden fuel, burn and tyres, each from its own keyed stream
    pub fn new(
        race_id: u64,
        cal: &FittedCalibration,
        weather_model: &WeatherFitted,
        stop_model: &StopModelPrior,
    ) -> Self {
        // Car −1: the race's own streams, apart from any car's and the per-lap weather (car 0)
        let scenario = start_scenario(
            weather_model,
            &mut KeyedRng::new(race_id, -1, 0, RngPurpose::Weather),
        );
        let mut rng = KeyedRng::new(race_id, -1, 0, RngPurpose::ParamDraw);
        let (mean, sd) = (&stop_model.mean, &stop_model.sd);
        let mut draw = |mean: f64, sd: f64| mean + non_neg(sd) * normal(&mut rng);
        let stop_params = StopModelParams {
            lambda: draw(mean.lambda, sd[0]).max(0.0),
            phi: draw(mean.phi, sd[1]),
            kappa: draw(mean.kappa, sd[2]).max(0.0),
            delta: draw(mean.delta, sd[3]).max(0.0),
            bias: draw(mean.bias, sd[4]),
            use_fuel_only_timing: mean.use_fuel_only_timing,
        };
        let costs = &cal.pit_costs;
        let pit_costs = PitCosts {
            lane_loss_s: non_neg(
                costs.lane_loss_s + non_neg(costs.lane_loss_sd_s) * held_normal(&mut rng),
            ),
            ..costs.clone()
        };
        let eta = (cal.eta_mean + non_neg(cal.eta_sd) * held_normal(&mut rng)).clamp(0.0, 1.0);
        Self {
            race_id,
            scenario,
            draw_idx: (race_id % DRAWS as u64) as usize,
            stop_params,
            pit_costs,
            eta,
            rivals: cal
                .rivals
                .iter()
                .map(|rival| RivalSeed::draw(race_id, rival))
                .collect(),
        }
    }

    /// Derives another class's seed for the same race: shares `race_id`, `scenario`, `draw_idx`,
    /// and `stop_params`, while drawing `pit_costs.lane_loss_s` and `rivals` from `cal`
    pub fn for_other_class(&self, class: &str, cal: &FittedCalibration) -> Self {
        let mut rng = KeyedRng::new(self.race_id, class_seed(class), 0, RngPurpose::ParamDraw);
        let costs = &cal.pit_costs;
        let pit_costs = PitCosts {
            lane_loss_s: non_neg(
                costs.lane_loss_s + non_neg(costs.lane_loss_sd_s) * held_normal(&mut rng),
            ),
            ..costs.clone()
        };
        Self {
            race_id: self.race_id,
            scenario: self.scenario.clone(),
            draw_idx: self.draw_idx,
            stop_params: self.stop_params.clone(),
            pit_costs,
            eta: self.eta,
            rivals: cal
                .rivals
                .iter()
                .map(|rival| RivalSeed::draw(self.race_id, rival))
                .collect(),
        }
    }
}

impl RivalSeed {
    /// Whether the last stop changed tyres, by its chance, then the fuel now in that case and
    /// the burn, each from its estimate
    fn draw(race_id: u64, rival: &RivalStartingState) -> Self {
        let mut rng = KeyedRng::new(race_id, rival.vehicle_id, 0, RngPurpose::RivalInit);
        let tyres_changed = rng.next_f64() < rival.tyres.p_changed;
        let fuel = &rival.fuel;
        let (now, laps) = if tyres_changed {
            (fuel.now_if_tyres_changed, rival.tyres.laps_if_changed)
        } else {
            (fuel.now_if_tyres_kept, rival.tyres.laps_if_kept)
        };
        let now = now.unwrap_or(fuel.now);
        let fuel_now = non_neg(now.mean + non_neg(now.sd) * held_normal(&mut rng));
        let burn = fuel.burn_per_lap;
        let burn_per_lap = burn.mean + non_neg(burn.sd) * held_normal(&mut rng);
        Self {
            vehicle_id: rival.vehicle_id,
            fuel_now,
            burn_per_lap: non_neg(burn_per_lap.max(MIN_BURN_SHARE * burn.mean)),
            on_start_fuel: rival.on_start_fuel,
            tyres_changed,
            tyre_age_laps: laps.max(0) as f64,
        }
    }

    /// Sets the car's hidden state at the end of the root lap: one lap's burn and one lap on the
    /// set on from the start of it. A driver fuels for the distance when the tank holds it, so a
    /// car still on its start fuel then has enough for the `laps_left` to the flag
    fn apply(&self, car: &mut CarSimState, laps_left: usize) {
        let tank = non_neg(car.tank);
        let now = if tank > 0.0 {
            self.fuel_now.min(tank)
        } else {
            self.fuel_now
        };
        car.burn_per_lap = self.burn_per_lap;
        car.fuel = now - self.burn_per_lap;
        let race_fuel = fuel_for_laps(car.laps as usize + laps_left, self.burn_per_lap);
        if self.on_start_fuel && race_fuel <= tank {
            car.fuel = car.fuel.max(fuel_for_laps(laps_left, self.burn_per_lap));
        }
        for tyre in &mut car.tyres {
            tyre.laps = self.tyre_age_laps + 1.0;
        }
    }
}

/// A rival's first stop in a simulated race
#[derive(Clone, Debug, PartialEq)]
pub struct RivalStopTrace {
    pub vehicle_id: i64,
    /// The lap it stops at the end of, by its own count: 0 is its lap in progress at the root
    pub lap_idx: usize,
    /// What it runs from there
    pub compound: Compound,
}

/// One of our stops after the root lap, as the default policy (or the hook) made it
#[derive(Clone, Debug, PartialEq)]
pub struct OurStopTrace {
    /// The lap it's at the end of: 0 is our lap in progress at the root
    pub lap_idx: usize,
    pub service: PitServiceChoice,
    /// What we run from there, on the front left
    pub compound: Compound,
}

/// How one simulated race ended for us
#[derive(Clone, Debug, PartialEq)]
pub struct RaceOutcome {
    /// From 1, by laps, then time, at each car's first crossing of the line at or after the
    /// flag; last when we ran dry. 0 with no car of ours, whose race isn't run
    pub class_position: usize,
    pub class_size: usize,
    /// Ours at the flag, or when we ran dry
    pub laps_completed: u32,
    /// Ours since the start (s)
    pub total_time_s: f64,
    /// Our race time (s) at each crossing of the line: the root lap's end first, then one a lap,
    /// to the flag or the last lap before we ran dry. Moves compare their times at a common lap
    pub our_crossings_s: Vec<f64>,
    /// We set off on a lap without the fuel or energy for it (see [`laps_of`]), or without a
    /// tyre to last it; the race stops there
    pub ran_dry: bool,
    /// It was the tyres: a corner at the wear floor (or flat or off) and none left to fit
    pub ran_out_of_tyres: bool,
    /// Every car reached the flag, so the stop traces below cover the whole race: false when we
    /// ran dry or the race ran into [`MAX_SIM_LAPS`]
    pub reached_flag: bool,
    pub rival_first_stops: Vec<RivalStopTrace>,
    /// Whether we boxed at the end of our root lap (`lap_idx == 0`), including conditional moves
    /// (`Mirror`/`BoxOpposite`) that resolved to boxing at the root.
    pub our_root_boxed: bool,
    pub our_later_stops: Vec<OurStopTrace>,
    /// The first of our laps (0 is the root lap) at whose end it rained at level 2 or more
    pub rain_reached_level2_by_lap: Option<usize>,
    /// The class car one place ahead of us at the root stopped at the end of its root lap
    pub rival_ahead_pitted_lap1: bool,
    /// Slower-class cars overtaken on our root-stop out-lap (0 when we didn't box at root)
    pub outlap_slower_passed: u32,
    /// Consecutive laps starting from our root-stop out-lap blocked behind same-class traffic
    pub outlap_blocked_laps: u32,
}

/// What one pass of the field did for us
#[derive(Clone, Debug, PartialEq)]
pub struct LapResult {
    /// Our move at the line, a conditional one resolved: `StayOut` or `BoxNow`. `StayOut` when we
    /// didn't run this pass
    pub our_move: Move,
    /// We set off on the next lap without the fuel or energy for it, or without a tyre to last it
    pub ran_dry: bool,
    /// It was the tyres
    pub ran_out_of_tyres: bool,
}

/// One car's entry in the sorted passing list (`Scratch::done`): either an active car running on
/// track in this wave (`mutable == true`) or a read-only completed/waiting lap (`mutable == false`)
#[derive(Clone, Copy)]
struct DoneEntry {
    car: usize,
    arrival: f64,
    prev_start_s: f64,
    lap_s: f64,
    mutable: bool,
    /// When this entry is a root lap (`prev_lap` not yet recorded), its root lap count so a
    /// same-lap straddler behind it on a root pass is never skipped on pace noise
    same_lap_root_laps: Option<u32>,
}

/// Buffers a pass reuses, by car
#[derive(Default)]
struct Scratch {
    /// Active in this chronological wave (`wave_time_s < until`, or pending out-lap after flag)
    in_wave: Vec<bool>,
    /// Completing a previously deferred pit out-lap in this wave (no pit decision this pass)
    was_pending_outlap: Vec<bool>,
    /// Runs an on-track lap to S/F in this pass (false for waiting cars and deferred pit exits)
    runs_track: Vec<bool>,
    /// Blocked behind a same-class car in track-order passing on this lap
    blocked: Vec<bool>,
    /// Slower-class cars overtaken on track during this lap (by car)
    slower_passed: Vec<u32>,
    /// Reusable buffer of slower-class candidate arrival times for the monotone catch sweep
    catch_candidates: Vec<f64>,
    /// Its laps to the flag after the line
    left: Vec<usize>,
    /// The stop it makes at the line
    services: Vec<Option<PitServiceChoice>>,
    /// Cars that stopped at the line before
    pitted: Vec<usize>,
    /// When it sets off on the next lap, its stop's loss included; where a car that doesn't run
    /// waits
    start: Vec<f64>,
    /// Its next lap's time without the stop
    lap_s: Vec<f64>,
    /// When it ends the next lap
    arrival: Vec<f64>,
    /// The wetness its next lap is run at
    wetness: Vec<f64>,
    /// The cars that run on track, by when they set off
    order: Vec<usize>,
    /// Processed and read-only completed/waiting laps, in ascending arrival order
    done: Vec<DoneEntry>,
    /// Each car's last simulated on-track lap `(start_s, arrival_s, lap_s)` for physical straddle
    /// checks and pace delta against waiting/wave-boundary cars
    prev_lap: Vec<Option<(f64, f64, f64)>>,
    /// Whether each car pitted on its own root lap (`own_lap == 0`), preserved across waves even
    /// after a deferred pit exit clears `pitted_this_lap` so `BoxOpposite`/`Mirror` still see it
    root_pitted: Vec<bool>,
    /// Our 1-based race stint index within the simulated race (starts at `env.root_stint` and
    /// increments on every stop we complete)
    our_stint: u32,
    /// 1-based race lap on which our current stint started (starts at `env.root_stint_start_lap`
    /// and updates to `car.laps + 1` when we complete a pit stop)
    our_stint_start_lap: u32,
    /// Latched `(stint, is_final)` decision for our current stint so `final_stint_fuel` is
    /// evaluated once at stint entry (root or pit exit) and never activates midway through a
    /// non-final stint.
    our_stint_is_final: Option<(u32, bool)>,
}

/// What a simulator reads and never changes
struct Env<'a> {
    cal: &'a FittedCalibration,
    weather_model: &'a WeatherFitted,
    forecast: &'a Forecast,
    /// The root, its flag settled
    root: RaceState,
    /// What every look-ahead prices: the mountable compounds and every car's at the root
    compounds: Vec<Compound>,
    /// Ours at the root, -1 without us
    our_id: i64,
    /// Laps our full tank lasts
    full_tank_laps: usize,
    /// Other active classes simulated once per race in [`RaceCache`]
    other_classes: &'a [OtherClassModel],
    /// Pilot strategy orders (applied to `is_us` only)
    orders: DriverStrategyOrders,
    /// Our 1-based race stint number at the root
    root_stint: u32,
    /// 1-based race lap on which our root stint started
    root_stint_start_lap: u32,
    /// Optional read-only fuel schedule override for `score_custom_plan` on the root stint
    custom_fuel: Option<orders::StintFuelSchedule>,
    /// Car/track LiCo physics profile for computing saving lap-time cost `Δt(save_pct, η)`.
    fuel_profile: Option<FuelSaveProfile>,
}

/// One on-track lap of an other-class car (pit stops appear as gaps between consecutive laps)
#[derive(Clone, Copy, Debug)]
struct OtherLap {
    start_s: f64,
    arrival_s: f64,
}

/// One other-class car's chronological on-track laps for the current `race_id`
#[derive(Clone, Debug, Default)]
struct OtherCarTrack {
    laps: Vec<OtherLap>,
}

/// Cached 8-draw continuation wetness knots at one our-class weather-grid step
type CachedSteps = (f64, Vec<[f64; KNOT_COUNT]>, bool);

/// Fixed grid parameters shared by all weather/look-ahead helpers on one race
#[derive(Clone, Copy)]
struct GridSpec {
    step_s: f64,
    start_s: f64,
    horizon: usize,
}

impl GridSpec {
    fn point(self, t: f64, per_step: f64, last: usize) -> usize {
        let x = (t - self.start_s) / self.step_s * per_step;
        if x > 0.0 { (x as usize).min(last) } else { 0 }
    }

    fn step_at(self, t: f64) -> usize {
        self.point(t, 1.0, MAX_GRID_STEPS)
    }

    fn weather_at(self, t: f64) -> usize {
        self.point(t + self.step_s / 4.0, 2.0, 2 * MAX_GRID_STEPS)
    }
}

/// What the race being run shares whatever our move (see [`Simulator`]): the weather on a fixed
/// time grid, the 8-draw look-ahead wetness continuations at each grid step, our class's
/// look-aheads, and every other class's once-per-race trajectories
#[derive(Default)]
struct RaceCache {
    /// The race it's for
    race_id: Option<u64>,
    /// The grid's step (s): the reference lap at the root. Infinite when that isn't a usable
    /// number, so the root's weather holds
    step_s: f64,
    /// When the grid starts (s since the start): the root's first crossing of the line
    start_s: f64,
    /// Laps to the flag the look-ahead covers at the grid's start
    horizon: usize,
    /// The weather every half step
    weather: Vec<WeatherState>,
    /// Cached 8-draw continuation wetness-knot curves per grid step, shared across classes
    ahead_steps: Vec<Option<CachedSteps>>,
    /// Our class's look-ahead at each step
    ahead: Vec<Option<GridAhead>>,
    /// All other-class cars' on-track trajectories for `race_id`
    other_tracks: Vec<OtherCarTrack>,
    /// Reused per-class look-ahead buffer while rolling out other classes in [`Self::start`]
    other_ahead: Vec<Option<GridAhead>>,
    /// Reused per-pass scratch while rolling out other classes in [`Self::start`]
    other_scratch: Scratch,
}

/// The look-ahead at one step of the grid
struct GridAhead {
    lookahead: SharedLookahead,
    /// The reference lap (s) at the weather there: a timed race's laps to the flag are read from
    /// the clock over it, which errs long, towards more fuel
    ref_lap_s: f64,
}

/// Extends `weather` on `grid` through `point` on each step's keyed weather stream
fn fill_weather_grid(
    weather: &mut Vec<WeatherState>,
    grid: GridSpec,
    env: &Env,
    seed: &RaceSeedBundle,
    point: usize,
) {
    while weather.len() <= point {
        let k = weather.len();
        let mut next = weather[k - 1].clone();
        let mut rng = KeyedRng::new(seed.race_id, 0, k as u32, RngPurpose::Weather);
        advance(
            env.weather_model,
            env.forecast,
            &seed.scenario,
            &mut next,
            grid.step_s / 2.0,
            &mut rng,
        );
        weather.push(next);
    }
}

/// Computes and caches the 8-draw wetness-knot continuations at grid `step` once for all classes
fn fill_ahead_steps<'a>(
    weather: &mut Vec<WeatherState>,
    ahead_steps: &'a mut Vec<Option<CachedSteps>>,
    grid: GridSpec,
    env: &Env,
    seed: &RaceSeedBundle,
    step: usize,
) -> &'a CachedSteps {
    if ahead_steps.get(step).is_none_or(Option::is_none) {
        fill_weather_grid(weather, grid, env, seed, 2 * step);
        if ahead_steps.len() <= step {
            ahead_steps.resize_with(step + 1, || None);
        }
        let w = &weather[2 * step];
        let ref_lap_s = env.ref_lap_s(seed.draw_idx, w);
        let laps = grid
            .horizon
            .saturating_sub((step as f64 / HORIZON_SHARE) as usize)
            .max(1)
            .min(MAX_LAPS_AHEAD);
        let (steps, skipped) = SharedLookahead::compute_steps(
            env.weather_model,
            env.forecast,
            &seed.scenario,
            w,
            laps,
            ref_lap_s,
            env.full_tank_laps,
            &mut KeyedRng::new(seed.race_id, 0, step as u32, RngPurpose::Lookahead),
        );
        ahead_steps[step] = Some((ref_lap_s, steps, skipped));
    }
    ahead_steps[step].as_ref().expect("steps just filled")
}

/// Fastest clear lap (s) of a class (when `vehicle_id` is `None`) or of `vehicle_id` over
/// `compounds` in `weather`, fresh and empty
fn fresh_ref_lap_s(
    cal: &FittedCalibration,
    vehicle_id: Option<i64>,
    compounds: &[Compound],
    weather_model: &WeatherFitted,
    draw_idx: usize,
    weather: &WeatherState,
) -> f64 {
    compounds
        .iter()
        .map(|compound| {
            let lap = LapConditions {
                compound,
                wetness: weather.wetness(&weather_model.water),
                tyre_age: 0.0,
                load: 0.0,
                faster_passed_by: 0.0,
                slower_passed: 0.0,
                track_c: weather.track_c,
            };
            match vehicle_id {
                Some(id) => cal.lap_time_s(draw_idx, id, &lap),
                None => cal.class_lap_time_s(draw_idx, &lap),
            }
        })
        .fold(f64::INFINITY, f64::min)
}

/// Fastest clear lap (s) of a class over `compounds` in `weather`, fresh and empty
fn class_ref_lap_s(
    cal: &FittedCalibration,
    compounds: &[Compound],
    weather_model: &WeatherFitted,
    draw_idx: usize,
    weather: &WeatherState,
) -> f64 {
    fresh_ref_lap_s(cal, None, compounds, weather_model, draw_idx, weather)
}

/// Collects unique compounds across `extra` and every car's tyres on `root`
fn collect_compounds(extra: &[Compound], root: &RaceState) -> Vec<Compound> {
    let mut compounds: Vec<Compound> = Vec::new();
    for compound in extra.iter().chain(
        root.cars
            .iter()
            .flat_map(|c| c.tyres.iter().map(|t| &t.compound)),
    ) {
        if !compounds
            .iter()
            .any(|known| known.name.eq_ignore_ascii_case(&compound.name))
        {
            compounds.push(compound.clone());
        }
    }
    compounds
}

/// Resamples our-class wetness-knot `steps` (spaced at `our_lap_s`) onto `other_lap_s`
fn resample_steps(
    steps: &[[f64; KNOT_COUNT]],
    our_lap_s: f64,
    other_lap_s: f64,
    other_laps: usize,
    skipped: bool,
) -> Vec<[f64; KNOT_COUNT]> {
    if skipped
        || steps.len() <= 1
        || !(our_lap_s > 0.0 && our_lap_s.is_finite())
        || !(other_lap_s > 0.0 && other_lap_s.is_finite())
    {
        return steps.to_vec();
    }
    let target = ((steps.len() as f64 * our_lap_s / other_lap_s).ceil() as usize)
        .clamp(1, MAX_LOOKAHEAD_LAPS)
        .min(other_laps.max(1));
    let last = steps.len() - 1;
    (0..target)
        .map(|j| {
            let idx = (((j as f64 + 0.5) * other_lap_s / our_lap_s - 0.5)
                .round()
                .max(0.0) as usize)
                .min(last);
            steps[idx]
        })
        .collect()
}

/// Fills one grid step's look-ahead for either our class (`our_id: Some`) or another class (`None`)
#[allow(clippy::too_many_arguments)]
fn fill_class_ahead(
    weather: &mut Vec<WeatherState>,
    ahead_steps: &mut Vec<Option<CachedSteps>>,
    ahead: &mut Vec<Option<GridAhead>>,
    grid: GridSpec,
    env: &Env,
    class_cal: &FittedCalibration,
    class_compounds: &[Compound],
    class_step_s: f64,
    class_horizon: usize,
    our_id: Option<i64>,
    seed: &RaceSeedBundle,
    step: usize,
) {
    if ahead.get(step).is_some_and(Option::is_some) {
        return;
    }
    let (our_ref_lap_s, cached_steps, skipped) = {
        let cached = fill_ahead_steps(weather, ahead_steps, grid, env, seed, step);
        (cached.0, cached.1.clone(), cached.2)
    };
    if ahead.len() <= step {
        ahead.resize_with(step + 1, || None);
    }
    let w = &weather[2 * step];
    let elapsed_class_steps = if our_id.is_some() || step == 0 {
        step as f64
    } else if class_step_s > 0.0 && class_step_s.is_finite() && grid.step_s.is_finite() {
        step as f64 * grid.step_s / class_step_s
    } else {
        step as f64
    };
    let laps = class_horizon
        .saturating_sub((elapsed_class_steps / HORIZON_SHARE) as usize)
        .max(1)
        .min(MAX_LAPS_AHEAD);
    let (ref_lap_s, steps) = if our_id.is_some() {
        (our_ref_lap_s, cached_steps)
    } else {
        let other_ref = class_ref_lap_s(class_cal, class_compounds, env.weather_model, seed.draw_idx, w);
        let resampled = resample_steps(&cached_steps, our_ref_lap_s, other_ref, laps, skipped);
        (other_ref, resampled)
    };
    let lookahead = SharedLookahead::from_steps(
        class_cal,
        seed.draw_idx,
        our_id,
        w,
        laps,
        class_compounds,
        steps,
        skipped,
    );
    ahead[step] = Some(GridAhead {
        lookahead,
        ref_lap_s,
    });
}

impl RaceCache {
    fn grid(&self) -> GridSpec {
        GridSpec {
            step_s: self.step_s,
            start_s: self.start_s,
            horizon: self.horizon,
        }
    }

    /// Starts over for `seed`'s race, unless it's the one kept. When `env.other_classes` is
    /// non-empty, rolls out each other class once on the shared weather timeline
    fn start(&mut self, env: &Env, seed: &RaceSeedBundle) {
        if self.race_id == Some(seed.race_id) {
            return;
        }
        let root = &env.root;
        let ref_lap_s = env.ref_lap_s(seed.draw_idx, &root.weather);
        self.race_id = Some(seed.race_id);
        self.step_s = if ref_lap_s > 0.0 && ref_lap_s.is_finite() {
            ref_lap_s
        } else {
            f64::INFINITY
        };
        let first_s = root
            .cars
            .iter()
            .map(|car| car.race_time_s)
            .filter(|t| t.is_finite())
            .fold(f64::INFINITY, f64::min);
        self.start_s = if first_s.is_finite() { first_s } else { 0.0 };
        self.horizon = root.horizon_laps(ref_lap_s);
        self.weather.clear();
        self.weather.push(root.weather.clone());
        self.ahead_steps.clear();
        self.ahead.clear();
        self.other_tracks.clear();
        if !env.other_classes.is_empty() {
            self.rollout_other_classes(env, seed);
        }
    }

    /// Simulates every other active class once for `seed.race_id`, populating `self.other_tracks`
    fn rollout_other_classes(&mut self, env: &Env, seed: &RaceSeedBundle) {
        let grid = self.grid();
        let RaceCache {
            weather,
            ahead_steps,
            other_tracks,
            other_ahead,
            other_scratch,
            ..
        } = self;
        for other in env.other_classes {
            if other.root.cars.is_empty() {
                continue;
            }
            let compounds = collect_compounds(&other.compounds, &other.root);
            let mut other_root = other.root.clone();
            other_root.settle_flag();
            let raw_step = class_ref_lap_s(
                &other.cal,
                &compounds,
                env.weather_model,
                seed.draw_idx,
                &other_root.weather,
            );
            let other_step_s = if raw_step > 0.0 && raw_step.is_finite() {
                raw_step
            } else {
                FALLBACK_OTHER_STEP_S
            };
            let other_horizon = other_root.horizon_laps(other_step_s);
            let other_seed = seed.for_other_class(&other.class, &other.cal);

            let mut state = other_root.clone();
            let laps_left = other_root.leader_laps_left(other_step_s) + 1;
            for rival in &other_seed.rivals {
                if let Some(car) = state
                    .cars
                    .iter_mut()
                    .find(|car| !car.is_us && car.vehicle_id == rival.vehicle_id)
                {
                    rival.apply(car, laps_left);
                }
            }
            let root_wetness = state.weather.wetness(&env.weather_model.water);
            let mut tracks = Vec::with_capacity(state.cars.len());
            for car in &mut state.cars {
                // Defensive: other-class lookaheads omit the player table (`our_id: None`)
                car.is_us = false;
                if car.pending_outlap_s.is_some() {
                    // Already completing a pit stop at root: ensure post-stop fuel, fresh intact
                    // tyres, and cleared damage/compound debt so it won't immediately double-pit
                    // on its out-lap, and emit no pre-exit on-track lap.
                    let target = car
                        .tank
                        .min(fuel_for_laps(laps_left.max(1), car.burn_per_lap));
                    car.fuel = car.fuel.max(target);
                    car.heavy_damage = false;
                    car.parts_detached = false;
                    car.damage_residual_s = 0.0;
                    car.must_change_off = [None, None, None, None];
                    for tyre in &mut car.tyres {
                        tyre.flat = false;
                        tyre.detached = false;
                        tyre.laps = 0.0;
                        if tyre.tread_pct.is_some() {
                            tyre.tread_pct = Some(100.0);
                        }
                    }
                    tracks.push(OtherCarTrack::default());
                } else {
                    let cond = SetConditions {
                        tyres: &car.tyres,
                        wetness: root_wetness,
                        load: non_neg(car.fuel),
                        faster_passed_by: 0.0,
                        slower_passed: 0.0,
                        track_c: state.weather.track_c,
                    };
                    let est = other.cal.set_lap_time_s(seed.draw_idx, car.vehicle_id, &cond);
                    let root_lap_s = if est > 0.0 && est.is_finite() {
                        est
                    } else {
                        other_step_s
                    };
                    tracks.push(OtherCarTrack {
                        laps: vec![OtherLap {
                            start_s: car.race_time_s - root_lap_s,
                            arrival_s: car.race_time_s,
                        }],
                    });
                }
            }

            other_ahead.clear();
            other_scratch.prev_lap.clear();
            other_scratch.root_pitted.clear();
            let root_leader_laps = state.leader_laps();
            let mut passes = 0;
            while passes < MAX_SIM_PASSES
                && state.leader_laps().saturating_sub(root_leader_laps) < MAX_SIM_LAPS as u32
                && !state.finished()
            {
                step_class_lap(
                    env,
                    &other.cal,
                    &other_root,
                    &compounds,
                    other_step_s,
                    other_horizon,
                    None,
                    grid,
                    weather,
                    ahead_steps,
                    other_ahead,
                    &[],
                    other_scratch,
                    &mut state,
                    &other_seed,
                    &Move::StayOut,
                    &mut KeepDefault,
                );
                passes += 1;
                for (j, track) in tracks.iter_mut().enumerate() {
                    if other_scratch.runs_track[j] {
                        let start_s = other_scratch.start[j];
                        let arrival_s = other_scratch.arrival[j];
                        if arrival_s > start_s && start_s.is_finite() && arrival_s.is_finite() {
                            track.laps.push(OtherLap { start_s, arrival_s });
                        }
                    }
                }
            }
            other_tracks.extend(tracks);
        }
    }

    /// The weather point nearest `t`
    fn weather_at(&self, t: f64) -> usize {
        self.grid().weather_at(t)
    }

    /// Draws the weather on to point `point`, half a step at a time, each on its own keyed
    /// stream
    fn fill_weather(&mut self, env: &Env, seed: &RaceSeedBundle, point: usize) {
        let grid = self.grid();
        fill_weather_grid(&mut self.weather, grid, env, seed, point);
    }
}

impl Env<'_> {
    /// The reference lap (s) in `weather`: the class's fastest clear lap over the look-ahead's
    /// compounds, fresh and empty. Infinite with none
    fn ref_lap_s(&self, draw_idx: usize, weather: &WeatherState) -> f64 {
        class_ref_lap_s(
            self.cal,
            &self.compounds,
            self.weather_model,
            draw_idx,
            weather,
        )
    }
}

/// The full-field simulator for one root (2.2): runs a race from the root and a root move on a
/// [`RaceSeedBundle`]. Every random draw is keyed by `(race, car, lap, purpose)`, a car's laps
/// counted from its root lap, so two moves on one seed diverge only by what the moves change.
///
/// The field runs a pass at a time, each car in it running one lap: its stop at the line, then
/// the lap to the next. The root has each car at the end of its lap in progress, so a car behind
/// the class leader that hasn't reached the line since the leader did is a lap count short of
/// it though on its lap. While any car reaches the line before the leader, a pass runs only
/// those; then every car's next crossing follows the leader's within about a lap, so cars on
/// one lap count are on one lap of the race and a pass runs the whole field. (Pace and stops
/// can split a pair across the leader's crossing again, which the next pass mends.) The flag
/// falls as a car first completes the race's laps, or as the leader crosses the line once the
/// clock has run out (and once more on an extra lap); each car finishes at its first crossing
/// at or after it, where the class is ordered by laps, then time.
///
/// The weather runs on a fixed time grid from the root's first crossing of the line, a step of
/// the class's fastest clear lap at the root (fresh, empty), and drawn every half step: a lap
/// reads the weather nearest its middle, a stop decision the look-ahead at the last step before
/// its line. Nothing on the grid depends on our move, so the simulator draws it with the first
/// move run on a seed and keeps it for the others: run every move on a seed before the next
/// seed, as only the last race's is kept
pub struct Simulator<'a> {
    env: Env<'a>,
    cache: RaceCache,
    scratch: Scratch,
}

impl<'a> Simulator<'a> {
    /// The simulator for `root`, with `mountable` the compounds we can fit
    pub fn new(
        cal: &'a FittedCalibration,
        weather_model: &'a WeatherFitted,
        forecast: &'a Forecast,
        root: &RaceState,
        mountable: &[Compound],
    ) -> Self {
        let compounds = collect_compounds(mountable, root);
        let us = root.our_car();
        let mut root = root.clone();
        root.settle_flag();
        Self {
            env: Env {
                cal,
                weather_model,
                forecast,
                compounds,
                our_id: us.map_or(-1, |car| car.vehicle_id),
                full_tank_laps: us.map_or(0, |car| laps_of(car.tank, car.burn_per_lap)),
                root,
                other_classes: &[],
                orders: DriverStrategyOrders::default(),
                root_stint: 1,
                root_stint_start_lap: 1,
                custom_fuel: None,
                fuel_profile: None,
            },
            cache: RaceCache::default(),
            scratch: Scratch::default(),
        }
    }

    /// Attaches other active racing classes to simulate once per `race_id` in [`RaceCache`]
    pub fn with_other_classes(mut self, other_classes: &'a [OtherClassModel]) -> Self {
        self.env.other_classes = other_classes;
        self
    }

    /// Applies driver strategy orders for `root_stint` to our car (`is_us`).
    pub fn with_orders(mut self, orders: DriverStrategyOrders, root_stint: u32) -> Self {
        self.env.root_stint = root_stint.max(1);
        if let Some(us) = self.env.root.our_car() {
            let margin =
                LapContext::clamp_fuel_margin(orders.fuel_margin_laps, us.tank, us.burn_per_lap);
            self.env.full_tank_laps = laps_of_with_margin(us.tank, us.burn_per_lap, margin);
        }
        self.env.orders = orders;
        self
    }

    /// Sets the 1-based race lap on which our root stint started (`1` for stint 1).
    pub fn with_stint_start_lap(mut self, start_lap: u32) -> Self {
        self.env.root_stint_start_lap = start_lap.max(1);
        self
    }

    /// Applies a read-only fuel schedule override for the current stint (`score_custom_plan`).
    pub fn with_custom_fuel(mut self, schedule: Option<orders::StintFuelSchedule>) -> Self {
        self.env.custom_fuel = schedule;
        self
    }

    /// Attaches the car/track [`FuelSaveProfile`] so simulated saving stints pay `Δt(save_pct, η)`.
    pub fn with_fuel_profile(mut self, profile: Option<FuelSaveProfile>) -> Self {
        self.env.fuel_profile = profile;
        self
    }

    /// One race from the root: `root_move` at the end of our root lap, then the default policy
    /// through `hook`, until every car has reached the flag, we run dry, or [`MAX_SIM_LAPS`]
    /// passes have run. The seed's rivals' hidden fuel, burn and tyre age replace the root's.
    /// Without a car of ours there's nothing to run
    pub fn simulate_from_root(
        &mut self,
        root_move: &Move,
        seed: &RaceSeedBundle,
        hook: &mut dyn DecisionHook,
    ) -> RaceOutcome {
        let root = &self.env.root;
        let mut outcome = RaceOutcome {
            class_position: 0,
            class_size: root.cars.len(),
            laps_completed: 0,
            total_time_s: 0.0,
            our_crossings_s: Vec::new(),
            ran_dry: false,
            ran_out_of_tyres: false,
            reached_flag: false,
            rival_first_stops: Vec::new(),
            our_root_boxed: false,
            our_later_stops: Vec::new(),
            rain_reached_level2_by_lap: None,
            rival_ahead_pitted_lap1: false,
            outlap_slower_passed: 0,
            outlap_blocked_laps: 0,
        };
        let Some(us) = root.cars.iter().position(|car| car.is_us) else {
            return outcome;
        };
        let mut state = root.clone();
        self.scratch.prev_lap.clear();
        self.scratch.root_pitted.clear();
        self.scratch.our_stint = self.env.root_stint;
        self.scratch.our_stint_start_lap = self.env.root_stint_start_lap;
        self.scratch.our_stint_is_final = None;
        self.cache.start(&self.env, seed);
        // A lap more than the clock gives the leader: a timed race can run one longer
        let laps_left = root.leader_laps_left(self.cache.step_s) + 1;
        for rival in &seed.rivals {
            if let Some(car) = state
                .cars
                .iter_mut()
                .find(|car| !car.is_us && car.vehicle_id == rival.vehicle_id)
            {
                rival.apply(car, laps_left);
            }
        }
        let ahead = car_ahead_of_us(&state);
        outcome.our_crossings_s.push(state.cars[us].race_time_s);
        if self.rain_level_at(seed, state.cars[us].race_time_s) >= 2 {
            outcome.rain_reached_level2_by_lap = Some(0);
        }

        let root_leader_laps = state.leader_laps();
        let mut passes = 0;
        let mut our_root_boxed = false;
        let mut counting_outlap_block = false;
        while passes < MAX_SIM_PASSES
            && state.leader_laps().saturating_sub(root_leader_laps) < MAX_SIM_LAPS as u32
            && !state.finished()
        {
            let lap = self.step_lap(&mut state, seed, root_move, hook);
            passes += 1;
            for (i, service) in self.scratch.services.iter().enumerate() {
                let Some(service) = service else {
                    continue;
                };
                let car = &state.cars[i];
                let lap_idx = self
                    .own_lap(i, car)
                    .saturating_sub(u32::from(self.scratch.runs_track[i]))
                    as usize;
                if car.is_us {
                    if lap_idx == 0 {
                        our_root_boxed = true;
                    } else {
                        outcome.our_later_stops.push(OurStopTrace {
                            lap_idx,
                            service: service.clone(),
                            compound: car.compound().clone(),
                        });
                    }
                } else if !outcome
                    .rival_first_stops
                    .iter()
                    .any(|stop| stop.vehicle_id == car.vehicle_id)
                {
                    outcome.rival_first_stops.push(RivalStopTrace {
                        vehicle_id: car.vehicle_id,
                        lap_idx,
                        compound: car.compound().clone(),
                    });
                }
                if lap_idx == 0 && ahead == Some(car.vehicle_id) {
                    outcome.rival_ahead_pitted_lap1 = true;
                }
            }
            if self.scratch.runs_track[us]
                && outcome.rain_reached_level2_by_lap.is_none()
                && self.rain_level_at(seed, state.cars[us].race_time_s) >= 2
            {
                outcome.rain_reached_level2_by_lap =
                    Some(self.own_lap(us, &state.cars[us]) as usize);
            }
            if lap.ran_dry {
                outcome.ran_dry = true;
                outcome.ran_out_of_tyres = lap.ran_out_of_tyres;
                break;
            }
            if self.scratch.runs_track[us] {
                outcome.our_crossings_s.push(state.cars[us].race_time_s);
                if our_root_boxed {
                    let our_own = self.own_lap(us, &state.cars[us]);
                    if our_own == 1 {
                        outcome.outlap_slower_passed = self.scratch.slower_passed[us];
                        if self.scratch.blocked[us] {
                            outcome.outlap_blocked_laps = 1;
                            counting_outlap_block = true;
                        }
                    } else if our_own == 2 && !counting_outlap_block && self.scratch.blocked[us] {
                        // Emerged a few seconds behind a slower train on the out-lap and caught it
                        // on the first flying lap after pit exit
                        outcome.outlap_blocked_laps = 1;
                        counting_outlap_block = true;
                    } else if counting_outlap_block {
                        if self.scratch.blocked[us] {
                            outcome.outlap_blocked_laps += 1;
                        } else {
                            counting_outlap_block = false;
                        }
                    }
                }
            }
        }
        outcome.our_root_boxed = our_root_boxed;
        outcome.reached_flag = !outcome.ran_dry && state.finished();
        let our = &state.cars[us];
        let ahead_of_us = state
            .cars
            .iter()
            .filter(|car| !car.is_us && runs_ahead(car, our))
            .count();
        outcome.class_position = if outcome.ran_dry {
            outcome.class_size
        } else {
            ahead_of_us + 1
        };
        outcome.laps_completed = our.laps;
        outcome.total_time_s = our.race_time_s;
        outcome
    }

    /// Runs one pass (2.2) over the cars that reach the line before [`RaceState::until_s`]: the
    /// rivals' stops at the line by score-and-react, then ours (`root_move` at the end of our
    /// root lap, else the default policy through `hook`), a conditional move resolved against
    /// its target's stop at its line, and new tyres forced on a flat or detached wheel; then the
    /// next lap for each in track order, its stop's loss put before it, a car that would pass
    /// the one ahead on its lap count rolling against the passing chance; then fuel, tyres,
    /// wear, damage, the clock and the weather. Our burn is the calibration's for the lap, so
    /// the stop's fill and the fuel rule read the burn the lap uses
    pub fn step_lap(
        &mut self,
        state: &mut RaceState,
        seed: &RaceSeedBundle,
        root_move: &Move,
        hook: &mut dyn DecisionHook,
    ) -> LapResult {
        if self.cache.race_id != Some(seed.race_id) {
            self.scratch.prev_lap.clear();
            self.scratch.root_pitted.clear();
            self.scratch.our_stint = self.env.root_stint;
            self.scratch.our_stint_start_lap = self.env.root_stint_start_lap;
            self.scratch.our_stint_is_final = None;
        }
        if self.scratch.our_stint == 0 {
            self.scratch.our_stint = self.env.root_stint;
        }
        if self.scratch.our_stint_start_lap == 0 {
            self.scratch.our_stint_start_lap = self.env.root_stint_start_lap;
        }
        self.cache.start(&self.env, seed);
        let grid = self.cache.grid();
        let Self {
            env,
            cache,
            scratch,
        } = self;
        let RaceCache {
            weather,
            ahead_steps,
            ahead,
            other_tracks,
            ..
        } = cache;
        step_class_lap(
            env,
            env.cal,
            &env.root,
            &env.compounds,
            grid.step_s,
            grid.horizon,
            Some(env.our_id),
            grid,
            weather,
            ahead_steps,
            ahead,
            other_tracks,
            scratch,
            state,
            seed,
            root_move,
            hook,
        )
    }

    /// The rain's level at the weather point nearest `t`
    fn rain_level_at(&mut self, seed: &RaceSeedBundle, t: f64) -> u8 {
        let point = self.cache.weather_at(t);
        self.cache.fill_weather(&self.env, seed, point);
        self.cache.weather[point].level
    }

    /// Car `i`'s laps since the root
    fn own_lap(&self, i: usize, car: &CarSimState) -> u32 {
        car.laps
            .saturating_sub(self.env.root.cars.get(i).map_or(0, |root| root.laps))
    }
}

/// Maximum final-stint fuel/VE stretch (%) simulated rivals may use to skip a late splash.
const RIVAL_MAX_STRETCH_SAVE_PCT: f64 = 4.0;
/// Fallback LiCo lap-time penalty (s per % saved) for stretching rivals when `fuel_profile` is absent.
const RIVAL_FALLBACK_SAVE_COST_S_PER_PCT: f64 = 0.06;

/// Applies a modest final-stint fuel/VE stretch (`<= RIVAL_MAX_STRETCH_SAVE_PCT`) to a simulated
/// rival when that avoids a late splash-and-dash, resetting to unstretched `base_burn` otherwise.
fn apply_rival_stretch(
    car: &mut CarSimState,
    base_burn: f64,
    laps_left: usize,
    is_root_lap: bool,
    fuel_profile: Option<&FuelSaveProfile>,
    eta: f64,
) {
    car.burn_per_lap = base_burn;
    car.active_save = None;
    if car.is_us
        || laps_left == 0
        || car.heavy_damage
        || car.parts_detached
        || car.owes()
        || (is_root_lap && car.pit_requested)
    {
        return;
    }
    if let Some(pct) = required_save_pct_for_laps(car.fuel, base_burn, laps_left, FUEL_MARGIN_LAPS)
        && pct > 1e-3
        && pct <= RIVAL_MAX_STRETCH_SAVE_PCT
    {
        car.burn_per_lap = base_burn * (1.0 - pct / 100.0);
        let lap_cost_s = match fuel_profile {
            Some(p) if p.s_max > 1e-4 => profile_lap_cost(Some(p), pct, eta),
            _ => pct * RIVAL_FALLBACK_SAVE_COST_S_PER_PCT,
        };
        car.active_save = Some(ActiveSave {
            plan: StintFuelPlan::new(),
            save_pct: pct,
            lap_cost_s,
        });
    }
}

/// Runs one chronological wave for a single class — either our class (with `our_id: Some` and
/// `other_tracks` populated from [`RaceCache::other_tracks`]) or another active class rolled out
/// inside [`RaceCache::start`] (`our_id: None`, `other_tracks: &[]`).
#[allow(clippy::too_many_arguments)]
fn step_class_lap(
    env: &Env,
    cal: &FittedCalibration,
    class_root: &RaceState,
    class_compounds: &[Compound],
    class_step_s: f64,
    class_horizon: usize,
    our_id: Option<i64>,
    grid: GridSpec,
    weather: &mut Vec<WeatherState>,
    ahead_steps: &mut Vec<Option<CachedSteps>>,
    ahead: &mut Vec<Option<GridAhead>>,
    other_tracks: &[OtherCarTrack],
    scratch: &mut Scratch,
    state: &mut RaceState,
    seed: &RaceSeedBundle,
    root_move: &Move,
    hook: &mut dyn DecisionHook,
) -> LapResult {
    let Scratch {
        in_wave,
        was_pending_outlap,
        runs_track,
        blocked,
        slower_passed,
        catch_candidates,
        left,
        services,
        pitted,
        start,
        lap_s,
        arrival,
        wetness,
        order,
        done,
        prev_lap,
        root_pitted,
        our_stint,
        our_stint_start_lap,
        our_stint_is_final,
    } = scratch;
    let (race_id, draw) = (seed.race_id, seed.draw_idx);
    let n = state.cars.len();
    if prev_lap.len() != n {
        prev_lap.clear();
        prev_lap.resize(n, None);
    }
    if root_pitted.len() != n {
        root_pitted.clear();
        root_pitted.resize(n, false);
    }
    let flag_s = state.flag_s();
    let leader_s = state.leader_time_s();
    let wave_step_s = if leader_s.is_finite() {
        let lp = grid.weather_at(leader_s);
        fill_weather_grid(weather, grid, env, seed, lp);
        let live_step =
            class_ref_lap_s(cal, class_compounds, env.weather_model, draw, &weather[lp]);
        if live_step > 0.0 && live_step.is_finite() {
            live_step
        } else {
            class_step_s
        }
    } else {
        class_step_s
    };
    let until = state.until_s(wave_step_s);
    let mid_lap = |t: f64| grid.weather_at(t + wave_step_s / 2.0);
    in_wave.clear();
    was_pending_outlap.clear();
    for car in &state.cars {
        let pending = car.pending_outlap_s.is_some();
        let active = car.wave_time_s() < until || (flag_s.is_some() && pending);
        in_wave.push(active);
        was_pending_outlap.push(active && pending);
    }
    let decides = |i: usize| in_wave[i] && !was_pending_outlap[i];
    let own_lap = |i: usize, car: &CarSimState| {
        car.laps
            .saturating_sub(class_root.cars.get(i).map_or(0, |root| root.laps))
    };

    // What each decision reads: the look-ahead at its line, and its laps to the flag
    for (i, car) in state.cars.iter().enumerate() {
        if decides(i) {
            fill_class_ahead(
                weather,
                ahead_steps,
                ahead,
                grid,
                env,
                cal,
                class_compounds,
                class_step_s,
                class_horizon,
                our_id,
                seed,
                grid.step_at(car.race_time_s),
            );
        }
    }
    let ahead_at = |t: f64| -> &GridAhead {
        ahead[grid.step_at(t)]
            .as_ref()
            .expect("the step was filled before the decision")
    };
    left.clear();
    left.extend(state.cars.iter().enumerate().map(|(i, car)| {
        if decides(i) {
            state.laps_left(car, ahead_at(car.race_time_s).ref_lap_s)
        } else {
            0
        }
    }));
    // Our burn on the lap ahead, at the weather halfway round it
    let us = state
        .cars
        .iter()
        .position(|car| car.is_us)
        .filter(|&i| decides(i));
    let our_wetness = us.map(|i| {
        let point = mid_lap(state.cars[i].race_time_s);
        fill_weather_grid(weather, grid, env, seed, point);
        weather[point].wetness(&env.weather_model.water)
    });
    let our_to_flag_margin = env
        .orders
        .fuel_margin_laps
        .filter(|m| m.is_finite() && *m >= 0.0);
    let mut apply_our_stint_state = |car: &mut CarSimState,
                                     compound: &Compound,
                                     wetness: f64,
                                     stint: u32,
                                     race_lap: u32,
                                     stint_lap: u32,
                                     remaining_laps: usize,
                                     load_hint: f64,
                                     plan_opt: Option<StintFuelPlan>,
                                     to_flag_clears_save: bool|
     -> bool {
        let base = non_neg(cal.use_per_lap(draw, car.vehicle_id, compound, wetness));
        let push_margin = LapContext::clamp_fuel_margin(env.orders.fuel_margin_laps, car.tank, base);
        let is_final = match *our_stint_is_final {
            Some((latched, flag)) if latched == stint => flag,
            _ => {
                let computed = if stint == env.root_stint {
                    remaining_laps <= laps_of_with_margin(load_hint * 1.15, base, push_margin)
                } else if let Some(final_sched) = &env.orders.final_stint_fuel
                    && final_sched.has_explicit_saving_from(1, 1)
                {
                    let (total_burn, final_lap_burn) =
                        final_sched.integrate_burn(1, remaining_laps.max(1) as u32, base);
                    let avg_burn = (total_burn / remaining_laps.max(1) as f64)
                        .min(base)
                        .max(base * 0.5);
                    let final_margin = LapContext::clamp_fuel_margin(
                        env.orders.fuel_margin_laps,
                        car.tank,
                        final_lap_burn.min(base).max(base * 0.5),
                    );
                    remaining_laps <= laps_of_with_margin(car.tank, avg_burn, final_margin)
                } else {
                    remaining_laps <= laps_of_with_margin(car.tank, base, push_margin)
                };
                *our_stint_is_final = Some((stint, computed));
                computed
            }
        };
        let schedule = if stint == env.root_stint {
            env.custom_fuel
                .as_ref()
                .unwrap_or_else(|| env.orders.resolve_stint_schedule(stint, is_final))
        } else {
            env.orders.resolve_stint_schedule(stint, is_final)
        };
        let (_, target) = schedule.resolve_at(race_lap, stint_lap);
        let (mut save_pct, active_plan, mut burn) = if to_flag_clears_save
            && matches!(target, StintFuelTarget::Auto { .. } | StintFuelTarget::Push)
            && fuel_for_laps_with_margin(remaining_laps, base, push_margin) <= car.tank
        {
            (0.0, None, base)
        } else {
            match target {
                StintFuelTarget::Push => {
                    // Plain `StayOut` has `plan_opt == None` (`0%` save). An explicit root-stint
                    // advisory `StayOutSave` carries a non-zero `plan.save_pct_at(...)`
                    // specifically to evaluate whether lifting `Push` avoids an extra pit stop.
                    let pct = if stint == env.root_stint && env.custom_fuel.is_none() {
                        plan_opt
                            .as_ref()
                            .map_or(0.0, |p| p.save_pct_at(stint, race_lap, stint_lap))
                    } else {
                        0.0
                    };
                    let burn = base * (1.0 - pct / 100.0);
                    (pct, plan_opt, burn)
                }
                StintFuelTarget::SavePct(p) => {
                    let pct = if p.is_finite() { p.clamp(0.0, 95.0) } else { 0.0 };
                    (pct, plan_opt, orders::effective_burn(target, base))
                }
                StintFuelTarget::TargetBurn(_) => {
                    let burn = orders::effective_burn(target, base);
                    let pct = if base > 0.0 && burn < base {
                        ((1.0 - burn / base) * 100.0).clamp(0.0, 95.0)
                    } else {
                        0.0
                    };
                    (pct, plan_opt, burn)
                }
                StintFuelTarget::Auto { .. } => {
                    let pct = plan_opt
                        .as_ref()
                        .map_or(0.0, |p| p.save_pct_at(stint, race_lap, stint_lap));
                    let burn = base * (1.0 - pct / 100.0);
                    (pct, plan_opt, burn)
                }
            }
        };
        // Dynamic push-when-banked recourse: Auto stop-cutting plans drop to 0% push once
        // current fuel + planned later full-tank push stints cover `remaining_laps` at the
        // banked margin, preserving `active_plan` on `car.active_save` in case a timed race
        // later stretches. Never applies to explicit driver schedules, custom_fuel, or BridgeToEvent.
        let allow_banked_clear = matches!(target, StintFuelTarget::Auto { .. })
            || (matches!(target, StintFuelTarget::Push)
                && stint == env.root_stint
                && env.custom_fuel.is_none());
        if allow_banked_clear
            && save_pct > 1e-3
            && let Some(plan) = &active_plan
            && plan.stop_saving_when_banked
        {
            let banked_margin = LapContext::clamp_fuel_margin(
                Some(push_margin + super::fuel_tracker::TARGET_BANKED_EXTRA_LAPS),
                car.tank,
                base,
            );
            let push_laps_here = laps_of_with_margin(load_hint, base, banked_margin);
            let later_stints_count = plan.by_stint.keys().filter(|&&s| s > stint).count();
            let later_stints_at_push =
                later_stints_count * laps_of_with_margin(car.tank, base, banked_margin);
            if push_laps_here.saturating_add(later_stints_at_push) >= remaining_laps {
                save_pct = 0.0;
                burn = base;
            }
        }
        car.burn_per_lap = burn;
        let lap_cost_s = profile_lap_cost(env.fuel_profile.as_ref(), save_pct, seed.eta);
        car.active_save = match active_plan {
            Some(plan) if plan.has_any_saving() || save_pct > 1e-3 => Some(ActiveSave {
                plan,
                save_pct,
                lap_cost_s,
            }),
            _ if save_pct > 1e-3 => Some(ActiveSave {
                plan: StintFuelPlan::single_stint(stint, save_pct),
                save_pct,
                lap_cost_s,
            }),
            _ => None,
        };
        is_final
    };
    let our_scheduled_burn_at = |base: f64,
                                 stint: u32,
                                 is_final: bool,
                                 race_lap: u32,
                                 stint_lap: u32,
                                 plan_opt: Option<&StintFuelPlan>|
     -> f64 {
        let schedule = if stint == env.root_stint {
            env.custom_fuel
                .as_ref()
                .unwrap_or_else(|| env.orders.resolve_stint_schedule(stint, is_final))
        } else {
            env.orders.resolve_stint_schedule(stint, is_final)
        };
        let (_, target) = schedule.resolve_at(race_lap, stint_lap);
        match target {
            StintFuelTarget::Push => {
                let pct = if stint == env.root_stint && env.custom_fuel.is_none() {
                    plan_opt.map_or(0.0, |p| p.save_pct_at(stint, race_lap, stint_lap))
                } else {
                    0.0
                };
                base * (1.0 - pct / 100.0)
            }
            StintFuelTarget::SavePct(_) | StintFuelTarget::TargetBurn(_) => {
                orders::effective_burn(target, base)
            }
            StintFuelTarget::Auto { .. } => {
                let pct = plan_opt.map_or(0.0, |p| p.save_pct_at(stint, race_lap, stint_lap));
                base * (1.0 - pct / 100.0)
            }
        }
    };
    let our_multi_phase_fuel_laps = |car: &CarSimState,
                                     compound: &Compound,
                                     wetness: f64,
                                     stint: u32,
                                     is_final: bool,
                                     start_race_lap: u32,
                                     start_stint_lap: u32,
                                     remaining_laps: usize|
     -> Option<usize> {
        let schedule = if stint == env.root_stint {
            env.custom_fuel
                .as_ref()
                .unwrap_or_else(|| env.orders.resolve_stint_schedule(stint, is_final))
        } else {
            env.orders.resolve_stint_schedule(stint, is_final)
        };
        let plan_opt = car.active_save.as_ref().map(|s| &s.plan);
        if !(schedule.is_multi_phase()
            || plan_opt.is_some_and(|p| p.is_multi_phase_in(stint)))
        {
            return None;
        }
        let base = non_neg(cal.use_per_lap(draw, car.vehicle_id, compound, wetness));
        if !(base.is_finite() && base > 0.0) {
            return None;
        }
        let fuel = non_neg(car.fuel);
        let mut used = 0.0;
        let mut laps_fit = 0usize;
        for d in 0..remaining_laps.min(MAX_SIM_LAPS) {
            let burn = non_neg(our_scheduled_burn_at(
                base,
                stint,
                is_final,
                start_race_lap.saturating_add(d as u32),
                start_stint_lap.saturating_add(d as u32),
                plan_opt,
            ));
            if burn <= 0.0 {
                return Some(remaining_laps);
            }
            let margin = LapContext::clamp_fuel_margin(env.orders.fuel_margin_laps, car.tank, burn);
            if used + burn + margin * burn <= fuel + 1e-9 {
                used += burn;
                laps_fit += 1;
            } else {
                break;
            }
        }
        Some(laps_fit)
    };
    let mut our_fuel_laps_now: Option<usize> = None;
    if let (Some(i), Some(wetness)) = (us, our_wetness) {
        let car = &mut state.cars[i];
        let compound = car.compound().clone();
        let root_lap = own_lap(i, car) == 0;
        let carried_plan = if root_lap {
            match root_move {
                Move::StayOutSave { plan, .. } => Some(plan.clone()),
                _ => car.active_save.as_ref().map(|s| s.plan.clone()),
            }
        } else {
            car.active_save.as_ref().map(|s| s.plan.clone())
        };
        let fuel = car.fuel;
        let race_lap = car.laps.saturating_add(1);
        let stint_lap = race_lap
            .saturating_sub((*our_stint_start_lap).max(1))
            .saturating_add(1);
        let cur_is_final = apply_our_stint_state(
            car,
            &compound,
            wetness,
            *our_stint,
            race_lap,
            stint_lap,
            left[i],
            fuel,
            carried_plan,
            false,
        );
        our_fuel_laps_now = our_multi_phase_fuel_laps(
            car,
            &compound,
            wetness,
            *our_stint,
            cur_is_final,
            race_lap,
            stint_lap,
            left[i],
        );
    }
    let rival_base_burn = |i: usize, vid: i64| -> f64 {
        seed.rivals
            .iter()
            .find(|r| r.vehicle_id == vid)
            .map(|r| r.burn_per_lap)
            .unwrap_or_else(|| class_root.cars[i].burn_per_lap)
    };
    for (i, car) in state.cars.iter_mut().enumerate() {
        if car.is_us || !decides(i) {
            continue;
        }
        let base_burn = rival_base_burn(i, car.vehicle_id);
        let is_root_lap = own_lap(i, car) == 0;
        apply_rival_stretch(
            car,
            base_burn,
            left[i],
            is_root_lap,
            env.fuel_profile.as_ref(),
            seed.eta,
        );
    }
    let ctx_of = |i: usize, car: &CarSimState| LapContext {
        cal,
        draw_idx: draw,
        lookahead: &ahead_at(car.race_time_s).lookahead,
        remaining_laps: left[i],
        lap_idx: own_lap(i, car) as usize,
        pit_window_open: state.pit_window_open(car.laps),
        inventory: &state.inventory,
        our_orders: (our_id.is_some() && car.is_us).then_some(&env.orders),
        stint_orders_active: our_id.is_some() && car.is_us && *our_stint == env.root_stint,
        our_fuel_laps: if car.is_us { our_fuel_laps_now } else { None },
    };

    // Stops at the line: the rivals' first, as a conditional move of ours reads them. A
    // service is built only for a stop the roll makes
    let cover_s = non_neg(seed.pit_costs.lane_loss_s);
    pitted.clear();
    pitted.extend((0..n).filter(|&i| state.cars[i].pitted_this_lap));
    services.clear();
    services.resize(n, None);
    for (i, car) in state.cars.iter().enumerate() {
        if car.is_us || !decides(i) {
            continue;
        }
        let cover = pitted
            .iter()
            .any(|&j| j != i && race_gap_s(&state.cars[j], car, class_step_s).abs() <= cover_s);
        let options = StopOptions::new(car, ctx_of(i, car));
        if let Some(chance) = rival_stop(&seed.stop_params, &options, cover) {
            let mut rng = KeyedRng::new(
                race_id,
                car.vehicle_id,
                own_lap(i, car),
                RngPurpose::RivalPit,
            );
            if rng.next_f64() < chance {
                let fit = options.best_now().1.unwrap_or(KEEP);
                services[i] = Some(options.service(&fit));
            }
        }
    }
    let mut our_move = Move::StayOut;
    if let Some(i) = us {
        let car = &state.cars[i];
        let ctx = ctx_of(i, car);
        let default_move = || DefaultPolicy::choose(car, ctx);
        let chosen = if ctx.lap_idx == 0 {
            root_move.clone()
        } else {
            hook.decide(state, ctx.lap_idx, default_move())
        };
        // Only read `services[j]` when the target is deciding its own root lap (`own_lap == 0`);
        // if it already decided its root lap on a prior wave, `root_pitted[j]` preserves that
        // decision even after a deferred pit exit clears `pitted_this_lap`, and `pit_requested`
        // covers a target behind us that hasn't reached S/F yet.
        let stops = |id: i64| {
            let target = state
                .cars
                .iter()
                .position(|c| !c.is_us && c.vehicle_id == id);
            target.is_some_and(|j| {
                let target_root_lap = own_lap(j, &state.cars[j]) == 0;
                if decides(j) && target_root_lap {
                    services[j].is_some()
                } else {
                    root_pitted[j] || (target_root_lap && state.cars[j].pit_requested)
                }
            })
        };
        our_move = resolve(chosen, stops);
        // A flat or detached wheel takes a tyre
        let off = |c: usize| car.tyres[c].flat || car.tyres[c].detached;
        let relieves = matches!(&our_move, Move::BoxNow(service)
            if (0..4).all(|c| !off(c) || service.tyres[c].is_some()));
        if (0..4).any(off) && !relieves {
            our_move = default_move();
        }
        if let Move::BoxNow(service) = &our_move {
            services[i] = Some(service.clone());
        }
    }

    // Seed `done` BEFORE `pit()` mutates cars so any root-lap estimate (`prev_lap[i]` missing)
    // reflects each car's pre-pit tyres, fuel, and damage. Every car entering this pass on track
    // (`pending_outlap_s.is_none()`) has a completed on-track lap ending at `car.race_time_s` —
    // including cars starting their next lap or deferring into pit lane on this pass. Read-only
    // entries are never mutated and interact whenever the car was physically ahead on track
    // (`prev_start_s <= start[car]`). Fill `weather` up to each root lap's midpoint before reading
    // so Pass 1 never depends on whether an earlier move already populated `RaceCache::weather`.
    done.clear();
    for (i, car) in state.cars.iter().enumerate() {
        if car.pending_outlap_s.is_some() {
            continue;
        }
        let cross_s = car.race_time_s;
        if let Some((ps, pa, pl)) = prev_lap[i]
            && (pa - cross_s).abs() < 1e-6
        {
            done.push(DoneEntry {
                car: i,
                arrival: pa,
                prev_start_s: ps,
                lap_s: pl,
                mutable: false,
                same_lap_root_laps: None,
            });
        } else {
            let p = grid.weather_at(cross_s - wave_step_s / 2.0);
            fill_weather_grid(weather, grid, env, seed, p);
            let w_state = &weather[p];
            let cond = SetConditions {
                tyres: &car.tyres,
                wetness: w_state.wetness(&env.weather_model.water),
                load: non_neg(car.fuel),
                faster_passed_by: 0.0,
                slower_passed: 0.0,
                track_c: w_state.track_c,
            };
            let est =
                cal.set_lap_time_s(draw, car.vehicle_id, &cond) + non_neg(car.damage_residual_s);
            let est = if est > 0.0 && est.is_finite() {
                est
            } else {
                wave_step_s
            };
            done.push(DoneEntry {
                car: i,
                arrival: cross_s,
                prev_start_s: cross_s - est,
                lap_s: est,
                mutable: false,
                same_lap_root_laps: Some(car.laps),
            });
        }
    }
    done.sort_unstable_by(|a, b| a.arrival.total_cmp(&b.arrival));

    // For `FuelTarget::ToFlag` in a running timed race, size against the faster of the class
    // reference lap and the leader's own fresh-empty lap (with `TIMED_TO_FLAG_PACE_MARGIN`) so
    // faster leader draws near an integer lap boundary don't leave a car a lap short for a late
    // splash-and-dash.
    let timed_leader_lap_s = match state.length {
        RaceLength::Timed { time_left_s, .. } if clock_running(time_left_s) => {
            let any_to_flag = services.iter().enumerate().any(|(i, s)| {
                decides(i)
                    && matches!(
                        s,
                        Some(PitServiceChoice {
                            fuel: FuelTarget::ToFlag,
                            ..
                        })
                    )
            });
            any_to_flag.then(|| {
                state
                    .leader()
                    .filter(|_| leader_s.is_finite())
                    .map(|leader| {
                        let lp = grid.weather_at(leader_s);
                        fresh_ref_lap_s(
                            cal,
                            Some(leader.vehicle_id),
                            class_compounds,
                            env.weather_model,
                            draw,
                            &weather[lp],
                        )
                    })
                    .filter(|t| t.is_finite() && *t > 0.0)
                    .unwrap_or(f64::INFINITY)
            })
        }
        _ => None,
    };

    // Each stop at the line, deferred pit exits, and when each running car sets off on track
    let mut ran_dry = false;
    runs_track.clear();
    runs_track.resize(n, false);
    start.clear();
    for (i, car) in state.cars.iter_mut().enumerate() {
        let mut sets_off_s = car.race_time_s;
        if was_pending_outlap[i] {
            sets_off_s = car
                .pending_outlap_s
                .take()
                .expect("was_pending_outlap implies pending_outlap_s");
            runs_track[i] = true;
        } else if decides(i) {
            if let Some(service) = &services[i] {
                let remaining = match (&service.fuel, timed_leader_lap_s) {
                    (FuelTarget::ToFlag, Some(leader_lap_s)) => {
                        let pace_s = ahead_at(car.race_time_s).ref_lap_s.min(leader_lap_s);
                        to_flag_laps(&state.length, car.race_time_s, leader_s, left[i], pace_s)
                    }
                    _ => left[i],
                };
                let mut next_stint_info: Option<(Compound, f64, u32, u32, bool)> = None;
                if !car.is_us {
                    car.burn_per_lap = rival_base_burn(i, car.vehicle_id);
                    car.active_save = None;
                } else if let Some(wetness) = our_wetness {
                    let next_compound = service
                        .tyres
                        .iter()
                        .flatten()
                        .next()
                        .map_or_else(|| car.compound().clone(), |fit| fit.compound.clone());
                    let carried_plan = service
                        .post_stop_plan
                        .clone()
                        .or_else(|| car.active_save.as_ref().map(|s| s.plan.clone()));
                    let to_flag_clears =
                        matches!(service.fuel, FuelTarget::ToFlag) && service.post_stop_plan.is_none();
                    let tank = car.tank;
                    let next_stint = *our_stint + 1;
                    let next_race_lap = car.laps.saturating_add(1);
                    let next_base =
                        non_neg(cal.use_per_lap(draw, car.vehicle_id, &next_compound, wetness));
                    let next_is_final = apply_our_stint_state(
                        car,
                        &next_compound,
                        wetness,
                        next_stint,
                        next_race_lap,
                        1,
                        remaining,
                        tank,
                        carried_plan,
                        to_flag_clears,
                    );
                    next_stint_info = Some((
                        next_compound,
                        next_base,
                        next_stint,
                        next_race_lap,
                        next_is_final,
                    ));
                }
                let inventory = &mut state.inventory;
                let (margin, to_flag_margin) = if car.is_us {
                    let saving = car.active_save.as_ref().is_some_and(|s| s.save_pct > 1e-3);
                    let raw = env
                        .orders
                        .fuel_margin_laps
                        .or(saving.then_some(DEFAULT_SAVE_CUSHION_LAPS));
                    let clamped = LapContext::clamp_fuel_margin(raw, car.tank, car.burn_per_lap);
                    (clamped, our_to_flag_margin.map(|_| clamped))
                } else {
                    (FUEL_MARGIN_LAPS, None)
                };
                // When our next stint has a multi-phase fuel schedule, integrate per-lap burn over
                // the stint for `ToFlag` and `ShortFillLaps` instead of pricing every lap at stint
                // lap 1's opening phase burn.
                let wanted_override = if let Some((_, next_base, next_stint, next_race_lap, next_is_final)) =
                    next_stint_info
                {
                    let next_sched = env.orders.resolve_stint_schedule(next_stint, next_is_final);
                    let next_plan = car.active_save.as_ref().map(|s| &s.plan);
                    let is_mp = next_sched.is_multi_phase()
                        || next_plan.is_some_and(|p| p.is_multi_phase_in(next_stint));
                    if is_mp {
                        match service.fuel {
                            FuelTarget::ToFlag => {
                                if remaining == 0 {
                                    Some(0.0)
                                } else {
                                    let mut total = 0.0;
                                    let mut last_burn = next_base;
                                    for d in 0..remaining.min(MAX_SIM_LAPS) {
                                        last_burn = non_neg(our_scheduled_burn_at(
                                            next_base,
                                            next_stint,
                                            next_is_final,
                                            next_race_lap.saturating_add(d as u32),
                                            1u32.saturating_add(d as u32),
                                            next_plan,
                                        ));
                                        total += last_burn;
                                    }
                                    let m = to_flag_margin
                                        .filter(|m| m.is_finite() && *m >= 0.0)
                                        .unwrap_or(
                                            TO_FLAG_FILL_MARGIN_LAPS as f64 + FUEL_MARGIN_LAPS,
                                        );
                                    Some(total + m * last_burn)
                                }
                            }
                            FuelTarget::ShortFillLaps(laps) => {
                                let laps_pos = non_neg(laps);
                                let full = (laps_pos.floor() as usize).min(MAX_SIM_LAPS);
                                let frac = laps_pos - full as f64;
                                let mut total = 0.0;
                                for d in 0..full {
                                    total += non_neg(our_scheduled_burn_at(
                                        next_base,
                                        next_stint,
                                        next_is_final,
                                        next_race_lap.saturating_add(d as u32),
                                        1u32.saturating_add(d as u32),
                                        next_plan,
                                    ));
                                }
                                let tail_burn = non_neg(our_scheduled_burn_at(
                                    next_base,
                                    next_stint,
                                    next_is_final,
                                    next_race_lap.saturating_add(full as u32),
                                    1u32.saturating_add(full as u32),
                                    next_plan,
                                ));
                                Some(total + (frac + non_neg(margin)) * tail_burn)
                            }
                            FuelTarget::Full => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                sets_off_s += pit(
                    car,
                    service,
                    remaining,
                    &seed.pit_costs,
                    cal,
                    inventory,
                    margin,
                    to_flag_margin,
                    wanted_override,
                );
                if car.is_us {
                    *our_stint += 1;
                    *our_stint_start_lap = car.laps.saturating_add(1);
                }
            }
            car.pitted_this_lap = services[i].is_some();
            if own_lap(i, car) == 0 && services[i].is_some() {
                root_pitted[i] = true;
            }
            if car.is_us {
                let car_margin = LapContext::clamp_fuel_margin(
                    env.orders.fuel_margin_laps,
                    car.tank,
                    car.burn_per_lap,
                );
                ran_dry |= laps_of_with_margin(car.fuel, car.burn_per_lap, car_margin) == 0;
            }
            if services[i].is_some() && flag_s.is_none() && sets_off_s >= until {
                car.pending_outlap_s = Some(sets_off_s);
                sets_off_s = car.race_time_s;
            } else {
                runs_track[i] = true;
            }
        }
        start.push(sets_off_s);
    }
    // Out of tyres: a corner of ours can't run the next lap and nothing is left to fit. Only
    // a limited inventory can run out
    let mut ran_out_of_tyres = false;
    if let Some(i) = us
        && !ran_dry
        && state.inventory.new_dry_left.is_some()
    {
        let car = &state.cars[i];
        let ctx = LapContext {
            cal,
            draw_idx: draw,
            lookahead: &ahead_at(car.race_time_s).lookahead,
            remaining_laps: left[i],
            lap_idx: own_lap(i, car) as usize,
            pit_window_open: state.pit_window_open(car.laps),
            inventory: &state.inventory,
            our_orders: Some(&env.orders),
            stint_orders_active: *our_stint == env.root_stint,
            our_fuel_laps: our_fuel_laps_now,
        };
        ran_out_of_tyres = StopOptions::new(car, ctx).stranded();
        ran_dry |= ran_out_of_tyres;
    }

    // The next lap's clear-road time with the car's own noise, at the weather halfway round it
    if let Some(point) = (0..n)
        .filter(|&i| runs_track[i])
        .map(|i| mid_lap(start[i]))
        .max()
    {
        fill_weather_grid(weather, grid, env, seed, point);
    }
    let noise_sd = non_neg(cal.lap_noise_sd);
    lap_s.clear();
    arrival.clear();
    wetness.clear();
    for (i, car) in state.cars.iter().enumerate() {
        if !runs_track[i] {
            lap_s.push(0.0);
            arrival.push(start[i]);
            wetness.push(0.0);
            continue;
        }
        let mid = &weather[mid_lap(start[i])];
        let conditions = SetConditions {
            tyres: &car.tyres,
            wetness: mid.wetness(&env.weather_model.water),
            load: non_neg(car.fuel),
            faster_passed_by: 0.0,
            slower_passed: 0.0,
            track_c: mid.track_c,
        };
        let mut rng = KeyedRng::new(
            race_id,
            car.vehicle_id,
            own_lap(i, car),
            RngPurpose::LapNoise,
        );
        let deficits = car.tyres.each_ref().map(|t| t.warmup_deficit_c);
        let wet = car.tyres.each_ref().map(|t| t.compound.wet);
        let clear_s = cal.set_lap_time_s(draw, car.vehicle_id, &conditions)
            * cal.warmup_log_penalty(draw, &deficits, &wet, car.is_us).exp();
        let save_cost_s = car
            .active_save
            .as_ref()
            .map_or(0.0, |s| non_neg(s.lap_cost_s));
        let time_s = clear_s * (noise_sd * normal(&mut rng)).exp()
            + non_neg(car.damage_residual_s)
            + save_cost_s;
        lap_s.push(time_s);
        arrival.push(start[i] + time_s);
        wetness.push(conditions.wetness);
    }

    // Other-class traffic (strictly non-negative, applied before same-class passing):
    // 1) Monotone catch sweep over slower other-class cars straddling `start_i`
    // 2) Exact interval containment over faster other-class laps inside `(start_i, t_arr]`
    slower_passed.clear();
    slower_passed.resize(n, 0);
    if !other_tracks.is_empty() {
        let d_slow_factor = cal.slower_pass_log_offset(draw).exp() - 1.0;
        let d_fast_factor = cal.faster_passed_by_log_offset(draw).exp() - 1.0;
        for i in 0..n {
            if !runs_track[i] {
                continue;
            }
            let start_i = start[i];
            let clear_s = lap_s[i];
            if !(clear_s > 0.0 && clear_s.is_finite() && start_i.is_finite()) {
                continue;
            }
            let mut t_arr = start_i + clear_s;
            let d_slow = clear_s * d_slow_factor;
            let d_fast = clear_s * d_fast_factor;

            catch_candidates.clear();
            for track in other_tracks {
                let k = track.laps.partition_point(|l| l.arrival_s <= start_i);
                if let Some(l) = track.laps.get(k)
                    && l.start_s <= start_i
                    && (l.arrival_s - l.start_s) > clear_s
                {
                    catch_candidates.push(l.arrival_s);
                }
            }
            catch_candidates.sort_unstable_by(|a, b| b.total_cmp(a));
            let mut slow_count = 0u32;
            for &t_next in catch_candidates.iter() {
                if t_next <= t_arr {
                    break;
                }
                if t_arr + d_slow < t_next {
                    t_arr += d_slow;
                    slow_count += 1;
                } else {
                    t_arr = t_next + 1e-3;
                }
            }

            let mut fast_count = 0u32;
            for track in other_tracks {
                let k = track.laps.partition_point(|l| l.start_s <= start_i);
                for l in &track.laps[k..] {
                    if l.arrival_s <= t_arr {
                        fast_count += 1;
                    } else {
                        break;
                    }
                }
            }
            t_arr += f64::from(fast_count) * d_fast;

            let delay = (t_arr - (start_i + clear_s))
                .clamp(0.0, MAX_OTHER_CLASS_DELAY_SHARE * clear_s);
            lap_s[i] = clear_s + delay;
            arrival[i] = start_i + lap_s[i];
            slower_passed[i] = slow_count;
        }
    }

    // Track order, front to back: `done` already holds the read-only completed/waiting laps
    // seeded before `pit()`; now process active `runs_track` cars by when they set off.
    order.clear();
    order.extend((0..n).filter(|&i| runs_track[i]));
    order.sort_unstable_by(|&a, &b| start[a].total_cmp(&start[b]));
    blocked.clear();
    blocked.resize(n, false);
    let gap_s = non_neg(cal.passing.min_blocked_gap_s);
    let duel_s = non_neg(cal.passing.duel_loss_s);
    for &car in order.iter() {
        let mut place = done.len();
        let mut rng = None;
        while place > 0 {
            let ahead = done[place - 1];
            if arrival[car] >= ahead.arrival + gap_s {
                break;
            }
            if ahead.car == car {
                place -= 1;
                continue;
            }
            if !ahead.mutable && flag_s.is_some_and(|f| ahead.arrival >= f) {
                place -= 1;
                continue;
            }
            if !ahead.mutable {
                let same_lap_root = ahead
                    .same_lap_root_laps
                    .is_some_and(|l| l == state.cars[car].laps + 1);
                if !same_lap_root && ahead.prev_start_s > start[car] {
                    place -= 1;
                    continue;
                }
            }
            if arrival[car] >= ahead.arrival {
                arrival[car] = ahead.arrival + gap_s;
                blocked[car] = true;
                break;
            }
            let pace_s = ahead.lap_s - lap_s[car];
            let chance = cal.passing_chance(draw, pace_s);
            let rng = rng.get_or_insert_with(|| {
                let id = state.cars[car].vehicle_id;
                let lap = own_lap(car, &state.cars[car]);
                KeyedRng::new(race_id, id, lap, RngPurpose::Overtake)
            });
            if rng.next_f64() < chance {
                if ahead.mutable {
                    // Both lose the duel, the car passed at least the gap behind
                    arrival[car] += duel_s;
                    let new_ahead = (ahead.arrival + duel_s).max(arrival[car] + gap_s);
                    arrival[ahead.car] = new_ahead;
                    done[place - 1].arrival = new_ahead;
                    place -= 1;
                    let mut k = place;
                    while k + 1 < done.len() && done[k].arrival > done[k + 1].arrival {
                        done.swap(k, k + 1);
                        k += 1;
                    }
                } else {
                    // Never mutate a waiting/completed lap's S/F crossing or move `car` backward
                    arrival[car] = (arrival[car] + duel_s)
                        .min(ahead.arrival - 1e-3)
                        .max(arrival[car]);
                    place -= 1;
                }
            } else {
                arrival[car] = ahead.arrival + gap_s;
                blocked[car] = true;
                break;
            }
        }
        let entry = DoneEntry {
            car,
            arrival: arrival[car],
            prev_start_s: start[car],
            lap_s: lap_s[car],
            mutable: true,
            same_lap_root_laps: None,
        };
        let insert_at = done.partition_point(|e| e.arrival <= entry.arrival);
        done.insert(insert_at, entry);
    }

    // The line at the end of the lap
    let leader_before_s = state.leader_time_s();
    for (i, car) in state.cars.iter_mut().enumerate() {
        if !runs_track[i] {
            continue;
        }
        car.race_time_s = arrival[i];
        prev_lap[i] = Some((start[i], arrival[i], lap_s[i]));
        let exec_mult = if car.is_us
            && car.active_save.as_ref().is_some_and(|s| s.save_pct > 1e-3)
        {
            let mut exec_rng = KeyedRng::new(
                race_id,
                car.vehicle_id,
                own_lap(i, car).wrapping_add(0x5A7E),
                RngPurpose::LapNoise,
            );
            (1.0 + SAVE_EXEC_BURN_SD * normal(&mut exec_rng)).clamp(0.95, 1.05)
        } else {
            1.0
        };
        car.fuel -= non_neg(car.burn_per_lap) * exec_mult;
        let rho = cal.warmup_rho().clamp(0.0, 0.99);
        for (c, tyre) in car.tyres.iter_mut().enumerate() {
            tyre.laps = non_neg(tyre.laps) + 1.0;
            tyre.warmup_deficit_c = non_neg(tyre.warmup_deficit_c) * rho;
            if let Some(tread) = &mut tyre.tread_pct {
                let wear = cal.corner_wear_pct_per_lap(draw, &tyre.compound, wetness[i], c);
                *tread -= non_neg(wear);
            }
        }
        car.laps += 1;
        if was_pending_outlap[i] {
            car.pitted_this_lap = false;
        }
    }
    let leader_after_s = state.leader_time_s();
    if let RaceLength::Timed { time_left_s, .. } = &mut state.length {
        *time_left_s -= leader_after_s - leader_before_s;
    }
    state.settle_flag();
    let point = grid.weather_at(leader_after_s);
    fill_weather_grid(weather, grid, env, seed, point);
    state.weather = weather[point].clone();
    LapResult {
        our_move,
        ran_dry,
        ran_out_of_tyres,
    }
}

/// How far `a` runs behind `b` in the race (s): the time between their crossings of the line
/// (or deferred pit exit via [`CarSimState::wave_time_s`]), less a lap of `lap_s` for each lap
/// `a` has more
pub(super) fn race_gap_s(a: &CarSimState, b: &CarSimState, lap_s: f64) -> f64 {
    let gap_s = a.wave_time_s() - b.wave_time_s();
    if a.laps == b.laps {
        gap_s
    } else {
        gap_s - (f64::from(a.laps) - f64::from(b.laps)) * lap_s
    }
}

/// A conditional move made plain: `BoxOpposite` boxes if its target stays out, `Mirror` if it
/// stops, by `stops`; a target not in the race stays out
fn resolve(chosen: Move, stops: impl Fn(i64) -> bool) -> Move {
    match chosen {
        Move::BoxOpposite {
            target_vehicle_id,
            service,
        } if !stops(target_vehicle_id) => Move::BoxNow(service),
        Move::Mirror {
            target_vehicle_id,
            service,
        } if stops(target_vehicle_id) => Move::BoxNow(service),
        Move::BoxOpposite { .. } | Move::Mirror { .. } => Move::StayOut,
        plain => plain,
    }
}

/// Laps a [`FuelTarget::ToFlag`] stop fuels for: `remaining` in a lap-limited race or once a
/// timed race's clock has expired; while a timed clock is running, sizes against
/// `pace_s * (1.0 - TIMED_TO_FLAG_PACE_MARGIN)` so faster leader draws or pace noise near an
/// integer lap boundary don't leave a car a lap short for a late splash-and-dash
fn to_flag_laps(
    length: &RaceLength,
    car_time_s: f64,
    leader_time_s: f64,
    remaining: usize,
    pace_s: f64,
) -> usize {
    let RaceLength::Timed {
        time_left_s,
        extra_lap,
    } = *length
    else {
        return remaining;
    };
    if !clock_running(time_left_s) {
        return remaining;
    }
    let buffered_lap_s = pace_s * (1.0 - TIMED_TO_FLAG_PACE_MARGIN);
    let laps = (time_left_s / buffered_lap_s).ceil();
    let laps = if laps.is_finite() {
        (laps as usize).clamp(1, MAX_SIM_LAPS)
    } else {
        1
    };
    let total = laps + usize::from(extra_lap) + usize::from(car_time_s < leader_time_s);
    total.max(remaining)
}

/// Carries out `service` on `car` at the line with `remaining` laps to the flag: fuel, tyres per
/// corner (ours taken from `inventory`, the tyres taken off joining it) and repair. Returns the
/// time it loses at `costs`
#[allow(clippy::too_many_arguments)]
fn pit(
    car: &mut CarSimState,
    service: &PitServiceChoice,
    remaining: usize,
    costs: &PitCosts,
    cal: &FittedCalibration,
    inventory: &mut TyreInventory,
    fuel_margin_laps: f64,
    to_flag_margin_override: Option<f64>,
    wanted_override: Option<f64>,
) -> f64 {
    let burn = non_neg(car.burn_per_lap);
    let wanted = wanted_override.unwrap_or_else(|| match service.fuel {
        FuelTarget::ToFlag => to_flag_fill_with_margin(remaining, burn, to_flag_margin_override),
        FuelTarget::Full => f64::INFINITY,
        FuelTarget::ShortFillLaps(laps) => (non_neg(laps) + non_neg(fuel_margin_laps)) * burn,
    });
    let fuel = non_neg(car.fuel);
    let fill = (wanted.min(non_neg(car.tank)) - fuel).max(0.0);
    car.fuel = fuel + fill;
    if car.is_us {
        inventory.take(&service.tyres, &car.tyres);
    }
    for (c, fit) in service.tyres.iter().enumerate() {
        let Some(fit) = fit else { continue };
        let owed = &mut car.must_change_off[c];
        if owed
            .as_ref()
            .is_some_and(|owed| !owed.name.eq_ignore_ascii_case(&fit.compound.name))
        {
            *owed = None;
        }
        let (laps, tread) = match fit.used_tread_pct {
            None => (0.0, 100.0),
            Some(tread) => (cal.used_tyre_laps(&fit.compound, tread, c), tread),
        };
        let tyre = &mut car.tyres[c];
        tyre.compound = fit.compound.clone();
        tyre.laps = laps;
        tyre.tread_pct = tyre.tread_pct.map(|_| tread);
        tyre.flat = false;
        tyre.detached = false;
        tyre.warmup_deficit_c = cal.fitted_deficit_c(&fit.compound);
    }
    let repair_s = if service.repair_bodywork {
        let repair_s = non_neg(car.repair_s);
        car.damage_residual_s = 0.0;
        car.heavy_damage = false;
        car.parts_detached = false;
        repair_s
    } else {
        // Rivals have `damage_residual_s == 0.0` (sims hide their pace loss), so
        // `StopOptions::repairs` is always false for them; clear `heavy_damage` once they pit so
        // damaged rivals (in our class or simulated other classes) don't keep making phantom extra
        // pit stops on every subsequent stint.
        if !car.is_us {
            car.heavy_damage = false;
            car.parts_detached = false;
        }
        0.0
    };
    stop_time_s(
        costs,
        cal.uses_energy,
        fill,
        service.corners_changed(),
        repair_s,
    )
}

/// Whether `car` is ahead of `other` in the class: more laps, or as many in less time. Right at
/// the root, each car at its next crossing of the line, and at the flag, each at its first
/// crossing at or after it
fn runs_ahead(car: &CarSimState, other: &CarSimState) -> bool {
    car.laps > other.laps || (car.laps == other.laps && car.race_time_s < other.race_time_s)
}

/// The class car one place ahead of us
pub(super) fn car_ahead_of_us(state: &RaceState) -> Option<i64> {
    let us = state.our_car()?;
    state
        .cars
        .iter()
        .filter(|car| !car.is_us && runs_ahead(car, us))
        // The last of them in class order
        .max_by(|a, b| (b.laps.cmp(&a.laps)).then(a.race_time_s.total_cmp(&b.race_time_s)))
        .map(|car| car.vehicle_id)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            SaveGoal, TyreFit,
            calibration::{
                CarAhead, CarNow, CornerModel, FitContext, LapConditions, LapPool, LapRow,
                MEAN_DRAW, SessionId,
            },
            priors::ShippedPriors,
        },
        weather::test_model::{fitted, flat_forecast},
    };

    /// Our vehicle id, and the parameter draw every test reads
    pub(crate) const US: i64 = 1;
    const DRAW: usize = 0;
    /// Our `mEstimatedLapTime`, and the leader's lap the weather advances by
    pub(crate) const LAP_S: f64 = 120.0;

    pub(crate) fn medium() -> Compound {
        Compound::from_name("Medium")
    }

    pub(crate) fn wet() -> Compound {
        Compound::from_name("Wet")
    }

    /// Stage 1's fit with no laps at all: our `mEstimatedLapTime` and the shipped LMP2 priors
    pub(crate) fn calibration(tyre_wear_multiplier: f64) -> FittedCalibration {
        calibration_with(tyre_wear_multiplier, &[medium(), wet()])
    }

    /// The same, able to fit `compounds`
    pub(crate) fn calibration_with(
        tyre_wear_multiplier: f64,
        compounds: &[Compound],
    ) -> FittedCalibration {
        calibration_from(&LapPool::new(), tyre_wear_multiplier, compounds)
    }

    /// The same over `pool`'s laps
    pub(crate) fn calibration_from(
        pool: &LapPool,
        tyre_wear_multiplier: f64,
        compounds: &[Compound],
    ) -> FittedCalibration {
        let ctx = FitContext {
            session: SessionId {
                session_type: "race".into(),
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
            compounds: compounds.to_vec(),
            estimated_lap_time_s: Some(LAP_S),
            track_temp_c: Some(25.0),
            air_temp_c: None,
            tire_warmers: None,
            game_use_per_lap: Some(2.5),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(tyre_wear_multiplier),
            min_stop_s: None,
            live_damage: None,
        };
        let mut rng = KeyedRng::new(1, 0, 0, RngPurpose::ParamDraw);
        pool.fit(&ctx, ShippedPriors::shipped(), &mut rng)
    }

    fn weather(level: u8, water: f64, step: u8) -> WeatherState {
        WeatherState {
            t: 600.0,
            level,
            water,
            step,
            track_c: 25.0,
        }
    }

    /// The test weather model with rain never starting: a dry race stays dry
    fn never_rains() -> WeatherFitted {
        let mut model = fitted();
        model.rain.on.a = -100.0;
        model
    }

    pub(crate) fn dry() -> WeatherState {
        weather(0, 0.0, 0)
    }

    /// Heavy rain just started on a dry track: by halfway round the next lap it's past 0.4
    /// wetness
    fn downpour() -> WeatherState {
        weather(5, 0.9, 0)
    }

    /// A soaked track under heavy rain
    fn soaked() -> WeatherState {
        weather(5, 20.0, 5)
    }

    pub(crate) fn dry_forecast() -> Forecast {
        flat_forecast(0.0, 1, 7200.0)
    }

    pub(crate) fn rain_forecast() -> Forecast {
        flat_forecast(1.0, 10, 7200.0)
    }

    /// The look-ahead with us as `our_id`, on `compounds`; our full tank lasts 30 laps
    fn lookahead_with(
        cal: &FittedCalibration,
        state: &WeatherState,
        forecast: &Forecast,
        remaining_laps: usize,
        our_id: i64,
        compounds: &[Compound],
        rng: &mut KeyedRng,
    ) -> SharedLookahead {
        let sc = Scenario {
            inflow: 1.0,
            drying: 1.0,
            rain: 1.0,
        };
        SharedLookahead::compute(
            cal,
            DRAW,
            our_id,
            &fitted(),
            forecast,
            &sc,
            state,
            remaining_laps,
            LAP_S,
            30,
            compounds,
            rng,
        )
    }

    fn lookahead(
        cal: &FittedCalibration,
        state: &WeatherState,
        forecast: &Forecast,
        remaining_laps: usize,
    ) -> SharedLookahead {
        let mut rng = KeyedRng::new(7, 0, 3, RngPurpose::Lookahead);
        let compounds = [medium(), wet()];
        lookahead_with(
            cal,
            state,
            forecast,
            remaining_laps,
            US,
            &compounds,
            &mut rng,
        )
    }

    fn ctx<'a>(
        cal: &'a FittedCalibration,
        lookahead: &'a SharedLookahead,
        remaining_laps: usize,
        lap_idx: usize,
    ) -> LapContext<'a> {
        LapContext {
            cal,
            draw_idx: DRAW,
            lookahead,
            remaining_laps,
            lap_idx,
            pit_window_open: true,
            inventory: &UNLIMITED,
            our_orders: None,
            stint_orders_active: false,
            our_fuel_laps: None,
        }
    }

    /// Today's world: unlimited new sets, no per-corner menu
    pub(crate) static UNLIMITED: TyreInventory = TyreInventory {
        new_dry_left: None,
        used: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
        per_corner: false,
        one_compound: false,
    };

    /// `car` with every corner `laps` laps old
    pub(crate) fn aged(mut car: CarSimState, laps: f64) -> CarSimState {
        for tyre in &mut car.tyres {
            tyre.laps = laps;
        }
        car
    }

    /// `car` with `tread` left on every corner
    pub(crate) fn treaded(mut car: CarSimState, tread: Option<f64>) -> CarSimState {
        for tyre in &mut car.tyres {
            tyre.tread_pct = tread;
        }
        car
    }

    /// `car` with every wheel flat or detached, as `race_root` reads either today
    pub(crate) fn wheels_off(mut car: CarSimState, flat: bool, detached: bool) -> CarSimState {
        for tyre in &mut car.tyres {
            tyre.flat = flat;
            tyre.detached = detached;
        }
        car
    }

    /// The compound `service` fits as a new set on all four corners
    pub(crate) fn new_set_of(service: &PitServiceChoice) -> Option<&Compound> {
        let first = service.tyres[0].as_ref()?;
        service
            .tyres
            .iter()
            .all(|t| t.as_ref() == Some(first) && first.used_tread_pct.is_none())
            .then_some(&first.compound)
    }

    /// The compound `service` fits first
    fn fitted_compound(service: &PitServiceChoice) -> &Compound {
        &service.tyres.iter().flatten().next().unwrap().compound
    }

    /// A rival 10 laps into its set, with 20 laps of fuel in a 75 L tank
    pub(crate) fn rival(compound: Compound) -> CarSimState {
        CarSimState {
            vehicle_id: 2,
            is_us: false,
            tyres: CornerTyre::matched(&compound, 10.0, None),
            fuel: 50.0,
            burn_per_lap: 2.5,
            tank: 75.0,
            heavy_damage: false,
            parts_detached: false,
            damage_residual_s: 0.0,
            repair_s: 0.0,
            pit_requested: false,
            pitted_this_lap: false,
            must_change_off: [None, None, None, None],
            race_time_s: 1200.0,
            pending_outlap_s: None,
            laps: 10,
            active_save: None,
        }
    }

    /// Us, with 80% tread left
    pub(crate) fn us(compound: Compound) -> CarSimState {
        treaded(
            CarSimState {
                vehicle_id: US,
                is_us: true,
                ..rival(compound)
            },
            Some(80.0),
        )
    }

    /// The shipped stop model's means
    fn params(use_fuel_only_timing: bool) -> StopModelParams {
        let mean = &ShippedPriors::shipped().stop_model.mean;
        StopModelParams {
            lambda: mean.lambda,
            phi: mean.phi,
            kappa: mean.kappa,
            delta: mean.delta,
            bias: mean.bias,
            use_fuel_only_timing,
        }
    }

    #[test]
    fn shared_lookahead_skips_continuations_when_dry_and_zero_rain_forecast() {
        let cal = calibration(1.0);
        let mut rng = KeyedRng::new(7, 0, 3, RngPurpose::Lookahead);
        let untouched = rng.clone();
        let compounds = [medium(), wet()];
        let look = lookahead_with(&cal, &dry(), &dry_forecast(), 40, US, &compounds, &mut rng);
        assert!(look.skipped_weather_draws);
        // No weather was drawn
        assert_eq!(rng.next_f64(), untouched.clone().next_f64());
        // Every lap to the flag is our fresh, empty pace on a dry track
        for compound in [medium(), wet()] {
            let dry_lap = cal.lap_time_s(
                DRAW,
                US,
                &LapConditions {
                    compound: &compound,
                    wetness: 0.0,
                    tyre_age: 0.0,
                    load: 0.0,
                    faster_passed_by: 0.0,
                    slower_passed: 0.0,
                    track_c: 25.0,
                },
            );
            for k in [0, 10, 39] {
                let lap = look.lap_s(&compound, k);
                assert!((lap - dry_lap).abs() < 1e-9, "{compound:?} lap {k}: {lap}");
            }
        }
        assert!(look.lap_s(&medium(), 0) < look.lap_s(&wet(), 0));

        // Rain in a stretch already past doesn't count; rain in one still to come does
        let mut past_rain = dry_forecast();
        past_rain.points[0].rain_chance = 0.8;
        let at_half = WeatherState { t: 3600.0, ..dry() };
        assert!(lookahead(&cal, &at_half, &past_rain, 40).skipped_weather_draws);
        let mut rain_later = dry_forecast();
        rain_later.points[4].rain_chance = 0.3;
        assert!(!lookahead(&cal, &at_half, &rain_later, 40).skipped_weather_draws);
        // So does a wet track
        assert!(!lookahead(&cal, &soaked(), &dry_forecast(), 40).skipped_weather_draws);
        // Rain falling now soaks the laps ahead: Wets beat slicks from the next lap
        let look = lookahead(&cal, &downpour(), &rain_forecast(), 40);
        assert!(!look.skipped_weather_draws);
        for k in [0, 1, 20] {
            assert!(
                look.lap_s(&wet(), k) + 3.0 < look.lap_s(&medium(), k),
                "lap {k}"
            );
        }
    }

    #[test]
    fn rival_stop_model_respects_hard_limits_and_brings_wet_stop_forward_in_rain() {
        let cal = calibration(1.0);
        let model = params(false);
        let dry_look = lookahead(&cal, &dry(), &dry_forecast(), 20);
        let rain_look = lookahead(&cal, &downpour(), &rain_forecast(), 20);

        // 1) A stop requested at the root is certain on the root lap only
        let requested = CarSimState {
            pit_requested: true,
            ..rival(medium())
        };
        let root = rival_stop_chance(&model, &requested, ctx(&cal, &dry_look, 20, 0), false);
        assert_eq!(root.pit_chance, 1.0);
        assert!(
            root.service
                .unwrap()
                .tyres
                .iter()
                .flatten()
                .all(|t| !t.compound.wet)
        );
        let next = rival_stop_chance(&model, &requested, ctx(&cal, &dry_look, 20, 1), false);
        assert!(next.pit_chance < 0.5, "{next:?}");
        // Fuel for less than the next lap forces a stop
        let empty = CarSimState {
            fuel: 2.5,
            ..rival(medium())
        };
        let forced = rival_stop_chance(&model, &empty, ctx(&cal, &dry_look, 20, 3), false);
        assert_eq!(forced.pit_chance, 1.0);
        // A closed pit window keeps a car out unless it must stop
        let closed = LapContext {
            pit_window_open: false,
            ..ctx(&cal, &rain_look, 20, 3)
        };
        let short = CarSimState {
            fuel: 10.0,
            ..rival(medium())
        };
        assert_eq!(
            rival_stop_chance(&model, &short, closed, false).pit_chance,
            0.0
        );
        assert_eq!(
            rival_stop_chance(&model, &empty, closed, false).pit_chance,
            1.0
        );

        // 2) Rain soaking the track by the next lap brings the stop forward, onto Wets. Four laps
        // of fuel left: it stops soon either way
        let in_dry = rival_stop_chance(&model, &short, ctx(&cal, &dry_look, 20, 3), false);
        let in_rain = rival_stop_chance(&model, &short, ctx(&cal, &rain_look, 20, 3), false);
        assert!(
            in_rain.pit_chance > in_dry.pit_chance + 0.2,
            "{in_dry:?} {in_rain:?}"
        );
        assert!(fitted_compound(&in_rain.service.unwrap()).wet);
        assert!(
            in_dry
                .service
                .unwrap()
                .tyres
                .iter()
                .flatten()
                .all(|t| !t.compound.wet)
        );
        // Covering a car that stopped last lap raises the chance too
        let covering = rival_stop_chance(&model, &short, ctx(&cal, &dry_look, 20, 3), true);
        assert!(covering.pit_chance > in_dry.pit_chance);
        // On fuel-only timing the rain doesn't move the timing, only the compound
        let fuel_only = params(true);
        let in_dry = rival_stop_chance(&fuel_only, &short, ctx(&cal, &dry_look, 20, 3), false);
        let in_rain = rival_stop_chance(&fuel_only, &short, ctx(&cal, &rain_look, 20, 3), false);
        assert!((in_rain.pit_chance - in_dry.pit_chance).abs() < 1e-12);
        assert!(fitted_compound(&in_rain.service.unwrap()).wet);
        // Far from the fuel limit with nothing to gain from another compound: skipped
        let full = rival_stop_chance(&model, &rival(medium()), ctx(&cal, &dry_look, 10, 3), false);
        assert_eq!(
            full,
            RivalDecision {
                pit_chance: 0.0,
                service: None
            }
        );

        // Just enough fuel for the flag is enough: it stays out to the last lap
        for laps in [1, 5, 20] {
            let enough = CarSimState {
                fuel: fuel_for_laps(laps, 2.5),
                ..rival(medium())
            };
            let out = rival_stop_chance(&model, &enough, ctx(&cal, &dry_look, laps, 3), false);
            assert_eq!(out.pit_chance, 0.0, "{laps} laps");
        }

        // 3) Review Focus #3: at the checkered flag nobody stops, not even a car that must
        let flag = rival_stop_chance(&model, &requested, ctx(&cal, &dry_look, 0, 0), false);
        assert_eq!(flag.pit_chance, 0.0);
        let flag = rival_stop_chance(&model, &empty, ctx(&cal, &rain_look, 0, 3), false);
        assert_eq!(flag.pit_chance, 0.0);
    }

    #[test]
    fn default_policy_enforces_our_cumulative_wear_floor_on_drying_track() {
        // Wets wear fast on a dry track, and the tyre-wear multiplier is 4. Two laps to
        // go on a fresh set, with fuel to the flag: running them on Wets loses less than a stop,
        // so only the wear floor can bring us in
        let cal = calibration(4.0);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 2);
        let rate = cal.our_wear_pct_per_lap(DRAW, &wet(), 0.0);
        assert!(rate > 2.0, "{rate}");
        let fresh_enough = treaded(aged(us(wet()), 0.0), Some(WEAR_FLOOR_PCT + 2.5 * rate));
        assert_eq!(
            DefaultPolicy::choose(&fresh_enough, ctx(&cal, &look, 2, 4)),
            Move::StayOut
        );
        // Half a lap's tread above the floor: the next lap would cross it
        let worn = treaded(fresh_enough.clone(), Some(WEAR_FLOOR_PCT + 0.5 * rate));
        let chosen = DefaultPolicy::choose(&worn, ctx(&cal, &look, 2, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if new_set_of(s).is_some_and(|c| !c.wet)),
            "{chosen:?}"
        );
        // Tread for one more lap, not two: the stop can't be avoided, so it comes now, before
        // another slow lap on Wets
        let one_more = treaded(fresh_enough.clone(), Some(WEAR_FLOOR_PCT + 1.5 * rate));
        let chosen = DefaultPolicy::choose(&one_more, ctx(&cal, &look, 2, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if new_set_of(s).is_some_and(|c| !c.wet)),
            "{chosen:?}"
        );
    }

    #[test]
    fn default_policy_accounts_for_fresh_set_wear_floor_on_dry_track() {
        // Wets wear rapidly on a dry track (multiplier 5 -> ~10%/lap, ~8 laps to floor) while
        // Mediums last all 25 laps. Even if Wets had slightly faster pace on step 0, a fresh Wet
        // set requires multiple wear stops over 25 laps, so DefaultPolicy switches to Mediums
        // instead of chaining fresh Wet stops.
        let mut priors = ShippedPriors::shipped().clone();
        priors.classes.clear();
        priors.generic.pace.wet.mean[0] = -0.02;
        priors.generic.pace.wet.sd[0] = 1e-4;
        priors.generic.age_slope.wet.mean[0] = 0.0006;
        priors.generic.age_slope.wet.sd[0] = 1e-4;
        priors.generic.wear.wet.mean[0] = 2.0_f64.ln();
        priors.generic.wear.wet.sd[0] = 1e-4;
        priors.generic.wear.dry_slick.mean[0] = 0.2_f64.ln();
        priors.generic.wear.dry_slick.sd[0] = 1e-4;
        let ctx_fit = FitContext {
            session: SessionId {
                session_type: "race".into(),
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
            compounds: vec![medium(), wet()],
            estimated_lap_time_s: Some(LAP_S),
            track_temp_c: Some(25.0),
            air_temp_c: None,
            tire_warmers: None,
            game_use_per_lap: Some(2.5),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(5.0),
            min_stop_s: None,
            live_damage: None,
        };
        let mut rng = KeyedRng::new(1, 0, 0, RngPurpose::ParamDraw);
        let cal = LapPool::new().fit(&ctx_fit, &priors, &mut rng);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 25);
        // 1) At 90% tread (~7 laps left on the faster Wets): DefaultPolicy must NOT chain a fresh
        //    Wet stop now; staying out until the wear floor and then taking Mediums is faster.
        let car = treaded(
            aged(
                CarSimState {
                    fuel: 70.0,
                    ..us(wet())
                },
                1.0,
            ),
            Some(90.0),
        );
        assert_eq!(
            DefaultPolicy::choose(&car, ctx(&cal, &look, 25, 4)),
            Move::StayOut,
            "must not chain a fresh Wet stop on a dry track"
        );
        // 2) At the wear floor (forced stop now, 25 laps left): fresh Wets would require multiple
        //    wear stops, so DefaultPolicy switches to Mediums even though Wets are 2% faster.
        let at_floor = treaded(car, Some(WEAR_FLOOR_PCT));
        let chosen = DefaultPolicy::choose(&at_floor, ctx(&cal, &look, 25, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if new_set_of(s).is_some_and(|c| !c.wet)),
            "expected switch to Medium at wear floor, got {chosen:?}"
        );
    }

    #[test]
    fn default_policy_never_pits_on_final_lap_unless_forced_by_fuel_wear_or_flat() {
        // Review Focus #3: slicks on a soaked track, with bodywork damage costing 40 s a lap that
        // a 5 s repair would fix
        let cal = calibration(1.0);
        let look = lookahead(&cal, &soaked(), &rain_forecast(), 5);
        assert!(look.lap_s(&wet(), 0) + 10.0 < look.lap_s(&medium(), 0));
        let damaged = CarSimState {
            damage_residual_s: 40.0,
            repair_s: 5.0,
            ..us(medium())
        };
        // Five laps to go: we stop for Wets and the repair
        let chosen = DefaultPolicy::choose(&damaged, ctx(&cal, &look, 5, 4));
        assert!(
            matches!(
                chosen,
                Move::BoxNow(ref s)
                    if new_set_of(s).is_some_and(|c| c.wet) && s.repair_bodywork
            ),
            "{chosen:?}"
        );
        // One lap to go, healthy tyres and 1.3 laps of fuel: we stay out
        let last = CarSimState {
            fuel: 1.3 * 2.5,
            ..damaged.clone()
        };
        assert_eq!(
            DefaultPolicy::choose(&last, ctx(&cal, &look, 1, 4)),
            Move::StayOut
        );
        // Forced: under a lap of fuel, a flat, or the wear floor
        for forced in [
            CarSimState {
                fuel: 0.9 * 2.5,
                ..last.clone()
            },
            wheels_off(last.clone(), true, false),
            treaded(last.clone(), Some(WEAR_FLOOR_PCT)),
        ] {
            let chosen = DefaultPolicy::choose(&forced, ctx(&cal, &look, 1, 4));
            assert!(matches!(chosen, Move::BoxNow(_)), "{forced:?}: {chosen:?}");
        }
        let flat = wheels_off(last.clone(), true, false);
        let chosen = DefaultPolicy::choose(&flat, ctx(&cal, &look, 1, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if s.corners_changed() == 4),
            "{chosen:?}"
        );
        // At the flag nothing stops us, a flat included
        assert_eq!(
            DefaultPolicy::choose(&flat, ctx(&cal, &look, 0, 4)),
            Move::StayOut
        );
    }

    /// Review fix: a stop filling exactly to the flag lasts to it, whatever the rounding, so the
    /// plan pays one stop, not a phantom second
    #[test]
    fn a_fill_to_the_flag_lasts_to_it_without_a_phantom_stop() {
        for hundredths in 50..=500 {
            let burn = f64::from(hundredths) / 100.0;
            for laps in 1..=60 {
                assert_eq!(
                    laps_of(fuel_for_laps(laps, burn), burn),
                    laps,
                    "{burn} × {laps}"
                );
            }
        }
        // 7 laps to go at 2.52 a lap with 2 laps of fuel: keeping the set now is one stop that
        // fills to the flag and a lap past it, then 7 laps on it
        let cal = calibration(1.0);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 7);
        let car = CarSimState {
            fuel: 2.0 * 2.52,
            burn_per_lap: 2.52,
            ..rival(medium())
        };
        let options = StopOptions::new(&car, ctx(&cal, &look, 7, 3));
        let fill = fuel_for_laps(8, 2.52) - car.fuel;
        let by_hand = stop_time_s(&cal.pit_costs, false, fill, 0, 0.0)
            + options.sums[options.set[0].compound].stint_s(0, 7, 10.0, 1.0, car.fuel + fill, 2.52);
        let keep_now = options.time_to_flag_s(0, &KEEP);
        assert!(
            (keep_now - by_hand).abs() < 1e-9,
            "{keep_now} against {by_hand}"
        );
    }

    /// Review fix: on a dry track a faster dry compound doesn't stop the fast skip when fresh
    /// tyres of it can't win back a lane loss to the flag
    #[test]
    fn fast_skip_fires_in_a_dry_race_with_a_faster_soft() {
        let soft = Compound::from_name("Soft");
        let compounds = [soft.clone(), medium(), wet()];
        let cal = calibration_with(1.0, &compounds);
        let mut rng = KeyedRng::new(7, 0, 3, RngPurpose::Lookahead);
        let look = lookahead_with(&cal, &dry(), &dry_forecast(), 60, US, &compounds, &mut rng);
        // The slower of the two dry compounds, for a class car
        let class_lap = |c: &Compound| look.class[look.index(c)].fresh_lap_s(0);
        let (slow, fast) = if class_lap(&soft) < class_lap(&medium()) {
            (medium(), soft)
        } else {
            (soft, medium())
        };
        assert!(class_lap(&fast) < class_lap(&slow));
        let model = params(false);
        // Fuel far past the flag on a fresh set, three laps to go: skipped
        let fresh = aged(
            CarSimState {
                fuel: 1000.0,
                tank: 1000.0,
                ..rival(slow)
            },
            0.0,
        );
        let d = rival_stop_chance(&model, &fresh, ctx(&cal, &look, 3, 3), false);
        assert_eq!(
            d,
            RivalDecision {
                pit_chance: 0.0,
                service: None
            }
        );
        // On a 60-lap-old set with 60 laps to go, fresh tyres win back far more: scored
        let old = aged(fresh, 60.0);
        let d = rival_stop_chance(&model, &old, ctx(&cal, &look, 60, 3), false);
        assert!(d.service.is_some(), "{d:?}");
    }

    /// Review fix: a rival's stop reads the class's pace, never our own deviations (here our
    /// drawn tyre-age slope), so it doesn't move with who we are
    #[test]
    fn rival_stops_read_the_class_pace_not_ours() {
        let cal = calibration(1.0);
        let at = |age: f64, us: bool| {
            let lap = LapConditions {
                compound: &medium(),
                wetness: 0.0,
                tyre_age: age,
                load: 0.0,
                faster_passed_by: 0.0,
                slower_passed: 0.0,
                track_c: 25.0,
            };
            if us {
                cal.lap_time_s(DRAW, US, &lap)
            } else {
                cal.class_lap_time_s(DRAW, &lap)
            }
        };
        // Our drawn tyre-age slope isn't the class's
        let slope = |us: bool| (at(20.0, us) / at(0.0, us)).ln() / 20.0;
        assert!(
            (slope(true) - slope(false)).abs() > 1e-5,
            "{} {}",
            slope(true),
            slope(false)
        );
        // The same race seen with us as car 1, then as a car with no laps (car 99)
        let compounds = [medium(), wet()];
        let looks = [US, 99].map(|our_id| {
            let mut rng = KeyedRng::new(7, 0, 3, RngPurpose::Lookahead);
            lookahead_with(
                &cal,
                &downpour(),
                &rain_forecast(),
                25,
                our_id,
                &compounds,
                &mut rng,
            )
        });
        assert_ne!(looks[0].lap_s(&medium(), 5), looks[1].lap_s(&medium(), 5));
        let model = params(false);
        for car in [
            CarSimState {
                fuel: 10.0,
                ..rival(medium())
            },
            aged(rival(medium()), 25.0),
        ] {
            let [as_us, as_other] = [&looks[0], &looks[1]]
                .map(|look| rival_stop_chance(&model, &car, ctx(&cal, look, 25, 3), false));
            assert_eq!(as_us, as_other);
        }
    }

    pub(crate) fn race(length: RaceLength, weather: WeatherState, cars: Vec<CarSimState>) -> RaceState {
        RaceState {
            length,
            pit_window: None,
            weather,
            cars,
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        }
    }

    /// Race `race_id`'s draws under the shipped stop model
    fn seed(race_id: u64, cal: &FittedCalibration) -> RaceSeedBundle {
        RaceSeedBundle::new(
            race_id,
            cal,
            &fitted(),
            &ShippedPriors::shipped().stop_model,
        )
    }

    /// A new set of `compound`, fuel to the flag
    pub(crate) fn new_set(compound: Compound) -> PitServiceChoice {
        PitServiceChoice::new_set(compound, FuelTarget::ToFlag)
    }

    /// Fuel to the flag, every tyre kept
    fn keep() -> PitServiceChoice {
        PitServiceChoice::keep(FuelTarget::ToFlag)
    }

    /// Race `race_id` from `root` under `forecast` with `root_move`, Mediums and Wets mountable
    fn run(
        cal: &FittedCalibration,
        forecast: &Forecast,
        root: &RaceState,
        root_move: &Move,
        race_id: u64,
    ) -> RaceOutcome {
        let model = fitted();
        let mut sim = Simulator::new(cal, &model, forecast, root, &[medium(), wet()]);
        sim.simulate_from_root(root_move, &seed(race_id, cal), &mut KeepDefault)
    }

    /// A clean dry lap at Imola on Mediums, its fuel as LMU sends a rival's online, with `ahead`
    /// the class car close in front
    pub(crate) fn pool_lap(vehicle: i64, lap: i64, time_s: f64, ahead: Option<CarAhead>) -> LapRow {
        LapRow {
            session: SessionId {
                session_type: "race".into(),
                number: 1,
            },
            track: "Imola".into(),
            vehicle_id: vehicle,
            lap,
            is_player: false,
            car_model: "Oreca 07".into(),
            class: "LMP2".into(),
            time_s: Some(time_s),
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
            class_car_ahead: ahead,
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

    #[test]
    fn dry_fuel_race_matches_expected_stop_count_and_handles_zero_rivals() {
        // Review Focus #2: no rivals at all, a dry 45-lap race and a 30-lap tank, one lap run
        let cal = calibration(1.0);
        assert!(cal.rivals.is_empty());
        let alone = aged(
            CarSimState {
                fuel: 75.0 - 2.5,
                race_time_s: LAP_S,
                laps: 1,
                ..us(medium())
            },
            1.0,
        );
        let root = race(RaceLength::Laps { total: 45 }, dry(), vec![alone]);
        let model = fitted();
        let forecast = dry_forecast();
        let mut dry_races = 0;
        for race_id in 0..6 {
            let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
            let outcome =
                sim.simulate_from_root(&Move::StayOut, &seed(race_id, &cal), &mut KeepDefault);
            assert!(!outcome.ran_dry && outcome.reached_flag);
            assert_eq!(outcome.class_position, 1);
            assert_eq!(outcome.class_size, 1);
            assert_eq!(outcome.laps_completed, 45);
            // Even a forecast of no rain can bring a shower over 90 minutes, and new tyres for it
            if sim.cache.weather.iter().any(|weather| weather.step > 0) {
                continue;
            }
            dry_races += 1;
            assert_eq!(outcome.our_later_stops.len(), 1, "{outcome:?}");
            assert!(outcome.rival_first_stops.is_empty());
            assert_eq!(outcome.rain_reached_level2_by_lap, None);
            assert!(!outcome.rival_ahead_pitted_lap1);
            assert!(outcome.total_time_s > 44.0 * 0.5 * LAP_S && outcome.total_time_s.is_finite());
        }
        assert!(dry_races >= 3, "{dry_races}");
        // The hook sees each of our laps after the root lap, to the last before the flag
        struct Seen(Vec<usize>);
        impl DecisionHook for Seen {
            fn decide(&mut self, _state: &RaceState, lap_idx: usize, default_move: Move) -> Move {
                self.0.push(lap_idx);
                default_move
            }
        }
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut seen = Seen(Vec::new());
        sim.simulate_from_root(&Move::StayOut, &seed(0, &cal), &mut seen);
        assert_eq!(seen.0, (1..=43).collect::<Vec<_>>());
        // Staying out with under a lap of fuel runs dry
        let empty = race(
            RaceLength::Laps { total: 45 },
            dry(),
            vec![CarSimState {
                fuel: 2.0,
                ..root.cars[0].clone()
            }],
        );
        let outcome = run(&cal, &dry_forecast(), &empty, &Move::StayOut, 0);
        assert!(outcome.ran_dry && !outcome.reached_flag);
        let outcome = run(
            &cal,
            &dry_forecast(),
            &empty,
            &Move::BoxNow(new_set(medium())),
            0,
        );
        assert!(!outcome.ran_dry);
    }

    #[test]
    fn blocked_behind_slower_car_holds_gap_and_makes_undercut_beat_staying_out() {
        // A narrow track: over 60 laps a car 1.5 s a lap faster never got past the one ahead
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(pool_lap(50, lap, 94.0, None));
            let ahead = CarAhead {
                vehicle_id: 50,
                gap_s: 0.5,
                passed: false,
            };
            pool.push_lap(pool_lap(51, lap, 92.5, Some(ahead)));
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        // A dry race that stays dry: drizzle would move both cars' pace
        let model = never_rains();
        let forecast = dry_forecast();
        let gap = cal.passing.min_blocked_gap_s;
        // 14 laps to go and fuel for 8, so we stop once whatever we do now
        let ours = CarSimState {
            fuel: fuel_for_laps(8, 2.5),
            race_time_s: 1000.0,
            ..us(medium())
        };
        // Car 2 runs 0.8 s ahead, as heavy but burning little, so it runs to the flag
        let slow = CarSimState {
            burn_per_lap: 0.6,
            race_time_s: 999.2,
            ..ours.clone()
        };
        let slow = treaded(
            CarSimState {
                vehicle_id: 2,
                is_us: false,
                ..slow
            },
            None,
        );
        // Fuel only, as the later stop staying out
        let box_now = Move::BoxNow(keep());
        let (mut held, mut gain_s, mut clean_gain_s) = (0, 0.0, 0.0);
        let races = 8;
        // Mode passing chance at +1.5 s/lap is well under 5%, and individual draws stay low
        let mode_p = 1.0 / (1.0 + (-(cal.passing.intercept + 1.5 * cal.passing.per_pace_delta_s)).exp());
        assert!(mode_p < 0.05, "mode_p={mode_p} passing={:?}", cal.passing);
        for race_id in 0..races {
            let draw = seed(race_id, &cal).draw_idx;
            assert!(cal.passing_chance(draw, 1.5) < 0.15);
            let at = |car: &CarSimState| {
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
            // 1.5 s a lap slower than us, or more when its own level is
            let slow = CarSimState {
                damage_residual_s: (1.5 - (at(&slow) - at(&ours))).max(0.0),
                ..slow.clone()
            };
            let trapped = race(
                RaceLength::Laps { total: 24 },
                dry(),
                vec![ours.clone(), slow],
            );
            let clear = race(RaceLength::Laps { total: 24 }, dry(), vec![ours.clone()]);
            // Staying out, the next lap ends held at the gap behind car 2, which keeps its place
            let mut sim = Simulator::new(&cal, &model, &forecast, &trapped, &[medium(), wet()]);
            let mut state = trapped.clone();
            let mut race_seed = seed(race_id, &cal);
            race_seed.stop_params = params(false);
            sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);
            let behind_s = state.cars[0].race_time_s - state.cars[1].race_time_s;
            if (behind_s - gap).abs() < 1e-9 {
                held += 1;
            }
            let outcome = |root: &RaceState, root_move: &Move| {
                let mut sim = Simulator::new(&cal, &model, &forecast, root, &[medium(), wet()]);
                let mut race_seed = seed(race_id, &cal);
                race_seed.stop_params = params(false);
                sim.simulate_from_root(root_move, &race_seed, &mut KeepDefault)
            };
            let (stay, boxed) = (
                outcome(&trapped, &Move::StayOut),
                outcome(&trapped, &box_now),
            );
            assert!(!stay.ran_dry && !boxed.ran_dry);
            gain_s += stay.total_time_s - boxed.total_time_s;
            clean_gain_s += outcome(&clear, &Move::StayOut).total_time_s
                - outcome(&clear, &box_now).total_time_s;
        }
        let (gain_s, clean_gain_s) = (gain_s / races as f64, clean_gain_s / races as f64);
        assert!(held >= races - 2, "held on {held} of {races}");
        // Boxing now rejoins in clean air; staying out spends the stint stuck behind car 2
        assert!(gain_s > 2.0, "{gain_s} s");
        assert!(
            gain_s > clean_gain_s + 2.0,
            "{gain_s} s against {clean_gain_s} s"
        );
    }

    #[test]
    fn tire_flat_clears_on_tyre_change_while_bodywork_damage_clears_only_on_repair() {
        let cal = calibration(1.0);
        let model = fitted();
        let forecast = dry_forecast();
        let hurt = wheels_off(
            CarSimState {
                heavy_damage: true,
                damage_residual_s: 2.5,
                repair_s: 20.0,
                ..us(medium())
            },
            true,
            true,
        );
        let race_seed = seed(1, &cal);
        let after = |car: &CarSimState, change_tyres: bool, repair_bodywork: bool| {
            let root = race(RaceLength::Laps { total: 30 }, dry(), vec![car.clone()]);
            let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
            let tyres = if change_tyres {
                new_set(medium())
            } else {
                keep()
            };
            let service = PitServiceChoice {
                repair_bodywork,
                ..tyres
            };
            let mut state = root.clone();
            let step = sim.step_lap(
                &mut state,
                &race_seed,
                &Move::BoxNow(service.clone()),
                &mut KeepDefault,
            );
            assert_eq!(step.our_move, Move::BoxNow(service));
            assert!(!step.ran_dry);
            state.cars[0].clone()
        };

        // 1) New tyres clear the flat and the detached wheel, not the bodywork
        let tyres = after(&hurt, true, false);
        assert!(tyres.tyres.iter().all(|t| !t.flat && !t.detached));
        assert_eq!(tyres.damage_residual_s, 2.5);
        assert!(tyres.heavy_damage);
        assert!(tyres.tyres.iter().all(|t| t.laps == 1.0));
        let tread = tyres.tyres[0].tread_pct.unwrap();
        assert!(tread < 100.0 && tread > 95.0);
        assert!(tyres.pitted_this_lap);
        // 2) A repair alone clears the bodywork, not the tyres' age (with a wheel off it can't
        // be had: see `flat_or_detached_wheel_forces_new_tyres_whatever_our_move`)
        let bodywork = wheels_off(hurt.clone(), false, false);
        let repaired = after(&bodywork, false, true);
        assert_eq!(repaired.tyres[0].laps, bodywork.tyres[0].laps + 1.0);
        assert_eq!(repaired.damage_residual_s, 0.0);
        assert!(!repaired.heavy_damage);
        // 3) Both: the repair's 20 s at the stop against the 2.5 s the lap no longer loses
        let both = after(&hurt, true, true);
        assert!(!both.tyres[0].flat && both.damage_residual_s == 0.0);
        let extra_s = both.race_time_s - tyres.race_time_s;
        assert!((extra_s - (20.0 - 2.5)).abs() < 1e-9, "{extra_s}");
    }

    #[test]
    fn root_moves_on_one_seed_share_weather_and_rival_root_decisions() {
        let cal = calibration(1.0);
        let model = fitted();
        let forecast = rain_forecast();
        // Rain falling on four rivals a few seconds apart with 2 to 5 laps of fuel
        let mut cars = vec![CarSimState {
            race_time_s: 1000.0,
            ..us(medium())
        }];
        for i in 0..4 {
            cars.push(CarSimState {
                vehicle_id: 2 + i,
                fuel: fuel_for_laps(2 + i as usize, 2.5),
                race_time_s: 995.0 + 3.0 * i as f64,
                ..rival(medium())
            });
        }
        let root = race(RaceLength::Laps { total: 30 }, downpour(), cars);
        let new_sim = || Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let wets = Move::BoxNow(new_set(wet()));
        let at_root = |outcome: &RaceOutcome| -> Vec<RivalStopTrace> {
            outcome
                .rival_first_stops
                .iter()
                .filter(|stop| stop.lap_idx == 0)
                .cloned()
                .collect()
        };
        let (mut differed, mut root_stops) = (false, 0);
        for race_id in 0..8 {
            // Each move on a simulator of its own, the weather drawn afresh
            let race_seed = seed(race_id, &cal);
            let (mut a, mut b) = (new_sim(), new_sim());
            let stay = a.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);
            let boxed = b.simulate_from_root(&wets, &race_seed, &mut KeepDefault);
            let common = a.cache.weather.len().min(b.cache.weather.len());
            assert!(common > 40, "{common}");
            assert_eq!(a.cache.weather[..common], b.cache.weather[..common]);
            for (x, y) in a.cache.ahead.iter().zip(&b.cache.ahead) {
                if let (Some(x), Some(y)) = (x, y) {
                    assert_eq!(x.ref_lap_s, y.ref_lap_s);
                    assert_eq!(x.lookahead.lap_s(&wet(), 3), y.lookahead.lap_s(&wet(), 3));
                }
            }
            assert_eq!(at_root(&stay), at_root(&boxed));
            root_stops += at_root(&stay).len();
            differed |= stay.total_time_s != boxed.total_time_s;
            // A second move on the first simulator, its grid kept, runs as on a fresh one
            let shared = a.simulate_from_root(&wets, &race_seed, &mut KeepDefault);
            assert_eq!(shared, boxed);
        }
        assert!(differed);
        // The rivals' root stops are drawn, not settled: some stop, some don't
        assert!(root_stops > 0 && root_stops < 32, "{root_stops}");
    }

    #[test]
    fn rival_behind_us_across_the_line_races_us_on_our_lap() {
        // Review: car 2 runs 5 s behind us but hasn't reached the line since we crossed it, so
        // it's a lap count short. A stop must still cost us the place to it, as when it's on
        // our count
        let mut cal = calibration(1.0);
        // Pin the test's ~33 s stop time independently of shipped `lane_loss_s`
        cal.pit_costs.lane_loss_s = 33.0;
        let ours = us(medium());
        let across = CarSimState {
            laps: ours.laps - 1,
            race_time_s: ours.race_time_s + 5.0 - LAP_S,
            ..rival(medium())
        };
        let level = CarSimState {
            race_time_s: ours.race_time_s + 5.0,
            ..rival(medium())
        };
        let fuel_stop = Move::BoxNow(keep());
        let races = 32;
        for rival in [across, level] {
            let root = race(
                RaceLength::Laps { total: 15 },
                dry(),
                vec![ours.clone(), rival.clone()],
            );
            // Its own laps after its line: the root lap's end is still ahead of it
            assert_eq!(root.laps_left(&root.cars[0], LAP_S), 5);
            let behind = usize::from(rival.laps < ours.laps);
            assert_eq!(root.laps_left(&root.cars[1], LAP_S), 5 + behind);
            let (mut stay_first, mut box_second) = (0, 0);
            for race_id in 0..races {
                let [stay, boxed] = [&Move::StayOut, &fuel_stop]
                    .map(|root_move| run(&cal, &dry_forecast(), &root, root_move, race_id));
                for outcome in [&stay, &boxed] {
                    assert!(outcome.reached_flag && !outcome.ran_dry);
                    assert_eq!(outcome.laps_completed, 15);
                }
                stay_first += usize::from(stay.class_position == 1);
                box_second += usize::from(boxed.class_position == 2);
            }
            // It's as quick as us or quicker in some draws, so staying out keeps the place in
            // most; a 30 s stop loses it in the vast majority (cold-level draws can occasionally
            // make the rival >5.5 s/lap slower over 6 laps)
            assert!(
                stay_first >= races as usize / 2,
                "{} laps: {stay_first}",
                rival.laps
            );
            assert!(
                box_second >= (races as usize * 3) / 4,
                "{} laps: {box_second}",
                rival.laps
            );
        }
    }

    #[test]
    fn simulator_terminates_without_nan_on_degenerate_races() {
        let cal = calibration(1.0);
        let at = |laps: u32| CarSimState {
            laps,
            race_time_s: f64::from(laps) * LAP_S,
            ..us(medium())
        };
        let box_now = Move::BoxNow(new_set(medium()));
        // Review Focus #3: at the flag nothing runs, with a lap to go one lap does
        let done = race(RaceLength::Laps { total: 10 }, dry(), vec![at(10)]);
        for root_move in [&Move::StayOut, &box_now] {
            let outcome = run(&cal, &dry_forecast(), &done, root_move, 0);
            assert_eq!(outcome.laps_completed, 10);
            assert!(outcome.our_later_stops.is_empty() && !outcome.ran_dry);
        }
        let last = race(RaceLength::Laps { total: 11 }, dry(), vec![at(10)]);
        assert_eq!(
            run(&cal, &dry_forecast(), &last, &box_now, 0).laps_completed,
            11
        );
        // A clock that ran out, or isn't a number, finishes the lap and the extra one
        for (time_left_s, extra_lap, laps) in [
            (0.0, false, 10),
            (0.0, true, 11),
            (f64::NAN, true, 11),
            (-5.0, false, 10),
            (1.0, false, 11),
            (1.0, true, 12),
        ] {
            let length = RaceLength::Timed {
                time_left_s,
                extra_lap,
            };
            let root = race(length, dry(), vec![at(10)]);
            let outcome = run(&cal, &dry_forecast(), &root, &Move::StayOut, 0);
            assert_eq!(outcome.laps_completed, laps, "{time_left_s} {extra_lap}");
        }
        // A clock that never runs out stops at the cap
        let endless = race(
            RaceLength::Timed {
                time_left_s: 1e12,
                extra_lap: false,
            },
            dry(),
            vec![CarSimState {
                burn_per_lap: 0.0,
                ..at(10)
            }],
        );
        let outcome = run(&cal, &dry_forecast(), &endless, &Move::StayOut, 0);
        assert_eq!(outcome.laps_completed as usize, 10 + MAX_SIM_LAPS);
        assert!(outcome.total_time_s.is_finite());
        assert!(!outcome.reached_flag);

        // Numbers that aren't, on us and on rivals; a field without us; an empty field
        let broken = vec![
            treaded(
                aged(
                    CarSimState {
                        fuel: f64::NAN,
                        burn_per_lap: f64::NAN,
                        tank: f64::NAN,
                        damage_residual_s: f64::NAN,
                        ..at(10)
                    },
                    f64::NAN,
                ),
                Some(f64::NAN),
            ),
            CarSimState {
                fuel: f64::NAN,
                race_time_s: f64::NAN,
                ..rival(medium())
            },
            CarSimState {
                vehicle_id: 3,
                burn_per_lap: f64::INFINITY,
                ..rival(wet())
            },
        ];
        let without_us = broken[1..].to_vec();
        for cars in [broken, without_us, Vec::new()] {
            for length in [
                RaceLength::Laps { total: 15 },
                RaceLength::Timed {
                    time_left_s: 600.0,
                    extra_lap: true,
                },
                RaceLength::Timed {
                    time_left_s: f64::NAN,
                    extra_lap: true,
                },
            ] {
                let size = cars.len();
                let root = race(length, downpour(), cars.clone());
                for root_move in [&Move::StayOut, &box_now] {
                    let outcome = run(&cal, &rain_forecast(), &root, root_move, 2);
                    assert_eq!(outcome.class_size, size);
                    assert!(outcome.class_position <= size);
                    assert!(outcome.laps_completed as usize <= 10 + MAX_SIM_LAPS);
                }
            }
        }
    }

    /// Simulated races a second on one core, 20 cars × 60 laps in light rain. Run with
    /// `just slot cargo test -p bono --no-default-features --release bench_races_per_second --
    /// --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark, for release builds"]
    fn bench_races_per_second() {
        let cal = calibration(1.0);
        let model = fitted();
        let forecast = flat_forecast(0.3, 4, 7200.0);
        let mut cars = vec![CarSimState {
            race_time_s: 1200.0,
            ..us(medium())
        }];
        for i in 0..19 {
            cars.push(CarSimState {
                vehicle_id: 2 + i,
                fuel: 5.0 + 3.5 * i as f64,
                race_time_s: 1180.0 + 2.0 * i as f64,
                ..rival(medium())
            });
        }
        let root = race(RaceLength::Laps { total: 70 }, dry(), cars);
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let moves = [
            Move::StayOut,
            Move::BoxNow(new_set(medium())),
            Move::BoxNow(new_set(wet())),
            Move::BoxOpposite {
                target_vehicle_id: 2,
                service: new_set(medium()),
            },
        ];
        let races = 200;
        let start = std::time::Instant::now();
        for race_id in 0..races {
            sim.simulate_from_root(&Move::StayOut, &seed(race_id, &cal), &mut KeepDefault);
        }
        let alone = races as f64 / start.elapsed().as_secs_f64();
        let start = std::time::Instant::now();
        for race_id in 0..races / moves.len() as u64 {
            let race_seed = seed(race_id, &cal);
            for root_move in &moves {
                sim.simulate_from_root(root_move, &race_seed, &mut KeepDefault);
            }
        }
        let shared = races as f64 / start.elapsed().as_secs_f64();
        println!(
            "{alone:.0} races/s with a seed each, {shared:.0} races/s with {} moves a seed",
            moves.len()
        );
    }

    /// Monza's corners in `v2-5`: force shares and wear ratios
    const MONZA: CornerModel = CornerModel {
        weight: [0.24, 0.157, 0.326, 0.277],
        wear_ratio: [1.0, 0.456, 0.868, 0.763],
    };

    fn new(compound: Compound) -> Option<TyreFit> {
        Some(TyreFit {
            compound,
            used_tread_pct: None,
        })
    }

    fn used(compound: Compound, tread: f64) -> Option<TyreFit> {
        Some(TyreFit {
            compound,
            used_tread_pct: Some(tread),
        })
    }

    fn fit(tyres: [Option<TyreFit>; 4]) -> PitServiceChoice {
        PitServiceChoice { tyres, ..keep() }
    }

    /// `car` with `treads` left, FL FR RL RR
    fn with_treads(mut car: CarSimState, treads: [f64; 4]) -> CarSimState {
        for (tyre, tread) in car.tyres.iter_mut().zip(treads) {
            tyre.tread_pct = Some(tread);
        }
        car
    }

    #[test]
    fn each_corner_wears_at_its_ratio_and_the_first_at_the_floor_forces_its_change() {
        let mut cal = calibration(1.0);
        cal.set_corners(MONZA);
        let rate = cal.our_wear_pct_per_lap(DRAW, &medium(), 0.0);
        // A lap on the dry: each corner loses its share of the most-worn tyre's wear
        let alone = treaded(us(medium()), Some(60.0));
        let root = race(RaceLength::Laps { total: 30 }, dry(), vec![alone]);
        let model = fitted();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut state = root.clone();
        let race_seed = seed(1, &cal);
        sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);
        let race_rate = cal.our_wear_pct_per_lap(race_seed.draw_idx, &medium(), 0.0);
        for (c, tyre) in state.cars[0].tyres.iter().enumerate() {
            let worn = 60.0 - tyre.tread_pct.unwrap();
            assert!(
                (worn - race_rate * MONZA.wear_ratio[c]).abs() < 1e-9,
                "{c}: {worn}"
            );
        }
        // The front left a lap from the floor, the rest well above it: a stop that changes it
        let look = lookahead(&cal, &dry(), &dry_forecast(), 20);
        let car = with_treads(
            us(medium()),
            [WEAR_FLOOR_PCT + 0.5 * rate, 60.0, 40.0, 50.0],
        );
        let chosen = DefaultPolicy::choose(&car, ctx(&cal, &look, 20, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if s.tyres[0].is_some()),
            "{chosen:?}"
        );
        // A rear at the floor alone does the same at its own ratio
        let rear = with_treads(
            us(medium()),
            [
                60.0,
                60.0,
                60.0,
                WEAR_FLOOR_PCT + 0.5 * rate * MONZA.wear_ratio[3],
            ],
        );
        let chosen = DefaultPolicy::choose(&rear, ctx(&cal, &look, 20, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if s.tyres[3].is_some()),
            "{chosen:?}"
        );
    }

    #[test]
    fn a_set_the_inventory_cannot_cover_is_filled_in_where_it_gains_most() {
        let mut cal = calibration(1.0);
        cal.set_corners(MONZA);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 20);
        let inventory = TyreInventory {
            new_dry_left: Some(2),
            used: [
                vec![],
                vec![],
                vec![],
                used(medium(), 89.0).into_iter().collect(),
            ],
            per_corner: true,
            one_compound: false,
        };
        // Under a lap of fuel: a forced stop, on a set 30 laps old on every corner. The used
        // Medium is worth fewer laps on RR
        let car = CarSimState {
            fuel: 2.0,
            ..aged(treaded(us(medium()), Some(60.0)), 30.0)
        };
        assert!(cal.used_tyre_laps(&medium(), 89.0, 3) < 30.0);
        let options = StopOptions::new(
            &car,
            LapContext {
                inventory: &inventory,
                ..ctx(&cal, &look, 20, 4)
            },
        );
        assert!(options.forced());
        let medium_k = look.index(&medium());
        let plan = options
            .fits()
            .into_iter()
            .find(|plan| plan.iter().flatten().any(|fit| fit.compound == medium_k))
            .unwrap();
        // New on the corners whose grip ages most (RL, then FL), the used Medium on RR
        assert_eq!(
            options.service(&plan).tyres,
            [new(medium()), None, new(medium()), used(medium(), 89.0)]
        );
    }

    #[test]
    fn tyres_taken_off_join_the_used_pool() {
        let cal = calibration(1.0);
        let mut car = with_treads(us(medium()), [70.0, 85.0, 60.0, 65.0]);
        let mut inventory = TyreInventory {
            new_dry_left: Some(4),
            per_corner: true,
            ..TyreInventory::default()
        };
        let fronts = fit([new(medium()), new(medium()), None, None]);
        pit(
            &mut car,
            &fronts,
            10,
            &cal.pit_costs,
            &cal,
            &mut inventory,
            FUEL_MARGIN_LAPS,
            None,
            None,
        );
        assert_eq!(inventory.new_dry_left, Some(2));
        assert!(inventory.used[0].contains(&used(medium(), 70.0).unwrap()));
        assert!(inventory.used[1].contains(&used(medium(), 85.0).unwrap()));
        assert!(inventory.used[2].is_empty() && inventory.used[3].is_empty());
        assert_eq!(car.tyres[0].tread_pct, Some(100.0));
        assert_eq!(car.tyres[0].laps, 0.0);
        assert_eq!(car.tyres[2].tread_pct, Some(60.0));
        assert_eq!(car.tyres[2].laps, 10.0);
        // A used tyre leaves the pool and runs from the laps its tread is worth
        let rears = fit([None, None, used(medium(), 70.0), None]);
        inventory.used[2] = vec![used(medium(), 70.0).unwrap()];
        pit(
            &mut car,
            &rears,
            10,
            &cal.pit_costs,
            &cal,
            &mut inventory,
            FUEL_MARGIN_LAPS,
            None,
            None,
        );
        assert!(!inventory.used[2].contains(&used(medium(), 70.0).unwrap()));
        assert!(inventory.used[2].contains(&used(medium(), 60.0).unwrap()));
        assert_eq!(car.tyres[2].laps, cal.used_tyre_laps(&medium(), 70.0, 2));
        assert_eq!(inventory.new_dry_left, Some(2));
    }

    /// Our race on Mediums at 15% tread, 30 laps to go, with `used` on every corner and no new
    /// dry tyre left, under `forecast`
    fn out_of_tyres_race(forecast: &Forecast, used_tyres: Vec<TyreFit>) -> RaceOutcome {
        let cal = calibration(1.0);
        let car = treaded(
            CarSimState {
                fuel: 72.5,
                race_time_s: LAP_S,
                laps: 1,
                ..us(medium())
            },
            Some(15.0),
        );
        let root = RaceState {
            inventory: TyreInventory {
                new_dry_left: Some(0),
                used: std::array::from_fn(|_| used_tyres.clone()),
                per_corner: true,
                one_compound: false,
            },
            ..race(RaceLength::Laps { total: 31 }, dry(), vec![car])
        };
        run(&cal, forecast, &root, &Move::StayOut, 1)
    }

    #[test]
    fn running_out_of_dry_tyres_ends_our_race_like_running_dry() {
        let outcome = out_of_tyres_race(&dry_forecast(), vec![]);
        assert!(outcome.ran_dry && outcome.ran_out_of_tyres, "{outcome:?}");
        assert!(!outcome.reached_flag);
        assert!(outcome.our_later_stops.iter().all(|stop| {
            stop.service
                .tyres
                .iter()
                .flatten()
                .all(|fit| !fit.compound.wet)
        }));
    }

    #[test]
    fn wets_cover_for_no_dry_tyres_only_while_rain_is_possible() {
        let outcome = out_of_tyres_race(&rain_forecast(), vec![]);
        assert!(!outcome.ran_out_of_tyres, "{outcome:?}");
        assert!(outcome.our_later_stops.iter().any(|stop| {
            stop.service
                .tyres
                .iter()
                .flatten()
                .any(|fit| fit.compound.wet)
        }));
    }

    #[test]
    fn the_compound_debt_clears_per_corner() {
        let cal = calibration(1.0);
        let hard = Compound::from_name("Hard");
        let mut car = us(medium());
        car.tyres[0].compound = hard.clone();
        car.tyres[1].compound = hard.clone();
        car.must_change_off = [
            Some(hard.clone()),
            Some(hard.clone()),
            Some(medium()),
            Some(medium()),
        ];
        let mut inventory = TyreInventory::default();
        let mut swapped = car.clone();
        let swap = fit([
            new(medium()),
            new(medium()),
            new(hard.clone()),
            new(hard.clone()),
        ]);
        pit(
            &mut swapped,
            &swap,
            10,
            &cal.pit_costs,
            &cal,
            &mut inventory,
            FUEL_MARGIN_LAPS,
            None,
            None,
        );
        assert!(!swapped.owes());
        let mut fronts = car.clone();
        let medium_fronts = fit([new(medium()), new(medium()), None, None]);
        pit(
            &mut fronts,
            &medium_fronts,
            10,
            &cal.pit_costs,
            &cal,
            &mut inventory,
            FUEL_MARGIN_LAPS,
            None,
            None,
        );
        assert!(fronts.owes());
        assert_eq!(
            fronts.must_change_off,
            [None, None, Some(medium()), Some(medium())]
        );
    }

    #[test]
    fn deferred_pit_exit_after_flag_still_completes_final_outlap() {
        let cal = calibration(1.0);
        let model = never_rains();
        let forecast = dry_forecast();
        // Leader already reached total laps at flag_s = 1000.0; our car pitted before flag_s with
        // pending_outlap_s = 1015.0 >= flag_s.
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 15,
            race_time_s: 1000.0,
            ..rival(medium())
        };
        let ours_pending = CarSimState {
            laps: 14,
            race_time_s: 980.0,
            pending_outlap_s: Some(1015.0),
            ..us(medium())
        };
        let state = race(
            RaceLength::Laps { total: 15 },
            dry(),
            vec![leader.clone(), ours_pending],
        );
        assert!(
            !state.finished(),
            "race must not finish while a car has pending_outlap_s"
        );

        // Run a real midfield pit stop right before flag_s: leader finishes on pass 1 at ~1000 s,
        // our car pits at 980 s -> deferred out-lap lands >= 1000 s and still completes cleanly.
        let leader_before = CarSimState {
            vehicle_id: 2,
            laps: 14,
            race_time_s: 900.0,
            ..rival(medium())
        };
        let ours_before = CarSimState {
            laps: 14,
            race_time_s: 980.0,
            fuel: fuel_for_laps(1, 2.5),
            ..us(medium())
        };
        let root = race(
            RaceLength::Laps { total: 15 },
            dry(),
            vec![leader_before, ours_before],
        );
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut race_seed = seed(0, &cal);
        race_seed.stop_params = params(false);
        let outcome = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
        assert!(outcome.reached_flag && !outcome.ran_dry);
        assert_eq!(outcome.laps_completed, 15);
        assert_eq!(outcome.our_crossings_s.len(), 2);
    }

    #[test]
    fn waiting_and_finished_cars_in_done_are_never_mutated() {
        let cal = calibration(1.0);
        let model = never_rains();
        let forecast = dry_forecast();

        // Root sync pass: car 2 is leader at lap 11, race_time_s = 1005.0 (waits);
        // our car straddles at lap 10, race_time_s = 999.0 and finishes its lap around 1093 s.
        // Also add a same-lap waiting rival at lap 11, race_time_s = 1005.0? Put our car at
        // lap 10, race_time_s = 900.0 catching car 2 (lap 11, race_time_s = 1005.0) on lap 11!
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 11,
            race_time_s: 1005.0,
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 10,
            race_time_s: 900.0,
            ..us(medium())
        };
        let root = race(
            RaceLength::Laps { total: 15 },
            dry(),
            vec![leader.clone(), ours],
        );
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut state = root.clone();
        let mut race_seed = seed(1, &cal);
        race_seed.stop_params = params(false);
        sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);
        // Waiting leader must keep its exact race_time_s and laps untouched
        assert_eq!(state.cars[0].race_time_s, leader.race_time_s);
        assert_eq!(state.cars[0].laps, leader.laps);
        // If our car passed the waiting leader on the same lap count, it stays strictly ahead
        // without mutating the leader
        assert!(
            state.cars[1].race_time_s < leader.race_time_s
                || state.cars[1].race_time_s >= leader.race_time_s + cal.passing.min_blocked_gap_s
                    - 1e-9
        );
    }

    #[test]
    fn deferred_stop_trace_records_exact_lap_idx() {
        let cal = calibration(1.0);
        let model = never_rains();
        let forecast = dry_forecast();
        // Leader at 1000 s, our midfield car at 1080 s (pit exit ~1120 s > 1000 + step_s -> deferred),
        // rival car 3 at 1082 s with pit_requested = true (also deferred).
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 10,
            race_time_s: 1000.0,
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 10,
            race_time_s: 1080.0,
            fuel: fuel_for_laps(1, 2.5),
            ..us(medium())
        };
        let rival_pit = CarSimState {
            vehicle_id: 3,
            laps: 10,
            race_time_s: 1082.0,
            pit_requested: true,
            ..rival(medium())
        };
        let root = race(
            RaceLength::Laps { total: 14 },
            dry(),
            vec![leader, ours, rival_pit],
        );
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut race_seed = seed(0, &cal);
        race_seed.stop_params = params(false);
        // Box on lap 0 (our root lap) and verify rival_first_stops records lap_idx == 0 (not 0-1)
        // and our root stop is NOT misrecorded as a later stop.
        let out = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
        assert!(out.reached_flag && !out.ran_dry);
        let rival_stop = out
            .rival_first_stops
            .iter()
            .find(|s| s.vehicle_id == 3)
            .expect("rival 3 pitted on root lap");
        assert_eq!(rival_stop.lap_idx, 0);
        assert!(
            out.our_later_stops.is_empty(),
            "root stop must not appear in our_later_stops: {:?}",
            out.our_later_stops
        );
    }

    /// Calibration for a class with explicit pace `lap_s` and traffic penalties
    fn class_cal(
        class: &str,
        lap_s: f64,
        slower_penalty_s: f64,
        faster_penalty_s: f64,
    ) -> FittedCalibration {
        let mut pool = LapPool::new();
        for l in 2..=12 {
            let mut row = pool_lap(101, l, lap_s, None);
            row.class = class.into();
            row.is_player = class == "LMP2";
            pool.push_lap(row);
        }
        if slower_penalty_s > 0.0 {
            for l in 13..=24 {
                let mut row = pool_lap(101, l, lap_s + 2.0 * slower_penalty_s, None);
                row.class = class.into();
                row.is_player = class == "LMP2";
                row.slower_passed = 2;
                pool.push_lap(row);
            }
        }
        if faster_penalty_s > 0.0 {
            for l in 25..=36 {
                let mut row = pool_lap(101, l, lap_s + 2.0 * faster_penalty_s, None);
                row.class = class.into();
                row.is_player = class == "LMP2";
                row.faster_passed_by = 2;
                pool.push_lap(row);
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
                vehicle_id: 101,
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
        let mut rng = KeyedRng::new(7, 0, 0, RngPurpose::ParamDraw);
        pool.fit(&ctx, ShippedPriors::shipped(), &mut rng)
    }

    #[test]
    fn slower_other_class_pack_delays_box_now_outlap_and_respects_root_pit_and_pit_gaps() {
        let lmp2_cal = class_cal("LMP2", 94.0, 0.5, 0.0);
        let gt3_cal = Arc::new(class_cal("GT3", 110.0, 0.0, 0.0));
        let model = never_rains();
        let forecast = dry_forecast();

        // Our LMP2 pits at t = 1000 s (shipped lane_loss ~48 s -> sets off ~1048 s, out-lap
        // finishes ~1142 s). Six on-track GT3s finish their root laps at 1148..1158 s (root lap
        // ~1040..1150 s straddles start_i ~1048 s and crosses S/F after 1142 s -> all caught!).
        let ours = CarSimState {
            vehicle_id: 101,
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(10, 2.5),
            ..us(medium())
        };
        let lmp2_root = race(
            RaceLength::Timed {
                time_left_s: 600.0,
                extra_lap: false,
            },
            dry(),
            vec![ours],
        );

        // Place the GT3 pack right in front of our pit-exit rejoin (`start_i ≈ 1000 + lane_loss + fill`)
        let gt3_base_s = 1115.0 + lmp2_cal.pit_costs.lane_loss_s;
        let on_track_gt3s: Vec<CarSimState> = (0..6)
            .map(|k| CarSimState {
                vehicle_id: 200 + k,
                laps: 9,
                race_time_s: gt3_base_s + 2.0 * k as f64,
                fuel: fuel_for_laps(12, 2.0),
                burn_per_lap: 2.0,
                ..rival(medium())
            })
            .collect();
        let gt3_pack = OtherClassModel {
            class: "GT3".into(),
            root: race(
                RaceLength::Timed {
                    time_left_s: 600.0,
                    extra_lap: false,
                },
                dry(),
                on_track_gt3s,
            ),
            cal: gt3_cal.clone(),
            compounds: vec![medium(), wet()],
        };

        // Also test a single GT3 ALREADY in_pit_lane at root (`pending_outlap_s: Some(1025.0)`):
        // it must emit zero Lap-0 pre-pit traffic and must not double-pit on its out-lap.
        let root_pit_gt3 = OtherClassModel {
            class: "GT3".into(),
            root: race(
                RaceLength::Timed {
                    time_left_s: 600.0,
                    extra_lap: false,
                },
                dry(),
                vec![CarSimState {
                    vehicle_id: 250,
                    laps: 9,
                    race_time_s: 1000.0,
                    pending_outlap_s: Some(1025.0),
                    fuel: 0.5, // low pre-refuel reading while stopped in box
                    burn_per_lap: 2.5,
                    ..rival(medium())
                }],
            ),
            cal: gt3_cal.clone(),
            compounds: vec![medium(), wet()],
        };

        let box_now = Move::BoxNow(keep());
        let mut race_seed = seed(0, &lmp2_cal);
        race_seed.stop_params = params(false);

        let mut sim_clear =
            Simulator::new(&lmp2_cal, &model, &forecast, &lmp2_root, &[medium(), wet()]);
        let out_clear = sim_clear.simulate_from_root(&box_now, &race_seed, &mut KeepDefault);

        let mut sim_pack =
            Simulator::new(&lmp2_cal, &model, &forecast, &lmp2_root, &[medium(), wet()])
                .with_other_classes(std::slice::from_ref(&gt3_pack));
        let out_pack = sim_pack.simulate_from_root(&box_now, &race_seed, &mut KeepDefault);

        assert!(
            out_pack.outlap_slower_passed >= 4,
            "expected >=4 GT3s caught on out-lap, got {}",
            out_pack.outlap_slower_passed
        );
        let outlap_delay = out_pack.our_crossings_s[1] - out_clear.our_crossings_s[1];
        assert!(
            outlap_delay > 1.0 && outlap_delay <= 0.15 * 105.0,
            "expected positive bounded out-lap GT3 delay, got {outlap_delay:.2} s"
        );

        // Root in-pit GT3 whose exit is at 1070 s (> our start_i ~1048 s) emits ZERO Lap-0
        // pre-exit traffic on our out-lap, and never double-pits on lap 1.
        let mut late_pit = root_pit_gt3.clone();
        late_pit.root.cars[0].pending_outlap_s = Some(1070.0);
        let mut sim_pit =
            Simulator::new(&lmp2_cal, &model, &forecast, &lmp2_root, &[medium(), wet()])
                .with_other_classes(std::slice::from_ref(&late_pit));
        let out_pit = sim_pit.simulate_from_root(&box_now, &race_seed, &mut KeepDefault);
        assert_eq!(
            out_pit.outlap_slower_passed, 0,
            "root in-pit GT3 exiting at 1060 s must not emit pre-exit on-track traffic"
        );
        // And verify its rollout didn't double-pit immediately after exiting at 1060 s
        let gt3_laps = &sim_pit.cache.other_tracks[0].laps;
        assert!(gt3_laps.len() >= 2);
        assert!(
            (gt3_laps[1].start_s - gt3_laps[0].arrival_s).abs() < 1e-6,
            "root in-pit GT3 double-pitted immediately after exiting: {:?}",
            &gt3_laps[..2]
        );
    }

    #[test]
    fn faster_other_class_interval_containment_counts_pit_exit_overtakes() {
        let gt3_cal = class_cal("GT3", 110.0, 0.0, 0.8);
        let hyp_cal = Arc::new(class_cal("Hypercar", 82.0, 0.0, 0.0));
        let model = never_rains();
        let forecast = dry_forecast();

        // Our GT3 runs a ~110 s lap starting at 1000 s (1000..1110 s).
        // Hypercar starts a lap at 1005 s and finishes it at ~1087 s -> strictly contained in
        // (1000, 1110], so it laps us cleanly.
        let ours = CarSimState {
            vehicle_id: 101,
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(10, 2.5),
            ..us(medium())
        };
        let gt3_root = race(
            RaceLength::Timed {
                time_left_s: 400.0,
                extra_lap: false,
            },
            dry(),
            vec![ours],
        );

        let hyp_on_track = OtherClassModel {
            class: "Hypercar".into(),
            root: race(
                RaceLength::Timed {
                    time_left_s: 400.0,
                    extra_lap: false,
                },
                dry(),
                vec![CarSimState {
                    vehicle_id: 300,
                    laps: 12,
                    race_time_s: 1005.0,
                    fuel: fuel_for_laps(15, 2.0),
                    burn_per_lap: 2.0,
                    ..rival(medium())
                }],
            ),
            cal: hyp_cal.clone(),
            compounds: vec![medium(), wet()],
        };

        // Contrast with a Hypercar sitting in the pit lane spanning [1000, 1070]: its first lap
        // starts at 1070 and finishes ~1152 (> 1110), so zero faster-car overtake on our lap 1.
        let hyp_in_pit = OtherClassModel {
            class: "Hypercar".into(),
            root: race(
                RaceLength::Timed {
                    time_left_s: 400.0,
                    extra_lap: false,
                },
                dry(),
                vec![CarSimState {
                    vehicle_id: 301,
                    laps: 12,
                    race_time_s: 1000.0,
                    pending_outlap_s: Some(1070.0),
                    fuel: fuel_for_laps(15, 2.0),
                    burn_per_lap: 2.0,
                    ..rival(medium())
                }],
            ),
            cal: hyp_cal,
            compounds: vec![medium(), wet()],
        };

        let mut race_seed = seed(0, &gt3_cal);
        race_seed.stop_params = params(false);

        let mut sim_clear =
            Simulator::new(&gt3_cal, &model, &forecast, &gt3_root, &[medium(), wet()]);
        let out_clear = sim_clear.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);

        let mut sim_hyp =
            Simulator::new(&gt3_cal, &model, &forecast, &gt3_root, &[medium(), wet()])
                .with_other_classes(std::slice::from_ref(&hyp_on_track));
        let out_hyp = sim_hyp.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);

        let mut sim_pit =
            Simulator::new(&gt3_cal, &model, &forecast, &gt3_root, &[medium(), wet()])
                .with_other_classes(std::slice::from_ref(&hyp_in_pit));
        let out_pit = sim_pit.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);

        let lap1_delay = out_hyp.our_crossings_s[1] - out_clear.our_crossings_s[1];
        let pit_delay = out_pit.our_crossings_s[1] - out_clear.our_crossings_s[1];
        assert!(
            lap1_delay > 0.3,
            "contained Hypercar lap must add faster_passed_by delay, got {lap1_delay:.3} s"
        );
        assert!(
            pit_delay.abs() < 1e-9,
            "pitted Hypercar must not be counted on lap 1, got {pit_delay:.3} s"
        );
    }

    #[test]
    fn other_class_shares_race_weather_timeline_and_pits_for_rain() {
        let lmp2_cal = class_cal("LMP2", 94.0, 0.3, 0.0);
        let gt3_cal = Arc::new(class_cal("GT3", 109.0, 0.0, 0.0));
        let model = fitted();
        let forecast = rain_forecast();
        let lmp2_root = race(
            RaceLength::Timed {
                time_left_s: 1200.0,
                extra_lap: false,
            },
            downpour(),
            vec![CarSimState {
                vehicle_id: 101,
                laps: 5,
                race_time_s: 600.0,
                fuel: fuel_for_laps(20, 2.5),
                ..us(medium())
            }],
        );
        let gt3_model = OtherClassModel {
            class: "GT3".into(),
            root: race(
                RaceLength::Timed {
                    time_left_s: 1200.0,
                    extra_lap: false,
                },
                downpour(),
                vec![CarSimState {
                    vehicle_id: 200,
                    laps: 4,
                    race_time_s: 605.0,
                    fuel: fuel_for_laps(20, 2.0),
                    burn_per_lap: 2.0,
                    ..rival(medium())
                }],
            ),
            cal: gt3_cal,
            compounds: vec![medium(), wet()],
        };
        let mut saw_gt3_rain_stop = false;
        for race_id in 0..4 {
            let mut race_seed = seed(race_id, &lmp2_cal);
            race_seed.stop_params = params(false);
            let mut sim = Simulator::new(&lmp2_cal, &model, &forecast, &lmp2_root, &[medium(), wet()])
                .with_other_classes(std::slice::from_ref(&gt3_model));
            let _stay = sim.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);
            let weather_after_stay = sim.cache.weather.clone();
            let _boxed =
                sim.simulate_from_root(&Move::BoxNow(new_set(wet())), &race_seed, &mut KeepDefault);
            let common = weather_after_stay.len().min(sim.cache.weather.len());
            assert_eq!(weather_after_stay[..common], sim.cache.weather[..common]);
            let laps = &sim.cache.other_tracks[0].laps;
            if laps.windows(2).any(|w| w[1].start_s - w[0].arrival_s > 10.0) {
                saw_gt3_rain_stop = true;
            }
        }
        assert!(
            saw_gt3_rain_stop,
            "expected GT3 other-class rollout to pit for wets in downpour"
        );
    }

    #[test]
    fn outlap_traffic_counts_deferred_outlap_and_consecutive_blocked_laps() {
        // Narrow track where passing a slower same-class car is hard
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(pool_lap(50, lap, 94.0, None));
            let ahead = CarAhead {
                vehicle_id: 50,
                gap_s: 0.5,
                passed: false,
            };
            pool.push_lap(pool_lap(51, lap, 92.5, Some(ahead)));
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let gt3_cal = Arc::new(class_cal("GT3", 112.0, 0.0, 0.0));
        let model = never_rains();
        let forecast = dry_forecast();

        // Midfield our car pits at 2458 s -> deferred out-lap starts around ~2500 s behind BOTH a
        // 1-lap-down LMP2 (2499 s, 2.5 s/lap slower so we catch it on the out-lap) and 3 slower
        // GT3s finishing around 2600 s.
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 24,
            race_time_s: 2400.0,
            fuel: fuel_for_laps(15, 2.5),
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 24,
            race_time_s: 2458.0,
            fuel: fuel_for_laps(3, 2.5),
            ..us(medium())
        };
        let lapped = CarSimState {
            vehicle_id: 3,
            laps: 23,
            race_time_s: 2500.0,
            fuel: fuel_for_laps(15, 0.5),
            burn_per_lap: 0.5,
            damage_residual_s: 4.0,
            ..rival(medium())
        };
        let root = race(
            RaceLength::Laps { total: 32 },
            dry(),
            vec![leader, ours, lapped],
        );
        let gt3_cars: Vec<CarSimState> = (0..3)
            .map(|k| CarSimState {
                vehicle_id: 200 + k,
                laps: 20,
                race_time_s: 2605.0 + 3.0 * k as f64,
                fuel: fuel_for_laps(15, 2.0),
                burn_per_lap: 2.0,
                ..rival(medium())
            })
            .collect();
        let gt3_model = OtherClassModel {
            class: "GT3".into(),
            root: race(RaceLength::Laps { total: 28 }, dry(), gt3_cars),
            cal: gt3_cal,
            compounds: vec![medium(), wet()],
        };

        let mut total_slower = 0u32;
        let mut total_blocked = 0u32;
        for race_id in 0..8 {
            let mut race_seed = seed(race_id, &cal);
            race_seed.stop_params = params(false);
            race_seed.pit_costs.lane_loss_s = 35.0;
            let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()])
                .with_other_classes(std::slice::from_ref(&gt3_model));
            let out = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
            assert!(!out.ran_dry && out.reached_flag);
            total_slower += out.outlap_slower_passed;
            total_blocked += out.outlap_blocked_laps;
        }
        assert!(total_slower > 0, "expected GT3 passes on deferred out-lap");
        assert!(
            total_blocked >= 6,
            "expected consecutive blocked laps behind lapped LMP2, got {total_blocked}"
        );
    }

    #[test]
    fn other_class_lookahead_horizon_scales_by_class_step_not_our_grid_step() {
        let our_cal = class_cal("HYP", 80.0, 0.0, 0.0);
        let gt3_cal = Arc::new(class_cal("GT3", 120.0, 0.0, 0.0));
        let model = never_rains();
        let forecast = dry_forecast();

        let our_root = race(
            RaceLength::Laps { total: 60 },
            dry(),
            vec![CarSimState {
                laps: 1,
                race_time_s: 80.0,
                fuel: fuel_for_laps(65, 2.0),
                ..us(medium())
            }],
        );
        let sim = Simulator::new(&our_cal, &model, &forecast, &our_root, &[medium(), wet()]);
        let race_seed = seed(1, &our_cal);
        let grid = GridSpec {
            step_s: 80.0,
            start_s: 0.0,
            horizon: 60,
        };
        let mut weather = vec![dry()];
        let mut ahead_steps = Vec::new();
        let mut other_ahead = Vec::new();
        // At t = 4080 s (step = 51 in 80 s Hypercar grid), a 120 s GT3 class has done 34 laps
        // and still has 6 laps left out of class_horizon = 41. Lookahead must cover >= 6 laps,
        // not truncate to 1 by subtracting our 80 s grid step directly.
        fill_class_ahead(
            &mut weather,
            &mut ahead_steps,
            &mut other_ahead,
            grid,
            &sim.env,
            &gt3_cal,
            &[medium(), wet()],
            120.0,
            41,
            None,
            &race_seed,
            51,
        );
        let look = &other_ahead[51].as_ref().expect("filled").lookahead;
        assert!(
            look.laps() >= 6,
            "expected GT3 lookahead >= 6 laps at step 51, got {}",
            look.laps()
        );
    }

    #[test]
    fn root_sync_pass_does_not_ghost_slower_leader_ahead() {
        // Impossible-to-pass circuit: Leader A (car 50, ~94 s/lap + 2 s damage = ~96 s/lap)
        // crossed S/F at 912 s -> root race_time_s = 1008 s (laps = 11); P2 (car 51, ~92.5 s/lap)
        // is 2 s behind on track (laps = 10, root race_time_s = 914 s). Pass 1 is a root sync
        // pass (`until = 1008`): Leader A waits while P2 runs 914 -> ~1006.5 (< 1008). Using
        // `class_step_s` (~92.5) would place Leader A's prev_start at 1008 - 92.5 = 915.5 > 914
        // and ghost P2 straight past for P1; with actual root lap estimation + same-lap straddler
        // protection, P2 must duel/block behind Leader A.
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(pool_lap(50, lap, 94.0, None));
            let ahead = CarAhead {
                vehicle_id: 50,
                gap_s: 0.5,
                passed: false,
            };
            pool.push_lap(pool_lap(51, lap, 92.5, Some(ahead)));
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let model = never_rains();
        let forecast = dry_forecast();

        let leader = CarSimState {
            vehicle_id: 50,
            laps: 11,
            race_time_s: 1008.0,
            fuel: fuel_for_laps(10, 2.5),
            damage_residual_s: 2.0,
            ..rival(medium())
        };
        let ours = CarSimState {
            vehicle_id: 51,
            laps: 10,
            race_time_s: 914.0,
            fuel: fuel_for_laps(10, 2.5),
            ..us(medium())
        };
        let root = race(RaceLength::Laps { total: 13 }, dry(), vec![leader, ours]);
        let mut blocked = 0usize;
        for race_id in 0..8 {
            let mut race_seed = seed(race_id, &cal);
            race_seed.stop_params = params(false);
            let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
            let mut state = root.clone();
            sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);
            assert!(!sim.scratch.runs_track[0] && sim.scratch.runs_track[1]);
            if sim.scratch.blocked[1] {
                blocked += 1;
            }
        }
        assert!(
            blocked >= 7,
            "chasing car on root sync pass must not ghost slower leader ahead, got {blocked}/8"
        );
    }

    #[test]
    fn active_prev_lap_in_same_wave_blocks_catching_car_instead_of_ghosting() {
        // Impossible-to-pass circuit: car 51 (~89 s) is faster than the class-mean wave step
        // (~91.5 s) while lapped car 50 (~94 s + 4 s damage = ~98 s) finishes its previous lap at
        // `bm_t = leader_t + 90.2` (< until ~ leader_t + 91.5). Both cars therefore run on Pass 2
        // (`runs_track == true`), and car 51 arrives at ~leader_t + 89 < bm_t so car 50's
        // completed prev_lap in `done` must block car 51 instead of letting it ghost past.
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(pool_lap(50, lap, 94.0, None));
            let ahead = CarAhead {
                vehicle_id: 50,
                gap_s: 0.5,
                passed: false,
            };
            pool.push_lap(pool_lap(51, lap, 89.0, Some(ahead)));
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let model = never_rains();
        let forecast = dry_forecast();

        let ours = CarSimState {
            vehicle_id: 51,
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(15, 2.5),
            burn_per_lap: 2.5,
            ..us(medium())
        };
        let lapped = CarSimState {
            vehicle_id: 50,
            laps: 9,
            race_time_s: 1086.0,
            fuel: fuel_for_laps(30, 1.0),
            burn_per_lap: 1.0,
            damage_residual_s: 4.0,
            ..rival(medium())
        };
        let root = race(RaceLength::Laps { total: 13 }, dry(), vec![ours, lapped]);
        let mut both_ran_and_blocked = 0usize;
        for race_id in 0..8 {
            let mut race_seed = seed(race_id, &cal);
            race_seed.stop_params = params(false);
            let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
            let mut state = root.clone();
            sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);
            let leader_t = state.cars[0].race_time_s;
            let bm_prev_start = sim.scratch.prev_lap[1].unwrap().0;
            let bm_t = leader_t + 90.2;
            state.cars[1].race_time_s = bm_t;
            sim.scratch.prev_lap[1] = Some((bm_prev_start, bm_t, 90.0));
            sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);
            if sim.scratch.runs_track[0] && sim.scratch.runs_track[1] && sim.scratch.blocked[0] {
                both_ran_and_blocked += 1;
            }
        }
        assert!(
            both_ran_and_blocked >= 6,
            "active car's completed prev_lap must block catching car in same wave, got {both_ran_and_blocked}/8"
        );
    }

    #[test]
    fn rival_heavy_damage_clears_after_pit_stop_and_outlap_block_catches_lap_two() {
        // 1) A rival with `heavy_damage = true` and `damage_residual_s = 0.0` (LMU hides rival
        //    pace loss) must clear `heavy_damage` on its pit stop rather than making phantom extra
        //    stops every stint.
        let mut damaged_rival = CarSimState {
            heavy_damage: true,
            damage_residual_s: 0.0,
            fuel: 5.0,
            ..rival(medium())
        };
        let cal = class_cal("LMP2", 94.0, 0.0, 0.0);
        let mut inv = TyreInventory::default();
        let _ = pit(
            &mut damaged_rival,
            &keep(),
            10,
            &cal.pit_costs,
            &cal,
            &mut inv,
            FUEL_MARGIN_LAPS,
            None,
            None,
        );
        assert!(
            !damaged_rival.heavy_damage,
            "rival pit stop must clear heavy_damage so it does not double/triple-pit"
        );

        // 2) Emerging ~3 s behind a slower lapped train on our out-lap (so we close the gap on
        //    our_own == 2 rather than our_own == 1) must still count `outlap_blocked_laps`.
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(pool_lap(50, lap, 94.0, None));
            let ahead = CarAhead {
                vehicle_id: 50,
                gap_s: 0.5,
                passed: false,
            };
            pool.push_lap(pool_lap(51, lap, 92.5, Some(ahead)));
        }
        let pass_cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let model = never_rains();
        let forecast = dry_forecast();

        // Our car (51, ~92.5 s) pits at 2458 s (+35 s lane + refuel -> exits ~2497 s) ~4.5 s
        // behind lapped car (50, ~94 + 3 s damage = ~97 s, crossing at 2492.5 s): on out-lap
        // (our_own == 1) we close from 4.5 s to ~0.5 s without getting blocked yet, then get
        // blocked behind 50 starting on our_own == 2.
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 24,
            race_time_s: 2400.0,
            fuel: fuel_for_laps(15, 2.5),
            ..rival(medium())
        };
        let ours = CarSimState {
            vehicle_id: 51,
            laps: 24,
            race_time_s: 2458.0,
            fuel: fuel_for_laps(3, 2.5),
            ..us(medium())
        };
        let lapped = CarSimState {
            vehicle_id: 50,
            laps: 23,
            race_time_s: 2490.0,
            fuel: fuel_for_laps(15, 0.5),
            burn_per_lap: 0.5,
            damage_residual_s: 3.0,
            ..rival(medium())
        };
        let root = race(
            RaceLength::Laps { total: 30 },
            dry(),
            vec![leader, ours, lapped],
        );
        let mut total_blocked = 0u32;
        for race_id in 0..8 {
            let mut race_seed = seed(race_id, &pass_cal);
            race_seed.stop_params = params(false);
            race_seed.pit_costs.lane_loss_s = 35.0;
            let mut sim = Simulator::new(&pass_cal, &model, &forecast, &root, &[medium(), wet()]);
            let out = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
            assert!(!out.ran_dry && out.reached_flag);
            total_blocked += out.outlap_blocked_laps;
        }
        assert!(
            total_blocked >= 6,
            "pit-exit traffic caught on lap 2 after exit must count in outlap_blocked_laps, got {total_blocked}"
        );
    }

    #[test]
    fn root_pitting_car_prev_lap_uses_pre_pit_damage_not_repaired_pace() {
        // On Pass 1, damaged lapped car B (vid=50, undamaged ~86 s + 12 s damage = ~98 s) crosses
        // at 1088 (< until ~ 1089.3), pits & repairs (`damage_residual_s -> 0`), and defers.
        // Faster car A (vid=51, ~85 s) starts at 1000 and catches B before 1088. Seeding `done`
        // before `pit()` ensures B's read-only root lap uses its pre-pit damaged pace (~98 s,
        // `prev_start_s ~ 990 < 1000`) instead of post-pit repaired pace (~86 s, `1002 > 1000`),
        // so A interacts with B (blocked or duel loss) rather than ghosting past.
        let mut pool = LapPool::new();
        for lap in 1..=60 {
            pool.push_lap(pool_lap(50, lap, 86.0, None));
            pool.push_lap(pool_lap(51, lap, 85.0, None));
            pool.push_lap(pool_lap(52, lap, 96.0, None));
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let model = never_rains();
        let forecast = dry_forecast();

        let ours = CarSimState {
            vehicle_id: 51,
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(15, 2.5),
            burn_per_lap: 2.5,
            ..us(medium())
        };
        let damaged_pitter = CarSimState {
            vehicle_id: 50,
            laps: 9,
            race_time_s: 1088.0,
            fuel: fuel_for_laps(15, 2.0),
            burn_per_lap: 2.0,
            heavy_damage: true,
            damage_residual_s: 12.0,
            repair_s: 2.0,
            pit_requested: true,
            ..rival(medium())
        };
        let root = race(
            RaceLength::Laps { total: 20 },
            dry(),
            vec![ours, damaged_pitter],
        );
        let mut race_seed = seed(0, &cal);
        race_seed.stop_params = params(false);
        race_seed.pit_costs.lane_loss_s = 30.0;

        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut state = root;
        sim.step_lap(&mut state, &race_seed, &Move::StayOut, &mut KeepDefault);

        assert!(
            state.cars[1].pending_outlap_s.is_some(),
            "damaged rival must pit and defer on Pass 1"
        );
        assert_eq!(
            state.cars[1].damage_residual_s, 0.0,
            "damaged rival must repair bodywork in pit()"
        );
        let ro_b = sim
            .scratch
            .done
            .iter()
            .find(|e| e.car == 1 && !e.mutable)
            .expect("read-only entry for deferred pitting car B");
        assert!(
            ro_b.lap_s > 95.0 && ro_b.prev_start_s < 1000.0,
            "B's root read-only entry must reflect pre-pit 12 s damage, got lap_s={:.2}, prev_start_s={:.2}",
            ro_b.lap_s,
            ro_b.prev_start_s
        );
        let free_arrival_a = sim.scratch.start[0] + sim.scratch.lap_s[0];
        assert!(
            sim.scratch.arrival[0] > free_arrival_a,
            "car A must interact with B (blocked or duel loss) instead of ghosting (arrival={:.3}, free={:.3})",
            sim.scratch.arrival[0],
            free_arrival_a
        );
    }

    #[test]
    fn box_opposite_and_mirror_survive_intermediate_sync_pass_after_deferred_target_pit() {
        // 3-pass trace:
        // - Pass 1 (`until ~ 1095`): leader (1000, damaged ~98 s -> ~1098) runs Lap 11; target
        //   (1060, pit_requested, 36 s stop -> 1096 >= 1095) pits & defers; ours (1099) waits.
        // - Pass 2 (sync pass, `until = leader_s ~ 1098`): target runs its deferred out-lap from
        //   1096, incrementing `own_lap` to 1 and clearing `pitted_this_lap = false`; ours waits.
        // - Pass 3: ours decides its root lap while target has `own_lap == 1` and
        //   `pitted_this_lap == false`. `root_pitted[target]` must preserve target's root stop so
        //   Mirror boxes and BoxOpposite stays out.
        let cal = class_cal("LMP2", 95.0, 0.0, 0.0);
        let model = never_rains();
        let forecast = dry_forecast();

        let leader = CarSimState {
            vehicle_id: 2,
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(15, 2.5),
            damage_residual_s: 3.0,
            ..rival(medium())
        };
        let target = CarSimState {
            vehicle_id: 3,
            laps: 10,
            race_time_s: 1060.0,
            fuel: fuel_for_laps(15, 2.5),
            pit_requested: true,
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 10,
            race_time_s: 1099.0,
            fuel: fuel_for_laps(15, 2.5),
            ..us(medium())
        };
        let root = race(
            RaceLength::Laps { total: 15 },
            dry(),
            vec![leader, target, ours],
        );
        let mut race_seed = seed(0, &cal);
        race_seed.stop_params = params(false);
        race_seed.pit_costs.lane_loss_s = 36.0;

        let mirror = Move::Mirror {
            target_vehicle_id: 3,
            service: keep(),
        };
        let opposite = Move::BoxOpposite {
            target_vehicle_id: 3,
            service: keep(),
        };

        let mut sim_m = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut st_m = root.clone();
        sim_m.step_lap(&mut st_m, &race_seed, &mirror, &mut KeepDefault);
        assert!(
            st_m.cars[1].pending_outlap_s.is_some() && !sim_m.scratch.runs_track[2],
            "Pass 1: target must defer and ours must wait"
        );
        sim_m.step_lap(&mut st_m, &race_seed, &mirror, &mut KeepDefault);
        assert!(
            st_m.cars[1].pending_outlap_s.is_none()
                && !st_m.cars[1].pitted_this_lap
                && !sim_m.scratch.runs_track[2],
            "Pass 2: target must complete deferred out-lap clearing pitted_this_lap while ours still waits"
        );
        let res_m = sim_m.step_lap(&mut st_m, &race_seed, &mirror, &mut KeepDefault);
        assert!(
            matches!(res_m.our_move, Move::BoxNow(_)),
            "Pass 3: Mirror must box after intermediate sync pass cleared pitted_this_lap, got {:?}",
            res_m.our_move
        );

        let mut sim_o = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut st_o = root;
        sim_o.step_lap(&mut st_o, &race_seed, &opposite, &mut KeepDefault);
        sim_o.step_lap(&mut st_o, &race_seed, &opposite, &mut KeepDefault);
        let res_o = sim_o.step_lap(&mut st_o, &race_seed, &opposite, &mut KeepDefault);
        assert_eq!(
            res_o.our_move,
            Move::StayOut,
            "Pass 3: BoxOpposite must stay out after intermediate sync pass cleared pitted_this_lap"
        );
    }

    #[test]
    fn root_done_seeding_is_independent_of_cached_weather_fill_order() {
        // Heavy rain just started on a dry track (`downpour`): `weather[1]` is meaningfully wetter
        // than `weather[0]`. On Pass 1, leader (1000) runs while our car (1099) waits with
        // midpoint weather index `p = 1`. Seeding `done` must fill `weather[1]` explicitly rather
        // than falling back to `state.weather` on a cold cache, so Move 0 and Moves 1..n share
        // bit-for-bit identical Pass 1 read-only entries and outcomes regardless of move order.
        let cal = calibration(1.0);
        let model = fitted();
        let forecast = rain_forecast();
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(15, 2.5),
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 10,
            race_time_s: 1099.0,
            fuel: fuel_for_laps(15, 2.5),
            ..us(medium())
        };
        let root = race(
            RaceLength::Laps { total: 14 },
            downpour(),
            vec![leader, ours],
        );
        let mut race_seed = seed(0, &cal);
        race_seed.stop_params = params(false);

        let mut sim_cold = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut st_cold = root.clone();
        sim_cold.step_lap(&mut st_cold, &race_seed, &Move::StayOut, &mut KeepDefault);
        let ro_cold = *sim_cold
            .scratch
            .done
            .iter()
            .find(|e| e.car == 1 && !e.mutable)
            .expect("waiting car read-only entry on cold cache");

        let mut sim_warm = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let box_wet = Move::BoxNow(new_set(wet()));
        let _ = sim_warm.simulate_from_root(&box_wet, &race_seed, &mut KeepDefault);
        sim_warm.scratch.prev_lap.clear();
        sim_warm.scratch.root_pitted.clear();
        let mut st_warm = root.clone();
        sim_warm.step_lap(&mut st_warm, &race_seed, &Move::StayOut, &mut KeepDefault);
        let ro_warm = *sim_warm
            .scratch
            .done
            .iter()
            .find(|e| e.car == 1 && !e.mutable)
            .expect("waiting car read-only entry on warm cache");

        assert!(
            sim_cold.cache.weather.len() > 1
                && sim_cold.cache.weather[1].wetness(&model.water)
                    > sim_cold.cache.weather[0].wetness(&model.water) + 0.05,
            "test precondition: weather[1] must be meaningfully wetter than weather[0]"
        );
        assert_eq!(
            ro_cold.lap_s.to_bits(),
            ro_warm.lap_s.to_bits(),
            "root read-only lap_s must not depend on prior RaceCache::weather fill"
        );
        assert_eq!(
            ro_cold.prev_start_s.to_bits(),
            ro_warm.prev_start_s.to_bits(),
            "root read-only prev_start_s must not depend on prior RaceCache::weather fill"
        );

        let mut sim_a = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let stay_first = sim_a.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);
        let mut sim_b = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let _ = sim_b.simulate_from_root(&box_wet, &race_seed, &mut KeepDefault);
        let stay_second = sim_b.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);
        assert_eq!(stay_first.total_time_s.to_bits(), stay_second.total_time_s.to_bits());
        assert_eq!(stay_first.our_crossings_s, stay_second.our_crossings_s);
    }

    #[test]
    fn deferred_pitter_race_gap_includes_pit_loss_and_does_not_trigger_cover_ahead() {
        // Direct check: a deferred pitter (`laps = 12`, `race_time_s = 866`, `pending_outlap_s =
        // Some(906)`) has the exact same race gap to a car ahead (`laps = 13`, `race_time_s = 910`)
        // as if it had already run its 68 s out-lap (`laps = 13`, `race_time_s = 974`): +64 s,
        // NOT the pre-pit +24 s that omits the 40 s pit stop.
        let ahead = CarSimState {
            vehicle_id: 2,
            laps: 13,
            race_time_s: 910.0,
            ..rival(medium())
        };
        let deferred = CarSimState {
            laps: 12,
            race_time_s: 866.0,
            pending_outlap_s: Some(906.0),
            ..us(medium())
        };
        let non_deferred = CarSimState {
            laps: 13,
            race_time_s: 974.0,
            pending_outlap_s: None,
            ..us(medium())
        };
        assert!((race_gap_s(&deferred, &ahead, 68.0) - 64.0).abs() < 1e-9);
        assert!(
            (race_gap_s(&deferred, &ahead, 68.0) - race_gap_s(&non_deferred, &ahead, 68.0)).abs()
                < 1e-9
        );

        // Full-field check: in a 0-stop dry sprint where our car sits ~24 s behind `ahead` on the
        // pre-leader sync pass and boxes (deferring with ~35 s pit loss), `ahead` is now ~59 s
        // ahead of our pit exit (>> cover_s = 35 s) and must NOT see `cover = true` and pit.
        let cal = class_cal("Innovative", 68.0, 0.0, 0.0);
        let model = never_rains();
        let forecast = dry_forecast();
        let leader = CarSimState {
            vehicle_id: 3,
            laps: 13,
            race_time_s: 880.0,
            fuel: fuel_for_laps(20, 2.5),
            ..rival(medium())
        };
        let rival_ahead = CarSimState {
            vehicle_id: 2,
            laps: 13,
            race_time_s: 910.0,
            fuel: fuel_for_laps(20, 2.5),
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 12,
            race_time_s: 866.0,
            fuel: fuel_for_laps(20, 2.5),
            ..us(medium())
        };
        let root = race(
            RaceLength::Laps { total: 20 },
            dry(),
            vec![leader, rival_ahead, ours],
        );
        let mut race_seed = seed(0, &cal);
        race_seed.pit_costs.lane_loss_s = 35.0;
        // High kappa so any false `cover = true` immediately forces the rival to pit
        race_seed.stop_params = StopModelParams {
            kappa: 20.0,
            ..params(true)
        };
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let out = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
        assert!(
            out.rival_first_stops.is_empty(),
            "deferred backmarker pit must not trigger cover on rivals far ahead: {:?}",
            out.rival_first_stops
        );
    }

    #[test]
    fn timed_to_flag_stop_near_lap_boundary_avoids_late_splash_and_dash() {
        // Direct boundary checks on `to_flag_laps`:
        // - Lap-limited and expired-clock races stay exact.
        assert_eq!(
            to_flag_laps(&RaceLength::Laps { total: 20 }, 1000.0, 990.0, 15, 100.0),
            15
        );
        assert_eq!(
            to_flag_laps(
                &RaceLength::Timed {
                    time_left_s: -5.0,
                    extra_lap: true,
                },
                1000.0,
                990.0,
                1,
                100.0,
            ),
            1
        );
        // - Wide clock cushion (14.10 laps left -> 15 naive, 14.10 / 0.98 = 14.39 -> 15) adds no extra lap.
        assert_eq!(
            to_flag_laps(
                &RaceLength::Timed {
                    time_left_s: 1410.0,
                    extra_lap: false,
                },
                1000.0,
                990.0,
                15,
                100.0,
            ),
            15
        );
        // - Boundary straddler (14.85 laps left -> 15 naive, 14.85 / 0.98 = 15.15 -> 16) adds +1 lap.
        assert_eq!(
            to_flag_laps(
                &RaceLength::Timed {
                    time_left_s: 1485.0,
                    extra_lap: false,
                },
                1000.0,
                990.0,
                15,
                100.0,
            ),
            16
        );

        // End-to-end simulation: leader (vehicle 2) is ~2.5% faster than class mean (97.5 s vs
        // 100.0 s), and remaining clock (1485 s = 14.85 class-mean laps) crosses into a 16th lap
        // under the faster leader. Boxing at the root with `FuelTarget::ToFlag` must finish the
        // extra lap without a late splash-and-dash or running dry.
        let mut pool = LapPool::new();
        for lap in 2..=12 {
            pool.push_lap(pool_lap(US, lap, 100.0, None));
            pool.push_lap(pool_lap(2, lap, 97.5, None));
            for id in 3..=7 {
                pool.push_lap(pool_lap(id, lap, 100.0, None));
            }
        }
        let cal = calibration_from(&pool, 1.0, &[medium(), wet()]);
        let model = never_rains();
        let forecast = dry_forecast();
        let leader = CarSimState {
            vehicle_id: 2,
            laps: 10,
            race_time_s: 980.0,
            fuel: fuel_for_laps(25, 2.5),
            tank: 80.0,
            ..rival(medium())
        };
        let ours = CarSimState {
            laps: 10,
            race_time_s: 1000.0,
            fuel: fuel_for_laps(4, 2.5),
            tank: 80.0,
            ..us(medium())
        };
        let root = race(
            RaceLength::Timed {
                time_left_s: 1485.0,
                extra_lap: false,
            },
            dry(),
            vec![leader, ours],
        );
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut saw_extra_lap = false;
        for race_id in 0..16 {
            let race_seed = seed(race_id, &cal);
            let out = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
            assert!(
                out.reached_flag && !out.ran_dry,
                "race {race_id} failed to finish cleanly: {out:?}"
            );
            assert!(
                out.our_later_stops.is_empty(),
                "race {race_id} took an unexpected splash-and-dash after ToFlag stop: {:?}",
                out.our_later_stops
            );
            if out.laps_completed >= 26 {
                saw_extra_lap = true;
            }
        }
        assert!(
            saw_extra_lap,
            "expected faster leader to push at least one race past 15 remaining laps (>= 26 total)"
        );
    }

    #[test]
    fn cold_two_tyre_stop_pays_warmup_without_shifting_pit_exit_rejoin() {
        let hard = Compound::from_name("Hard");
        let mut priors = ShippedPriors::shipped().clone();
        priors.classes.clear();
        priors.pit.tyres_after_fuel = true;
        priors.generic.age_slope.dry_slick.mean = [1e-6; KNOT_COUNT];
        priors.generic.age_slope.dry_slick.sd = [1e-6; KNOT_COUNT];
        priors.warmup.rho = 0.70;
        priors.warmup.g_log_per_c = 0.0020;
        priors.warmup.g_log_per_c_sd = 1e-6;
        let mut pool = LapPool::new();
        for l in 2..=8_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(95.0),
                front_compound: Some(hard.clone()),
                rear_compound: Some(hard.clone()),
                wheel_optimal_c: [Some(92.0); 4],
                wheel_carcass_c: [Some(92.0); 4],
                fuel_start_l: Some(50.0),
                fuel_used_l: Some(2.5),
                ..pool_lap(US, l, 95.0, None)
            });
        }
        let fit_ctx = FitContext {
            session: SessionId {
                session_type: "race".into(),
                number: 1,
            },
            track: "Watkins".into(),
            class: "Hyper".into(),
            game_build: None,
            cars: vec![CarNow {
                vehicle_id: US,
                is_player: true,
                class: "Hyper".into(),
                car_model: Some("Ferrari 499P".into()),
                laps_completed: 8,
                tank_capacity_l: Some(90.0),
                energy_left_pct: None,
                in_garage: false,
                finish_status: None,
            }],
            compounds: vec![hard.clone()],
            estimated_lap_time_s: Some(95.0),
            track_temp_c: Some(27.0),
            air_temp_c: Some(27.0),
            tire_warmers: Some(false),
            game_use_per_lap: Some(2.5),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
            min_stop_s: None,
            live_damage: None,
        };
        let mut rng = KeyedRng::new(7, 0, 0, RngPurpose::ParamDraw);
        let mut cal = pool.fit(&fit_ctx, &priors, &mut rng);
        cal.set_corners(CornerModel {
            weight: [0.28, 0.22, 0.28, 0.22],
            wear_ratio: [1.0; 4],
        });

        let left_only = PitServiceChoice {
            fuel: FuelTarget::ToFlag,
            tyres: [
                Some(TyreFit {
                    compound: hard.clone(),
                    used_tread_pct: None,
                }),
                None,
                Some(TyreFit {
                    compound: hard.clone(),
                    used_tread_pct: None,
                }),
                None,
            ],
            repair_bodywork: false,
            post_stop_plan: None,
        };
        // 1) `stop_time_s` difference is purely stationary tyre time (no warmup baked into rejoin).
        let stop_keep = stop_time_s(&cal.pit_costs, false, 15.0, 0, 0.0);
        let stop_left = stop_time_s(&cal.pit_costs, false, 15.0, 2, 0.0);
        assert!(
            ((stop_left - stop_keep) - cal.pit_costs.tyre_change_s * 0.5).abs() < 1e-6,
            "stop_time_s must not include warmup: keep={stop_keep}, left={stop_left}"
        );

        // 2) Over a 5-lap sprint after the stop, fitting 2 cold left tyres loses stationary time
        //    PLUS multi-lap cold warmup (FL+RL weight 0.56 * 65 C deficit).
        let mut ours = CarSimState {
            laps: 20,
            race_time_s: 1900.0,
            fuel: fuel_for_laps(1, 2.5),
            tank: 90.0,
            ..us(hard.clone())
        };
        for t in &mut ours.tyres {
            t.laps = 20.0;
            t.warmup_deficit_c = 0.0;
        }
        let root = race(RaceLength::Laps { total: 25 }, dry(), vec![ours]);
        let model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[hard.clone()]);
        let mut race_seed = seed(1, &cal);
        race_seed.draw_idx = MEAN_DRAW;
        let out_keep = sim.simulate_from_root(&Move::BoxNow(keep()), &race_seed, &mut KeepDefault);
        let out_left =
            sim.simulate_from_root(&Move::BoxNow(left_only), &race_seed, &mut KeepDefault);
        let extra_loss = out_left.total_time_s - out_keep.total_time_s;
        let expected_stationary = stop_left - stop_keep;
        let expected_warmup = cal.warmup_stint_s(
            MEAN_DRAW,
            &[65.0, 0.0, 65.0, 0.0],
            &[false; 4],
            5,
            &[0.28, 0.22, 0.28, 0.22],
            95.0,
        );
        assert!(
            expected_warmup > 5.0,
            "expected > 5 s warmup for cold FL+RL, got {expected_warmup:.2} s"
        );
        assert!(
            (extra_loss - (expected_stationary + expected_warmup)).abs() < 2.0,
            "FL+RL extra loss {extra_loss:.2} s should match stationary ({expected_stationary:.2}) + warmup ({expected_warmup:.2})"
        );
    }

    #[test]
    fn short_final_stint_truncates_warmup_geometric_sum() {
        let hard = Compound::from_name("Hard");
        let mut priors = ShippedPriors::shipped().clone();
        priors.classes.clear();
        priors.pit.tyres_after_fuel = true;
        priors.generic.age_slope.dry_slick.mean = [1e-6; KNOT_COUNT];
        priors.generic.age_slope.dry_slick.sd = [1e-6; KNOT_COUNT];
        priors.warmup.rho = 0.70;
        priors.warmup.g_log_per_c = 0.0020;
        priors.warmup.g_log_per_c_sd = 1e-6;
        let fit_ctx = FitContext {
            session: SessionId {
                session_type: "race".into(),
                number: 1,
            },
            track: "Watkins".into(),
            class: "Hyper".into(),
            game_build: None,
            cars: vec![CarNow {
                vehicle_id: US,
                is_player: true,
                class: "Hyper".into(),
                car_model: None,
                laps_completed: 20,
                tank_capacity_l: Some(90.0),
                energy_left_pct: None,
                in_garage: false,
                finish_status: None,
            }],
            compounds: vec![hard.clone()],
            estimated_lap_time_s: Some(95.0),
            track_temp_c: Some(25.0),
            air_temp_c: Some(25.0),
            tire_warmers: Some(false),
            game_use_per_lap: Some(2.5),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
            min_stop_s: None,
            live_damage: None,
        };
        let mut rng = KeyedRng::new(11, 0, 0, RngPurpose::ParamDraw);
        let cal = LapPool::new().fit(&fit_ctx, &priors, &mut rng);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 2);
        let mut car = CarSimState {
            fuel: 1.0,
            ..us(hard.clone())
        };
        for t in &mut car.tyres {
            t.laps = 0.0;
        }
        let inv = TyreInventory::default();
        let lap_ctx = LapContext {
            cal: &cal,
            draw_idx: MEAN_DRAW,
            lookahead: &look,
            remaining_laps: 2,
            lap_idx: 0,
            pit_window_open: true,
            inventory: &inv,
            our_orders: None,
            stint_orders_active: false,
            our_fuel_laps: None,
        };
        let opts = StopOptions::new(&car, lap_ctx);
        let new_four = [Some(Fit {
            compound: 0,
            used: None,
        }); 4];
        let t_keep = opts.time_to_flag_s(0, &KEEP);
        let t_new = opts.time_to_flag_s(0, &new_four);
        let extra_stop_s = stop_time_s(&cal.pit_costs, false, 6.0, 4, 0.0)
            - stop_time_s(&cal.pit_costs, false, 6.0, 0, 0.0);
        let modeled_warmup_2 = (t_new - t_keep) - extra_stop_s;
        let d0 = cal.fitted_deficit_c(&hard);
        let ref_lap = look.table(true)[0].fresh_lap_s(0);
        let expected_2 = cal.warmup_stint_s(MEAN_DRAW, &[d0; 4], &[false; 4], 2, &[0.25; 4], ref_lap);
        let infinite_horizon = cal.warmup_stint_s(MEAN_DRAW, &[d0; 4], &[false; 4], 40, &[0.25; 4], ref_lap);
        assert!(
            (modeled_warmup_2 - expected_2).abs() < 0.1,
            "2-lap StopOptions warmup {modeled_warmup_2:.3} s should match finite 2-lap sum {expected_2:.3} s"
        );
        assert!(
            modeled_warmup_2 < infinite_horizon - 1.5,
            "2-lap warmup ({modeled_warmup_2:.2} s) must truncate well below infinite horizon ({infinite_horizon:.2} s)"
        );
    }

    #[test]
    fn prefer_order_cannot_strand_car_on_keep_at_wear_floor_when_other_tyres_exist() {
        use super::super::orders::CompoundOrder;

        let cal = calibration(1.0);
        let look = lookahead(&cal, &dry(), &rain_forecast(), 10);
        // Car on Medium at the wear floor (`tread_pct == WEAR_FLOOR_PCT + 0.1` -> wear_laps == 0),
        // with 0 new dry tyres left (only Wets available). Driver set `Prefer(Medium)`.
        let car = CarSimState {
            laps: 15,
            fuel: fuel_for_laps(10, 2.5),
            burn_per_lap: 2.5,
            ..treaded(us(medium()), Some(WEAR_FLOOR_PCT + 0.1))
        };
        let inv = TyreInventory {
            new_dry_left: Some(0),
            ..TyreInventory::default()
        };
        let orders = DriverStrategyOrders {
            compound_preference: Some(CompoundOrder::Prefer(medium())),
            ..DriverStrategyOrders::default()
        };
        let opts = StopOptions::new(
            &car,
            LapContext {
                cal: &cal,
                draw_idx: MEAN_DRAW,
                lookahead: &look,
                remaining_laps: 10,
                lap_idx: 1,
                pit_window_open: true,
                inventory: &inv,
                our_orders: Some(&orders),
                stint_orders_active: true,
                our_fuel_laps: None,
            },
        );
        assert_eq!(opts.wear_laps, 0);
        let fits = opts.fits();
        assert!(
            !fits.contains(&KEEP),
            "KEEP must not be eligible at wear_laps == 0: {fits:?}"
        );
        assert!(
            !opts.stranded(),
            "car with legal Wets available must not be marked stranded by Prefer(Medium): {fits:?}"
        );
    }

    #[test]
    fn step_class_lap_clamps_fuel_margin_on_full_tank_avoiding_false_ran_dry() {
        // Short-tank race (full tank = 4.2 laps) with fuel_margin_laps = 4.0 (allowed by tool up
        // to 5.0). Staying out on a full tank must NOT immediately flag `ran_dry = true`.
        let cal = calibration(1.0);
        let burn = 2.5;
        let car = CarSimState {
            laps: 2,
            fuel: 4.2 * burn,
            tank: 4.2 * burn,
            burn_per_lap: burn,
            ..treaded(us(medium()), None)
        };
        let root = RaceState {
            length: RaceLength::Laps { total: 4 },
            pit_window: None,
            weather: dry(),
            cars: vec![car],
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        };
        let mut dry_model = fitted();
        dry_model.rain.on.a = -100.0;
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(
                DriverStrategyOrders {
                    fuel_margin_laps: Some(4.0),
                    ..DriverStrategyOrders::default()
                },
                1,
            );
        let out = sim.simulate_from_root(&Move::StayOut, &seed(1, &cal), &mut KeepDefault);
        assert!(
            !out.ran_dry,
            "clamped fuel_margin_laps on a full 4.2-lap tank must not mark StayOut ran_dry"
        );
    }

    fn test_fuel_profile() -> FuelSaveProfile {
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
                    dt_ideal_s: 0.25,
                    dt_fixed_s: 0.75,
                },
                CurvePoint {
                    save_pct: 10.0,
                    dt_ideal_s: 0.70,
                    dt_fixed_s: 1.80,
                },
            ],
            s_max: 10.0,
            ranked_zones: Vec::new(),
            uses_energy: false,
            lap_burn: 5.0,
            wot_burn_rate: 0.1,
        }
    }

    #[test]
    fn per_stint_plan_applies_different_save_per_stint_and_pushes_final_stint() {
        // 61-lap race from lap 1, tank = 100 L, push burn = 5.0 L/lap (19 push laps/tank -> 3 stops).
        // Saving 6.0% on stint 1 and stint 2 stretches each to 21 laps; stint 3 pushes 19 laps -> 2 stops!
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(LAP_S),
                fuel_start_l: Some(100.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, LAP_S, None)
            });
        }
        let cal = calibration_from(&pool, 0.0, &[medium()]);
        let car = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = RaceState {
            length: RaceLength::Laps { total: 62 },
            pit_window: None,
            weather: dry(),
            cars: vec![car],
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        };
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let profile = test_fuel_profile();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_fuel_profile(Some(profile));
        let mut plan = StintFuelPlan::new();
        plan.by_stint.insert(1, 6.0.into());
        plan.by_stint.insert(2, 6.0.into());
        plan.by_stint.insert(3, 0.0.into());
        let save_move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan,
        };
        let race_seed = seed(1, &cal);
        let out_push = sim.simulate_from_root(&Move::StayOut, &race_seed, &mut KeepDefault);
        let out_save = sim.simulate_from_root(&save_move, &race_seed, &mut KeepDefault);
        assert!(!out_save.ran_dry, "saving plan must reach the flag safely");
        assert!(
            out_save.our_later_stops.len() < out_push.our_later_stops.len(),
            "saving on stints 1 & 2 should cut a stop vs push-only ({} vs {})",
            out_save.our_later_stops.len(),
            out_push.our_later_stops.len()
        );
        // Verify lap time cost applied during saving stint 1 (stint 1 lap slower than push)
        // and cleared on stint 3 (final stint pushes).
        let lap1_push = out_push.our_crossings_s[1] - out_push.our_crossings_s[0];
        let lap1_save = out_save.our_crossings_s[1] - out_save.our_crossings_s[0];
        assert!(
            lap1_save > lap1_push + 0.15,
            "saving lap on stint 1 must incur physics pace cost ({lap1_save:.2} vs {lap1_push:.2})"
        );
        let last_push = out_push.our_crossings_s.last().unwrap()
            - out_push.our_crossings_s[out_push.our_crossings_s.len() - 2];
        let last_save = out_save.our_crossings_s.last().unwrap()
            - out_save.our_crossings_s[out_save.our_crossings_s.len() - 2];
        assert!(
            (last_save - last_push).abs() < 0.25,
            "final stint 3 must switch back to flat-out push ({last_save:.2} vs {last_push:.2})"
        );
    }

    #[test]
    fn to_flag_fill_defaults_to_push_burn_when_tank_covers_remaining_laps() {
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(LAP_S),
                fuel_start_l: Some(80.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, LAP_S, None)
            });
        }
        let cal = calibration_from(&pool, 0.0, &[medium()]);
        let mut plan = StintFuelPlan::new();
        plan.by_stint.insert(1, 5.0.into());
        plan.by_stint.insert(2, 5.0.into());
        // 10 laps left after boxing: full tank (100 L) easily covers 10 laps at push burn (5 L/lap).
        let car = CarSimState {
            laps: 10,
            fuel: 10.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            active_save: Some(ActiveSave {
                plan,
                save_pct: 5.0,
                lap_cost_s: 0.5,
            }),
            ..treaded(us(medium()), None)
        };
        let root = RaceState {
            length: RaceLength::Laps { total: 20 },
            pit_window: None,
            weather: dry(),
            cars: vec![car],
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        };
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_fuel_profile(Some(test_fuel_profile()));
        let mut state = root.clone();
        let box_to_flag = Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag));
        sim.step_lap(&mut state, &seed(1, &cal), &box_to_flag, &mut KeepDefault);
        let us_after = state.our_car().unwrap();
        assert!(
            us_after.active_save.is_none()
                || us_after.active_save.as_ref().is_some_and(|s| s.save_pct == 0.0),
            "ToFlag stop when push fits in tank must clear saving: {:?}",
            us_after.active_save
        );
        assert!(
            (us_after.burn_per_lap - 5.0).abs() < 0.15,
            "ToFlag stop must revert burn_per_lap to push burn ~5.0, got {:.3}",
            us_after.burn_per_lap
        );
    }

    #[test]
    fn save_stint_applies_default_025_lap_cushion_overridden_by_driver_margin() {
        // 100 L available, 5.0 L/lap push burn, 20 laps to cover:
        // With default 0.25-lap cushion: target_burn = 100 / 20.25 = 4.9383 -> save_pct = 1.2346%.
        // With driver margin = 0.50 laps: target_burn = 100 / 20.50 = 4.8780 -> save_pct = 2.4390%.
        let req_default = required_save_pct_for_laps(100.0, 5.0, 20, DEFAULT_SAVE_CUSHION_LAPS)
            .expect("required save with default 0.25 cushion");
        let req_driver = required_save_pct_for_laps(100.0, 5.0, 20, 0.50)
            .expect("required save with 0.50 driver cushion");
        assert!(
            (req_default - 1.2346).abs() < 0.05,
            "expected ~1.23% save with 0.25-lap cushion, got {req_default:.4}"
        );
        assert!(
            (req_driver - 2.4390).abs() < 0.05,
            "expected ~2.44% save with 0.50-lap driver cushion, got {req_driver:.4}"
        );
    }

    #[test]
    fn final_stint_fuel_save_order_applies_to_post_stop_stint_requiring_saving() {
        // After boxing on lap 1, 20 laps remain to the flag. Full tank (96 L) covers only 19 push
        // laps at 5.0 L/lap (96 / 5.0 - 0.05 = 19.15 -> 19), but covers 20 laps under the driver's
        // `final_stint_fuel = Some(SavePct(5.0))` (burn = 4.75 -> 96 / 4.75 - 0.05 = 20.16 -> 20).
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(LAP_S),
                fuel_start_l: Some(96.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, LAP_S, None)
            });
        }
        let cal = calibration_from(&pool, 0.0, &[medium()]);
        let car = CarSimState {
            laps: 1,
            fuel: 10.0,
            tank: 96.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = RaceState {
            length: RaceLength::Laps { total: 21 },
            pit_window: None,
            weather: dry(),
            cars: vec![car],
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        };
        let orders = DriverStrategyOrders {
            default_fuel: StintFuelTarget::Push.into(),
            final_stint_fuel: Some(StintFuelTarget::SavePct(5.0).into()),
            ..DriverStrategyOrders::default()
        };
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(orders, 1)
            .with_fuel_profile(Some(test_fuel_profile()));
        let mut state = root.clone();
        let box_full = Move::BoxNow(PitServiceChoice::keep(FuelTarget::Full));
        sim.step_lap(&mut state, &seed(1, &cal), &box_full, &mut KeepDefault);
        let us_after = state.our_car().unwrap();
        assert!(
            (us_after.burn_per_lap - 4.75).abs() < 0.15,
            "post-stop final stint reaching the flag via SavePct(5.0) must apply final_stint_fuel (~4.75 L/lap), got {:.3}",
            us_after.burn_per_lap
        );
    }

    #[test]
    fn saving_order_does_not_enforce_025_cushion_as_hard_ran_dry_wall() {
        // Explicit `SavePct(5.0)` order (`fuel_margin_laps = None`), push burn 5.0 L/lap,
        // saving burn 4.75 L/lap, 1 lap remaining (`total = 2, laps = 1`) with 5.50 L aboard
        // (`1.10` push laps, `1.16` saving laps). The 0.25-lap planning cushion must NOT act as
        // a hard `ran_dry` cutoff (5.50 / 4.75 - 0.25 = 0.91 < 1) when 0.75 L spare remains!
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(LAP_S),
                fuel_start_l: Some(96.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, LAP_S, None)
            });
        }
        let cal = calibration_from(&pool, 0.0, &[medium()]);
        let car = CarSimState {
            laps: 1,
            fuel: 5.50,
            tank: 96.0,
            burn_per_lap: 4.75,
            ..treaded(us(medium()), None)
        };
        let root = RaceState {
            length: RaceLength::Laps { total: 2 },
            pit_window: None,
            weather: dry(),
            cars: vec![car],
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        };
        let mut orders = DriverStrategyOrders::default();
        orders
            .stint_fuel
            .insert(1, StintFuelTarget::SavePct(5.0).into());
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(orders, 1)
            .with_fuel_profile(Some(test_fuel_profile()));
        let mv = Move::StayOutSave {
            goal: SaveGoal::DriverOrder,
            plan: StintFuelPlan::single_stint(1, 5.0),
        };
        let out = sim.simulate_from_root(&mv, &seed(1, &cal), &mut KeepDefault);
        assert!(
            !out.ran_dry && out.reached_flag,
            "1.16 saving laps (1.10 push laps) for 1 remaining lap must NOT trigger ran_dry: {out:?}"
        );
    }

    #[test]
    fn final_stint_fuel_does_not_activate_midway_through_non_final_stint() {
        // Tank = 100 L (~19 push laps at 5.0 L/lap). Orders: `default_fuel = Push`,
        // `final_stint_fuel = Some(SavePct(5.0))`. Boxing on lap 1 leaves 26 laps to go
        // (`total = 27`), so stint 2 is NOT final (needs another stop). Six laps later (20 laps to
        // go, still in stint 2 with ~70 L left), stint 2 must still use Push burn (~5.0 L/lap)
        // rather than switching on `final_stint_fuel` mid-stint.
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(LAP_S),
                fuel_start_l: Some(100.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, LAP_S, None)
            });
        }
        let cal = calibration_from(&pool, 0.0, &[medium()]);
        let car = CarSimState {
            laps: 1,
            fuel: 10.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = RaceState {
            length: RaceLength::Laps { total: 27 },
            pit_window: None,
            weather: dry(),
            cars: vec![car],
            inventory: TyreInventory::default(),
            our_fitted_used_pct: [None; 4],
        };
        let orders = DriverStrategyOrders {
            default_fuel: StintFuelTarget::Push.into(),
            final_stint_fuel: Some(StintFuelTarget::SavePct(5.0).into()),
            ..DriverStrategyOrders::default()
        };
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(orders, 1)
            .with_fuel_profile(Some(test_fuel_profile()));
        let s = seed(1, &cal);
        let mut state = root.clone();
        let box_full = Move::BoxNow(PitServiceChoice::keep(FuelTarget::Full));
        sim.step_lap(&mut state, &s, &box_full, &mut KeepDefault);
        // Advance 7 laps into non-final stint 2 (down to 19 laps left, still on stint 2).
        for _ in 0..7 {
            sim.step_lap(&mut state, &s, &box_full, &mut KeepDefault);
        }
        let us_mid = state.our_car().unwrap();
        assert!(
            (us_mid.burn_per_lap - 5.0).abs() < 0.15,
            "non-final stint 2 must NOT activate final_stint_fuel midway when remaining_laps <= tank_laps (burn={:.3})",
            us_mid.burn_per_lap
        );
    }

    #[test]
    fn rival_stretches_up_to_4_pct_to_skip_late_splash_and_pays_lap_cost() {
        let cal = calibration(1.0);
        // Rival needs 20 laps at 2.50 L/lap = 50.0 L (+ 0.05 margin = 50.125 L),
        // starts with 48.9 L -> needs ~2.45% save (<= 4.0%) to reach flag without splashing.
        let stretch_rival = CarSimState {
            vehicle_id: 2,
            is_us: false,
            laps: 1,
            fuel: 48.9,
            tank: 75.0,
            burn_per_lap: 2.50,
            ..rival(medium())
        };
        // Rival needing 6.0% save (> 4.0% cap) must still pit rather than stretch.
        let short_rival = CarSimState {
            vehicle_id: 3,
            is_us: false,
            laps: 1,
            fuel: 47.0,
            tank: 75.0,
            burn_per_lap: 2.50,
            ..rival(medium())
        };
        let root = race(
            RaceLength::Laps { total: 21 },
            dry(),
            vec![
                CarSimState {
                    laps: 1,
                    fuel: 65.0,
                    tank: 75.0,
                    burn_per_lap: 2.50,
                    ..us(medium())
                },
                stretch_rival,
                short_rival,
            ],
        );
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_fuel_profile(Some(test_fuel_profile()));
        let s = seed(7, &cal);
        let mut state = root.clone();
        // Step 1 lap: stretch_rival should activate <= 4% save with positive lap_cost_s;
        // short_rival (> 4% needed) should stay unstretched (`active_save.is_none()`).
        sim.step_lap(&mut state, &s, &Move::StayOut, &mut KeepDefault);
        let r2 = state.cars.iter().find(|c| c.vehicle_id == 2).unwrap();
        let r3 = state.cars.iter().find(|c| c.vehicle_id == 3).unwrap();
        let save2 = r2
            .active_save
            .as_ref()
            .expect("rival needing ~2.5% stretch must activate active_save");
        assert!(
            save2.save_pct > 1.5 && save2.save_pct <= 4.0 && save2.lap_cost_s > 0.0,
            "unexpected rival stretch: {save2:?}"
        );
        assert!(
            r2.burn_per_lap < 2.50,
            "stretching rival burn must drop below push burn, got {}",
            r2.burn_per_lap
        );
        assert!(
            r3.active_save.is_none(),
            "rival needing > 4% stretch must not activate active_save: {:?}",
            r3.active_save
        );

        // Full rollout: stretch_rival finishes 0 stops (no phantom splash), short_rival pits.
        let outcome = sim.simulate_from_root(&Move::StayOut, &s, &mut KeepDefault);
        assert!(
            outcome.rival_first_stops.iter().all(|st| st.vehicle_id != 2),
            "stretching rival within 4% must skip late splash, got {:?}",
            outcome.rival_first_stops
        );
        assert!(
            outcome.rival_first_stops.iter().any(|st| st.vehicle_id == 3),
            "rival needing > 4% must still pit, got {:?}",
            outcome.rival_first_stops
        );
    }

    #[test]
    fn rival_restores_push_burn_before_refill_on_early_stop() {
        let cal = calibration(1.0);
        // Rival starts needing ~2.5% stretch (48.9 L for 20 laps at 2.50 L/lap),
        // BUT has heavy_damage / pit_requested on root lap so it pits immediately for ToFlag.
        // Its post-stop refill must size against unstretched push burn (2.50 L/lap), not stretched burn.
        let pitting_rival = CarSimState {
            vehicle_id: 2,
            is_us: false,
            laps: 1,
            fuel: 48.9,
            tank: 75.0,
            burn_per_lap: 2.50,
            pit_requested: true,
            ..rival(medium())
        };
        let root = race(
            RaceLength::Laps { total: 21 },
            dry(),
            vec![
                CarSimState {
                    laps: 1,
                    fuel: 65.0,
                    tank: 75.0,
                    burn_per_lap: 2.50,
                    ..us(medium())
                },
                pitting_rival,
            ],
        );
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()]);
        let s = seed(1, &cal);
        let mut state = root.clone();
        sim.step_lap(&mut state, &s, &Move::StayOut, &mut KeepDefault);
        let r2 = state.cars.iter().find(|c| c.vehicle_id == 2).unwrap();
        assert!(r2.pitted_this_lap);
        // After pitting for ToFlag with 20 laps left at 2.50 L/lap + 0.05 margin = 50.125 L,
        // minus 1 lap driven (2.50 L) -> >= 47.5 L left (unstretched burn).
        assert!(
            (r2.burn_per_lap - 2.50).abs() < 1e-6 && r2.active_save.is_none(),
            "pitting rival must restore push burn before refill: burn={}, active_save={:?}",
            r2.burn_per_lap,
            r2.active_save
        );
        assert!(
            r2.fuel >= 47.4,
            "refill should cover 20 laps at push burn 2.50 L/lap (got {} L after outlap)",
            r2.fuel
        );
    }

    #[test]
    fn rival_does_not_take_optional_cover_stop_with_one_lap_left() {
        let cal = calibration(1.0);
        let lookahead = SharedLookahead::compute(
            &cal,
            MEAN_DRAW,
            2,
            &never_rains(),
            &dry_forecast(),
            &Scenario {
                inflow: 1.0,
                drying: 1.0,
                rain: 1.0,
            },
            &dry(),
            1,
            LAP_S,
            25,
            &[medium()],
            &mut KeyedRng::new(0, 2, 0, RngPurpose::Lookahead),
        );
        let inv = TyreInventory::default();
        let ctx = LapContext {
            cal: &cal,
            draw_idx: MEAN_DRAW,
            lookahead: &lookahead,
            remaining_laps: 1,
            lap_idx: 5,
            pit_window_open: true,
            inventory: &inv,
            our_orders: None,
            stint_orders_active: false,
            our_fuel_laps: None,
        };
        // Rival with plenty of fuel (10 L for 1 lap) and cover = true must NOT pit on final lap.
        let ok_rival = CarSimState {
            vehicle_id: 2,
            is_us: false,
            fuel: 10.0,
            burn_per_lap: 2.5,
            ..rival(medium())
        };
        let opts_ok = StopOptions::new(&ok_rival, ctx);
        assert!(
            matches!(stop_terms(&opts_ok, true, true), StopTerms::Out),
            "issue #394: rival with fuel to flag must not roll cover stop with 1 lap left"
        );
        // Forced stop (empty tank on final lap) must still return Forced.
        let dry_rival = CarSimState {
            fuel: 1.0,
            ..ok_rival
        };
        let opts_dry = StopOptions::new(&dry_rival, ctx);
        assert!(
            matches!(stop_terms(&opts_dry, true, true), StopTerms::Forced),
            "forced fuel stop with 1 lap left must still return StopTerms::Forced"
        );
    }

    fn cal_5l_burn() -> FittedCalibration {
        let mut pool = LapPool::new();
        for l in 2..=6_i64 {
            pool.push_lap(LapRow {
                is_player: true,
                time_s: Some(LAP_S),
                fuel_start_l: Some(100.0 - 5.0 * (l - 1) as f64),
                fuel_used_l: Some(5.0),
                ..pool_lap(US, l, LAP_S, None)
            });
        }
        calibration_from(&pool, 0.0, &[medium()])
    }

    #[test]
    fn multi_phase_save_then_push_applies_convex_lico_cost_and_switches_to_push_on_until_lap() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let cal = cal_5l_burn();
        let make_root = || {
            let car = CarSimState {
                laps: 5,
                fuel: 98.0, // 20 laps remaining (L6..L25), 20 * 5.0 = 100 L -> needs ~2.5% steady or 8% for 7 laps
                tank: 100.0,
                burn_per_lap: 5.0,
                ..treaded(us(medium()), None)
            };
            race(RaceLength::Laps { total: 25 }, dry(), vec![car])
        };
        let dry_model = never_rains();
        let forecast = dry_forecast();

        // Save 8% until L20 (L6..L19 = 14 laps), then Push on L20..L25 (6 laps).
        // Total average save = 14 * 8 / 20 = 5.6%.
        let front_load = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(8.0),
                bound: Some(PhaseBound::UntilRaceLap(20)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .unwrap();
        let steady = StintFuelSchedule::Constant(StintFuelTarget::SavePct(5.6));

        let root = make_root();
        let mut sim_front = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_stint_start_lap(1)
            .with_fuel_profile(Some(test_fuel_profile()))
            .with_custom_fuel(Some(front_load));
        let mut sim_steady = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_stint_start_lap(1)
            .with_fuel_profile(Some(test_fuel_profile()))
            .with_custom_fuel(Some(steady));
        let s = seed(1, &cal);

        // Step lap by lap on sim_front to verify L19 saves 8% and L20 switches to 0% push.
        let mut state_f = root.clone();
        let mut save_on_l19 = None;
        let mut save_on_l20 = None;
        for _ in 0..20 {
            let next_race_lap = state_f.cars[0].laps + 1;
            sim_front.step_lap(&mut state_f, &s, &Move::StayOut, &mut KeepDefault);
            let pct = state_f.cars[0]
                .active_save
                .as_ref()
                .map_or(0.0, |a| a.save_pct);
            if next_race_lap == 19 {
                save_on_l19 = Some(pct);
            } else if next_race_lap == 20 {
                save_on_l20 = Some(pct);
            }
        }
        assert!(
            (save_on_l19.unwrap() - 8.0).abs() < 1e-6,
            "L19 must save 8.0%, got {:?}",
            save_on_l19
        );
        assert!(
            save_on_l20.unwrap() < 1e-6,
            "L20 must switch to 0% push, got {:?}",
            save_on_l20
        );

        let out_front = sim_front.simulate_from_root(&Move::StayOut, &s, &mut KeepDefault);
        let out_steady = sim_steady.simulate_from_root(&Move::StayOut, &s, &mut KeepDefault);
        assert!(!out_front.ran_dry && !out_steady.ran_dry);
        assert!(
            out_front.total_time_s > out_steady.total_time_s + 0.05,
            "convex LiCo cost must make clean-air 8%-then-push ({:.3}s) strictly slower than steady 5.6% ({:.3}s)",
            out_front.total_time_s,
            out_steady.total_time_s
        );
    }

    #[test]
    fn future_stint_stint_laps_schedule_activates_after_simulated_pit_stop() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule, StintFuelTarget};

        let cal = cal_5l_burn();
        let car = CarSimState {
            laps: 10,
            fuel: 10.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 22 }, dry(), vec![car]);
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            2,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::StintLaps(5)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(orders, 1)
            .with_stint_start_lap(1)
            .with_fuel_profile(Some(test_fuel_profile()));
        let s = seed(1, &cal);
        let mut state = root.clone();
        let box_full = Move::BoxNow(PitServiceChoice::keep(FuelTarget::Full));
        let mut stint2_saves = Vec::new();
        for step_idx in 0..8 {
            let mv = if step_idx == 0 {
                box_full.clone()
            } else {
                Move::StayOut
            };
            sim.step_lap(&mut state, &s, &mv, &mut KeepDefault);
            stint2_saves.push(
                state.cars[0]
                    .active_save
                    .as_ref()
                    .map_or(0.0, |a| a.save_pct),
            );
        }
        // Stint 2 laps 1..=5 (indices 0..5) must save 8.0%; laps 6..8 (indices 5..8) must push (0.0%).
        for (i, &pct) in stint2_saves[..5].iter().enumerate() {
            assert!(
                (pct - 8.0).abs() < 1e-6,
                "stint 2 lap {} must save 8.0%, got {pct}",
                i + 1
            );
        }
        for (i, &pct) in stint2_saves[5..].iter().enumerate() {
            assert!(
                pct < 1e-6,
                "stint 2 lap {} must push (0.0%), got {pct}",
                i + 6
            );
        }
    }

    #[test]
    fn dynamic_push_when_banked_drops_auto_save_only_when_all_stints_covered_at_banked_margin() {
        let cal = cal_5l_burn();
        let dry_model = never_rains();
        let forecast = dry_forecast();

        // Case 1: Final stint SkipFinalSplash (stop_saving_when_banked = true) with enough fuel
        // at push + banked margin (0.05 + 0.25 = 0.30 laps -> 10.30 * 5 = 51.5 L): drops to 0% push.
        let car_final = CarSimState {
            laps: 10,
            fuel: 55.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root_final = race(RaceLength::Laps { total: 20 }, dry(), vec![car_final]);
        let mut plan_skip = StintFuelPlan::single_stint(1, 5.0);
        plan_skip.stop_saving_when_banked = true;
        let mv_skip = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: plan_skip.clone(),
        };
        let mut sim1 = Simulator::new(&cal, &dry_model, &forecast, &root_final, &[medium()])
            .with_fuel_profile(Some(test_fuel_profile()));
        let s = seed(1, &cal);
        let mut st1 = root_final.clone();
        sim1.step_lap(&mut st1, &s, &mv_skip, &mut KeepDefault);
        let active1 = st1.cars[0]
            .active_save
            .as_ref()
            .expect("active_save plan must be preserved when banked");
        assert!(
            active1.save_pct < 1e-6,
            "banked SkipFinalSplash must drop to 0% push, got {}",
            active1.save_pct
        );

        // Case 2: 2-stint CutStopAcrossRace with integer slack (41 laps left, 20 push laps/stint
        // at 0.30 margin -> 19 push laps/stint, total 38 < 41): must NOT drop Stint 1 to 0% on L1!
        let car_2s = CarSimState {
            laps: 1,
            fuel: 100.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root_2s = race(RaceLength::Laps { total: 42 }, dry(), vec![car_2s]);
        let mut plan_cut = StintFuelPlan {
            by_stint: std::collections::BTreeMap::from([(1, 4.0.into()), (2, 4.0.into())]),
            stop_saving_when_banked: true,
        };
        let mv_cut = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: plan_cut.clone(),
        };
        let mut sim2 = Simulator::new(&cal, &dry_model, &forecast, &root_2s, &[medium()])
            .with_fuel_profile(Some(test_fuel_profile()));
        let mut st2 = root_2s.clone();
        sim2.step_lap(&mut st2, &s, &mv_cut, &mut KeepDefault);
        let pct2 = st2.cars[0].active_save.as_ref().map_or(0.0, |a| a.save_pct);
        assert!(
            (pct2 - 4.0).abs() < 1e-6,
            "2-stint CutStopAcrossRace not yet banked across all stints must keep saving 4%, got {pct2}"
        );

        // Case 3: BridgeToEvent (stop_saving_when_banked = false) must NEVER auto-clear even when
        // fuel covers remaining laps at push burn.
        plan_cut.stop_saving_when_banked = false;
        let mv_bridge = Move::StayOutSave {
            goal: SaveGoal::BridgeToEvent,
            plan: StintFuelPlan::single_stint(1, 5.0),
        };
        let mut sim3 = Simulator::new(&cal, &dry_model, &forecast, &root_final, &[medium()])
            .with_fuel_profile(Some(test_fuel_profile()));
        let mut st3 = root_final;
        sim3.step_lap(&mut st3, &s, &mv_bridge, &mut KeepDefault);
        let pct3 = st3.cars[0].active_save.as_ref().map_or(0.0, |a| a.save_pct);
        assert!(
            (pct3 - 5.0).abs() < 1e-6,
            "BridgeToEvent must not drop saving when stop_saving_when_banked == false, got {pct3}"
        );
    }

    #[test]
    fn to_flag_fill_integrates_future_stint_multi_phase_schedule() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let cal = cal_5l_burn();
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let car = CarSimState {
            laps: 0,
            fuel: 10.0,
            tank: 110.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 21 }, dry(), vec![car]);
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
        let box_to_flag = Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag));
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(orders, 1)
            .with_fuel_profile(Some(test_fuel_profile()));
        let outcome = sim.simulate_from_root(&box_to_flag, &seed(1, &cal), &mut KeepDefault);
        assert!(
            !outcome.ran_dry && outcome.reached_flag,
            "multi-phase ToFlag fill must reach the flag without running dry: {outcome:?}"
        );
        assert!(
            outcome.our_later_stops.is_empty(),
            "multi-phase ToFlag fill must not underfill and cause a late splash: {:?}",
            outcome.our_later_stops
        );
    }

    #[test]
    fn default_policy_max_stay_accounts_for_later_saving_phase_during_opening_push() {
        use super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let cal = cal_5l_burn();
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let mut car = CarSimState {
            laps: 0,
            fuel: 94.5,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        for t in &mut car.tyres {
            t.laps = 15.0;
        }
        let root = race(RaceLength::Laps { total: 20 }, dry(), vec![car]);
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: Some(PhaseBound::StintLaps(3)),
                },
                FuelPhase {
                    target: StintFuelTarget::SavePct(10.0),
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_orders(orders, 1)
            .with_fuel_profile(Some(test_fuel_profile()));
        let outcome = sim.simulate_from_root(&Move::StayOut, &seed(1, &cal), &mut KeepDefault);
        assert!(
            !outcome.ran_dry && outcome.reached_flag,
            "opening push then save must reach the flag: {outcome:?}"
        );
        assert!(
            outcome.our_later_stops.is_empty(),
            "DefaultPolicy must see later saving phase in max_stay and avoid pitting during push laps: {:?}",
            outcome.our_later_stops
        );
    }

    #[test]
    fn step_lap_resets_our_stint_start_lap_on_race_id_change() {
        let cal = cal_5l_burn();
        let dry_model = never_rains();
        let forecast = dry_forecast();
        let car = CarSimState {
            laps: 5,
            fuel: 50.0,
            tank: 100.0,
            burn_per_lap: 5.0,
            ..treaded(us(medium()), None)
        };
        let root = race(RaceLength::Laps { total: 20 }, dry(), vec![car]);
        let mut sim = Simulator::new(&cal, &dry_model, &forecast, &root, &[medium()])
            .with_stint_start_lap(1);
        let mut s1 = root.clone();
        sim.step_lap(
            &mut s1,
            &seed(1, &cal),
            &Move::BoxNow(PitServiceChoice::keep(FuelTarget::Full)),
            &mut KeepDefault,
        );
        assert_eq!(sim.scratch.our_stint_start_lap, 6);
        let mut s2 = root;
        sim.step_lap(&mut s2, &seed(2, &cal), &Move::StayOut, &mut KeepDefault);
        assert_eq!(
            sim.scratch.our_stint_start_lap, 1,
            "switching seed.race_id in step_lap must reset scratch.our_stint_start_lap"
        );
    }
}
