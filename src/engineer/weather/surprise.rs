//! How surprising a weather change is, against the forecast as the pilot reads it and against the
//! scenarios drawn at the lap start, plus a short label of what is off. The thresholds for
//! "unlikely" belong to proactive calls, not here.

use super::{
    Fitted, Forecast,
    rain::{sky_level, stretch},
    scenario::{WeatherState, advance, start_scenario},
};

/// How often the lap-start scenarios are looked at: as often as the web API is asked, so a change's
/// time is no later than LMU's own report of it would be
const DRAW_STEP_S: f64 = 2.0;

/// A weather change LMU reported
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    RainStarted,
    RainStopped,
    Heavier,
    Lighter,
    /// The wetness step rose
    Wetter,
    /// The wetness step fell
    Drier,
}

/// The scores of the latest change, each 0–1 (1 = most surprising)
#[derive(Clone, Debug, PartialEq)]
pub struct Surprise {
    pub forecast: f64,
    /// None when it isn't judged: no scenarios drawn before the change, or it came past their
    /// horizon
    pub plan: Option<f64>,
    pub label: String,
    /// Session time they were computed at
    pub at: f64,
    pub change: Change,
}

/// The forecast stretch's rain chance (0–1) at `t`, with no lead; 0 without a forecast
fn chance_at(f: &Forecast, t: f64) -> f64 {
    // `max`/`min` also turn a NaN chance into 0
    stretch(f, t).map_or(0.0, |p| p.rain_chance.max(0.0).min(1.0))
}

/// 1 − c for rain under chance c, c for no rain (stretch at `t`, no lead); 1.0 when the level is
/// ≥ 2 levels past the sky's level in the change's direction, else 0.0 for intensity changes;
/// wetness changes have no forecast score (0.0), and nothing does without a forecast.
pub fn forecast_score(m: &Fitted, f: &Forecast, change: Change, level: u8, t: f64) -> f64 {
    if f.points.is_empty() {
        return 0.0;
    }
    let (level, chance) = (level.min(5), chance_at(f, t));
    let sky = stretch(f, t).map_or(0, |p| sky_level(&m.rain, p.sky));
    let far_off = |off: bool| if off { 1.0 } else { 0.0 };
    match change {
        Change::RainStarted => 1.0 - chance,
        Change::RainStopped => chance,
        Change::Heavier => far_off(level >= sky + 2),
        Change::Lighter => far_off(level + 2 <= sky),
        Change::Wetter | Change::Drier => 0.0,
    }
}

/// The earliest time each rain level and wetness step was reached, in each lap-start scenario
#[derive(Clone, Debug, Default)]
pub struct LapDraw {
    scenarios: Vec<FirstTimes>,
    /// The last time looked at: a change after it can't be judged against the scenarios
    until: f64,
}

/// One scenario's earliest session times (infinity: never) at which the rain level, or the
/// wetness step, was at least / at most each index
#[derive(Clone, Debug)]
struct FirstTimes {
    level_at_least: [f64; 6],
    level_at_most: [f64; 6],
    step_at_least: [f64; 6],
    step_at_most: [f64; 6],
}

impl FirstTimes {
    fn never() -> Self {
        FirstTimes {
            level_at_least: [f64::INFINITY; 6],
            level_at_most: [f64::INFINITY; 6],
            step_at_least: [f64::INFINITY; 6],
            step_at_most: [f64::INFINITY; 6],
        }
    }

    fn record(&mut self, state: &WeatherState) {
        let (level, step) = (
            usize::from(state.level.min(5)),
            usize::from(state.step.min(5)),
        );
        for at in &mut self.level_at_least[..=level] {
            *at = at.min(state.t);
        }
        for at in &mut self.level_at_most[level..] {
            *at = at.min(state.t);
        }
        for at in &mut self.step_at_least[..=step] {
            *at = at.min(state.t);
        }
        for at in &mut self.step_at_most[step..] {
            *at = at.min(state.t);
        }
    }
}

