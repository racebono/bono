//! Stage 2's simulator (`ENGINEER_V2_STRATEGY.md`, 2.2): the state a simulated race carries, the
//! forecast look-ahead every car shares on a lap, the rivals' score-and-react stops, our default
//! policy after the root move, and the full field run lap by lap in track order, with passing,
//! from a root move on a race's seed.

use super::{
    Compound, FuelTarget, Move, PitServiceChoice,
    calibration::{
        DRAWS, FittedCalibration, LapConditions, PitCosts, RivalStartingState, WEAR_FLOOR_PCT,
    },
    math::{KeyedRng, RngPurpose, sigmoid},
    priors::{StopModelParams, StopModelPrior},
};
use crate::engineer::weather::{
    Fitted as WeatherFitted, Forecast, STEPS,
    scenario::{Scenario, WeatherState, advance, normal, start_scenario},
};

/// The look-ahead's continuation draws of the weather (the spec's 8)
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
const FUEL_MARGIN_LAPS: f64 = 0.05;
/// Slack (laps) on the fuel a load lasts, so a fill for `n` laps lasts `n` whatever the rounding
const FUEL_ROUNDING_LAPS: f64 = 1e-9;
/// The fast skip: fuel or energy for this many laps beyond the flag is far from the limit
const SKIP_FUEL_MARGIN_LAPS: f64 = 2.0;
/// The stop model reads `ln` of at least this many laps of fuel
const MIN_LOG_FUEL_LAPS: f64 = 0.1;
/// Laps of fuel when the burn is 0 or not a number: as good as endless
const ENDLESS_LAPS: f64 = 1e6;
/// Δ's bound (s), so an impossible option stays a number
const MAX_GAIN_S: f64 = 1e4;
/// The most laps one simulated race runs: a guard against a malformed race length
const MAX_SIM_LAPS: usize = 300;
/// The look-ahead covers this share more laps of a timed race than the reference clock counts at
/// the root, as the real leader is slower than the reference lap (see [`Simulator`])...
const HORIZON_SHARE: f64 = 1.25;
/// ...and this many more
const HORIZON_EXTRA_LAPS: usize = 2;
/// A drawn standard normal is held within this many spreads, so a rival's hidden fuel and burn
/// and the lane loss stay physical
const MAX_DRAW_SDS: f64 = 3.0;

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

/// One car of our class in a simulated race
#[derive(Clone, Debug, PartialEq)]
pub struct CarSimState {
    pub vehicle_id: i64,
    pub is_us: bool,
    pub compound: Compound,
    /// Laps on the current set
    pub tyre_age_laps: f64,
    /// Fuel (L), or energy (%) in an energy class, at the end of the current lap
    pub fuel: f64,
    /// Fuel or energy used per lap
    pub burn_per_lap: f64,
    /// What a full tank holds (L), or 100 (%)
    pub tank: f64,
    /// Our most-worn tyre's tread left (%); `None` for a rival, whose wear LMU hides
    pub wear_left_pct: Option<f64>,
    pub tire_flat: bool,
    pub wheel_detached: bool,
    /// Unrepaired heavy damage: the stop model's `damage`
    pub heavy_damage: bool,
    /// Pace lost per lap to bodywork damage (s) until a repair: ours from the calibration, a
    /// rival's 0 (LMU doesn't show it)
    pub damage_residual_s: f64,
    /// How long repairing that damage takes at a stop (s)
    pub repair_s: f64,
    /// `pit_state == requested` at the root
    pub pit_requested: bool,
    /// Pitted at the end of the lap just run, for the stop model's `cover`
    pub pitted_this_lap: bool,
    /// Still owes the rules a stop onto another compound
    pub must_change_compound: bool,
    /// Since the start (s)
    pub race_time_s: f64,
    pub laps: u32,
}

impl CarSimState {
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
}

/// A simulated race between laps: each car as it crosses the line at the end of its current lap,
/// before any stop there. At the root that's the lap in progress, projected to its end; `laps`
/// counts it
#[derive(Clone, Debug, PartialEq)]
pub struct RaceState {
    pub length: RaceLength,
    /// The first and last laps a stop may end, when the rules set a pit window
    pub pit_window: Option<(u32, u32)>,
    pub weather: WeatherState,
    /// Every car of our class, us included
    pub cars: Vec<CarSimState>,
}

impl RaceState {
    /// Whether a stop may end lap `lap`
    pub fn pit_window_open(&self, lap: u32) -> bool {
        self.pit_window
            .is_none_or(|(first, last)| (first..=last).contains(&lap))
    }

    /// Laps to the flag after the line just crossed, 0 once it has fallen. In a timed race, the
    /// clock left over `lap_s` a lap, at least one lap while there's time left: an estimate,
    /// re-read every lap
    pub fn laps_left(&self, lap_s: f64) -> usize {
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

    /// The flag has fallen
    fn finished(&self) -> bool {
        matches!(self.length, RaceLength::Laps { total } if self.leader_laps() >= total)
    }

    /// A timed race whose clock ran out on the lap just finished becomes a race of that lap and
    /// the extra one, if any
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

    /// The class leader's laps
    fn leader_laps(&self) -> u32 {
        self.cars.iter().map(|car| car.laps).max().unwrap_or(0)
    }

    /// When the class leader crossed the line (s)
    fn leader_time_s(&self) -> f64 {
        let laps = self.leader_laps();
        self.cars
            .iter()
            .filter(|car| car.laps == laps)
            .map(|car| car.race_time_s)
            .min_by(f64::total_cmp)
            .unwrap_or(0.0)
    }

    /// Laps to the flag the look-ahead covers at the root, the reference lap being `lap_s`
    fn horizon_laps(&self, lap_s: f64) -> usize {
        let laps = self.laps_left(lap_s);
        let laps = match self.length {
            RaceLength::Laps { .. } => laps,
            RaceLength::Timed { .. } => {
                (laps as f64 * HORIZON_SHARE).ceil() as usize + HORIZON_EXTRA_LAPS
            }
        };
        laps.min(MAX_SIM_LAPS)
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
    /// The chance of each wetness step on each lap ahead to the horizon; later laps keep the last
    steps: Vec<[f64; 6]>,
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
    /// covered. Each lap's pace is then the expected time over those wetness steps under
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
        let now = usize::from(state.step.min(5));
        let skipped = laps == 0
            || !(lap_s > 0.0 && lap_s.is_finite())
            || (state.level == 0 && now == 0 && no_rain_from(forecast, state.t));
        let steps = if skipped {
            let mut only = [0.0; 6];
            only[now] = 1.0;
            vec![only]
        } else {
            let horizon = full_tank_laps
                .clamp(LOOKAHEAD_LAPS, MAX_LOOKAHEAD_LAPS)
                .min(laps);
            let mut steps = vec![[0.0; 6]; horizon];
            for _ in 0..LOOKAHEAD_DRAWS {
                let mut ahead = state.clone();
                advance(weather_model, forecast, sc, &mut ahead, lap_s / 2.0, rng);
                for (k, lap) in steps.iter_mut().enumerate() {
                    if k > 0 {
                        advance(weather_model, forecast, sc, &mut ahead, lap_s, rng);
                    }
                    lap[usize::from(ahead.step.min(5))] += 1.0 / LOOKAHEAD_DRAWS as f64;
                }
            }
            steps
        };
        let compounds = if compounds.is_empty() {
            vec![Compound::from_name("")]
        } else {
            compounds.to_vec()
        };
        let age_unit = cal.tyre_wear_multiplier();
        let conditions = |compound, step: usize, tyre_age, load| LapConditions {
            compound,
            wetness: STEPS[step],
            tyre_age,
            load,
            lapped: false,
            track_c: state.track_c,
        };
        let ours = compounds
            .iter()
            .map(|compound| {
                pace_sums(&steps, laps, age_unit, |step, age, load| {
                    let lap = conditions(compound, step, age, load);
                    cal.lap_time_s(draw_idx, our_vehicle_id, &lap)
                })
            })
            .collect();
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
            skipped_weather_draws: skipped,
        }
    }

