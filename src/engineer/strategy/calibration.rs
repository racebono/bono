//! Stage 1's inputs and what it reads from them before any fit (`ENGINEER_V2_STRATEGY.md`, 1.1
//! and 1.2): one pool of every car's laps and stops, this weekend's and Bono Cloud's, what a stop
//! costs, and each class rival's hidden state: its fuel or energy, its burn, and whether its last
//! stop changed tyres.
//!
//! An energy car's energy is read: LMU sends rivals' virtual energy online. A fuel car's fuel
//! isn't (it's stuck at half the tank), so it's inferred from its stops on a small grid over its
//! burn and its fuel where that was last unknown (see [`hidden_fuel`]): no particle filter, as the
//! hidden part is one number per stop.
//!
//! Plain Rust over the rows passed in; the derived thread feeds them.

use super::{Compound, math::sigmoid, priors::ShippedPriors};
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
/// Start fuel's spread around ours, or a full tank, as a share of the tank
const START_FUEL_SD: f64 = 0.25;
/// When LMU sends no tank for a car or for us. A guess: it sent rivals' at Spa
const UNKNOWN_TANK_L: f64 = 100.0;
/// Virtual energy's reading step: 1/255 (measured at Spa)
const ENERGY_STEP_PCT: f64 = 100.0 / 255.0;
/// The least spread of the fuel a stop adds (L), so a stop of no stationary time still weighs
const MIN_FILL_SD_L: f64 = 1.0;
/// Shorter refuels don't give a rate
const MIN_FILL_TIME_S: f64 = 1.0;
/// A stop's pace reference: the car's clean laps within this many laps of it
const LANE_LOSS_REFERENCE_LAPS: i64 = 5;
/// One stop's pit-lane loss spread: two laps' noise. A guess
const LANE_LOSS_OBS_SD_S: f64 = 3.0;

/// A session of a recording, as `race_state` names it
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId {
    /// `race_state.session_type`: test, practice, qualifying, warmup or race
    pub session_type: String,
    /// `race_state.session_number`
    pub number: i64,
}

/// One lap of one car. Each field names the column it comes from; the derived thread fills them
/// as `lap_stats` gains rows
#[derive(Clone, Debug, PartialEq)]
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
    /// `lap_stats.front_compound` and `rear_compound`. v1 fits matched sets, so the front stands
    /// for both
    pub front_compound: Option<Compound>,
    pub rear_compound: Option<Compound>,
    /// `lap_stats.wetness_avg_pct`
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
    /// `lap_stats.gap_ahead_end_s`. The gap at the lap's start is the car's previous lap's
    pub gap_ahead_end_s: Option<f64>,
    /// `cars_now.in_garage` as the row is written. A car in the garage reads its start energy
    pub in_garage: bool,
    /// `rules_now`'s `fuel_use_multiplier` and `tire_wear_multiplier` (`event_rule`)
    pub fuel_use_multiplier: Option<f64>,
    pub tyre_wear_multiplier: Option<f64>,
    /// `session.game_build`
    pub game_build: Option<i64>,
}

/// One pit stop of one car
#[derive(Clone, Debug, PartialEq)]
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
    /// Time stationary: pit-lane time (`standings.in_pits`) less the track's drive-through time,
    /// clamped at 0. Not the time under a speed threshold, which jitters (Imola car 1). `None`
    /// when not measured
    pub stationary_s: Option<f64>,
    /// Fuel added: the out lap's `lap_stats.fuel_start_l` less the in lap's `fuel_end_l`. Ours
    /// only: a rival's fuel is hidden
    pub fuel_added_l: Option<f64>,
    /// Energy added, the same way from `energy_start_pct` and `energy_end_pct`, for any energy car
    pub energy_added_pct: Option<f64>,
    /// `lap_stats.front_compound` of the in and out laps
    pub compound_before: Option<Compound>,
    pub compound_after: Option<Compound>,
    /// Whether the tyres were changed, where that's known: ours, from `lap_wheel_stats`'s
    /// `life_start_pct` rising across the stop. `None` for rivals, whose wear is stuck at 1
    pub tyres_changed: Option<bool>,
    /// Whether the stop repaired bodywork: the body damage zones (`car_state.body_damage_*`)
    /// falling to 0 across it
    pub repaired: Option<bool>,
}

