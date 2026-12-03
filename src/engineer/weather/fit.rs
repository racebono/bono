//! Fitting the model's numbers to the history of session logs, after a session ends, on a
//! background thread. Every fit starts from the current numbers (started from defaults, the water
//! fit settles in poor optima) and is bounded: at most [`MAX_EVALS`] evaluations each.
//!
//! The fits follow the exploratory ones in `D:\LMUData\weather\fit`: the water model as
//! `r24_loo.py` (mean step error on a 2 s grid), the rain model as `rain_model.py` (maximum
//! likelihood of the level paths, with the same weak prior).

use super::{
    Fitted, ForecastPoint, LogLinear, RainParams, Spread, TrackTempFit, WaterParams,
    history::{SessionLog, value_at},
    rain::{BLOCKED, lead_s, next_boundary, sky_level, stretch, stretch_led},
    scenario::is_night,
    water::{Tracker, dew_point_c, drying_rate, step_after, water_after},
};

/// The most evaluations a fit may take
pub const MAX_EVALS: usize = 4000;
/// The most a held-out water fit may take (one per wet session, for the spread): from numbers
/// fitted on nearly the same sessions it has little to move
const HELD_OUT_EVALS: usize = MAX_EVALS / 8;
/// The water model's grid (s), as `r24_loo.py`
const DT: f64 = 2.0;
/// A rain change reversed within this many seconds is dropped, as `rain_model.py`
pub(super) const FLICKER_S: f64 = 10.0;
/// The weak prior on the rain rates (`rain_model.py`): slopes ~ N(0, 3), intercepts ~ N(−6, 3), so a
/// rate with no moves at some chance doesn't run off to an absurd value
const PRIOR_SD: f64 = 3.0;
const PRIOR_INTERCEPT: f64 = -6.0;
/// The bounds on each fitted log-sd of the scenario spread. Above 1.5 the 10–90% band of a
/// multiplier spans a factor of almost 50, twice the widest width measured (0.75), so the
/// scenarios would say nothing and rollouts would see rates hundreds of times the fitted ones.
/// Under 0.1 they'd be narrower than two repeated runs differ (5–10% per drying step).
const MAX_LOG_SD: f64 = 1.5;
const MIN_LOG_SD: f64 = 0.1;
/// A spread is measured only on at least this many held-out sessions; else the current one stays
const MIN_SPREAD_SESSIONS: usize = 3;
/// ...and a water width only on at least this many held-out step times
const MIN_SPREAD_STEPS: usize = 10;
/// The largest held-out step multiplier looked for, in log: e^4 is about 55 times the rate
const MAX_LOG_MULT: f64 = 4.0;
/// The standard normal's 90% quantile: a lognormal's 10–90% band is its median × e^(±1.2816 sd)
const Z90: f64 = 1.2816;
/// How far a step change is predicted past the session's end (s), its inputs held
const HORIZON_S: f64 = 3600.0;
/// The spread is measured on at most this many water sessions, the most recent: each needs a
/// held-out fit on the others, so the cost grows with the square of their number
const MAX_SPREAD_SESSIONS: usize = 30;
/// A refit is kept if its error on the reference sessions rises by no more than this factor
const GATE: f64 = 1.10;
/// Wet sessions from a newer build that make it the reference
const NEWER_BUILD_SESSIONS: usize = 3;

/// Minimises `f` from `start` by Nelder–Mead, with an initial simplex of `step` along each axis.
/// Stops after `max_evals` evaluations, or once the simplex and its values have converged. A NaN
/// counts as +∞.
pub fn nelder_mead(
    f: impl Fn(&[f64]) -> f64,
    start: &[f64],
    step: &[f64],
    max_evals: usize,
) -> Vec<f64> {
    const X_TOL: f64 = 1e-8;
    const F_TOL: f64 = 1e-12;
    let n = start.len();
    let evals = std::cell::Cell::new(0);
    let eval = |x: &[f64]| {
        evals.set(evals.get() + 1);
        let value = f(x);
        if value.is_nan() { f64::INFINITY } else { value }
    };
    let mut simplex: Vec<(Vec<f64>, f64)> = Vec::with_capacity(n + 1);
    simplex.push((start.to_vec(), eval(start)));
    for i in 0..n {
        let mut x = start.to_vec();
        x[i] += step.get(i).copied().unwrap_or(0.1);
        let value = eval(&x);
        simplex.push((x, value));
    }
    // Points along the line from the centroid through the worst vertex
    let along = |centroid: &[f64], worst: &[f64], k: f64| -> Vec<f64> {
        centroid
            .iter()
            .zip(worst)
            .map(|(c, w)| c + k * (c - w))
            .collect()
    };
    while evals.get() < max_evals && n > 0 {
        simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (best, worst) = (simplex[0].1, simplex[n].1);
        let size = simplex[1..]
            .iter()
            .flat_map(|(x, _)| x.iter().zip(&simplex[0].0).map(|(a, b)| (a - b).abs()))
            .fold(0.0, f64::max);
        if size <= X_TOL && (worst - best).abs() <= F_TOL {
            break;
        }
        let mut centroid = vec![0.0; n];
        for (x, _) in &simplex[..n] {
            for (c, v) in centroid.iter_mut().zip(x) {
                *c += v / n as f64;
            }
        }
        let reflected = along(&centroid, &simplex[n].0, 1.0);
        let fr = eval(&reflected);
        if fr < best {
            let expanded = along(&centroid, &simplex[n].0, 2.0);
            let fe = eval(&expanded);
            simplex[n] = if fe < fr {
                (expanded, fe)
            } else {
                (reflected, fr)
            };
        } else if fr < simplex[n - 1].1 {
            simplex[n] = (reflected, fr);
        } else {
            // Contract toward the better of the reflected and the worst point
            let (k, against) = if fr < worst { (0.5, fr) } else { (-0.5, worst) };
            let contracted = along(&centroid, &simplex[n].0, k);
            let fc = eval(&contracted);
            if fc < against {
                simplex[n] = (contracted, fc);
            } else {
                let best_x = simplex[0].0.clone();
                for (x, value) in &mut simplex[1..] {
                    for (v, b) in x.iter_mut().zip(&best_x) {
                        *v = b + 0.5 * (*v - b);
                    }
                    *value = eval(x);
                }
            }
        }
    }
    simplex
        .into_iter()
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(x, _)| x)
        .unwrap_or_default()
}

/// Nelder–Mead in two runs of half of `max_evals` each, the second restarted from the first's
/// end: a fresh simplex gets the step-error loss, which is flat in places, moving again
fn minimise(f: impl Fn(&[f64]) -> f64, start: &[f64], step: &[f64], max_evals: usize) -> Vec<f64> {
    let first = nelder_mead(&f, start, step, max_evals / 2);
    nelder_mead(&f, &first, step, max_evals / 2)
}

// ---------------------------------------------------------------------------------------------
// Water

/// A session on the water model's 2 s grid
#[derive(Clone)]
struct WaterSession {
    /// LMU's step at each grid time
    observed: Vec<u8>,
    raining: Vec<f64>,
    track_c: Vec<f64>,
    dew_c: Vec<f64>,
    wet_start: Option<f64>,
    raining_at_load: bool,
    first_step: u8,
}

/// `series` at `t`, interpolated linearly, held flat past its ends
fn interpolate(series: &[(f64, f64)], t: f64) -> f64 {
    let after = series.partition_point(|&(at, _)| at <= t);
    match (
        after.checked_sub(1).and_then(|i| series.get(i)),
        series.get(after),
    ) {
        (Some(&(t0, v0)), Some(&(t1, v1))) if t1 > t0 => v0 + (v1 - v0) * (t - t0) / (t1 - t0),
        (Some(&(_, v)), _) | (None, Some(&(_, v))) => v,
        (None, None) => 0.0,
    }
}

/// Whether the water fit learns from `log`: it has `raining` and steps, and something wet the
/// track. A session dry throughout has no step error whatever the numbers, so it would only cost
/// time.
fn teaches_water(log: &SessionLog) -> bool {
    let Some(raining) = &log.raining else {
        return false;
    };
    !log.steps.is_empty()
        && (log.steps.iter().any(|&(_, step)| step > 0)
            || raining.iter().any(|&(_, r)| r > 0.0)
            || log.wet_start.is_some_and(|wet| wet > 0.0)
            || log.raining_at_load())
}

/// The session on the grid, or `None` when it doesn't [teach the water fit](teaches_water)
fn water_session(log: &SessionLog) -> Option<WaterSession> {
    if !teaches_water(log) {
        return None;
    }
    let raining = log.raining.as_ref()?;
    let &(start, first_step) = log.steps.first()?;
    let forecast = log.forecast();
    let points = ((log.end_s - start) / DT).floor().max(0.0) as usize + 1;
    let mut session = WaterSession {
        observed: Vec::with_capacity(points),
        raining: Vec::with_capacity(points),
        track_c: Vec::with_capacity(points),
        dew_c: Vec::with_capacity(points),
        wet_start: log.wet_start,
        raining_at_load: log.raining_at_load(),
        first_step,
    };
    for i in 0..points {
        let t = start + i as f64 * DT;
        session.observed.push(value_at(&log.steps, t).unwrap_or(0));
        session.raining.push(interpolate(raining, t));
        // As `r24_loo.py`: a track temperature never read counts as 30 °C
        session
            .track_c
            .push(value_at(&log.track_c, t).unwrap_or(30.0));
        let dew = stretch(&forecast, t - log.clock_start_s)
            .map_or(f64::NEG_INFINITY, |p| dew_point_c(p.air_c, p.humidity));
        session.dew_c.push(dew);
    }
    Some(session)
}