    /// Laps to the flag the tables cover
    pub fn laps(&self) -> usize {
        self.ours[0].fresh.len() - 1
    }

    /// Our expected clear-road time (s) on lap `k` ahead, on a fresh set of `compound` with no
    /// load; past the flag, the last lap's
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

    /// The wetness steps' chances on lap `k` ahead
    fn steps_on(&self, k: usize) -> &[f64; 6] {
        &self.steps[k.min(self.steps.len() - 1)]
    }
}

/// The running sums over `laps` for one car and compound, `lap(step, tyre age, load)` giving its
/// lap time at a wetness step. At each step the laps reach: fresh and empty, and the slopes per
/// lap on the set (its age counted × `age_unit`, the tyre-wear multiplier) and per unit of load
fn pace_sums(
    steps: &[[f64; 6]],
    laps: usize,
    age_unit: f64,
    lap: impl Fn(usize, f64, f64) -> f64,
) -> PaceSums {
    let mut by_step = [[0.0; 3]; 6];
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
            std::array::from_fn(|i| (0..6).map(|step| chances[step] * by_step[step][i]).sum());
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

    /// The expected time (s) of laps `from..to`, starting them `age` laps into the set with `load`
    /// aboard and burning `burn` a lap:
    /// `Σ fresh_k + age_k·(age + k − from) + load_k·(load − burn·(k − from))`
    fn stint_s(&self, from: usize, to: usize, age: f64, load: f64, burn: f64) -> f64 {
        if to <= from {
            return 0.0;
        }
        let over = |sum: &[f64]| sum[to] - sum[from];
        let start = from as f64;
        over(&self.fresh)
            + (age - start) * over(&self.age)
            + over(&self.age_k)
            + (load + burn * start) * over(&self.load)
            - burn * over(&self.load_k)
    }
}

/// The same compound name, in any case; an empty name (a generic compound) matches none
fn same_name(a: &Compound, b: &Compound) -> bool {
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

/// What every car's stop decision on one simulated lap reads
#[derive(Clone, Copy, Debug)]
pub struct LapContext<'a> {
    pub cal: &'a FittedCalibration,
    /// The race's parameter draw
    pub draw_idx: usize,
    pub lookahead: &'a SharedLookahead,
    /// Laps to the flag after this one: a stop at the end of this lap serves this many
    pub remaining_laps: usize,
    /// 0 on the root lap, whose decisions are the live ones
    pub lap_idx: usize,
    pub pit_window_open: bool,
}

/// A rival's stop at the end of this lap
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
/// forces a stop before the final lap. Then the fast skip: far from the fuel limit, with fresh
/// tyres of no compound worth a lane loss to the flag, nothing to cover, no heavy damage and no
/// compound owed, it stays out. Otherwise
/// `sigmoid(λ·Δ + φ·ln(laps of fuel) + κ·cover + δ·damage + b)`, with Δ as `StopOptions` sets it
/// out, and without `λ·Δ` on fuel-only timing. A stop takes the best service now from the
/// look-ahead. `cover`: a class car within one pit loss of it, us included, stopped last lap
pub fn rival_stop_chance(
    params: &StopModelParams,
    car: &CarSimState,
    ctx: LapContext,
    cover: bool,
) -> RivalDecision {
    let stays_out = RivalDecision {
        pit_chance: 0.0,
        service: None,
    };
    let options = StopOptions::new(car, ctx);
    if options.laps == 0 {
        return stays_out;
    }
    if (ctx.lap_idx == 0 && car.pit_requested) || options.forced() {
        return RivalDecision {
            pit_chance: 1.0,
            service: Some(options.service(options.best_now().1)),
        };
    }
    if !ctx.pit_window_open {
        return stays_out;
    }
    let fuel_laps = car.fuel_laps();
    if fuel_laps > options.laps as f64 + SKIP_FUEL_MARGIN_LAPS
        && !cover
        && !car.heavy_damage
        && !options.owes
        && options.switch_gain_s() < non_neg(ctx.cal.pit_costs.lane_loss_s)
    {
        return stays_out;
    }
    let (now_s, fit) = options.best_now();
    let timing = if params.use_fuel_only_timing {
        0.0
    } else {
        params.lambda * options.gain_s(now_s)
    };
    let x = timing
        + params.phi * fuel_laps.max(MIN_LOG_FUEL_LAPS).ln()
        + params.kappa * f64::from(u8::from(cover))
        + params.delta * f64::from(u8::from(car.heavy_damage))
        + params.bias;
    let chance = sigmoid(x);
    RivalDecision {
        pit_chance: if chance.is_nan() { 0.0 } else { chance },
        service: Some(options.service(fit)),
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
            return Move::BoxNow(options.service(options.best_now().1));
        }
        if !ctx.pit_window_open || options.laps <= 1 {
            return Move::StayOut;
        }
        let (now_s, fit) = options.best_now();
        if options.gain_s(now_s) > 0.0 {
            Move::BoxNow(options.service(fit))
        } else {
            Move::StayOut
        }
    }
}

/// Where a deeper search will take our decisions over after the root lap (2.4): it sees the race
/// and the default policy's move, and returns ours
pub trait DecisionHook {
    fn decide(&mut self, state: &RaceState, default_move: Move) -> Move;
}

/// Depth 1: the default policy's move, always
pub struct KeepDefault;

impl DecisionHook for KeepDefault {
    fn decide(&mut self, _state: &RaceState, default_move: Move) -> Move {
        default_move
    }
}

/// A stop's time lost (s): the lane, then refuelling `fill` and changing tyres (one after the
/// other, or together), and any repair, the time stationary held to the rules' shortest stop
pub fn stop_time_s(
    costs: &PitCosts,
    uses_energy: bool,
    fill: f64,
    change_tyres: bool,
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
    let tyres_s = if change_tyres {
        non_neg(costs.tyre_change_s)
    } else {
        0.0
    };
    let service_s = if costs.tyres_after_fuel {
        fuel_s + tyres_s
    } else {
        fuel_s.max(tyres_s)
    };
    let stationary_s = (service_s + non_neg(repair_s)).max(costs.min_stop_s.map_or(0.0, non_neg));
    non_neg(costs.lane_loss_s) + stationary_s
}

/// A car's stops at the end of this lap, compared in closed form over the look-ahead.
///
/// `Δ = time to the flag(best plan that stops later, or not at all) − time to the flag(best stop
/// now)`, positive when stopping now is better. Its assumptions, in one place:
/// - a lap's time is the look-ahead's expected clear-road time, linear in the laps on the set and
///   the load, plus the car's damage residual until a repair;
/// - a stop fills to the flag when the tank holds it, else fills up; it repairs when the residual
///   over the laps after it outweighs the repair;
/// - any stops after it come when the fuel runs out, fill to the flag or up, and fit a fresh set
///   of the same compound;
/// - the next stop can't wait past the fuel (or, for us, the wear floor), and a kept set of ours
///   must last its stint; wear is otherwise not a cost;
/// - the pit window, if open now, stays open
struct StopOptions<'a> {
    car: &'a CarSimState,
    ctx: LapContext<'a>,
    /// The look-ahead's table it reads: ours, or a class car's
    sums: &'a [PaceSums],
    /// The car's compound in the look-ahead
    current: usize,
    /// Laps to the flag after this one
    laps: usize,
    /// Laps the car can still run before it must stop
    max_stay: usize,
    /// Laps our set lasts before the wear floor; endless for a rival
    wear_laps: usize,
    /// The tyres a stop may fit, as look-ahead compounds; `None` keeps the set
    fits: Vec<Option<usize>>,
    /// The rules still want a stop onto another compound, and the look-ahead has one
    owes: bool,
}

