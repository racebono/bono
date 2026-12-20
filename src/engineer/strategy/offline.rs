//! The offline fits behind `shipped_priors.json` and the back-test, over the LMU recordings in
//! `D:\LMUData` (read-only; `D:\LMUData\stops\index.md` catalogues them). Held-out wrench
//! scenarios (`skill/evals/`, `D:\LMUData\heldout`) are never read.
//!
//! Each race is replayed through the derived tables into the very laps and stops the feed sends
//! the engine (`tool::replay`), so the fits read what the engine reads at runtime. Where the
//! engine has a fit (the lap-time fit, the passing chance, the pit-lane loss, the hidden-fuel
//! inference, the stop model's terms), the real code runs; the rest are measured here from what
//! offline AI cars show and online cars hide: their fuel and tyre wear.
//!
//! Run in release, the fit first (it rewrites `shipped_priors.json`), then the back-test: the
//! priors are built into the binary, so the back-test reads a new file only once rebuilt. Each
//! replays the races, a few minutes:
//! `just test --release strategy::offline::writes_shipped_priors -- --ignored --nocapture`
//! `just test --release strategy::offline::back_test_recordings -- --ignored --nocapture`

use super::{
    Compound, CornerTyre, FuelTarget, Move, PitServiceChoice, TyreFit, TyreInventory, WakeEvent,
    calibration::{
        CarAhead, CarNow, DRAWS, Estimate, FitContext, FittedCalibration, LapConditions, LapDigest,
        LapPool, LapRow, MEAN_DRAW, NEW_TYRE_LIFE_PCT, PitStopRecord, SessionId, SetConditions,
        fitted_life, hats,
    },
    math::{KeyedRng, RngPurpose},
    priors::{KNOT_COUNT, KNOTS, ShippedPriors, StopModelParams},
    search::{CustomPlan, SearchConfig, SearchSession},
    simulator::{
        CarSimState, LapContext, RaceLength, RaceState, SharedLookahead, StopTerms,
        rival_stop_terms,
    },
};
use crate::engineer::{
    tool::replay::{Replay, replay},
    weather::{live::WeatherNow, scenario::Scenario},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::Path,
    sync::{Arc, OnceLock},
};

/// One recording: its name in `D:\LMUData`'s catalogue and its file
struct Source {
    name: &'static str,
    path: &'static str,
    /// Online: the rivals are remote people, their fuel and wear hidden
    online: bool,
}

const SOURCES: [Source; 9] = [
    Source {
        name: "stops/02-lmp2-2h-dry",
        path: r"D:\LMUData\stops\02-lmp2-2h-dry\telemetry.db",
        online: false,
    },
    Source {
        name: "stops/03-lmp2-75m-rain-arrives",
        path: r"D:\LMUData\stops\03-lmp2-75m-rain-arrives\telemetry.db",
        online: false,
    },
    Source {
        name: "stops/04-lmp2-75m-wet-start-dries",
        path: r"D:\LMUData\stops\04-lmp2-75m-wet-start-dries\telemetry.db",
        online: false,
    },
    Source {
        name: "stops/05-hypercar-90m-dry",
        path: r"D:\LMUData\stops\05-hypercar-90m-dry\telemetry.db",
        online: false,
    },
    Source {
        name: "weather/03-rain-0-0-0-80-70-race",
        path: r"D:\LMUData\weather\03-rain-0-0-0-80-70-race\telemetry.db",
        online: false,
    },
    Source {
        name: "weather/03r-rain-0-0-0-80-70-race",
        path: r"D:\LMUData\weather\03r-rain-0-0-0-80-70-race\telemetry.db",
        online: false,
    },
    Source {
        name: "weather/06-rain-flat-50-race",
        path: r"D:\LMUData\weather\06-rain-flat-50-race\telemetry.db",
        online: false,
    },
    Source {
        name: "weather/06r-rain-flat-50-race",
        path: r"D:\LMUData\weather\06r-rain-flat-50-race\telemetry.db",
        online: false,
    },
    Source {
        name: "real (online Imola)",
        path: r"D:\LMUData\real\telemetry.db",
        online: true,
    },
];

/// A replayed race and what every fit reads of it
struct Race {
    src: &'static Source,
    r: Replay,
    /// The race's class (the player's, the same for every car in these recordings)
    class: String,
    /// The priors' key for it
    key: &'static str,
    /// The class's cars that raced to the flag: not our car sitting in its garage, not a car that
    /// retired (in the pits or on track)
    cars: Vec<i64>,
    /// When the flag fell (session time)
    flag_s: f64,
    /// By car, by lap
    laps: BTreeMap<i64, BTreeMap<i64, LapRow>>,
    /// The race's stops by car, by in lap: none after the flag, nor a pit-lane start
    stops: BTreeMap<i64, BTreeMap<i64, PitStopRecord>>,
    /// Each car's last lap started before the flag
    last_lap: BTreeMap<i64, i64>,
}

/// Every race, replayed once per test process. One at a time: replaying them side by side was
/// many times slower than in turn, the disk reads competing
fn races() -> &'static [Race] {
    static RACES: OnceLock<Vec<Race>> = OnceLock::new();
    RACES.get_or_init(|| {
        let started = std::time::Instant::now();
        let races: Vec<Race> = SOURCES
            .iter()
            .map(|src| {
                let race = Race::new(src, replay(Path::new(src.path)).unwrap());
                println!(
                    "  replayed {} at {:.0} s",
                    src.name,
                    started.elapsed().as_secs_f64()
                );
                race
            })
            .collect();
        println!(
            "replayed {} races in {:.0} s",
            races.len(),
            started.elapsed().as_secs_f64()
        );
        for race in &races {
            let stops: usize = race.stops.values().map(BTreeMap::len).sum();
            println!(
                "  {}: class {} ({}), {} cars racing, {} laps, {} stops, flag at {:.0} s",
                race.src.name,
                race.class,
                race.key,
                race.cars.len(),
                race.r.laps.len(),
                stops,
                race.flag_s,
            );
        }
        races
    })
}

impl Race {
    fn new(src: &'static Source, mut r: Replay) -> Self {
        let class = r.fit.class.clone();
        // The feed marks a lap in the garage by where its car is now, and at a race's end the
        // finished cars are back in their garages: the laps of every car that didn't retire were
        // raced
        let retired: BTreeSet<i64> = r
            .fit
            .cars
            .iter()
            .filter(|car| matches!(car.finish_status.as_deref(), Some("dnf" | "dq")))
            .map(|car| car.vehicle_id)
            .collect();
        for row in r.laps.iter_mut() {
            row.in_garage &= retired.contains(&row.vehicle_id);
        }
        let key = ["LMP2", "Hyper", "GT3"]
            .into_iter()
            .find(|k| class.contains(k))
            .unwrap_or("generic");
        let mut laps: BTreeMap<i64, BTreeMap<i64, LapRow>> = BTreeMap::new();
        for row in r.laps.iter().filter(|row| row.class == class) {
            laps.entry(row.vehicle_id)
                .or_default()
                .insert(row.lap, row.clone());
        }
        let end = |v: i64, lap: i64| r.truth.get(&(v, lap)).and_then(|t| t.end_s);
        let start = |v: i64, lap: i64| r.truth.get(&(v, lap)).and_then(|t| t.start_s);
        // The leader's first crossing once the clock ran out (and one more with an extra lap),
        // else its crossing at the race's laps
        let crossings: Vec<(f64, i64, i64)> = laps
            .iter()
            .flat_map(|(&v, l)| l.keys().filter_map(move |&lap| Some((end(v, lap)?, v, lap))))
            .collect();
        let first_after = |t: f64| {
            crossings
                .iter()
                .filter(|c| c.0 >= t)
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .copied()
        };
        let flag_s = match (r.clock_ends_s, r.max_laps) {
            (Some(clock), _) => first_after(clock)
                .map(|(t, v, lap)| match r.extra_lap {
                    true => end(v, lap + 1).unwrap_or(t),
                    false => t,
                })
                .unwrap_or(clock),
            (None, Some(n)) => crossings
                .iter()
                .filter(|c| c.2 == n)
                .map(|c| c.0)
                .fold(f64::INFINITY, f64::min),
            (None, None) => crossings.iter().map(|c| c.0).fold(0.0, f64::max),
        };
        let cars: Vec<i64> = r
            .fit
            .cars
            .iter()
            .filter(|car| car.class == class)
            .filter(|car| {
                let status = car.finish_status.as_deref().unwrap_or("none");
                !matches!(status, "dnf" | "dq")
            })
            .filter(|car| laps.get(&car.vehicle_id).is_some_and(|l| l.len() > 2))
            .map(|car| car.vehicle_id)
            .collect();
        let mut stops: BTreeMap<i64, BTreeMap<i64, PitStopRecord>> = BTreeMap::new();
        for stop in &r.stops {
            let before_flag = start(stop.vehicle_id, stop.lap).is_some_and(|s| s < flag_s);
            if stop.class == class && stop.lap >= 1 && before_flag {
                stops
                    .entry(stop.vehicle_id)
                    .or_default()
                    .insert(stop.lap, stop.clone());
            }
        }
        let last_lap = laps
            .iter()
            .filter_map(|(&v, l)| {
                let last = l
                    .keys()
                    .copied()
                    .filter(|&lap| start(v, lap).is_some_and(|s| s < flag_s))
                    .max()?;
                Some((v, last))
            })
            .collect();
        Race {
            src,
            r,
            class,
            key,
            cars,
            flag_s,
            laps,
            stops,
            last_lap,
        }
    }

    fn truth(&self, v: i64, lap: i64) -> Option<&crate::engineer::tool::replay::LapTruth> {
        self.r.truth.get(&(v, lap))
    }

    fn end_s(&self, v: i64, lap: i64) -> Option<f64> {
        self.truth(v, lap).and_then(|t| t.end_s)
    }

    fn uses_energy(&self) -> bool {
        self.r
            .laps
            .iter()
            .any(|row| row.class == self.class && row.energy_start_pct.is_some_and(|e| e > 0.0))
    }

    /// A car's fuel (L) or energy (%) used on a lap, as the recording shows it
    fn used(&self, v: i64, lap: i64) -> Option<f64> {
        let used = match self.uses_energy() {
            true => self.laps.get(&v)?.get(&lap)?.energy_used_pct,
            false => self.truth(v, lap)?.fuel_used_l,
        };
        used.filter(|u| u.is_finite() && *u > 0.0)
    }

    /// A car's fuel (L) or energy (%) at a lap's end, before any refill: its load at the lap's start
    /// less the lap's use, or its usual use when it refilled on the lap. A box before the line (as
    /// at Imola) refills the in lap, so its reading at the line is already full
    fn load_at_end(&self, v: i64, lap: i64) -> Option<f64> {
        let start = match self.uses_energy() {
            true => self.laps.get(&v)?.get(&lap)?.energy_start_pct,
            false => self.truth(v, lap)?.fuel_start_l,
        }?;
        let used = self.used(v, lap).or_else(|| self.burn(v, None))?;
        Some(start - used).filter(|l| l.is_finite() && *l >= 0.0)
    }

    /// A car's median use per lap over its clean laps up to `upto` (all of them when `None`)
    fn burn(&self, v: i64, upto: Option<i64>) -> Option<f64> {
        let laps = self.laps.get(&v)?;
        let mut used: Vec<f64> = laps
            .values()
            .filter(|row| upto.is_none_or(|u| row.lap <= u) && clean_use(row) && row.lap > 1)
            .filter_map(|row| self.used(v, row.lap))
            .collect();
        median(&mut used)
    }

    /// The class's median use per lap over every racing car's clean laps
    fn class_burn(&self) -> Option<f64> {
        let mut burns: Vec<f64> = self.cars.iter().filter_map(|&v| self.burn(v, None)).collect();
        median(&mut burns)
    }

    /// The class's median clean lap (s)
    fn class_lap_s(&self) -> f64 {
        let mut times: Vec<f64> = self
            .laps
            .values()
            .flat_map(BTreeMap::values)
            .filter(|row| clean_pace(row))
            .filter_map(|row| row.time_s)
            .collect();
        median(&mut times).unwrap_or(100.0)
    }

    /// The compounds the class ran, wet ones last
    fn compounds(&self) -> Vec<Compound> {
        let mut names = BTreeSet::new();
        for row in self.laps.values().flat_map(BTreeMap::values) {
            if let Some(c) = &row.front_compound {
                names.insert((c.wet, c.name.clone()));
            }
        }
        names
            .into_iter()
            .map(|(_, name)| Compound::from_name(&name))
            .collect()
    }

    /// The compound a car ran on a lap: before its stop when it stopped at that lap's end (the
    /// standings can name the new one as the stop begins)
    fn compound_on(&self, v: i64, lap: i64) -> Option<Compound> {
        if let Some(stop) = self.stops.get(&v).and_then(|s| s.get(&lap))
            && let Some(before) = &stop.compound_before
        {
            return Some(before.clone());
        }
        self.laps.get(&v)?.get(&lap)?.front_compound.clone()
    }

    /// How many tyres a stop changed: the wheels whose recorded life rose (every offline car, and
    /// ours online), else all four on a compound change, else all four on an online rival (its
    /// wear hidden, taken as changed)
    fn wheels_changed(&self, stop: &PitStopRecord) -> u8 {
        self.corners_changed(stop).iter().filter(|c| **c).count() as u8
    }

    /// Which tyres a stop changed, FL FR RL RR, as [`Self::wheels_changed`] counts them
    fn corners_changed(&self, stop: &PitStopRecord) -> [bool; 4] {
        let seen = self
            .truth(stop.vehicle_id, stop.lap + 1)
            .map_or([false; 4], |t| t.corners_changed);
        let compound = match (&stop.compound_before, &stop.compound_after) {
            (Some(a), Some(b)) => a.name != b.name,
            _ => false,
        };
        let hidden = self.src.online && !stop.is_player;
        if seen.contains(&true) {
            seen
        } else {
            [compound || hidden; 4]
        }
    }

    fn changed_tyres(&self, stop: &PitStopRecord) -> bool {
        self.wheels_changed(stop) > 0
    }

    /// Laps on a car's set by the end of `lap`
    fn tyre_age(&self, v: i64, lap: i64) -> f64 {
        let changed = self
            .stops
            .get(&v)
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter(|s| s.lap < lap && self.changed_tyres(s))
            .map(|s| s.lap)
            .max()
            .unwrap_or(0);
        (lap - changed) as f64
    }

    /// The weather as the tracker had it at session time `t`
    fn weather_at(&self, t: f64) -> Option<&WeatherNow> {
        let i = self.r.weather.partition_point(|w| w.at <= t);
        i.checked_sub(1).map(|i| &self.r.weather[i])
    }

    /// The race's laps and stops as the engine would have them at session time `upto` (`None`:
    /// all), this weekend's. With `us`, that car is ours: its fuel and wear read, the recording's
    /// own player (garaged, in the AI runs) left out
    fn pool(&self, upto: Option<f64>, us: Option<i64>) -> LapPool {
        let mut pool = LapPool::new();
        let by = |t: Option<f64>| upto.is_none_or(|u| t.is_some_and(|t| t <= u));
        for row in &self.r.laps {
            if !by(self.end_s(row.vehicle_id, row.lap)) {
                continue;
            }
            match us {
                Some(v) if row.vehicle_id == v => pool.push_lap(self.as_ours(row)),
                Some(_) if row.is_player => {}
                _ => pool.push_lap(row.clone()),
            }
        }
        for stop in &self.r.stops {
            if !by(self.end_s(stop.vehicle_id, stop.lap + 1)) {
                continue;
            }
            match us {
                Some(v) if stop.vehicle_id == v => {
                    let mut ours = stop.clone();
                    ours.is_player = true;
                    ours.corners_changed = Some(self.corners_changed(stop));
                    ours.fuel_added_l = self.r.stop_fuel_l.get(&(v, stop.lap)).copied();
                    pool.push_stop(ours);
                }
                Some(_) if stop.is_player => {}
                _ => pool.push_stop(stop.clone()),
            }
        }
        pool
    }

    /// A car's lap as ours: its fuel and wear read, as the feed sends the player's
    fn as_ours(&self, row: &LapRow) -> LapRow {
        let truth = self.truth(row.vehicle_id, row.lap);
        LapRow {
            is_player: true,
            fuel_start_l: truth.and_then(|t| t.fuel_start_l),
            fuel_used_l: truth.and_then(|t| t.fuel_used_l),
            wear_pct: truth.and_then(|t| t.wear_pct),
            ..row.clone()
        }
    }

    /// Laps a car completed by session time `t`
    fn laps_by(&self, v: i64, t: f64) -> i64 {
        self.laps.get(&v).map_or(0, |l| {
            l.keys()
                .filter(|&&lap| self.end_s(v, lap).is_some_and(|e| e <= t))
                .count() as i64
        })
    }

    /// `cars_now` at session time `t`: the racing cars on track, the rest in their garage. With
    /// `us`, that car is ours instead of the recording's player
    fn cars_at(&self, t: f64, us: Option<i64>) -> Vec<CarNow> {
        self.r
            .fit
            .cars
            .iter()
            .filter(|car| us.is_none() || !car.is_player || Some(car.vehicle_id) == us)
            .map(|car| {
                let racing = self.cars.contains(&car.vehicle_id);
                CarNow {
                    is_player: us.map_or(car.is_player, |v| v == car.vehicle_id),
                    laps_completed: self.laps_by(car.vehicle_id, t),
                    in_garage: !racing && !car.is_player,
                    finish_status: None,
                    energy_left_pct: car.energy_left_pct.filter(|_| self.uses_energy()),
                    ..car.clone()
                }
            })
            .collect()
    }

    /// The fit's context at session time `t`, `us` ours
    fn context(&self, t: Option<f64>, us: Option<i64>) -> FitContext {
        FitContext {
            cars: self.cars_at(t.unwrap_or(f64::INFINITY), us),
            compounds: self.compounds(),
            ..self.r.fit.clone()
        }
    }

    /// The calibration at session time `t` (`None`: the race's end), `us` ours
    fn calibration(&self, t: Option<f64>, us: Option<i64>, seed: u64) -> FittedCalibration {
        let pool = self.pool(t, us);
        let mut rng = KeyedRng::new(seed, 0, 0, RngPurpose::ParamDraw);
        pool.fit(&self.context(t, us), ShippedPriors::shipped(), &mut rng)
    }
}

/// A lap whose use is the car's own, as calibration's `clean_use`
fn clean_use(row: &LapRow) -> bool {
    row.complete && !row.pit && !row.refuelled && !row.in_garage
}

/// A lap whose time is the car's pace, as calibration's `clean_pace`
fn clean_pace(row: &LapRow) -> bool {
    clean_use(row) && row.green && !row.invalid && row.time_s.is_some()
}

fn median(values: &mut Vec<f64>) -> Option<f64> {
    values.retain(|v| v.is_finite());
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 0 {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    })
}

fn mean_sd(values: &[f64]) -> Estimate {
    let n = values.len().max(1) as f64;
    let mean = values.iter().sum::<f64>() / n;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
    Estimate {
        mean,
        sd: var.sqrt(),
    }
}

/// Least squares of `y` on the columns of `x` (rows of features), with their standard errors
fn ols(x: &[Vec<f64>], y: &[f64]) -> Option<(Vec<f64>, Vec<f64>, f64)> {
    let k = x.first()?.len();
    let mut xtx = vec![vec![0.0; k]; k];
    let mut xty = vec![0.0; k];
    for (row, &yi) in x.iter().zip(y) {
        for i in 0..k {
            xty[i] += row[i] * yi;
            for j in 0..k {
                xtx[i][j] += row[i] * row[j];
            }
        }
    }
    let inv = invert(&xtx)?;
    let beta: Vec<f64> = (0..k)
        .map(|i| (0..k).map(|j| inv[i][j] * xty[j]).sum())
        .collect();
    let resid: Vec<f64> = x
        .iter()
        .zip(y)
        .map(|(row, yi)| yi - row.iter().zip(&beta).map(|(a, b)| a * b).sum::<f64>())
        .collect();
    let dof = (y.len() as f64 - k as f64).max(1.0);
    let s2 = resid.iter().map(|r| r * r).sum::<f64>() / dof;
    let se = (0..k).map(|i| (inv[i][i] * s2).sqrt()).collect();
    Some((beta, se, s2.sqrt()))
}

