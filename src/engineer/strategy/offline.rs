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
    Compound, CornerTyre, Move, TyreInventory, WakeEvent,
    calibration::{
        CarAhead, CarNow, DRAWS, Estimate, FitContext, FittedCalibration, LapConditions, LapDigest,
        LapPool, LapRow, PitStopRecord, SessionId, hats, is_saving_lap,
    },
    math::{KeyedRng, RngPurpose},
    priors::{KNOT_COUNT, KNOTS, ShippedPriors, StopModelParams},
    search::{SearchConfig, SearchSession},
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

    /// A car's median push use per lap over its clean non-saving laps up to `upto` (all of them
    /// when `None`), falling back to all clean laps when no non-saving laps exist
    fn burn(&self, v: i64, upto: Option<i64>) -> Option<f64> {
        let laps = self.laps.get(&v)?;
        let mut push: Vec<f64> = laps
            .values()
            .filter(|row| {
                upto.is_none_or(|u| row.lap <= u)
                    && clean_use(row)
                    && !is_saving_lap(row)
                    && row.lap > 1
            })
            .filter_map(|row| self.used(v, row.lap))
            .collect();
        if let Some(med) = median(&mut push) {
            return Some(med);
        }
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
                _ => {
                    pool.push_stop(stop.clone());
                }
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
                parts_detached: false,
                damage_residual_s: 0.0,
                repair_s: 0.0,
                pit_requested: false,
                pitted_this_lap: false,
                must_change_off: [None, None, None, None],
                race_time_s: t - race.r.green_s.unwrap_or(0.0),
                pending_outlap_s: None,
                laps: lap as u32,
                active_save: None,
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
                our_orders: None,
                stint_orders_active: false,
                our_fuel_laps: None,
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
    let per_litre = out["load"]["per_litre"].as_f64().unwrap_or(0.000255);
    out["load"]["per_litre_sd"] = json!(sig(per_litre * 0.25, 2));
    load_notes.extend(load_notes_skipped);
    let load_note = format!(
        "Load: universal pure-litre prior {:.6} ± {:.6} per L (25% spread around measured per_litre); energy cars convert to per-%VE using live player L/VE% (falling back to per_energy_pct ± per_energy_pct_sd before clean green laps): {}",
        per_litre,
        per_litre * 0.25,
        load_notes.join("; ")
    );

    let curve_names = ["dry_slick", "wet"];
    let mut class_notes = Vec::new();
    let mut class_fits_json: BTreeMap<&str, Value> = BTreeMap::new();
    for (key, fit) in &fits {
        let mut class = out["generic"].clone();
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
            "{key}: fitted from {} — {}; aggregated into universal generic curves",
            names(&of),
            if measured.is_empty() {
                "no knot measured".to_owned()
            } else {
                measured.join(", ")
            }
        ));
        class_fits_json.insert(key, class);
    }
    // Keep shipped priors universal: aggregate class measurements into `generic` and leave
    // `classes` empty so unseen classes/sims use the same physics-anchored fallback.
    out["classes"] = json!({});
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
                        let c = &class_fits_json[key][kind][curve];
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
    "source", "generic", "classes", "LMP2", "Hyper", "GT3", "pace", "age_slope", "wear",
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
    root_at_with_options(race, us, lap, true, false, None)
}

