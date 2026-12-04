//! Stage 2's simulator, first part (`ENGINEER_V2_STRATEGY.md`, 2.2 steps 2–4): the state a
//! simulated race carries, the forecast look-ahead every car shares on a lap, the rivals'
//! score-and-react stops and our default policy after the root move.

use super::{
    Compound, FuelTarget, Move, PitServiceChoice,
    calibration::{FittedCalibration, LapConditions, PitCosts, WEAR_FLOOR_PCT},
    math::sigmoid,
    priors::StopModelParams,
};
use crate::engineer::weather::{
    Fitted as WeatherFitted, Forecast, STEPS,
    scenario::{Scenario, WeatherState, advance},
};

/// The look-ahead's continuation draws of the weather (the spec's 8)
const LOOKAHEAD_DRAWS: usize = 8;
/// Laps ahead the look-ahead draws the weather for; later laps keep the last one's wetness. Bounds
/// its cost to `8 × 31` steps of `advance` a simulated lap, while covering the laps on which a stop
/// now or soon is decided
const LOOKAHEAD_LAPS: usize = 30;
/// The most laps to the flag the look-ahead covers, a guard against a malformed lap count: a longer
/// race is read as this long
const MAX_LAPS_AHEAD: usize = 1000;
/// Fuel or energy a car keeps in hand, in laps: it doesn't start a lap with less than the lap's
/// burn and this, so below 1.05 laps it must stop
const FUEL_MARGIN_LAPS: f64 = 0.05;
/// The fast skip: fuel or energy for this many laps beyond the flag is far from the limit
const SKIP_FUEL_MARGIN_LAPS: f64 = 2.0;
/// The stop model reads `ln` of at least this many laps of fuel
const MIN_LOG_FUEL_LAPS: f64 = 0.1;
/// Laps of fuel when the burn is 0 or not a number: as good as endless
const ENDLESS_LAPS: f64 = 1e6;
/// Δ's bound (s), so an impossible option stays a number
const MAX_GAIN_S: f64 = 1e4;

/// How long the race runs
#[derive(Clone, Debug, PartialEq)]
pub enum RaceLength {
    /// The leader finishes the lap it's on when the clock runs out, and one more when `extra_lap`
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
    /// rival's 0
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

/// A simulated race between laps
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
}

/// The expected clear-road pace on each lap to the flag, by compound, that every car's stop
/// decision on one simulated lap reads. Taken at one car's level (ours) and shared by all: a stop
/// is judged on differences between compounds, ages and loads, which a car's own level barely
/// moves
#[derive(Clone, Debug)]
pub struct SharedLookahead {
    pub compounds: Vec<Compound>,
    /// By compound
    sums: Vec<PaceSums>,
    /// The chance of each wetness step on each lap ahead to the horizon; later laps keep the last
    steps: Vec<[f64; 6]>,
    /// The weather wasn't drawn: the track is dry with no rain chance left in the forecast (or
    /// there are no laps or no usable lap time to draw over), so every lap keeps today's wetness
    pub skipped_weather_draws: bool,
}