impl<'a> StopOptions<'a> {
    fn new(car: &'a CarSimState, ctx: LapContext<'a>) -> Self {
        let look = ctx.lookahead;
        let laps = ctx.remaining_laps.min(look.laps());
        let current = look.index(&car.compound);
        let wear_laps = our_wear_laps(car, &ctx, laps);
        let wheel_off = car.tire_flat || car.wheel_detached;
        let max_stay = if wheel_off {
            0
        } else {
            laps_of(car.fuel, car.burn_per_lap).min(wear_laps).min(laps)
        };
        // A compound owed rules out the car's own, by name, when the look-ahead has another
        let owned = |c: &Compound| same_name(c, &car.compound);
        let owes = car.must_change_compound && look.compounds.iter().any(|c| !owned(c));
        let mut fits: Vec<Option<usize>> = (0..look.compounds.len())
            .filter(|&c| !(owes && owned(&look.compounds[c])))
            .map(Some)
            .collect();
        if !wheel_off && !owes {
            fits.push(None);
        }
        Self {
            car,
            ctx,
            sums: look.table(car.is_us),
            current,
            laps,
            max_stay,
            wear_laps,
            fits,
            owes,
        }
    }

    /// A stop is forced: it can't run another lap, or a compound is still owed with only the
    /// final lap to go
    fn forced(&self) -> bool {
        self.max_stay == 0 || (self.owes && self.laps <= 1)
    }

    /// Seconds to the flag of the best stop now, and the tyres it fits
    fn best_now(&self) -> (f64, Option<usize>) {
        self.fits
            .iter()
            .map(|&fit| (self.time_to_flag_s(0, fit), fit))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap_or((f64::INFINITY, None))
    }