/// Gauss–Jordan inverse of a small matrix; `None` when singular
fn invert(a: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    let n = a.len();
    let mut m: Vec<Vec<f64>> = a
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut r = row.clone();
            r.extend((0..n).map(|j| f64::from(u8::from(i == j))));
            r
        })
        .collect();
    for col in 0..n {
        let pivot = (col..n).max_by(|&i, &j| m[i][col].abs().total_cmp(&m[j][col].abs()))?;
        if m[pivot][col].abs() < 1e-12 {
            return None;
        }
        m.swap(col, pivot);
        let p = m[col][col];
        for v in m[col].iter_mut() {
            *v /= p;
        }
        for i in 0..n {
            if i != col {
                let f = m[i][col];
                let pivot_row = m[col].clone();
                for (v, pv) in m[i].iter_mut().zip(pivot_row) {
                    *v -= f * pv;
                }
            }
        }
    }
    Some(m.into_iter().map(|r| r[n..].to_vec()).collect())
}

/// Rounds to `digits` significant digits, for the shipped file
fn sig(x: f64, digits: i32) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let scale = 10f64.powi(digits - 1 - x.abs().log10().floor() as i32);
    (x * scale).round() / scale
}

// --------------------------------------------------------------------------- pace, age, load

/// The least weighed laps at a wetness step for its knot to be taken as measured
const MIN_KNOT_LAPS: f64 = 40.0;
/// A fitted knot's shipped spread: its posterior spread over this one recording track and
/// build, widened this much to carry to other tracks, cars and builds (a choice)
const TRANSFER_WIDEN: f64 = 3.0;
/// The least shipped spread of a fitted pace knot (log) and tyre-age slope (log per lap)
const MIN_PACE_SD: f64 = 0.008;
const MIN_AGE_SD: f64 = 0.0004;

/// One class's fitted curves: by curve (dry slick, wet), each knot's mean and spread, `None` where
/// the recordings don't measure it
#[derive(Clone, Debug, Default)]
struct ClassFit {
    pace: [[Option<Estimate>; KNOT_COUNT]; 2],
    age: [[Option<Estimate>; KNOT_COUNT]; 2],
    wear: [[Option<Estimate>; KNOT_COUNT]; 2],
    /// What the knots rest on
    notes: Vec<String>,
}

/// A class's fuel-load and tyre-age slopes, measured on the AI cars' true fuel or energy
#[derive(Clone, Debug)]
struct Slopes {
    /// Log lap time per litre, or per % of energy
    load: Estimate,
    /// Log lap time per lap of tyre age, by curve (dry slick, wet) and knot; `None` where too few
    /// laps fall
    age: [[Option<Estimate>; KNOT_COUNT]; 2],
    laps: usize,
}

/// The knot nearest a wetness (%)
fn knot_of(wetness_pct: f64) -> usize {
    let w = wetness_pct / 100.0;
    (0..KNOT_COUNT)
        .min_by(|&a, &b| (KNOTS[a] - w).abs().total_cmp(&(KNOTS[b] - w).abs()))
        .unwrap()
}

/// One clean green lap of an AI car, as [`fit_slopes`] reads it
struct SlopeLap {
    car: usize,
    /// Dry slick or wet
    curve: usize,
    /// The knots' weights at the lap's wetness ([`hats`]): linear between the two around it
    hats: [f64; KNOT_COUNT],
    /// Its knot nearest the lap's wetness, for the screen of gross mistakes
    knot: usize,
    ln_t: f64,
    load: f64,
    age: f64,
    hours: f64,
}

/// The load and tyre-age slopes from the AI cars' true fuel (or energy) on clean green laps:
/// `ln t = car + level(curve, wetness) + load·fuel + age(curve, wetness)·tyre laps +
/// evolution·hours`, within each car, the level and slope linear in wetness between knots as the
/// engine's own curves are. The engine's own fit reads a rival's fuel as hidden, and within a stint
/// fuel falls one burn a lap as the tyres age one lap, so only the true fuel's different fills set
/// the two apart. Each (curve, knot) whose laps weigh at least [`MIN_KNOT_LAPS`] gets its own level
/// and slope; laps weighing on any other knot are left out. A level linear in wetness takes the
/// water rising or drying within a step, which a level per step would read as the tyres ageing
fn fit_slopes(races: &[&Race]) -> Option<Slopes> {
    let mut rows: Vec<SlopeLap> = Vec::new();
    let mut car = 0;
    for race in races.iter().filter(|r| !r.src.online) {
        let energy = race.uses_energy();
        let min_lap = if race.r.fit.tire_warmers == Some(false) {
            4
        } else {
            2
        };
        for &v in &race.cars {
            car += 1;
            for row in race.laps[&v].values() {
                if !(clean_pace(row) && row.lap > min_lap) {
                    continue;
                }
                let load = match energy {
                    true => row.energy_start_pct,
                    false => race.truth(v, row.lap).and_then(|t| t.fuel_start_l),
                };
                let (Some(load), Some(time), Some(start), Some(wetness), Some(compound)) = (
                    load,
                    row.time_s,
                    race.truth(v, row.lap).and_then(|t| t.start_s),
                    row.wetness_avg_pct,
                    &row.front_compound,
                ) else {
                    continue;
                };
                rows.push(SlopeLap {
                    car,
                    curve: usize::from(compound.wet),
                    hats: hats(wetness / 100.0),
                    knot: knot_of(wetness),
                    ln_t: time.ln(),
                    load,
                    age: race.tyre_age(v, row.lap) - 1.0,
                    hours: start / 3600.0,
                });
            }
        }
    }
    // Groups whose laps weigh enough, and the laps weighing on them alone
    let mut weight: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    for r in &rows {
        for (k, h) in r.hats.iter().enumerate().filter(|(_, h)| **h > 0.0) {
            *weight.entry((r.curve, k)).or_default() += h;
        }
    }
    let groups: Vec<(usize, usize)> = weight
        .iter()
        .filter(|(_, w)| **w >= MIN_KNOT_LAPS)
        .map(|(g, _)| *g)
        .collect();
    rows.retain(|r| (0..KNOT_COUNT).all(|k| r.hats[k] == 0.0 || groups.contains(&(r.curve, k))));
    // Within each car and nearest knot, gross mistakes (beyond 2% off the median) left out
    let mut cells: BTreeMap<(usize, usize, usize), Vec<f64>> = BTreeMap::new();
    for r in &rows {
        cells.entry((r.car, r.curve, r.knot)).or_default().push(r.ln_t);
    }
    let mids: BTreeMap<(usize, usize, usize), f64> = cells
        .into_iter()
        .filter_map(|(k, mut v)| Some((k, median(&mut v)?)))
        .collect();
    rows.retain(|r| mids.get(&(r.car, r.curve, r.knot)).is_some_and(|m| (r.ln_t - m).abs() < 0.02));
    // Columns: load, hours, a level for every group but the first, a slope for every group
    let features = |r: &SlopeLap| -> Vec<f64> {
        let h = |g: &(usize, usize)| if g.0 == r.curve { r.hats[g.1] } else { 0.0 };
        let mut x = vec![r.load, r.hours];
        x.extend(groups.iter().skip(1).map(h));
        x.extend(groups.iter().map(|g| h(g) * r.age));
        x
    };
    // Within each car
    let mut by_car: BTreeMap<usize, Vec<(Vec<f64>, f64)>> = BTreeMap::new();
    for r in &rows {
        by_car.entry(r.car).or_default().push((features(r), r.ln_t));
    }
    let (mut x, mut y): (Vec<Vec<f64>>, Vec<f64>) = (Vec::new(), Vec::new());
    for laps in by_car.values().filter(|l| l.len() >= 10) {
        let n = laps.len() as f64;
        let k = laps[0].0.len();
        let mx: Vec<f64> = (0..k).map(|i| laps.iter().map(|l| l.0[i]).sum::<f64>() / n).collect();
        let my = laps.iter().map(|l| l.1).sum::<f64>() / n;
        for (f, t) in laps {
            x.push(f.iter().zip(&mx).map(|(a, b)| a - b).collect());
            y.push(t - my);
        }
    }
    // A group seen by too few cars leaves its columns empty within cars: drop empty columns
    let k = x.first()?.len();
    let used: Vec<usize> = (0..k).filter(|&i| x.iter().any(|r| r[i].abs() > 1e-12)).collect();
    let xs: Vec<Vec<f64>> = x.iter().map(|r| used.iter().map(|&i| r[i]).collect()).collect();
    let (beta, se, _) = ols(&xs, &y)?;
    let at = |i: usize| {
        used.iter()
            .position(|&u| u == i)
            .map(|p| Estimate { mean: beta[p], sd: se[p] })
    };
    let mut age = [[None; KNOT_COUNT]; 2];
    let slopes_from = 2 + groups.len() - 1;
    for (gi, g) in groups.iter().enumerate() {
        age[g.0][g.1] = at(slopes_from + gi);
    }
    Some(Slopes {
        load: at(0)?,
        age,
        laps: y.len(),
    })
}

/// The class's pace and tyre-age curves by the engine's own lap-time fit over every race of the
/// class, each race a Bono Cloud digest of its own (so each car has its own level in each). The
/// fit's priors are widened, the dry slick on a dry track pinned at 0 (it defines the offsets), and
/// the load and tyre-age slopes held at `slopes` (measured on true fuel, which the fit can't see).
/// The age knots shipped are `slopes`' own, where they aren't negative: a tyre doesn't get faster
/// with age, so a negative slope is the track changing over the stint
fn fit_pace(races: &[&Race], slopes: Option<&Slopes>) -> (ClassFit, Vec<(String, f64)>) {
    let mut fit = ClassFit::default();
    let first = races[0];
    let mut pool = LapPool::new();
    for race in races {
        pool.ingest_digest(LapDigest {
            source: race.src.name.to_owned(),
            laps: race
                .r
                .laps
                .iter()
                .filter(|row| row.class == race.class)
                .cloned()
                .map(|mut row| {
                    row.class_car_ahead = car_ahead(race, &row);
                    row
                })
                .collect(),
            stops: race.r.stops.clone(),
        });
    }
    let burns: Vec<f64> = races.iter().filter_map(|r| r.class_burn()).collect();
    let ctx = FitContext {
        session: SessionId {
            session_type: "race".into(),
            number: 999,
        },
        cars: Vec::new(),
        compounds: races.iter().flat_map(|r| r.compounds()).collect(),
        estimated_lap_time_s: None,
        game_use_per_lap: Some(mean_sd(&burns).mean).filter(|b| b.is_finite()),
        fuel_use_multiplier: Some(1.0),
        tyre_wear_multiplier: Some(1.0),
        min_stop_s: None,
        live_damage: None,
        ..first.r.fit.clone()
    };
    let priors = fitting_priors(&first.class, slopes);
    let mut rng = KeyedRng::new(7, 0, 0, RngPurpose::ParamDraw);
    let cal = pool.fit(&ctx, &priors, &mut rng);
    let mut compounds: Vec<Compound> = Vec::new();
    for compound in races.iter().flat_map(|r| r.compounds()) {
        if !compounds.contains(&compound) {
            compounds.push(compound);
        }
    }
    let mut passing = Vec::new();
    for wet in [false, true] {
        // The compound of that kind the class ran most
        let Some(compound) = compounds
            .iter()
            .filter(|c| c.wet == wet)
            .max_by_key(|c| {
                races
                    .iter()
                    .flat_map(|r| r.laps.values().flat_map(BTreeMap::values))
                    .filter(|row| row.front_compound.as_ref() == Some(c))
                    .count()
            })
        else {
            continue;
        };
        let terms = cal.fitted_lap_terms(compound);
        let curve = usize::from(wet);
        for k in 0..KNOT_COUNT {
            // The dry slick on a dry track is the offsets' zero, not a measurement
            if terms.laps[k] < MIN_KNOT_LAPS || (!wet && k == 0) {
                continue;
            }
            fit.pace[curve][k] = Some(Estimate {
                mean: terms.pace[k].mean,
                sd: (TRANSFER_WIDEN * terms.pace[k].sd).max(MIN_PACE_SD),
            });
        }
        for k in 0..KNOT_COUNT {
            // Measured: >= 1e-4 (never zeroes out multiplicative age_scale column) and narrower
            // than the earlier prior
            let earlier = earlier_sd("age_slope", curve, k);
            if let Some(e) = slopes
                .and_then(|s| s.age[curve][k])
                .filter(|e| accept_age_knot(*e, earlier))
            {
                fit.age[curve][k] = Some(Estimate {
                    mean: e.mean,
                    sd: (TRANSFER_WIDEN * e.sd).max(MIN_AGE_SD),
                });
            }
        }
        fit.notes.push(format!(
            "{} {}: laps by knot {:?}; pace {:?}; age {:?}; load {:.5} ± {:.5}",
            first.key,
            compound.name,
            terms.laps.map(|l| l.round()),
            terms.pace.map(|e| (sig(e.mean, 3), sig(e.sd, 2))),
            terms.age.map(|e| (sig(e.mean, 3), sig(e.sd, 2))),
            terms.load.mean,
            terms.load.sd,
        ));
        if !wet {
            passing.push(("intercept".to_owned(), terms.passing[0].mean));
            passing.push(("intercept_sd".to_owned(), terms.passing[0].sd));
            passing.push(("slope".to_owned(), terms.passing[1].mean));
            passing.push(("slope_sd".to_owned(), terms.passing[1].sd));
            passing.push(("battles".to_owned(), cal.passing.battles as f64));
        }
    }
    (fit, passing)
}

/// Guard against writing near-zero or negative age-slope knots into `shipped_priors.json`,
/// which would zero out the multiplicative `age_scale` design column.
fn accept_age_knot(e: Estimate, earlier_sd: f64) -> bool {
    e.mean.is_finite()
        && e.sd.is_finite()
        && e.mean >= 1e-4
        && TRANSFER_WIDEN * e.sd < earlier_sd
}

/// The generic curve's earlier spread at a knot: a fit that isn't narrower measured nothing
fn earlier_sd(kind: &str, curve: usize, k: usize) -> f64 {
    let v: Value = serde_json::from_str(include_str!("shipped_priors.json")).unwrap();
    v["generic"][kind][["dry_slick", "wet"][curve]]["sd"][k]
        .as_f64()
        .unwrap_or(0.0)
}

/// The shipped priors with the pace and tyre-age curves widened for fitting (the dry slick's dry
/// knot kept tight: it defines the offsets), and the load and the measured tyre-age knots held at
/// `slopes`, those that aren't negative as `fit_pace` ships them. The fit scales a compound's whole
/// tyre-age curve by one number, so a negative knot there would read an older set as faster and
/// move its slowness into that wetness's pace
fn fitting_priors(class: &str, slopes: Option<&Slopes>) -> ShippedPriors {
    let mut v: Value = serde_json::from_str(include_str!("shipped_priors.json")).unwrap();
    let widen = |curves: &mut Value| {
        for (name, curve) in curves.as_object_mut().unwrap() {
            for kind in ["pace", "age_slope"] {
                let sd = curve[kind]["sd"].as_array_mut().unwrap();
                for (k, s) in sd.iter_mut().enumerate() {
                    *s = json!(match (kind, name.as_str(), k) {
                        ("pace", "dry_slick", 0) => 0.002,
                        ("pace", _, _) => 0.1,
                        _ => 0.003,
                    });
                }
            }
        }
    };
    // `pace` / `age_slope` hold `dry_slick` and `wet`: reshape to widen per curve
    let reshape = |class: &mut Value| -> Value {
        json!({
            "dry_slick": {"pace": class["pace"]["dry_slick"], "age_slope": class["age_slope"]["dry_slick"]},
            "wet": {"pace": class["pace"]["wet"], "age_slope": class["age_slope"]["wet"]},
        })
    };
    let put_back = |class: &mut Value, w: &Value| {
        for curve in ["dry_slick", "wet"] {
            class["pace"][curve] = w[curve]["pace"].clone();
            class["age_slope"][curve] = w[curve]["age_slope"].clone();
        }
    };
    let mut generic = v["generic"].clone();
    let mut w = reshape(&mut generic);
    widen(&mut w);
    put_back(&mut generic, &w);
    if let Some(slopes) = slopes {
        for (curve, name) in ["dry_slick", "wet"].into_iter().enumerate() {
            for (k, e) in slopes.age[curve].iter().enumerate() {
                if let Some(e) = e.filter(|e| e.mean >= 0.0) {
                    generic["age_slope"][name]["mean"][k] = json!(e.mean);
                    generic["age_slope"][name]["sd"][k] = json!(e.sd.max(1e-6));
                }
            }
        }
        let load = slopes.load;
        v["load"] = json!({
            "per_litre": load.mean,
            "per_litre_sd": load.sd,
            "per_energy_pct": load.mean,
            "per_energy_pct_sd": load.sd,
        });
    }
    // Every class fits on the generic curves, widened
    v["classes"] = json!({ class: generic.clone() });
    v["generic"] = generic;
    serde_json::from_value(v).unwrap()
}

/// The same-class car directly ahead of a car on track as `row`'s lap began, on the same lap
/// count, within 3 s, and whether it was passed by the lap's end, from the cars' line crossings
fn car_ahead(race: &Race, row: &LapRow) -> Option<CarAhead> {
    let v = row.vehicle_id;
    let began = race.end_s(v, row.lap - 1)?;
    let ended = race.end_s(v, row.lap)?;
    let (ahead, crossed) = race
        .laps
        .keys()
        .filter(|&&other| other != v)
        .filter_map(|&other| Some((other, race.end_s(other, row.lap - 1)?)))
        .filter(|&(_, t)| t <= began)
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    let gap_s = began - crossed;
    if gap_s > 3.0 {
        return None;
    }
    Some(CarAhead {
        vehicle_id: ahead,
        gap_s,
        passed: race.end_s(ahead, row.lap).is_some_and(|t| ended < t),
    })
}

/// The duel's time loss and the gap a car is held at: on the laps a car close behind (within
/// 1 s) passed, both cars' time against their own median clean lap nearby, less the same on laps
/// with no car within 3 s ahead; and the median gap at the end of a close lap without a pass
fn measure_duels(races: &[&Race]) -> (Option<f64>, Option<f64>, usize) {
    let mut pass_loss = Vec::new();
    let mut free = Vec::new();
    let mut held_gaps = Vec::new();
    for race in races.iter().filter(|r| !r.src.online) {
        let reference = |v: i64, lap: i64| -> Option<f64> {
            let mut near: Vec<f64> = race.laps[&v]
                .values()
                .filter(|r| (r.lap - lap).abs() <= 4 && r.lap != lap && clean_pace(r))
                .filter_map(|r| r.time_s)
                .collect();
            median(&mut near)
        };
        let excess = |v: i64, lap: i64| -> Option<f64> {
            let row = race.laps.get(&v)?.get(&lap)?;
            if !clean_pace(row) || row.lap < 3 {
                return None;
            }
            Some(row.time_s? - reference(v, lap)?)
        };
        for &v in &race.cars {
            for row in race.laps[&v].values() {
                match car_ahead(race, row) {
                    Some(a) if a.gap_s <= 1.0 && a.passed => {
                        if let (Some(x), Some(y)) =
                            (excess(v, row.lap), excess(a.vehicle_id, row.lap))
                        {
                            pass_loss.push(x);
                            pass_loss.push(y);
                        }
                    }
                    Some(a) if a.gap_s <= 1.0 => {
                        let end_gap = race.end_s(v, row.lap).zip(race.end_s(a.vehicle_id, row.lap));
                        if let Some((mine, theirs)) = end_gap
                            && clean_pace(row)
                        {
                            held_gaps.push(mine - theirs);
                        }
                    }
                    None => free.extend(excess(v, row.lap)),
                    _ => {}
                }
            }
        }
    }
    let n = pass_loss.len() / 2;
    let loss = median(&mut pass_loss).zip(median(&mut free)).map(|(p, f)| p - f);
    (loss, median(&mut held_gaps), n)
}

// --------------------------------------------------------------------------- wear

/// The least of our own clean laps nearest a knot for its wear to be taken as measured
const MIN_WEAR_LAPS: usize = 10;