/// Running sums over the laps ahead, lap 0 being the one after this: entry `k` sums laps `0..k`.
/// Lap `k`'s expected time is `fresh + age·(laps on the set) + load·(fuel at its start)`, linear in
/// both (see [`SharedLookahead::stint_s`])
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
    /// The table for `remaining_laps` to the flag. Unless the track is dry with no rain chance
    /// left in the forecast, it runs [`LOOKAHEAD_DRAWS`] continuations of `scenario::advance` from
    /// `state` under the race's `sc`, a lap of `lap_s` at a time, with `rng` (the race's
    /// look-ahead stream, so no car sees the race's true weather), reading each lap's wetness
    /// halfway round. Each lap's pace is then the expected time over those wetness steps under
    /// parameter draw `draw_idx`, for `vehicle_id`. A compound list left empty reads the generic
    /// dry slick
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        cal: &FittedCalibration,
        draw_idx: usize,
        vehicle_id: i64,
        weather_model: &WeatherFitted,
        forecast: &Forecast,
        sc: &Scenario,
        state: &WeatherState,
        remaining_laps: usize,
        lap_s: f64,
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
            let mut steps = vec![[0.0; 6]; laps.min(LOOKAHEAD_LAPS)];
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
        let sums = compounds
            .iter()
            .map(|compound| {
                let lap = |step: usize, tyre_age: f64, load: f64| {
                    cal.lap_time_s(
                        draw_idx,
                        vehicle_id,
                        &LapConditions {
                            compound,
                            wetness: STEPS[step],
                            tyre_age,
                            load,
                            lapped: false,
                            track_c: state.track_c,
                        },
                    )
                };
                // At each wetness step the laps reach: fresh and empty, and the slopes per lap on
                // the set (its age is counted × the tyre-wear multiplier) and per unit of load
                let mut by_step = [[0.0; 3]; 6];
                for (step, values) in by_step.iter_mut().enumerate() {
                    if steps.iter().any(|lap| lap[step] > 0.0) {
                        let fresh = lap(step, 0.0, 0.0);
                        *values = [
                            fresh,
                            lap(step, cal.tyre_wear_multiplier(), 0.0) - fresh,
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
                    let [fresh, age, load]: [f64; 3] = std::array::from_fn(|i| {
                        (0..6).map(|step| chances[step] * by_step[step][i]).sum()
                    });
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
            })
            .collect();
        Self {
            compounds,
            sums,
            steps,
            skipped_weather_draws: skipped,
        }
    }

    /// Laps to the flag the table covers
    pub fn laps(&self) -> usize {
        self.sums[0].fresh.len() - 1
    }

    /// The expected clear-road time (s) of lap `k` ahead on a fresh set of `compound` with no
    /// load; past the flag, the last lap's
    pub fn lap_s(&self, compound: &Compound, k: usize) -> f64 {
        self.fresh_lap_s(self.index(compound), k)
    }

    /// A compound's place in the table: by name in any case, else the first of its kind (wet or
    /// dry), else the first
    fn index(&self, compound: &Compound) -> usize {
        let named =
            |c: &Compound| !c.name.is_empty() && c.name.eq_ignore_ascii_case(&compound.name);
        self.compounds
            .iter()
            .position(named)
            .or_else(|| self.compounds.iter().position(|c| c.wet == compound.wet))
            .unwrap_or(0)
    }

    fn fresh_lap_s(&self, c: usize, k: usize) -> f64 {
        let fresh = &self.sums[c].fresh;
        let k = k.min(fresh.len().saturating_sub(2));
        match (fresh.get(k), fresh.get(k + 1)) {
            (Some(before), Some(after)) => after - before,
            _ => 0.0,
        }
    }

    /// The wetness steps' chances on lap `k` ahead
    fn steps_on(&self, k: usize) -> &[f64; 6] {
        &self.steps[k.min(self.steps.len() - 1)]
    }

    /// The expected time (s) of laps `from..to` on compound `c`, starting them `age` laps into the
    /// set with `load` aboard and burning `burn` a lap:
    /// `Σ fresh_k + age_k·(age + k − from) + load_k·(load − burn·(k − from))`, from the running
    /// sums
    fn stint_s(&self, c: usize, from: usize, to: usize, age: f64, load: f64, burn: f64) -> f64 {
        if to <= from {
            return 0.0;
        }
        let sums = &self.sums[c];
        let over = |sum: &[f64]| sum[to] - sum[from];
        let start = from as f64;
        over(&sums.fresh)
            + (age - start) * over(&sums.age)
            + over(&sums.age_k)
            + (load + burn * start) * over(&sums.load)
            - burn * over(&sums.load_k)
    }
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
/// forces a stop before the final lap. Then the fast skip: far from the fuel limit, with no other
/// compound faster on any lap ahead, nothing to cover, no heavy damage and no compound owed, it
/// stays out. Otherwise `sigmoid(λ·Δ + φ·ln(laps of fuel) + κ·cover + δ·damage + b)`, with Δ as
/// `StopOptions` sets it out, and without `λ·Δ` on fuel-only timing. A stop takes the best service
/// now from the look-ahead. `cover`: a class car within one pit loss of it, us included, stopped
/// last lap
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
        && !car.must_change_compound
        && options.no_compound_gain()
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
}

impl<'a> StopOptions<'a> {
    fn new(car: &'a CarSimState, ctx: LapContext<'a>) -> Self {
        let look = ctx.lookahead;
        let laps = ctx.remaining_laps.min(look.laps());
        let current = look.index(&car.compound);
        let wear_laps = our_wear_laps(car, &ctx, laps);
        let fuel_laps = car.fuel_laps();
        let fuel_stay = if fuel_laps >= 1.0 + FUEL_MARGIN_LAPS {
            (fuel_laps - FUEL_MARGIN_LAPS) as usize
        } else {
            0
        };
        let wheel_off = car.tire_flat || car.wheel_detached;
        let max_stay = if wheel_off {
            0
        } else {
            fuel_stay.min(wear_laps).min(laps)
        };
        // A compound owed rules out the current one, when there's another
        let owes = car.must_change_compound && look.compounds.len() > 1;
        let mut fits: Vec<Option<usize>> = (0..look.compounds.len())
            .filter(|&c| !(owes && c == current))
            .map(Some)
            .collect();
        if !wheel_off && !owes {
            fits.push(None);
        }
        Self {
            car,
            ctx,
            current,
            laps,
            max_stay,
            wear_laps,
            fits,
        }
    }

    /// A stop is forced: it can't run another lap, or the rules' compound is still owed with only
    /// the final lap to go
    fn forced(&self) -> bool {
        self.max_stay == 0 || (self.car.must_change_compound && self.laps <= 1)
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
                if !self.car.must_change_compound {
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
        let (car, look, cal) = (self.car, self.ctx.lookahead, self.ctx.cal);
        let burn = non_neg(car.burn_per_lap);
        let tank = non_neg(car.tank);
        let fuel = non_neg(car.fuel);
        let residual = non_neg(car.damage_residual_s);
        let age = non_neg(car.tyre_age_laps);
        let mut time =
            look.stint_s(self.current, 0, stay, age, fuel, burn) + residual * stay as f64;
        if stay >= self.laps {
            return time;
        }

        let after = self.laps - stay;
        let left = (fuel - burn * stay as f64).max(0.0);
        let fill = (((after as f64 + FUEL_MARGIN_LAPS) * burn).min(tank) - left).max(0.0);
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
            let to = from.saturating_add(stint_laps(load, burn)).min(self.laps);
            if kept && to > self.wear_laps {
                return f64::INFINITY;
            }
            time += look.stint_s(compound, from, to, age, load, burn);
            if to >= self.laps {
                return time;
            }
            // A later stop, when the fuel runs out
            load = (((self.laps - to) as f64 + FUEL_MARGIN_LAPS) * burn).min(tank);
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
        let need = (self.laps as f64 + FUEL_MARGIN_LAPS) * non_neg(car.burn_per_lap);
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

    /// No other compound is faster, fresh, on any lap to the flag the look-ahead tells apart
    fn no_compound_gain(&self) -> bool {
        let look = self.ctx.lookahead;
        (0..self.laps.min(look.steps.len())).all(|k| {
            let ours = look.fresh_lap_s(self.current, k);
            (0..look.compounds.len()).all(|c| look.fresh_lap_s(c, k) >= ours)
        })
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

/// Laps a load lasts, keeping the margin in hand; at least one, so stints always move on
fn stint_laps(load: f64, burn: f64) -> usize {
    if burn > 0.0 {
        (load / burn - FUEL_MARGIN_LAPS).max(1.0) as usize
    } else {
        usize::MAX
    }
}

/// `x` when it's finite and not negative, else 0
fn non_neg(x: f64) -> f64 {
    if x.is_finite() { x.max(0.0) } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            calibration::{CarNow, FitContext, LapConditions, LapPool, SessionId},
            math::{KeyedRng, RngPurpose},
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
            compounds: vec![medium(), wet()],
            estimated_lap_time_s: Some(LAP_S),
            track_temp_c: Some(25.0),
            game_use_per_lap: Some(2.5),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(tyre_wear_multiplier),
            min_stop_s: None,
            live_damage: None,
        };
        let mut rng = KeyedRng::new(1, 0, 0, RngPurpose::ParamDraw);
        LapPool::new().fit(&ctx, ShippedPriors::shipped(), &mut rng)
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

    fn lookahead_with(
        cal: &FittedCalibration,
        state: &WeatherState,
        forecast: &Forecast,
        remaining_laps: usize,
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
            US,
            &fitted(),
            forecast,
            &sc,
            state,
            remaining_laps,
            LAP_S,
            &[medium(), wet()],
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
        lookahead_with(cal, state, forecast, remaining_laps, &mut rng)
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
        let look = lookahead_with(&cal, &dry(), &dry_forecast(), 40, &mut rng);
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
}