/// Simulates the session from its start with the water equation, no pinning, inflow × `fi` and
/// drying × `fd`: calls `each` with every grid index and the step after integrating over it
fn simulate(w: &WaterParams, s: &WaterSession, fi: f64, fd: f64, mut each: impl FnMut(usize, u8)) {
    let filled = WaterParams {
        c: w.c * fi,
        ..w.clone()
    };
    // As the live tracker starts: at the reported step, W inside its band
    let start = Tracker::start(w, 0.0, s.first_step, s.wet_start, s.raining_at_load);
    let (mut water, mut step) = (start.water, start.step);
    for i in 0..s.observed.len() {
        let drying = drying_rate(w, s.track_c[i], s.dew_c[i]) * fd;
        water = water_after(&filled, water, s.raining[i], drying, DT);
        step = step_after(w, step, water);
        each(i, step);
    }
}

/// The summed absolute step error and the number of grid points
fn step_errors(w: &WaterParams, sessions: &[WaterSession]) -> (f64, usize) {
    let (mut sum, mut points) = (0.0, 0);
    for s in sessions {
        simulate(w, s, 1.0, 1.0, |i, step| {
            sum += f64::from(step.abs_diff(s.observed[i]));
        });
        points += s.observed.len();
    }
    (sum, points)
}

fn mean_step_error(w: &WaterParams, sessions: &[WaterSession]) -> f64 {
    match step_errors(w, sessions) {
        (_, 0) => 0.0,
        (sum, points) => sum / points as f64,
    }
}

/// Mean absolute step error over each session's 2 s grid, simulated from the log with the
/// tracker's equation (no pinning), as in `D:\LMUData\weather\fit\r24_loo.py`. Logs without
/// `raining` are left out.
pub fn water_loss(w: &WaterParams, logs: &[&SessionLog]) -> f64 {
    let sessions: Vec<WaterSession> = logs.iter().filter_map(|log| water_session(log)).collect();
    mean_step_error(w, &sessions)
}

/// The water numbers as the free parameters the fit moves: logs of the positive numbers, the
/// rising thresholds as logs of their gaps after the first (fixed at 1), and each falling
/// threshold as the logit of its share of the rising one
fn water_to_x(w: &WaterParams) -> Vec<f64> {
    let mut x = vec![w.c.ln(), w.p.ln(), w.b.ln(), w.dew_d.ln()];
    x.extend(
        w.up.windows(2)
            .map(|pair| (pair[1] - pair[0]).max(1e-6).ln()),
    );
    x.push(w.wet_start_scale.max(1e-6).ln());
    x.push(w.load_rain_water.max(1e-6).ln());
    x.extend(w.down.iter().zip(&w.up).map(|(down, up)| {
        let share = (down / up).clamp(1e-6, 1.0 - 1e-6);
        (share / (1.0 - share)).ln()
    }));
    x
}

fn water_from_x(x: &[f64]) -> WaterParams {
    let mut up = [1.0; 5];
    for i in 1..5 {
        up[i] = up[i - 1] + x[3 + i].exp();
    }
    let mut down = [0.0; 5];
    for i in 0..5 {
        down[i] = up[i] / (1.0 + (-x[10 + i]).exp());
    }
    WaterParams {
        c: x[0].exp(),
        p: x[1].exp(),
        b: x[2].exp(),
        dew_d: x[3].exp(),
        up,
        down,
        wet_start_scale: x[8].exp(),
        load_rain_water: x[9].exp(),
    }
}

/// The initial simplex's steps for [`water_to_x`]'s parameters
const WATER_STEP: [f64; 15] = [
    0.2, 0.1, 0.2, 0.3, 0.2, 0.2, 0.2, 0.2, 0.2, 0.3, 0.5, 0.5, 0.5, 0.5, 0.5,
];

fn water_is_finite(w: &WaterParams) -> bool {
    [w.c, w.p, w.b, w.dew_d, w.wet_start_scale, w.load_rain_water]
        .iter()
        .chain(&w.up)
        .chain(&w.down)
        .all(|v| v.is_finite())
}

/// Fits the water model to the logs it [learns from](teaches_water), from `start`. The result
/// explains them better than `start`, or is `start`.
pub fn fit_water(start: &WaterParams, logs: &[&SessionLog]) -> WaterParams {
    let sessions: Vec<WaterSession> = logs.iter().filter_map(|log| water_session(log)).collect();
    fit_water_sessions(start, &sessions, MAX_EVALS)
}

/// [`fit_water`] on sessions already on the grid, in at most `max_evals` evaluations
fn fit_water_sessions(
    start: &WaterParams,
    sessions: &[WaterSession],
    max_evals: usize,
) -> WaterParams {
    if sessions.is_empty() || !water_is_finite(start) {
        return start.clone();
    }
    let x = minimise(
        |x| mean_step_error(&water_from_x(x), sessions),
        &water_to_x(start),
        &WATER_STEP,
        max_evals,
    );
    let fitted = water_from_x(&x);
    // Kept only when it explains the sessions better: a fit with nothing to go on stays put
    if water_is_finite(&fitted)
        && mean_step_error(&fitted, sessions) < mean_step_error(start, sessions)
    {
        fitted
    } else {
        start.clone()
    }
}

// ---------------------------------------------------------------------------------------------
// Rain

/// The kinds of rain move, each with its own rate (`RainParams`), plus the blocked rise
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    On,
    Off,
    Up,
    Back,
    Down,
    Blocked,
}

const RATE_KINDS: [Kind; 5] = [Kind::On, Kind::Off, Kind::Up, Kind::Back, Kind::Down];

fn rate_of(r: &RainParams, kind: Kind) -> LogLinear {
    match kind {
        Kind::On => r.on,
        Kind::Off => r.off,
        Kind::Up => r.up,
        Kind::Back => r.back,
        Kind::Down | Kind::Blocked => r.down,
    }
}

fn set_rate(r: &mut RainParams, kind: Kind, rate: LogLinear) {
    match kind {
        Kind::On => r.on = rate,
        Kind::Off => r.off = rate,
        Kind::Up => r.up = rate,
        Kind::Back => r.back = rate,
        Kind::Down => r.down = rate,
        Kind::Blocked => {}
    }
}

/// The kind of a rise and of a fall from `level` under a sky whose level is `sky` (as `rates`)
fn kinds_from(level: u8, sky: u8) -> (Option<Kind>, Option<Kind>) {
    let up = match level {
        0 => Some(Kind::On),
        5.. => None,
        _ if level < sky => Some(Kind::Up),
        _ => Some(Kind::Blocked),
    };
    let down = match level {
        0 => None,
        1 => Some(Kind::Off),
        _ if level > sky => Some(Kind::Back),
        _ => Some(Kind::Down),
    };
    (up, down)
}

/// The sufficient statistics of rain paths: per kind and rain chance, the moves made and the
/// time (s) during which that move could have happened
#[derive(Clone, Debug, Default)]
struct RainStats {
    entries: Vec<(Kind, f64, f64, f64)>,
}

impl RainStats {
    fn add(&mut self, kind: Kind, chance: f64, moves: f64, exposure: f64) {
        match self
            .entries
            .iter_mut()
            .find(|(k, c, _, _)| *k == kind && *c == chance)
        {
            Some(entry) => {
                entry.2 += moves;
                entry.3 += exposure;
            }
            None => self.entries.push((kind, chance, moves, exposure)),
        }
    }

    fn merge(&mut self, other: &RainStats) {
        for &(kind, chance, moves, exposure) in &other.entries {
            self.add(kind, chance, moves, exposure);
        }
    }

    fn moves(&self) -> f64 {
        self.entries.iter().map(|e| e.2).sum()
    }

    /// The moves `r`'s rates expect over the same exposure
    fn expected_moves(&self, r: &RainParams) -> f64 {
        self.entries
            .iter()
            .map(|&(kind, chance, _, exposure)| exposure * log_rate(r, kind, chance).exp())
            .sum()
    }
}

fn log_rate(r: &RainParams, kind: Kind, chance: f64) -> f64 {
    match kind {
        Kind::Blocked => BLOCKED,
        _ => {
            let rate = rate_of(r, kind);
            rate.a + rate.b * chance
        }
    }
}

/// A log's rain path, from its first row to its end: the starting level and the moves, each one
/// level, after dropping changes reversed within [`FLICKER_S`]
fn rain_path(log: &SessionLog) -> Option<(f64, u8, Vec<(f64, u8, u8)>)> {
    let &(start, first) = log.levels.first()?;
    let changes: Vec<(f64, u8, u8)> = log
        .levels
        .windows(2)
        .filter(|pair| pair[0].1 != pair[1].1)
        .map(|pair| (pair[1].0, pair[0].1, pair[1].1))
        .collect();
    let mut kept = Vec::new();
    let mut j = 0;
    while j < changes.len() {
        if let Some(next) = changes.get(j + 1)
            && next.0 - changes[j].0 < FLICKER_S
            && next.2 == changes[j].1
        {
            j += 2;
            continue;
        }
        kept.push(changes[j]);
        j += 1;
    }
    // Rain moves one level at a time; a jump in the recording counts as moves at the same time
    let mut moves = Vec::new();
    for (t, from, to) in kept {
        let mut level = from;
        while level != to {
            let next = if to > level { level + 1 } else { level - 1 };
            moves.push((t, level, next));
            level = next;
        }
    }
    Some((start, first, moves))
}

/// A forecast point's rain chance and the rain level its sky implies; no point means chance 0 and
/// sky level 0, as in `rates`
fn chance_and_sky(r: &RainParams, point: Option<&ForecastPoint>) -> (f64, u8) {
    point.map_or((0.0, 0), |p| (p.rain_chance, sky_level(r, p.sky)))
}