/// Shared root builder for offline back-tests and PR 1 controller benchmarks.
/// When `post_stop_refilled` is true, an in-lap (`lap` has a completed stop for `us`) reads the
/// refilled load after the pit box (falling back to `done + 2`'s start load + `our_burn` when
/// the pit box is past the start/finish line so `done + 1`'s line reading is still pre-refill).
/// Passing `cached_cal` reuses a recent `FittedCalibration` across consecutive laps.
fn root_at_with_options(
    race: &Race,
    us: i64,
    lap: i64,
    verbose: bool,
    post_stop_refilled: bool,
    cached_cal: Option<Arc<FittedCalibration>>,
) -> Result<(RaceState, Arc<FittedCalibration>, f64), String> {
    let t = race.end_s(us, lap).ok_or("no line time")?;
    let green = race.r.green_s.unwrap_or(0.0);
    let weather = race.weather_at(t).ok_or("no weather")?;
    let cal = cached_cal
        .unwrap_or_else(|| Arc::new(race.calibration(Some(t), Some(us), lap as u64)));
    if verbose {
        for compound in race.compounds() {
            let terms = cal.fitted_lap_terms(&compound);
            println!(
                "    calibration then, {}: pace by step {:?}, laps {:?}",
                compound.name,
                terms.pace.map(|e| sig(e.mean, 3)),
                terms.laps.map(|l| l.round())
            );
        }
    }
    let uses_energy = race.uses_energy();
    let fallback_burn = (race.burn(us, Some(lap)).or(race.class_burn())).ok_or("no burn")?;
    let wetness = weather.state.wetness(&weather.model.water);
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
        let stopped_on_done = is_us
            && race
                .stops
                .get(&v)
                .is_some_and(|s| s.contains_key(&done));
        let compound = if post_stop_refilled && stopped_on_done {
            race.stops
                .get(&v)
                .and_then(|s| s.get(&done))
                .and_then(|s| s.compound_after.clone())
                .or_else(|| race.compound_on(v, done))
                .ok_or(format!("car {v}: no compound on lap {done}"))?
        } else {
            race.compound_on(v, done)
                .ok_or(format!("car {v}: no compound on lap {done}"))?
        };
        let tread = is_us.then(|| life.map(|l| l - wear)).flatten();
        // Match live `Worker::reroot` (`worker.rs`): use the calibrated push burn for our car at
        // the current compound and wetness so move generation and simulated rollouts share the
        // same push-burn distribution and recorded saving laps never pull root push burn down.
        let car_burn = if is_us {
            let fitted = cal.our_mean_use_per_lap(&compound, wetness);
            if fitted.is_finite() && fitted > 0.0 {
                fitted
            } else {
                fallback_burn
            }
        } else {
            fallback_burn
        };
        let our_fuel = if is_us {
            if post_stop_refilled && stopped_on_done {
                let start_load = |target_lap: i64| match uses_energy {
                    true => race
                        .laps
                        .get(&v)
                        .and_then(|l| l.get(&target_lap))
                        .and_then(|r| r.energy_start_pct),
                    false => race.truth(v, target_lap).and_then(|tr| tr.fuel_start_l),
                };
                let next_start = start_load(done + 1);
                // On tracks where the pit box sits after the start/finish line (e.g. Monza,
                // Watkins Glen), `done + 1` starts BEFORE the box so its line reading is still
                // pre-refill (`<= car_burn`). Reconstruct the post-box refilled load from
                // `done + 2`'s start load plus the out-lap burn.
                let refilled = match next_start {
                    Some(l) if l > car_burn => l,
                    _ => start_load(done + 2)
                        .map(|l2| (l2 + car_burn).min(tank))
                        .unwrap_or(tank),
                };
                (refilled - car_burn).max(0.0)
            } else {
                (race.load_at_end(v, done).ok_or("no fuel of ours")? - car_burn).max(0.0)
            }
        } else {
            0.0
        };
        let tyre_age = if post_stop_refilled && stopped_on_done {
            0.0
        } else {
            race.tyre_age(v, done + 1)
        };
        cars.push(CarSimState {
            vehicle_id: v,
            is_us,
            tyres: CornerTyre::matched(&compound, tyre_age, tread),
            // A rival's are the seeds' to replace
            fuel: our_fuel,
            burn_per_lap: car_burn,
            tank,
            heavy_damage: false,
            parts_detached: false,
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
            active_save: None,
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

/// Copies a recording living off the `C:` drive into a temporary file on `C:` (`%TEMP%`) before
/// calling `replay()`, and removes the temporary copy immediately once `replay()` finishes so
/// slow/external drives don't bottleneck SQLite scans and disk space stays bounded to one DB.
fn replay_via_c_temp(path: &Path) -> anyhow::Result<Replay> {
    assert_not_heldout(path);
    let on_c = path
        .to_string_lossy()
        .as_bytes()
        .get(..2)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"C:"));
    if on_c {
        return replay(path);
    }
    let temp_dir = tempfile::Builder::new()
        .prefix("bono-bench-")
        .tempdir()?;
    let temp_path = temp_dir.path().join("recording.db");
    // Copy to a fresh temp directory on C:, close the write handle before opening in SQLite,
    // and drop `temp_dir` afterward so `.db`, `.db-wal`, and `.db-shm` are all removed cleanly.
    std::fs::copy(path, &temp_path)?;
    let res = replay(&temp_path);
    drop(temp_dir);
    res
}

/// Ensures no offline benchmark ever opens a held-out recording.
fn assert_not_heldout(path: &Path) {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    assert!(
        !lower.contains("heldout"),
        "refusing to read held-out recording: {}",
        path.display()
    );
}

/// Saved-telemetry PR 1 benchmark comparing pre-PR-1 baseline rules (no `pos_mean >= 0` check,
/// no post-stop out-lap guard, no DNF guard) against the new deterministic [`StrategyController`]
/// and `DriverStrategyOrders` across non-heldout LMU recordings.
///
/// Run in release mode (zero API keys):
/// `just test --release strategy::offline::benchmark_pr1_controller_recordings -- --ignored --nocapture`
#[test]
#[ignore]
fn benchmark_pr1_controller_recordings() {
    use crate::engineer::{
        proactive::{ProactiveThresholds, StrategyFlipTracker},
        strategy::{
            calibration::LiveDamageInput,
            controller::{
                BoxReason, ControllerEvent, ControllerTick, StrategyController, StrategySpeechKind,
            },
            orders::{DriverStrategyOrders, StintFuelTarget, StopLapOrder},
        },
        tool::RaceNow,
    };

    const CORE_SOURCES: [&str; 5] = [
        "stops/02-lmp2-2h-dry",
        "stops/03-lmp2-75m-rain-arrives",
        "stops/04-lmp2-75m-wet-start-dries",
        "stops/05-hypercar-90m-dry",
        "real (online Imola)",
    ];
    const BENCH_RACES_PER_LAP: usize = 256;

    struct BenchEntry {
        name: String,
        path: std::path::PathBuf,
        online: bool,
    }

    let mut entries: Vec<BenchEntry> = SOURCES
        .iter()
        .filter(|s| CORE_SOURCES.contains(&s.name))
        .filter(|s| Path::new(s.path).exists())
        .map(|s| BenchEntry {
            name: s.name.to_owned(),
            path: std::path::PathBuf::from(s.path),
            online: s.online,
        })
        .collect();

    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let rec_dir = Path::new(&local_app).join("bono").join("recordings").join("lmu");
        if let Ok(read_dir) = std::fs::read_dir(&rec_dir) {
            let mut local_dbs: Vec<std::path::PathBuf> = read_dir
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|ext| ext == "db")
                        && !p.to_string_lossy().ends_with(".live.db")
                })
                .collect();
            local_dbs.sort();
            for path in local_dbs {
                assert_not_heldout(&path);
                let label = format!(
                    "local/{}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                entries.push(BenchEntry {
                    name: label,
                    path,
                    online: true,
                });
            }
        }
    }

    if let Ok(extra_paths) = std::env::var("BONO_BENCH_PATHS")
        && !extra_paths.trim().is_empty()
    {
        entries.clear();
        for raw in extra_paths.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let (online, raw_path) = match raw.strip_prefix("ai:") {
                Some(p) => (false, p.trim()),
                None => (true, raw),
            };
            let path = std::path::PathBuf::from(raw_path);
            assert_not_heldout(&path);
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw_path.to_owned());
            entries.push(BenchEntry {
                name: label,
                path,
                online,
            });
        }
    }

    if let Ok(filter) = std::env::var("BONO_BENCH_FILTER")
        && !filter.trim().is_empty()
    {
        let needle = filter.to_ascii_lowercase();
        entries.retain(|e| e.name.to_ascii_lowercase().contains(&needle));
    }

    assert!(
        !entries.is_empty(),
        "no non-heldout LMU telemetry recordings found on disk"
    );

    #[derive(Default)]
    struct RowSummary {
        name: String,
        laps: usize,
        actual_stops: Vec<i64>,
        dnf: bool,
        base_outlap_spurious: usize,
        base_neg_pos_flickers: usize,
        base_dnf_calls: usize,
        pr1_calls: usize,
        pr1_box_calls: Vec<(u32, String)>,
        pr1_approach_laps: Vec<u32>,
        pr1_outlap_spurious: usize,
        pr1_neg_pos_flickers: usize,
        pr1_dnf_calls: usize,
        pr1_invalid_setups: usize,
        search_ms_per_race: f64,
        events_log: Vec<String>,
    }

    let mut summaries = Vec::new();
    let mut dry_race_for_orders: Option<(Race, i64, i64)> = None;

    for entry in &entries {
        assert_not_heldout(&entry.path);
        let replay_start = std::time::Instant::now();
        let replayed = match replay_via_c_temp(&entry.path) {
            Ok(r) => r,
            Err(e) => {
                println!("skip {} (not a playable race recording: {e:#})", entry.name);
                continue;
            }
        };
        let replay_s = replay_start.elapsed().as_secs_f64();
        let leaked_src: &'static Source = Box::leak(Box::new(Source {
            name: Box::leak(entry.name.clone().into_boxed_str()),
            path: Box::leak(entry.path.to_string_lossy().into_owned().into_boxed_str()),
            online: entry.online,
        }));
        let player_dnf = replayed
            .fit
            .cars
            .iter()
            .find(|c| c.vehicle_id == replayed.us)
            .is_some_and(|c| matches!(c.finish_status.as_deref(), Some("dnf" | "dq")));

        let mut race = Race::new(leaked_src, replayed);
        // For local DNF recordings, keep the player in `race.cars` up to their final driven lap
        // so we can verify both pre-DNF laps and post-DNF suppression.
        if entry.online && player_dnf && !race.cars.contains(&race.r.us) {
            if race.laps.get(&race.r.us).is_some_and(|l| l.len() >= 3) {
                race.cars.push(race.r.us);
            }
        }

        let us = if entry.online {
            race.r.us
        } else {
            let mut firsts: Vec<f64> = race
                .cars
                .iter()
                .filter_map(|&v| race.stops.get(&v).and_then(|s| s.keys().next().copied()))
                .map(|l| l as f64)
                .collect();
            let typical = median(&mut firsts).unwrap_or(0.0) as i64;
            race.cars
                .iter()
                .copied()
                .find(|&v| {
                    race.stops
                        .get(&v)
                        .and_then(|s| s.keys().next().copied())
                        == Some(typical)
                })
                .or_else(|| race.cars.first().copied())
                .unwrap_or(race.r.us)
        };

        let Some(&last_lap) = race.last_lap.get(&us) else {
            println!("skip {} (player/car {us} has no completed laps)", entry.name);
            continue;
        };
        if last_lap < 5 {
            println!("skip {} (only {last_lap} driven laps)", entry.name);
            continue;
        }

        let actual_stops: Vec<i64> = race
            .stops
            .get(&us)
            .map(|s| s.keys().copied().collect())
            .unwrap_or_default();
        let subject_dnf = race
            .r
            .fit
            .cars
            .iter()
            .find(|c| c.vehicle_id == us)
            .is_some_and(|c| matches!(c.finish_status.as_deref(), Some("dnf" | "dq")));

        let mut summary = RowSummary {
            name: entry.name.clone(),
            actual_stops: actual_stops.clone(),
            dnf: subject_dnf,
            ..RowSummary::default()
        };

        let thresholds = ProactiveThresholds {
            flip_min_races: BENCH_RACES_PER_LAP,
            ..ProactiveThresholds::default()
        };
        let mut controller = StrategyController::new(thresholds.clone());
        let mut baseline_flip = StrategyFlipTracker::new(thresholds.clone());

        let mut total_search_ms = 0.0;
        let mut total_races_sim = 0usize;
        let mut prev_stops = 0u32;
        let mut cached_cal: Option<(i64, u8, u8, Arc<FittedCalibration>)> = None;
        let mut first_root_err: Option<String> = None;
        let race_wall_start = std::time::Instant::now();

        for lap in 2..last_lap {
            let weather_pre = race.end_s(us, lap).and_then(|t| race.weather_at(t));
            let w_step = weather_pre.map_or(0, |w| w.state.step);
            let w_level = weather_pre.map_or(0, |w| w.state.level);
            let is_outlap = actual_stops.contains(&lap);
            let reuse_cal = cached_cal.as_ref().and_then(|(fit_lap, s, l, cal)| {
                let fresh =
                    *fit_lap >= 5 && lap - *fit_lap < 4 && *s == w_step && *l == w_level && !is_outlap;
                fresh.then(|| cal.clone())
            });
            let (root_pr1, cal, t) =
                match root_at_with_options(&race, us, lap, false, true, reuse_cal) {
                    Ok(r) => r,
                    Err(e) => {
                        if first_root_err.is_none() {
                            first_root_err = Some(format!("L{lap}: {e}"));
                        }
                        continue;
                    }
                };
            if cached_cal
                .as_ref()
                .is_none_or(|(_, _, _, prev)| !Arc::ptr_eq(prev, &cal))
            {
                cached_cal = Some((lap, w_step, w_level, cal.clone()));
            }
            let Ok(mut sess_pr1) = search_from(&race, root_pr1, cal.clone(), t, SearchConfig::default())
            else {
                continue;
            };
            // Mirror strategy/worker.rs's multi-snapshot streaming cadence on one root (128 -> 256)
            // so `StrategyFlipTracker` sees genuine held non-MustBox flips (wet/dry crossovers).
            let started = std::time::Instant::now();
            while sess_pr1.races_done() < BENCH_RACES_PER_LAP / 2 {
                let before = sess_pr1.races_done();
                sess_pr1.run_batch(16);
                if sess_pr1.races_done() == before {
                    break;
                }
            }
            let snap_mid = sess_pr1.snapshot(WakeEvent::LapFinished, t);
            while sess_pr1.races_done() < BENCH_RACES_PER_LAP {
                let before = sess_pr1.races_done();
                sess_pr1.run_batch(16);
                if sess_pr1.races_done() == before {
                    break;
                }
            }
            total_search_ms += started.elapsed().as_secs_f64() * 1000.0;
            total_races_sim += sess_pr1.races_done();
            let snap_pr1 = sess_pr1.snapshot(WakeEvent::LapFinished, t);
            summary.laps += 1;

            let stops_done = actual_stops.iter().filter(|&&s| s <= lap).count() as u32;

            // Baseline pre-PR-1 check: run an unguarded root on out-laps to measure how often the
            // old stale pre-refill load triggered a spurious out-lap box call.
            if is_outlap
                && let Ok((root_stale, cal_stale, _)) =
                    root_at_with_options(&race, us, lap, false, false, Some(cal.clone()))
                && let Ok(mut sess_stale) =
                    search_from(&race, root_stale, cal_stale, t, SearchConfig::default())
            {
                while sess_stale.races_done() < 64 {
                    let before = sess_stale.races_done();
                    sess_stale.run_batch(16);
                    if sess_stale.races_done() == before {
                        break;
                    }
                }
                let snap_stale = sess_stale.snapshot(WakeEvent::LapFinished, t);
                if snap_stale
                    .plans
                    .first()
                    .is_some_and(|p| matches!(p.r#move, Move::BoxNow(_)))
                {
                    summary.base_outlap_spurious += 1;
                }
            }

            // Baseline pre-PR-1 `lead_is_clear` bug check: time-only lead with `pos_mean < 0.0`.
            if let Some(top) = snap_pr1.plans.first()
                && matches!(top.r#move, Move::BoxNow(_))
                && let Some(lead) = top.lead_over_stay_out
            {
                let old_clear = (lead.pos_mean > thresholds.lead_pos_z * lead.pos_se
                    && lead.pos_mean >= thresholds.lead_pos_min)
                    || (lead.time_s_mean > thresholds.lead_time_z * lead.time_s_se
                        && lead.time_s_mean >= thresholds.lead_time_min_s);
                let new_clear = thresholds.lead_is_clear(Some(lead));
                if old_clear && !new_clear && lead.pos_mean < 0.0 {
                    summary.base_neg_pos_flickers += 1;
                }
            }
            let _ = baseline_flip.observe(lap as u32 + 1, &snap_mid);
            let _ = baseline_flip.observe(lap as u32 + 1, &snap_pr1);

            // Feed the real PR 1 StrategyController with both streamed snapshots on this root.
            let weather = race.weather_at(t);
            let compound_name = race
                .compound_on(us, lap + 1)
                .or_else(|| race.compound_on(us, lap))
                .map(|c| c.name);
            let current_lap = lap as u32 + 1;
            let mut events = Vec::new();
            for (offset_s, snap) in [(0.5, &snap_mid), (1.0, &snap_pr1)] {
                let tick = ControllerTick {
                    epoch: 1,
                    race: RaceNow {
                        session_time_s: if is_outlap && offset_s == 0.5 {
                            // Snapshot arrived after pit exit (post-stop root `at_s = t` > pit
                            // exit at `t - 1.0`).
                            t - 0.1
                        } else {
                            t + offset_s
                        },
                        lap: current_lap,
                        phase: Some("green".into()),
                        pit_stops: stops_done,
                        front_compound: compound_name.clone(),
                        rear_compound: compound_name.clone(),
                        ..RaceNow::default()
                    },
                    wetness_step: weather.map_or(0, |w| w.state.step),
                    rain_level: weather.map_or(0, |w| w.state.level),
                    strategy: Some(snap.clone()),
                    auto_prepare: true,
                    strategy_calls: true,
                    time_to_pit_entry_s: Some(45.0),
                    past_pit_entry: false,
                    lang: "en".into(),
                    ..ControllerTick::default()
                };
                events.extend(controller.tick(&tick));
            }
            for ev in events {
                match &ev {
                    ControllerEvent::PrepareAndSpeak { setup, speech, .. } => {
                        if setup.repair.is_some() {
                            summary.pr1_invalid_setups += 1;
                        }
                        if let Some(speech) = speech {
                            summary.pr1_calls += 1;
                            match &speech.kind {
                                StrategySpeechKind::BoxNow { compound, reason } => {
                                    let c = compound.as_deref().unwrap_or("keep").to_owned();
                                    summary.pr1_box_calls.push((current_lap, c.clone()));
                                    summary.events_log.push(format!(
                                        "L{current_lap}: BOX_NOW({c}, {reason:?})"
                                    ));
                                    if is_outlap && stops_done > prev_stops {
                                        summary.pr1_outlap_spurious += 1;
                                    }
                                    if *reason == BoxReason::Strategy
                                        && snap_pr1.plans.first().and_then(|p| p.lead_over_stay_out).is_some_and(|l| l.pos_mean < 0.0)
                                    {
                                        summary.pr1_neg_pos_flickers += 1;
                                    }
                                }
                                StrategySpeechKind::ApproachingStop {
                                    laps_until,
                                    compound,
                                    ..
                                } => {
                                    summary.pr1_approach_laps.push(current_lap);
                                    let c = compound.as_deref().unwrap_or("keep");
                                    summary.events_log.push(format!(
                                        "L{current_lap}: STAGE(+{laps_until}L, {c})"
                                    ));
                                }
                                other => {
                                    summary.events_log.push(format!("L{current_lap}: {other:?}"));
                                }
                            }
                        }
                    }
                    ControllerEvent::Speak(speech) => {
                        summary.pr1_calls += 1;
                        summary
                            .events_log
                            .push(format!("L{current_lap}: SPEAK({:?})", speech.kind));
                    }
                    ControllerEvent::CancelStop { speech } => {
                        if speech.is_some() {
                            summary.pr1_calls += 1;
                        }
                        summary.events_log.push(format!("L{current_lap}: CANCEL"));
                    }
                    ControllerEvent::SetAutoSaveAdopted(_)
                    | ControllerEvent::CallOffSave
                    | ControllerEvent::BackoffStintToPush { .. } => {}
                }
            }
            prev_stops = stops_done;
        }

        // DNF invariant check on retired recordings (plus synthetic DNF tick after last lap).
        if subject_dnf {
            let dnf_tick = ControllerTick {
                epoch: 1,
                race: RaceNow {
                    session_time_s: race.flag_s + 10.0,
                    lap: last_lap as u32 + 1,
                    phase: Some("green".into()),
                    pit_stops: prev_stops,
                    finished_or_retired: true,
                    ..RaceNow::default()
                },
                wetness_step: 0,
                rain_level: 0,
                strategy: None,
                auto_prepare: true,
                strategy_calls: true,
                time_to_pit_entry_s: Some(45.0),
                past_pit_entry: false,
                lang: "en".into(),
                ..ControllerTick::default()
            };
            // Pre-PR-1 had no finished_or_retired check (would keep ticking).
            summary.base_dnf_calls += 1;
            let ev1 = controller.tick(&dnf_tick);
            let ev2 = controller.tick(&dnf_tick);
            for ev in ev1.into_iter().chain(ev2) {
                match ev {
                    ControllerEvent::CancelStop { speech: None } => {}
                    _ => summary.pr1_dnf_calls += 1,
                }
            }
        }

        summary.search_ms_per_race = if total_races_sim > 0 {
            total_search_ms / total_races_sim as f64
        } else {
            0.0
        };
        println!(
            "  done {}: {} laps in {:.1}s (replay {:.1}s, {} calls{})",
            summary.name,
            summary.laps,
            race_wall_start.elapsed().as_secs_f64(),
            replay_s,
            summary.pr1_calls,
            first_root_err
                .as_deref()
                .map_or(String::new(), |e| format!(", first_err={e}"))
        );

        // Pick a dry race with a real pit stop and an undamaged car (at least 4 clean baseline
        // laps before `test_lap`) for the synthetic driver-order replay pass.
        if dry_race_for_orders.is_none()
            && !entry.name.contains("rain")
            && !entry.name.contains("wet")
            && !entry.name.contains("Imola")
            && let Some(&first_stop) = actual_stops.first()
            && first_stop >= 12
        {
            let test_lap = (first_stop / 2).max(6);
            let clean_car = std::iter::once(us)
                .chain(race.cars.iter().copied())
                .find(|&v| {
                    race.laps.get(&v).is_some_and(|laps| {
                        laps.get(&test_lap).is_some_and(|r| clean_pace(r))
                            && laps
                                .values()
                                .filter(|r| {
                                    r.lap > 1
                                        && r.lap < test_lap
                                        && clean_pace(r)
                                        && r.heavy_damage != Some(true)
                                })
                                .count()
                                >= 4
                    })
                });
            if let Some(car) = clean_car {
                dry_race_for_orders = Some((race, car, test_lap));
            }
        }

        summaries.push(summary);
    }

    println!("\n================ PR 1 SAVED-TELEMETRY REPLAY BENCHMARK ================");
    println!(
        "{:<36} {:>4} {:>12} {:>7} {:>7} {:>6} {:>7} {:>7} {:>8}",
        "Recording",
        "Laps",
        "ActualPit",
        "BaseOL",
        "BaseFl",
        "Calls",
        "PR1OL",
        "PR1Bad",
        "ms/race"
    );
    for s in &summaries {
        let stops_str = if s.actual_stops.is_empty() {
            "-".to_owned()
        } else {
            s.actual_stops
                .iter()
                .map(|l| format!("L{l}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let label = if s.dnf {
            format!("{} [DNF]", s.name)
        } else {
            s.name.clone()
        };
        println!(
            "{:<36} {:>4} {:>12} {:>7} {:>7} {:>6} {:>7} {:>7} {:>8.2}",
            label,
            s.laps,
            stops_str,
            s.base_outlap_spurious,
            s.base_neg_pos_flickers,
            s.pr1_calls,
            s.pr1_outlap_spurious,
            s.pr1_invalid_setups + s.pr1_neg_pos_flickers + s.pr1_dnf_calls,
            s.search_ms_per_race,
        );
        if !s.events_log.is_empty() {
            println!("    events: {}", s.events_log.join(" | "));
        }
    }

    // Core PR 1 invariants across every replayed recording.
    assert!(
        !summaries.is_empty(),
        "expected at least one replayed recording"
    );
    for s in &summaries {
        assert_eq!(
            s.pr1_outlap_spurious, 0,
            "{}: spurious post-stop out-lap box flip",
            s.name
        );
        assert_eq!(
            s.pr1_neg_pos_flickers, 0,
            "{}: pos_mean < 0 time-only flicker call",
            s.name
        );
        assert_eq!(
            s.pr1_dnf_calls, 0,
            "{}: post-DNF call or pit write",
            s.name
        );
        assert_eq!(
            s.pr1_invalid_setups, 0,
            "{}: automatic PitSetup set repair explicitly",
            s.name
        );
    }

    // Wet crossover check on unseen online Imola rain race (actual wet stop L29).
    if let Some(imola) = summaries.iter().find(|s| s.name == "real (online Imola)") {
        let wet_box = imola
            .pr1_box_calls
            .iter()
            .find(|(_, c)| c.eq_ignore_ascii_case("wet"));
        assert!(
            wet_box.is_some_and(|(lap, _)| (26..=30).contains(lap)),
            "Imola online rain should call Wet box near L29, got {:?}",
            imola.pr1_box_calls
        );
    }

    // Synthetic driver-order replay pass on a real dry race recording.
    if let Some((race, us, test_lap)) = dry_race_for_orders {
        let (root, cal, t) =
            root_at_with_options(&race, us, test_lap, false, true, None).expect("dry race root");
        let weather = race.weather_at(t).expect("weather");
        let current_lap = root.cars.iter().find(|c| c.is_us).unwrap().laps;

        // 1. ExactLap(current_lap) forces BoxNow at the root.
        let pin_orders = DriverStrategyOrders {
            stop_lap: Some(StopLapOrder::ExactLap(current_lap)),
            ..DriverStrategyOrders::default()
        };
        let mut pin_sess = SearchSession::new(
            root.clone(),
            cal.clone(),
            weather.model.clone(),
            weather.forecast.clone(),
            race.compounds(),
            None,
            SearchConfig::default(),
        )
        .with_orders(pin_orders, 1);
        while pin_sess.races_done() < 128 {
            let before = pin_sess.races_done();
            pin_sess.run_batch(16);
            if pin_sess.races_done() == before {
                break;
            }
        }
        let pin_snap = pin_sess.snapshot(WakeEvent::OrdersChanged, t);
        assert!(
            matches!(pin_snap.plans[0].r#move, Move::BoxNow(_)),
            "ExactLap({current_lap}) should force BoxNow, got {:?}",
            pin_snap.plans[0].r#move
        );

        // 2. ignore_damage_pace_loss zeroes damage_residual_s in calibration.
        let mut dmg_pool = race.pool(Some(t), Some(us));
        let last = race.laps[&us]
            .get(&test_lap)
            .expect("selected clean car has test_lap");
        let mut slow = race.as_ours(last);
        slow.lap = test_lap + 1;
        slow.complete = true;
        slow.green = true;
        slow.invalid = false;
        slow.pit = false;
        slow.refuelled = false;
        slow.in_garage = false;
        slow.held_up = false;
        slow.contact = false;
        slow.off_track = false;
        slow.flat = false;
        slow.same_class_close = false;
        slow.slower_passed = 0;
        slow.faster_passed_by = 0;
        slow.close_ahead_share = Some(0.0);
        slow.heavy_damage = Some(false);
        slow.time_s = slow.time_s.map(|s| s + 4.0);
        dmg_pool.push_lap(slow);
        let mut ctx_damaged = race.context(Some(t), Some(us));
        ctx_damaged.live_damage = Some(LiveDamageInput {
            has_bodywork_damage: true,
            body_severity: 2,
            parts_detached: false,
            ignore_pace_loss: false,
            since_lap: test_lap,
            changed_lap: test_lap,
            clean_sector_s: Vec::new(),
            current_sector_s: Vec::new(),
            impact_into_lap_s: None,
        });
        let mut rng_a = KeyedRng::new(99, 0, 0, RngPurpose::ParamDraw);
        let cal_dmg = dmg_pool.fit(&ctx_damaged, ShippedPriors::shipped(), &mut rng_a);
        ctx_damaged.live_damage.as_mut().unwrap().ignore_pace_loss = true;
        let mut rng_b = KeyedRng::new(99, 0, 0, RngPurpose::ParamDraw);
        let cal_ignored = dmg_pool.fit(&ctx_damaged, ShippedPriors::shipped(), &mut rng_b);
        assert!(
            cal_dmg.damage_residual_s > 0.0,
            "expected positive damage residual without ignore order (got {:.4})",
            cal_dmg.damage_residual_s
        );
        assert_eq!(
            cal_ignored.damage_residual_s, 0.0,
            "ignore_damage_pace_loss must zero damage_residual_s"
        );

        // 3. fuel_margin_laps (0.5 vs 2.0) and StintFuelTarget (Push vs SavePct(6.0)) re-root cleanly.
        let run_orders = |orders: DriverStrategyOrders| {
            let mut sess = SearchSession::new(
                root.clone(),
                cal.clone(),
                weather.model.clone(),
                weather.forecast.clone(),
                race.compounds(),
                None,
                SearchConfig::default(),
            )
            .with_orders(orders, 1);
            while sess.races_done() < 128 {
                let before = sess.races_done();
                sess.run_batch(16);
                if sess.races_done() == before {
                    break;
                }
            }
            sess.snapshot(WakeEvent::OrdersChanged, t)
        };
        let snap_tight = run_orders(DriverStrategyOrders {
            fuel_margin_laps: Some(0.5),
            ..DriverStrategyOrders::default()
        });
        let snap_wide = run_orders(DriverStrategyOrders {
            fuel_margin_laps: Some(2.0),
            ..DriverStrategyOrders::default()
        });
        let snap_push = run_orders(DriverStrategyOrders {
            stint_fuel: BTreeMap::from([(1, StintFuelTarget::Push.into())]),
            ..DriverStrategyOrders::default()
        });
        let snap_save = run_orders(DriverStrategyOrders {
            stint_fuel: BTreeMap::from([(1, StintFuelTarget::SavePct(6.0).into())]),
            ..DriverStrategyOrders::default()
        });
        let tight_stop = snap_tight.plans[0].follows.as_ref().map(|f| f.lap_median);
        let wide_stop = snap_wide.plans[0].follows.as_ref().map(|f| f.lap_median);
        let push_stop = snap_push.plans[0].follows.as_ref().map(|f| f.lap_median);
        let save_stop = snap_save.plans[0].follows.as_ref().map(|f| f.lap_median);
        println!(
            "\nSynthetic driver-order replay ({} L{current_lap}): ExactLap->BoxNow ok | \
             damage_residual {:.2}s->0.00s | margin(0.5/2.0)->({tight_stop:?}/{wide_stop:?}) | \
             stint_fuel(Push/Save6%)->({push_stop:?}/{save_stop:?})",
            race.src.name, cal_dmg.damage_residual_s
        );
        if let (Some(tight), Some(wide)) = (tight_stop, wide_stop) {
            assert!(
                tight >= wide,
                "tighter margin 0.5 ({tight}) should pit no earlier than wider margin 2.0 ({wide})"
            );
        }
        if let (Some(push), Some(save)) = (push_stop, save_stop) {
            assert!(
                save >= push,
                "SavePct(6%) ({save}) should reach at least as far as Push ({push})"
            );
        }
    }
}

/// Saved-telemetry PR 2 benchmark comparing PR 1 push-only strategy (`default_fuel = Push`)
/// against PR 2 physics-backed fuel/VE saving & closed-loop coaching (`default_fuel = Auto`) on
/// identical seeds across non-heldout LMU recordings of all recorded classes.
///
/// Run in release mode (zero API keys):
/// `just test --release strategy::offline::benchmark_pr2_fuel_saving_recordings -- --ignored --nocapture`
#[test]
#[ignore]
fn benchmark_pr2_fuel_saving_recordings() {
    use crate::{
        config::AutoFuelSaving,
        engineer::{
            proactive::ProactiveThresholds,
            strategy::{
                LeadDelta, SaveGoal, StintFuelPlan,
                calibration::LiveDamageInput,
                controller::{
                    ControllerEvent, ControllerTick, FuelSaveSpeechKind, StrategyController,
                    StrategySpeechKind,
                },
                fuel_tracker::{
                    FuelSaveEvent, FuelSaveState, FuelSaveTracker, FuelTrackerTick, LapFeedback,
                },
                orders::{DriverStrategyOrders, StintFuelTarget},
                search::{Expected, PlanSummary, StrategySnapshot},
            },
            tool::{
                RaceNow,
                derived::fuel_save::{
                    FuelSaveProfile, LapSavingObs, PRIOR_C0, PRIOR_C2, MIN_STRAIGHT_COAST_SAMPLES,
                },
            },
        },
    };

    const BENCH_RACES_PER_LAP: usize = 256;

    struct BenchEntry {
        name: String,
        path: std::path::PathBuf,
        online: bool,
    }

    let candidates: [(&str, &str, bool); 8] = [
        (
            "stops/02-lmp2-2h-dry",
            r"D:\LMUData\stops\02-lmp2-2h-dry\telemetry.db",
            false,
        ),
        (
            "stops/03-lmp2-75m-rain-arrives",
            r"D:\LMUData\stops\03-lmp2-75m-rain-arrives\telemetry.db",
            false,
        ),
        (
            "stops/05-hypercar-90m-dry",
            r"D:\LMUData\stops\05-hypercar-90m-dry\telemetry.db",
            false,
        ),
        ("real (online Imola)", r"D:\LMUData\real\telemetry.db", true),
        ("v2-4", r"D:\LMUData\v2-4\telemetry.db", true),
        ("v2-5", r"D:\LMUData\v2-5\telemetry.db", true),
        ("v2-6", r"D:\LMUData\v2-6\telemetry.db", true),
        ("v2-7", r"D:\LMUData\v2-7\telemetry.db", true),
    ];

    let mut entries: Vec<BenchEntry> = candidates
        .iter()
        .filter(|(_, p, _)| Path::new(p).exists())
        .map(|(name, p, online)| BenchEntry {
            name: (*name).to_owned(),
            path: std::path::PathBuf::from(p),
            online: *online,
        })
        .collect();

    if std::env::var("BONO_BENCH_INCLUDE_LOCAL").is_ok_and(|v| v == "1")
        && let Ok(local_app) = std::env::var("LOCALAPPDATA")
    {
        let rec_dir = Path::new(&local_app)
            .join("bono")
            .join("recordings")
            .join("lmu");
        if let Ok(read_dir) = std::fs::read_dir(&rec_dir) {
            let mut local_dbs: Vec<std::path::PathBuf> = read_dir
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|ext| ext == "db")
                        && !p.to_string_lossy().ends_with(".live.db")
                })
                .collect();
            local_dbs.sort();
            for path in local_dbs {
                assert_not_heldout(&path);
                let label = format!(
                    "local/{}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                entries.push(BenchEntry {
                    name: label,
                    path,
                    online: true,
                });
            }
        }
    }

    if let Ok(extra_paths) = std::env::var("BONO_BENCH_PATHS")
        && !extra_paths.trim().is_empty()
    {
        entries.clear();
        for raw in extra_paths.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let (online, raw_path) = match raw.strip_prefix("ai:") {
                Some(p) => (false, p.trim()),
                None => (true, raw),
            };
            let path = std::path::PathBuf::from(raw_path);
            assert_not_heldout(&path);
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw_path.to_owned());
            entries.push(BenchEntry {
                name: label,
                path,
                online,
            });
        }
    }

    if let Ok(filter) = std::env::var("BONO_BENCH_FILTER")
        && !filter.trim().is_empty()
    {
        let needle = filter.to_ascii_lowercase();
        entries.retain(|e| e.name.to_ascii_lowercase().contains(&needle));
    }

    assert!(
        !entries.is_empty(),
        "no non-heldout LMU telemetry recordings found on disk"
    );

    #[derive(Default)]
    struct Pr2Row {
        name: String,
        class: String,
        laps: usize,
        profile_laps: usize,
        mean_profile_us: f64,
        s_max: f64,
        top_zones: String,
        coast_samples: usize,
        coast_c0: f64,
        coast_c2: f64,
        motor_map_advice: bool,
        short_shift_knee_rpm: Option<u32>,
        short_shift_top_rpm: Option<u32>,
        pr1_ms_per_race: f64,
        pr2_ms_per_race: f64,
        pr2_mean_batch16_ms: f64,
        max_extra_moves: usize,
        save_laps_offered: usize,
        best_save_pct: f64,
        best_save_goal: String,
        best_delta_time_s: f64,
        best_delta_pos: f64,
        best_save_p_dry: f64,
        adopted_max_p_dry: f64,
        adopted_count: usize,
        ping_pong_cycles: usize,
        backoff_lap: Option<u32>,
        first_push_stop_lap: Option<u32>,
        events: Vec<String>,
    }

    let mut rows = Vec::new();
    let mut profile_for_tow_test: Option<FuelSaveProfile> = None;
    let mut dry_race_for_cal_check: Option<(Race, i64, i64, FuelSaveProfile)> = None;
    let mut verified_backoff_before_push_window = false;

    for entry in &entries {
        assert_not_heldout(&entry.path);
        let wall_start = std::time::Instant::now();
        let replayed = match replay_via_c_temp(&entry.path) {
            Ok(r) => r,
            Err(e) => {
                println!("skip {} (not a playable race recording: {e:#})", entry.name);
                continue;
            }
        };
        let replay_s = wall_start.elapsed().as_secs_f64();
        let class = replayed
            .fit
            .cars
            .iter()
            .find(|c| c.vehicle_id == replayed.us)
            .map(|c| c.class.clone())
            .unwrap_or_else(|| replayed.fit.class.clone());
        let fuel_profiles = replayed.fuel_profiles.clone();
        let saving_obs = replayed.saving_obs.clone();
        let compute_us = replayed.fuel_save_compute_us.clone();
        let (coast_c0, coast_c2, coast_samples) = replayed.coast_model;
        let fuel_caps = replayed.fuel_capabilities.clone();
        let short_shift = replayed.short_shift.clone();

        // 1. Profile performance & straight-line coast prior assertions.
        let mean_profile_us = if compute_us.is_empty() {
            0.0
        } else {
            compute_us.iter().sum::<u64>() as f64 / compute_us.len() as f64
        };
        if !compute_us.is_empty() {
            assert!(
                mean_profile_us < 1000.0,
                "{}: FuelSaveProfile compute exceeded 1 ms/lap ({mean_profile_us:.1} us)",
                entry.name
            );
        }
        if coast_samples < MIN_STRAIGHT_COAST_SAMPLES {
            assert!(
                (coast_c0 - PRIOR_C0).abs() < 1e-9 && (coast_c2 - PRIOR_C2).abs() < 1e-9,
                "{}: coast model drifted from prior with only {coast_samples} straight samples: \
                 c0={coast_c0}, c2={coast_c2}",
                entry.name
            );
        }

        // 2. Capability & short-shift gating assertions.
        let motor_map_advice = fuel_caps
            .as_ref()
            .and_then(|c| c.motor_map_advice())
            .is_some();
        if let Some(caps) = &fuel_caps {
            let is_hyper = caps.vehicle_class.to_ascii_lowercase().contains("hyper");
            if !is_hyper || !caps.limited_by_fuel || caps.motor_map_max_step.unwrap_or(0) <= 1 {
                assert!(
                    !motor_map_advice,
                    "{}: motor map advised illegally for class={} limited_by_fuel={} max_step={:?}",
                    entry.name, caps.vehicle_class, caps.limited_by_fuel, caps.motor_map_max_step
                );
            }
        }
        let short_shift_knee_rpm = short_shift.as_ref().and_then(|s| s.plateau_knee_rpm());
        let short_shift_top_rpm = short_shift.as_ref().and_then(|s| s.top_populated_rpm());
        if let (Some(knee), Some(top)) = (short_shift_knee_rpm, short_shift_top_rpm) {
            assert!(
                knee < top,
                "{}: short-shift knee ({knee}) must be strictly below top RPM bin ({top})",
                entry.name
            );
        }

        let latest_profile = fuel_profiles.values().last().cloned();
        if let Some(prof) = &latest_profile {
            assert!(
                prof.s_max.is_finite() && prof.s_max > 0.0 && prof.s_max <= 20.0 + 1e-6,
                "{}: invalid s_max {}",
                entry.name,
                prof.s_max
            );
            assert!(
                !prof.ranked_zones.is_empty(),
                "{}: expected non-empty ranked_zones",
                entry.name
            );
            for w in prof.ranked_zones.windows(2) {
                assert!(
                    w[0].best_cost_s_per_pct <= w[1].best_cost_s_per_pct + 1e-9,
                    "{}: ranked_zones not ordered by marginal cost",
                    entry.name
                );
            }
            if profile_for_tow_test.is_none() {
                profile_for_tow_test = Some(prof.clone());
            }
        }

        let leaked_src: &'static Source = Box::leak(Box::new(Source {
            name: Box::leak(entry.name.clone().into_boxed_str()),
            path: Box::leak(entry.path.to_string_lossy().into_owned().into_boxed_str()),
            online: entry.online,
        }));
        let mut race = Race::new(leaked_src, replayed);
        let player_dnf = race
            .r
            .fit
            .cars
            .iter()
            .find(|c| c.vehicle_id == race.r.us)
            .is_some_and(|c| matches!(c.finish_status.as_deref(), Some("dnf" | "dq")));
        if entry.online
            && player_dnf
            && !race.cars.contains(&race.r.us)
            && race.laps.get(&race.r.us).is_some_and(|l| l.len() >= 3)
        {
            race.cars.push(race.r.us);
        }
        let us = if entry.online {
            race.r.us
        } else {
            let mut firsts: Vec<f64> = race
                .cars
                .iter()
                .filter_map(|&v| race.stops.get(&v).and_then(|s| s.keys().next().copied()))
                .map(|l| l as f64)
                .collect();
            let typical = median(&mut firsts).unwrap_or(0.0) as i64;
            race.cars
                .iter()
                .copied()
                .find(|&v| {
                    race.stops
                        .get(&v)
                        .and_then(|s| s.keys().next().copied())
                        == Some(typical)
                })
                .or_else(|| race.cars.first().copied())
                .unwrap_or(race.r.us)
        };

        let Some(&last_lap) = race.last_lap.get(&us) else {
            println!("skip {} (car {us} has no completed laps)", entry.name);
            continue;
        };
        if last_lap < 5 {
            println!("skip {} (only {last_lap} driven laps)", entry.name);
            continue;
        }

        let actual_stops: Vec<i64> = race
            .stops
            .get(&us)
            .map(|s| s.keys().copied().collect())
            .unwrap_or_default();

        let top_zones = latest_profile
            .as_ref()
            .map(|p| {
                p.ranked_zones
                    .iter()
                    .take(3)
                    .map(|z| format!("{}({:.2})", z.name, z.best_cost_s_per_pct))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_else(|| "-".into());

        let mut row = Pr2Row {
            name: entry.name.clone(),
            class: class.clone(),
            profile_laps: fuel_profiles.len(),
            mean_profile_us,
            s_max: latest_profile.as_ref().map_or(0.0, |p| p.s_max),
            top_zones,
            coast_samples,
            coast_c0,
            coast_c2,
            motor_map_advice,
            short_shift_knee_rpm,
            short_shift_top_rpm,
            ..Pr2Row::default()
        };

        let thresholds = ProactiveThresholds {
            flip_min_races: BENCH_RACES_PER_LAP,
            ..ProactiveThresholds::default()
        };
        let mut controller = StrategyController::new(thresholds);
        let mut orders = DriverStrategyOrders::default();
        let mut auto_save_adopted = false;
        let mut banked_in_stint: Option<u32> = None;

        let mut pr1_search_ms = 0.0;
        let mut pr1_races = 0usize;
        let mut pr2_search_ms = 0.0;
        let mut pr2_races = 0usize;
        let mut pr2_batches = 0usize;
        let mut pr2_batch_ms_sum = 0.0;
        let mut cached_cal: Option<(i64, u8, u8, Arc<FittedCalibration>)> = None;
        let mut prev_stops = 0u32;

        // Track consecutive laps where advisory_save holds across roots (mirroring worker.rs).
        let mut adv_held_goal: Option<SaveGoal> = None;
        let mut adv_held_for = 0u32;

        for lap in 2..last_lap {
            let weather_pre = race.end_s(us, lap).and_then(|t| race.weather_at(t));
            let w_step = weather_pre.map_or(0, |w| w.state.step);
            let w_level = weather_pre.map_or(0, |w| w.state.level);
            let is_outlap = actual_stops.contains(&lap);
            let reuse_cal = cached_cal.as_ref().and_then(|(fit_lap, s, l, cal)| {
                let fresh =
                    *fit_lap >= 5 && lap - *fit_lap < 4 && *s == w_step && *l == w_level && !is_outlap;
                fresh.then(|| cal.clone())
            });
            let (root, cal, t) = match root_at_with_options(&race, us, lap, false, true, reuse_cal)
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            if cached_cal
                .as_ref()
                .is_none_or(|(_, _, _, prev)| !Arc::ptr_eq(prev, &cal))
            {
                cached_cal = Some((lap, w_step, w_level, cal.clone()));
            }
            let stops_done = actual_stops.iter().filter(|&&s| s <= lap).count() as u32;
            let current_stint = stops_done + 1;
            if stops_done > prev_stops {
                orders.on_pit_stop_finished(current_stint);
                auto_save_adopted = false;
                banked_in_stint = None;
                adv_held_goal = None;
                adv_held_for = 0;
            }
            prev_stops = stops_done;

            let active_profile = fuel_profiles
                .range(..=lap)
                .next_back()
                .map(|(_, p)| p.clone())
                .or_else(|| latest_profile.clone());

            let push_orders = DriverStrategyOrders {
                default_fuel: StintFuelTarget::Push.into(),
                ..DriverStrategyOrders::default()
            };
            let Ok(sess_pr1_base) =
                search_from(&race, root.clone(), cal.clone(), t, SearchConfig::default())
            else {
                continue;
            };
            let mut sess_pr1 = sess_pr1_base.with_orders(push_orders, current_stint);

            let Ok(sess_pr2_base) =
                search_from(&race, root.clone(), cal.clone(), t, SearchConfig::default())
            else {
                continue;
            };
            let mut sess_pr2 = sess_pr2_base
                .with_orders(orders.clone(), current_stint)
                .with_auto_save_adopted(auto_save_adopted);
            if let Some(prof) = active_profile.clone() {
                sess_pr2 = sess_pr2.with_fuel_profile(Some(prof));
            }

            // Run PR 1 push-only on the exact same seeds.
            let t1 = std::time::Instant::now();
            while sess_pr1.races_done() < BENCH_RACES_PER_LAP {
                let before = sess_pr1.races_done();
                sess_pr1.run_batch(16);
                if sess_pr1.races_done() == before {
                    break;
                }
            }
            pr1_search_ms += t1.elapsed().as_secs_f64() * 1000.0;
            pr1_races += sess_pr1.races_done();
            let snap_pr1 = sess_pr1.snapshot(WakeEvent::LapFinished, t);

            // Run PR 2 fuel-saving on the exact same seeds, timing each 16-race batch.
            while sess_pr2.races_done() < BENCH_RACES_PER_LAP {
                let before = sess_pr2.races_done();
                let tb = std::time::Instant::now();
                sess_pr2.run_batch(16);
                let dt_ms = tb.elapsed().as_secs_f64() * 1000.0;
                if sess_pr2.races_done() == before {
                    break;
                }
                pr2_search_ms += dt_ms;
                pr2_batch_ms_sum += dt_ms;
                pr2_batches += 1;
            }
            pr2_races += sess_pr2.races_done();
            let mut snap_pr2 = sess_pr2.snapshot(WakeEvent::LapFinished, t);

            // Carry cross-root held_for on advisory_save (same as StrategyWorker: only when the
            // advisory save actually beats the active push leader, i.e. `adv.held_for > 0`).
            if let Some(adv) = &mut snap_pr2.advisory_save {
                if adv.held_for > 0
                    && let Move::StayOutSave { goal, .. } = adv.r#move
                {
                    if adv_held_goal == Some(goal) {
                        adv_held_for = adv_held_for.saturating_add(1);
                    } else {
                        adv_held_goal = Some(goal);
                        adv_held_for = 1;
                    }
                    adv.held_for = adv_held_for;
                } else {
                    adv_held_goal = None;
                    adv_held_for = 0;
                    adv.held_for = 0;
                }
            } else {
                adv_held_goal = None;
                adv_held_for = 0;
            }

            let extra_moves = snap_pr2
                .moves_evaluated
                .saturating_sub(snap_pr1.moves_evaluated);
            row.max_extra_moves = row.max_extra_moves.max(extra_moves);
            assert!(
                extra_moves <= super::search::MAX_SAVING_MOVES,
                "{} L{lap}: added {extra_moves} saving moves (> {} budget)",
                entry.name,
                super::search::MAX_SAVING_MOVES
            );
            row.laps += 1;

            if row.first_push_stop_lap.is_none()
                && stops_done == 0
                && let Some(f) = snap_pr1.plans.first().and_then(|p| p.follows.as_ref())
            {
                row.first_push_stop_lap = Some(f.lap_median);
            }

            // Compare best PR 2 saving candidate (advisory or active) against the paired active
            // push baseline on the exact same `common_lap_times` race draws (`lead_over_next`).
            let pr2_save_plan = snap_pr2
                .advisory_save
                .as_ref()
                .or_else(|| {
                    snap_pr2
                        .plans
                        .first()
                        .filter(|p| matches!(p.r#move, Move::StayOutSave { .. }))
                });
            if let Some(save_plan) = pr2_save_plan
                && let Move::StayOutSave { goal, plan } = &save_plan.r#move
                && let Some(lead) = save_plan.lead_over_next
            {
                row.save_laps_offered += 1;
                let save_pct = plan.save_pct_for(current_stint);
                let dt_gain = lead.time_s_mean;
                let dpos_gain = lead.pos_mean;
                if dt_gain > row.best_delta_time_s {
                    row.best_delta_time_s = dt_gain;
                    row.best_delta_pos = dpos_gain;
                    row.best_save_pct = save_pct;
                    row.best_save_goal = format!("{goal:?}");
                    row.best_save_p_dry = save_plan.expected.p_dry;
                }
            }

            // Feed StrategyController + FuelSaveTracker with real telemetry & saving obs.
            let current_lap = lap as u32 + 1;
            let lap_row_us = race.laps.get(&us).and_then(|m| m.get(&lap));
            let clean_green = lap_row_us.is_some_and(|r| r.green && !r.invalid && !r.pit);
            let actual_burn = lap_row_us.and_then(|r| {
                if cal.uses_energy {
                    r.energy_used_pct
                } else {
                    r.fuel_used_l
                }
            });
            let obs = saving_obs.get(&lap).copied().unwrap_or_default();
            let our_car = root.cars.iter().find(|c| c.is_us);
            let mean_push_burn = our_car
                .map(|c| c.burn_per_lap)
                .filter(|b| b.is_finite() && *b > 0.0)
                .or_else(|| active_profile.as_ref().map(|p| p.lap_burn));
            let est_lap_s = lap_row_us
                .and_then(|r| r.time_s)
                .filter(|t| t.is_finite() && *t > 10.0)
                .unwrap_or(100.0);
            let push_margin_laps = our_car.zip(mean_push_burn).and_then(|(c, burn)| {
                (burn > 0.0).then(|| {
                    let rem_laps = root.laps_left(c, est_lap_s) as f64;
                    c.fuel / burn - rem_laps
                })
            });
            let compound_name = race
                .compound_on(us, lap + 1)
                .or_else(|| race.compound_on(us, lap))
                .map(|c| c.name);
            let weather = race.weather_at(t);
            let tick = ControllerTick {
                epoch: 1,
                race: RaceNow {
                    session_time_s: t + 0.5,
                    lap: current_lap,
                    phase: Some("green".into()),
                    pit_stops: stops_done,
                    front_compound: compound_name.clone(),
                    rear_compound: compound_name,
                    ..RaceNow::default()
                },
                wetness_step: weather.map_or(0, |w| w.state.step),
                rain_level: weather.map_or(0, |w| w.state.level),
                strategy: Some(snap_pr2.clone()),
                auto_prepare: true,
                strategy_calls: true,
                auto_fuel_saving: AutoFuelSaving::Auto,
                orders: orders.clone(),
                fuel_profile: active_profile.clone(),
                fuel_capabilities: fuel_caps.clone(),
                short_shift: short_shift.clone(),
                base_push_burn: mean_push_burn,
                uses_energy: cal.uses_energy,
                push_margin_laps_to_target: push_margin_laps,
                live_margin_laps: push_margin_laps,
                live_fuel_left: our_car.map(|c| c.fuel),
                laps_to_flag: our_car.map(|c| root.laps_left(c, est_lap_s) as f64),
                close_rival_ahead: None,
                close_rival_behind: None,
                last_lap_feedback: Some(LapFeedback {
                    lap: lap as u32,
                    clean_green,
                    actual_burn,
                    obs,
                }),
                last_completed_lap: Some(lap as u32),
                rival_behind_s: None,
                time_to_pit_entry_s: Some(45.0),
                past_pit_entry: false,
                speech_pending: false,
                lang: "en".into(),
            };
            for ev in controller.tick(&tick) {
                match ev {
                    ControllerEvent::SetAutoSaveAdopted(adopted) => {
                        auto_save_adopted = adopted;
                        if adopted {
                            row.adopted_count += 1;
                            if banked_in_stint == Some(current_stint) {
                                // Only counts as ping-pong if re-entered below deadband!
                                if let Some(adv) = &snap_pr2.advisory_save
                                    && let Move::StayOutSave { plan, .. } = &adv.r#move
                                    && plan.save_pct_for(current_stint) < 1.5
                                {
                                    row.ping_pong_cycles += 1;
                                }
                            }
                            if let Some(adv) = &snap_pr2.advisory_save {
                                row.adopted_max_p_dry =
                                    row.adopted_max_p_dry.max(adv.expected.p_dry);
                                assert!(
                                    adv.expected.p_dry <= 0.015,
                                    "{} L{current_lap}: adopted save exceeded 1.5% p_dry ({:.4})",
                                    entry.name,
                                    adv.expected.p_dry
                                );
                            }
                        }
                    }
                    ControllerEvent::CallOffSave => {
                        orders.accept_save_plan = false;
                        auto_save_adopted = false;
                    }
                    ControllerEvent::BackoffStintToPush { stint } => {
                        orders.stint_fuel.insert(stint, StintFuelTarget::Push.into());
                        auto_save_adopted = false;
                        row.backoff_lap = Some(current_lap);
                        if row
                            .first_push_stop_lap
                            .is_some_and(|stop_lap| current_lap < stop_lap)
                        {
                            verified_backoff_before_push_window = true;
                        }
                        row.events
                            .push(format!("L{current_lap}: BACKOFF(stint {stint})"));
                    }
                    ControllerEvent::Speak(speech) => match &speech.kind {
                        StrategySpeechKind::RacePlanBrief {
                            stops,
                            first_stop_lap,
                            save_option_pct,
                        } => row.events.push(format!(
                            "L{current_lap}: RACE_PLAN({stops}s, lap={first_stop_lap:?}, save={save_option_pct:?})"
                        )),
                        StrategySpeechKind::PitExitBrief {
                            stint,
                            action,
                            margin_laps,
                            close_rival,
                        } => row.events.push(format!(
                            "L{current_lap}: PIT_EXIT(s{stint}, {action:?}, margin={margin_laps:?}, rival={close_rival:?})"
                        )),
                        StrategySpeechKind::FuelSave(fs_kind) => {
                            match fs_kind {
                                FuelSaveSpeechKind::Initiate(cue) => row.events.push(format!(
                                    "L{current_lap}: INIT({:.1}%, {:?})",
                                    cue.save_pct, cue.goal
                                )),
                                FuelSaveSpeechKind::Propose(cue) => row
                                    .events
                                    .push(format!("L{current_lap}: PROPOSE({:.1}%)", cue.save_pct)),
                                FuelSaveSpeechKind::OnTarget(_) => {
                                    row.events.push(format!("L{current_lap}: ON_TARGET"))
                                }
                                FuelSaveSpeechKind::OverSavingEaseOff(_) => {
                                    row.events.push(format!("L{current_lap}: EASE_OFF"))
                                }
                                FuelSaveSpeechKind::OverSavingDropZone(cue) => row.events.push(
                                    format!("L{current_lap}: DROP_ZONE({:.1}%)", cue.save_pct),
                                ),
                                FuelSaveSpeechKind::UnderSavingTrying(cue) => row.events.push(
                                    format!("L{current_lap}: UNDER({:.1}%)", cue.save_pct),
                                ),
                                FuelSaveSpeechKind::SilentIgnoreNudge(_) => {
                                    row.events.push(format!("L{current_lap}: NUDGE"))
                                }
                                FuelSaveSpeechKind::SilentIgnoreBackoff => {
                                    row.events.push(format!("L{current_lap}: SILENT_BACKOFF"))
                                }
                                FuelSaveSpeechKind::TargetBanked => {
                                    banked_in_stint = Some(current_stint);
                                    row.events.push(format!("L{current_lap}: BANKED"))
                                }
                                FuelSaveSpeechKind::Aborted => {
                                    row.events.push(format!("L{current_lap}: ABORTED"))
                                }
                                FuelSaveSpeechKind::OrderConflict(cue) => row.events.push(format!(
                                    "L{current_lap}: ORDER_CONFLICT({:.1}%)",
                                    cue.save_pct
                                )),
                                FuelSaveSpeechKind::ProgressUpdate {
                                    cue,
                                    actual_save_pct,
                                    push_from_lap,
                                    ..
                                } => row.events.push(format!(
                                    "L{current_lap}: PROGRESS({actual_save_pct:.1}%/{:.1}%, push={push_from_lap:?})",
                                    cue.save_pct
                                )),
                                FuelSaveSpeechKind::WeakSaveOrder {
                                    active_save_pct, ..
                                } => row.events.push(format!(
                                    "L{current_lap}: WEAK_ORDER({active_save_pct:.1}%)"
                                )),
                                FuelSaveSpeechKind::PhaseTransition { lap, next_cue } => {
                                    row.events.push(format!(
                                        "L{current_lap}: PHASE_TRANSITION(L{lap}, save={:?})",
                                        next_cue.as_ref().map(|c| c.save_pct)
                                    ));
                                }
                            }
                        }
                        _ => {}
                    }
                    _ => {}
                }
            }
        }

        row.pr1_ms_per_race = if pr1_races > 0 {
            pr1_search_ms / pr1_races as f64
        } else {
            0.0
        };
        row.pr2_ms_per_race = if pr2_races > 0 {
            pr2_search_ms / pr2_races as f64
        } else {
            0.0
        };
        row.pr2_mean_batch16_ms = if pr2_batches > 0 {
            pr2_batch_ms_sum / pr2_batches as f64
        } else {
            0.0
        };

        assert!(
            row.pr2_ms_per_race <= 35.0,
            "{}: PR 2 search exceeded 35 ms/race budget ({:.2} ms/race)",
            entry.name,
            row.pr2_ms_per_race
        );
        assert!(
            row.pr2_mean_batch16_ms < 500.0,
            "{}: PR 2 batch_size=16 exceeded 500 ms budget ({:.1} ms)",
            entry.name,
            row.pr2_mean_batch16_ms
        );
        assert_eq!(
            row.ping_pong_cycles, 0,
            "{}: TargetBanked <-> Initiate ping-pong detected",
            entry.name
        );

        println!(
            "  done {} ({}): {} laps in {:.1}s (replay {:.1}s) | s_max={:.1}% us/lap={:.0} | \
             PR1 {:.2}ms/r vs PR2 {:.2}ms/r (batch16 {:.0}ms) | best_save={:.1}% dT={:+.1}s",
            row.name,
            row.class,
            row.laps,
            wall_start.elapsed().as_secs_f64(),
            replay_s,
            row.s_max,
            row.mean_profile_us,
            row.pr1_ms_per_race,
            row.pr2_ms_per_race,
            row.pr2_mean_batch16_ms,
            row.best_save_pct,
            row.best_delta_time_s
        );

        // Save one clean multi-stint dry race with a real FuelSaveProfile for calibration &
        // SilentIgnore-before-push-window verification.
        if dry_race_for_cal_check.is_none()
            && !entry.name.contains("rain")
            && !entry.name.contains("Imola")
            && let Some(prof) = latest_profile
            && let Some(&first_stop) = actual_stops.first()
            && first_stop >= 12
        {
            let test_lap = (first_stop / 2).max(6);
            if race
                .laps
                .get(&us)
                .and_then(|m| m.get(&test_lap))
                .is_some_and(clean_pace)
            {
                dry_race_for_cal_check = Some((race, us, test_lap, prof));
            }
        }

        rows.push(row);
    }

    // Print full PR 1 vs PR 2 comparison table.
    println!("\n================ PR 2 SAVED-TELEMETRY FUEL-SAVING BENCHMARK ================");
    println!(
        "{:<30} {:<10} {:>4} {:>5} {:>6} {:>7} {:>7} {:>6} {:>7} {:>6} {:>5}",
        "Recording",
        "Class",
        "Laps",
        "s_max",
        "us/lap",
        "PR1ms",
        "PR2ms",
        "Save%",
        "dTime",
        "dPos",
        "pDry"
    );
    for r in &rows {
        println!(
            "{:<30} {:<10} {:>4} {:>4.1}% {:>6.0} {:>7.2} {:>7.2} {:>5.1}% {:>+6.1}s {:>+6.2} {:>4.1}%",
            r.name,
            r.class,
            r.laps,
            r.s_max,
            r.mean_profile_us,
            r.pr1_ms_per_race,
            r.pr2_ms_per_race,
            r.best_save_pct,
            r.best_delta_time_s,
            r.best_delta_pos,
            r.best_save_p_dry * 100.0,
        );
        println!(
            "    profiles={} goal={} zones=[{}] coast=({:.2},{:.1e},n={}) map={} ss_knee={:?}/{:?} \
             extra_moves<={} offered={} adopted={} backoff={:?}/push_stop={:?}",
            r.profile_laps,
            if r.best_save_goal.is_empty() {
                "-"
            } else {
                r.best_save_goal.as_str()
            },
            r.top_zones,
            r.coast_c0,
            r.coast_c2,
            r.coast_samples,
            r.motor_map_advice,
            r.short_shift_knee_rpm,
            r.short_shift_top_rpm,
            r.max_extra_moves,
            r.save_laps_offered,
            r.adopted_count,
            r.backoff_lap,
            r.first_push_stop_lap,
        );
        if !r.events.is_empty() {
            println!("    fuel_events: {}", r.events.join(" | "));
        }
    }

    assert!(!rows.is_empty(), "expected at least one replayed recording");

    // Invariant 4a: Synthetic tow-surplus check on a real recording's FuelSaveProfile.
    if let Some(real_profile) = profile_for_tow_test {
        let mut tracker = FuelSaveTracker::new();
        let orders = DriverStrategyOrders::default();
        let base_burn = real_profile.lap_burn.max(2.0);
        let save_pct = 3.5_f64.min(real_profile.s_max * 0.7).max(1.5);
        let make_plan = |m: Move, gain: f64| PlanSummary {
            r#move: m,
            rank: 1,
            expected: Expected {
                races: 256,
                pos_mean: 2.0,
                pos_p10: 1.0,
                pos_p90: 3.0,
                laps_mean: 30.0,
                stops_mean: 0.0,
                time_s_mean: 3000.0 - gain,
                time_s_p10: 2990.0,
                time_s_p90: 3010.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: Some(LeadDelta {
                pos_mean: 0.5,
                pos_se: 0.1,
                time_s_mean: gain,
                time_s_se: 1.0,
            }),
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        let adv_snap = StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans: vec![make_plan(Move::StayOut, 0.0)],
            advisory_save: Some(make_plan(
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: StintFuelPlan::single_stint(1, save_pct),
                },
                14.0,
            )),
            rivals: Vec::new(),
        };
        let init_ev = tracker.tick(&FuelTrackerTick {
            epoch: 1,
            lap: 4,
            stint_start_lap: 1,
            pit_stops: 0,
            in_pit_lane: false,
            finished_or_retired: false,
            clean_green_laps_completed: 3,
            mode: AutoFuelSaving::Auto,
            strategy: Some(&adv_snap),
            orders: &orders,
            profile: Some(&real_profile),
            capabilities: None,
            short_shift: None,
            base_push_burn: Some(base_burn),
            uses_energy: real_profile.uses_energy,
            push_margin_laps_to_target: Some(-0.5),
            fuel_left: None,
            lap_fraction: None,
            laps_to_flag: None,
            last_lap: None,
            last_completed_lap: None,
            rival_behind_s: Some(0.8),
        });
        assert!(
            matches!(init_ev.as_slice(), [FuelSaveEvent::AutoInitiate { .. }]),
            "real profile must auto-initiate cleanly: {init_ev:?}"
        );

        let active_snap = StrategySnapshot {
            at_s: 500.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans: vec![
                make_plan(
                    Move::StayOutSave {
                        goal: SaveGoal::SkipFinalSplash,
                        plan: StintFuelPlan::single_stint(1, save_pct),
                    },
                    14.0,
                ),
                make_plan(Move::StayOut, 0.0),
            ],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let tow_burn = base_burn * (1.0 - (save_pct + 2.0) / 100.0);
        for lap in 5..=8_u32 {
            let ev = tracker.tick(&FuelTrackerTick {
                epoch: 1,
                lap,
                stint_start_lap: 1,
                pit_stops: 0,
                in_pit_lane: false,
                finished_or_retired: false,
                clean_green_laps_completed: lap - 1,
                mode: AutoFuelSaving::Auto,
                strategy: Some(&active_snap),
                orders: &orders,
                profile: Some(&real_profile),
                capabilities: None,
                short_shift: None,
                base_push_burn: Some(base_burn),
                uses_energy: real_profile.uses_energy,
                push_margin_laps_to_target: Some(-0.2),
                fuel_left: None,
                lap_fraction: None,
                laps_to_flag: None,
                last_lap: Some(LapFeedback {
                    lap: lap - 1,
                    clean_green: true,
                    actual_burn: Some(tow_burn),
                    obs: LapSavingObs {
                        observed_coast_save_pct: Some(save_pct - 0.3),
                        observed_short_shift: false,
                    },
                }),
                last_completed_lap: Some(lap - 1),
                rival_behind_s: None,
            });
            assert!(
                !ev.iter()
                    .any(|e| matches!(e, FuelSaveEvent::OverSavingEaseOff { .. })),
                "false OverSavingEaseOff on synthetic tow surplus (lap {lap}): {ev:?}"
            );
        }

        // Also verify SilentIgnore auto-backoff before the optimal push stop window (e.g. L18)
        // if no recording naturally triggered a 5-lap unheeded AutoInitiate during replay.
        if !verified_backoff_before_push_window {
            let mut silent_tracker = FuelSaveTracker::new();
            let _ = silent_tracker.tick(&FuelTrackerTick {
                epoch: 1,
                lap: 4,
                stint_start_lap: 1,
                pit_stops: 0,
                in_pit_lane: false,
                finished_or_retired: false,
                clean_green_laps_completed: 3,
                mode: AutoFuelSaving::Auto,
                strategy: Some(&adv_snap),
                orders: &orders,
                profile: Some(&real_profile),
                capabilities: None,
                short_shift: None,
                base_push_burn: Some(base_burn),
                uses_energy: real_profile.uses_energy,
                push_margin_laps_to_target: Some(-0.5),
                fuel_left: None,
                lap_fraction: None,
                laps_to_flag: None,
                last_lap: None,
                last_completed_lap: None,
                rival_behind_s: None,
            });
            let mut backoff_lap = None;
            for lap in 5..=12_u32 {
                let ev = silent_tracker.tick(&FuelTrackerTick {
                    epoch: 1,
                    lap,
                    stint_start_lap: 1,
                    pit_stops: 0,
                    in_pit_lane: false,
                    finished_or_retired: false,
                    clean_green_laps_completed: lap - 1,
                    mode: AutoFuelSaving::Auto,
                    strategy: Some(&active_snap),
                    orders: &orders,
                    profile: Some(&real_profile),
                    capabilities: None,
                    short_shift: None,
                    base_push_burn: Some(base_burn),
                    uses_energy: real_profile.uses_energy,
                    push_margin_laps_to_target: Some(-0.5),
                    fuel_left: None,
                    lap_fraction: None,
                    laps_to_flag: None,
                    last_lap: Some(LapFeedback {
                        lap: lap - 1,
                        clean_green: true,
                        actual_burn: Some(base_burn),
                        obs: LapSavingObs {
                            observed_coast_save_pct: Some(0.0),
                            observed_short_shift: false,
                        },
                    }),
                    last_completed_lap: Some(lap - 1),
                    rival_behind_s: None,
                });
                if ev
                    .iter()
                    .any(|e| matches!(e, FuelSaveEvent::AutoBackoff { stint: 1 }))
                {
                    backoff_lap = Some(lap);
                    break;
                }
            }
            assert!(
                backoff_lap.is_some_and(|l| l <= 10),
                "SilentIgnore must auto-backoff well before push stop window, got {backoff_lap:?}"
            );
            assert_eq!(silent_tracker.state(), FuelSaveState::BackedOff);
            verified_backoff_before_push_window = true;
        }
    }
    assert!(
        verified_backoff_before_push_window,
        "expected verified SilentIgnore auto-backoff before push stop window"
    );

    // Invariant 4b: Zero fit_use / damage_residual_s drift on injected saving & short-shift laps
    // inside a real dry race recording's LapPool.
    if let Some((race, us, test_lap, prof)) = dry_race_for_cal_check {
        let t = race.end_s(us, test_lap).expect("lap end");
        let base_pool = race.pool(Some(t), Some(us));
        let mut ctx = race.context(Some(t), Some(us));
        ctx.live_damage = Some(LiveDamageInput {
            has_bodywork_damage: true,
            body_severity: 1,
            parts_detached: false,
            ignore_pace_loss: false,
            since_lap: test_lap,
            changed_lap: test_lap,
            clean_sector_s: Vec::new(),
            current_sector_s: Vec::new(),
            impact_into_lap_s: None,
        });
        let mut rng_a = KeyedRng::new(77, 0, 0, RngPurpose::ParamDraw);
        let cal_base = base_pool.fit_with_fuel_profile(
            &ctx,
            ShippedPriors::shipped(),
            Some(&prof),
            &mut rng_a,
        );

        let mut inj_pool = race.pool(Some(t), Some(us));
        let template = race.laps[&us].get(&test_lap).expect("clean template lap");
        for k in 1..=3_i64 {
            let mut saving = race.as_ours(template);
            saving.lap = test_lap + k;
            saving.complete = true;
            saving.green = true;
            saving.invalid = false;
            saving.pit = false;
            saving.refuelled = false;
            saving.in_garage = false;
            saving.held_up = false;
            saving.same_class_close = false;
            saving.time_s = saving.time_s.map(|s| s + 0.5);
            saving.fuel_used_l = saving.fuel_used_l.map(|f| f * 0.96);
            saving.energy_used_pct = saving.energy_used_pct.map(|e| e * 0.96);
            saving.observed_coast_save_pct = Some(4.0);
            saving.observed_short_shift = false;
            saving.fuel_saving_active = true;
            inj_pool.push_lap(saving);
        }
        for k in 4..=5_i64 {
            let mut ss = race.as_ours(template);
            ss.lap = test_lap + k;
            ss.complete = true;
            ss.green = true;
            ss.invalid = false;
            ss.pit = false;
            ss.refuelled = false;
            ss.in_garage = false;
            ss.held_up = false;
            ss.same_class_close = false;
            ss.time_s = ss.time_s.map(|s| s + 0.6);
            ss.fuel_used_l = ss.fuel_used_l.map(|f| f * 0.97);
            ss.energy_used_pct = ss.energy_used_pct.map(|e| e * 0.97);
            ss.observed_coast_save_pct = Some(0.0);
            ss.observed_short_shift = true;
            ss.fuel_saving_active = false;
            inj_pool.push_lap(ss);
        }
        let mut rng_b = KeyedRng::new(77, 0, 0, RngPurpose::ParamDraw);
        let cal_inj = inj_pool.fit_with_fuel_profile(
            &ctx,
            ShippedPriors::shipped(),
            Some(&prof),
            &mut rng_b,
        );
        let dry_comp = Compound::from_name("Medium");
        let base_use = cal_base.our_mean_use_per_lap(&dry_comp, 0.0);
        let inj_use = cal_inj.our_mean_use_per_lap(&dry_comp, 0.0);
        assert!(
            (base_use - inj_use).abs() < 1e-9,
            "injected saving/short-shift laps drifted fit_use: {base_use:.6} -> {inj_use:.6}",
        );
        assert!(
            (cal_base.damage_residual_s - cal_inj.damage_residual_s).abs() < 1e-9,
            "injected saving/short-shift laps drifted damage_residual_s: {:.6} -> {:.6}",
            cal_base.damage_residual_s,
            cal_inj.damage_residual_s
        );
        println!(
            "\nCalibration isolation check ({} L{test_lap}): fit_use {base_use:.4}=={inj_use:.4}, \
             damage_residual_s {:.4}=={:.4}, eta {:.2}±{:.2} -> {:.2}±{:.2} | tow_surplus=0 false \
             EaseOffLift | silent_backoff_before_push_stop=OK",
            race.src.name,
            cal_base.damage_residual_s,
            cal_inj.damage_residual_s,
            cal_base.eta_mean,
            cal_base.eta_sd,
            cal_inj.eta_mean,
            cal_inj.eta_sd,
        );
    }
}

#[test]
fn dual_lap_save_and_accept_save_plan_prevent_target_oscillation_and_fire_periodic_updates() {
    use super::{
        SaveGoal,
        controller::{
            CloseRival, ControllerEvent, ControllerTick, FuelSaveSpeechKind, PitExitFuelAction,
            StrategyController, StrategySpeechKind,
        },
        fuel_tracker::LapFeedback,
        orders::DriverStrategyOrders,
        simulator::tests::{
            US, calibration_from, dry, dry_forecast, medium, pool_lap, race, rival, treaded, us,
        },
    };
    use crate::{
        config::AutoFuelSaving,
        engineer::{
            proactive::ProactiveThresholds,
            tool::{
                RaceNow,
                derived::fuel_save::{CurvePoint, FuelSaveProfile, LapSavingObs, LiftStep, RankedZone},
            },
            weather::test_model::fitted,
        },
    };

    let push_burn = 2.64;
    let lap_s = 95.5;
    let leader_lap_s = 94.5;
    let mut pool = LapPool::default();
    for lap in 1..=8 {
        let mut row = pool_lap(US, lap, lap_s, None);
        row.is_player = true;
        row.fuel_used_l = Some(push_burn);
        row.energy_used_pct = None;
        pool.push_lap(row);
        let mut lead = pool_lap(2, lap, leader_lap_s, None);
        lead.is_player = false;
        lead.fuel_used_l = Some(push_burn);
        lead.energy_used_pct = None;
        pool.push_lap(lead);
    }
    let cal = Arc::new(calibration_from(&pool, 1.0, &[medium()]));
    let mut dry_model = fitted();
    dry_model.rain.on.a = -100.0;
    let model = Arc::new(dry_model);

    let profile = FuelSaveProfile {
        curve: vec![
            CurvePoint { save_pct: 0.0, dt_ideal_s: 0.0, dt_fixed_s: 0.0 },
            CurvePoint { save_pct: 2.0, dt_ideal_s: 0.08, dt_fixed_s: 0.24 },
            CurvePoint { save_pct: 4.0, dt_ideal_s: 0.18, dt_fixed_s: 0.50 },
            CurvePoint { save_pct: 6.0, dt_ideal_s: 0.34, dt_fixed_s: 0.90 },
            CurvePoint { save_pct: 10.0, dt_ideal_s: 0.72, dt_fixed_s: 1.80 },
        ],
        s_max: 10.0,
        ranked_zones: vec![RankedZone {
            turn_index: 1,
            name: "Turn 1".into(),
            brake_start_m: 800.0,
            max_lift_m: 150.0,
            max_save_pct: 4.0,
            best_cost_s_per_pct: 0.04,
            steps: vec![LiftStep {
                lift_m: 150.0,
                save_pct: 4.0,
                dt_ideal_s: 0.16,
                dt_fixed_s: 0.44,
            }],
        }],
        uses_energy: false,
        lap_burn: push_burn,
        wot_burn_rate: 0.04,
    };

    let mut ctrl = StrategyController::new(ProactiveThresholds {
        flip_min_races: 64,
        ..ProactiveThresholds::default()
    });
    let mut orders = DriverStrategyOrders::default();
    let mut fuel_l = 75.0 - 2.0 * push_burn;
    // Race clock sits right on the 57-lap `ceil()` boundary at our 95.5 s/lap pace (~5444 s),
    // while the faster leader (94.5 s/lap) forces 57-58 laps (2 stops at push, 1 stop with ~5-6% save).
    let total_race_s = 5444.0;

    // Lap 3: opening RacePlanBrief fires (2 stops at push, saving option noted).
    let run_root = |laps_done: u32, fuel: f64, rem_s: f64, ord: &DriverStrategyOrders, stint: u32, adopted: bool, pit_stops: u32| {
        let car = CarSimState {
            laps: laps_done,
            fuel,
            tank: 75.0,
            burn_per_lap: push_burn,
            race_time_s: f64::from(laps_done) * lap_s,
            tyres: super::CornerTyre::matched(&medium(), f64::from(laps_done), None),
            ..treaded(us(medium()), None)
        };
        let leader = CarSimState {
            laps: laps_done,
            fuel,
            tank: 75.0,
            burn_per_lap: push_burn,
            race_time_s: (f64::from(laps_done) * leader_lap_s - 25.0).max(0.0),
            tyres: super::CornerTyre::matched(&medium(), f64::from(laps_done), None),
            ..treaded(rival(medium()), None)
        };
        let root = race(
            RaceLength::Timed {
                time_left_s: rem_s,
                extra_lap: false,
            },
            dry(),
            vec![leader, car],
        );
        let mut sess = SearchSession::new(
            root,
            cal.clone(),
            model.clone(),
            dry_forecast(),
            vec![medium()],
            None,
            SearchConfig::default(),
        )
        .with_fuel_profile(Some(profile.clone()))
        .with_auto_save_adopted(adopted)
        .with_orders(ord.clone(), stint);
        sess.run_batch(256);
        sess.snapshot_for_root(WakeEvent::LapFinished, total_race_s - rem_s, pit_stops, false)
    };

    let snap3 = run_root(2, fuel_l, total_race_s - 2.0 * lap_s, &orders, 1, false, 0);
    let snap3_top = snap3.plans.first().cloned();
    let ev3 = ctrl.tick(&ControllerTick {
        epoch: 1,
        race: RaceNow {
            lap: 3,
            pit_stops: 0,
            session_time_s: 2.0 * lap_s,
            phase: Some("green".into()),
            front_compound: Some("Medium".into()),
            rear_compound: Some("Medium".into()),
            ..RaceNow::default()
        },
        strategy: Some(snap3),
        strategy_calls: true,
        auto_fuel_saving: AutoFuelSaving::Propose,
        orders: orders.clone(),
        fuel_profile: Some(profile.clone()),
        base_push_burn: Some(push_burn),
        lang: "en".into(),
        ..ControllerTick::default()
    });
    assert!(
        ev3.iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(s)
                if matches!(s.kind, StrategySpeechKind::RacePlanBrief { stops: 2, .. })
        )),
        "expected L3 RacePlanBrief for 2-stop push race, got {ev3:?}; top={snap3_top:?}"
    );

    // Lap 4: pilot accepts Bono's live saving plan (`accept_save_plan = true`).
    // Run laps 4..=12 with a borderline remaining-time wobble (+/-35 s between L6 and L7)
    // while saving ~5.5%: verify immediate activation, zero false Aborted, steady targets,
    // and periodic 3-lap ProgressUpdate calls.
    orders.accept_save_plan = true;
    let mut adopted = false;
    let mut initiated = false;
    let mut progress_updates = 0usize;
    let mut observed_targets = Vec::new();
    let mut driver_save_pct = 5.5_f64;

    for lap in 4..=12_u32 {
        let save_burn = push_burn * (1.0 - driver_save_pct / 100.0);
        fuel_l -= save_burn;
        // Small clock jitter across the integer `ceil(rem_s / ref_lap_s)` boundary flips
        // `laps_left` by +/-1 lap while the faster leader still forces the +1-lap race length.
        let wobble_s = if lap % 2 == 0 { 4.0 } else { -4.0 };
        let rem_s = total_race_s - f64::from(lap - 1) * lap_s + wobble_s;
        let snap = run_root(lap - 1, fuel_l, rem_s, &orders, 1, adopted, 0);
        if let Some(save_pct) = snap.plans.iter().find_map(|p| match &p.r#move {
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan,
            } => Some(plan.save_pct_for(1)),
            _ => None,
        }) {
            observed_targets.push(save_pct);
            driver_save_pct = save_pct;
        }
        let ev = ctrl.tick(&ControllerTick {
            epoch: 1,
            race: RaceNow {
                lap,
                pit_stops: 0,
                session_time_s: f64::from(lap - 1) * lap_s,
                phase: Some("green".into()),
                front_compound: Some("Medium".into()),
                rear_compound: Some("Medium".into()),
                ..RaceNow::default()
            },
            strategy: Some(snap),
            strategy_calls: true,
            auto_fuel_saving: AutoFuelSaving::Propose,
            orders: orders.clone(),
            fuel_profile: Some(profile.clone()),
            base_push_burn: Some(push_burn),
            live_fuel_left: Some(fuel_l),
            laps_to_flag: Some(rem_s / lap_s),
            last_lap_feedback: Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(save_burn),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(driver_save_pct),
                    observed_short_shift: false,
                },
            }),
            last_completed_lap: Some(lap - 1),
            lang: "en".into(),
            ..ControllerTick::default()
        });
        for e in &ev {
            match e {
                ControllerEvent::SetAutoSaveAdopted(a) => adopted = *a,
                ControllerEvent::Speak(s) => match &s.kind {
                    StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(_)) => {
                        initiated = true;
                    }
                    StrategySpeechKind::FuelSave(FuelSaveSpeechKind::ProgressUpdate { .. }) => {
                        progress_updates += 1;
                    }
                    StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Aborted) => {
                        panic!("borderline timed race must not falsely abort on L{lap}: {ev:?}");
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    assert!(initiated, "accept_save_plan must initiate ActiveAuto");
    assert!(
        progress_updates >= 2,
        "expected >= 2 periodic 3-lap ProgressUpdates across L4..=12, got {progress_updates}"
    );
    assert!(
        observed_targets.len() >= 6,
        "expected CutStopAcrossRace save plan present across L4..=12: {observed_targets:?}"
    );
    let max_t = observed_targets.iter().copied().fold(0.0_f64, f64::max);
    let min_t = observed_targets.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        max_t - min_t < 1.5,
        "dual-lap saving target must stay stable despite lap-boundary wobble: {observed_targets:?}"
    );

    // Stint 2 pit exit: actionable PitExitBrief with margin + close rival, then TargetBanked on final stint.
    orders.on_pit_stop_finished(2);
    assert!(orders.accept_save_plan, "accept_save_plan must persist across pit stop");
    let _ = ctrl.tick(&ControllerTick {
        epoch: 1,
        race: RaceNow {
            lap: 29,
            pit_stops: 0,
            in_pit_lane: true,
            session_time_s: 2770.0,
            phase: Some("green".into()),
            ..RaceNow::default()
        },
        strategy_calls: true,
        orders: orders.clone(),
        lang: "en".into(),
        ..ControllerTick::default()
    });
    let snap_exit = run_root(29, 75.0, 26.0 * lap_s, &orders, 2, false, 1);
    let ev_exit = ctrl.tick(&ControllerTick {
        epoch: 1,
        race: RaceNow {
            lap: 30,
            pit_stops: 1,
            in_pit_lane: false,
            session_time_s: 2810.0,
            phase: Some("green".into()),
            front_compound: Some("Medium".into()),
            rear_compound: Some("Medium".into()),
            ..RaceNow::default()
        },
        strategy: Some(snap_exit),
        strategy_calls: true,
        auto_fuel_saving: AutoFuelSaving::Propose,
        orders: orders.clone(),
        fuel_profile: Some(profile.clone()),
        base_push_burn: Some(push_burn),
        live_margin_laps: Some(0.45),
        push_margin_laps_to_target: Some(0.20),
        close_rival_behind: Some(("Rabin".into(), 0.3)),
        lang: "en".into(),
        ..ControllerTick::default()
    });
    assert!(
        ev_exit.iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(s)
                if matches!(
                    &s.kind,
                    StrategySpeechKind::PitExitBrief {
                        stint: 2,
                        action: PitExitFuelAction::Push { explicit_order: false },
                        close_rival: Some(CloseRival { name, ahead: false, .. }),
                        ..
                    } if name == "Rabin"
                )
        )),
        "expected actionable PitExitBrief with Rabin on stint 2 exit, got {ev_exit:?}"
    );

    // Final stint: after observing tight margin (0.20), clearing margin >= 0.75 across 2 snapshots
    // fires TargetBanked even from Idle!
    let mut banked = false;
    for (lap, rem_laps, margin) in [(31_u32, 25.0, 0.20), (32, 24.0, 0.85), (33, 23.0, 0.90)] {
        let snap = run_root(
            lap - 1,
            ((rem_laps + margin + 1.0) * push_burn).min(75.0),
            rem_laps * lap_s,
            &orders,
            2,
            false,
            1,
        );
        let ev = ctrl.tick(&ControllerTick {
            epoch: 1,
            race: RaceNow {
                lap,
                pit_stops: 1,
                session_time_s: 2810.0 + f64::from(lap - 30) * lap_s,
                phase: Some("green".into()),
                front_compound: Some("Medium".into()),
                rear_compound: Some("Medium".into()),
                ..RaceNow::default()
            },
            strategy: Some(snap),
            strategy_calls: true,
            auto_fuel_saving: AutoFuelSaving::Propose,
            orders: orders.clone(),
            fuel_profile: Some(profile.clone()),
            base_push_burn: Some(push_burn),
            push_margin_laps_to_target: Some(margin),
            lang: "en".into(),
            ..ControllerTick::default()
        });
        if ev.iter().any(|e| {
            matches!(
                e,
                ControllerEvent::Speak(s)
                    if matches!(s.kind, StrategySpeechKind::FuelSave(FuelSaveSpeechKind::TargetBanked))
            )
        }) {
            banked = true;
        }
    }
    assert!(banked, "final stint must emit TargetBanked once margin clears >= 0.75");
}