/// Draws `n` scenarios `horizon_s` ahead from the live state, as the search does at a lap start
pub fn draw_lap(
    m: &Fitted,
    f: &Forecast,
    live: &WeatherState,
    horizon_s: f64,
    n: usize,
    rng: &mut impl rand::Rng,
) -> LapDraw {
    // Changes are seen at the end of each look, so their times are up to one look late. A
    // threshold the live state already meets counts as reached at the start: going back to it
    // later is never surprising against the plan
    let looks = if horizon_s.is_finite() {
        (horizon_s / DRAW_STEP_S).ceil() as usize
    } else {
        0
    };
    let scenarios = (0..n)
        .map(|_| {
            let sc = start_scenario(m, rng);
            let mut state = live.clone();
            let mut first = FirstTimes::never();
            first.record(&state);
            for _ in 0..looks {
                advance(m, f, &sc, &mut state, DRAW_STEP_S, rng);
                first.record(&state);
            }
            first
        })
        .collect();
    LapDraw {
        scenarios,
        until: live.t + looks as f64 * DRAW_STEP_S,
    }
}

/// 1 − share of the lap-start scenarios in which `change` (same direction, at least as far: to
/// level or step `reached`) had happened by `t`. None with no scenarios to judge against, or when
/// `t` is past the last time they were looked at.
pub fn plan_score(draw: &LapDraw, change: Change, reached: u8, t: f64) -> Option<f64> {
    if draw.scenarios.is_empty() || t > draw.until {
        return None;
    }
    let happened = draw
        .scenarios
        .iter()
        .filter(|first| {
            let times = match change {
                Change::RainStarted | Change::Heavier => &first.level_at_least,
                Change::RainStopped | Change::Lighter => &first.level_at_most,
                Change::Wetter => &first.step_at_least,
                Change::Drier => &first.step_at_most,
            };
            times.get(usize::from(reached)).is_some_and(|&at| at <= t)
        })
        .count();
    Some(1.0 - happened as f64 / draw.scenarios.len() as f64)
}