/// Walks `log`'s rain path under `r`'s lead, calling `visit(level, to, point, seconds)` with each
/// stretch of constant level and forecast point in force (`to` is `None`), and with each move
/// (`to` is the new level, `seconds` 0). A log without a forecast (a test day, or one never read)
/// is skipped: its rain can't be tied to a chance.
fn walk_rain(
    r: &RainParams,
    log: &SessionLog,
    mut visit: impl FnMut(u8, Option<u8>, Option<&ForecastPoint>, f64),
) {
    let Some((start, first, moves)) = rain_path(log) else {
        return;
    };
    let forecast = log.forecast();
    if forecast.points.is_empty() {
        return;
    }
    let lead = lead_s(r, forecast.length_s);
    // On the forecast's clock throughout, which the boundaries are on: converting each piece's end
    // back to session time can round it below the boundary, which then comes round forever
    let to_clock = |t: f64| t - log.clock_start_s;
    let (mut level, mut clock) = (first, to_clock(start));
    let ends = moves
        .iter()
        .map(|&(at, _, to)| (to_clock(at.min(log.end_s)), Some(to)))
        .chain([(to_clock(log.end_s), None)]);
    for (until, to) in ends {
        while clock < until {
            let piece_end = next_boundary(&forecast, lead, clock).min(until);
            visit(
                level,
                None,
                stretch_led(&forecast, lead, clock),
                piece_end - clock,
            );
            clock = piece_end;
        }
        if let Some(to) = to {
            visit(level, Some(to), stretch_led(&forecast, lead, until), 0.0);
            level = to;
        }
    }
}

/// The rain statistics of `log` under `r`'s lead and sky levels
fn rain_stats(r: &RainParams, log: &SessionLog, stats: &mut RainStats) {
    walk_rain(r, log, |level, to, point, seconds| {
        let (chance, sky) = chance_and_sky(r, point);
        let (up, down) = kinds_from(level, sky);
        match to {
            None => {
                for kind in [up, down].into_iter().flatten() {
                    stats.add(kind, chance, 0.0, seconds);
                }
            }
            Some(to) => {
                if let Some(kind) = if to > level { up } else { down } {
                    stats.add(kind, chance, 1.0, 0.0);
                }
            }
        }
    });
}

fn all_rain_stats(r: &RainParams, logs: &[&SessionLog]) -> RainStats {
    let mut stats = RainStats::default();
    for log in logs {
        rain_stats(r, log, &mut stats);
    }
    stats
}

/// Fits each rate to `stats` by maximum likelihood with the weak prior, from `start`'s. A kind
/// with no exposure keeps `start`'s rate. Returns the rates and the penalised log-likelihood.
fn fit_rates(start: &RainParams, stats: &RainStats) -> (RainParams, f64) {
    let mut fitted = start.clone();
    let mut total = 0.0;
    for &(_, _, moves, exposure) in stats.entries.iter().filter(|e| e.0 == Kind::Blocked) {
        total += moves * BLOCKED - exposure * BLOCKED.exp();
    }
    for kind in RATE_KINDS {
        let entries: Vec<(f64, f64, f64)> = stats
            .entries
            .iter()
            .filter(|e| e.0 == kind)
            .map(|&(_, chance, moves, exposure)| (chance, moves, exposure))
            .collect();
        if entries.is_empty() {
            continue;
        }
        let cost = |x: &[f64]| {
            let log_lik: f64 = entries
                .iter()
                .map(|&(chance, moves, exposure)| {
                    let log_rate = x[0] + x[1] * chance;
                    moves * log_rate - exposure * log_rate.exp()
                })
                .sum();
            let prior =
                ((x[0] - PRIOR_INTERCEPT).powi(2) + x[1].powi(2)) / (2.0 * PRIOR_SD.powi(2));
            prior - log_lik
        };
        let from = rate_of(start, kind);
        let x = nelder_mead(cost, &[from.a, from.b], &[0.5, 0.5], MAX_EVALS);
        let value = cost(&x);
        if x.iter().all(|v| v.is_finite()) && value.is_finite() {
            set_rate(&mut fitted, kind, LogLinear { a: x[0], b: x[1] });
            total -= value;
        } else {
            total -= cost(&[from.a, from.b]);
        }
    }
    (fitted, total)
}

/// The rates and penalised log-likelihood at a lead of `(fraction, cap)`
fn fit_at_lead(start: &RainParams, logs: &[&SessionLog], lead: (f64, f64)) -> (RainParams, f64) {
    let at = RainParams {
        lead_fraction: lead.0,
        lead_cap_s: lead.1,
        ..start.clone()
    };
    let stats = all_rain_stats(&at, logs);
    fit_rates(&at, &stats)
}

/// Fits the rain model to every log's levels by maximum likelihood, from `start`: the lead
/// `min(fraction × length, cap)` profiled over a grid (as `rain_model.py`), the rates at it, each
/// rain sky's level as the level held longest under it, and each level's typical `raining`. Skies
/// and levels never seen keep `start`'s.
pub fn fit_rain(start: &RainParams, logs: &[&SessionLog]) -> RainParams {
    // The lead: the current one unless another is clearly better, so data that can't tell leads
    // apart doesn't move it
    let current = (start.lead_fraction, start.lead_cap_s);
    let mut best = (current, fit_at_lead(start, logs, current).1);
    let consider = |best: &mut ((f64, f64), f64), lead: (f64, f64)| {
        let log_lik = fit_at_lead(start, logs, lead).1;
        if log_lik > best.1 + 1e-9 {
            *best = (lead, log_lik);
        }
    };
    for i in 0..=10 {
        for j in 0..=14 {
            let lead = (0.2 + 0.025 * f64::from(i), 900.0 + 150.0 * f64::from(j));
            consider(&mut best, lead);
        }
    }
    // Then finer, around the best
    let coarse = best.0;
    for i in -4..=4 {
        for j in -2..=2 {
            let lead = (
                coarse.0 + 0.005 * f64::from(i),
                coarse.1 + 50.0 * f64::from(j),
            );
            if lead.0 > 0.0 && lead.1 >= 0.0 {
                consider(&mut best, lead);
            }
        }
    }
    let mut fitted = RainParams {
        lead_fraction: best.0.0,
        lead_cap_s: best.0.1,
        ..start.clone()
    };

    // Each rain sky's level: the level held longest under it, at the fitted lead
    let mut held = [[0.0; 6]; 11];
    for log in logs {
        walk_rain(&fitted, log, |level, to, point, seconds| {
            if let Some(p) = point.filter(|p| (5..=10).contains(&p.sky))
                && to.is_none()
                && level > 0
            {
                held[p.sky as usize][usize::from(level.min(5))] += seconds;
            }
        });
    }
    for (sky, times) in held.iter().enumerate() {
        let longest = (1..6).max_by(|&a, &b| times[a].total_cmp(&times[b]));
        if let Some(level) = longest.filter(|&level| times[level] > 0.0) {
            fitted.sky_level[sky] = level as u8;
        }
    }
    fitted = fit_rates(&fitted, &all_rain_stats(&fitted, logs)).0;

    // Each level's typical `raining`: its mean over the time at that level
    let (mut sums, mut counts) = ([0.0; 6], [0usize; 6]);
    for log in logs {
        let (Some(raining), Some(&(start_t, _))) = (&log.raining, log.levels.first()) else {
            continue;
        };
        let points = ((log.end_s - start_t) / DT).floor().max(0.0) as usize + 1;
        for i in 0..points {
            let t = start_t + i as f64 * DT;
            let level = usize::from(value_at(&log.levels, t).unwrap_or(0).min(5));
            sums[level] += interpolate(raining, t);
            counts[level] += 1;
        }
    }
    for level in 1..6 {
        if counts[level] > 0 {
            fitted.level_raining[level] = sums[level] / counts[level] as f64;
        }
    }
    fitted
}

// ---------------------------------------------------------------------------------------------
// Track temperature before a session

/// Fits the track temperature before a session (`predicted_track_c`) to every log's track
/// temperatures, by least squares with a light pull toward `start`, so a term the history says
/// nothing about (no night sessions, say) keeps its value
pub fn fit_track_c(start: &TrackTempFit, logs: &[&SessionLog]) -> TrackTempFit {
    const PULL: f64 = 1.0;
    let from = [
        start.intercept,
        start.per_air_c,
        start.rainy_sky,
        start.night,
    ];
    // The normal equations XᵀX + PULL·I and Xᵀy + PULL·start
    let mut a = [[0.0; 4]; 4];
    let mut rhs = from.map(|v| PULL * v);
    for (i, row) in a.iter_mut().enumerate() {
        row[i] = PULL;
    }
    for log in logs {
        let forecast = log.forecast();
        for &(t, track_c) in &log.track_c {
            let Some(air_c) = value_at(&log.air_c, t) else {
                continue;
            };
            let sky = stretch(&forecast, t - log.clock_start_s).map_or(0, |p| p.sky);
            let night = value_at(&log.time_of_day, t).is_some_and(is_night);
            let x = [
                1.0,
                air_c,
                f64::from(u8::from(sky >= 4)),
                f64::from(u8::from(night)),
            ];
            if !track_c.is_finite() || !air_c.is_finite() {
                continue;
            }
            for i in 0..4 {
                for j in 0..4 {
                    a[i][j] += x[i] * x[j];
                }
                rhs[i] += x[i] * track_c;
            }
        }
    }
    match solve4(a, rhs) {
        Some([intercept, per_air_c, rainy_sky, night]) => TrackTempFit {
            intercept,
            per_air_c,
            rainy_sky,
            night,
        },
        None => start.clone(),
    }
}

/// Solves `a·x = b` by Gaussian elimination with partial pivoting; `None` if it's singular or the
/// result isn't finite
fn solve4(mut a: [[f64; 4]; 4], mut b: [f64; 4]) -> Option<[f64; 4]> {
    for col in 0..4 {
        let pivot = (col..4).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        for row in col + 1..4 {
            let k = a[row][col] / a[col][col];
            for c in col..4 {
                a[row][c] -= k * a[col][c];
            }
            b[row] -= k * b[col];
        }
    }
    let mut x = [0.0; 4];
    for row in (0..4).rev() {
        let rest: f64 = (row + 1..4).map(|c| a[row][c] * x[c]).sum();
        x[row] = (b[row] - rest) / a[row][row];
    }
    x.iter().all(|v| v.is_finite()).then_some(x)
}

// ---------------------------------------------------------------------------------------------
// Spread, refit and the gate