/// Our most-worn tyre's log wear per lap at the knots, from our own recorded wear on clean green
/// laps online. The wear curve is drawn for our car alone (a rival's wear is hidden online), and
/// the offline AI cars wear at a scripted rate several times ours at multiplier 1, so theirs is
/// left out. A knot with at least [`MIN_WEAR_LAPS`] of our laps nearest it takes their median, its
/// spread the larger of theirs (1.4826 × MAD) and the class's earlier one: one car on one track
/// says little of other tracks and cars. Other knots keep their earlier values
fn fit_wear(races: &[&Race], fit: &mut ClassFit) {
    let mut by: BTreeMap<(usize, usize), Vec<f64>> = BTreeMap::new();
    for race in races.iter().filter(|r| r.src.online) {
        for row in race.laps.values().flat_map(BTreeMap::values) {
            let wear = race.truth(row.vehicle_id, row.lap).and_then(|t| t.wear_pct);
            let (Some(compound), Some(wetness), Some(wear)) =
                (&row.front_compound, row.wetness_avg_pct, wear)
            else {
                continue;
            };
            if !(row.is_player && clean_pace(row) && row.lap > 1 && wear > 0.0) {
                continue;
            }
            let multiplier = row.tyre_wear_multiplier.unwrap_or(1.0).max(0.01);
            by.entry((usize::from(compound.wet), knot_of(wetness)))
                .or_default()
                .push((wear / multiplier).ln());
        }
    }
    for ((curve, knot), mut wears) in by {
        let Some(mid) = median(&mut wears) else {
            continue;
        };
        let spread = robust_sd(&wears);
        let earlier = earlier_class_sd(races[0].key, "wear", curve, knot);
        let taken = wears.len() >= MIN_WEAR_LAPS;
        let sd = spread.max(earlier);
        fit.notes.push(format!(
            "{} wear {} knot {knot}: {} of our laps, median {:.3} %/lap (log {mid:.3}), laps' spread {spread:.3}, earlier sd {earlier}; {}",
            races[0].key,
            ["dry", "wet"][curve],
            wears.len(),
            mid.exp(),
            if taken {
                format!(
                    "taken, sd {sd:.3}: p90 {:.2} %/lap, p99 {:.2} %/lap",
                    (mid + Z90 * sd).exp(),
                    (mid + Z99 * sd).exp()
                )
            } else {
                "too few laps: kept as before".to_owned()
            }
        ));
        if taken {
            fit.wear[curve][knot] = Some(Estimate { mean: mid, sd });
        }
    }
}

/// The normal's 90th and 99th percentiles, in sds
const Z90: f64 = 1.2816;
const Z99: f64 = 2.3263;

/// The robust spread of `values`: 1.4826 × their median absolute deviation
fn robust_sd(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    let Some(mid) = median(&mut v) else {
        return f64::NAN;
    };
    let mut dev: Vec<f64> = v.iter().map(|x| (x - mid).abs()).collect();
    1.4826 * median(&mut dev).unwrap_or(f64::NAN)
}

/// A class's earlier spread at a knot (the generic one's for a class the file doesn't name)
fn earlier_class_sd(key: &str, kind: &str, curve: usize, k: usize) -> f64 {
    let v: Value = serde_json::from_str(include_str!("shipped_priors.json")).unwrap();
    let class = v["classes"].get(key).unwrap_or(&v["generic"]);
    class[kind][["dry_slick", "wet"][curve]]["sd"][k]
        .as_f64()
        .unwrap_or(0.0)
}

// --------------------------------------------------------------------------- pit costs

/// What the recordings' stops say a stop costs
#[derive(Debug, Default)]
struct PitFit {
    refuel_rate: Option<Estimate>,
    energy_rate: Option<Estimate>,
    /// Four tyres, and whether they go on after the fill: at a fuel car's stop, at an energy car's
    tyre_change_s: Option<Estimate>,
    tyres_after_fuel: Option<bool>,
    energy_tyre_change_s: Option<Estimate>,
    energy_tyres_after_fill: Option<bool>,
    lane_loss_s: Option<f64>,
    /// Stops that repaired bodywork: offline, online
    repaired_stops: (usize, usize),
    notes: Vec<String>,
}