/// A short label of what is off, for the analyst to word the call
pub fn label(
    change: Change,
    f: &Forecast,
    t: f64,
    forecast_score: f64,
    plan_score: Option<f64>,
) -> String {
    let than = if forecast_score >= 0.5 {
        "forecast"
    } else {
        "usual"
    };
    let pace = match plan_score {
        Some(score) if score >= 0.5 => " faster than usual",
        Some(_) => " slower than usual",
        None => "",
    };
    let forecast = match f.points.is_empty() {
        true => "no forecast".to_owned(),
        false => format!("forecast {:.0}%", chance_at(f, t) * 100.0),
    };
    match change {
        Change::RainStarted => format!("rain, {forecast}"),
        Change::RainStopped => format!("no rain, {forecast}"),
        Change::Heavier => format!("heavier rain than {than}"),
        Change::Lighter => format!("lighter rain than {than}"),
        Change::Wetter => format!("wetting{pace}"),
        Change::Drier => format!("drying{pace}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::test_model::{fitted, flat_forecast};
    use rand::{SeedableRng, rngs::StdRng};

    #[test]
    fn rain_under_low_chance_is_surprising() {
        let m = fitted();
        let low = flat_forecast(0.1, 6, 1200.0);
        let high = flat_forecast(0.8, 6, 1200.0);
        assert!((forecast_score(&m, &low, Change::RainStarted, 1, 300.0) - 0.9).abs() < 1e-12);
        assert!((forecast_score(&m, &high, Change::RainStopped, 0, 300.0) - 0.8).abs() < 1e-12);
        let none = Forecast {
            length_s: 1200.0,
            points: Vec::new(),
        };
        // Nothing to be surprised against
        assert_eq!(
            forecast_score(&m, &none, Change::RainStarted, 1, 300.0),
            0.0
        );
        assert_eq!(
            label(Change::RainStarted, &none, 300.0, 0.0, None),
            "rain, no forecast"
        );
    }

    #[test]
    fn rain_two_levels_past_the_sky_is_surprising() {
        let m = fitted();
        let light = flat_forecast(1.0, 6, 1200.0); // sky level 2
        assert_eq!(forecast_score(&m, &light, Change::Heavier, 4, 0.0), 1.0);
        assert_eq!(forecast_score(&m, &light, Change::Heavier, 3, 0.0), 0.0);
        let moderate = flat_forecast(1.0, 8, 1200.0); // sky level 3
        assert_eq!(forecast_score(&m, &moderate, Change::Lighter, 1, 0.0), 1.0);
        assert_eq!(forecast_score(&m, &moderate, Change::Lighter, 2, 0.0), 0.0);
        // Rising toward a heavier sky isn't surprising, however far below it
        assert_eq!(forecast_score(&m, &moderate, Change::Heavier, 1, 0.0), 0.0);
    }

    #[test]
    fn wetness_has_no_forecast_score() {
        let m = fitted();
        let f = flat_forecast(0.0, 1, 1200.0);
        assert_eq!(forecast_score(&m, &f, Change::Wetter, 0, 300.0), 0.0);
        assert_eq!(forecast_score(&m, &f, Change::Drier, 0, 300.0), 0.0);
    }

    #[test]
    fn expected_change_scores_low_on_the_plan() {
        let never = FirstTimes::never();
        let mut rained = never.clone();
        rained.level_at_least[1] = 50.0;
        let draw = LapDraw {
            scenarios: [vec![rained; 95], vec![never; 5]].concat(),
            until: 200.0,
        };
        let score = plan_score(&draw, Change::RainStarted, 1, 100.0).unwrap();
        assert!((score - 0.05).abs() < 1e-12);
        // Before the scenarios' rain, or heavier than any of them, it's a surprise
        assert_eq!(plan_score(&draw, Change::RainStarted, 1, 40.0), Some(1.0));
        assert_eq!(plan_score(&draw, Change::Heavier, 2, 100.0), Some(1.0));
        // Past the scenarios' horizon, or without any, nothing is judged
        assert_eq!(plan_score(&draw, Change::Heavier, 2, 201.0), None);
        assert_eq!(
            plan_score(&LapDraw::default(), Change::RainStarted, 1, 100.0),
            None
        );
    }

    #[test]
    fn lap_draw_follows_the_forecast() {
        let m = fitted();
        let mut rng = StdRng::seed_from_u64(9);
        let live = WeatherState {
            t: 600.0,
            level: 0,
            water: 0.0,
            step: 0,
            track_c: 30.0,
        };
        let wet = draw_lap(
            &m,
            &flat_forecast(1.0, 8, 3600.0),
            &live,
            600.0,
            300,
            &mut rng,
        );
        assert!(plan_score(&wet, Change::RainStarted, 1, 1200.0).unwrap() < 0.1);
        // Already dry: drying to step 0 happened in every scenario
        assert_eq!(plan_score(&wet, Change::Drier, 0, 600.0), Some(0.0));
        let dry = draw_lap(
            &m,
            &flat_forecast(0.0, 1, 3600.0),
            &live,
            600.0,
            300,
            &mut rng,
        );
        assert!(plan_score(&dry, Change::RainStarted, 1, 1200.0).unwrap() > 0.8);
        assert!(plan_score(&dry, Change::Wetter, 3, 1200.0).unwrap() > 0.99);
    }

    #[test]
    fn label_names_the_chance() {
        let dry = flat_forecast(0.0, 1, 1200.0);
        let wet = flat_forecast(0.8, 7, 1200.0);
        assert_eq!(
            label(Change::RainStarted, &dry, 300.0, 1.0, Some(0.9)),
            "rain, forecast 0%"
        );
        assert_eq!(
            label(Change::RainStopped, &wet, 300.0, 0.8, Some(0.9)),
            "no rain, forecast 80%"
        );
        assert_eq!(
            label(Change::Heavier, &wet, 300.0, 1.0, Some(0.9)),
            "heavier rain than forecast"
        );
        assert_eq!(
            label(Change::Lighter, &wet, 300.0, 1.0, Some(0.9)),
            "lighter rain than forecast"
        );
        assert_eq!(
            label(Change::Wetter, &wet, 300.0, 0.0, Some(0.9)),
            "wetting faster than usual"
        );
        assert_eq!(
            label(Change::Wetter, &wet, 300.0, 0.0, Some(0.1)),
            "wetting slower than usual"
        );
        assert_eq!(
            label(Change::Drier, &dry, 300.0, 0.0, Some(0.9)),
            "drying faster than usual"
        );
        assert_eq!(
            label(Change::Drier, &dry, 300.0, 0.0, Some(0.1)),
            "drying slower than usual"
        );
        assert_eq!(label(Change::Drier, &dry, 300.0, 0.0, None), "drying");
    }
}
