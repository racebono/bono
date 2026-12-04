//! Stage 2's search (`ENGINEER_V2_STRATEGY.md`, 2.1 and 2.2.6): our legal moves for the end of
//! this lap, each run on the same simulated races, ranked by the run-dry gate, then class
//! position, then race time, and summarised for the analyst with what each hinges on, what
//! follows it and when each rival stops under the leading move.
//!
//! Plain CPU work: the worker thread calls it between messages, never the UI thread.

use std::sync::Arc;

use super::{
    Compound, FuelTarget, LeadDelta, Move, PitServiceChoice, WakeEvent,
    calibration::{DRAWS, FittedCalibration, LapConditions, WEAR_FLOOR_PCT},
    priors::{ShippedPriors, StopModelPrior},
    simulator::{
        DecisionHook, KeepDefault, RaceOutcome, RaceSeedBundle, RaceState, Simulator,
        car_ahead_of_us, fuel_for_laps, laps_of, race_gap_s,
    },
};
use crate::engineer::weather::{Fitted as WeatherFitted, Forecast, STEPS};

/// A race we run dry in counts this many places below last in class
const DNF_PENALTY_PLACES: usize = 10;
/// ...and this many reference laps on its race time
const DRY_PENALTY_LAPS: f64 = 10.0;
/// Two moves' paired positions differ only by more than this many places on average
const MIN_POS_DIFF: f64 = 0.05;
/// A trigger a move hinges on happens in at least this share of the races, and fails to in as
/// many
const MIN_HINGE_SHARE: f64 = 0.05;
/// A forecast point with this rain chance or more counts as rain, for the short fill to the
/// forecast's next change
const RAINY_CHANCE: f64 = 0.5;

/// The search's knobs (the spec's "left to the builder")
#[derive(Clone, Debug)]
pub struct SearchConfig {
    /// Races a batch runs every move on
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
    /// The class car directly ahead is a `box opposite` / `mirror` target within this gap (s)
    pub reaction_gap_s: f64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            batch_size: 256,
            max_races: 16_384,
            max_run_dry_prob: 0.015,
            pos_tie_z: 1.0,
            conditional_min_time_s: 0.5,
            reaction_gap_s: 5.0,
        }
    }
}

/// The search's output for the analyst and `strategy_now` ("Outputs & connections", 1 and 2)
#[derive(Clone, Debug, PartialEq)]
pub struct StrategySnapshot {
    /// Session time it was taken at (s)
    pub at_s: f64,
    /// What re-rooted the search
    pub wake_event: WakeEvent,
    pub races_simulated: usize,
    pub moves_evaluated: usize,
    /// The top 3 moves, staying out (when legal) and the best `box now`, best first
    pub plans: Vec<PlanSummary>,
    /// Each class rival's next stop under the leading move
    pub rivals: Vec<RivalStopSummary>,
}

/// One move's results over the races simulated
#[derive(Clone, Debug, PartialEq)]
pub struct PlanSummary {
    pub r#move: Move,
    /// Its place in the ranking of every move, from 1
    pub rank: usize,
    pub expected: Expected,
    /// Its paired lead over the move ranked next; `None` for the last
    pub lead_over_next: Option<LeadDelta>,
    /// Restarts in a row this move has led, this one included; 0 when it doesn't lead
    pub held_for: u32,
    /// Where its lead over the next move comes from
    pub hinges_on: Vec<Hinge>,
    /// Our next stop after it, as the default policy makes it
    pub follows: Option<StopForecast>,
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
    /// Our race time at the flag, or when we ran dry (s)
    pub time_s_mean: f64,
    pub time_s_p10: f64,
    pub time_s_p90: f64,
    /// The share of races we ran dry in
    pub p_dry: f64,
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
}

#[derive(Clone, Debug, PartialEq)]
pub struct CustomPlanResult {
    pub plan: CustomPlan,
    pub expected: Expected,
    /// The leading move and the plan's paired lead over it (positive: the plan does better)
    pub vs_leader: Option<(Move, LeadDelta)>,
}