#[test]
fn multistop_and_rain_paired_stops_mean_never_false_banks() {
    use super::{
        SaveGoal, StintFuelPlan,
        fuel_tracker::{FuelSaveEvent, FuelSaveState, FuelSaveTracker, FuelTrackerTick},
        orders::DriverStrategyOrders,
        search::{Expected, PlanSummary, StopForecast, StopTyreAction, StrategySnapshot},
        simulator::tests::{
            US, calibration_from, dry, dry_forecast, medium, pool_lap, race, treaded, us,
        },
    };
    use crate::{
        config::AutoFuelSaving,
        engineer::{
            tool::derived::fuel_save::{CurvePoint, FuelSaveProfile},
            weather::test_model::fitted,
        },
    };

    // Part A: Real SearchSession 3-stop dry race (80 laps, 27 push laps/tank) cut to 2 stops.
    let push_burn = 2.64;
    let mut pool = LapPool::default();
    for lap in 1..=6 {
        let mut row = pool_lap(US, lap, 95.0, None);
        row.is_player = true;
        row.fuel_used_l = Some(push_burn);
        row.energy_used_pct = None;
        pool.push_lap(row);
    }
    let cal = Arc::new(calibration_from(&pool, 1.0, &[medium()]));
    let mut dry_model = fitted();
    dry_model.rain.on.a = -100.0;
    let model = Arc::new(dry_model);
    let profile = FuelSaveProfile {
        curve: vec![
            CurvePoint { save_pct: 0.0, dt_ideal_s: 0.0, dt_fixed_s: 0.0 },
            CurvePoint { save_pct: 4.0, dt_ideal_s: 0.18, dt_fixed_s: 0.50 },
            CurvePoint { save_pct: 8.0, dt_ideal_s: 0.50, dt_fixed_s: 1.30 },
        ],
        s_max: 8.0,
        ranked_zones: Vec::new(),
        uses_energy: false,
        lap_burn: push_burn,
        wot_burn_rate: 0.04,
    };
    let orders = DriverStrategyOrders {
        accept_save_plan: true,
        ..DriverStrategyOrders::default()
    };

    // Early in Stint 1 (L5, 84 laps left = total 88, fuel 64.4 L): push needs 3 stops, while
    // saving ~4-5% cuts to 2 stops.
    let car_early = CarSimState {
        laps: 4,
        fuel: 64.4,
        tank: 75.0,
        burn_per_lap: push_burn,
        ..treaded(us(medium()), None)
    };
    let mut sess_early = SearchSession::new(
        race(RaceLength::Laps { total: 88 }, dry(), vec![car_early]),
        cal.clone(),
        model.clone(),
        dry_forecast(),
        vec![medium()],
        None,
        SearchConfig::default(),
    )
    .with_fuel_profile(Some(profile.clone()))
    .with_orders(orders.clone(), 1);
    sess_early.run_batch(256);
    let snap_early = sess_early.snapshot(WakeEvent::LapFinished, 400.0);
    let stay_early = snap_early
        .plans
        .iter()
        .find(|p| matches!(p.r#move, Move::StayOut))
        .expect("StayOut in 3-stop race");
    let save_early = snap_early
        .plans
        .iter()
        .find(|p| matches!(p.r#move, Move::StayOutSave { goal: SaveGoal::CutStopAcrossRace, .. }))
        .expect("CutStopAcrossRace in 3-stop race");
    assert!(
        stay_early.expected.stops_mean >= 2.8 && save_early.expected.stops_mean <= 2.2,
        "expected 3-stop push ({:.2}) cut to 2-stop save ({:.2})",
        stay_early.expected.stops_mean,
        save_early.expected.stops_mean
    );

    let mut tracker = FuelSaveTracker::new();
    let tick_of = |tracker: &mut FuelSaveTracker, lap: u32, snap: &StrategySnapshot| {
        tracker.tick(&FuelTrackerTick {
            epoch: 1,
            lap,
            stint_start_lap: 1,
            pit_stops: 0,
            in_pit_lane: false,
            finished_or_retired: false,
            clean_green_laps_completed: lap.saturating_sub(1),
            mode: AutoFuelSaving::Auto,
            strategy: Some(snap),
            orders: &orders,
            profile: Some(&profile),
            capabilities: None,
            short_shift: None,
            base_push_burn: Some(push_burn),
            uses_energy: false,
            push_margin_laps_to_target: Some(-1.0),
            fuel_left: None,
            lap_fraction: None,
            laps_to_flag: None,
            last_lap: None,
            last_completed_lap: None,
            rival_behind_s: None,
        })
    };
    let ev0 = tick_of(&mut tracker, 5, &snap_early);
    assert!(ev0.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })));

    // Mid-stint (L10, push still needs 3 stops): must NOT false-bank!
    let mut snap_mid = snap_early.clone();
    snap_mid.at_s = 900.0;
    let ev_mid = tick_of(&mut tracker, 10, &snap_mid);
    assert!(
        !ev_mid.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
        "must not false-bank while push still takes 3 stops: {ev_mid:?}"
    );

    // Part B: Mixed-rain race where wet stops add +0.25 stops to BOTH push (3.25) and save (2.25).
    let make_rain_snap = |at_s: f64, save_stops: f64, stay_stops: f64| {
        let make_plan = |m: Move, stops_mean: f64| PlanSummary {
            r#move: m,
            rank: 1,
            expected: Expected {
                races: 256,
                pos_mean: 3.0,
                pos_p10: 2.0,
                pos_p90: 4.0,
                laps_mean: 80.0,
                stops_mean,
                time_s_mean: 7600.0,
                time_s_p10: 7590.0,
                time_s_p90: 7610.0,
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
            follows: Some(StopForecast {
                share: 1.0,
                lap_p10: 27,
                lap_median: 28,
                lap_p90: 29,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }),
            outlap_traffic: None,
        };
        StrategySnapshot {
            at_s,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![
                make_plan(
                    Move::StayOutSave {
                        goal: SaveGoal::CutStopAcrossRace,
                        plan: StintFuelPlan::single_stint(1, 5.0),
                    },
                    save_stops,
                ),
                make_plan(Move::StayOut, stay_stops),
            ],
            advisory_save: None,
            rivals: Vec::new(),
        }
    };

    // Rain banks only once push stops truly drop >= 0.5 (3.25 -> 2.27 matching 2.25).
    let mut rain_bank = FuelSaveTracker::new();
    let r0 = make_rain_snap(100.0, 2.25, 3.25);
    let _ = tick_of(&mut rain_bank, 5, &r0);
    let r_hold = make_rain_snap(200.0, 2.25, 2.85);
    assert!(tick_of(&mut rain_bank, 15, &r_hold).is_empty());
    let r_bank1 = make_rain_snap(300.0, 2.25, 2.27);
    assert!(tick_of(&mut rain_bank, 25, &r_bank1).is_empty());
    let r_bank2 = make_rain_snap(400.0, 2.25, 2.27);
    let ev_rb = tick_of(&mut rain_bank, 26, &r_bank2);
    assert!(
        ev_rb.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { stint: 1, clear_adoption: true })),
        "rain race must bank once push drops from 3.25 to 2.27 matching save 2.25: {ev_rb:?}"
    );

    // Rain surge where save fails (both end at 3.25): must emit Aborted, NEVER TargetBanked!
    let mut rain_fail = FuelSaveTracker::new();
    let _ = tick_of(&mut rain_fail, 5, &r0);
    let rf1 = make_rain_snap(200.0, 3.25, 3.25);
    let _ = tick_of(&mut rain_fail, 12, &rf1);
    let rf2 = make_rain_snap(300.0, 3.25, 3.25);
    let ev_rf = tick_of(&mut rain_fail, 13, &rf2);
    assert!(
        ev_rf.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { stint: 1, clear_adoption: true })),
        "failed rain save (both 3.25) must abort: {ev_rf:?}"
    );
    assert!(
        !ev_rf.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
        "failed rain save must NEVER false-bank: {ev_rf:?}"
    );
    assert_eq!(rain_fail.state(), FuelSaveState::Idle);
}