/// The rain width behind its held-out log multipliers, one per session: their root mean square
/// around 0 (a multiplier of 1), less `noise`, the variance they'd have from chance alone, within
/// the bounds. With too few, `current`'s, within the bounds.
fn log_sd(logs: &[f64], noise: f64, current: f64) -> f64 {
    let sd = if logs.len() < MIN_SPREAD_SESSIONS {
        current
    } else {
        let variance = logs.iter().map(|x| x * x).sum::<f64>() / logs.len() as f64;
        (variance - noise).max(0.0).sqrt()
    };
    if sd.is_finite() {
        sd.clamp(MIN_LOG_SD, MAX_LOG_SD)
    } else {
        current.clamp(MIN_LOG_SD, MAX_LOG_SD)
    }
}

/// The water width whose 10–90% band holds 80% of the held-out step times: the 80% quantile of
/// their |log multiplier| over [`Z90`], within the bounds. With fewer than [`MIN_SPREAD_STEPS`]
/// of them, or from fewer than [`MIN_SPREAD_SESSIONS`] sessions, `current`'s, within the bounds.
fn band_width(abs_logs: &[f64], sessions: usize, current: f64) -> f64 {
    let mut sorted: Vec<f64> = abs_logs.iter().copied().filter(|x| x.is_finite()).collect();
    let sd = if sessions < MIN_SPREAD_SESSIONS || sorted.len() < MIN_SPREAD_STEPS {
        current
    } else {
        sorted.sort_by(f64::total_cmp);
        let rank = (0.8 * sorted.len() as f64).ceil() as usize;
        sorted[rank.saturating_sub(1)] / Z90
    };
    if sd.is_finite() {
        sd.clamp(MIN_LOG_SD, MAX_LOG_SD)
    } else {
        current.clamp(MIN_LOG_SD, MAX_LOG_SD)
    }
}

/// The water numbers fitted from `start` on every session but the `held`th, in at most
/// [`HELD_OUT_EVALS`] evaluations
fn held_out_water(start: &WaterParams, sessions: &[WaterSession], held: usize) -> WaterParams {
    let others: Vec<WaterSession> = sessions
        .iter()
        .enumerate()
        .filter(|&(j, _)| j != held)
        .map(|(_, s)| s.clone())
        .collect();
    fit_water_sessions(start, &others, HELD_OUT_EVALS)
}

/// A point a session's next step change is predicted from, as `r24_loo.py`: its start when its
/// water is known, or a reported change, with W pinned at the threshold crossed
struct StepPrediction {
    /// Grid index
    from: usize,
    water: f64,
    step: u8,
    /// When the next change came (s from the session's start), and whether it was a rise
    actual_s: f64,
    wetting: bool,
}

/// The session's step predictions under `w`: one per change it reported, from the change (or
/// the start) before it
fn step_predictions(w: &WaterParams, s: &WaterSession) -> Vec<StepPrediction> {
    let changes: Vec<usize> = (1..s.observed.len())
        .filter(|&i| s.observed[i] != s.observed[i - 1])
        .collect();
    let mut starts = Vec::new();
    // From the start only when it's known dry: W = 0 at step 0
    if !s.wet_start.is_some_and(|wet| wet > 0.0) && !s.raining_at_load && s.first_step == 0 {
        starts.push((0, 0.0, 0));
    }
    for &i in &changes {
        let (new, old) = (s.observed[i], s.observed[i - 1]);
        let water = if new > old {
            w.up[usize::from(new) - 1]
        } else {
            w.down[usize::from(new)]
        };
        starts.push((i, water, new));
    }
    starts
        .into_iter()
        .filter_map(|(from, water, step)| {
            let next = *changes.iter().find(|&&j| j > from)?;
            Some(StepPrediction {
                from,
                water,
                step,
                actual_s: next as f64 * DT,
                wetting: s.observed[next] > s.observed[next - 1],
            })
        })
        .collect()
}

/// The predicted time (s from the session's start) of `p`'s next change: when W first crosses the
/// threshold the step left by, up for a rise or down for a fall, with the session's inputs (held
/// past its end, up to [`HORIZON_S`]), inflow × `fi` and drying × `fd`. Only that direction counts:
/// W pinned at a rising threshold can fall under the falling one right under it within a grid
/// step, a move that isn't the change predicted, and the rate that matches a step time must bring
/// it sooner the bigger it is.
fn next_change(w: &WaterParams, s: &WaterSession, p: &StepPrediction, (fi, fd): (f64, f64)) -> f64 {
    let step = usize::from(p.step);
    let crossed = |water: f64| {
        if p.wetting {
            step < 5 && water >= w.up[step]
        } else {
            step > 0 && water < w.down[step - 1]
        }
    };
    let filled = WaterParams {
        c: w.c * fi,
        ..w.clone()
    };
    let last = s.observed.len() - 1;
    let mut water = p.water;
    let steps = last - p.from + 1 + (HORIZON_S / DT) as usize;
    for k in 0..steps {
        let i = (p.from + k).min(last);
        let drying = drying_rate(w, s.track_c[i], s.dew_c[i]) * fd;
        water = water_after(&filled, water, s.raining[i], drying, DT);
        if crossed(water) {
            return (p.from + k + 1) as f64 * DT;
        }
    }
    last as f64 * DT + HORIZON_S
}

/// The log multiplier on inflow (for a rise) or drying (for a fall) that brings `p`'s predicted
/// next change to when it came, found by bisection: a bigger rate brings the change sooner. Past
/// ±[`MAX_LOG_MULT`], +∞ when even the largest is too slow, −∞ when even the smallest is too
/// fast.
fn matching_log_multiplier(w: &WaterParams, s: &WaterSession, p: &StepPrediction) -> f64 {
    let time = |x: f64| {
        let m = x.exp();
        next_change(w, s, p, if p.wetting { (m, 1.0) } else { (1.0, m) })
    };
    let (mut low, mut high) = (-MAX_LOG_MULT, MAX_LOG_MULT);
    if time(high) > p.actual_s {
        return f64::INFINITY;
    }
    if time(low) < p.actual_s {
        return f64::NEG_INFINITY;
    }
    for _ in 0..40 {
        let mid = (low + high) / 2.0;
        if time(mid) > p.actual_s {
            low = mid;
        } else {
            high = mid;
        }
    }
    (low + high) / 2.0
}

/// A held-out step time: its session (index among those the water fit learns from), whether it
/// was a rise, and the [log multiplier](matching_log_multiplier) that matches it
struct HeldOutStep {
    session: usize,
    wetting: bool,
    log_mult: f64,
}

/// The water sessions the spread is measured on: the [`MAX_SPREAD_SESSIONS`] most recent
fn spread_sessions(logs: &[&SessionLog]) -> Vec<WaterSession> {
    let mut sessions: Vec<WaterSession> =
        logs.iter().filter_map(|log| water_session(log)).collect();
    let older = sessions.len().saturating_sub(MAX_SPREAD_SESSIONS);
    sessions.drain(..older);
    sessions
}

/// Every [spread session](spread_sessions)'s step times, each under the water numbers fitted from
/// `start` on the others.
///
/// `start` is the numbers before this refit, which were fitted with the held-out session too, and
/// the held-out fit gets an eighth of the budget, so it's not entirely held out. Checked on the
/// shipped history: with the full budget the widths moved by under 3%. From a start 30% off in c,
/// b and D, with the full budget, inflow moved by 5% and drying by 25%.
fn held_out_steps(start: &WaterParams, logs: &[&SessionLog]) -> Vec<HeldOutStep> {
    let sessions = spread_sessions(logs);
    let mut steps = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        let w = held_out_water(start, &sessions, i);
        for p in step_predictions(&w, s) {
            steps.push(HeldOutStep {
                session: i,
                wetting: p.wetting,
                log_mult: matching_log_multiplier(&w, s, &p),
            });
        }
    }
    steps
}

/// The [band width](band_width) of the held-out rises (inflow) or falls (drying); step times no
/// multiplier in range reaches are left out
fn water_width(steps: &[HeldOutStep], wetting: bool, current: f64) -> f64 {
    let kind: Vec<&HeldOutStep> = steps.iter().filter(|h| h.wetting == wetting).collect();
    let mut sessions: Vec<usize> = kind.iter().map(|h| h.session).collect();
    sessions.dedup();
    let abs_logs: Vec<f64> = kind.iter().map(|h| h.log_mult.abs()).collect();
    band_width(&abs_logs, sessions.len(), current)
}

/// The scenario spread, measured held out (the spec's "Model uncertainty"). Water: each session's
/// step times are predicted under the numbers fitted without it, and each one's multiplier on
/// inflow (a rise) or drying (a fall) is the one that makes it come when it did; the width is the
/// one whose 10–90% band holds 80% of them. A best multiplier per session would average away the
/// step-to-step timing noise and come out too narrow. The held-out water fits start from `start`,
/// the numbers before this refit: started from `m`'s, fitted with the held-out session, they'd
/// explain it too well. Rain: per session whose rain moved, the multiplier on all its rates that
/// best explains its moves under the rates fitted without it.
pub fn fit_spread(m: &Fitted, start: &WaterParams, logs: &[&SessionLog]) -> Spread {
    let steps = held_out_steps(start, logs);

    let per_log: Vec<RainStats> = logs
        .iter()
        .map(|log| {
            let mut stats = RainStats::default();
            rain_stats(&m.rain, log, &mut stats);
            stats
        })
        .collect();
    let (mut rain, mut chance_variance) = (Vec::new(), 0.0);
    for (i, own) in per_log.iter().enumerate() {
        let moves = own.moves();
        if moves == 0.0 {
            continue;
        }
        let mut others = RainStats::default();
        for (_, stats) in per_log.iter().enumerate().filter(|&(j, _)| j != i) {
            others.merge(stats);
        }
        let rates = fit_rates(&m.rain, &others).0;
        // The common multiplier's maximum likelihood: moves made over moves expected. From a
        // Poisson count alone its log varies by about 1 / moves, which isn't spread
        let multiplier = (moves / own.expected_moves(&rates)).ln();
        if multiplier.is_finite() {
            rain.push(multiplier);
            chance_variance += 1.0 / moves;
        }
    }
    let chance_variance = chance_variance / rain.len().max(1) as f64;

    Spread {
        inflow_sd: water_width(&steps, true, m.spread.inflow_sd),
        drying_sd: water_width(&steps, false, m.spread.drying_sd),
        rain_sd: log_sd(&rain, chance_variance, m.spread.rain_sd),
    }
}

