//! Scenarios: the advance step the strategy search calls in its rollouts, and the rough reads
//! for the analyst.

use super::{
    Fitted, Forecast, STEPS, TrackTempFit, WaterParams,
    rain::{next_boundary, next_move, sky_level, stretch},
    water::{self, dew_point_c, drying_rate, step_after, water_after},
};
use rand::RngExt;

/// The air temperature (°C) assumed for a session with no forecast points
const DEFAULT_AIR_C: f64 = 20.0;
/// How often the outlook looks at its scenarios
const OUTLOOK_STEP_S: f64 = 30.0;

/// The weather at one moment of a scenario, or live
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherState {
    /// On the forecast's clock: session time minus the session time the forecast's fractions count
    /// from (the green flag in races, else 0)
    pub t: f64,
    /// Rain level, an index into [`LEVELS`](super::LEVELS)
    pub level: u8,
    /// The hidden water W
    pub water: f64,
    /// Wetness step, an index into [`STEPS`]
    pub step: u8,
    pub track_c: f64,
}

impl WeatherState {
    /// The track's wetness (0 to 1) at its water within its step (see [`water::wetness`])
    pub fn wetness(&self, w: &WaterParams) -> f64 {
        water::wetness(w, self.step, self.water)
    }
}

/// One scenario's multipliers on the model's rates, so the search hedges against the model's
/// own uncertainty, not only the rain's randomness
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scenario {
    /// On the inflow `c·r^p`
    pub inflow: f64,
    /// On the drying rate
    pub drying: f64,
    /// On every rain rate
    pub rain: f64,
}

/// Draws a scenario's multipliers: lognormal, with the log-sd in `m.spread`
pub fn start_scenario(m: &Fitted, rng: &mut impl rand::Rng) -> Scenario {
    Scenario {
        inflow: (m.spread.inflow_sd * normal(rng)).exp(),
        drying: (m.spread.drying_sd * normal(rng)).exp(),
        rain: (m.spread.rain_sd * normal(rng)).exp(),
    }
}