#[test]
fn replay_root_push_burn_does_not_drift_on_saving_or_short_shift_laps() {
    use crate::engineer::{
        strategy::SaveGoal,
        tool::{
            derived::fuel_save::{CurvePoint, FuelSaveProfile},
            replay::LapTruth,
        },
        weather::{scenario::WeatherState, test_model},
    };

    const SRC: Source = Source {
        name: "synthetic-watkins-saving",
        path: "",
        online: true,
    };
    let us = 9_i64;
    let rival = 1_i64;
    let med = Compound::from_name("Medium");
    let session = SessionId {
        session_type: "race".into(),
        number: 1,
    };

    let mut laps = Vec::new();
    let mut truth = BTreeMap::new();
    let mut fuel_us = 75.0_f64;
    let mut t_us = 0.0_f64;
    let mut t_rival = 0.0_f64;

    // 20 laps of a 57-lap, 75 L tank LMP2 race:
    // - L1..=L4: clean push at 2.64 L/lap
    // - L5..=L16: recorded lift-and-coast saving at 2.50 L/lap (coast 3.8%, fuel_saving_active = false)
    // - L17..=L20: recorded short-shift saving at 2.50 L/lap (coast 0.0%, short_shift = true)
    for lap in 1..=20_i64 {
        let is_lico = (5..=16).contains(&lap);
        let is_ss = lap >= 17;
        let used_us = if is_lico || is_ss { 2.50 } else { 2.64 };
        let lap_s = if is_lico || is_ss { 95.1 } else { 94.8 };
        let start_us = fuel_us;
        fuel_us -= used_us;

        laps.push(LapRow {
            session: session.clone(),
            track: "Watkins Glen International".into(),
            vehicle_id: us,
            lap,
            is_player: true,
            car_model: "Oreca 07".into(),
            class: "LMP2_ELMS".into(),
            time_s: Some(lap_s),
            complete: true,
            green: true,
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            wetness_avg_pct: Some(0.0),
            track_temp_c: Some(30.0),
            fuel_start_l: Some(start_us),
            fuel_used_l: Some(used_us),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
            start_s: Some(t_us),
            observed_coast_save_pct: Some(if is_lico { 3.8 } else { 0.0 }),
            observed_short_shift: is_ss,
            fuel_saving_active: false,
            ..LapRow::default()
        });
        truth.insert(
            (us, lap),
            LapTruth {
                start_s: Some(t_us),
                end_s: Some(t_us + lap_s),
                fuel_start_l: Some(start_us),
                fuel_used_l: Some(used_us),
                wear_pct: Some(1.0),
                life_start_pct: Some(100.0 - (lap - 1) as f64),
                corners_changed: [false; 4],
            },
        );
        t_us += lap_s;

        laps.push(LapRow {
            session: session.clone(),
            track: "Watkins Glen International".into(),
            vehicle_id: rival,
            lap,
            is_player: false,
            car_model: "Oreca 07".into(),
            class: "LMP2_ELMS".into(),
            time_s: Some(94.8),
            complete: true,
            green: true,
            front_compound: Some(med.clone()),
            rear_compound: Some(med.clone()),
            wetness_avg_pct: Some(0.0),
            track_temp_c: Some(30.0),
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
            start_s: Some(t_rival),
            ..LapRow::default()
        });
        truth.insert(
            (rival, lap),
            LapTruth {
                start_s: Some(t_rival),
                end_s: Some(t_rival + 94.8),
                fuel_start_l: Some(75.0 - 2.64 * (lap - 1) as f64),
                fuel_used_l: Some(2.64),
                wear_pct: Some(1.0),
                life_start_pct: Some(100.0 - (lap - 1) as f64),
                corners_changed: [false; 4],
            },
        );
        t_rival += 94.8;
    }

    let model = Arc::new(test_model::fitted());
    let forecast = test_model::flat_forecast(0.0, 0, 5400.0);
    let weather = vec![WeatherNow {
        state: WeatherState {
            t: 0.0,
            level: 0,
            water: 0.0,
            step: 0,
            track_c: 30.0,
        },
        forecast,
        model,
        surprise: None,
        outlook: None,
        at: 0.0,
    }];
    let fit = FitContext {
        session,
        track: "Watkins Glen International".into(),
        class: "LMP2_ELMS".into(),
        game_build: Some(15000),
        cars: vec![
            CarNow {
                vehicle_id: us,
                is_player: true,
                class: "LMP2_ELMS".into(),
                car_model: Some("Oreca 07".into()),
                laps_completed: 20,
                tank_capacity_l: Some(75.0),
                energy_left_pct: Some(0.0),
                in_garage: false,
                finish_status: None,
            },
            CarNow {
                vehicle_id: rival,
                is_player: false,
                class: "LMP2_ELMS".into(),
                car_model: Some("Oreca 07".into()),
                laps_completed: 20,
                tank_capacity_l: Some(75.0),
                energy_left_pct: Some(0.0),
                in_garage: false,
                finish_status: None,
            },
        ],
        compounds: vec![med.clone()],
        estimated_lap_time_s: Some(94.8),
        track_temp_c: Some(30.0),
        air_temp_c: Some(22.0),
        tire_warmers: Some(true),
        game_use_per_lap: None,
        fuel_use_multiplier: Some(1.0),
        tyre_wear_multiplier: Some(1.0),
        min_stop_s: None,
        live_damage: None,
    };

    let replayed = Replay {
        fit,
        us,
        laps,
        stops: Vec::new(),
        stop_fuel_l: BTreeMap::new(),
        truth,
        weather,
        green_s: Some(0.0),
        clock_ends_s: None,
        max_laps: Some(57),
        extra_lap: false,
        fuel_profiles: BTreeMap::new(),
        saving_obs: BTreeMap::new(),
        fuel_save_compute_us: Vec::new(),
        coast_model: (1.2, 3.5e-4, 0),
        fuel_capabilities: None,
        short_shift: None,
    };
    let race = Race::new(&SRC, replayed);

    let profile = FuelSaveProfile {
        curve: vec![
            CurvePoint {
                save_pct: 0.0,
                dt_ideal_s: 0.0,
                dt_fixed_s: 0.0,
            },
            CurvePoint {
                save_pct: 10.0,
                dt_ideal_s: 0.5,
                dt_fixed_s: 1.5,
            },
        ],
        s_max: 10.0,
        ranked_zones: Vec::new(),
        uses_energy: false,
        lap_burn: 2.64,
        wot_burn_rate: 0.04,
    };

    for lap in [4_i64, 11, 12, 16, 20] {
        let burn_med = race.burn(us, Some(lap)).expect("push burn median");
        assert!(
            (burn_med - 2.64).abs() < 1e-6,
            "L{lap}: Race::burn drifted on saving laps ({burn_med:.4} vs 2.64)"
        );

        let (root, cal, t) =
            root_at_with_options(&race, us, lap, false, true, None).expect("root at lap");
        let root_us = root.cars.iter().find(|c| c.is_us).expect("our car");
        let cal_burn = cal.our_mean_use_per_lap(&med, 0.0);
        assert!(
            (root_us.burn_per_lap - cal_burn).abs() < 1e-9,
            "L{lap}: root.burn_per_lap ({:.4}) must match cal.our_mean_use_per_lap ({:.4})",
            root_us.burn_per_lap,
            cal_burn
        );
        assert!(
            (root_us.burn_per_lap - 2.64).abs() < 0.02,
            "L{lap}: root.burn_per_lap drifted on saving laps ({:.4} vs 2.64)",
            root_us.burn_per_lap
        );

        if matches!(lap, 11 | 12 | 16) {
            let sess = search_from(&race, root, cal, t, SearchConfig::default())
                .expect("search session")
                .with_fuel_profile(Some(profile.clone()));
            assert!(
                sess.moves().iter().any(|m| matches!(
                    m,
                    Move::StayOutSave {
                        goal: SaveGoal::CutStopAcrossRace,
                        ..
                    }
                )),
                "L{lap}: expected CutStopAcrossRace saving move at 2.64 L/lap push burn, got {:?}",
                sess.moves()
            );
        }
    }

    // Also verify Race::burn falls back cleanly when every lap > 1 is a saving lap.
    let mut all_saving_race = race;
    for row in all_saving_race.laps.get_mut(&us).unwrap().values_mut() {
        row.observed_coast_save_pct = Some(4.0);
    }
    let fallback = all_saving_race
        .burn(us, Some(10))
        .expect("fallback burn when all laps are saving");
    assert!(
        fallback.is_finite() && fallback > 2.4 && fallback < 2.7,
        "unexpected all-saving fallback burn: {fallback}"
    );
}