    /// Δ against the best stop now, taking `now_s`
    fn gain_s(&self, now_s: f64) -> f64 {
        let mut later_s = f64::INFINITY;
        for stay in 1..=self.max_stay {
            if stay >= self.laps {
                // To the flag without stopping, unless a compound is owed
                if !self.owes {
                    later_s = later_s.min(self.time_to_flag_s(stay, None));
                }
            } else {
                for &fit in &self.fits {
                    later_s = later_s.min(self.time_to_flag_s(stay, fit));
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

    /// Seconds to the flag running `stay` more laps on the set, then stopping to fit `fit` (`None`
    /// keeps the set), unless `stay` reaches the flag
    fn time_to_flag_s(&self, stay: usize, fit: Option<usize>) -> f64 {
        let (car, cal) = (self.car, self.ctx.cal);
        let burn = non_neg(car.burn_per_lap);
        let tank = non_neg(car.tank);
        let fuel = non_neg(car.fuel);
        let residual = non_neg(car.damage_residual_s);
        let age = non_neg(car.tyre_age_laps);
        let mut time =
            self.sums[self.current].stint_s(0, stay, age, fuel, burn) + residual * stay as f64;
        if stay >= self.laps {
            return time;
        }

        let after = self.laps - stay;
        let left = (fuel - burn * stay as f64).max(0.0);
        let fill = (fuel_for_laps(after, burn).min(tank) - left).max(0.0);
        let repair = self.repairs(after);
        let repair_s = if repair { non_neg(car.repair_s) } else { 0.0 };
        time += stop_time_s(
            &cal.pit_costs,
            cal.uses_energy,
            fill,
            fit.is_some(),
            repair_s,
        );
        if !repair {
            time += residual * after as f64;
        }

        let (compound, mut age) = match fit {
            Some(c) => (c, 0.0),
            None => (self.current, age + stay as f64),
        };
        let (mut from, mut load, mut kept) = (stay, left + fill, fit.is_none());
        loop {
            // At least a lap, so the stints always move on
            let to = from
                .saturating_add(laps_of(load, burn).max(1))
                .min(self.laps);
            if kept && to > self.wear_laps {
                return f64::INFINITY;
            }
            time += self.sums[compound].stint_s(from, to, age, load, burn);
            if to >= self.laps {
                return time;
            }
            // A later stop, when the fuel runs out
            load = fuel_for_laps(self.laps - to, burn).min(tank);
            time += stop_time_s(&cal.pit_costs, cal.uses_energy, load, true, 0.0);
            (from, age, kept) = (to, 0.0, false);
        }
    }

    /// Whether a stop with `laps_after` to the flag repairs: the damage would cost more than the
    /// repair
    fn repairs(&self, laps_after: usize) -> bool {
        non_neg(self.car.damage_residual_s) * laps_after as f64 > non_neg(self.car.repair_s)
    }

    /// The stop that fits `fit`, to the flag when the tank holds it, else full
    fn service(&self, fit: Option<usize>) -> PitServiceChoice {
        let car = self.car;
        let need = fuel_for_laps(self.laps, car.burn_per_lap);
        PitServiceChoice {
            compound: fit.map_or_else(
                || car.compound.clone(),
                |c| self.ctx.lookahead.compounds[c].clone(),
            ),
            change_tyres: fit.is_some(),
            fuel: if need <= non_neg(car.tank) {
                FuelTarget::ToFlag
            } else {
                FuelTarget::Full
            },
            repair_bodywork: self.repairs(self.laps),
        }
    }

    /// The most a fresh set of any compound, the car's own included, could gain on the car's set
    /// to the flag: its time saved summed over the laps where it's faster. No plan of stops gains
    /// more, so below one lane loss no stop pays for itself
    fn switch_gain_s(&self) -> f64 {
        let age = non_neg(self.car.tyre_age_laps);
        let ours = &self.sums[self.current];
        self.sums
            .iter()
            .map(|new| {
                (0..self.laps)
                    .map(|k| {
                        let kept = ours.fresh_lap_s(k) + ours.age_per_lap_s(k) * (age + k as f64);
                        let fresh = new.fresh_lap_s(k) + new.age_per_lap_s(k) * k as f64;
                        (kept - fresh).max(0.0)
                    })
                    .sum::<f64>()
            })
            .fold(0.0, f64::max)
    }
}

/// Laps our current set runs before its tread left would fall to the wear floor, at the draw's
/// wear (% per lap, the tyre-wear multiplier in it) expected over each lap's wetness; endless for
/// a rival. Tread that isn't a number is at the floor
fn our_wear_laps(car: &CarSimState, ctx: &LapContext, laps: usize) -> usize {
    let Some(tread) = car.wear_left_pct else {
        return usize::MAX;
    };
    let wear: [f64; 6] = std::array::from_fn(|step| {
        non_neg(
            ctx.cal
                .our_wear_pct_per_lap(ctx.draw_idx, &car.compound, STEPS[step]),
        )
    });
    let mut above_floor = tread - WEAR_FLOOR_PCT;
    for k in 0..laps {
        let chances = ctx.lookahead.steps_on(k);
        above_floor -= (0..6).map(|step| chances[step] * wear[step]).sum::<f64>();
        if above_floor.is_nan() || above_floor <= 0.0 {
            return k;
        }
    }
    laps
}

/// Whole laps `load` (fuel or energy) lasts at `burn` a lap with [`FUEL_MARGIN_LAPS`] still in
/// hand: the one rule for running dry, so a car must stop when it's 0. The inverse of
/// [`fuel_for_laps`]: a load filled for `n` laps lasts exactly `n`, whatever the rounding. Endless
/// at a burn of 0 or one that isn't a number; none for a load that isn't finite
pub fn laps_of(load: f64, burn: f64) -> usize {
    if !load.is_finite() {
        return 0;
    }
    if !(burn > 0.0 && burn.is_finite()) {
        return usize::MAX;
    }
    (load / burn - FUEL_MARGIN_LAPS + FUEL_ROUNDING_LAPS).max(0.0) as usize
}

/// Fuel or energy to run `laps` laps at `burn` a lap with [`FUEL_MARGIN_LAPS`] in hand at the end
pub fn fuel_for_laps(laps: usize, burn: f64) -> f64 {
    (laps as f64 + FUEL_MARGIN_LAPS) * non_neg(burn)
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
/// root move run on it sees the same race. It also keeps what each lap shares whatever our move
/// (the weather and the look-ahead), filled by the first move to reach the lap and read by the
/// rest, so a bundle belongs to one [`Simulator`]'s root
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
    /// Each class rival's hidden state as this race has it
    pub rivals: Vec<RivalSeed>,
    /// Laps to the flag the look-ahead covers from the root, set with the first shared lap
    horizon: usize,
    /// By lap index
    shared: Vec<SharedLap>,
}

/// One rival's hidden fuel and tyres as a race draws them from its [`RivalStartingState`]
#[derive(Clone, Debug, PartialEq)]
pub struct RivalSeed {
    pub vehicle_id: i64,
    /// Fuel (L) or energy (%) at the start of its lap in progress at the root
    pub fuel_now: f64,
    pub burn_per_lap: f64,
    /// Whether its last stop changed tyres
    pub tyres_changed: bool,
    /// Laps on its set at the start of its lap in progress
    pub tyre_age_laps: f64,
}

/// What a lap shares whatever our move
#[derive(Debug)]
struct SharedLap {
    /// Read by every stop decision at the end of the lap
    lookahead: SharedLookahead,
    /// The reference lap (s) the weather is run on over the next lap: the class's fastest clear
    /// lap at the wetness now, fresh and empty
    ref_lap_s: f64,
    /// The wetness step halfway round the next lap, which its lap times read
    mid_step: u8,
    /// The weather at the end of the next lap
    after: WeatherState,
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
        Self {
            race_id,
            scenario,
            draw_idx: (race_id % DRAWS as u64) as usize,
            stop_params,
            pit_costs,
            rivals: cal
                .rivals
                .iter()
                .map(|rival| RivalSeed::draw(race_id, rival))
                .collect(),
            horizon: 0,
            shared: Vec::new(),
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
        let burn = fuel.burn_per_lap;
        Self {
            vehicle_id: rival.vehicle_id,
            fuel_now: non_neg(now.mean + non_neg(now.sd) * held_normal(&mut rng)),
            burn_per_lap: non_neg(burn.mean + non_neg(burn.sd) * held_normal(&mut rng)),
            tyres_changed,
            tyre_age_laps: laps.max(0) as f64,
        }
    }

    /// Sets the car's hidden state at the end of the root lap: one lap's burn and one lap on the
    /// set on from the start of it
    fn apply(&self, car: &mut CarSimState) {
        let tank = non_neg(car.tank);
        let now = if tank > 0.0 {
            self.fuel_now.min(tank)
        } else {
            self.fuel_now
        };
        car.burn_per_lap = self.burn_per_lap;
        car.fuel = now - self.burn_per_lap;
        car.tyre_age_laps = self.tyre_age_laps + 1.0;
    }
}

/// A rival's first stop in a simulated race
#[derive(Clone, Debug, PartialEq)]
pub struct RivalStopTrace {
    pub vehicle_id: i64,
    /// The lap it stops at the end of: 0 is the lap in progress at the root
    pub lap_idx: usize,
    /// What it runs from there
    pub compound: Compound,
}

/// One of our stops after the root lap, as the default policy (or the hook) made it
#[derive(Clone, Debug, PartialEq)]
pub struct OurStopTrace {
    /// The lap it's at the end of: 0 is the lap in progress at the root
    pub lap_idx: usize,
    pub service: PitServiceChoice,
}

/// How one simulated race ended for us
#[derive(Clone, Debug, PartialEq)]
pub struct RaceOutcome {
    /// From 1, by laps then time at the line; last when we ran dry. 0 with no car of ours
    pub class_position: usize,
    pub class_size: usize,
    /// Ours at the flag, or when we ran dry
    pub laps_completed: u32,
    /// Ours since the start (s)
    pub total_time_s: f64,
    /// We set off on a lap without the fuel or energy for it (see [`laps_of`]); the race stops
    /// there
    pub ran_dry: bool,
    pub rival_first_stops: Vec<RivalStopTrace>,
    pub our_later_stops: Vec<OurStopTrace>,
    /// The first lap at whose end it rained at level 2 or more
    pub rain_reached_level2_by_lap: Option<usize>,
    /// The class car one place ahead of us at the root stopped at the end of the root lap
    pub rival_ahead_pitted_lap1: bool,
}

/// What one simulated lap did for us
#[derive(Clone, Debug, PartialEq)]
pub struct LapResult {
    /// Our move at the end of the lap, a conditional one resolved: `StayOut` or `BoxNow`
    pub our_move: Move,
    /// We set off on the next lap without the fuel or energy for it
    pub ran_dry: bool,
}

/// Buffers a lap reuses, by car
#[derive(Default)]
struct Scratch {
    /// The stop each car makes at the end of the lap
    services: Vec<Option<PitServiceChoice>>,
    /// Cars that stopped at the end of the lap before
    pitted: Vec<usize>,
    /// When it sets off on the next lap, its stop's loss included
    start: Vec<f64>,
    /// Its next lap's time without the stop
    lap_s: Vec<f64>,
    /// When it ends the next lap
    arrival: Vec<f64>,
    /// By laps, then by when they set off
    order: Vec<usize>,
    /// Processed, in track order
    done: Vec<usize>,
}

/// The full-field simulator for one root (2.2): runs a race lap by lap from the root and a root
/// move on a [`RaceSeedBundle`]. Every random draw is keyed by `(race, car, lap, purpose)`, so two
/// moves on one seed diverge only by what the moves change.
///
/// The weather can't follow the leader's laps, which our move changes when we lead, so it runs on
/// a reference clock: each lap, the class's fastest clear lap at the wetness then, fresh and
/// empty. That is a little quicker than the real leader (no load, tyre wear, traffic or stops),
/// so the weather runs a percent or two ahead of the race. The look-ahead reads that clock and
/// covers the laps to the flag it counts at the root ([`HORIZON_SHARE`] more in a timed race).
/// The flag itself falls on the real class leader, and each lap's laps to the flag are read from
/// its clock left over the reference lap, which errs long, towards more fuel
pub struct Simulator<'a> {
    cal: &'a FittedCalibration,
    weather_model: &'a WeatherFitted,
    forecast: &'a Forecast,
    root: RaceState,
    /// What every look-ahead prices: the mountable compounds and every car's at the root
    compounds: Vec<Compound>,
    /// Ours at the root, -1 without us
    our_id: i64,
    /// Laps our full tank lasts
    full_tank_laps: usize,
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
        let mut compounds: Vec<Compound> = Vec::new();
        for compound in mountable
            .iter()
            .chain(root.cars.iter().map(|c| &c.compound))
        {
            if !compounds
                .iter()
                .any(|known| known.name.eq_ignore_ascii_case(&compound.name))
            {
                compounds.push(compound.clone());
            }
        }
        let us = root.our_car();
        let mut root = root.clone();
        root.settle_flag();
        Self {
            cal,
            weather_model,
            forecast,
            compounds,
            our_id: us.map_or(-1, |car| car.vehicle_id),
            full_tank_laps: us.map_or(0, |car| laps_of(car.tank, car.burn_per_lap)),
            root,
            scratch: Scratch::default(),
        }
    }

    /// One race from the root: `root_move` at the end of the root lap, then the default policy
    /// through `hook`, to the flag, until we run dry, or for [`MAX_SIM_LAPS`]. The seed's rivals'
    /// hidden fuel, burn and tyre age replace the root's
    pub fn simulate_from_root(
        &mut self,
        root_move: &Move,
        seed: &mut RaceSeedBundle,
        hook: &mut dyn DecisionHook,
    ) -> RaceOutcome {
        let mut state = self.root.clone();
        for rival in &seed.rivals {
            if let Some(car) = state
                .cars
                .iter_mut()
                .find(|car| !car.is_us && car.vehicle_id == rival.vehicle_id)
            {
                rival.apply(car);
            }
        }
        let ahead = car_ahead_of_us(&state);
        let mut outcome = RaceOutcome {
            class_position: 0,
            class_size: state.cars.len(),
            laps_completed: 0,
            total_time_s: 0.0,
            ran_dry: false,
            rival_first_stops: Vec::new(),
            our_later_stops: Vec::new(),
            rain_reached_level2_by_lap: None,
            rival_ahead_pitted_lap1: false,
        };
        let mut lap_idx = 0;
        while lap_idx < MAX_SIM_LAPS && !state.finished() {
            let lap = self.step_lap(&mut state, seed, lap_idx, root_move, hook);
            for car in state.cars.iter().filter(|car| car.pitted_this_lap) {
                if car.is_us {
                    if let (true, Move::BoxNow(service)) = (lap_idx > 0, &lap.our_move) {
                        outcome.our_later_stops.push(OurStopTrace {
                            lap_idx,
                            service: service.clone(),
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
                        compound: car.compound.clone(),
                    });
                }
                if lap_idx == 0 && ahead == Some(car.vehicle_id) {
                    outcome.rival_ahead_pitted_lap1 = true;
                }
            }
            if outcome.rain_reached_level2_by_lap.is_none() && state.weather.level >= 2 {
                outcome.rain_reached_level2_by_lap = Some(lap_idx);
            }
            lap_idx += 1;
            if lap.ran_dry {
                outcome.ran_dry = true;
                break;
            }
        }
        if let Some(us) = state.our_car() {
            let ahead_of_us = state
                .cars
                .iter()
                .filter(|car| !car.is_us && runs_ahead(car, us))
                .count();
            outcome.class_position = if outcome.ran_dry {
                outcome.class_size
            } else {
                ahead_of_us + 1
            };
            outcome.laps_completed = us.laps;
            outcome.total_time_s = us.race_time_s;
        }
        outcome
    }

    /// Runs the lap after `state`'s line (2.2): the rivals' stops at the line by score-and-react,
    /// then ours (`root_move` on lap 0, else the default policy through `hook`), a conditional
    /// move resolved against its target's stop this lap; then the next lap for every car in
    /// track order, each stop's loss put before it, a car that would pass the one ahead rolling
    /// against the passing chance; then fuel, tyres, wear, damage, the clock and the weather.
    /// `lap_idx` counts laps from the root, which is 0
    pub fn step_lap(
        &mut self,
        state: &mut RaceState,
        seed: &mut RaceSeedBundle,
        lap_idx: usize,
        root_move: &Move,
        hook: &mut dyn DecisionHook,
    ) -> LapResult {
        self.fill_shared(seed, lap_idx);
        let seed: &RaceSeedBundle = seed;
        let shared = &seed.shared[lap_idx];
        let cal = self.cal;
        let (race_id, draw, lap) = (seed.race_id, seed.draw_idx, lap_idx as u32);
        let Scratch {
            services,
            pitted,
            start,
            lap_s,
            arrival,
            order,
            done,
        } = &mut self.scratch;
        let remaining = state.laps_left(shared.ref_lap_s);
        let ctx = LapContext {
            cal,
            draw_idx: draw,
            lookahead: &shared.lookahead,
            remaining_laps: remaining,
            lap_idx,
            pit_window_open: state.pit_window_open(state.leader_laps()),
        };

        // Stops at the line: the rivals' first, as a conditional move of ours reads them
        let cover_s = non_neg(cal.pit_costs.lane_loss_s);
        pitted.clear();
        pitted.extend((0..state.cars.len()).filter(|&i| state.cars[i].pitted_this_lap));
        services.clear();
        for car in &state.cars {
            if car.is_us {
                services.push(None);
                continue;
            }
            let cover = pitted.iter().any(|&j| {
                let other = &state.cars[j];
                other.vehicle_id != car.vehicle_id
                    && other.laps == car.laps
                    && (other.race_time_s - car.race_time_s).abs() <= cover_s
            });
            let decision = rival_stop_chance(&seed.stop_params, car, ctx, cover);
            let roll = KeyedRng::new(race_id, car.vehicle_id, lap, RngPurpose::RivalPit).next_f64();
            services.push(decision.service.filter(|_| roll < decision.pit_chance));
        }
        let mut our_move = Move::StayOut;
        if let Some(us) = state.cars.iter().position(|car| car.is_us) {
            let chosen = if lap_idx == 0 {
                root_move.clone()
            } else {
                hook.decide(state, DefaultPolicy::choose(&state.cars[us], ctx))
            };
            let stops = |id: i64| {
                let car = state
                    .cars
                    .iter()
                    .position(|c| !c.is_us && c.vehicle_id == id);
                car.is_some_and(|i| services[i].is_some())
            };
            our_move = resolve(chosen, stops);
            if let Move::BoxNow(service) = &our_move {
                services[us] = Some(service.clone());
            }
        }

        // The next lap: each car's stop, then its clear-road time with its own noise
        let wetness = STEPS[usize::from(shared.mid_step.min(5))];
        let age_unit = cal.tyre_wear_multiplier();
        let noise_sd = non_neg(cal.lap_noise_sd);
        let mut ran_dry = false;
        start.clear();
        lap_s.clear();
        arrival.clear();
        for (car, service) in state.cars.iter_mut().zip(services.iter()) {
            let stop_s = service.as_ref().map_or(0.0, |service| {
                pit(car, service, remaining, &seed.pit_costs, cal.uses_energy)
            });
            car.pitted_this_lap = service.is_some();
            ran_dry |= car.is_us && laps_of(car.fuel, car.burn_per_lap) == 0;
            let conditions = LapConditions {
                compound: &car.compound,
                wetness,
                tyre_age: non_neg(car.tyre_age_laps) * age_unit,
                load: non_neg(car.fuel),
                lapped: false,
                track_c: shared.after.track_c,
            };
            let mut rng = KeyedRng::new(race_id, car.vehicle_id, lap, RngPurpose::LapNoise);
            let clear_s = cal.lap_time_s(draw, car.vehicle_id, &conditions);
            let time_s =
                clear_s * (noise_sd * normal(&mut rng)).exp() + non_neg(car.damage_residual_s);
            start.push(car.race_time_s + stop_s);
            lap_s.push(time_s);
            arrival.push(car.race_time_s + stop_s + time_s);
        }

        // Track order, front to back: a car catching the one ahead on its lap either passes it,
        // both losing the duel, or is held the blocked gap behind
        let cars = &state.cars;
        order.clear();
        order.extend(0..cars.len());
        order.sort_unstable_by(|&a, &b| {
            (cars[b].laps.cmp(&cars[a].laps)).then(start[a].total_cmp(&start[b]))
        });
        let gap_s = non_neg(cal.passing.min_blocked_gap_s);
        let duel_s = non_neg(cal.passing.duel_loss_s);
        done.clear();
        for &car in order.iter() {
            let mut place = done.len();
            let mut rng = None;
            while place > 0 {
                let ahead = done[place - 1];
                if cars[ahead].laps != cars[car].laps || arrival[car] >= arrival[ahead] + gap_s {
                    break;
                }
                if arrival[car] >= arrival[ahead] {
                    arrival[car] = arrival[ahead] + gap_s;
                    break;
                }
                let chance = cal.passing_chance(draw, lap_s[ahead] - lap_s[car]);
                let rng = rng.get_or_insert_with(|| {
                    KeyedRng::new(race_id, cars[car].vehicle_id, lap, RngPurpose::Overtake)
                });
                if rng.next_f64() < chance {
                    arrival[car] += duel_s;
                    arrival[ahead] += duel_s;
                    place -= 1;
                } else {
                    arrival[car] = arrival[ahead] + gap_s;
                    break;
                }
            }
            done.insert(place, car);
        }

        // The line at the end of the lap
        let leader_before_s = state.leader_time_s();
        for (car, &arrival) in state.cars.iter_mut().zip(arrival.iter()) {
            car.race_time_s = arrival;
            car.fuel -= non_neg(car.burn_per_lap);
            car.tyre_age_laps = non_neg(car.tyre_age_laps) + 1.0;
            if let Some(tread) = &mut car.wear_left_pct {
                *tread -= non_neg(cal.our_wear_pct_per_lap(draw, &car.compound, wetness));
            }
            car.laps += 1;
        }
        let leader_after_s = state.leader_time_s();
        if let RaceLength::Timed { time_left_s, .. } = &mut state.length {
            *time_left_s -= leader_after_s - leader_before_s;
        }
        state.settle_flag();
        state.weather = shared.after.clone();
        LapResult { our_move, ran_dry }
    }

    /// Fills the seed's shared laps up to `lap_idx`, each from the last one's weather (the
    /// root's first): its look-ahead, then the weather over the next lap, both on the reference
    /// clock and each on its own keyed stream
    fn fill_shared(&self, seed: &mut RaceSeedBundle, lap_idx: usize) {
        while seed.shared.len() <= lap_idx {
            let k = seed.shared.len();
            let before = seed
                .shared
                .last()
                .map_or(&self.root.weather, |lap| &lap.after)
                .clone();
            let ref_lap_s = self.ref_lap_s(seed.draw_idx, &before);
            if k == 0 {
                seed.horizon = self.root.horizon_laps(ref_lap_s);
            }
            let lookahead = SharedLookahead::compute(
                self.cal,
                seed.draw_idx,
                self.our_id,
                self.weather_model,
                self.forecast,
                &seed.scenario,
                &before,
                // At least a lap, so a car out of fuel past the horizon is still made to stop
                seed.horizon.saturating_sub(k).max(1),
                ref_lap_s,
                self.full_tank_laps,
                &self.compounds,
                &mut KeyedRng::new(seed.race_id, 0, k as u32, RngPurpose::Lookahead),
            );
            let half_s = if ref_lap_s.is_finite() && ref_lap_s > 0.0 {
                ref_lap_s / 2.0
            } else {
                0.0
            };
            let mut rng = KeyedRng::new(seed.race_id, 0, k as u32, RngPurpose::Weather);
            let (model, forecast, sc) = (self.weather_model, self.forecast, &seed.scenario);
            let mut after = before;
            advance(model, forecast, sc, &mut after, half_s, &mut rng);
            let mid_step = after.step;
            advance(model, forecast, sc, &mut after, half_s, &mut rng);
            seed.shared.push(SharedLap {
                lookahead,
                ref_lap_s,
                mid_step,
                after,
            });
        }
    }

    /// The reference lap (s) in `weather`: the class's fastest clear lap over the look-ahead's
    /// compounds, fresh and empty. Infinite with none
    fn ref_lap_s(&self, draw_idx: usize, weather: &WeatherState) -> f64 {
        let wetness = STEPS[usize::from(weather.step.min(5))];
        self.compounds
            .iter()
            .map(|compound| {
                let lap = LapConditions {
                    compound,
                    wetness,
                    tyre_age: 0.0,
                    load: 0.0,
                    lapped: false,
                    track_c: weather.track_c,
                };
                self.cal.class_lap_time_s(draw_idx, &lap)
            })
            .fold(f64::INFINITY, f64::min)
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

/// Carries out `service` on `car` at the line with `remaining` laps to the flag: fuel, tyres and
/// repair. Returns the time it loses
fn pit(
    car: &mut CarSimState,
    service: &PitServiceChoice,
    remaining: usize,
    costs: &PitCosts,
    uses_energy: bool,
) -> f64 {
    let burn = non_neg(car.burn_per_lap);
    let wanted = match service.fuel {
        FuelTarget::ToFlag => fuel_for_laps(remaining, burn),
        FuelTarget::Full => f64::INFINITY,
        FuelTarget::ShortFillLaps(laps) => (non_neg(laps) + FUEL_MARGIN_LAPS) * burn,
    };
    let fuel = non_neg(car.fuel);
    let fill = (wanted.min(non_neg(car.tank)) - fuel).max(0.0);
    car.fuel = fuel + fill;
    if service.change_tyres {
        if !service
            .compound
            .name
            .eq_ignore_ascii_case(&car.compound.name)
        {
            car.must_change_compound = false;
        }
        car.compound = service.compound.clone();
        car.tyre_age_laps = 0.0;
        car.wear_left_pct = car.wear_left_pct.map(|_| 100.0);
        car.tire_flat = false;
        car.wheel_detached = false;
    }
    let repair_s = if service.repair_bodywork {
        let repair_s = non_neg(car.repair_s);
        car.damage_residual_s = 0.0;
        car.heavy_damage = false;
        repair_s
    } else {
        0.0
    };
    stop_time_s(costs, uses_energy, fill, service.change_tyres, repair_s)
}

/// Whether `car` is ahead of `other` in the class: more laps, or as many in less time
fn runs_ahead(car: &CarSimState, other: &CarSimState) -> bool {
    car.laps > other.laps || (car.laps == other.laps && car.race_time_s < other.race_time_s)
}

/// The class car one place ahead of us
fn car_ahead_of_us(state: &RaceState) -> Option<i64> {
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
mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            calibration::{
                CarAhead, CarNow, FitContext, LapConditions, LapPool, LapRow, SessionId,
            },
            priors::ShippedPriors,
        },
        weather::test_model::{fitted, flat_forecast},
    };

    /// Our vehicle id, and the parameter draw every test reads
    const US: i64 = 1;
    const DRAW: usize = 0;
    /// Our `mEstimatedLapTime`, and the leader's lap the weather advances by
    const LAP_S: f64 = 120.0;

    fn medium() -> Compound {
        Compound::from_name("Medium")
    }

    fn wet() -> Compound {
        Compound::from_name("Wet")
    }

    /// Stage 1's fit with no laps at all: our `mEstimatedLapTime` and the shipped LMP2 priors
    fn calibration(tyre_wear_multiplier: f64) -> FittedCalibration {
        calibration_with(tyre_wear_multiplier, &[medium(), wet()])
    }

    /// The same, able to fit `compounds`
    fn calibration_with(tyre_wear_multiplier: f64, compounds: &[Compound]) -> FittedCalibration {
        calibration_from(&LapPool::new(), tyre_wear_multiplier, compounds)
    }

    /// The same over `pool`'s laps
    fn calibration_from(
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

    fn dry() -> WeatherState {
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

    fn dry_forecast() -> Forecast {
        flat_forecast(0.0, 1, 7200.0)
    }

    fn rain_forecast() -> Forecast {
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
        }
    }

    /// A rival 10 laps into its set, with 20 laps of fuel in a 75 L tank
    fn rival(compound: Compound) -> CarSimState {
        CarSimState {
            vehicle_id: 2,
            is_us: false,
            compound,
            tyre_age_laps: 10.0,
            fuel: 50.0,
            burn_per_lap: 2.5,
            tank: 75.0,
            wear_left_pct: None,
            tire_flat: false,
            wheel_detached: false,
            heavy_damage: false,
            damage_residual_s: 0.0,
            repair_s: 0.0,
            pit_requested: false,
            pitted_this_lap: false,
            must_change_compound: false,
            race_time_s: 1200.0,
            laps: 10,
        }
    }

    /// Us, with 80% tread left
    fn us(compound: Compound) -> CarSimState {
        CarSimState {
            vehicle_id: US,
            is_us: true,
            wear_left_pct: Some(80.0),
            ..rival(compound)
        }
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
                    lapped: false,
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
        assert!(!root.service.unwrap().compound.wet);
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
        assert!(in_rain.service.unwrap().compound.wet);
        assert!(!in_dry.service.unwrap().compound.wet);
        // Covering a car that stopped last lap raises the chance too
        let covering = rival_stop_chance(&model, &short, ctx(&cal, &dry_look, 20, 3), true);
        assert!(covering.pit_chance > in_dry.pit_chance);
        // On fuel-only timing the rain doesn't move the timing, only the compound
        let fuel_only = params(true);
        let in_dry = rival_stop_chance(&fuel_only, &short, ctx(&cal, &dry_look, 20, 3), false);
        let in_rain = rival_stop_chance(&fuel_only, &short, ctx(&cal, &rain_look, 20, 3), false);
        assert!((in_rain.pit_chance - in_dry.pit_chance).abs() < 1e-12);
        assert!(in_rain.service.unwrap().compound.wet);
        // Far from the fuel limit with nothing to gain from another compound: skipped
        let full = rival_stop_chance(&model, &rival(medium()), ctx(&cal, &dry_look, 10, 3), false);
        assert_eq!(
            full,
            RivalDecision {
                pit_chance: 0.0,
                service: None
            }
        );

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
        let fresh_enough = CarSimState {
            tyre_age_laps: 0.0,
            wear_left_pct: Some(WEAR_FLOOR_PCT + 2.5 * rate),
            ..us(wet())
        };
        assert_eq!(
            DefaultPolicy::choose(&fresh_enough, ctx(&cal, &look, 2, 4)),
            Move::StayOut
        );
        // Half a lap's tread above the floor: the next lap would cross it
        let worn = CarSimState {
            wear_left_pct: Some(WEAR_FLOOR_PCT + 0.5 * rate),
            ..fresh_enough.clone()
        };
        let chosen = DefaultPolicy::choose(&worn, ctx(&cal, &look, 2, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if s.change_tyres && !s.compound.wet),
            "{chosen:?}"
        );
        // Tread for one more lap, not two: the stop can't be avoided, so it comes now, before
        // another slow lap on Wets
        let one_more = CarSimState {
            wear_left_pct: Some(WEAR_FLOOR_PCT + 1.5 * rate),
            ..fresh_enough.clone()
        };
        let chosen = DefaultPolicy::choose(&one_more, ctx(&cal, &look, 2, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if s.change_tyres && !s.compound.wet),
            "{chosen:?}"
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
                Move::BoxNow(ref s) if s.change_tyres && s.compound.wet && s.repair_bodywork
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
            CarSimState {
                tire_flat: true,
                ..last.clone()
            },
            CarSimState {
                wear_left_pct: Some(WEAR_FLOOR_PCT),
                ..last.clone()
            },
        ] {
            let chosen = DefaultPolicy::choose(&forced, ctx(&cal, &look, 1, 4));
            assert!(matches!(chosen, Move::BoxNow(_)), "{forced:?}: {chosen:?}");
        }
        let flat = CarSimState {
            tire_flat: true,
            ..last.clone()
        };
        let chosen = DefaultPolicy::choose(&flat, ctx(&cal, &look, 1, 4));
        assert!(
            matches!(chosen, Move::BoxNow(ref s) if s.change_tyres),
            "{chosen:?}"
        );
        // At the flag nothing stops us, a flat included
        assert_eq!(
            DefaultPolicy::choose(&flat, ctx(&cal, &look, 0, 4)),
            Move::StayOut
        );
    }

    #[test]
    fn degenerate_inputs_never_panic_or_give_nan() {
        let cal = calibration(1.0);
        let mut nan_params = params(false);
        nan_params.lambda = f64::NAN;
        let sc = Scenario {
            inflow: 1.0,
            drying: 1.0,
            rain: 1.0,
        };
        let mut rng = KeyedRng::new(7, 0, 3, RngPurpose::Lookahead);
        for remaining in [0, 1, 5] {
            // No compounds and a lap time that isn't a number
            let bare = SharedLookahead::compute(
                &cal,
                DRAW,
                US,
                &fitted(),
                &rain_forecast(),
                &sc,
                &downpour(),
                remaining,
                f64::NAN,
                0,
                &[],
                &mut rng,
            );
            let normal = lookahead(&cal, &downpour(), &rain_forecast(), remaining);
            for look in [&bare, &normal] {
                for car in [
                    CarSimState {
                        burn_per_lap: 0.0,
                        ..rival(medium())
                    },
                    CarSimState {
                        fuel: f64::NAN,
                        tyre_age_laps: f64::NAN,
                        tank: 0.0,
                        ..rival(wet())
                    },
                    CarSimState {
                        burn_per_lap: f64::NAN,
                        wear_left_pct: Some(f64::NAN),
                        damage_residual_s: f64::INFINITY,
                        must_change_compound: true,
                        ..us(medium())
                    },
                ] {
                    for params in [&params(false), &params(true), &nan_params] {
                        let d =
                            rival_stop_chance(params, &car, ctx(&cal, look, remaining, 1), true);
                        assert!((0.0..=1.0).contains(&d.pit_chance), "{car:?}: {d:?}");
                    }
                    let _ = DefaultPolicy::choose(&car, ctx(&cal, look, remaining, 1));
                }
            }
        }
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
        // fills to the flag, then 7 laps on it
        let cal = calibration(1.0);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 7);
        let car = CarSimState {
            fuel: 2.0 * 2.52,
            burn_per_lap: 2.52,
            ..rival(medium())
        };
        let options = StopOptions::new(&car, ctx(&cal, &look, 7, 3));
        let fill = fuel_for_laps(7, 2.52) - car.fuel;
        let by_hand = stop_time_s(&cal.pit_costs, false, fill, false, 0.0)
            + options.sums[options.current].stint_s(0, 7, 10.0, car.fuel + fill, 2.52);
        let keep_now = options.time_to_flag_s(0, None);
        assert!(
            (keep_now - by_hand).abs() < 1e-9,
            "{keep_now} against {by_hand}"
        );
    }

    /// Review fix, Review Focus #3: fuel filled to the flag and burnt lap by lap reaches the final
    /// lap with just over a lap left, which never forces a stop
    #[test]
    fn a_fill_to_the_flag_never_forces_a_stop_into_the_final_lap() {
        let cal = calibration(1.0);
        let look = lookahead(&cal, &dry(), &dry_forecast(), 1);
        let model = params(false);
        for hundredths in (50..=500).step_by(7) {
            let burn = f64::from(hundredths) / 100.0;
            for after in 2..=30 {
                let mut fuel = fuel_for_laps(after, burn);
                for _ in 1..after {
                    fuel -= burn;
                }
                assert_eq!(laps_of(fuel, burn), 1, "{burn} × {after}: {fuel}");
                let car = CarSimState {
                    fuel,
                    burn_per_lap: burn,
                    ..us(medium())
                };
                assert_eq!(
                    DefaultPolicy::choose(&car, ctx(&cal, &look, 1, 4)),
                    Move::StayOut
                );
                let rival = CarSimState {
                    is_us: false,
                    ..car
                };
                let d = rival_stop_chance(&model, &rival, ctx(&cal, &look, 1, 4), false);
                assert!(d.pit_chance < 0.5, "{burn} × {after}: {d:?}");
            }
        }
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
        let fresh = CarSimState {
            tyre_age_laps: 0.0,
            fuel: 1000.0,
            tank: 1000.0,
            ..rival(slow)
        };
        let d = rival_stop_chance(&model, &fresh, ctx(&cal, &look, 3, 3), false);
        assert_eq!(
            d,
            RivalDecision {
                pit_chance: 0.0,
                service: None
            }
        );
        // On a 60-lap-old set with 60 laps to go, fresh tyres win back far more: scored
        let old = CarSimState {
            tyre_age_laps: 60.0,
            ..fresh
        };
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
                lapped: false,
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
            CarSimState {
                tyre_age_laps: 25.0,
                ..rival(medium())
            },
        ] {
            let [as_us, as_other] = [&looks[0], &looks[1]]
                .map(|look| rival_stop_chance(&model, &car, ctx(&cal, look, 25, 3), false));
            assert_eq!(as_us, as_other);
        }
    }

    fn race(length: RaceLength, weather: WeatherState, cars: Vec<CarSimState>) -> RaceState {
        RaceState {
            length,
            pit_window: None,
            weather,
            cars,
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
    fn new_set(compound: Compound) -> PitServiceChoice {
        PitServiceChoice {
            compound,
            change_tyres: true,
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
        }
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
        sim.simulate_from_root(root_move, &mut seed(race_id, cal), &mut KeepDefault)
    }

    /// A clean dry lap at Imola on Mediums, its fuel as LMU sends a rival's online, with `ahead`
    /// the class car close in front
    fn pool_lap(vehicle: i64, lap: i64, time_s: f64, ahead: Option<CarAhead>) -> LapRow {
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
        }
    }

    #[test]
    fn dry_fuel_race_matches_expected_stop_count_and_handles_zero_rivals() {
        // Review Focus #2: no rivals at all, a dry 45-lap race and a 30-lap tank, one lap run
        let cal = calibration(1.0);
        assert!(cal.rivals.is_empty());
        let alone = CarSimState {
            tyre_age_laps: 1.0,
            fuel: 75.0 - 2.5,
            race_time_s: LAP_S,
            laps: 1,
            ..us(medium())
        };
        let root = race(RaceLength::Laps { total: 45 }, dry(), vec![alone]);
        for race_id in 0..4 {
            let outcome = run(&cal, &dry_forecast(), &root, &Move::StayOut, race_id);
            assert!(!outcome.ran_dry);
            assert_eq!(outcome.class_position, 1);
            assert_eq!(outcome.class_size, 1);
            assert_eq!(outcome.laps_completed, 45);
            assert_eq!(outcome.our_later_stops.len(), 1, "{outcome:?}");
            assert!(outcome.rival_first_stops.is_empty());
            assert_eq!(outcome.rain_reached_level2_by_lap, None);
            assert!(!outcome.rival_ahead_pitted_lap1);
            assert!(outcome.total_time_s > 44.0 * 0.5 * LAP_S && outcome.total_time_s.is_finite());
        }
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
        assert!(outcome.ran_dry);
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
        let model = fitted();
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
        let slow = CarSimState {
            vehicle_id: 2,
            is_us: false,
            wear_left_pct: None,
            ..slow
        };
        // Fuel only, as the later stop staying out
        let box_now = Move::BoxNow(PitServiceChoice {
            change_tyres: false,
            ..new_set(medium())
        });
        let (mut held, mut gain_s, mut clean_gain_s) = (0, 0.0, 0.0);
        let races = 8;
        for race_id in 0..races {
            let draw = seed(race_id, &cal).draw_idx;
            assert!(cal.passing_chance(draw, 1.5) < 0.1);
            let at = |car: &CarSimState| {
                let lap = LapConditions {
                    compound: &car.compound,
                    wetness: 0.0,
                    tyre_age: car.tyre_age_laps,
                    load: car.fuel,
                    lapped: false,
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
            sim.step_lap(
                &mut state,
                &mut race_seed,
                0,
                &Move::StayOut,
                &mut KeepDefault,
            );
            let behind_s = state.cars[0].race_time_s - state.cars[1].race_time_s;
            if (behind_s - gap).abs() < 1e-9 {
                held += 1;
            }
            let outcome = |root: &RaceState, root_move: &Move| {
                let mut sim = Simulator::new(&cal, &model, &forecast, root, &[medium(), wet()]);
                let mut race_seed = seed(race_id, &cal);
                race_seed.stop_params = params(false);
                sim.simulate_from_root(root_move, &mut race_seed, &mut KeepDefault)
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
        let hurt = CarSimState {
            tire_flat: true,
            wheel_detached: true,
            heavy_damage: true,
            damage_residual_s: 2.5,
            repair_s: 20.0,
            ..us(medium())
        };
        let root = race(RaceLength::Laps { total: 30 }, dry(), vec![hurt]);
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
        let mut after = |change_tyres: bool, repair_bodywork: bool| {
            let service = PitServiceChoice {
                change_tyres,
                repair_bodywork,
                ..new_set(medium())
            };
            let mut state = root.clone();
            let step = sim.step_lap(
                &mut state,
                &mut seed(1, &cal),
                0,
                &Move::BoxNow(service.clone()),
                &mut KeepDefault,
            );
            assert_eq!(step.our_move, Move::BoxNow(service));
            assert!(!step.ran_dry);
            state.cars[0].clone()
        };

        // 1) New tyres clear the flat and the detached wheel, not the bodywork
        let tyres = after(true, false);
        assert!(!tyres.tire_flat && !tyres.wheel_detached);
        assert_eq!(tyres.damage_residual_s, 2.5);
        assert!(tyres.heavy_damage);
        assert_eq!(tyres.tyre_age_laps, 1.0);
        assert!(tyres.wear_left_pct.unwrap() < 100.0 && tyres.wear_left_pct.unwrap() > 95.0);
        assert!(tyres.pitted_this_lap);
        // 2) A repair alone clears the bodywork, not the flat
        let repaired = after(false, true);
        assert!(repaired.tire_flat && repaired.wheel_detached);
        assert_eq!(repaired.damage_residual_s, 0.0);
        assert!(!repaired.heavy_damage);
        // 3) Both: the repair's 20 s at the stop against the 2.5 s the lap no longer loses
        let both = after(true, true);
        assert!(!both.tire_flat && both.damage_residual_s == 0.0);
        let extra_s = both.race_time_s - tyres.race_time_s;
        assert!((extra_s - (20.0 - 2.5)).abs() < 1e-9, "{extra_s}");
    }

    #[test]
    fn timed_race_with_extra_lap_terminates_cleanly_at_leader_flag() {
        // Review Focus #3: 150 s left as the leader (car 2, 2 s ahead) crosses the line, 120 s
        // laps: the clock runs out on its second lap
        let cal = calibration(1.0);
        let cars = vec![
            CarSimState {
                race_time_s: 0.0,
                laps: 0,
                ..us(medium())
            },
            CarSimState {
                race_time_s: -2.0,
                laps: 0,
                ..rival(medium())
            },
        ];
        for (extra_lap, laps) in [(true, 3), (false, 2)] {
            let length = RaceLength::Timed {
                time_left_s: 150.0,
                extra_lap,
            };
            let root = race(length, dry(), cars.clone());
            let outcome = run(&cal, &dry_forecast(), &root, &Move::StayOut, 5);
            assert_eq!(outcome.laps_completed, laps, "extra lap {extra_lap}");
            assert!(outcome.laps_completed >= 2 && outcome.laps_completed <= 4);
            assert!(outcome.total_time_s.is_finite());
            assert_eq!(outcome.class_size, 2);
        }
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
        let mut sim = Simulator::new(&cal, &model, &forecast, &root, &[medium(), wet()]);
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
            // Each move on a seed of its own, the weather drawn afresh
            let (mut a, mut b) = (seed(race_id, &cal), seed(race_id, &cal));
            let stay = sim.simulate_from_root(&Move::StayOut, &mut a, &mut KeepDefault);
            let boxed = sim.simulate_from_root(&wets, &mut b, &mut KeepDefault);
            assert_eq!(a.shared.len(), b.shared.len());
            for (x, y) in a.shared.iter().zip(&b.shared) {
                assert_eq!((x.mid_step, &x.after), (y.mid_step, &y.after));
                assert_eq!(x.ref_lap_s, y.ref_lap_s);
            }
            assert_eq!(at_root(&stay), at_root(&boxed));
            root_stops += at_root(&stay).len();
            differed |= stay.total_time_s != boxed.total_time_s;
            // A second move on the first seed, its laps shared, runs as on a fresh one
            let shared = sim.simulate_from_root(&wets, &mut a, &mut KeepDefault);
            assert_eq!(shared, boxed);
        }
        assert!(differed);
        // The rivals' root stops are drawn, not settled: some stop, some don't
        assert!(root_stops > 0 && root_stops < 32, "{root_stops}");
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

        // Numbers that aren't, on us and on rivals; a field without us; an empty field
        let broken = vec![
            CarSimState {
                fuel: f64::NAN,
                burn_per_lap: f64::NAN,
                tank: f64::NAN,
                tyre_age_laps: f64::NAN,
                wear_left_pct: Some(f64::NAN),
                damage_residual_s: f64::NAN,
                ..at(10)
            },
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
            let mut race_seed = seed(race_id, &cal);
            sim.simulate_from_root(&Move::StayOut, &mut race_seed, &mut KeepDefault);
        }
        let alone = races as f64 / start.elapsed().as_secs_f64();
        let start = std::time::Instant::now();
        for race_id in 0..races / moves.len() as u64 {
            let mut race_seed = seed(race_id, &cal);
            for root_move in &moves {
                sim.simulate_from_root(root_move, &mut race_seed, &mut KeepDefault);
            }
        }
        let shared = races as f64 / start.elapsed().as_secs_f64();
        println!(
            "{alone:.0} races/s with a seed each, {shared:.0} races/s with {} moves a seed",
            moves.len()
        );
    }
}