/// Laps and stops from one saved recording in Bono Cloud, fetched off the UI thread
#[derive(Clone, Debug, PartialEq)]
pub struct LapDigest {
    /// The recording it came from: a digest ingested again replaces the one before
    pub source: String,
    pub laps: Vec<LapRow>,
    pub stops: Vec<PitStopRecord>,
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
    pub tyres: RivalTyreAgeEstimate,
    /// Part of its state was never seen: Bono joined after its start, a stop's fill couldn't be
    /// read, or there's no burn to start from
    pub low_confidence: bool,
}

/// What a stop costs on this track in this class
#[derive(Clone, Debug, PartialEq)]
pub struct PitCosts {
    /// Pit-lane time beyond what the lap would have taken, less the time stationary, cold-tyre
    /// out lap included
    pub lane_loss_s: f64,
    pub refuel_rate_l_per_s: f64,
    /// One stop's spread of it
    pub refuel_rate_sd_l_per_s: f64,
    pub energy_rate_pct_per_s: f64,
    /// All four tyres, and one stop's spread of it
    pub tyre_change_s: f64,
    pub tyre_change_sd_s: f64,
    /// Tyres fitted once refuelling ends, else during it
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

    pub fn push_stop(&mut self, stop: PitStopRecord) {
        let key = (stop.session.clone(), stop.vehicle_id, stop.lap);
        self.weekend.stops.insert(key, stop);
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

    /// The shipped pit costs, moved by every stop in the pool, history included: the pit-lane
    /// loss by this track's stops, the refuel and recharge rates and the tyre time by this
    /// class's. Each is the normal posterior mean, the prior weighed by its spread and each stop
    /// by one stop's spread. The prior's refuel and tyre spreads are one stop's, so each counts
    /// as one more stop. Whether tyres go on after refuelling and the repair time stay the prior's
    pub fn estimate_pit_costs(
        &self,
        track: &str,
        class: &str,
        min_stop_s: Option<f64>,
        priors: &ShippedPriors,
    ) -> PitCosts {
        let p = &priors.pit;
        // No spread is shipped for the recharge rate: it's taken as the refuel rate's, relative
        let energy_sd = p.energy_rate_pct_per_s * p.refuel_rate_sd_l_per_s / p.refuel_rate_l_per_s;
        let stops = || {
            self.batches()
                .flat_map(|batch| batch.stops.values().map(move |stop| (batch, stop)))
        };
        let lane: Vec<f64> = stops()
            .filter(|(_, stop)| stop.track == track)
            .filter_map(|(batch, stop)| batch.lane_loss(stop))
            .collect();

        // This class's stops that say how long they stood and whether tyres changed. A repair's
        // time can't be told from the rest
        let read: Vec<(&PitStopRecord, f64, bool)> = stops()
            .map(|(_, stop)| stop)
            .filter(|stop| stop.class == class && stop.repaired != Some(true))
            .filter_map(|stop| Some((stop, stationary(stop)?, tyre_case(stop)?)))
            .collect();
        // The rates from stops that only refuelled, so all their time went on it
        let rate_of = |added: fn(&PitStopRecord) -> Option<f64>| -> Vec<f64> {
            read.iter()
                .filter(|&&(_, stationary, changed)| !changed && stationary >= MIN_FILL_TIME_S)
                .filter_map(|&(stop, stationary, _)| Some(added(stop)? / stationary))
                .filter(|rate| *rate > 0.0)
                .collect()
        };
        let refuel_rate = shrink(
            p.refuel_rate_l_per_s,
            p.refuel_rate_sd_l_per_s,
            &rate_of(|stop| stop.fuel_added_l),
            p.refuel_rate_sd_l_per_s,
        );
        let energy_rate = shrink(
            p.energy_rate_pct_per_s,
            energy_sd,
            &rate_of(|stop| stop.energy_added_pct),
            energy_sd,
        );
        // With tyres fitted after refuelling, what a stop that changed them stood beyond its fill
        let tyres: Vec<f64> = read
            .iter()
            .filter(|&&(_, _, changed)| changed && p.tyres_after_fuel)
            .filter_map(|&(stop, stationary, _)| {
                let fuel_time = match (stop.fuel_added_l, stop.energy_added_pct) {
                    (Some(litres), _) if litres > 0.0 => litres / refuel_rate,
                    (_, Some(energy)) if energy > 0.0 => energy / energy_rate,
                    _ => return None,
                };
                Some(stationary - fuel_time).filter(|t| *t > 0.0)
            })
            .collect();

        PitCosts {
            lane_loss_s: shrink(p.lane_loss_s, p.lane_loss_sd_s, &lane, LANE_LOSS_OBS_SD_S),
            refuel_rate_l_per_s: refuel_rate,
            refuel_rate_sd_l_per_s: p.refuel_rate_sd_l_per_s,
            energy_rate_pct_per_s: energy_rate,
            tyre_change_s: shrink(
                p.tyre_change_s,
                p.tyre_change_sd_s,
                &tyres,
                p.tyre_change_sd_s,
            ),
            tyre_change_sd_s: p.tyre_change_sd_s,
            tyres_after_fuel: p.tyres_after_fuel,
            repair_s_per_severity: p.repair_s_per_severity,
            min_stop_s: min_stop_s.filter(|s| s.is_finite() && *s > 0.0),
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
            .filter(|row| row.session == *session && row.is_player)
            .collect();
        let us = cars.iter().find(|car| car.is_player);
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
            .and_then(|row| row.fuel_start_l);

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
                    let start = Estimate {
                        mean: our_start.map_or(cap, |f| f.clamp(0.0, cap)),
                        sd: START_FUEL_SD * cap,
                    };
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
    /// A stop's pit-lane loss from its in and out laps: their time beyond two of the car's clean
    /// laps around it, less the time stationary. A cold-tyre out lap is part of what a stop costs
    fn lane_loss(&self, stop: &PitStopRecord) -> Option<f64> {
        let stationary = stationary(stop)?;
        let time = |lap| {
            self.laps
                .get(&(stop.session.clone(), stop.vehicle_id, lap))?
                .time_s
        };
        let (in_lap, out_lap) = (time(stop.lap)?, time(stop.lap + 1)?);
        let mut clean: Vec<f64> = of_car(&self.laps, &stop.session, stop.vehicle_id)
            .into_iter()
            .filter(|row| {
                row.lap != stop.lap
                    && row.lap != stop.lap + 1
                    && (row.lap - stop.lap).abs() <= LANE_LOSS_REFERENCE_LAPS
                    && clean_pace(row)
            })
            .filter_map(|row| row.time_s)
            .collect();
        let reference = median(&mut clean)?;
        Some(in_lap + out_lap - 2.0 * reference - stationary).filter(|loss| *loss > 0.0)
    }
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
    /// Its fuel at the grid's origin wasn't seen: not the session's start
    from_unknown: bool,
}

/// One grid point and tyre case of a fuel car's history
struct Cell {
    log_weight: f64,
    burn: f64,
    /// At the start of its lap in progress
    fuel: f64,
    /// Whether its last followed stop changed tyres
    changed: bool,
}

/// Infers a fuel car's fuel and burn on a grid, `BURN_STEPS` burns around `burn` by `FUEL_STEPS`
/// fuels from empty to `cap` at the origin: the last point its fuel wasn't seen, `seen_from`
/// laps in (0, the session's start, unless Bono joined later), or a later stop whose fill can't be
/// read. Each point replays the stops since, in both tyre cases for a stop that kept its compound:
/// - a stint can't have run past empty, nor can the car now (soft, within `DRY_SOFTNESS_LAPS`);
/// - a stop's stationary time, less the tyres' when they were changed and fitted after it, gives
///   the fuel it added at the refuel rate, up to the tank. It can't have stood longer than its
///   tank's room took to fill, nor changed tyres in less time than they take.
///
/// A grid rather than closed-form bounds because the stops couple the burn and the fills; it stays
/// small, as only the last `MAX_FOLLOWED_STOPS` stops are replayed. Older stints, and any before a
/// stop that can't be read, only cap the burn: none outlasted a full tank. Stops older than the
/// origin don't otherwise count, so that fuel starts uniform there
fn hidden_fuel(
    stops: &[&PitStopRecord],
    seen_from: i64,
    now: i64,
    cap: f64,
    start: Estimate,
    burn: Estimate,
    costs: &PitCosts,
) -> HiddenFuel {
    let followed_from = stops.len().saturating_sub(MAX_FOLLOWED_STOPS);
    let mut origin = seen_from;
    for (i, stop) in stops.iter().enumerate() {
        if stop.lap > origin && (i < followed_from || fill_unknown(stop)) {
            origin = stop.lap;
        }
    }
    let from_unknown = seen_from > 0 || origin > seen_from;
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
            // Uniform from an unknown origin
            let start_weight = if from_unknown {
                0.0
            } else {
                log_normal(f, start)
            };
            for cases in 0..1u32 << ambiguous {
                let (mut log_weight, mut fuel, mut at) = (burn_weight + start_weight, f, origin);
                let (mut next_case, mut changed) = (0, false);
                for &(stop, case) in &followed {
                    let before = fuel - b * (stop.lap - at) as f64;
                    log_weight += log_sigmoid(before / soft);
                    // Each case of an ambiguous stop is taken as equally likely before its fit
                    changed = case.unwrap_or_else(|| {
                        next_case += 1;
                        (cases >> (next_case - 1)) & 1 == 1
                    });
                    let before = before.max(0.0);
                    let (added, fit) =
                        fill(stationary(stop).unwrap_or(0.0), before, cap, changed, costs);
                    log_weight += fit;
                    fuel = (before + added).min(cap);
                    at = stop.lap;
                }
                let left = fuel - b * (now - at).max(0) as f64;
                log_weight += log_sigmoid(left / soft);
                cells.push(Cell {
                    log_weight,
                    burn: b,
                    fuel: left.clamp(0.0, cap),
                    changed,
                });
            }
        }
    }

    let top = cells
        .iter()
        .map(|c| c.log_weight)
        .fold(f64::NEG_INFINITY, f64::max);
    let weighted = |keep: &dyn Fn(&Cell) -> bool, value: &dyn Fn(&Cell) -> f64| {
        estimate(
            cells
                .iter()
                .filter(|c| keep(c))
                .map(|c| ((c.log_weight - top).exp(), value(c))),
        )
    };
    let all = |_: &Cell| true;
    let now_fuel = weighted(&all, &|c| c.fuel).unwrap_or(start);
    let burn_per_lap = weighted(&all, &|c| c.burn).unwrap_or(burn);
    let last_ambiguous = followed.last().is_some_and(|(_, case)| case.is_none());
    let (kept, changed) = if last_ambiguous {
        (
            weighted(&|c| !c.changed, &|c| c.fuel),
            weighted(&|c| c.changed, &|c| c.fuel),
        )
    } else {
        (None, None)
    };
    let p_changed = match (followed.last(), stops.last()) {
        (Some((_, Some(known))), _) => f64::from(*known),
        (Some((_, None)), _) => weighted(&all, &|c| f64::from(c.changed)).map_or(0.5, |e| e.mean),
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

/// What a fuel car's stop added, given the fuel it came in with and whether it changed tyres, and
/// the log-likelihood of its stationary time: tyres take `tyre_change_s`, and it didn't stand
/// longer than its tank's room took to fill. With tyres fitted during refuelling, the fill takes
/// the whole stop
fn fill(stationary: f64, before: f64, cap: f64, changed: bool, costs: &PitCosts) -> (f64, f64) {
    let mut fit = 0.0;
    let mut fuel_time = stationary;
    if changed {
        fit += log_phi((stationary - costs.tyre_change_s) / costs.tyre_change_sd_s);
        if costs.tyres_after_fuel {
            fuel_time -= costs.tyre_change_s;
        }
    }
    let fuel_time = fuel_time.max(0.0);
    let added = fuel_time * costs.refuel_rate_l_per_s;
    let sd = (fuel_time * costs.refuel_rate_sd_l_per_s).max(MIN_FILL_SD_L);
    let room = cap - before;
    fit += log_phi((room - added) / sd);
    (added.min(room).max(0.0), fit)
}

/// An energy car's energy, read directly: at the end of its last lap read, else live. Its use is
/// the mean of its clean laps', else `prior`. Also whether it's unsure: no reading at all, or no
/// clean lap with a `guessed` prior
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
    let burn_per_lap = match estimate(used.iter().map(|&u| (1.0, u))) {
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
    let last_read = laps
        .iter()
        .rev()
        .filter(|row| row.lap <= car.laps_completed)
        .find_map(|row| Some(row.energy_start_pct? - row.energy_used_pct?));
    let reading = last_read.or(car.energy_left_pct).filter(|e| e.is_finite());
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

/// The chance an energy car's last stop changed tyres. Its energy added is read, so the tyres'
/// time is what its stationary time leaves: each case's expected stationary time against it,
/// within one stop's tyre spread
fn energy_p_changed(stops: &[&PitStopRecord], costs: &PitCosts) -> f64 {
    let Some(stop) = stops.last() else {
        return 1.0;
    };
    if let Some(known) = tyre_case(stop) {
        return f64::from(known);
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
    stop.tyres_changed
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

/// A stop whose fill can't be read: no stationary time, or a repair took part of it
fn fill_unknown(stop: &PitStopRecord) -> bool {
    stationary(stop).is_none() || stop.repaired == Some(true)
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

/// Our use per lap from our clean laps: energy (%) on an energy car, else fuel (L)
fn our_clean_use(ours: &[&LapRow]) -> Option<f64> {
    let energy_car = ours
        .iter()
        .any(|row| row.energy_start_pct.is_some_and(|e| e > 0.0));
    let mut used: Vec<f64> = ours
        .iter()
        .filter(|row| clean_use(row))
        .filter_map(|row| {
            if energy_car {
                row.energy_used_pct
            } else {
                row.fuel_used_l
            }
        })
        .filter(|u| u.is_finite() && *u > 0.0)
        .collect();
    median(&mut used)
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

/// The weighted mean and spread of `(weight, value)` pairs; `None` without weight
fn estimate(points: impl Iterator<Item = (f64, f64)>) -> Option<Estimate> {
    let (mut sw, mut sx, mut sxx) = (0.0, 0.0, 0.0);
    for (w, x) in points {
        sw += w;
        sx += w * x;
        sxx += w * x * x;
    }
    (sw > 0.0).then(|| {
        let mean = sx / sw;
        Estimate {
            mean,
            sd: (sxx / sw - mean * mean).max(0.0).sqrt(),
        }
    })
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
            tyres_changed: None,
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

    fn shipped_costs() -> PitCosts {
        LapPool::new().estimate_pit_costs("Imola", "LMP2", None, ShippedPriors::shipped())
    }

    fn state(states: &[RivalStartingState], vehicle: i64) -> &RivalStartingState {
        states
            .iter()
            .find(|s| s.vehicle_id == vehicle)
            .unwrap_or_else(|| panic!("no state for car {vehicle}"))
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
        // 15 s of tyres at 1.85 L/s is ~28 L less fuel
        let gap = kept.mean - changed.mean;
        assert!((gap - 27.75).abs() < 5.0, "gap {gap}");
        assert!(r.fuel.now.mean > changed.mean && r.fuel.now.mean < kept.mean);
        assert_eq!((r.tyres.laps_if_changed, r.tyres.laps_if_kept), (4, 34));

        let p4 = state(&states, 4).tyres.p_changed;
        assert!(p4 < 0.05, "p4 {p4}");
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
        let costs = pool.estimate_pit_costs("Unknown", "LMP2", Some(25.0), priors);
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
        let hyper = |vehicle, lap_no, start: f64, used: f64, in_garage| {
            let mut row = lap(vehicle, lap_no);
            row.class = "Hypercar".into();
            (row.energy_start_pct, row.energy_used_pct) = (Some(start), Some(used));
            row.in_garage = in_garage;
            row
        };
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
        let hypercar = |vehicle, laps| CarNow {
            class: "Hypercar".into(),
            energy_left_pct: Some(87.0),
            ..car(vehicle, laps)
        };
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
        assert!(r.uses_energy && !r.low_confidence);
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
        let priors = ShippedPriors::shipped();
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
                tyres_changed: Some(tyres),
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

        let costs = pool.estimate_pit_costs("Imola", "LMP2", None, priors);
        // The prior's spread is one stop's, so it counts as one: (1.85 + 3 × 2.0) / 4
        assert!((costs.refuel_rate_l_per_s - 1.9625).abs() < 1e-9);
        // 125 + 83 + stationary - 2 × 94 - stationary = 20 s at all three Imola stops, against
        // the 30 s prior's 10 s spread
        assert!(costs.lane_loss_s > 20.0 && costs.lane_loss_s < 21.0);
        // 52 s less 75 L at 1.9625 L/s is 13.8 s of tyres, against the 15 s prior
        assert!(costs.tyre_change_s > 13.8 && costs.tyre_change_s < 15.0);
    }
}