/// Refits every number from the whole history, starting from `current`'s
pub fn refit(current: &Fitted, history: &[SessionLog]) -> Fitted {
    let logs: Vec<&SessionLog> = history.iter().collect();
    let mut m = Fitted {
        water: fit_water(&current.water, &logs),
        rain: fit_rain(&current.rain, &logs),
        spread: current.spread.clone(),
        track_c: fit_track_c(&current.track_c, &logs),
        fitted_on: history.len(),
    };
    m.spread = fit_spread(&m, &current.water, &logs);
    m
}

fn is_finite(m: &Fitted) -> bool {
    let r = &m.rain;
    let rates = [r.on, r.off, r.up, r.back, r.down];
    water_is_finite(&m.water)
        && [r.lead_fraction, r.lead_cap_s]
            .iter()
            .chain(&r.level_raining)
            .chain(rates.iter().flat_map(|rate| [&rate.a, &rate.b]))
            .chain([&m.spread.inflow_sd, &m.spread.drying_sd, &m.spread.rain_sd])
            .chain([
                &m.track_c.intercept,
                &m.track_c.per_air_c,
                &m.track_c.rainy_sky,
                &m.track_c.night,
            ])
            .all(|v| v.is_finite())
}

/// The refit is kept if its water loss on the reference sessions ≤ 1.10 × the current one's
pub fn accept(current: &Fitted, candidate: &Fitted, history: &[SessionLog]) -> bool {
    if !is_finite(candidate) {
        return false;
    }
    let reference = reference_sessions(history);
    water_loss(&candidate.water, &reference) <= GATE * water_loss(&current.water, &reference)
}