/// One simulated race's result for one move
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RaceRow {
    /// Class position, [`DNF_PENALTY_PLACES`] below last when we ran dry: what the ranking reads
    pos: f64,
    /// Race time less a reference lap for each lap completed, so a lap more counts as a lap
    /// gained, with [`DRY_PENALTY_LAPS`] more when we ran dry: what the ranking reads (s)
    time_s: f64,
    dry: bool,
    /// As reported: last when we ran dry
    place: f64,
    laps: u32,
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
    /// Stops at the end of its root lap in every race, at the flag or not
    root_stops: u32,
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
    /// Our clear lap at the root (s), averaged over the parameter draws; 0 when it isn't a
    /// usable number
    ref_lap_s: f64,
    /// The class rivals' vehicle ids, and laps, at the root
    rivals: Vec<(i64, u32)>,
    /// The class car ahead of us at the root
    ahead_id: Option<i64>,
    /// Our laps at the root, counting the lap in progress
    our_laps: u32,
    moves: Vec<Move>,
    /// By move
    records: Vec<MoveRecord>,
    races_done: usize,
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
                compound: &us.compound,
                wetness: STEPS[usize::from(root.weather.step.min(5))],
                tyre_age: us.tyre_age_laps.max(0.0) * cal.tyre_wear_multiplier(),
                load: us.fuel.max(0.0),
                lapped: false,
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
        let mut session = Self {
            ahead_id: car_ahead_of_us(&root),
            our_laps: us.map_or(0, |us| us.laps),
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

    /// Our legal moves for the end of this lap (2.1):
    /// - staying out, unless the fuel won't last a lap, our tyres are at the wear floor or a wheel
    ///   is flat or off. Alone on the final lap, or while the pit window is closed and it's legal;
    /// - boxing now with each matched set we can fit (or our own compound when none is known),
    ///   and keeping our set (no flat, not worn out) when the stop still serves the fuel or a
    ///   repair; fuel to the flag when the tank holds it, else full, and with two stops or more
    ///   to go, short fills of half a tank and to the forecast's next change between rain and dry;
    ///   with and without a repair when we have bodywork damage;
    /// - `box opposite` and `mirror` the class car directly ahead within the reaction gap, and any
    ///   within a pit loss whose stop is requested, each with a fuel stop keeping our set (when
    ///   one is wanted), a new dry set and a new wet one (our own compound when it's of that
    ///   kind). Never when staying out isn't legal: either may resolve to it
    pub fn generate_root_moves(&self) -> Vec<Move> {
        let root = &self.root;
        let Some(us) = root.cars.iter().find(|car| car.is_us) else {
            return Vec::new();
        };
        let laps_left = root.laps_left(us, self.ref_lap_s);
        let wheel_off = us.tire_flat || us.wheel_detached;
        let worn = us
            .wear_left_pct
            .is_some_and(|tread| tread.is_nan() || tread <= WEAR_FLOOR_PCT);
        let fuel_laps = laps_of(us.fuel, us.burn_per_lap);
        let stay_legal = laps_left == 0 || (fuel_laps > 0 && !worn && !wheel_off);
        let mut moves = Vec::new();
        if stay_legal {
            moves.push(Move::StayOut);
            if laps_left == 0 || !root.pit_window_open(us.laps) {
                return moves;
            }
        }

        // Fuel: to the flag or full, and short fills with two stops or more to go
        let tank_laps = laps_of(us.tank, us.burn_per_lap).max(1);
        let primary = if fuel_for_laps(laps_left, us.burn_per_lap) <= us.tank {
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

        // Tyres: each new set we can fit, then keeping ours
        let mut sets = Vec::new();
        for compound in self.fresh_compounds() {
            sets.push((compound, true));
        }
        if !wheel_off && !worn {
            sets.push((us.compound.clone(), false));
        }
        let damaged = us.damage_residual_s > 0.0 || us.heavy_damage;
        let repairs: &[bool] = if damaged { &[false, true] } else { &[false] };
        for (compound, change_tyres) in &sets {
            for fuel in &fuels {
                for &repair_bodywork in repairs {
                    // A stop that keeps the set must still be wanted for fuel or a repair
                    if !change_tyres && !repair_bodywork && stops_left == 0 {
                        continue;
                    }
                    moves.push(Move::BoxNow(PitServiceChoice {
                        compound: compound.clone(),
                        change_tyres: *change_tyres,
                        fuel: fuel.clone(),
                        repair_bodywork,
                    }));
                }
            }
        }

        // Conditional moves on the car ahead, and on any close car whose stop is requested
        if !stay_legal {
            return moves;
        }
        let mut targets = Vec::new();
        if let Some(ahead) = root
            .cars
            .iter()
            .find(|car| Some(car.vehicle_id) == self.ahead_id && !car.is_us)
            && (0.0..=self.config.reaction_gap_s).contains(&race_gap_s(us, ahead, self.ref_lap_s))
        {
            targets.push(ahead.vehicle_id);
        }
        let pit_loss_s = self.cal.pit_costs.lane_loss_s;
        for car in root
            .cars
            .iter()
            .filter(|car| !car.is_us && car.pit_requested)
        {
            if race_gap_s(car, us, self.ref_lap_s).abs() <= pit_loss_s
                && !targets.contains(&car.vehicle_id)
            {
                targets.push(car.vehicle_id);
            }
        }
        let repair_bodywork = us.damage_residual_s * laps_left as f64 > us.repair_s;
        let fresh = self.fresh_compounds();
        let services = [false, true].into_iter().filter_map(|wet| {
            let compound =
                if us.compound.wet == wet && fresh.iter().any(|c| same_name(c, &us.compound)) {
                    us.compound.clone()
                } else {
                    fresh.iter().find(|c| c.wet == wet)?.clone()
                };
            Some(PitServiceChoice {
                compound,
                change_tyres: true,
                fuel: primary.clone(),
                repair_bodywork,
            })
        });
        let mut services = services.collect::<Vec<_>>();
        // A stop that keeps the set must still be wanted for fuel or a repair
        if !wheel_off && !worn && (stops_left > 0 || repair_bodywork) {
            services.insert(
                0,
                PitServiceChoice {
                    compound: us.compound.clone(),
                    change_tyres: false,
                    fuel: primary.clone(),
                    repair_bodywork,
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
        moves
    }

    /// The compounds a new set can be: the mountable ones, or our own when none is known
    fn fresh_compounds(&self) -> Vec<Compound> {
        let mut fresh: Vec<Compound> = Vec::new();
        let ours = self.root.cars.iter().filter(|car| car.is_us);
        let mut candidates = self.mountable.iter().collect::<Vec<_>>();
        if candidates.is_empty() {
            candidates.extend(ours.map(|car| &car.compound));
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
        );
        for race_id in self.races_done..end {
            let seed = RaceSeedBundle::new(
                race_id as u64,
                &self.cal,
                &self.weather_model,
                self.stop_model,
            );
            for (m, root_move) in self.moves.iter().enumerate() {
                let outcome = sim.simulate_from_root(root_move, &seed, &mut KeepDefault);
                let row = self.row_of(&outcome);
                self.records[m].add(row, &outcome, &self.rivals);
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

    /// The moves' indices, best first (see [`rank`])
    fn ranking(&self) -> Vec<usize> {
        rank(&self.moves, &self.rows(), &self.config)
    }

    fn rows(&self) -> Vec<&[RaceRow]> {
        self.records.iter().map(|r| r.rows.as_slice()).collect()
    }

    /// The search so far: the top 3 moves, staying out and the best `box now`, and each rival's
    /// next stop under the leading move. No plans before a race has run
    pub fn snapshot(&self, wake_event: WakeEvent, at_s: f64) -> StrategySnapshot {
        let order = if self.races_done > 0 {
            self.ranking()
        } else {
            Vec::new()
        };
        let rows = self.rows();
        // Places in the ranking
        let stay = order.iter().position(|&m| self.moves[m] == Move::StayOut);
        let boxing = order
            .iter()
            .position(|&m| matches!(self.moves[m], Move::BoxNow(_)));
        let picked =
            (0..order.len()).filter(|&at| at < 3 || Some(at) == stay || Some(at) == boxing);
        let held_for = |m: usize| match &self.prev_best {
            Some((best, held)) if *best == self.moves[m] => held + 1,
            _ => 1,
        };
        let plans = picked
            .map(|at| {
                let m = order[at];
                let next = order.get(at + 1).map(|&n| rows[n]);
                PlanSummary {
                    r#move: self.moves[m].clone(),
                    rank: at + 1,
                    expected: Expected::of(rows[m]),
                    lead_over_next: next.map(|next| lead(rows[m], next, |_| true)),
                    held_for: if at == 0 { held_for(m) } else { 0 },
                    hinges_on: next.map_or_else(Vec::new, |next| self.hinges(rows[m], next)),
                    follows: self.records[m].next_stop.forecast(self.our_laps),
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
        StrategySnapshot {
            at_s,
            wake_event,
            races_simulated: self.races_done,
            moves_evaluated: self.moves.len(),
            plans,
            rivals,
        }
    }

    /// Where `plan`'s lead over `next` comes from: the races split by the rain reaching level 2,
    /// and by the car ahead stopping at the end of its root lap, where each split has
    /// [`MIN_HINGE_SHARE`] of the races on either side
    fn hinges(&self, plan: &[RaceRow], next: &[RaceRow]) -> Vec<Hinge> {
        let n = plan.len().max(1) as f64;
        let mut hinges = Vec::new();
        let mut split = |trigger: Trigger, happened: &dyn Fn(&RaceRow) -> bool| {
            let share = plan.iter().filter(|row| happened(row)).count() as f64 / n;
            if (MIN_HINGE_SHARE..=1.0 - MIN_HINGE_SHARE).contains(&share) {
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

    /// Scores `plan` on races `0..races_done`, the same races every move ran, against the
    /// leading move
    pub fn score_custom_plan(&self, plan: &CustomPlan) -> CustomPlanResult {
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
        let (root_move, mut hook): (Move, Box<dyn DecisionHook>) = match plan {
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
        };
        let mut sim = Simulator::new(
            &self.cal,
            &self.weather_model,
            &self.forecast,
            &self.root,
            &self.mountable,
        );
        let rows = (0..self.races_done)
            .map(|race_id| {
                let seed = RaceSeedBundle::new(
                    race_id as u64,
                    &self.cal,
                    &self.weather_model,
                    self.stop_model,
                );
                self.row_of(&sim.simulate_from_root(&root_move, &seed, hook.as_mut()))
            })
            .collect::<Vec<_>>();
        let vs_leader = (self.races_done > 0)
            .then(|| self.ranking().first().copied())
            .flatten()
            .map(|leader| {
                let delta = lead(&rows, &self.records[leader].rows, |_| true);
                (self.moves[leader].clone(), delta)
            });
        CustomPlanResult {
            plan: plan.clone(),
            expected: Expected::of(&rows),
            vs_leader,
        }
    }

    /// The share of races so far in which `vehicle_id` stopped at the end of its root lap under
    /// the leading move: what the model gave a stop it then made. `None` before a race has run,
    /// or for a car that isn't a class rival
    pub fn actual_rival_stop_probability(&self, vehicle_id: i64) -> Option<f64> {
        let r = self.rivals.iter().position(|&(id, _)| id == vehicle_id)?;
        if self.races_done == 0 {
            return None;
        }
        let leader = *self.ranking().first()?;
        Some(f64::from(self.records[leader].rivals[r].root_stops) / self.races_done as f64)
    }

    fn row_of(&self, outcome: &RaceOutcome) -> RaceRow {
        let dry = outcome.ran_dry;
        let laps = outcome.laps_completed;
        let pos = if dry {
            outcome.class_size + DNF_PENALTY_PLACES
        } else {
            outcome.class_position
        };
        let dry_s = if dry {
            DRY_PENALTY_LAPS * self.ref_lap_s
        } else {
            0.0
        };
        RaceRow {
            pos: pos as f64,
            time_s: outcome.total_time_s - f64::from(laps) * self.ref_lap_s + dry_s,
            dry,
            place: outcome.class_position as f64,
            laps,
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
        let reached = outcome.reached_flag;
        let ours = outcome.our_later_stops.first();
        self.next_stop.add(
            reached,
            ours.map(|stop| (stop.lap_idx, &stop.service.compound)),
        );
        for (tally, &(id, _)) in self.rivals.iter_mut().zip(rivals) {
            let stop = outcome
                .rival_first_stops
                .iter()
                .find(|stop| stop.vehicle_id == id);
            tally.add(reached, stop.map(|stop| (stop.lap_idx, &stop.compound)));
        }
    }
}

impl StopTally {
    /// Counts one race's first stop (lap since the root, compound), if any
    fn add(&mut self, reached_flag: bool, stop: Option<(usize, &Compound)>) {
        if matches!(stop, Some((0, _))) {
            self.root_stops += 1;
        }
        if !reached_flag {
            return;
        }
        self.races += 1;
        let Some((lap_idx, compound)) = stop else {
            return;
        };
        if self.by_lap.len() <= lap_idx {
            self.by_lap.resize(lap_idx + 1, 0);
        }
        self.by_lap[lap_idx] += 1;
        match self
            .by_compound
            .iter_mut()
            .find(|(known, _)| same_name(known, compound))
        {
            Some((_, count)) => *count += 1,
            None => self.by_compound.push((compound.clone(), 1)),
        }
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
        Some(StopForecast {
            share: f64::from(stopped) / f64::from(self.races.max(1)),
            lap_p10: lap_at(0.1),
            lap_median: lap_at(0.5),
            lap_p90: lap_at(0.9),
            compound: compound.clone(),
            compound_share: f64::from(*count) / f64::from(stopped),
        })
    }
}

impl Expected {
    fn of(rows: &[RaceRow]) -> Self {
        let pos = spread(rows.iter().map(|row| row.place));
        let time = spread(rows.iter().map(|row| row.total_time_s));
        Self {
            races: rows.len(),
            pos_mean: pos.0,
            pos_p10: pos.1,
            pos_p90: pos.2,
            laps_mean: mean(rows.iter().map(|row| f64::from(row.laps))),
            time_s_mean: time.0,
            time_s_p10: time.1,
            time_s_p90: time.2,
            p_dry: p_dry(rows),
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

/// `a`'s paired lead over `b` (positive: `a` does better) over the races `keep` picks by `a`'s
/// row: the mean of the per-race differences and its standard error, infinite under two races
fn lead(a: &[RaceRow], b: &[RaceRow], keep: impl Fn(&RaceRow) -> bool) -> LeadDelta {
    let pairs = a.iter().zip(b).filter(|(x, _)| keep(x));
    let diffs = pairs
        .map(|(x, y)| (y.pos - x.pos, y.time_s - x.time_s))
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

/// The moves' indices, best first. Each place goes to the move no other left beats (the last
/// such when [`beats`] isn't transitive). Then the simplicity guard: a conditional move above
/// staying out or the best `box now` that doesn't clearly beat both drops to just below the
/// lower of them
fn rank(moves: &[Move], rows: &[&[RaceRow]], config: &SearchConfig) -> Vec<usize> {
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

    let first = |f: fn(&Move) -> bool| order.iter().copied().find(|&m| f(&moves[m]));
    let anchors = [
        first(|m| *m == Move::StayOut),
        first(|m| matches!(m, Move::BoxNow(_))),
    ];
    let anchors = anchors.into_iter().flatten().collect::<Vec<_>>();
    let Some(last_anchor) = order.iter().rposition(|m| anchors.contains(m)) else {
        return order;
    };
    let conditional = |m: usize| matches!(moves[m], Move::BoxOpposite { .. } | Move::Mirror { .. });
    let (mut ranked, mut held) = (Vec::with_capacity(order.len()), Vec::new());
    for (at, &m) in order.iter().enumerate() {
        if at < last_anchor
            && conditional(m)
            && !anchors
                .iter()
                .all(|&u| clearly_beats(rows[m], rows[u], config))
        {
            held.push(m);
            continue;
        }
        ranked.push(m);
        if at == last_anchor {
            ranked.append(&mut held);
        }
    }
    ranked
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

fn same_name(a: &Compound, b: &Compound) -> bool {
    a.name.eq_ignore_ascii_case(&b.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            calibration::{CarAhead, LapPool, LapRow},
            priors::StopModelParams,
            simulator::{
                CarSimState, RaceLength,
                tests::{
                    US, calibration, calibration_from, dry, dry_forecast, medium, new_set,
                    pool_lap, race, rain_forecast, rival, us, wet,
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
        assert_eq!(rank(&moves, &[&gamble, &safe], &config), [1, 0]);
        let risky = Expected::of(&gamble);
        assert!(risky.p_dry > 0.30 && (risky.pos_mean - 3.6).abs() < 1e-9);

        // Under the cap the gamble's places count (1 dry race in 125, 0.8%)...
        let rare = (0..500)
            .map(|i| row(2.0, 3000.0 + noise(i), i % 125 == 0))
            .collect::<Vec<_>>();
        assert_eq!(rank(&moves, &[&rare, &safe], &config), [0, 1]);
        // ...and with every move over it, the lower chance leads
        let less = (0..500)
            .map(|i| row(5.0, 3000.0 + noise(i), i % 5 == 0))
            .collect::<Vec<_>>();
        assert_eq!(rank(&moves, &[&gamble, &less], &config), [1, 0]);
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
        assert_eq!(rank(&moves, &[&stay, &boxed], &config), [1, 0]);
        let lead = lead(&boxed, &stay, |_| true);
        assert_eq!((lead.pos_mean, lead.pos_se), (0.0, 0.0));
        assert!(lead.time_s_mean > 3.5 && lead.time_s_mean < 4.5, "{lead:?}");
        assert!(lead.time_s_se < 0.05, "{lead:?}");

        // A place gained beyond the noise outranks 10 s lost
        let place = (0..400)
            .map(|i| row(if i % 3 == 0 { 2.0 } else { 3.0 }, 3010.0 + noise(i), false))
            .collect::<Vec<_>>();
        assert_eq!(rank(&moves, &[&place, &boxed], &config), [0, 1]);
        // One race in 400 isn't beyond it
        let fluke = (0..400)
            .map(|i| row(if i == 0 { 2.0 } else { 3.0 }, 3010.0 + noise(i), false))
            .collect::<Vec<_>>();
        assert_eq!(rank(&moves, &[&fluke, &boxed], &config), [1, 0]);
    }

    /// The car ahead in [`blocked_session`]
    const SLOW: i64 = 50;

    /// We run 0.8 s behind car [`SLOW`] on a track where passing hardly ever works, it about 1.5 s
    /// a lap slower. 14 laps to go with fuel for 8: we stop once whatever we do. It has as
    /// much, so a stop of its takes as long as ours, and stops at the end of each lap with
    /// `stop_chance` until it must
    fn blocked_session(stop_chance: f64) -> SearchSession {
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
        let slow = CarSimState {
            vehicle_id: SLOW,
            is_us: false,
            wear_left_pct: None,
            race_time_s: 999.2,
            ..ours.clone()
        };
        let at = |draw: usize, car: &CarSimState| {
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
        let slower_s = (0..DRAWS).map(|draw| at(draw, &slow) - at(draw, &ours));
        let slower_s = slower_s.collect::<Vec<_>>();
        assert!(
            slower_s.iter().all(|s| (1.0..2.5).contains(s)),
            "{slower_s:?}"
        );
        let root = race(RaceLength::Laps { total: 24 }, dry(), vec![ours, slow]);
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
        for (stop_chance, promoted) in [(0.5, true), (0.02, false)] {
            let mut session = blocked_session(stop_chance);
            let moves = session.moves().to_vec();
            assert_eq!(moves.len(), 10, "{moves:?}");
            assert_eq!(moves.iter().filter(|m| conditional(m)).count(), 6);
            session.run_batch(256);
            let modelled = session.actual_rival_stop_probability(SLOW).unwrap();
            assert!((modelled - stop_chance).abs() < 0.1, "{modelled}");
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
                assert!(!service.compound.wet);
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
                assert!(!conditional(&leader.r#move), "{}", summary(&leader.r#move));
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
        let (stay, boxed) = (at(0.0), at(0.1));
        assert_eq!(rank(&moves, &[&stay, &boxed, &at(0.3)], &config), [1, 0, 2]);
        assert_eq!(rank(&moves, &[&stay, &boxed, &at(1.0)], &config), [2, 1, 0]);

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
        flat.cars[0].tire_flat = true;
        let mut flat = session(flat, calibration(1.0), dry_forecast());
        assert!(
            flat.moves()
                .iter()
                .all(|m| matches!(m, Move::BoxNow(service) if service.change_tyres)),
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
        let scored = session.score_custom_plan(&later);
        assert_eq!(scored, session.score_custom_plan(&later));
        assert_eq!(scored.expected.races, 24);
        let (leader, delta) = scored.vs_leader.clone().unwrap();
        assert!(delta.time_s_mean.is_finite() && delta.time_s_se.is_finite());
        // The leading move replays its own races exactly...
        let replay = session.score_custom_plan(&CustomPlan::Move(leader.clone()));
        let (_, same) = replay.vs_leader.unwrap();
        assert_eq!((same.pos_mean, same.pos_se), (0.0, 0.0));
        assert_eq!((same.time_s_mean, same.time_s_se), (0.0, 0.0));
        // ...and boxing on this lap is the `box now` move's races
        let now = session.score_custom_plan(&CustomPlan::StopOnLap {
            lap: session.our_laps,
            service: wets.clone(),
        });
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
    }
}