/// A standard normal draw (Box–Muller)
pub(crate) fn normal(rng: &mut impl rand::Rng) -> f64 {
    // `random` draws from [0, 1), so `1 − u` is never 0
    let u = 1.0 - rng.random::<f64>();
    let v = rng.random::<f64>();
    (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
}

/// Advances `state` by `dt`: rain by the step model (rates × `sc.rain`), W by the water equation
/// filled at the level's typical `raining` (inflow × `sc.inflow`), drying × `sc.drying`. Track
/// temperature is held. The dew point comes from the forecast stretch in force (plain, no lead),
/// re-read at each of its boundaries.
pub fn advance(
    m: &Fitted,
    f: &Forecast,
    sc: &Scenario,
    state: &mut WeatherState,
    dt: f64,
    rng: &mut impl rand::Rng,
) {
    // The inflow multiplier scales c in `c·r^p`
    let water = WaterParams {
        c: m.water.c * sc.inflow,
        ..m.water.clone()
    };
    let end = state.t + dt;
    while state.t < end {
        // Between rain moves and forecast boundaries the inputs are constant, so W follows the
        // closed form and only moves one way. A move drawn past the boundary is drawn again from
        // there: the wait is memoryless
        let piece_end = next_boundary(f, 0.0, state.t).min(end);
        let next = next_move(&m.rain, f, state.level, state.t, piece_end, sc.rain, rng);
        let until = next.map_or(piece_end, |(t, _)| t);
        let dew_c =
            stretch(f, state.t).map_or(f64::NEG_INFINITY, |p| dew_point_c(p.air_c, p.humidity));
        let drying = drying_rate(&water, state.track_c, dew_c) * sc.drying;
        let raining = m.rain.level_raining[usize::from(state.level.min(5))];
        state.water = water_after(&water, state.water, raining, drying, until - state.t);
        state.step = step_after(&water, state.step, state.water);
        state.t = until;
        if let Some((_, level)) = next {
            state.level = level;
        }
    }
}

/// Whether a time of day (seconds since midnight) counts as night for [`predicted_track_c`]:
/// before 7 AM or from 8 PM. Rough, as sunset moves with the track and the date; the fit learns
/// what night does to the track from the same rule.
pub fn is_night(time_of_day_s: f64) -> bool {
    let hour = time_of_day_s.rem_euclid(86_400.0) / 3600.0;
    !(7.0..20.0).contains(&hour)
}

/// Track temperature before a session starts, from the forecast's air temperature and sky and
/// whether it's night
pub fn predicted_track_c(fit: &TrackTempFit, air_c: f64, sky: i64, night: bool) -> f64 {
    let overcast_or_rain = if sky >= 4 { fit.rainy_sky } else { 0.0 };
    let night = if night { fit.night } else { 0.0 };
    fit.intercept + fit.per_air_c * air_c + overcast_or_rain + night
}

/// A session that hasn't started: dry track (water 0, step 0), rain level drawn from the first
/// stretch's chance and sky level, track temperature from [`predicted_track_c`] at the first point.
#[cfg_attr(not(test), allow(dead_code))] // called by the strategy search, still to be built
pub fn before_session(
    m: &Fitted,
    f: &Forecast,
    night: bool,
    rng: &mut impl rand::Rng,
) -> WeatherState {
    let first = f.points.first();
    let level = match first {
        Some(p) if rng.random::<f64>() < p.rain_chance => sky_level(&m.rain, p.sky).max(1),
        _ => 0,
    };
    let track_c = match first {
        Some(p) => predicted_track_c(&m.track_c, p.air_c, p.sky, night),
        None => predicted_track_c(&m.track_c, DEFAULT_AIR_C, 0, night),
    };
    WeatherState {
        t: 0.0,
        level,
        water: 0.0,
        step: 0,
        track_c,
    }
}

/// The rough read for the analyst, as shares of scenarios from the live state
#[derive(Clone, Debug, PartialEq)]
pub struct Outlook {
    /// Rain at some point in the next 10 minutes (looked at every 30 s)
    pub rain_in_10_min_pct: f64,
    /// Rain at some point in the next 30 minutes
    pub rain_in_30_min_pct: f64,
    /// A dry track (wetness step 0) in 30 minutes
    pub dry_in_30_min_pct: f64,
    /// The median wetness (a [`STEPS`] value, 0–1) in 30 minutes
    pub median_wetness_in_30_min: f64,
}

/// Draws `n` scenarios 30 minutes ahead from `live` and summarises them
pub fn outlook(
    m: &Fitted,
    f: &Forecast,
    live: &WeatherState,
    n: usize,
    rng: &mut impl rand::Rng,
) -> Outlook {
    let (mut rain_10, mut rain_30, mut dry_30) = (0, 0, 0);
    let mut wetness = Vec::with_capacity(n);
    for _ in 0..n {
        let sc = start_scenario(m, rng);
        let mut state = live.clone();
        let mut rained = state.level > 0;
        for i in 1..=60 {
            advance(m, f, &sc, &mut state, OUTLOOK_STEP_S, rng);
            rained |= state.level > 0;
            if i == 20 {
                rain_10 += usize::from(rained);
            }
        }
        rain_30 += usize::from(rained);
        dry_30 += usize::from(state.step == 0);
        wetness.push(STEPS[usize::from(state.step.min(5))]);
    }
    wetness.sort_by(f64::total_cmp);
    let pct = |count: usize| 100.0 * count as f64 / n.max(1) as f64;
    Outlook {
        rain_in_10_min_pct: pct(rain_10),
        rain_in_30_min_pct: pct(rain_30),
        dry_in_30_min_pct: pct(dry_30),
        median_wetness_in_30_min: wetness.get(n / 2).copied().unwrap_or(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::test_model::{fitted, flat_forecast};
    use rand::{SeedableRng, rngs::StdRng};

    fn dry(t: f64, track_c: f64) -> WeatherState {
        WeatherState {
            t,
            level: 0,
            water: 0.0,
            step: 0,
            track_c,
        }
    }

    #[test]
    fn dry_forecast_stays_dry() {
        let m = fitted();
        let f = flat_forecast(0.0, 1, 3600.0);
        let mut rng = StdRng::seed_from_u64(1);
        let (mut dry_level, mut dry_track) = (0, 0);
        for _ in 0..300 {
            let sc = start_scenario(&m, &mut rng);
            let mut state = dry(0.0, 35.0);
            advance(&m, &f, &sc, &mut state, 1800.0, &mut rng);
            assert_eq!(state.t, 1800.0);
            dry_level += usize::from(state.level == 0);
            dry_track += usize::from(state.step == 0);
        }
        // Rain under a 0% forecast is rare but possible: the fitted onset rate at chance 0,
        // e^-9.43 per second, starts rain within 30 minutes in about one scenario in seven
        assert!(dry_level >= 270, "{dry_level} of 300 dry");
        assert!(dry_track >= 240, "{dry_track} of 300 with a dry track");
    }

    #[test]
    fn soaked_track_dries_at_the_fitted_rate() {
        let m = fitted();
        let mut f = flat_forecast(0.0, 1, 3600.0);
        for point in &mut f.points {
            (point.air_c, point.humidity) = (0.0, 0.1); // dew point about −25 °C
        }
        let sc = Scenario {
            inflow: 1.0,
            drying: 1.0,
            rain: 0.0,
        };
        let mut rng = StdRng::seed_from_u64(2);
        let mut state = WeatherState {
            water: m.water.up[4],
            step: 5,
            ..dry(0.0, 35.0)
        };
        while state.step > 3 {
            advance(&m, &f, &sc, &mut state, 1.0, &mut rng);
        }
        let k = drying_rate(&m.water, 35.0, -25.0);
        let expected = (m.water.up[4] / m.water.down[3]).ln() / k;
        assert!(
            (state.t / expected - 1.0).abs() < 0.05,
            "{} s against {expected} s",
            state.t
        );
    }

    #[test]
    fn multipliers_have_the_fitted_spread() {
        let m = fitted();
        let mut rng = StdRng::seed_from_u64(3);
        let draws: Vec<Scenario> = (0..20_000).map(|_| start_scenario(&m, &mut rng)).collect();
        let log_sd = |pick: fn(&Scenario) -> f64| {
            let logs: Vec<f64> = draws.iter().map(|sc| pick(sc).ln()).collect();
            let mean = logs.iter().sum::<f64>() / logs.len() as f64;
            (logs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / logs.len() as f64).sqrt()
        };
        assert!((log_sd(|sc| sc.inflow) - m.spread.inflow_sd).abs() < 0.02);
        assert!((log_sd(|sc| sc.drying) - m.spread.drying_sd).abs() < 0.02);
        assert!((log_sd(|sc| sc.rain) - m.spread.rain_sd).abs() < 0.02);
    }

    #[test]
    fn outlook_matches_its_scenarios() {
        let m = fitted();
        let mut rng = StdRng::seed_from_u64(4);
        let soaked = WeatherState {
            water: m.water.up[4],
            step: 5,
            ..dry(0.0, 30.0)
        };
        let wet = outlook(&m, &flat_forecast(1.0, 8, 3600.0), &soaked, 300, &mut rng);
        assert!(wet.rain_in_30_min_pct > 90.0, "{wet:?}");
        assert!(wet.rain_in_10_min_pct <= wet.rain_in_30_min_pct);
        assert!(wet.median_wetness_in_30_min >= STEPS[3], "{wet:?}");

        let clear = outlook(
            &m,
            &flat_forecast(0.0, 1, 3600.0),
            &dry(0.0, 30.0),
            300,
            &mut rng,
        );
        assert!(clear.rain_in_30_min_pct < 30.0, "{clear:?}");
        assert!(clear.dry_in_30_min_pct > 70.0, "{clear:?}");
        assert_eq!(clear.median_wetness_in_30_min, 0.0);
    }

    #[test]
    fn before_session_starts_dry() {
        let m = fitted();
        let mut rng = StdRng::seed_from_u64(5);
        let f = flat_forecast(0.0, 2, 3600.0);
        let state = before_session(&m, &f, false, &mut rng);
        assert_eq!(
            (state.t, state.water, state.step, state.level),
            (0.0, 0.0, 0, 0)
        );
        assert_eq!(state.track_c, predicted_track_c(&m.track_c, 20.0, 2, false));

        // Certain rain at the first point starts at its sky's level
        let state = before_session(&m, &flat_forecast(1.0, 8, 3600.0), true, &mut rng);
        assert_eq!((state.water, state.step, state.level), (0.0, 0, 3));
        assert_eq!(state.track_c, predicted_track_c(&m.track_c, 20.0, 8, true));
    }

    #[test]
    fn night_is_before_7_or_from_8_pm() {
        assert!(!is_night(53_100.0)); // 2:45 PM
        assert!(is_night(79_200.0)); // 10 PM
        assert!(is_night(3_600.0));
        assert!(!is_night(7.0 * 3600.0));
        assert!(is_night(86_400.0 + 3_600.0)); // past midnight on a long race
    }

    #[test]
    fn predicted_track_c_adds_its_terms() {
        let fit = fitted().track_c;
        assert_eq!(predicted_track_c(&fit, 20.0, 1, false), 25.0 + 0.75 * 20.0);
        assert_eq!(predicted_track_c(&fit, 20.0, 4, false), 25.0 + 15.0 - 18.0);
        assert_eq!(predicted_track_c(&fit, 20.0, 1, true), 25.0 + 15.0 - 25.0);
    }
}