/// One stop's work and time
struct StopWork {
    /// Which stop, for the notes: race, car, in lap
    at: (&'static str, i64, i64),
    stationary_s: f64,
    /// Fuel (L) or energy (%) added
    added: f64,
    /// Tyres changed, 0 to 4
    wheels: u8,
}

impl StopWork {
    /// The stop's time as the engine costs it (`simulator::stop_time_s`), at a fill rate and a
    /// four-tyre time, with tyres fitted after the fill or during it. A stop changing two tyres
    /// takes half the four-tyre time
    fn model_s(&self, rate: f64, tyres: f64, after: bool) -> f64 {
        let fill = self.added / rate;
        let tyre = tyres * f64::from(self.wheels) / 4.0;
        if after { fill + tyre } else { fill.max(tyre) }
    }
}

/// The fill rate and four-tyre time that best fit `stops` under each way of fitting tyres (after
/// the fill, or during it), with no time of its own besides: as the engine costs a stop. A grid
/// over both, by the least summed absolute error, so a stop held far longer than its work doesn't
/// pull the fit. Also the mean absolute error
fn fit_stop_shape(stops: &[StopWork]) -> Option<(f64, f64, bool, f64)> {
    if stops.len() < 5 {
        return None;
    }
    let mut best: Option<(f64, f64, bool, f64)> = None;
    for after in [true, false] {
        for r in 1..=400 {
            let rate = r as f64 * 0.025;
            for t in 0..=120 {
                let tyres = t as f64 * 0.5;
                let error: f64 = stops
                    .iter()
                    .map(|s| (s.stationary_s - s.model_s(rate, tyres, after)).abs())
                    .sum();
                if best.is_none_or(|b| error < b.3) {
                    best = Some((rate, tyres, after, error));
                }
            }
        }
    }
    best.map(|(rate, tyres, after, error)| (rate, tyres, after, error / stops.len() as f64))
}

/// The spreads of a stop's fill rate and four-tyre time about the fitted shape: the robust spread
/// of each stop's own rate, given the tyre time, over stops that added at least 10 s of fill; and
/// of its own four-tyre time, given the rate, over stops that changed tyres
fn stop_spreads(stops: &[StopWork], rate: f64, tyres: f64, after: bool) -> (f64, f64) {
    let rates: Vec<f64> = stops
        .iter()
        .filter(|s| s.added / rate >= 10.0)
        .map(|s| {
            let tyre = if after {
                tyres * f64::from(s.wheels) / 4.0
            } else {
                0.0
            };
            s.added / (s.stationary_s - tyre).max(1.0)
        })
        .collect();
    let tyre_times: Vec<f64> = stops
        .iter()
        .filter(|s| s.wheels > 0)
        .map(|s| {
            let own = match after {
                true => s.stationary_s - s.added / rate,
                false => s.stationary_s,
            };
            own * 4.0 / f64::from(s.wheels)
        })
        .collect();
    (robust_sd(&rates), robust_sd(&tyre_times))
}

/// Every stop against the fitted shape, for the notes
fn describe_stops(
    kind: &str,
    stops: &[StopWork],
    shape: Option<(f64, f64, bool, f64)>,
) -> Vec<String> {
    let mut by_wheels = [0; 5];
    for s in stops {
        by_wheels[usize::from(s.wheels.min(4))] += 1;
    }
    let mut notes = vec![format!(
        "{kind} stops: {} (by tyres changed 0..4: {by_wheels:?})",
        stops.len()
    )];
    let Some((rate, tyres, after, mae)) = shape else {
        return notes;
    };
    notes.push(format!(
        "{kind} stop shape: {rate:.3} per s, four tyres {tyres:.1} s {}, mean absolute error {mae:.1} s",
        if after { "after the fill" } else { "during it" }
    ));
    let mut sorted: Vec<&StopWork> = stops.iter().collect();
    sorted.sort_by(|a, b| a.added.total_cmp(&b.added));
    for s in sorted {
        let model = s.model_s(rate, tyres, after);
        notes.push(format!(
            "    {} car {} lap {}: added {:.1}, {} tyres, stationary {:.1} s, model {:.1} s ({:+.1})",
            s.at.0,
            s.at.1,
            s.at.2,
            s.added,
            s.wheels,
            s.stationary_s,
            model,
            s.stationary_s - model
        ));
    }
    notes
}

fn fit_pit(races: &[&Race]) -> PitFit {
    let mut fit = PitFit::default();
    let mut fuel_stops = Vec::new();
    let mut energy_stops = Vec::new();
    for race in races {
        for stop in race.stops.values().flat_map(BTreeMap::values) {
            if stop.repaired == Some(true) {
                match race.src.online {
                    true => fit.repaired_stops.1 += 1,
                    false => fit.repaired_stops.0 += 1,
                }
                continue;
            }
            // Online, a rival's fill is hidden: only our own stop shows its work
            if race.src.online && !stop.is_player {
                continue;
            }
            let Some(stationary_s) = stop.stationary_s.filter(|s| *s > 0.0) else {
                continue;
            };
            let work = |added: f64| StopWork {
                at: (race.src.name, stop.vehicle_id, stop.lap),
                stationary_s,
                added,
                wheels: race.wheels_changed(stop),
            };
            if race.uses_energy() {
                if let Some(added) = stop.energy_added_pct.filter(|e| *e >= 0.0) {
                    energy_stops.push(work(added));
                }
            } else if let Some(&added) = race.r.stop_fuel_l.get(&(stop.vehicle_id, stop.lap))
                && added >= 0.0
            {
                fuel_stops.push(work(added));
            }
        }
    }
    let fuel_shape = fit_stop_shape(&fuel_stops);
    let energy_shape = fit_stop_shape(&energy_stops);
    fit.notes
        .extend(describe_stops("fuel", &fuel_stops, fuel_shape));
    fit.notes
        .extend(describe_stops("energy", &energy_stops, energy_shape));
    if let Some((rate, tyres, after, _)) = fuel_shape {
        let (rate_sd, tyres_sd) = stop_spreads(&fuel_stops, rate, tyres, after);
        fit.refuel_rate = Some(Estimate {
            mean: rate,
            sd: rate_sd,
        });
        fit.tyre_change_s = Some(Estimate {
            mean: tyres,
            sd: tyres_sd,
        });
        fit.tyres_after_fuel = Some(after);
    }
    if let Some((rate, tyres, after, _)) = energy_shape {
        let (rate_sd, tyres_sd) = stop_spreads(&energy_stops, rate, tyres, after);
        fit.energy_rate = Some(Estimate {
            mean: rate,
            sd: rate_sd,
        });
        fit.energy_tyre_change_s = Some(Estimate {
            mean: tyres,
            sd: tyres_sd,
        });
        fit.energy_tyres_after_fill = Some(after);
    }
    // The engine's own net-of-warmup lane-loss reading over every race's stops (offline and online)
    let mut lane = Vec::new();
    let mut rng = KeyedRng::new(7, 0, 0, RngPurpose::ParamDraw);
    for race in races {
        let cal = race
            .pool(None, None)
            .fit(&race.r.fit, ShippedPriors::shipped(), &mut rng);
        lane.push((cal.pit_costs.lane_loss_s, race.src.name));
    }
    fit.notes.push(format!("lane loss by race: {lane:?}"));
    let mut values: Vec<f64> = lane.iter().map(|l| l.0).collect();
    fit.lane_loss_s = median(&mut values);
    fit
}

// --------------------------------------------------------------------------- hidden fuel

/// How far Stage 1.2's hidden fuel is from the truth over a race's AI fuel cars, their fuel
/// hidden as online and one of them ours: at every lap end of the class leader, each racing rival's fuel at the start of
/// its lap in progress, and its burn against its median true burn
#[derive(Debug, Default)]
struct FuelErrors {
    fuel: Vec<f64>,
    /// Errors in spreads
    z: Vec<f64>,
    burn: Vec<f64>,
    tank_l: f64,
    /// The same, split before and after a car's first stop
    before_stop: Vec<f64>,
    after_stop: Vec<f64>,
    /// One car's reads, every few laps, to see where the errors come from
    trace: Vec<String>,
}

fn hidden_fuel_errors(race: &Race) -> FuelErrors {
    let mut errors = FuelErrors::default();
    let Some(our_use) = race.class_burn() else {
        return errors;
    };
    let leader = race
        .cars
        .iter()
        .copied()
        .max_by_key(|v| race.last_lap.get(v).copied().unwrap_or(0))
        .unwrap();
    let session = race.r.fit.session.clone();
    // One racing car is ours, its fuel read, as at runtime: its start is the inference's best
    // guess at the class's (the recording's own player sat in its garage)
    let us = *race.cars.last().unwrap();
    for lap in 2..race.last_lap[&leader] {
        let Some(t) = race.end_s(leader, lap) else {
            continue;
        };
        let pool = race.pool(Some(t), Some(us));
        let costs = pool.estimate_pit_costs(
            &race.r.fit.track,
            &race.class,
            race.uses_energy(),
            None,
            ShippedPriors::shipped(),
        );
        let cars = race.cars_at(t, Some(us));
        let states = pool.infer_rival_states(&session, &race.class, Some(our_use), &costs, &cars);
        for state in states.iter().filter(|s| !s.uses_energy) {
            let v = state.vehicle_id;
            if !race.cars.contains(&v) {
                continue;
            }
            let done = cars
                .iter()
                .find(|c| c.vehicle_id == v)
                .map_or(0, |c| c.laps_completed);
            let (Some(truth), Some(burn)) = (
                race.truth(v, done + 1).and_then(|t| t.fuel_start_l),
                race.burn(v, None),
            ) else {
                continue;
            };
            let tank = cars
                .iter()
                .find(|c| c.vehicle_id == v)
                .and_then(|c| c.tank_capacity_l)
                .unwrap_or(f64::NAN);
            errors.tank_l = tank;
            let err = state.fuel.now.mean - truth;
            if v == race.cars[0] && lap % 4 == 0 {
                errors.trace.push(format!(
                    "car {v} done {done}: truth {truth:.1} L, read {:.1} ± {:.1}; burn {:.2} (true {burn:.2}); stops {:?}",
                    state.fuel.now.mean,
                    state.fuel.now.sd,
                    state.fuel.burn_per_lap.mean,
                    race.stops.get(&v).map(|s| s.keys().filter(|&&l| l < done).collect::<Vec<_>>()),
                ));
            }
            errors.fuel.push(err);
            errors.z.push(err / state.fuel.now.sd.max(1e-9));
            errors.burn.push(state.fuel.burn_per_lap.mean - burn);
            let stopped = race
                .stops
                .get(&v)
                .is_some_and(|s| s.keys().any(|&l| l < done));
            if stopped {
                errors.after_stop.push(err);
            } else {
                errors.before_stop.push(err);
            }
        }
    }
    errors
}

fn mae(values: &[f64]) -> f64 {
    values.iter().map(|v| v.abs()).sum::<f64>() / values.len().max(1) as f64
}

// --------------------------------------------------------------------------- stop model

/// One car at one lap's end: the stop model's terms there, and whether it stopped
#[derive(Clone, Debug)]
struct StopRow {
    race: usize,
    terms: StopTerms,
    stopped: bool,
    /// Wet tyres: on the lap, fitted by the model's stop, and fitted by the real stop
    current_wet: bool,
    model_wet: Option<bool>,
    actual_wet: Option<bool>,
}

/// The stop model's rows over a race's racing cars: every lap end before the car's last, its
/// state there read from the recording (an online car's fuel inferred as the engine would, its
/// tyres taken as changed at every stop; heavy damage flagged online only), the look-ahead from
/// the weather as tracked then, and `cover` from the cars' line crossings
fn stop_rows(ri: usize, race: &Race) -> Vec<StopRow> {
    let cal = race.calibration(None, None, ri as u64);
    let compounds = race.compounds();
    let lap_s = race.class_lap_s();
    let scenario = Scenario {
        inflow: 1.0,
        drying: 1.0,
        rain: 1.0,
    };
    let class_burn = race.class_burn().unwrap_or(1.0);
    let cover_s = cal.pit_costs.lane_loss_s.max(0.0);
    let unlimited = TyreInventory::default();
    let session = race.r.fit.session.clone();
    let mut rows = Vec::new();
    for &v in &race.cars {
        let tank = match race.uses_energy() {
            true => 100.0,
            false => race
                .r
                .fit
                .cars
                .iter()
                .find(|c| c.vehicle_id == v)
                .and_then(|c| c.tank_capacity_l)
                .unwrap_or(100.0),
        };
        let last = race.last_lap[&v];
        for lap in 1..last {
            let Some(t) = race.end_s(v, lap) else {
                continue;
            };
            let Some(weather) = race.weather_at(t) else {
                continue;
            };
            let Some(compound) = race.compound_on(v, lap) else {
                continue;
            };
            let (fuel, burn) = if race.src.online && !race.uses_energy() {
                // Hidden: Stage 1.2's inference at this lap end
                let pool = race.pool(Some(t), None);
                let costs = pool.estimate_pit_costs(
                    &race.r.fit.track,
                    &race.class,
                    race.uses_energy(),
                    None,
                    ShippedPriors::shipped(),
                );
                let cars = race.cars_at(t, None);
                let states =
                    pool.infer_rival_states(&session, &race.class, None, &costs, &cars);
                let Some(state) = states.iter().find(|s| s.vehicle_id == v) else {
                    continue;
                };
                (state.fuel.now.mean, state.fuel.burn_per_lap.mean)
            } else {
                let Some(fuel) = race.load_at_end(v, lap) else {
                    continue;
                };
                (fuel, race.burn(v, Some(lap)).unwrap_or(class_burn))
            };
            let car = CarSimState {
                vehicle_id: v,
                is_us: false,
                tyres: CornerTyre::matched(&compound, race.tyre_age(v, lap), None),
                fuel,
                burn_per_lap: burn,
                tank,
                // Online only: the offline AI drives on with heavy damage and never repairs it, so
                // its flag says nothing of when a person stops to repair
                heavy_damage: race.src.online
                    && race.laps[&v].get(&lap).and_then(|r| r.heavy_damage) == Some(true),
                damage_residual_s: 0.0,
                repair_s: 0.0,
                pit_requested: false,
                pitted_this_lap: false,
                must_change_off: [None, None, None, None],
                race_time_s: t - race.r.green_s.unwrap_or(0.0),
                pending_outlap_s: None,
                laps: lap as u32,
            };
            let remaining = (last - lap) as usize;
            let draw = (v as usize + lap as usize) % DRAWS;
            let mut rng = KeyedRng::new(ri as u64, v, lap as u32, RngPurpose::Lookahead);
            let look = SharedLookahead::compute(
                &cal,
                draw,
                race.r.us,
                &weather.model,
                &weather.forecast,
                &scenario,
                &weather.state,
                remaining,
                lap_s,
                (tank / burn.max(1e-6)) as usize,
                &compounds,
                &mut rng,
            );
            let ctx = LapContext {
                cal: &cal,
                draw_idx: draw,
                lookahead: &look,
                remaining_laps: remaining,
                lap_idx: 1,
                pit_window_open: true,
                inventory: &unlimited,
            };
            // A class car within one lane loss stopped at its previous lap's end
            let cover = race.stops.iter().any(|(&other, stops)| {
                other != v
                    && stops.contains_key(&(lap - 1))
                    && race
                        .end_s(other, lap)
                        .is_some_and(|theirs| (t - theirs).abs() <= cover_s)
            });
            let (terms, service) = rival_stop_terms(&car, ctx, cover);
            let stop = race.stops.get(&v).and_then(|s| s.get(&lap));
            rows.push(StopRow {
                race: ri,
                terms,
                stopped: stop.is_some(),
                current_wet: compound.wet,
                // What it runs after the stop: the fitted compound, or its own kept
                model_wet: service.map(|s| {
                    s.tyres
                        .iter()
                        .flatten()
                        .next()
                        .map_or(compound.wet, |fit| fit.compound.wet)
                }),
                actual_wet: stop.and_then(|s| s.compound_after.as_ref().map(|c| c.wet)),
            });
        }
    }
    rows
}

/// The chance floor in a log-likelihood, so a stop the model rules out costs a finite amount
const LL_FLOOR: f64 = 1e-3;

fn log_likelihood(rows: &[&StopRow], params: &StopModelParams) -> f64 {
    rows.iter()
        .map(|row| {
            let p = row.terms.chance(params).clamp(LL_FLOOR, 1.0 - LL_FLOOR);
            if row.stopped { p.ln() } else { (1.0 - p).ln() }
        })
        .sum()
}

/// The stop model's parameters by maximum posterior over `rows`' scored laps, the prior
/// `mean ± sd` on each: Newton–Raphson, halving a step until it improves. With
/// `fuel_only`, λ stays at 0. The posterior spreads from the curvature
fn fit_stop_model(
    rows: &[&StopRow],
    mean: [f64; 5],
    sd: [f64; 5],
    fuel_only: bool,
) -> ([f64; 5], [f64; 5]) {
    let scored: Vec<([f64; 5], f64)> = rows
        .iter()
        .filter_map(|row| match row.terms {
            StopTerms::Scored {
                gain_s,
                ln_fuel_laps,
                cover,
                damage,
            } => Some((
                [
                    if fuel_only { 0.0 } else { gain_s },
                    ln_fuel_laps,
                    f64::from(u8::from(cover)),
                    f64::from(u8::from(damage)),
                    1.0,
                ],
                f64::from(u8::from(row.stopped)),
            )),
            _ => None,
        })
        .collect();
    let mut prior_mean = mean;
    let mut prior_sd = sd;
    if fuel_only {
        prior_mean[0] = 0.0;
        prior_sd[0] = 1e-9;
    }
    let objective = |theta: &[f64; 5]| -> f64 {
        let ll: f64 = scored
            .iter()
            .map(|(x, y)| {
                let z: f64 = x.iter().zip(theta).map(|(a, b)| a * b).sum();
                y * z - softplus(z)
            })
            .sum();
        let prior: f64 = (0..5)
            .map(|i| -0.5 * ((theta[i] - prior_mean[i]) / prior_sd[i]).powi(2))
            .sum();
        ll + prior
    };
    let mut theta = prior_mean;
    let mut hessian = vec![vec![0.0; 5]; 5];
    for _ in 0..50 {
        let mut grad = [0.0; 5];
        for h in hessian.iter_mut() {
            h.fill(0.0);
        }
        for (x, y) in &scored {
            let z: f64 = x.iter().zip(&theta).map(|(a, b)| a * b).sum();
            let p = 1.0 / (1.0 + (-z).exp());
            for i in 0..5 {
                grad[i] += (y - p) * x[i];
                for j in 0..5 {
                    hessian[i][j] += p * (1.0 - p) * x[i] * x[j];
                }
            }
        }
        for i in 0..5 {
            grad[i] -= (theta[i] - prior_mean[i]) / prior_sd[i].powi(2);
            hessian[i][i] += prior_sd[i].powi(-2);
        }
        let Some(inv) = invert(&hessian) else {
            break;
        };
        let step: Vec<f64> = (0..5)
            .map(|i| (0..5).map(|j| inv[i][j] * grad[j]).sum())
            .collect();
        let before = objective(&theta);
        let mut scale = 1.0;
        let mut moved = false;
        while scale > 1e-4 {
            let next: [f64; 5] = std::array::from_fn(|i| theta[i] + scale * step[i]);
            if objective(&next) >= before {
                theta = next;
                moved = true;
                break;
            }
            scale /= 2.0;
        }
        if !moved || step.iter().all(|s| s.abs() < 1e-7) {
            break;
        }
    }
    let inv = invert(&hessian).unwrap_or_else(|| vec![vec![0.0; 5]; 5]);
    let se = std::array::from_fn(|i| inv[i][i].max(0.0).sqrt());
    (theta, se)
}

fn softplus(z: f64) -> f64 {
    if z > 30.0 { z } else { z.exp().ln_1p() }
}

fn params(theta: [f64; 5], fuel_only: bool) -> StopModelParams {
    StopModelParams {
        lambda: theta[0],
        phi: theta[1],
        kappa: theta[2],
        delta: theta[3],
        bias: theta[4],
        use_fuel_only_timing: fuel_only,
    }
}

/// The stop model's fit and its held-out bar
struct StopModelFit {
    theta: [f64; 5],
    se: [f64; 5],
    /// The spread of each parameter over the leave-one-race-out fits
    loro_sd: [f64; 5],
    fuel_only_theta: [f64; 5],
    fuel_only_se: [f64; 5],
    /// With κ and δ free too, and their spreads: what the recordings would make of them
    free_theta: [f64; 5],
    free_se: [f64; 5],
    /// By race: (name, rows, stops, held-out LL score-and-react, held-out LL fuel-only)
    held_out: Vec<(String, usize, usize, f64, f64)>,
    /// Over the stops on wet races: (stops, the look-ahead's compound right, keeping the
    /// compound right)
    compound: (usize, usize, usize),
    /// What δ rests on: the online scored lap ends, by heavy damage (with, without), as (stops,
    /// lap ends); and the offline AI's laps run with heavy damage and its stops that repaired
    online_damage: [(usize, usize); 2],
    offline_damage: (usize, usize),
    notes: Vec<String>,
}

/// The fit prior: the shipped mean, spreads widened 4× so the recordings speak (a choice)
const FIT_PRIOR_WIDEN: f64 = 4.0;
/// The parameters held at the prior: κ (covering), because the AI's stops come in waves its
/// fuel and the weather set, so a car stopping next to one that just stopped says little of
/// covering
const HELD: [usize; 1] = [2];

fn fit_stop_models(races: &[Race]) -> StopModelFit {
    let rows: Vec<StopRow> = std::thread::scope(|s| {
        let handles: Vec<_> = races
            .iter()
            .enumerate()
            .map(|(ri, race)| s.spawn(move || stop_rows(ri, race)))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    let shipped = &ShippedPriors::shipped().stop_model;
    let m = &shipped.mean;
    let mean = [m.lambda, m.phi, m.kappa, m.delta, m.bias];
    let free_sd = shipped.sd.map(|s| s * FIT_PRIOR_WIDEN);
    let mut sd = free_sd;
    for i in HELD {
        sd[i] = 1e-9;
    }
    let all: Vec<&StopRow> = rows.iter().collect();
    let (theta, se) = fit_stop_model(&all, mean, sd, false);
    let (fuel_only_theta, fuel_only_se) = fit_stop_model(&all, mean, sd, true);
    let (free_theta, free_se) = fit_stop_model(&all, mean, free_sd, false);
    let mut notes = Vec::new();
    for (ri, race) in races.iter().enumerate() {
        let of: Vec<&StopRow> = rows.iter().filter(|r| r.race == ri).collect();
        let count = |f: fn(&StopTerms) -> bool, stopped: bool| {
            of.iter()
                .filter(|r| f(&r.terms) && r.stopped == stopped)
                .count()
        };
        notes.push(format!(
            "{}: {} lap ends; stops scored {}, forced {}, ruled out {}; non-stops scored {}, forced {}",
            race.src.name,
            of.len(),
            count(|t| matches!(t, StopTerms::Scored { .. }), true),
            count(|t| matches!(t, StopTerms::Forced), true),
            count(|t| matches!(t, StopTerms::Out), true),
            count(|t| matches!(t, StopTerms::Scored { .. }), false),
            count(|t| matches!(t, StopTerms::Forced), false),
        ));
        let flagged = |f: fn(&StopTerms) -> bool| {
            let with: Vec<&&StopRow> = of.iter().filter(|r| f(&r.terms)).collect();
            let stops = with.iter().filter(|r| r.stopped).count();
            format!("{stops}/{}", with.len())
        };
        notes.push(format!(
            "    scored stops / lap ends with a cover: {}; with heavy damage: {}, without: {}",
            flagged(|t| matches!(t, StopTerms::Scored { cover: true, .. })),
            flagged(|t| matches!(t, StopTerms::Scored { damage: true, .. })),
            flagged(|t| matches!(t, StopTerms::Scored { damage: false, .. })),
        ));
    }
    let mut held_out = Vec::new();
    let mut loro = Vec::new();
    for (ri, race) in races.iter().enumerate() {
        let train: Vec<&StopRow> = rows.iter().filter(|r| r.race != ri).collect();
        let test: Vec<&StopRow> = rows.iter().filter(|r| r.race == ri).collect();
        let (t_sr, _) = fit_stop_model(&train, mean, sd, false);
        let (t_fo, _) = fit_stop_model(&train, mean, sd, true);
        loro.push(t_sr);
        held_out.push((
            race.src.name.to_owned(),
            test.len(),
            test.iter().filter(|r| r.stopped).count(),
            log_likelihood(&test, &params(t_sr, false)),
            log_likelihood(&test, &params(t_fo, true)),
        ));
    }
    let loro_sd = std::array::from_fn(|i| {
        let values: Vec<f64> = loro.iter().map(|t| t[i]).collect();
        mean_sd(&values).sd
    });
    // Compound choice where the weather changed the tyres: every stop on a race with wet laps
    let wet_races: BTreeSet<usize> = races
        .iter()
        .enumerate()
        .filter(|(_, r)| r.compounds().iter().any(|c| c.wet))
        .map(|(i, _)| i)
        .collect();
    let mut compound = (0, 0, 0);
    for row in rows.iter().filter(|r| r.stopped && wet_races.contains(&r.race)) {
        let (Some(actual), Some(model)) = (row.actual_wet, row.model_wet) else {
            continue;
        };
        compound.0 += 1;
        compound.1 += usize::from(model == actual);
        compound.2 += usize::from(row.current_wet == actual);
    }
    let online_damage = [true, false].map(|damaged| {
        let with: Vec<&StopRow> = rows
            .iter()
            .filter(|r| races[r.race].src.online)
            .filter(|r| matches!(r.terms, StopTerms::Scored { damage, .. } if damage == damaged))
            .collect();
        (with.iter().filter(|r| r.stopped).count(), with.len())
    });
    let offline = || races.iter().filter(|r| !r.src.online);
    let offline_damage = (
        offline()
            .flat_map(|r| r.cars.iter().map(move |v| &r.laps[v]))
            .flat_map(BTreeMap::values)
            .filter(|row| row.heavy_damage == Some(true))
            .count(),
        offline()
            .flat_map(|r| r.stops.values().flat_map(BTreeMap::values))
            .filter(|stop| stop.repaired == Some(true))
            .count(),
    );
    StopModelFit {
        theta,
        se,
        loro_sd,
        fuel_only_theta,
        fuel_only_se,
        free_theta,
        free_se,
        held_out,
        compound,
        online_damage,
        offline_damage,
        notes,
    }
}

// --------------------------------------------------------------------------- the fit

/// The whole fit, printed and written into `shipped_priors.json`
#[test]
#[ignore = "reads D:\\LMUData (minutes in release): run by hand, then commit what it writes"]
fn writes_shipped_priors() {
    let races = races();
    let mut out: Value = serde_json::from_str(include_str!("shipped_priors.json")).unwrap();
    let mut source: Vec<String> = Vec::new();
    let names = |rs: &[&Race]| {
        rs.iter()
            .map(|r| r.src.name)
            .collect::<Vec<_>>()
            .join(", ")
    };

    // Load and tyre-age slopes on true fuel; pace, age and wear by class
    let mut fits: BTreeMap<&str, ClassFit> = BTreeMap::new();
    let mut passing_fits = Vec::new();
    // (class, slopes, energy)
    let mut loads: Vec<(&str, Slopes, bool)> = Vec::new();
    for key in ["LMP2", "Hyper", "GT3"] {
        let of: Vec<&Race> = races.iter().filter(|r| r.key == key).collect();
        if of.is_empty() {
            continue;
        }
        let slopes = fit_slopes(&of);
        println!("{key} slopes on true fuel or energy: {slopes:?}");
        let (mut fit, passing) = fit_pace(&of, slopes.as_ref());
        fit_wear(&of, &mut fit);
        for note in &fit.notes {
            println!("{note}");
        }
        passing_fits.push((key, passing));
        fits.insert(key, fit);
        if let Some(slopes) = slopes {
            loads.push((key, slopes, of[0].uses_energy()));
        }
    }
    let mut load_notes = Vec::new();
    let mut load_notes_skipped = Vec::new();
    // A class's load counts where it narrows the earlier spread; the spread ships as the widest
    // of the counted classes' (se × TRANSFER_WIDEN, or the distance from the shipped mean) and of
    // the earlier one where a kind went unmeasured
    let earlier_load_sd = out["load"]["per_litre_sd"]
        .as_f64()
        .or_else(|| out["load"]["sd"].as_f64())
        .unwrap_or(0.0003);
    loads.retain(|l| {
        let counted = TRANSFER_WIDEN * l.1.load.sd < earlier_load_sd;
        if !counted {
            load_notes_skipped.push(format!(
                "{} {:.6} ± {:.6} on {} laps (not narrower than the earlier sd {earlier_load_sd}: kept as before)",
                l.0, l.1.load.mean, l.1.load.sd, l.1.laps
            ));
        }
        counted
    });
    let mut load_sd = 0.0_f64;
    for (field, energy) in [("per_litre", false), ("per_energy_pct", true)] {
        let of: Vec<&(&str, Slopes, bool)> = loads.iter().filter(|l| l.2 == energy).collect();
        if of.is_empty() {
            load_sd = load_sd.max(earlier_load_sd);
            continue;
        }
        // The classes' inverse-variance mean
        let w: Vec<f64> = of.iter().map(|l| l.1.load.sd.powi(-2)).collect();
        let mean = of.iter().zip(&w).map(|(l, w)| l.1.load.mean * w).sum::<f64>() / w.iter().sum::<f64>();
        out["load"][field] = json!(sig(mean, 3));
        load_notes.push(format!(
            "load.{field} {mean:.6}: {}",
            of.iter()
                .map(|l| format!("{} {:.6} ± {:.6} on {} laps", l.0, l.1.load.mean, l.1.load.sd, l.1.laps))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let floor = 0.0001;
    let widest = loads
        .iter()
        .map(|l| {
            let field = if l.2 { "per_energy_pct" } else { "per_litre" };
            let shipped = out["load"][field].as_f64().unwrap_or(0.0);
            (TRANSFER_WIDEN * l.1.load.sd).max((l.1.load.mean - shipped).abs())
        })
        .fold(load_sd.max(floor), f64::max);
    out["load"]["per_litre_sd"] = json!(sig(widest, 2));
    load_notes.extend(load_notes_skipped);
    let load_note = format!(
        "Load: log lap time per litre (fuel cars) or per % of virtual energy, measured with the tyre-age slopes on the AI cars' true fuel or energy over clean green laps, within each car, with a level and slope per tyre kind linear in the lap's wetness between knots and track evolution (fit_slopes; the engine's own fit can't part load from tyre age on hidden fuel): {}; sd the widest of each class's se × {TRANSFER_WIDEN} and its distance from the shipped mean, and the earlier sd where a kind went unmeasured (at least {floor})",
        load_notes.join("; ")
    );

    let curve_names = ["dry_slick", "wet"];
    let mut class_notes = Vec::new();
    for (key, fit) in &fits {
        if out["classes"].get(*key).is_none() {
            // A class new to the file starts from the generic one
            out["classes"][*key] = out["generic"].clone();
        }
        let class = &mut out["classes"][*key];
        let mut measured = Vec::new();
        for (kind, by) in [("pace", &fit.pace), ("age_slope", &fit.age), ("wear", &fit.wear)] {
            for (curve, knots) in by.iter().enumerate() {
                for (k, e) in knots.iter().enumerate() {
                    if let Some(e) = e {
                        class[kind][curve_names[curve]]["mean"][k] = json!(sig(e.mean, 3));
                        class[kind][curve_names[curve]]["sd"][k] = json!(sig(e.sd, 2));
                        measured.push(format!("{kind}.{}[{k}]", curve_names[curve]));
                    }
                }
            }
        }
        let of: Vec<&Race> = races.iter().filter(|r| r.key == *key).collect();
        class_notes.push(format!(
            "{key}: fitted from {} — {}; every other knot keeps its earlier value (a guess or the hand-seeded Imola measurement)",
            names(&of),
            if measured.is_empty() {
                "no knot measured".to_owned()
            } else {
                measured.join(", ")
            }
        ));
    }
    // Generic: each knot any class measured takes the classes' mean, its spread at least its
    // earlier one and wide enough to hold every class
    for kind in ["pace", "age_slope", "wear"] {
        for curve in curve_names {
            for k in 0..KNOT_COUNT {
                let values: Vec<(f64, f64)> = fits
                    .iter()
                    .filter_map(|(key, fit)| {
                        let by = match kind {
                            "pace" => &fit.pace,
                            "age_slope" => &fit.age,
                            _ => &fit.wear,
                        };
                        by[usize::from(curve == "wet")][k]?;
                        let c = &out["classes"][*key][kind][curve];
                        Some((c["mean"][k].as_f64()?, c["sd"][k].as_f64()?))
                    })
                    .collect();
                if values.is_empty() {
                    continue;
                }
                let means: Vec<f64> = values.iter().map(|v| v.0).collect();
                let spread = if means.len() > 1 { mean_sd(&means).sd } else { 0.0 };
                let widest = values.iter().map(|v| v.1).fold(0.0, f64::max);
                let generic = &mut out["generic"][kind][curve];
                let earlier = generic["sd"][k].as_f64().unwrap_or(0.0);
                generic["mean"][k] = json!(sig(mean_sd(&means).mean, 3));
                generic["sd"][k] =
                    json!(sig((widest.powi(2) + spread.powi(2)).sqrt().max(earlier), 2));
            }
        }
    }

    // Pit costs
    let pit = fit_pit(&races.iter().collect::<Vec<_>>());
    for note in &pit.notes {
        println!("{note}");
    }
    println!("{pit:?}");
    let mut pit_note = Vec::new();
    if let Some(lane) = pit.lane_loss_s {
        out["pit"]["lane_loss_s"] = json!(sig(lane, 3));
        pit_note.push(format!(
            "lane_loss_s {lane:.1} s: the median over the races of the engine's own pit-lane loss reading (in and out laps against nearby clean laps, less the time stationary) at Imola; its sd stays the guess of 10 s, for other tracks"
        ));
    }
    let order = |after: bool| if after { "after the fill" } else { "during it" };
    if let (Some(rate), Some(tyres), Some(after)) =
        (pit.refuel_rate, pit.tyre_change_s, pit.tyres_after_fuel)
    {
        out["pit"]["refuel_rate_l_per_s"] = json!(sig(rate.mean, 3));
        out["pit"]["refuel_rate_sd_l_per_s"] = json!(sig(rate.sd.max(0.05), 2));
        out["pit"]["tyre_change_s"] = json!(sig(tyres.mean, 3));
        out["pit"]["tyre_change_sd_s"] = json!(sig(tyres.sd.max(1.0), 2));
        out["pit"]["tyres_after_fuel"] = json!(after);
        pit_note.push(format!(
            "refuel {:.2} L/s, four tyres {:.1} s {}: the fit of the LMP2 stops' stationary time (the offline AI's and our own online, true fuel added; tyres changed counted by wheel from the recorded tyre life, a two-tyre stop taking half the four-tyre time) to the engine's own stop cost (fill time plus tyre time, or the longer of the two), both tried on a grid by least absolute error, so the few stops held far longer than their work don't pull it ({}); sds the robust spread (1.4826 × MAD) of each stop's own rate and four-tyre time about the fit (tyres at least 1 s)",
            rate.mean,
            tyres.mean,
            order(after),
            pit.notes.iter().find(|n| n.starts_with("fuel stop shape")).map_or("", String::as_str),
        ));
    }
    if let (Some(rate), Some(tyres), Some(after)) = (
        pit.energy_rate,
        pit.energy_tyre_change_s,
        pit.energy_tyres_after_fill,
    ) {
        out["pit"]["energy_rate_pct_per_s"] = json!(sig(rate.mean, 3));
        out["pit"]["energy_tyre_change_s"] = json!(sig(tyres.mean, 3));
        out["pit"]["energy_tyre_change_sd_s"] = json!(sig(tyres.sd.max(1.0), 2));
        out["pit"]["energy_tyres_after_fill"] = json!(after);
        pit_note.push(format!(
            "energy_rate_pct_per_s {:.2}, energy cars' four tyres {:.1} s {}: the same fit over the energy cars' stops (Hypercar and GT3), by virtual energy added ({})",
            rate.mean,
            tyres.mean,
            order(after),
            pit.notes.iter().find(|n| n.starts_with("energy stop shape")).map_or("", String::as_str),
        ));
    }
    pit_note.push(format!(
        "repair_s_per_severity stays a guess: {} repairing stops offline and {} online, and an online rival's fill is hidden, so a repair's time can't be parted from its fill",
        pit.repaired_stops.0, pit.repaired_stops.1
    ));

    // Passing
    let mut passing_note = String::new();
    let lmp2 = passing_fits.iter().find(|(k, _)| *k == "LMP2");
    let get = |p: &[(String, f64)], name: &str| p.iter().find(|(n, _)| n == name).map(|v| v.1);
    if let Some((_, p)) = lmp2
        && let (Some(i), Some(isd), Some(s), Some(ssd), Some(n)) = (
            get(p, "intercept"),
            get(p, "intercept_sd"),
            get(p, "slope"),
            get(p, "slope_sd"),
            get(p, "battles"),
        )
    {
        // Spread wide enough to hold the other classes' fits too
        let others: Vec<(f64, f64)> = passing_fits
            .iter()
            .filter_map(|(_, p)| Some((get(p, "intercept")?, get(p, "slope")?)))
            .collect();
        let i_spread = mean_sd(&others.iter().map(|o| o.0).collect::<Vec<_>>()).sd;
        let s_spread = mean_sd(&others.iter().map(|o| o.1).collect::<Vec<_>>()).sd;
        out["passing"]["intercept"] = json!(sig(i, 3));
        out["passing"]["intercept_sd"] =
            json!(sig((TRANSFER_WIDEN * isd).max(i_spread).max(0.3), 2));
        out["passing"]["per_pace_delta_s"] = json!(sig(s, 3));
        out["passing"]["per_pace_delta_sd"] =
            json!(sig((TRANSFER_WIDEN * ssd).max(s_spread).max(0.2), 2));
        passing_note = format!(
            "passing intercept {i:.2}, per_pace_delta_s {s:.2}: the engine's own passing fit (close-gap laps, the car directly ahead on the same lap from the line crossings) over {n} LMP2 battles at Imola; class fits {passing_fits:?}; sds widened {TRANSFER_WIDEN}× and to hold every class"
        );
    }
    let (duel, held_gap, passes) = measure_duels(&races.iter().collect::<Vec<_>>());
    println!("duel loss {duel:?} s over {passes} passes, held gap {held_gap:?} s");
    if let Some(duel) = duel.filter(|d| *d > 0.0) {
        out["passing"]["duel_loss_s"] = json!(sig(duel, 2));
        passing_note += &format!(
            "; duel_loss_s {duel:.2}: median time lost by both cars on {passes} pass laps against their nearby clean laps, less the same on laps with no car within 3 s ahead"
        );
    }
    if let Some(gap) = held_gap.filter(|g| *g > 0.0) {
        out["passing"]["min_blocked_gap_s"] = json!(sig(gap, 2));
        passing_note += &format!(
            "; min_blocked_gap_s {gap:.2}: median gap at the end of close laps without a pass"
        );
    }

    // The stop model and its held-out bar
    let stop = fit_stop_models(races);
    for note in &stop.notes {
        println!("{note}");
    }
    println!(
        "stop model (κ held): theta {:?} se {:?} loro sd {:?}; fuel-only {:?} se {:?}; all free {:?} se {:?}",
        stop.theta, stop.se, stop.loro_sd, stop.fuel_only_theta, stop.fuel_only_se, stop.free_theta, stop.free_se
    );
    let mut ll = (0.0, 0.0);
    let mut table = String::new();
    for (name, n, stops, sr, fo) in &stop.held_out {
        ll.0 += sr;
        ll.1 += fo;
        writeln!(
            table,
            "  {name}: {n} lap ends, {stops} stops: score-and-react {sr:.1}, fuel-only {fo:.1}"
        )
        .unwrap();
    }
    println!("held-out log-likelihood:\n{table}  total: score-and-react {:.1}, fuel-only {:.1}", ll.0, ll.1);
    println!(
        "compound on {} stops of wet races: look-ahead {} right, keeping the compound {} right",
        stop.compound.0, stop.compound.1, stop.compound.2
    );
    let fuel_only = ll.0 <= ll.1;
    let shipped = &ShippedPriors::shipped().stop_model;
    let names5 = ["lambda", "phi", "kappa", "delta", "bias"];
    let (theta, se) = if fuel_only {
        (stop.fuel_only_theta, stop.fuel_only_se)
    } else {
        (stop.theta, stop.se)
    };
    let mut kept = Vec::new();
    for i in 0..5 {
        let prior_sd = shipped.sd[i] * FIT_PRIOR_WIDEN;
        // Not identified: held, unused (λ under fuel-only timing), or the posterior hardly
        // narrowed the fit prior. The earlier prior stays
        let identified = se[i] < 0.5 * prior_sd && !HELD.contains(&i) && !(fuel_only && i == 0);
        if identified {
            out["stop_model"]["mean"][names5[i]] = json!(sig(theta[i], 3));
            out["stop_model"]["sd"][i] =
                json!(sig(se[i].max(stop.loro_sd[i]).max(0.02 * theta[i].abs()), 2));
        } else {
            kept.push(names5[i]);
        }
    }
    out["stop_model"]["mean"]["use_fuel_only_timing"] = json!(fuel_only);
    let stop_note = format!(
        "stop_model fitted by maximum posterior on {} lap ends of the racing cars of {} (AI fuel and energy as recorded; the online rivals' fuel inferred as the engine does, their tyres taken as changed at every stop; post-flag stops, pit-lane starts and retired cars left out), on the simulator's own terms (rival_stop_terms), the prior the earlier one widened {FIT_PRIOR_WIDEN}×. Held-out bar, leave one race out: log-likelihood score-and-react {:.1} vs fuel-only logistic {:.1}, so use_fuel_only_timing = {fuel_only}; compound right at {}/{} stops of the wet races by the look-ahead ({} keeping the compound). kappa held at the earlier prior in every fit: the AI stops in waves its fuel and the weather set, so stopping next to a car that just stopped isn't evidence of covering (left free, kappa fits {:.2} ± {:.2}). delta rests on the online race alone, heavy damage (the simulator's flag) flagged there only: the offline AI ran {} laps with it and repaired at {} stops, so its flag says nothing of a person's call. Online scored lap ends with heavy damage: {}/{} stopped, without: {}/{}; delta fits {:.2} ± {:.2}. sd the larger of the posterior's and the leave-one-race-out spread. Kept as before: {:?}",
        stop.held_out.iter().map(|h| h.1).sum::<usize>(),
        names(&races.iter().collect::<Vec<_>>()),
        ll.0,
        ll.1,
        stop.compound.1,
        stop.compound.0,
        stop.compound.2,
        stop.free_theta[2],
        stop.free_se[2],
        stop.offline_damage.0,
        stop.offline_damage.1,
        stop.online_damage[0].0,
        stop.online_damage[0].1,
        stop.online_damage[1].0,
        stop.online_damage[1].1,
        theta[3],
        se[3],
        kept,
    );

    source.push("Fitted by strategy::offline::writes_shipped_priors over D:\\LMUData (index: D:\\LMUData\\stops\\index.md), every race replayed through the derived tables into the laps and stops the feed sends the engine; held-out wrench scenarios never read. Anything not named below as fitted is an earlier hand-seeded value or a guess.".into());
    source.push("Curves are at strategy::priors::KNOTS [0, 0.05, 0.09, 0.125, 0.4, 0.6, 1.0], linear between them; a lap's wetness is the water model's over the lap (rising within LMU's steps), as the engine reads it. pace: log lap-time offset from a dry slick on a dry track. age_slope: log lap time per lap of effective tyre age. wear: log of % per lap of the most-worn tyre at tyre-wear multiplier 1, so wear draws are log-normal.".into());
    source.push(format!(
        "Pace knots: the engine's own lap-time fit (LapPool::fit) over each class's races as Bono Cloud digests, the fit's priors widened (pace sd 0.1; the dry slick on a dry track pinned at 0, defining the offsets) and the load and the tyre-age knots that aren't negative held at their true-fuel measurement (below); a pace knot is taken where its effective knot weight is >= {MIN_KNOT_LAPS} (each fitted lap shared between the two knots around its wetness), its sd the posterior's × {TRANSFER_WIDEN} for other tracks and cars (at least {MIN_PACE_SD}). age_slope knots: the true-fuel measurement (fit_slopes, level and slope linear in the lap's water wetness between knots) where the laps around the knot weigh at least {MIN_KNOT_LAPS} on it and the slope isn't negative (a negative one is the track changing over the stint, not the tyre), sd its se × {TRANSFER_WIDEN} (at least {MIN_AGE_SD}). Wear knots: the curve is drawn for our own car alone, so only our own laps online count (the offline AI's wear is scripted, several times ours at multiplier 1): the median log wear of our most-worn tyre over our clean green laps nearest the knot, from at least {MIN_WEAR_LAPS} laps, sd the larger of the laps' robust spread and the earlier sd; every other wear knot keeps its hand-seeded value."
    ));
    source.extend(class_notes);
    source.push("generic: at each knot any class measured, the classes' mean, sd wide enough for every class and never narrower than before; other knots as before (the LMP2 hand-seeded means, wider).".into());
    source.push(load_note);
    source.push(pit_note.join("; "));
    if !passing_note.is_empty() {
        source.push(passing_note);
    }
    source.push(stop_note);
    out["source"] = json!(source);

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/engineer/strategy/shipped_priors.json"
    );
    std::fs::write(path, format!("{}\n", format_json(&out, 0))).unwrap();
    println!("wrote {path}");
    // The wear draws each knot ships: median, p90 and p99 (%/lap at multiplier 1)
    let mut classes = vec![("generic", &out["generic"])];
    classes.extend(["LMP2", "Hyper", "GT3"].map(|k| (k, &out["classes"][k])));
    for (name, class) in classes {
        for curve in curve_names {
            let w = &class["wear"][curve];
            let knots: Vec<String> = (0..KNOT_COUNT)
                .filter_map(|k| {
                    let (m, sd) = (w["mean"][k].as_f64()?, w["sd"][k].as_f64()?);
                    Some(format!(
                        "{:.2}/{:.2}/{:.2}",
                        m.exp(),
                        (m + Z90 * sd).exp(),
                        (m + Z99 * sd).exp()
                    ))
                })
                .collect();
            println!(
                "wear {name} {curve} median/p90/p99 %/lap by knot: {}",
                knots.join(", ")
            );
        }
    }
}

/// The shipped file's key order; keys not named here follow, alphabetically
const KEY_ORDER: &[&str] = &[
    "source", "generic", "classes", "sims", "LMP2", "Hyper", "GT3", "pace", "age_slope", "wear",
    "dry_slick", "wet", "load", "per_litre", "per_litre_sd", "per_energy_pct", "per_energy_pct_sd",
    "mean", "sd", "pit", "lane_loss_s", "lane_loss_sd_s", "refuel_rate_l_per_s",
    "refuel_rate_sd_l_per_s", "energy_rate_pct_per_s", "tyre_change_s", "tyre_change_sd_s",
    "tyres_after_fuel", "energy_tyre_change_s", "energy_tyre_change_sd_s",
    "energy_tyres_after_fill", "repair_s_per_severity", "warmup", "rho", "g_log_per_c",
    "g_log_per_c_sd", "blanket_c", "default_t_ss_dry_c", "default_t_ss_wet_c", "passing",
    "intercept", "intercept_sd", "per_pace_delta_s", "per_pace_delta_sd", "duel_loss_s",
    "min_blocked_gap_s", "stop_model", "lambda", "phi", "kappa", "delta", "bias",
];

/// JSON as the shipped file has it: its key order, two-space indents, number arrays on one line
fn format_json(v: &Value, indent: usize) -> String {
    let pad = "  ".repeat(indent + 1);
    let end = "  ".repeat(indent);
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(k, _)| {
                (KEY_ORDER.iter().position(|o| o == k).unwrap_or(KEY_ORDER.len()), k.as_str())
            });
            let items: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{pad}{}: {}", json!(k), format_json(v, indent + 1)))
                .collect();
            format!("{{\n{}\n{end}}}", items.join(",\n"))
        }
        Value::Array(items) if items.iter().all(Value::is_number) => {
            let items: Vec<String> = items.iter().map(|v| format_json(v, 0)).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Array(items) => {
            let items: Vec<String> = items
                .iter()
                .map(|v| format!("{pad}{}", format_json(v, indent + 1)))
                .collect();
            format!("[\n{}\n{end}]", items.join(",\n"))
        }
        Value::Number(n) => match n.as_f64() {
            Some(x) if n.is_f64() && x.fract() == 0.0 => format!("{x:.1}"),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

// --------------------------------------------------------------------------- back-test

/// Hidden fuel against the truth on the AI fuel races, and the strategy search's calls at a dry
/// fuel race's, a rain race's, a drying race's and the online race's key laps
#[test]
#[ignore = "reads D:\\LMUData (minutes in release): run by hand"]
fn back_test_recordings() {
    let races = races();
    let mut failures = Vec::new();

    // Hidden fuel: every AI fuel race, rival fuel hidden as online
    for race in races.iter().filter(|r| !r.src.online && !r.uses_energy()) {
        let e = hidden_fuel_errors(race);
        if e.fuel.is_empty() {
            continue;
        }
        let within_2sd = e.z.iter().filter(|z| z.abs() <= 2.0).count() as f64 / e.z.len() as f64;
        let bias = e.fuel.iter().sum::<f64>() / e.fuel.len() as f64;
        println!(
            "hidden fuel {}: {} reads, MAE {:.2} L ({:.1}% of a {:.0} L tank), bias {:+.2} L, within 2 sd {:.0}%; before the first stop MAE {:.2} L, after {:.2} L; burn MAE {:.3} L/lap",
            race.src.name,
            e.fuel.len(),
            mae(&e.fuel),
            100.0 * mae(&e.fuel) / e.tank_l,
            e.tank_l,
            bias,
            100.0 * within_2sd,
            mae(&e.before_stop),
            mae(&e.after_stop),
            mae(&e.burn),
        );
        for line in &e.trace {
            println!("    {line}");
        }
        if race.key == "LMP2" && mae(&e.fuel) > 0.15 * e.tank_l {
            failures.push(format!("{}: hidden fuel MAE {:.1} L", race.src.name, mae(&e.fuel)));
        }
    }

    // Rival stop timing and compound by the shipped stop model, in sample
    let stop = fit_stop_models(races);
    let shipped = &ShippedPriors::shipped().stop_model.mean;
    println!("shipped stop model {shipped:?}");
    println!(
        "compound on {} stops of wet races: look-ahead {} right, keeping the compound {} right",
        stop.compound.0, stop.compound.1, stop.compound.2
    );
    if stop.compound.1 < stop.compound.2 {
        failures.push("the look-ahead picks compounds worse than keeping them".into());
    }

    // The search at key laps
    for (name, kind) in [
        ("stops/02-lmp2-2h-dry", Moment::DryFuel),
        ("stops/03-lmp2-75m-rain-arrives", Moment::ToWet),
        ("stops/04-lmp2-75m-wet-start-dries", Moment::ToDry),
        ("real (online Imola)", Moment::ToWet),
    ] {
        let Some(race) = races.iter().find(|r| r.src.name == name) else {
            continue;
        };
        failures.extend(search_moments(race, kind));
    }
    // Watch-list diagnostics on non-held-out recordings (clamp lift, dry prior mean sensitivity,
    // and wet-scale coupling on drying wet races)
    print_watch_list_diagnostics(&races);
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Logs the agreed Phase 1 back-test watch list on non-held-out recordings:
/// - clamp lift `E[max(0, T)] - max(0, E[T])` at decision laps,
/// - sensitivity to generic dry `age_slope` prior mean (`0.0002`, `0.0003`, `0.0006`),
/// - wet-scale coupling check on drying wet races (`stops/04-lmp2-75m-wet-start-dries`).
fn print_watch_list_diagnostics(races: &[Race]) {
    println!("\n=== Watch-list diagnostics ===");
    for race in races {
        let us = race.r.us;
        let Some(&last) = race.last_lap.get(&us) else {
            continue;
        };
        if last < 8 {
            continue;
        }
        let check_lap = (last / 2).max(6);
        let Ok((_, cal, _)) = root_at(race, us, check_lap) else {
            continue;
        };
        let dry = Compound::from_name("Medium");
        let wet = Compound::from_name("Wet");
        let dry_terms = cal.fitted_lap_terms(&dry);
        let wet_terms = cal.fitted_lap_terms(&wet);
        let mut clamped_slopes = Vec::new();
        for d in 0..DRAWS {
            let s0 = cal.lap_time_s(
                d,
                us,
                &LapConditions {
                    compound: &dry,
                    wetness: 0.0,
                    tyre_age: 0.0,
                    load: 50.0,
                    faster_passed_by: 0.0,
                    slower_passed: 0.0,
                    track_c: 25.0,
                },
            );
            let s10 = cal.lap_time_s(
                d,
                us,
                &LapConditions {
                    compound: &dry,
                    wetness: 0.0,
                    tyre_age: 10.0,
                    load: 50.0,
                    faster_passed_by: 0.0,
                    slower_passed: 0.0,
                    track_c: 25.0,
                },
            );
            clamped_slopes.push((s10 / s0).ln() / 10.0);
        }
        let mean_clamped = clamped_slopes.iter().sum::<f64>() / clamped_slopes.len().max(1) as f64;
        let clamp_lift = mean_clamped - dry_terms.age[0].mean.max(0.0);
        println!(
            "watch {}: L{check_lap} dry_age={:.5}±{:.5} clamp_lift={:+.5} load={:.6}±{:.6} wet_dry_age={:.5} warmup_d0_dry={:.1}C lane_loss={:.1}s",
            race.src.name,
            dry_terms.age[0].mean,
            dry_terms.age[0].sd,
            clamp_lift,
            dry_terms.load.mean,
            dry_terms.load.sd,
            wet_terms.age[0].mean,
            cal.warmup().d0_dry_c,
            cal.pit_costs.lane_loss_s,
        );
    }
    if let Some(race) = races.iter().find(|r| r.src.name == "stops/05-hypercar-90m-dry") {
        let us = race.r.us;
        for prior_mean in [0.0002_f64, 0.0003, 0.0006] {
            let mut priors = ShippedPriors::shipped().clone();
            priors.generic.age_slope.dry_slick.mean = [prior_mean; KNOT_COUNT];
            let mut rng = KeyedRng::new(17, 0, 0, RngPurpose::ParamDraw);
            let cal = race
                .pool(race.end_s(us, 20), None)
                .fit(&race.r.fit, &priors, &mut rng);
            let hard = Compound::from_name("Hard");
            let t = cal.fitted_lap_terms(&hard);
            println!(
                "watch dry_prior_sweep mean={prior_mean:.4} (05-hypercar L20, us={us}): post_age={:.5}±{:.5} load={:.6}",
                t.age[0].mean, t.age[0].sd, t.load.mean
            );
        }
    }
}

/// How many laps after the AI's switch the search's own switch may come (a choice)
const SWITCH_LAPS: i64 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
    /// A dry race's fuel stop: stay out mid-stint, box (dry, same compound) on the in lap
    DryFuel,
    /// The first stop onto Wets: stay out before it on the dry, box for Wets on its in lap
    ToWet,
    /// The first stop off Wets: stay out early on Wets, box for slicks on its in lap
    ToDry,
}

/// The search's leading move at two laps before the car's first stop of the moment's kind (any
/// stop; onto wets; onto slicks), its car the one whose stop came at the race's median lap for
/// it: mid-stint, and the stop's in lap. At the in lap a box is right when the search leads with
/// it, or leads with staying out but plans the same switch within [`SWITCH_LAPS`] laps: the AI's
/// moment to switch isn't the only good one
fn search_moments(race: &Race, kind: Moment) -> Vec<String> {
    let mut failures = Vec::new();
    let fits = |stop: &PitStopRecord| {
        let wet = |c: &Option<Compound>| c.as_ref().map(|c| c.wet);
        match kind {
            Moment::DryFuel => true,
            Moment::ToWet => wet(&stop.compound_after) == Some(true),
            Moment::ToDry => {
                wet(&stop.compound_after) == Some(false) && wet(&stop.compound_before) == Some(true)
            }
        }
    };
    // Ours online; offline, the car whose stop came at the race's median lap for it
    let first_stop = |v: i64| {
        let stops = race.stops.get(&v)?;
        stops.iter().find(|(_, s)| fits(s)).map(|(&lap, _)| lap)
    };
    let us = if race.src.online {
        race.r.us
    } else {
        let mut firsts: Vec<f64> = race
            .cars
            .iter()
            .filter_map(|&v| first_stop(v))
            .map(|l| l as f64)
            .collect();
        let typical = median(&mut firsts).unwrap_or(0.0) as i64;
        let Some(&v) = race.cars.iter().find(|&&v| first_stop(v) == Some(typical)) else {
            return vec![format!("{}: no car stopped at the typical lap", race.src.name)];
        };
        v
    };
    let Some(stop_lap) = first_stop(us) else {
        return vec![format!("{}: our car never stopped", race.src.name)];
    };
    let mid = match kind {
        Moment::DryFuel => stop_lap / 2,
        Moment::ToWet | Moment::ToDry => (stop_lap / 2).max(3),
    };
    for (lap, expect_box) in [(mid - 1, false), (stop_lap - 1, true)] {
        if let Some(t) = race.end_s(us, lap)
            && let Some(w) = race.weather_at(t)
        {
            let row = race.laps.get(&us).and_then(|l| l.get(&lap));
            println!(
                "{} after lap {lap}: rain level {}, wetness step {} (water {:.2}); our lap's wetness {:?}% on {:?}",
                race.src.name,
                w.state.level,
                w.state.step,
                w.state.water,
                row.and_then(|r| r.wetness_avg_pct),
                row.and_then(|r| r.front_compound.as_ref()).map(|c| c.name.clone()),
            );
        }
        let snapshot = match search_at(race, us, lap) {
            Ok(snapshot) => snapshot,
            Err(why) => {
                failures.push(format!("{}: no root at lap {lap}: {why}", race.src.name));
                continue;
            }
        };
        let best = &snapshot.0.plans[0];
        println!(
            "{} us {us} after lap {lap} (stop on lap {stop_lap}): {} races in {:.1} s; best {:?} pos {:.2} p_dry {:.3} follows {:?}",
            race.src.name,
            snapshot.0.races_simulated,
            snapshot.1,
            best.r#move,
            best.expected.pos_mean,
            best.expected.p_dry,
            best.follows.as_ref().map(|f| (f.lap_median, f.compound.name.clone())),
        );
        for plan in &snapshot.0.plans {
            println!(
                "    #{} {:?}: pos {:.2} time {:.1} dry {:.3} lead {:?}",
                plan.rank,
                plan.r#move,
                plan.expected.pos_mean,
                plan.expected.time_s_mean,
                plan.expected.p_dry,
                plan.lead_over_next.map(|l| (l.pos_mean, l.time_s_mean)),
            );
        }
        let right_compound = |c: &Compound| match kind {
            Moment::DryFuel | Moment::ToDry => !c.wet,
            Moment::ToWet => c.wet,
        };
        let ok = match (&best.r#move, expect_box) {
            (Move::StayOut, false) => true,
            (Move::BoxNow(service), true) => match service.tyres.iter().flatten().next() {
                Some(fit) => right_compound(&fit.compound),
                // A kept set: the compound it runs on
                None => race
                    .compound_on(us, lap)
                    .is_some_and(|c| right_compound(&c)),
            },
            (Move::StayOut, true) => best.follows.as_ref().is_some_and(|f| {
                right_compound(&f.compound)
                    && i64::from(f.lap_median) <= stop_lap + SWITCH_LAPS
            }),
            _ => false,
        };
        if ok && expect_box && best.r#move == Move::StayOut {
            println!("    (stays out, switching within {SWITCH_LAPS} laps of the AI)");
        }
        if !ok {
            failures.push(format!(
                "{} after lap {lap}: expected {}, led {:?}",
                race.src.name,
                if expect_box { "a box" } else { "staying out" },
                best.r#move
            ));
        }
        if kind == Moment::DryFuel
            && !expect_box
            && let Some(follows) = &best.follows
            && (i64::from(follows.lap_median) - stop_lap).abs() > 3
        {
            failures.push(format!(
                "{}: next stop expected near lap {stop_lap}, the plan stops on {}",
                race.src.name, follows.lap_median
            ));
        }
    }
    failures
}

/// The search from the root at our line after `lap` (see [`session_at`]): its snapshot after 512
/// races, and the time they took
fn search_at(
    race: &Race,
    us: i64,
    lap: i64,
) -> Result<(super::search::StrategySnapshot, f64), String> {
    let (mut session, t) = session_at(race, us, lap, SearchConfig::default())?;
    let started = std::time::Instant::now();
    while session.races_done() < 512 {
        let before = session.races_done();
        session.run_batch(16);
        if session.races_done() == before {
            break;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    Ok((session.snapshot(WakeEvent::LapFinished, t), elapsed))
}

/// A search from the root at our line after `lap`, and that line's session time: the race as the
/// engine would see it then, `us` ours (our fuel and wear read, rivals' hidden as online), the
/// weather as tracked
fn session_at(
    race: &Race,
    us: i64,
    lap: i64,
    config: SearchConfig,
) -> Result<(SearchSession, f64), String> {
    let (root, cal, t) = root_at(race, us, lap)?;
    Ok((search_from(race, root, cal, t, config)?, t))
}

/// A search from `root`, at session time `t`, under the weather as tracked then
fn search_from(
    race: &Race,
    root: RaceState,
    cal: Arc<FittedCalibration>,
    t: f64,
    config: SearchConfig,
) -> Result<SearchSession, String> {
    let weather = race.weather_at(t).ok_or("no weather")?;
    Ok(SearchSession::new(
        root,
        cal,
        weather.model.clone(),
        weather.forecast.clone(),
        race.compounds(),
        None,
        config,
    ))
}

/// The root at our line after `lap` (see [`session_at`]), the calibration then and the line's
/// session time
fn root_at(
    race: &Race,
    us: i64,
    lap: i64,
) -> Result<(RaceState, Arc<FittedCalibration>, f64), String> {
    let t = race.end_s(us, lap).ok_or("no line time")?;
    let green = race.r.green_s.unwrap_or(0.0);
    let weather = race.weather_at(t).ok_or("no weather")?;
    let cal = Arc::new(race.calibration(Some(t), Some(us), lap as u64));
    for compound in race.compounds() {
        let terms = cal.fitted_lap_terms(&compound);
        println!(
            "    calibration then, {}: pace by step {:?}, laps {:?}",
            compound.name,
            terms.pace.map(|e| sig(e.mean, 3)),
            terms.laps.map(|l| l.round())
        );
    }
    let uses_energy = race.uses_energy();
    let our_burn = (race.burn(us, Some(lap)).or(race.class_burn())).ok_or("no burn")?;
    let median_lap = |v: i64| -> f64 {
        let mut times: Vec<f64> = race.laps[&v]
            .values()
            .filter(|r| r.lap <= lap && clean_pace(r))
            .filter_map(|r| r.time_s)
            .collect();
        median(&mut times).unwrap_or_else(|| race.class_lap_s())
    };
    let mut cars = Vec::new();
    for &v in &race.cars {
        let done = race.laps_by(v, t);
        if done == 0 {
            continue;
        }
        let is_us = v == us;
        let tank = match uses_energy {
            true => 100.0,
            false => race
                .r
                .fit
                .cars
                .iter()
                .find(|c| c.vehicle_id == v)
                .and_then(|c| c.tank_capacity_l)
                .unwrap_or(100.0),
        };
        let life = race.truth(v, done + 1).and_then(|tr| tr.life_start_pct);
        let wear = race.truth(v, done).and_then(|tr| tr.wear_pct).unwrap_or(0.0);
        let compound = race
            .compound_on(v, done)
            .ok_or(format!("car {v}: no compound on lap {done}"))?;
        let tread = is_us.then(|| life.map(|l| l - wear)).flatten();
        cars.push(CarSimState {
            vehicle_id: v,
            is_us,
            tyres: CornerTyre::matched(&compound, race.tyre_age(v, done + 1), tread),
            // A rival's are the seeds' to replace
            fuel: match is_us {
                true => race.load_at_end(v, done).ok_or("no fuel of ours")? - our_burn,
                false => 0.0,
            },
            burn_per_lap: our_burn,
            tank,
            heavy_damage: false,
            damage_residual_s: 0.0,
            repair_s: 0.0,
            pit_requested: false,
            pitted_this_lap: false,
            must_change_off: [None, None, None, None],
            race_time_s: race
                .end_s(v, done)
                .ok_or(format!("car {v}: no line time on lap {done}"))?
                + median_lap(v)
                - green,
            pending_outlap_s: None,
            laps: done as u32 + 1,
        });
    }
    let leader = cars
        .iter()
        .min_by(|a, b| (b.laps.cmp(&a.laps)).then(a.race_time_s.total_cmp(&b.race_time_s)))
        .ok_or("no cars")?;
    let length = match (race.r.clock_ends_s, race.r.max_laps) {
        (Some(clock), _) => RaceLength::Timed {
            time_left_s: clock - (leader.race_time_s + green),
            extra_lap: race.r.extra_lap,
        },
        (None, Some(n)) => RaceLength::Laps { total: n as u32 },
        _ => return Err("no race length".into()),
    };
    let root = RaceState {
        length,
        pit_window: None,
        weather: weather.state.clone(),
        cars,
        inventory: TyreInventory::default(),
        our_fitted_used_pct: [None; 4],
    };
    Ok((root, cal, t))
}

/// What one root's search came to under one stopping rule
struct RootRun {
    races: usize,
    /// Processor time on the search's thread, and wall time (s)
    cpu_s: f64,
    wall_s: f64,
    top: Move,
    clear: bool,
    /// Why it stopped
    how: &'static str,
}

/// The `bono-strategy` thread's search over a real race, before and after the early stop: from
/// our line after each of our laps of `D:\LMUData\v2-5` (a 60-minute Hypercar race at Monza),
/// in batches of 16 races with a snapshot every `PUBLISH_RACES`, as the worker runs it. Before:
/// to 16,384 races, the old `max_races`, with no early stop. After: until a snapshot settles
/// (`worker::settled`) or 4,096 races. Races are seeded by id, so one run per root to 16,384 gives
/// both, the after one as its first races. Roots run on 8 threads at once, each timed on its own
/// thread. In release, a few minutes (the replay about 1.5 of them):
/// `just test --release strategy::offline::strategy_cpu_bench -- --ignored --nocapture`
#[test]
#[ignore = "reads D:\\LMUData\\v2-5 (minutes in release): run by hand"]
fn strategy_cpu_bench() {
    use super::worker::{PUBLISH_RACES, settled};
    use crate::engineer::proactive::ProactiveThresholds;
    use std::time::Instant;

    const OLD_MAX: usize = 16_384;
    const THREADS: usize = 8;
    static SOURCE: Source = Source {
        name: "v2-5",
        path: r"D:\LMUData\v2-5\telemetry.db",
        online: true,
    };
    println!(
        "profile: {}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    let started = Instant::now();
    let race = Race::new(&SOURCE, replay(Path::new(SOURCE.path)).unwrap());
    println!(
        "replayed {} in {:.0} s",
        SOURCE.name,
        started.elapsed().as_secs_f64()
    );
    let us = race.r.us;
    let laps: Vec<i64> = (1..=race.last_lap[&us]).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&lap) = laps.get(i) else {
                        return;
                    };
                    let config = SearchConfig {
                        max_races: OLD_MAX,
                        ..SearchConfig::default()
                    };
                    let (mut session, t) = match session_at(&race, us, lap, config) {
                        Ok(found) => found,
                        Err(why) => {
                            println!("lap {lap}: no root: {why}");
                            continue;
                        }
                    };
                    let (cpu0, wall0) = (thread_cpu_s(), Instant::now());
                    let run = |session: &SearchSession, how| {
                        let snap = session.snapshot(WakeEvent::LapFinished, t);
                        let top = &snap.plans[0];
                        RootRun {
                            races: snap.races_simulated,
                            cpu_s: thread_cpu_s() - cpu0,
                            wall_s: wall0.elapsed().as_secs_f64(),
                            top: top.r#move.clone(),
                            clear: ProactiveThresholds::default()
                                .lead_is_clear(top.lead_over_distinct_call),
                            how,
                        }
                    };
                    let default = SearchConfig::default();
                    let mut after = None;
                    let mut published = 0;
                    while session.races_done() < OLD_MAX {
                        session.run_batch(16);
                        let races = session.races_done();
                        if races < published + PUBLISH_RACES && races < OLD_MAX {
                            continue;
                        }
                        published = races;
                        let snap = session.snapshot(WakeEvent::LapFinished, t);
                        if after.is_none() {
                            if settled(&snap, &default) {
                                after = Some(run(&session, "settled"));
                            } else if races >= default.max_races {
                                after = Some(run(&session, "hit the cap"));
                            }
                        }
                    }
                    let before = run(&session, "hit the cap");
                    // Until the next lap's wake re-rooted it
                    let lap_s = race.end_s(us, lap + 1).map(|end| end - t);
                    let moves = session.moves().len();
                    let after = after.expect("4,096 races are always reached");
                    println!(
                        "lap {lap}: {moves} moves; after {} races ({}) {:.1} s; before {:.1} s",
                        after.races, after.how, after.cpu_s, before.cpu_s
                    );
                    results
                        .lock()
                        .unwrap()
                        .push((lap, moves, lap_s, before, after));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|r| r.0);

    println!(
        "\n| lap | moves | lap s | before races | before CPU s | after races | after CPU s | after stop | top before | top after | clear b/a |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for (lap, moves, lap_s, b, a) in &results {
        println!(
            "| {lap} | {moves} | {} | {} | {:.1} | {} | {:.1} | {} | {:?} | {:?} | {}/{} |",
            lap_s.map_or("-".into(), |s| format!("{s:.0}")),
            b.races,
            b.cpu_s,
            a.races,
            a.cpu_s,
            a.how,
            b.top,
            a.top,
            b.clear,
            a.clear,
        );
    }
    let summary = |name: &str, runs: Vec<(&RootRun, Option<f64>)>| {
        let races: usize = runs.iter().map(|(r, _)| r.races).sum();
        let cpu: f64 = runs.iter().map(|(r, _)| r.cpu_s).sum();
        let wall: f64 = runs.iter().map(|(r, _)| r.wall_s).sum();
        // Cut at the next lap's wake, as in a race: the thread was busy throughout
        let cut: f64 = runs
            .iter()
            .map(|(r, lap_s)| lap_s.map_or(r.cpu_s, |s| r.cpu_s.min(s)))
            .sum();
        let mut ms: Vec<f64> = runs.iter().map(|(r, _)| 1e3 * r.cpu_s).collect();
        ms.sort_by(f64::total_cmp);
        let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
        println!(
            "{name}: {} roots, {races} races ({:.0} a root), {cpu:.1} CPU-s, {wall:.1} wall-s, {cut:.1} CPU-s cut at the next lap; per root CPU ms p50 {:.0} p90 {:.0} max {:.0}; {:.2} CPU ms a race of every move",
            runs.len(),
            races as f64 / runs.len() as f64,
            at(0.5),
            at(0.9),
            at(1.0),
            1e3 * cpu / races as f64,
        );
    };
    summary("before", results.iter().map(|r| (&r.3, r.2)).collect());
    summary("after", results.iter().map(|r| (&r.4, r.2)).collect());
    let moves: usize = results.iter().map(|r| r.1).sum();
    let move_races: usize = results.iter().map(|r| r.1 * r.3.races).sum();
    let cpu: f64 = results.iter().map(|r| r.3.cpu_s).sum();
    println!(
        "{:.3} CPU ms a simulated race of one move (mean {:.1} moves)",
        1e3 * cpu / move_races as f64,
        moves as f64 / results.len() as f64
    );
    let differ: Vec<_> = results
        .iter()
        .filter(|(_, _, _, b, a)| b.top != a.top || b.clear != a.clear)
        .collect();
    let same_top = results.iter().filter(|r| r.3.top == r.4.top).count();
    println!(
        "agreement: top move {same_top}/{n}, top move and clear lead {}/{n}",
        results.len() - differ.len(),
        n = results.len()
    );
    for (lap, _, _, b, a) in differ {
        println!(
            "  lap {lap}: before {:?} clear {}, after {:?} clear {} ({} races, {})",
            b.top, b.clear, a.top, a.clear, a.races, a.how
        );
    }
}

/// Rivals' fuel in two online 30-minute sprints nobody stopped for fuel in, every car on a part
/// load (`D:\LMUData\v2-8` and `v2-9`): from our line after a few of our laps, our mean class
/// position staying out against where we were then, and how many rivals the search expects to
/// stop. In release, a few minutes:
/// `just test --release strategy::offline::sprint_rival_fuel -- --ignored --nocapture`
#[test]
#[ignore = "reads D:\\LMUData\\v2-8 and v2-9 (minutes in release): run by hand"]
fn sprint_rival_fuel() {
    static SOURCES: [Source; 2] = [
        Source {
            name: "v2-8",
            path: r"D:\LMUData\v2-8\telemetry.db",
            online: true,
        },
        Source {
            name: "v2-9",
            path: r"D:\LMUData\v2-9\telemetry.db",
            online: true,
        },
    ];
    for src in &SOURCES {
        let race = Race::new(src, replay(Path::new(src.path)).unwrap());
        let us = race.r.us;
        println!("{}: our last lap {}", src.name, race.last_lap[&us]);
        for lap in [1, 4, 8, 12, 16, 19, 22, 25] {
            let (root, cal, t) = match root_at(&race, us, lap) {
                Ok(found) => found,
                Err(why) => {
                    println!("{} lap {lap}: no root: {why}", src.name);
                    continue;
                }
            };
            let ours = root.cars.iter().find(|car| car.is_us).unwrap();
            let order = |car: &CarSimState| (std::cmp::Reverse(car.laps), car.race_time_s);
            let place = 1 + root.cars.iter().filter(|car| order(car) < order(ours)).count();
            let fuel = cal.rivals.first().map(|rival| rival.fuel.now);
            let mut session = search_from(&race, root, cal, t, SearchConfig::default()).unwrap();
            while session.races_done() < 512 {
                session.run_batch(16);
            }
            let snapshot = session.snapshot(WakeEvent::LapFinished, t);
            let stops: f64 = (snapshot.rivals.iter())
                .filter_map(|rival| Some(rival.next_stop.as_ref()?.share))
                .sum();
            println!(
                "{} lap {lap}: P{place}, {stops:.1} of {} rivals stop; a rival's fuel {fuel:?}",
                src.name,
                snapshot.rivals.len(),
            );
            for plan in snapshot.plans.iter().filter(|p| p.r#move == Move::StayOut) {
                let e = &plan.expected;
                println!(
                    "    #{} staying out: P{:.1} (P{:.0}-P{:.0})",
                    plan.rank, e.pos_mean, e.pos_p10, e.pos_p90
                );
            }
        }
    }
}

/// Our tyres by corner as `lap` starts, from the stops before it ([`Race::corners_changed`]):
/// each corner's compound (the lap's front or rear), its laps since it was changed plus the laps
/// a used tyre fitted then was worth at its corner's dry wear (`used_tyre_laps`), and its tread
/// (the life left as the lap starts). Also each corner's life as its tyre went on, when used, as
/// the fit reads it ([`fitted_life`])
fn corners_at(
    race: &Race,
    cal: &FittedCalibration,
    v: i64,
    lap: i64,
) -> Option<([CornerTyre; 4], [Option<f64>; 4])> {
    let laps = race.laps.get(&v)?;
    let row = laps.get(&lap)?;
    let front = row.front_compound.as_ref()?;
    let rear = row.rear_compound.as_ref().unwrap_or(front);
    let changes: Vec<(i64, [bool; 4])> = (race.stops.get(&v).into_iter())
        .flat_map(BTreeMap::values)
        .filter(|stop| stop.lap < lap)
        .map(|stop| (stop.lap, race.corners_changed(stop)))
        .collect();
    let life = |lap: i64, c: usize| laps.get(&lap).and_then(|row| row.wheel_life_start_pct[c]);
    let mut fitted_used = [None; 4];
    let tyres = std::array::from_fn(|c| {
        let compound = if c < 2 { front } else { rear };
        let last = (changes.iter().rev())
            .find(|(_, changed)| changed[c])
            .map(|(lap, _)| *lap);
        let since = (lap - 1 - last.unwrap_or(0)).max(0) as f64;
        let fitted = match last {
            Some(stop_lap) => fitted_life(life(stop_lap + 1, c), life(stop_lap + 2, c)),
            None => life(1, c),
        };
        fitted_used[c] = fitted.filter(|l| *l < NEW_TYRE_LIFE_PCT);
        let used = fitted_used[c].map_or(0.0, |l| cal.used_tyre_laps(compound, l, c));
        CornerTyre {
            compound: compound.clone(),
            laps: since + used,
            tread_pct: life(lap, c),
            flat: false,
            detached: false,
            warmup_deficit_c: 0.0,
        }
    });
    Some((tyres, fitted_used))
}

/// A move as a line of the report
fn move_text(m: &Move) -> String {
    let service = |s: &PitServiceChoice| format!("{}, fuel {:?}", s.tyres_text(), s.fuel);
    match m {
        Move::StayOut => "stay out".into(),
        Move::BoxNow(s) => format!("box now: {}", service(s)),
        Move::BoxOpposite {
            target_vehicle_id,
            service: s,
        } => format!("box opposite car {target_vehicle_id}: {}", service(s)),
        Move::Mirror {
            target_vehicle_id,
            service: s,
        } => format!("mirror car {target_vehicle_id}: {}", service(s)),
    }
}

/// Mixed tyre stops against real races (`ENGINEER_V2_MIXED_TYRES.md`, Validation 3 to 5 and 7),
/// an evaluation only: nothing is tuned against it. On `D:\LMUData\v2-5` (Monza, Hypercar: our
/// stop with in lap 21, stationary in lap 22 as the box comes after the line, fitted 2 new Hard
/// fronts and 2 used Medium rears): the corner model, our lap times by stint against the fit, and
/// the root before that stop as it stood (2 new dry tyres left, the used Mediums it fitted in the
/// garage), its moves ranked with their chances of running dry and out of tyres, and the time to
/// generate them. On
/// `stops/02-lmp2-2h-dry`: the corner model, and the engine's tyre time against its 2- and
/// 4-tyre stops, reported only: there the tyres changed go with the fill (which stop of the car
/// it is, how much it added), so the stops can't tell a fixed tyre time from an error in the
/// fill's. In release, about 15 minutes:
/// `just test --release strategy::offline::mixed_tyres_on_v2_5 -- --ignored --nocapture`
#[test]
#[ignore = "reads D:\\LMUData\\v2-5 (minutes in release): run by hand"]
fn mixed_tyres_on_v2_5() {
    use std::time::Instant;

    /// The stop that fitted the used rears: its in lap
    const STOP_LAP: i64 = 21;
    static V2_5: Source = Source {
        name: "v2-5",
        path: r"D:\LMUData\v2-5\telemetry.db",
        online: true,
    };
    let print_corners = |name: &str, v: i64, cal: &FittedCalibration| {
        let corners = cal.corners();
        println!(
            "{name} car {v}: FL FR RL RR pace weight {:?}, wear ratio {:?}",
            corners.weight.map(|w| sig(w, 3)),
            corners.wear_ratio.map(|r| sig(r, 3)),
        );
    };
    let mut failures = Vec::new();
    let race = Race::new(&V2_5, replay(Path::new(V2_5.path)).unwrap());
    let us = race.r.us;
    let cal = race.calibration(None, Some(us), 0);
    print_corners(V2_5.name, us, &cal);

    for (lap, stop) in race.stops.get(&us).into_iter().flatten() {
        println!(
            "our stop, in lap {lap}: corners changed {:?}, {:?} to {:?}, stationary {:?} s",
            race.corners_changed(stop),
            stop.compound_before.as_ref().map(|c| &c.name),
            stop.compound_after.as_ref().map(|c| &c.name),
            stop.stationary_s
        );
    }

    // Our clear-road lap times against the fit, by stint (from the last stop that changed a
    // corner): matched when every lap's four are one compound and none went on used. Traffic is
    // left in, alike for every stint
    let mut stints: BTreeMap<i64, (bool, String, Vec<f64>)> = BTreeMap::new();
    for row in race.laps[&us].values() {
        if !clean_pace(row) || row.lap <= 1 {
            continue;
        }
        let load = match race.uses_energy() {
            true => row.energy_start_pct,
            false => race.truth(us, row.lap).and_then(|t| t.fuel_start_l),
        };
        let (Some(time), Some(wetness), Some(track_c), Some(load), Some((tyres, used))) = (
            row.time_s,
            row.wetness_avg_pct,
            row.track_temp_c,
            load,
            corners_at(&race, &cal, us, row.lap),
        ) else {
            continue;
        };
        let set = SetConditions {
            tyres: &tyres,
            wetness: (wetness / 100.0).clamp(0.0, 1.0),
            load,
            faster_passed_by: if row.faster_passed_by > 0 {
                f64::from(row.faster_passed_by)
            } else if row.lapped_by_faster_class == Some(true) {
                1.0
            } else {
                0.0
            },
            slower_passed: f64::from(row.slower_passed),
            track_c,
        };
        let model = cal.set_lap_time_s(MEAN_DRAW, us, &set);
        let stint = (race.stops.get(&us).into_iter())
            .flat_map(BTreeMap::values)
            .filter(|stop| stop.lap < row.lap && race.changed_tyres(stop))
            .map(|stop| stop.lap)
            .max()
            .unwrap_or(0);
        let mixed = tyres
            .iter()
            .any(|t| t.compound.name != tyres[0].compound.name)
            || used.iter().any(Option::is_some);
        let entry = stints.entry(stint).or_insert_with(|| {
            let corners: Vec<String> = (tyres.iter().zip(&used))
                .map(|(t, used)| match used {
                    Some(life) => format!("{} used {life:.0}%", t.compound.name),
                    None => t.compound.name.clone(),
                })
                .collect();
            (false, corners.join(" / "), Vec::new())
        });
        entry.0 |= mixed;
        entry.2.push(100.0 * (time / model - 1.0));
    }
    let rms = |r: &[f64]| (r.iter().map(|r| r * r).sum::<f64>() / r.len().max(1) as f64).sqrt();
    println!("our lap times against the fit (%), by stint, FL / FR / RL / RR:");
    for (stint, (mixed, corners, residuals)) in &stints {
        println!(
            "  from lap {}: {} ({corners}), {} laps, mean {:+.2}, RMS {:.2}",
            stint + 1,
            if *mixed { "mixed" } else { "matched" },
            residuals.len(),
            residuals.iter().sum::<f64>() / residuals.len().max(1) as f64,
            rms(residuals),
        );
    }
    let matched: Vec<f64> = (stints.values().filter(|s| !s.0))
        .flat_map(|s| s.2.iter().copied())
        .collect();
    let matched_rms = rms(&matched);
    println!(
        "  matched stints: {} laps, RMS {matched_rms:.2}",
        matched.len()
    );
    if matched.is_empty() {
        failures.push("no matched stint to compare the mixed ones with".to_string());
    }
    for (stint, (_, corners, residuals)) in stints.iter().filter(|s| s.1.0) {
        if rms(residuals) > matched_rms {
            failures.push(format!(
                "the mixed stint from lap {} ({corners}): RMS {:.2}% over the matched {matched_rms:.2}%",
                stint + 1,
                rms(residuals)
            ));
        }
    }

    // The root that boxes at the end of the stop's in lap, at our line before it: 2 new dry tyres
    // left, and in the garage the used Mediums it fitted (RL 88%, RR 89%)
    let (mut root, cal, t) = root_at(&race, us, STOP_LAP - 1).unwrap();
    let medium = (race.compounds().into_iter())
        .find(|k| k.name.eq_ignore_ascii_case("medium"))
        .expect("v2-5 ran Mediums");
    let (tyres, fitted_used) = corners_at(&race, &cal, us, STOP_LAP).unwrap();
    println!("the root after lap {}: {tyres:?}", STOP_LAP - 1);
    let car = root.cars.iter_mut().find(|car| car.is_us).unwrap();
    car.tyres = tyres;
    root.our_fitted_used_pct = fitted_used;
    let used = |tread: f64| {
        vec![TyreFit {
            compound: medium.clone(),
            used_tread_pct: Some(tread),
        }]
    };
    root.inventory = TyreInventory {
        new_dry_left: Some(2),
        used: [Vec::new(), Vec::new(), used(88.0), used(89.0)],
        per_corner: true,
        one_compound: false,
    };
    let config = SearchConfig::default();
    let mut session = search_from(&race, root, cal, t, config.clone()).unwrap();
    let started = Instant::now();
    let moves = session.generate_root_moves();
    let screen_ms = 1e3 * started.elapsed().as_secs_f64();
    while session.races_done() < config.max_races {
        let before = session.races_done();
        session.run_batch(16);
        if session.races_done() == before {
            break;
        }
    }
    println!(
        "{} root moves, generated in {screen_ms:.1} ms; ranked over {} races:",
        moves.len(),
        session.races_done()
    );
    for (rank, (m, e)) in session.ranked().iter().enumerate() {
        println!(
            "  {}. {}: place {:.2}, {:.1} s, ran dry {:.1}%, out of tyres {:.1}%",
            rank + 1,
            move_text(m),
            e.pos_mean,
            e.time_s_mean,
            100.0 * e.p_dry,
            100.0 * e.p_out_of_tyres,
        );
    }
    let new_dry = |s: &PitServiceChoice| {
        (s.tyres.iter().flatten())
            .filter(|fit| fit.used_tread_pct.is_none() && !fit.compound.wet)
            .count()
    };
    let fits_two = moves.iter().any(|m| match m {
        Move::StayOut => false,
        Move::BoxNow(s)
        | Move::BoxOpposite { service: s, .. }
        | Move::Mirror { service: s, .. } => new_dry(s) == 2,
    });
    if !fits_two {
        failures.push("no root move fits exactly the 2 new tyres left".to_string());
    }
    if !cfg!(debug_assertions) && screen_ms > 20.0 {
        failures.push(format!("the root moves took {screen_ms:.1} ms, over 20 ms"));
    }

    // The tyre time against the dry race's stops by tyres changed, as the engine costs a stop
    let src = (SOURCES.iter())
        .find(|src| src.name == "stops/02-lmp2-2h-dry")
        .unwrap();
    let dry = Race::new(src, replay(Path::new(src.path)).unwrap());
    let most_laps = *(dry.cars.iter()).max_by_key(|v| dry.last_lap[v]).unwrap();
    print_corners(
        src.name,
        most_laps,
        &dry.calibration(None, Some(most_laps), 0),
    );
    let costs = dry.pool(None, None).estimate_pit_costs(
        &dry.r.fit.track,
        &dry.class,
        dry.uses_energy(),
        None,
        ShippedPriors::shipped(),
    );
    // By tyres changed: each stop's error, fuel added, which stop of the car's it is, and its own
    // four-tyre time (its time beyond the fill, scaled to four tyres)
    let mut errors: BTreeMap<u8, Vec<(f64, f64, usize, f64)>> = BTreeMap::new();
    for stop in dry.stops.values().flat_map(BTreeMap::values) {
        let (Some(stationary_s), Some(&added)) = (
            stop.stationary_s.filter(|s| *s > 0.0),
            dry.r.stop_fuel_l.get(&(stop.vehicle_id, stop.lap)),
        ) else {
            continue;
        };
        if stop.repaired == Some(true) {
            continue;
        }
        let work = StopWork {
            at: (src.name, stop.vehicle_id, stop.lap),
            stationary_s,
            added,
            wheels: dry.wheels_changed(stop),
        };
        let model = work.model_s(
            costs.refuel_rate_l_per_s,
            costs.tyre_change_s,
            costs.tyres_after_fuel,
        );
        let nth = dry.stops[&stop.vehicle_id]
            .keys()
            .position(|&lap| lap == stop.lap)
            .map_or(0, |i| i + 1);
        let own_s = (stationary_s - added / costs.refuel_rate_l_per_s) * 4.0
            / f64::from(work.wheels.max(1));
        errors
            .entry(work.wheels)
            .or_default()
            .push((stationary_s - model, added, nth, own_s));
    }
    println!(
        "{}: four tyres {:.2} s ({}), refuel {:.3} L/s",
        src.name,
        costs.tyre_change_s,
        if costs.tyres_after_fuel {
            "after the fill"
        } else {
            "during it"
        },
        costs.refuel_rate_l_per_s
    );
    for (wheels, stops) in &errors {
        let n = stops.len() as f64;
        let error: Vec<f64> = stops.iter().map(|s| s.0).collect();
        let mut nth: Vec<usize> = stops.iter().map(|s| s.2).collect();
        nth.sort_unstable();
        nth.dedup();
        let mut own: Vec<f64> = stops.iter().map(|s| s.3).collect();
        println!(
            "  {wheels} tyres: {} stops (the car's stop {nth:?}), {:.1} L added on average; \
             mean absolute error {:.2} s, mean {:+.2} s; own four-tyre time median {:.2} s",
            stops.len(),
            stops.iter().map(|s| s.1).sum::<f64>() / n,
            mae(&error),
            error.iter().sum::<f64>() / n,
            median(&mut own).unwrap_or(f64::NAN),
        );
    }
    if !errors.contains_key(&2) || !errors.contains_key(&4) {
        failures.push("no 2- or no 4-tyre stops to compare".to_string());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Processor time the calling thread has used (s), user and kernel; NaN off Windows
fn thread_cpu_s() -> f64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentThread, GetThreadTimes},
        };
        let zero = || FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero(), zero(), zero(), zero());
        // SAFETY: the pseudo handle is the calling thread's, and each pointer a live FILETIME
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        assert!(ok != 0, "{}", std::io::Error::last_os_error());
        // In 100 ns units
        let s = |t: FILETIME| {
            (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) as f64 * 1e-7
        };
        s(kernel) + s(user)
    }
    #[cfg(not(windows))]
    f64::NAN
}

#[test]
fn offline_age_knot_guard_rejects_near_zero_knots() {
    assert!(!accept_age_knot(
        Estimate {
            mean: 5e-5,
            sd: 1e-5,
        },
        0.0012
    ));
    assert!(!accept_age_knot(
        Estimate {
            mean: -1e-4,
            sd: 1e-5,
        },
        0.0012
    ));
    assert!(accept_age_knot(
        Estimate {
            mean: 3e-4,
            sd: 1e-4,
        },
        0.0012
    ));
    assert!(!accept_age_knot(
        Estimate {
            mean: 3e-4,
            sd: 5e-4,
        },
        0.0012
    ));
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct BenchmarkReport {
    label: String,
    races: Vec<RaceBench>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RaceBench {
    name: String,
    track: String,
    class: String,
    uses_energy: bool,
    tire_warmers: Option<bool>,
    player_stops: Vec<i64>,
    laps: Vec<LapBench>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct LapBench {
    lap: i64,
    tag: String,
    load_mean: f64,
    load_sd: f64,
    dry_age_mean: f64,
    dry_age_sd: f64,
    lane_loss_s: f64,
    warmup_4tyre_s: f64,
    lap_noise_sd_s: f64,
    races_simulated: u32,
    elapsed_s: f64,
    top_moves: Vec<MoveBench>,
    custom_deltas: Vec<CustomDeltaBench>,
    actual_corners_changed: Option<[bool; 4]>,
    actual_compound_after: Option<String>,
    actual_post_stop_3lap_delta_s: Option<f64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct MoveBench {
    rank: usize,
    move_text: String,
    pos_mean: f64,
    time_s_mean: f64,
    p_dry: f64,
    lead_time_s: Option<f64>,
    follows_lap_median: Option<u32>,
    follows_compound: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CustomDeltaBench {
    label: String,
    /// Positive = candidate faster than Keep; negative = candidate slower than Keep
    time_gain_s: f64,
    /// Positive = candidate finishes ahead of Keep (lower pos number)
    pos_gain: f64,
}

fn decision_laps(player_stops: &[i64], max_lap: i64) -> Vec<(i64, &'static str)> {
    let cap = max_lap - 1;
    if cap < 4 {
        return Vec::new();
    }
    let priority = |tag: &str| -> u8 {
        match tag {
            "stop_in_lap" => 4,
            "pre_stop" => 3,
            "mid_stint1" => 2,
            "early_mid" => 1,
            _ => 0,
        }
    };
    let mut picked: BTreeMap<i64, &'static str> = BTreeMap::new();
    let mut add = |lap: i64, tag: &'static str| {
        if lap < 4 || lap > cap {
            return;
        }
        picked
            .entry(lap)
            .and_modify(|cur| {
                if priority(tag) > priority(cur) {
                    *cur = tag;
                }
            })
            .or_insert(tag);
    };
    if let Some(&first_stop) = player_stops.first() {
        let mid = (first_stop / 2).max(4);
        if mid < first_stop - 1 {
            add(mid, "mid_stint1");
        }
        for &s in player_stops {
            add(s - 2, "pre_stop");
            add(s - 1, "stop_in_lap");
        }
    } else {
        add((max_lap / 3).max(4), "early_mid");
        add((max_lap * 2 / 3).max(4), "late_mid");
    }
    picked.into_iter().collect()
}

fn format_benchmark_comparison(old: &BenchmarkReport, new: &BenchmarkReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Strategy Benchmark Comparison: `{}` vs `{}`\n", old.label, new.label);
    let old_races: BTreeMap<&str, &RaceBench> =
        old.races.iter().map(|r| (r.name.as_str(), r)).collect();
    let mut total_laps = 0usize;
    let mut total_flips = 0usize;
    let mut old_races_sim = 0u64;
    let mut old_elapsed = 0.0f64;
    let mut new_races_sim = 0u64;
    let mut new_elapsed = 0.0f64;
    let mut flips = Vec::new();

    for nr in &new.races {
        let or = old_races.get(nr.name.as_str()).copied();
        let _ = writeln!(
            out,
            "## {} — {} ({}, energy={}, warmers={:?}, stops={:?})\n",
            nr.name, nr.track, nr.class, nr.uses_energy, nr.tire_warmers, nr.player_stops
        );
        let _ = writeln!(
            out,
            "| Lap | Tag | Old Top Move | New Top Move | Flip | Old age / load / lane | New age / load / lane / warmup4 | Custom Plans (Old → New, gain vs Keep) | Actual Stop |"
        );
        let _ = writeln!(out, "|---:|---|---|---|---|---|---|---|---|");
        for nl in &nr.laps {
            total_laps += 1;
            new_races_sim += u64::from(nl.races_simulated);
            new_elapsed += nl.elapsed_s;
            let ol = or.and_then(|r| r.laps.iter().find(|l| l.lap == nl.lap));
            if let Some(ol) = ol {
                old_races_sim += u64::from(ol.races_simulated);
                old_elapsed += ol.elapsed_s;
            }
            let old_top = ol
                .and_then(|l| l.top_moves.first())
                .map_or("-", |m| m.move_text.as_str());
            let new_top = nl
                .top_moves
                .first()
                .map_or("-", |m| m.move_text.as_str());
            let flipped = ol.is_some() && old_top != new_top;
            if flipped {
                total_flips += 1;
                flips.push(format!(
                    "- **{} L{} ({})**: `{}` → `{}`",
                    nr.name, nl.lap, nl.tag, old_top, new_top
                ));
            }
            let old_cal = ol.map_or_else(
                || "-".into(),
                |l| format!("{:.5} / {:.5} / {:.1}s", l.dry_age_mean, l.load_mean, l.lane_loss_s),
            );
            let new_cal = format!(
                "{:.5} / {:.5} / {:.1}s / {:.1}s",
                nl.dry_age_mean, nl.load_mean, nl.lane_loss_s, nl.warmup_4tyre_s
            );
            let mut deltas = Vec::new();
            for nd in &nl.custom_deltas {
                let od = ol.and_then(|l| l.custom_deltas.iter().find(|d| d.label == nd.label));
                match od {
                    Some(od) => deltas.push(format!(
                        "{}: {:+.1}s → {:+.1}s",
                        nd.label, od.time_gain_s, nd.time_gain_s
                    )),
                    None => deltas.push(format!("{}: {:+.1}s", nd.label, nd.time_gain_s)),
                }
            }
            let deltas_str = if deltas.is_empty() {
                "-".into()
            } else {
                deltas.join("; ")
            };
            let actual = match (
                nl.actual_corners_changed,
                nl.actual_compound_after.as_deref(),
                nl.actual_post_stop_3lap_delta_s,
            ) {
                (Some(c), comp, d3) => {
                    let names = ["FL", "FR", "RL", "RR"];
                    let ch: Vec<&str> = (0..4).filter(|&i| c[i]).map(|i| names[i]).collect();
                    let ty = if ch.is_empty() {
                        "Keep".into()
                    } else {
                        ch.join("+")
                    };
                    format!(
                        "{ty} {}{}",
                        comp.unwrap_or(""),
                        d3.map_or(String::new(), |d| format!(" (3-lap {:+.1}s)", d))
                    )
                }
                _ => "-".into(),
            };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                nl.lap,
                nl.tag,
                old_top,
                new_top,
                if flipped { "**FLIP**" } else { "" },
                old_cal,
                new_cal,
                deltas_str,
                actual
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "## Summary\n");
    let _ = writeln!(out, "- Races compared: {}", new.races.len());
    let _ = writeln!(out, "- Decision laps compared: {total_laps}");
    let _ = writeln!(out, "- Top-move flips: {total_flips}");
    if old_elapsed > 0.0 && new_elapsed > 0.0 {
        let _ = writeln!(
            out,
            "- Search throughput: old {:.0} races/s ({old_races_sim} in {old_elapsed:.1}s) vs new {:.0} races/s ({new_races_sim} in {new_elapsed:.1}s)",
            old_races_sim as f64 / old_elapsed,
            new_races_sim as f64 / new_elapsed,
        );
    }
    if !flips.is_empty() {
        let _ = writeln!(out, "\n### Decision Flips\n");
        for line in flips {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

fn discover_benchmark_recordings() -> Vec<(String, std::path::PathBuf)> {
    let mut found = Vec::new();
    // 1) D:\LMUData\V2-1..v2-10 (strictly never touching heldout)
    if let Ok(entries) = std::fs::read_dir(r"D:\LMUData") {
        let mut v2_dirs: Vec<(u32, String, std::path::PathBuf)> = Vec::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            if lower.contains("heldout") {
                continue;
            }
            if let Some(num_str) = lower.strip_prefix("v2-")
                && let Ok(num) = num_str.parse::<u32>()
            {
                let db = e.path().join("telemetry.db");
                if db.is_file() {
                    v2_dirs.push((num, name, db));
                }
            }
        }
        v2_dirs.sort_by_key(|(num, _, _)| *num);
        for (_, name, db) in v2_dirs {
            found.push((name, db));
        }
    }
    // 2) Today's 2026-12-19 finalized recordings under %LOCALAPPDATA%\bono\recordings\lmu
    let include_live = std::env::var("BONO_BENCH_INCLUDE_LIVE").is_ok_and(|v| v == "1");
    let rec_root = std::path::PathBuf::from(r"C:\Users\Alex\AppData\Local\bono\recordings\lmu");
    if let Ok(entries) = std::fs::read_dir(&rec_root) {
        let mut today: Vec<(String, std::path::PathBuf)> = Vec::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("20261219") || !name.ends_with(".db") {
                continue;
            }
            if !include_live && name.ends_with(".live.db") {
                continue;
            }
            let path = e.path();
            if path.is_file() {
                let stem = name.trim_end_matches(".db").to_owned();
                today.push((format!("today/{stem}"), path));
            }
        }
        today.sort_by(|a, b| a.0.cmp(&b.0));
        found.extend(today);
    }
    found
}

fn unpack_if_bonovfs(path: &Path) -> Result<Option<tempfile::NamedTempFile>, String> {
    use std::io::{Read, Write};
    let mut f = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
    let mut magic = [0u8; 8];
    if f.read_exact(&mut magic).is_err() || &magic != b"BONOVFS1" {
        return Ok(None);
    }
    let started = std::time::Instant::now();
    let st = bono_vfs::storage::FileStorage(
        std::fs::File::open(path).map_err(|e| format!("reopen: {e}"))?,
    );
    let container = bono_vfs::container::Container::open(
        &st,
        Box::new(bono_vfs::oslock::OsLock::new(path)),
        bono_vfs::container::Options::default(),
    )
    .map_err(|e| format!("bono-vfs open: {e}"))?;
    let total = container
        .size(&st)
        .map_err(|e| format!("bono-vfs size: {e}"))?;
    let mut tmp = tempfile::Builder::new()
        .prefix("bono-bench-")
        .suffix(".db")
        .tempfile()
        .map_err(|e| format!("tempfile: {e}"))?;
    const CHUNK: usize = 4 * 1024 * 1024;
    let mut buf = vec![std::mem::MaybeUninit::<u8>::uninit(); CHUNK];
    let mut off = 0u64;
    while off < total {
        let want = (total - off).min(CHUNK as u64) as usize;
        let (bytes, ok) = container
            .read(&st, off, &mut buf[..want])
            .map_err(|e| format!("bono-vfs read at {off}: {e}"))?;
        if !ok || bytes.is_empty() {
            return Err(format!("short bono-vfs read at {off}/{total}"));
        }
        tmp.write_all(bytes).map_err(|e| format!("write: {e}"))?;
        off += bytes.len() as u64;
    }
    tmp.flush().map_err(|e| format!("flush: {e}"))?;
    println!(
        "  unpacked BONOVFS1 {} -> {:.1} MB plain SQLite in {:.2}s",
        path.display(),
        total as f64 / (1024.0 * 1024.0),
        started.elapsed().as_secs_f64()
    );
    Ok(Some(tmp))
}

fn post_stop_3lap_delta(race: &Race, us: i64, stop_lap: i64) -> Option<f64> {
    let laps = race.laps.get(&us)?;
    let mut pre: Vec<f64> = ((stop_lap - 5).max(2)..stop_lap)
        .filter_map(|l| laps.get(&l))
        .filter(|r| clean_pace(r))
        .filter_map(|r| r.time_s)
        .collect();
    let ref_s = median(&mut pre)?;
    let mut sum = 0.0;
    let mut n = 0;
    for l in (stop_lap + 2)..=(stop_lap + 4) {
        if let Some(r) = laps.get(&l)
            && clean_pace(r)
            && let Some(t) = r.time_s
        {
            sum += t - ref_s;
            n += 1;
        }
    }
    (n >= 2).then_some(sum)
}

/// Runs the strategy benchmark across `D:\LMUData\V2-1..v2-10` and today's `20261219*.db` races,
/// writing structured JSON to `BONO_BENCH_OUT` (default `benchmarks/new.json`).
/// Set `BONO_BENCH_COMPARE_ONLY=1` with `BONO_BENCH_OLD` & `BONO_BENCH_NEW` to render
/// `benchmarks/comparison-old-vs-new.md` without re-running replays.
#[test]
#[ignore = "reads D:\\LMUData\\v2-* and today's recordings (minutes in release): run by hand"]
fn benchmark_v2_and_today() {
    if std::env::var("BONO_BENCH_COMPARE_ONLY").is_ok_and(|v| v == "1") {
        let old_path =
            std::env::var("BONO_BENCH_OLD").unwrap_or_else(|_| "benchmarks/old.json".into());
        let new_path =
            std::env::var("BONO_BENCH_NEW").unwrap_or_else(|_| "benchmarks/new.json".into());
        let md_path = std::env::var("BONO_BENCH_MD")
            .unwrap_or_else(|_| "benchmarks/comparison-old-vs-new.md".into());
        let old: BenchmarkReport =
            serde_json::from_str(&std::fs::read_to_string(&old_path).expect("read old.json"))
                .expect("parse old.json");
        let new: BenchmarkReport =
            serde_json::from_str(&std::fs::read_to_string(&new_path).expect("read new.json"))
                .expect("parse new.json");
        let md = format_benchmark_comparison(&old, &new);
        if let Some(p) = Path::new(&md_path).parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(&md_path, &md).expect("write comparison md");
        println!("Wrote {md_path} ({} bytes)", md.len());
        return;
    }

    let out_path = std::env::var("BONO_BENCH_OUT").unwrap_or_else(|_| "benchmarks/new.json".into());
    let label = std::env::var("BONO_BENCH_LABEL").unwrap_or_else(|_| "new".into());
    let filter = std::env::var("BONO_BENCH_FILTER").ok();
    let recordings: Vec<_> = discover_benchmark_recordings()
        .into_iter()
        .filter(|(name, _)| filter.as_ref().is_none_or(|f| name.contains(f.as_str())))
        .collect();
    println!("Discovered {} benchmark recordings:", recordings.len());
    for (name, path) in &recordings {
        println!("  - {name}: {}", path.display());
    }

    let workers = std::env::var("BONO_BENCH_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(4)
        .min(recordings.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<(usize, RaceBench)>> = std::sync::Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((name, path)) = recordings.get(idx) else {
                    break;
                };
                let name = name.clone();
                let path = path.clone();
        let unpacked = match unpack_if_bonovfs(&path) {
            Ok(u) => u,
            Err(e) => {
                println!("SKIP {name}: unpack failed: {e}");
                continue;
            }
        };
        let replay_path = unpacked.as_ref().map_or(path.as_path(), |t| t.path());
        let replay_t0 = std::time::Instant::now();
        let replayed = match replay(replay_path) {
            Ok(r) => {
                println!(
                    "  replayed {name} in {:.1}s",
                    replay_t0.elapsed().as_secs_f64()
                );
                r
            }
            Err(e) => {
                println!("SKIP {name}: replay failed: {e:#}");
                continue;
            }
        };
        drop(unpacked);
        let src: &'static Source = Box::leak(Box::new(Source {
            name: Box::leak(name.clone().into_boxed_str()),
            path: Box::leak(path.to_string_lossy().into_owned().into_boxed_str()),
            online: true,
        }));
        let race = Race::new(src, replayed);
        let us = race.r.us;
        let max_lap = race.last_lap.get(&us).copied().unwrap_or(0);
        if max_lap < 6 {
            println!("SKIP {name}: only {max_lap} completed player laps (< 6)");
            continue;
        }
        let player_stops: Vec<i64> = race
            .stops
            .get(&us)
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        let dlaps = decision_laps(&player_stops, max_lap);
        println!(
            "RUN {name}: {} ({}, energy={}, warmers={:?}, max_lap={max_lap}, stops={player_stops:?}, decision_laps={dlaps:?})",
            race.r.fit.track,
            race.class,
            race.uses_energy(),
            race.r.fit.tire_warmers
        );
        let mut race_bench = RaceBench {
            name: name.clone(),
            track: race.r.fit.track.clone(),
            class: race.class.clone(),
            uses_energy: race.uses_energy(),
            tire_warmers: race.r.fit.tire_warmers,
            player_stops: player_stops.clone(),
            laps: Vec::new(),
        };

        for (lap, tag) in dlaps {
            let (mut root, cal, t) = match root_at(&race, us, lap) {
                Ok(v) => v,
                Err(why) => {
                    println!("  SKIP {name} L{lap}: {why}");
                    continue;
                }
            };
            // LMU pit menu allows per-corner tyre changes (e.g. FL+RL, FL+FR)
            root.inventory.per_corner = true;
            let mut session =
                match search_from(&race, root, cal.clone(), t, SearchConfig::default()) {
                    Ok(s) => s,
                    Err(why) => {
                        println!("  SKIP {name} L{lap} search: {why}");
                        continue;
                    }
                };
            let started = std::time::Instant::now();
            while session.races_done() < 512 {
                let before = session.races_done();
                session.run_batch(16);
                if session.races_done() == before {
                    break;
                }
            }
            let elapsed_s = started.elapsed().as_secs_f64();
            let snap = session.snapshot(WakeEvent::LapFinished, t);

            let dry_comp = race
                .compound_on(us, lap)
                .filter(|c| !c.wet)
                .unwrap_or_else(|| Compound::from_name("Hard"));
            let terms = cal.fitted_lap_terms(&dry_comp);
            let ref_lap_s = cal.lap_time_s(
                MEAN_DRAW,
                us,
                &LapConditions {
                    compound: &dry_comp,
                    wetness: 0.0,
                    tyre_age: 1.0,
                    load: 50.0,
                    faster_passed_by: 0.0,
                    slower_passed: 0.0,
                    track_c: race.r.fit.track_temp_c.unwrap_or(25.0),
                },
            );
            let d0 = cal.fitted_deficit_c(&dry_comp);
            let warmup_4tyre_s =
                cal.warmup_stint_s(MEAN_DRAW, &[d0; 4], 10, &[0.25; 4], ref_lap_s);
            if std::env::var("BONO_BENCH_DEBUG").is_ok_and(|v| v == "1")
                && (tag == "stop_in_lap" || tag == "late_mid")
            {
                println!("=== DEBUG {name} L{lap} ===");
                if let Some(plaps) = race.laps.get(&us) {
                    for l in 1..=(lap + 5) {
                        if let Some(r) = plaps.get(&l) {
                            println!(
                                "  lap {:2}: t={:?} wet={:?} pit={} green={} clean={} held={} sc_close={} slow_p={} share={:?} e={:?} f={:?} wear={:?} life={:?} carc={:?}",
                                l,
                                r.time_s.map(|x| (x * 100.0).round() / 100.0),
                                r.wetness_avg_pct.map(|x| (x * 10.0).round() / 10.0),
                                r.pit,
                                r.green,
                                clean_pace(r),
                                r.held_up,
                                r.same_class_close,
                                r.slower_passed,
                                r.close_ahead_share.map(|x| (x * 100.0).round() / 100.0),
                                r.energy_start_pct.map(|x| (x * 10.0).round() / 10.0),
                                r.fuel_start_l.map(|x| (x * 10.0).round() / 10.0),
                                r.wear_pct.map(|x| (x * 100.0).round() / 100.0),
                                r.wheel_life_start_pct.map(|o| o.map(|x| x.round())),
                                r.wheel_carcass_c.map(|o| o.map(|x| x.round())),
                            );
                        }
                    }
                }
                let mut our_slopes = Vec::new();
                for d in 0..DRAWS {
                    let s0 = cal.lap_time_s(
                        d,
                        us,
                        &LapConditions {
                            compound: &dry_comp,
                            wetness: 0.0,
                            tyre_age: 0.0,
                            load: 50.0,
                            faster_passed_by: 0.0,
                            slower_passed: 0.0,
                            track_c: 28.0,
                        },
                    );
                    let s10 = cal.lap_time_s(
                        d,
                        us,
                        &LapConditions {
                            compound: &dry_comp,
                            wetness: 0.0,
                            tyre_age: 10.0,
                            load: 50.0,
                            faster_passed_by: 0.0,
                            slower_passed: 0.0,
                            track_c: 28.0,
                        },
                    );
                    our_slopes.push((s10 / s0).ln() / 10.0);
                }
                let our_slope_mean = our_slopes.iter().sum::<f64>() / our_slopes.len() as f64;
                let our_wear = cal.our_wear_pct_per_lap(MEAN_DRAW, &dry_comp, 0.0);
                println!(
                    "  cal: class_age={:.5}±{:.5} our_age_clamped_mean={:.5} (max={:.5}) our_wear={:.2}%/lap corners_w={:?} wear_r={:?}",
                    terms.age[0].mean,
                    terms.age[0].sd,
                    our_slope_mean,
                    our_slopes.iter().copied().fold(0.0_f64, f64::max),
                    our_wear,
                    cal.corners().weight,
                    cal.corners().wear_ratio,
                );
                println!("  betas: {}", cal.debug_shared_betas(&dry_comp));
                for p in snap.plans.iter().take(4) {
                    println!(
                        "  plan #{}: {} | pos={:.2} time={:.1} p_dry={:.3} follows={:?}",
                        p.rank,
                        move_text(&p.r#move),
                        p.expected.pos_mean,
                        p.expected.time_s_mean,
                        p.expected.p_dry,
                        p.follows,
                    );
                }
            }

            let top_moves: Vec<MoveBench> = snap
                .plans
                .iter()
                .take(3)
                .map(|p| MoveBench {
                    rank: p.rank,
                    move_text: move_text(&p.r#move),
                    pos_mean: p.expected.pos_mean,
                    time_s_mean: p.expected.time_s_mean,
                    p_dry: p.expected.p_dry,
                    lead_time_s: p.lead_over_next.map(|l| l.time_s_mean),
                    follows_lap_median: p.follows.as_ref().map(|f| f.lap_median),
                    follows_compound: p.follows.as_ref().map(|f| f.compound.name.clone()),
                })
                .collect();

            let mut custom_deltas = Vec::new();
            let mut actual_corners_changed = None;
            let mut actual_compound_after = None;
            let mut actual_post_stop_3lap_delta_s = None;
            if tag == "stop_in_lap" {
                let stop_lap = lap + 1;
                if let Some(st) = race.stops.get(&us).and_then(|m| m.get(&stop_lap)) {
                    actual_corners_changed = st.corners_changed;
                    actual_compound_after = st.compound_after.as_ref().map(|c| c.name.clone());
                }
                actual_post_stop_3lap_delta_s = post_stop_3lap_delta(&race, us, stop_lap);
                let comp = race
                    .compound_on(us, lap)
                    .unwrap_or_else(|| Compound::from_name("Hard"));
                let fit_one = || {
                    Some(TyreFit {
                        compound: comp.clone(),
                        used_tread_pct: None,
                    })
                };
                let keep_svc = PitServiceChoice {
                    fuel: FuelTarget::ToFlag,
                    tyres: [None, None, None, None],
                    repair_bodywork: false,
                };
                let left_svc = PitServiceChoice {
                    fuel: FuelTarget::ToFlag,
                    tyres: [fit_one(), None, fit_one(), None],
                    repair_bodywork: false,
                };
                let front_svc = PitServiceChoice {
                    fuel: FuelTarget::ToFlag,
                    tyres: [fit_one(), fit_one(), None, None],
                    repair_bodywork: false,
                };
                let four_svc = PitServiceChoice {
                    fuel: FuelTarget::ToFlag,
                    tyres: [fit_one(), fit_one(), fit_one(), fit_one()],
                    repair_bodywork: false,
                };
                if let Ok(keep_res) =
                    session.score_custom_plan(&CustomPlan::Move(Move::BoxNow(keep_svc)))
                {
                    for (lbl, svc) in [
                        ("FL+RL vs Keep", left_svc),
                        ("FL+FR vs Keep", front_svc),
                        ("4-tyre vs Keep", four_svc),
                    ] {
                        if let Ok(res) =
                            session.score_custom_plan(&CustomPlan::Move(Move::BoxNow(svc)))
                        {
                            custom_deltas.push(CustomDeltaBench {
                                label: lbl.into(),
                                time_gain_s: keep_res.expected.time_s_mean
                                    - res.expected.time_s_mean,
                                pos_gain: keep_res.expected.pos_mean - res.expected.pos_mean,
                            });
                        }
                    }
                }
            }

            println!(
                "  L{lap:2} ({tag:11}): #1 {} (pos {:.2}, time {:.1}s) | age={:.5} load={:.5} lane={:.1}s warmup4={:.1}s (d0={:.1}C, rho={:.2}, t_ss={:.1}C, rack={:.1}C) | deltas={:?}",
                top_moves.first().map_or("-", |m| m.move_text.as_str()),
                top_moves.first().map_or(0.0, |m| m.pos_mean),
                top_moves.first().map_or(0.0, |m| m.time_s_mean),
                terms.age[0].mean,
                terms.load.mean,
                cal.pit_costs.lane_loss_s,
                warmup_4tyre_s,
                d0,
                cal.warmup().rho,
                cal.warmup().t_ss_dry_c,
                cal.warmup().rack_c,
                custom_deltas
                    .iter()
                    .map(|d| format!("{}:{:+.1}s", d.label, d.time_gain_s))
                    .collect::<Vec<_>>(),
            );

            race_bench.laps.push(LapBench {
                lap,
                tag: tag.into(),
                load_mean: terms.load.mean,
                load_sd: terms.load.sd,
                dry_age_mean: terms.age[0].mean,
                dry_age_sd: terms.age[0].sd,
                lane_loss_s: cal.pit_costs.lane_loss_s,
                warmup_4tyre_s,
                lap_noise_sd_s: cal.lap_noise_sd * ref_lap_s,
                races_simulated: snap.races_simulated as u32,
                elapsed_s,
                top_moves,
                custom_deltas,
                actual_corners_changed,
                actual_compound_after,
                actual_post_stop_3lap_delta_s,
            });
        }
        results.lock().expect("results lock").push((idx, race_bench));
            });
        }
    });

    let mut ordered = results.into_inner().expect("results lock");
    ordered.sort_by_key(|(idx, _)| *idx);
    let report = BenchmarkReport {
        label,
        races: ordered.into_iter().map(|(_, r)| r).collect(),
    };

    if let Some(parent) = Path::new(&out_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(&report).expect("serialize benchmark report");
    std::fs::write(&out_path, &json).expect("write benchmark report");
    println!(
        "\nWrote {out_path} ({} races, {} bytes)",
        report.races.len(),
        json.len()
    );
}

#[test]
fn benchmark_decision_laps_picks_mid_stint_and_stop_windows() {
    let got = decision_laps(&[22, 44], 55);
    let laps: Vec<i64> = got.iter().map(|(l, _)| *l).collect();
    assert_eq!(laps, vec![11, 20, 21, 42, 43]);
    assert_eq!(got[0].1, "mid_stint1");
    assert_eq!(got[2].1, "stop_in_lap");
    assert_eq!(got[4].1, "stop_in_lap");

    // No-stop sprint still picks mid-race and late-race checkpoints clamped >= 4
    let sprint = decision_laps(&[], 18);
    let sprint_laps: Vec<i64> = sprint.iter().map(|(l, _)| *l).collect();
    assert_eq!(sprint_laps, vec![6, 12]);
}

#[test]
fn benchmark_comparison_flags_decision_flips_and_plan_deltas() {
    let make_report = |label: &str, top_move: &str, left_vs_keep: f64, warmup_s: f64| BenchmarkReport {
        label: label.into(),
        races: vec![RaceBench {
            name: "watkins-20261219".into(),
            track: "Watkins Glen".into(),
            class: "Hyper".into(),
            uses_energy: true,
            tire_warmers: Some(false),
            player_stops: vec![22],
            laps: vec![LapBench {
                lap: 21,
                tag: "stop_in_lap".into(),
                load_mean: 0.0002,
                load_sd: 0.00005,
                dry_age_mean: 0.0001,
                dry_age_sd: 0.0002,
                lane_loss_s: 27.5,
                warmup_4tyre_s: warmup_s,
                lap_noise_sd_s: 0.4,
                races_simulated: 512,
                elapsed_s: 0.5,
                top_moves: vec![MoveBench {
                    rank: 1,
                    move_text: top_move.into(),
                    pos_mean: 4.0,
                    time_s_mean: 3600.0,
                    p_dry: 0.0,
                    lead_time_s: Some(2.0),
                    follows_lap_median: None,
                    follows_compound: None,
                }],
                custom_deltas: vec![CustomDeltaBench {
                    label: "FL+RL vs Keep".into(),
                    time_gain_s: left_vs_keep,
                    pos_gain: 0.0,
                }],
                actual_corners_changed: Some([true, false, true, false]),
                actual_compound_after: Some("Hard".into()),
                actual_post_stop_3lap_delta_s: Some(8.2),
            }],
        }],
    };
    let old = make_report("old", "box now: FL+RL Hard, fuel ToFlag", 2.8, 0.0);
    let new = make_report("new", "box now: keep tyres, fuel ToFlag", -11.0, 14.5);
    let md = format_benchmark_comparison(&old, &new);
    assert!(md.contains("FLIP"), "expected FLIP marker in:\n{md}");
    assert!(md.contains("+2.8"), "expected old delta +2.8 in:\n{md}");
    assert!(md.contains("-11.0"), "expected new delta -11.0 in:\n{md}");
    assert!(md.contains("watkins-20261219"));
}