/// The sessions a refit is judged on: the calibration sessions, unless at least three sessions the
/// water fit [learns from](teaches_water) come from a build above the calibration build. Then
/// they're those of the newest such build. A build that wasn't read never counts: nor does a
/// session the water loss can't use, so the gate never compares nothing with nothing.
pub fn reference_sessions(history: &[SessionLog]) -> Vec<&SessionLog> {
    let calibration_build = history
        .iter()
        .filter(|log| log.calibration)
        .filter_map(|log| log.game_build)
        .max();
    let newer = |log: &&SessionLog| {
        !log.calibration
            && teaches_water(log)
            && log
                .game_build
                .is_some_and(|build| calibration_build.is_none_or(|cal| build > cal))
    };
    let newest = history
        .iter()
        .filter(newer)
        .filter_map(|log| log.game_build)
        .filter(|&build| {
            history
                .iter()
                .filter(newer)
                .filter(|log| log.game_build == Some(build))
                .count()
                >= NEWER_BUILD_SESSIONS
        })
        .max();
    match newest {
        Some(build) => history
            .iter()
            .filter(newer)
            .filter(|log| log.game_build == Some(build))
            .collect(),
        None => history.iter().filter(|log| log.calibration).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::{
        history::tests::dry_log,
        rain::next_move,
        test_model::{fitted, flat_forecast, rain, water},
    };
    use rand::{SeedableRng, rngs::StdRng};

    #[test]
    fn nelder_mead_finds_a_quadratic_minimum() {
        let f = |x: &[f64]| (x[0] - 1.5).powi(2) + 3.0 * (x[1] + 0.5).powi(2) + x[0] * x[1] * 0.5;
        let x = nelder_mead(f, &[4.0, 3.0], &[1.0, 1.0], MAX_EVALS);
        // The gradient vanishes at the minimum
        let (gx, gy) = (
            2.0 * (x[0] - 1.5) + 0.5 * x[1],
            6.0 * (x[1] + 0.5) + 0.5 * x[0],
        );
        assert!(gx.abs() < 1e-6 && gy.abs() < 1e-6, "{x:?}");
        // NaN is never taken for a minimum
        let x = nelder_mead(
            |x| {
                if x[0] > 2.0 {
                    f64::NAN
                } else {
                    (x[0] - 1.0).powi(2)
                }
            },
            &[0.0],
            &[0.5],
            MAX_EVALS,
        );
        assert!((x[0] - 1.0).abs() < 1e-6, "{x:?}");
    }

    /// A session with the given track and air temperature and `raining` schedule
    /// (from time, raining), whose steps follow `w` exactly as the fit simulates them
    fn synthetic(
        w: &WaterParams,
        track_c: f64,
        air_c: f64,
        raining: &[(f64, f64)],
        wet_start: Option<f64>,
        end_s: f64,
    ) -> SessionLog {
        let mut log = dry_log(0.5);
        log.end_s = end_s;
        log.length_s = end_s;
        for point in &mut log.forecast {
            point.air_c = air_c;
        }
        log.track_c = vec![(0.0, track_c)];
        log.air_c = vec![(0.0, air_c)];
        log.wet_start = wet_start;
        // Each change in the schedule, held: kept as two samples so interpolation doesn't ramp
        let mut series = Vec::new();
        for (i, &(t, r)) in raining.iter().enumerate() {
            if i > 0 {
                series.push((t - 1e-6, raining[i - 1].1));
            }
            series.push((t, r));
        }
        log.levels = raining
            .iter()
            .map(|&(t, r)| (t, crate::engineer::weather::rain::level_of(r)))
            .collect();
        log.raining = Some(series);
        // The first step: where a wet start puts it, else dry
        let first = wet_start.map_or(0, |wet| step_after(w, 0, w.wet_start_scale * wet));
        log.steps = vec![(0.0, first)];
        let session = water_session(&log).unwrap();
        let mut steps = vec![(0.0, first)];
        simulate(w, &session, 1.0, 1.0, |i, step| {
            if steps.last().unwrap().1 != step {
                steps.push((i as f64 * DT, step));
            }
        });
        log.steps = steps;
        log
    }

    fn synthetic_sessions(w: &WaterParams) -> Vec<SessionLog> {
        vec![
            synthetic(w, 15.0, 20.0, &[(0.0, 0.15), (1500.0, 0.0)], None, 3600.0),
            synthetic(w, 25.0, 20.0, &[(0.0, 0.3), (1000.0, 0.0)], None, 3600.0),
            // 40 °C air at 55%: a dew point of 29 °C, close under the track
            synthetic(w, 30.0, 40.0, &[(0.0, 0.0)], Some(50.0), 3600.0),
            synthetic(
                w,
                35.0,
                20.0,
                &[(0.0, 0.05), (2000.0, 0.5), (2500.0, 0.0)],
                None,
                4800.0,
            ),
            synthetic(w, 45.0, 20.0, &[(0.0, 0.0)], Some(80.0), 3600.0),
            synthetic(w, 31.0, 40.0, &[(0.0, 0.15), (1200.0, 0.0)], None, 3600.0),
        ]
    }

    #[test]
    fn synthetic_sessions_have_no_error_under_their_own_numbers() {
        let w = water();
        let logs = synthetic_sessions(&w);
        let logs: Vec<&SessionLog> = logs.iter().collect();
        assert_eq!(water_loss(&w, &logs), 0.0);
        // Every session changes step, and every step is seen
        assert!(logs.iter().all(|log| log.steps.len() > 1));
        let highest = logs.iter().flat_map(|log| &log.steps).map(|s| s.1).max();
        assert_eq!(highest, Some(5));
        let worse = WaterParams {
            b: w.b * 1.3,
            ..w.clone()
        };
        assert!(water_loss(&worse, &logs) > 0.01);
    }

    #[test]
    fn recovers_water_parameters_from_synthetic_sessions() {
        let truth = water();
        let logs = synthetic_sessions(&truth);
        let logs: Vec<&SessionLog> = logs.iter().collect();
        let start = WaterParams {
            c: truth.c * 0.7,
            b: truth.b * 1.3,
            dew_d: truth.dew_d * 1.3,
            ..truth.clone()
        };
        let fit = fit_water(&start, &logs);
        assert!(
            (fit.b / truth.b - 1.0).abs() < 0.05,
            "b {} vs {}",
            fit.b,
            truth.b
        );
        assert!(
            (fit.dew_d / truth.dew_d - 1.0).abs() < 0.2,
            "D {} vs {}",
            fit.dew_d,
            truth.dew_d
        );
        assert!(water_loss(&fit, &logs) < water_loss(&start, &logs));
    }

    /// A practice log of a rain path simulated from `r` under a flat forecast at `chance`
    fn rain_log(r: &RainParams, chance: f64, length_s: f64, rng: &mut StdRng) -> SessionLog {
        let mut log = dry_log(chance);
        log.forecast = flat_forecast(chance, 8, length_s).points;
        (log.length_s, log.end_s) = (length_s, length_s);
        let f = log.forecast();
        let (mut level, mut t) = (0, 0.0);
        while let Some((at, to)) = next_move(r, &f, level, t, length_s, 1.0, rng) {
            log.levels.push((at, to));
            (level, t) = (to, at);
        }
        log.raining = None;
        log
    }

    #[test]
    fn recovers_rain_rates_from_synthetic_paths() {
        let truth = RainParams {
            on: LogLinear { a: -8.0, b: 4.0 },
            off: LogLinear { a: -5.0, b: -2.5 },
            ..rain()
        };
        let mut rng = StdRng::seed_from_u64(10);
        let logs: Vec<SessionLog> = (0..200)
            .map(|i| rain_log(&truth, [0.1, 0.3, 0.5, 0.7, 0.9][i % 5], 3600.0, &mut rng))
            .collect();
        let logs: Vec<&SessionLog> = logs.iter().collect();
        let start = RainParams {
            on: LogLinear { a: -6.0, b: 0.0 },
            off: LogLinear { a: -6.0, b: 0.0 },
            ..rain()
        };
        let fit = fit_rain(&start, &logs);
        assert!(fit.on.b > 0.0, "{:?}", fit.on);
        assert!(fit.off.b < 0.0, "{:?}", fit.off);
        assert!((fit.on.a - truth.on.a).abs() < 1.0 && (fit.on.b - truth.on.b).abs() < 1.5);
    }

    #[test]
    fn flickers_and_jumps_are_cleaned() {
        let mut log = dry_log(0.5);
        log.levels = vec![(0.0, 0), (100.0, 1), (105.0, 0), (200.0, 2), (300.0, 0)];
        let (start, first, moves) = rain_path(&log).unwrap();
        assert_eq!((start, first), (0.0, 0));
        assert_eq!(
            moves,
            [(200.0, 0, 1), (200.0, 1, 2), (300.0, 2, 1), (300.0, 1, 0)]
        );
    }

    #[test]
    fn exposure_follows_the_led_stretches() {
        // 0% until the halfway point, 100% after: with a 0.3 lead the wet stretch is in force from
        // 0.375 − 0.3 = 7.5% of the session
        let mut log = dry_log(0.0);
        log.forecast = flat_forecast(0.0, 1, 1000.0).points;
        for point in &mut log.forecast[2..] {
            point.rain_chance = 1.0;
        }
        (log.length_s, log.end_s) = (1000.0, 1000.0);
        let mut stats = RainStats::default();
        rain_stats(&rain(), &log, &mut stats);
        let on = |chance: f64| {
            stats
                .entries
                .iter()
                .find(|e| e.0 == Kind::On && e.1 == chance)
                .map(|e| e.3)
        };
        assert!((on(0.0).unwrap() - 75.0).abs() < 1e-9, "{stats:?}");
        assert!((on(1.0).unwrap() - 925.0).abs() < 1e-9, "{stats:?}");
    }

    #[test]
    fn fits_track_temperature() {
        let truth = TrackTempFit {
            intercept: 20.0,
            per_air_c: 0.9,
            rainy_sky: -12.0,
            night: -18.0,
        };
        let mut logs = Vec::new();
        for (air_c, sky, time_of_day) in [
            (10.0, 1, 50_000.0),
            (20.0, 1, 50_000.0),
            (30.0, 6, 50_000.0),
            (20.0, 1, 80_000.0),
        ] {
            let mut log = dry_log(0.0);
            for point in &mut log.forecast {
                point.sky = sky;
            }
            log.air_c = vec![(0.0, air_c)];
            log.time_of_day = vec![(0.0, time_of_day)];
            let night = is_night(time_of_day);
            let track_c =
                crate::engineer::weather::scenario::predicted_track_c(&truth, air_c, sky, night);
            log.track_c = (0..60).map(|i| (f64::from(i) * 30.0, track_c)).collect();
            logs.push(log);
        }
        let logs: Vec<&SessionLog> = logs.iter().collect();
        let fit = fit_track_c(&fitted().track_c, &logs);
        assert!((fit.per_air_c - truth.per_air_c).abs() < 0.05, "{fit:?}");
        assert!((fit.rainy_sky - truth.rainy_sky).abs() < 1.0, "{fit:?}");
        assert!((fit.night - truth.night).abs() < 1.0, "{fit:?}");
        // Without logs, the current fit stays
        assert_eq!(fit_track_c(&fitted().track_c, &[]), fitted().track_c);
    }

    #[test]
    fn spread_is_bounded() {
        assert_eq!(log_sd(&[5.0, -6.0, 7.0], 0.0, 0.5), MAX_LOG_SD);
        assert_eq!(log_sd(&[0.0, 0.0, 0.0], 0.0, 0.5), MIN_LOG_SD);
        assert!((log_sd(&[0.3, -0.4, 0.5], 0.0, 0.5) - (0.5f64 / 3.0).sqrt()).abs() < 1e-12);
        // Too few sessions, or a non-finite one: the current width, itself bounded
        assert_eq!(log_sd(&[0.3, 0.4], 0.0, 0.7), 0.7);
        assert_eq!(log_sd(&[0.3, 0.4], 0.0, 9.0), MAX_LOG_SD);
        assert_eq!(log_sd(&[f64::INFINITY, 0.0, 0.0], 0.0, 0.7), 0.7);
        // Chance's share of the variance isn't spread, down to the bound
        assert!((log_sd(&[0.6, -0.6, 0.6], 0.2, 0.7) - 0.4).abs() < 1e-12);
        assert_eq!(log_sd(&[0.5, -0.5, 0.5], 0.3, 0.7), MIN_LOG_SD);
    }

    #[test]
    fn a_refit_can_t_widen_the_spread_past_the_bound() {
        // Current numbers with an absurd spread, and too little history to measure another
        let mut current = fitted();
        current.spread = Spread {
            inflow_sd: 9.0,
            drying_sd: f64::INFINITY,
            rain_sd: 4.0,
        };
        let history = [wet_log(Some(14200), false)];
        let m = refit(&current, &history);
        assert_eq!(
            m.spread,
            Spread {
                inflow_sd: MAX_LOG_SD,
                drying_sd: MAX_LOG_SD,
                rain_sd: MAX_LOG_SD,
            }
        );
        assert!(is_finite(&m));
    }

    #[test]
    fn refit_on_odd_histories_stays_finite() {
        let current = fitted();
        let wet = synthetic(
            &water(),
            35.0,
            20.0,
            &[(0.0, 0.3), (900.0, 0.0)],
            None,
            1800.0,
        );
        let mut no_rows = dry_log(0.5);
        (no_rows.levels, no_rows.steps, no_rows.track_c) = (Vec::new(), Vec::new(), Vec::new());
        no_rows.forecast.clear();
        let mut backwards = dry_log(0.5);
        backwards.end_s = -10.0;
        for history in [
            Vec::new(),
            vec![dry_log(0.0)],
            vec![dry_log(0.5)],
            vec![wet.clone()],
            vec![no_rows, backwards],
            vec![dry_log(0.0), dry_log(0.5), wet],
        ] {
            let m = refit(&current, &history);
            assert!(is_finite(&m), "{history:?} gave {m:?}");
            assert_eq!(m.fitted_on, history.len());
            // A history without rain or wetness leaves the water and the levels alone
            let had_weather = |log: &SessionLog| {
                log.levels.iter().any(|&(_, level)| level > 0)
                    || log.steps.iter().any(|&(_, step)| step > 0)
            };
            if history.iter().all(|log| !had_weather(log)) {
                assert_eq!(m.water, current.water);
                assert_eq!(m.rain.sky_level, current.rain.sky_level);
                assert_eq!(m.rain.level_raining, current.rain.level_raining);
            }
        }
        // Nothing to learn from: the current numbers
        assert_eq!(
            refit(&current, &[]),
            Fitted {
                spread: fit_spread(&current, &current.water, &[]),
                fitted_on: 0,
                ..current.clone()
            }
        );
    }

    /// A wet log, calibration or from `build`, from numbers a little off the spec's
    fn wet_log(build: Option<i64>, calibration: bool) -> SessionLog {
        let w = WaterParams {
            b: water().b * 0.8,
            ..water()
        };
        let mut log = synthetic(&w, 35.0, 20.0, &[(0.0, 0.3), (900.0, 0.0)], None, 1800.0);
        (log.game_build, log.calibration) = (build, calibration);
        log
    }

    #[test]
    fn refit_rejected_when_reference_error_rises() {
        let current = fitted();
        let history = vec![wet_log(Some(14200), true), wet_log(Some(14200), true)];
        let reference = reference_sessions(&history);
        let base = water_loss(&current.water, &reference);
        assert!(
            base > 0.0,
            "the current numbers aren't the synthetic ones exactly: {base}"
        );
        // A candidate whose reference loss is 1.2 × the current one's
        let mut scale = 1.0;
        let mut candidate = current.clone();
        while water_loss(&candidate.water, &reference) < 1.2 * base && scale < 100.0 {
            scale *= 1.02;
            candidate.water.b = current.water.b * scale;
        }
        assert!(!accept(&current, &candidate, &history));
        assert!(accept(&current, &current, &history));
        let mut broken = current.clone();
        broken.rain.on.a = f64::NAN;
        assert!(!accept(&current, &broken, &history));
    }

    #[test]
    fn newer_build_becomes_reference() {
        let mut history = vec![wet_log(Some(14200), true), dry_log(0.0)];
        history[1].calibration = true;
        history.extend((0..2).map(|_| wet_log(Some(14300), false)));
        history.extend((0..5).map(|_| wet_log(None, false)));
        // Two from the newer build, and unknown builds: still the calibration sessions
        assert_eq!(reference_sessions(&history).len(), 2);
        assert!(
            reference_sessions(&history)
                .iter()
                .all(|log| log.calibration)
        );
        // A third makes them the reference; a dry one from that build doesn't count
        let mut dry_newer = dry_log(0.5);
        dry_newer.game_build = Some(14300);
        history.push(dry_newer);
        history.push(wet_log(Some(14300), false));
        let reference = reference_sessions(&history);
        assert_eq!(reference.len(), 3);
        assert!(
            reference
                .iter()
                .all(|log| log.game_build == Some(14300) && teaches_water(log))
        );
        // An older build than the calibration one never does
        let mut older = vec![wet_log(Some(14200), true)];
        older.extend((0..3).map(|_| wet_log(Some(14100), false)));
        assert!(reference_sessions(&older).iter().all(|log| log.calibration));
    }

    #[test]
    fn references_are_sessions_the_water_fit_can_use() {
        // Three wet sessions from a newer build, none with `raining`: the gate would compare an
        // error of 0 with 0, so the calibration sessions stay the reference
        let mut history = vec![wet_log(Some(14200), true), wet_log(Some(14200), true)];
        for _ in 0..3 {
            let mut log = wet_log(Some(14300), false);
            log.raining = None;
            history.push(log);
        }
        assert!(
            reference_sessions(&history)
                .iter()
                .all(|log| log.calibration)
        );
        let current = fitted();
        let mut worse = current.clone();
        worse.water.b *= 3.0;
        assert!(!accept(&current, &worse, &history));
    }

    #[test]
    fn dry_sessions_are_left_out_of_the_water_fit() {
        // Dry throughout under a wet forecast: no step error whatever the numbers
        assert!(water_session(&dry_log(0.5)).is_none());
        assert!(water_session(&wet_log(None, false)).is_some());
        // Wet at the start, or rain that never wet the track, still teach it
        let mut wet_start = dry_log(0.0);
        wet_start.wet_start = Some(40.0);
        assert!(water_session(&wet_start).is_some());
        let mut light = dry_log(0.5);
        light.raining = Some(vec![(0.0, 0.0), (100.0, 0.01)]);
        assert!(water_session(&light).is_some());
    }

    #[test]
    fn a_session_found_wet_starts_in_its_step_s_band() {
        // Wet when Bono first reads it, with no wet start setting: it starts at step 3, not dry
        let w = water();
        let mut log = dry_log(0.0);
        log.steps = vec![(0.0, 3), (900.0, 2)];
        let s = water_session(&log).unwrap();
        // With drying off it stays there (the tracker starts W at the bottom of the band)
        let mut steps = Vec::new();
        simulate(&w, &s, 1.0, 0.0, |_, step| steps.push(step));
        assert!(steps.iter().all(|&step| step == 3), "{:?}", &steps[..5]);
    }

    #[test]
    fn a_race_s_rain_walk_reaches_its_end() {
        // Run 03r's race, whose forecast boundaries, moved to session time and back, round to
        // just under themselves
        let mut log = dry_log(0.5);
        log.session_type = "race".into();
        (log.clock_start_s, log.length_s, log.end_s) =
            (70.60000000000001, 899.9625244140625, 993.0);
        log.levels = vec![(0.0, 0), (368.4, 1), (892.2, 0)];
        let r = RainParams {
            lead_fraction: 0.225,
            lead_cap_s: 900.0,
            ..rain()
        };
        let (done, walked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut seconds, mut moves) = (0.0, 0);
            walk_rain(&r, &log, |_, to, _, s| {
                seconds += s;
                moves += usize::from(to.is_some());
            });
            done.send((seconds, moves)).unwrap();
        });
        let (seconds, moves) = walked
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the walk ends");
        assert!((seconds - 993.0).abs() < 1e-9, "{seconds}");
        assert_eq!(moves, 2);
    }

    #[test]
    fn a_log_without_a_forecast_teaches_no_rain() {
        // A test day: rain came and went, but under no forecast
        let mut log = dry_log(0.0);
        log.forecast.clear();
        log.levels = vec![(0.0, 0), (300.0, 1), (900.0, 0)];
        let mut stats = RainStats::default();
        rain_stats(&rain(), &log, &mut stats);
        assert!(stats.entries.is_empty(), "{stats:?}");
        let fit = fit_rain(&rain(), &[&log]);
        assert_eq!((fit.on, fit.off), (rain().on, rain().off));
    }

    #[test]
    fn rain_spread_isn_t_chance() {
        // Sessions whose rain follows the rates exactly, each with a handful of moves: what's
        // left of their multipliers' spread after chance is next to nothing
        let r = rain();
        let mut rng = StdRng::seed_from_u64(11);
        let logs: Vec<SessionLog> = (0..60)
            .map(|_| rain_log(&r, 0.5, 1800.0, &mut rng))
            .collect();
        let logs: Vec<&SessionLog> = logs.iter().collect();
        let m = Fitted {
            rain: r,
            ..fitted()
        };
        let spread = fit_spread(&m, &m.water, &logs);
        assert!(spread.rain_sd < 0.25, "{spread:?}");
    }

    #[test]
    fn water_numbers_round_trip_through_the_fit_s_parameters() {
        let w = WaterParams {
            down: [0.01, 0.31, 1.62, 6.0, 12.0],
            ..water()
        };
        let back = water_from_x(&water_to_x(&w));
        for (a, b) in [
            (w.c, back.c),
            (w.p, back.p),
            (w.b, back.b),
            (w.dew_d, back.dew_d),
        ] {
            assert!((a - b).abs() < 1e-12);
        }
        for i in 0..5 {
            assert!((w.up[i] - back.up[i]).abs() < 1e-9);
            assert!((w.down[i] - back.down[i]).abs() < 1e-9);
        }
    }

    #[test]
    fn shipped_files_load() {
        let dir = tempfile::tempdir().unwrap();
        let history = crate::engineer::weather::history::load_history(dir.path());
        assert!(history.iter().filter(|log| log.calibration).count() >= 36);
        let shipped = crate::engineer::weather::history::load_fitted(dir.path());
        assert_eq!(shipped, crate::engineer::weather::history::shipped_fitted());
        assert!(is_finite(&shipped));
        assert_eq!(shipped.fitted_on, history.len());
        // The calibration sessions are their own reference
        assert_eq!(reference_sessions(&history).len(), history.len());
    }

    /// `p`'s next change as `r24_loo.py` predicts it for its error: the step's first move either
    /// way, with the session's inputs held past its end up to [`HORIZON_S`]
    fn next_change_either_way(w: &WaterParams, s: &WaterSession, p: &StepPrediction) -> f64 {
        let last = s.observed.len() - 1;
        let mut water = p.water;
        for k in 0..last - p.from + 1 + (HORIZON_S / DT) as usize {
            let i = (p.from + k).min(last);
            let drying = drying_rate(w, s.track_c[i], s.dew_c[i]);
            water = water_after(w, water, s.raining[i], drying, DT);
            if step_after(w, p.step, water) != p.step {
                return (p.from + k + 1) as f64 * DT;
            }
        }
        last as f64 * DT + HORIZON_S
    }

    /// The joint 10% and 90% of `p`'s next change over the scenarios' inflow and drying
    /// multipliers at `spread`, from a grid at −2..2 sd weighted as the lognormal
    fn joint_band(
        w: &WaterParams,
        s: &WaterSession,
        p: &StepPrediction,
        spread: &Spread,
    ) -> (f64, f64) {
        let grid: Vec<(f64, f64)> = (-8..=8)
            .map(|k| {
                let z = f64::from(k) / 4.0;
                (z, (-z * z / 2.0).exp())
            })
            .collect();
        let mut band = Vec::new();
        for &(zi, wi) in &grid {
            for &(zd, wd) in &grid {
                let mult = ((zi * spread.inflow_sd).exp(), (zd * spread.drying_sd).exp());
                band.push((next_change(w, s, p, mult), wi * wd));
            }
        }
        band.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total: f64 = band.iter().map(|b| b.1).sum();
        let quantile = |q: f64| {
            let mut sum = 0.0;
            band.iter()
                .find(|b| {
                    sum += b.1;
                    sum >= q * total
                })
                .map_or(f64::INFINITY, |b| b.0)
        };
        (quantile(0.1), quantile(0.9))
    }

    /// The share of held-out rain changes inside the scenarios' 10–90% band of the wait for the
    /// next change, and the share before its 10%, with one multiplier on all the rates drawn at
    /// width `sd`; the rates fitted without the session, at `r`'s lead and skies. And how many.
    fn rain_coverage(r: &RainParams, logs: &[&SessionLog], sd: f64) -> (f64, f64, usize) {
        let per_log: Vec<RainStats> = logs
            .iter()
            .map(|log| {
                let mut stats = RainStats::default();
                rain_stats(r, log, &mut stats);
                stats
            })
            .collect();
        let mut rng = StdRng::seed_from_u64(12);
        let (mut inside, mut early, mut n) = (0, 0, 0);
        for (i, log) in logs.iter().enumerate() {
            let Some((start, first, moves)) = rain_path(log) else {
                continue;
            };
            if log.forecast.is_empty() || moves.is_empty() {
                continue;
            }
            let mut others = RainStats::default();
            for (_, stats) in per_log.iter().enumerate().filter(|&(j, _)| j != i) {
                others.merge(stats);
            }
            let rates = fit_rates(r, &others).0;
            let f = log.forecast();
            // The level after each change, moves at one time taken together
            let mut events = vec![(start, first)];
            for &(t, _, to) in &moves {
                match events.last_mut() {
                    Some(last) if last.0 == t => last.1 = to,
                    _ => events.push((t, to)),
                }
            }
            for pair in events.windows(2) {
                let ((t, level), (next, _)) = (pair[0], pair[1]);
                let clock = t - log.clock_start_s;
                let mut waits: Vec<f64> = (0..400)
                    .map(|_| {
                        let mult =
                            (crate::engineer::weather::scenario::normal(&mut rng) * sd).exp();
                        next_move(
                            &rates,
                            &f,
                            level,
                            clock,
                            clock + 4.0 * 3600.0,
                            mult,
                            &mut rng,
                        )
                        .map_or(f64::INFINITY, |(at, _)| at - clock)
                    })
                    .collect();
                waits.sort_by(f64::total_cmp);
                let actual = next - t;
                inside += usize::from(waits[40] <= actual && actual <= waits[360]);
                early += usize::from(actual < waits[40]);
                n += 1;
            }
        }
        let share = |count: usize| count as f64 / n.max(1) as f64;
        (share(inside), share(early), n)
    }

    #[test]
    fn band_width_recovers_a_lognormal_spread() {
        // Held-out step times whose multipliers are lognormal at 0.6
        let mut rng = StdRng::seed_from_u64(13);
        let logs: Vec<f64> = (0..300)
            .map(|_| (crate::engineer::weather::scenario::normal(&mut rng) * 0.6).abs())
            .collect();
        let width = band_width(&logs, 10, 0.5);
        assert!((width / 0.6 - 1.0).abs() < 0.15, "{width}");
        // Too few step times or sessions, or none in range: the current width
        assert_eq!(band_width(&logs[..9], 10, 0.5), 0.5);
        assert_eq!(band_width(&logs, 2, 0.5), 0.5);
        assert_eq!(band_width(&[f64::INFINITY; 20], 10, 0.5), 0.5);
        assert_eq!(band_width(&logs, 10, 9.0).min(width), width);
    }

    #[test]
    fn matching_multiplier_brings_the_step_when_it_came() {
        // A session that rained twice as hard as the numbers say: its first rise needs an inflow
        // multiplier of 2
        let w = water();
        let wetter = WaterParams {
            c: w.c * 2.0,
            ..w.clone()
        };
        let log = synthetic(
            &wetter,
            35.0,
            20.0,
            &[(0.0, 0.0), (10.0, 0.15), (1500.0, 0.0)],
            None,
            3600.0,
        );
        let s = water_session(&log).unwrap();
        let predictions = step_predictions(&w, &s);
        let first = &predictions[0];
        assert!(first.wetting && first.from == 0);
        let x = matching_log_multiplier(&w, &s, first);
        assert!((x - 2f64.ln()).abs() < 0.05, "{x}");
        // A change no multiplier in range reaches
        let never = StepPrediction {
            from: first.from,
            water: first.water,
            step: first.step,
            actual_s: 1.0,
            wetting: true,
        };
        assert_eq!(matching_log_multiplier(&w, &s, &never), f64::INFINITY);
    }

    #[test]
    fn a_rise_is_matched_by_rises_only() {
        // The falling threshold under step 4 sits on the rising one, so W pinned at the rise to 4
        // falls back under it within one grid step at a small inflow: that's not the rise to 5
        let w = water();
        assert_eq!(w.down[3], w.up[3]);
        let log = synthetic(&w, 35.0, 20.0, &[(0.0, 0.0), (10.0, 0.5)], None, 3600.0);
        let s = water_session(&log).unwrap();
        let predictions = step_predictions(&w, &s);
        let to_5 = predictions
            .iter()
            .find(|p| p.step == 4 && p.wetting)
            .unwrap();
        let x = matching_log_multiplier(&w, &s, to_5);
        assert!(x.abs() < 0.1, "{x}");
        // Even at the smallest inflow, the step doesn't count as changing until W rises
        assert!(next_change(&w, &s, to_5, ((-MAX_LOG_MULT).exp(), 1.0)) > to_5.actual_s);
    }

    #[test]
    fn a_session_found_wet_is_not_predicted_from_its_start() {
        // No wet start setting, no rain at load, but at step 3 when first read: its start isn't
        // W = 0 at step 0
        let mut log = dry_log(0.0);
        log.steps = vec![(0.0, 3), (900.0, 2)];
        let s = water_session(&log).unwrap();
        let predictions = step_predictions(&water(), &s);
        assert!(
            predictions.iter().all(|p| p.from > 0),
            "{}",
            predictions.len()
        );
    }

    #[test]
    fn the_spread_is_measured_on_the_most_recent_sessions() {
        let logs: Vec<SessionLog> = (0..MAX_SPREAD_SESSIONS + 5)
            .map(|i| {
                let mut log = dry_log(0.0);
                log.end_s = 1000.0 + 10.0 * i as f64;
                log.steps = vec![(0.0, 0), (100.0, 1)];
                log
            })
            .collect();
        let logs: Vec<&SessionLog> = logs.iter().collect();
        let sessions = spread_sessions(&logs);
        assert_eq!(sessions.len(), MAX_SPREAD_SESSIONS);
        // The first five are left out: each session's grid runs to its own end
        let points = |log: &SessionLog| water_session(log).unwrap().observed.len();
        assert_eq!(sessions[0].observed.len(), points(logs[5]));
        assert_eq!(
            sessions.last().unwrap().observed.len(),
            points(logs.last().unwrap())
        );
    }

    #[test]
    #[ignore = "refits on the shipped history: run by hand in release, then commit what it writes"]
    fn writes_shipped_fitted() {
        let dir = tempfile::tempdir().unwrap();
        let history = crate::engineer::weather::history::load_history(dir.path());
        assert_eq!(history.len(), 36);
        // Started on the path to the better optimum: the inflow and every threshold but the first
        // (which fixes W's scale) scaled together by 3.5. Neither fit makes that joint move from
        // the spec's numbers, which put the first wetting of a dry track ~2 min late
        // (D:\LMUData\weather\fit\first_wetting\fw_thr.out)
        let mut start = fitted();
        let rescale = 3.5;
        start.water.c *= rescale;
        start.water.wet_start_scale *= rescale;
        start.water.load_rain_water *= rescale;
        for threshold in start.water.up[1..].iter_mut().chain(&mut start.water.down) {
            *threshold *= rescale;
        }
        let started = std::time::Instant::now();
        let m = refit(&start, &history);
        let refit_s = started.elapsed().as_secs_f64();
        println!("refit in {refit_s:.1} s: {m:#?}");
        // The rain rates' move, and what it does to rain starting under a 0% forecast
        for (name, r) in [("before", &start.rain), ("after", &m.rain)] {
            println!(
                "{name}: on {:?} off {:?} up {:?} back {:?} down {:?} lead ({}, {}) skies {:?}",
                r.on, r.off, r.up, r.back, r.down, r.lead_fraction, r.lead_cap_s, r.sky_level,
            );
            println!(
                "  under 0%, rain starts at {:.2e}/s (a mean wait of {:.1} h)",
                r.on.rate(0.0),
                1.0 / r.on.rate(0.0) / 3600.0
            );
        }

        // What the refit's time goes on
        let logs: Vec<&SessionLog> = history.iter().collect();
        let timed = std::time::Instant::now();
        fit_water(&start.water, &logs);
        let water_s = timed.elapsed().as_secs_f64();
        let timed = std::time::Instant::now();
        let steps = held_out_steps(&start.water, &logs);
        println!(
            "water fit {water_s:.1} s, held-out step times {:.1} s",
            timed.elapsed().as_secs_f64()
        );

        // Each kind's held-out step times against its own band at the refit's width and the
        // previous one: inside the 10–90% band, before its 10%, and none in range
        for (name, wetting, widths) in [
            ("inflow", true, [m.spread.inflow_sd, start.spread.inflow_sd]),
            (
                "drying",
                false,
                [m.spread.drying_sd, start.spread.drying_sd],
            ),
        ] {
            let kind: Vec<&HeldOutStep> = steps.iter().filter(|h| h.wetting == wetting).collect();
            let n = kind.len() as f64;
            let skipped = kind.iter().filter(|h| !h.log_mult.is_finite()).count();
            for sd in widths {
                let inside = kind.iter().filter(|h| h.log_mult.abs() <= Z90 * sd).count();
                let early = kind.iter().filter(|h| h.log_mult > Z90 * sd).count();
                println!(
                    "{name} at {sd:.2}: {} step times ({skipped} beyond e^±4), inside 10-90% {:.2}, before 10% {:.2}",
                    kind.len(),
                    inside as f64 / n,
                    early as f64 / n
                );
            }
        }

        // Leave one session out, each fit started from the numbers before the refit: next-step
        // error, and the joint band over both multipliers
        let sessions = spread_sessions(&logs);
        let water_logs: Vec<&SessionLog> =
            logs.iter().copied().filter(|l| teaches_water(l)).collect();
        let water_logs = &water_logs[water_logs.len() - sessions.len()..];
        let mut rows = Vec::new();
        for (i, s) in sessions.iter().enumerate() {
            let w = held_out_water(&start.water, &sessions, i);
            let predictions = step_predictions(&w, s);
            let mut errors = 0.0;
            for p in &predictions {
                // The error as the plan's target was set: a move either way ends the prediction
                let base = next_change_either_way(&w, s, p);
                errors += (base - p.actual_s).abs();
                // The step times that need a big multiplier, to see what they have in common
                let x = matching_log_multiplier(&w, s, p);
                if !(x.abs() <= 0.8) {
                    let log = water_logs[i];
                    println!(
                        "  needs e^{x:.2} on {}: session {i} ({} {:?}, wet start {:?}, rain at load {}), from {} s at step {} (W {:.2}), came at {} s, predicted {base} s",
                        if p.wetting { "inflow" } else { "drying" },
                        log.session_type,
                        log.track,
                        log.wet_start,
                        log.raining_at_load(),
                        p.from as f64 * DT,
                        p.step,
                        p.water,
                        p.actual_s,
                    );
                }
                rows.push((
                    base,
                    p.actual_s,
                    joint_band(&w, s, p, &m.spread),
                    joint_band(&w, s, p, &start.spread),
                ));
            }
            println!(
                "held out session {i:2}: {} predictions, MAE {:4.0} s, D {:.2}",
                predictions.len(),
                errors / predictions.len().max(1) as f64,
                w.dew_d
            );
        }
        let n = rows.len() as f64;
        let mae = rows.iter().map(|r| (r.0 - r.1).abs()).sum::<f64>() / n;
        println!(
            "leave-one-out: {} predictions, next-step MAE {mae:.0} s",
            rows.len()
        );
        for (name, pick) in [("refit's", 0usize), ("previous", 1usize)] {
            let band = |r: &(f64, f64, (f64, f64), (f64, f64))| if pick == 0 { r.2 } else { r.3 };
            let inside = rows
                .iter()
                .filter(|r| band(r).0 <= r.1 && r.1 <= band(r).1)
                .count() as f64
                / n;
            let early = rows.iter().filter(|r| r.1 < band(r).0).count() as f64 / n;
            println!(
                "  joint band at the {name} spread: inside 10-90% {inside:.2}, before 10% {early:.2}"
            );
        }

        // Rain changes, held out, at the refit's width and the spec's
        for sd in [m.spread.rain_sd, 0.75] {
            let (inside, early, n) = rain_coverage(&m.rain, &logs, sd);
            println!(
                "rain at {sd:.2}: {n} changes, inside 10-90% {inside:.2}, before 10% {early:.2}"
            );
        }

        assert!(mae <= 130.0, "next-step MAE {mae:.0} s");
        assert!((0.5..=3.0).contains(&m.water.dew_d), "D {}", m.water.dew_d);

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/engineer/weather/shipped_fitted.json");
        std::fs::write(path, serde_json::to_string_pretty(&m).unwrap() + "\n").unwrap();
    }
}
