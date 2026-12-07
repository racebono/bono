//! The hidden water W behind LMU's wetness steps:
//! `dW/dt = c·r^p − b·(T/35)·(1 − e^(−max(T − Td, 0)/D))·W`, with the steps as thresholds on W.

use super::{RainParams, STEPS, WaterParams, rain::level_of};

/// Track temperature (°C) floor for drying: a track near or below 0 °C still dries, slowly.
/// Tracks below 15 °C have never been measured.
const MIN_TRACK_C: f64 = 0.5;
/// Floor on the drying factor `(T/35)·(1 − e^(−max(T − Td, 0)/D))`, as in the reference fit
/// (`r24_loo.py`), so a track at or below the dew point still dries, slowly
const MIN_DRYING_FACTOR: f64 = 0.002;

/// Dew point (°C) of air at `air_c` and relative `humidity` (0–1), by the Magnus formula
pub fn dew_point_c(air_c: f64, humidity: f64) -> f64 {
    const A: f64 = 17.62;
    const B: f64 = 243.12;
    // At 0% humidity the formula has no dew point; 1% is far below any real air
    let g = humidity.clamp(0.01, 1.0).ln() + A * air_c / (B + air_c);
    B * g / (A - g)
}

/// The drying rate per second that multiplies W on a track at `track_c` under a dew point of
/// `dew_c`. Always ≥ 0 and finite.
pub fn drying_rate(w: &WaterParams, track_c: f64, dew_c: f64) -> f64 {
    // `f64::max` returns the other argument when one is NaN, so a NaN input can't reach the result
    let t = track_c.max(MIN_TRACK_C);
    let near_dew = 1.0 - (-(t - dew_c).max(0.0) / w.dew_d).exp();
    w.b * (t / 35.0 * near_dew).max(MIN_DRYING_FACTOR)
}

/// W after `dt` seconds at a constant `raining` and `drying` rate, starting from `water`
pub fn water_after(w: &WaterParams, water: f64, raining: f64, drying: f64, dt: f64) -> f64 {
    let inflow = w.c * raining.max(0.0).powf(w.p);
    // W = W0·e^(−k·dt) + inflow·(1 − e^(−k·dt))/k, which tends to inflow·dt as k → 0
    let fill = if drying > 0.0 {
        -(-drying * dt).exp_m1() / drying
    } else {
        dt
    };
    water * (-drying * dt).exp() + inflow * fill
}

/// The wetness step (index into [`STEPS`](super::STEPS)) at `water`, coming from `step`: up while W
/// reaches the next rising threshold, down while it's under the falling one below.
pub fn step_after(w: &WaterParams, step: u8, water: f64) -> u8 {
    let mut step = usize::from(step.min(5));
    while step < 5 && water >= w.up[step] {
        step += 1;
    }
    while step > 0 && water < w.down[step - 1] {
        step -= 1;
    }
    step as u8
}

/// The track's wetness (0 to 1, on [`STEPS`]' scale) at `water` in wetness `step`: as W rises
/// from the threshold that brought the step (0 for step 0) to the one that ends it, from the
/// step's own value to the next one's, so it rises smoothly as the track wets and meets the next
/// step's value as LMU reports it. Below that threshold (drying, the step held by the hysteresis)
/// it stays at the step's own value; the wettest step is always its own.
pub fn wetness(w: &WaterParams, step: u8, water: f64) -> f64 {
    let step = usize::from(step.min(5));
    if step == 5 {
        return STEPS[5];
    }
    let from = if step == 0 { 0.0 } else { w.up[step - 1] };
    let span = w.up[step] - from;
    // `max`/`min` rather than `clamp`, which passes a NaN on: a NaN W reads as the step's own
    let share = if span > 0.0 {
        ((water - from) / span).max(0.0).min(1.0)
    } else {
        0.0
    };
    STEPS[step] + share * (STEPS[step + 1] - STEPS[step])
}

/// W at the start of a session: the "wet at start" setting scaled, or the load-in-rain amount
/// when the session loads in rain without one, else 0.
pub fn starting_water(w: &WaterParams, wet_start: Option<f64>, raining_at_load: bool) -> f64 {
    match wet_start {
        Some(wet) if wet > 0.0 => w.wet_start_scale * wet,
        _ if raining_at_load => w.load_rain_water,
        _ => 0.0,
    }
}

/// The live estimate of the water on the track, following the session as LMU reports it
#[derive(Clone, Debug, PartialEq)]
pub struct Tracker {
    pub water: f64,
    /// The wetness step LMU reports
    pub step: u8,
    /// Session time of the estimate
    pub t: f64,
}

impl Tracker {
    pub fn start(
        w: &WaterParams,
        t: f64,
        reported_step: u8,
        wet_start: Option<f64>,
        raining_at_load: bool,
    ) -> Self {
        let mut tracker = Tracker {
            water: starting_water(w, wet_start, raining_at_load),
            step: reported_step.min(5),
            t,
        };
        tracker.clamp(w);
        tracker
    }

    /// Advances to `t`. `raining` is the API's value, or the plugin level's typical raining when
    /// the API didn't answer. Pins W at a threshold when the reported step changes, and clamps W
    /// into the reported step's band. A `t` before `self.t − 1.0` restarts from `reported_step`.
    pub fn advance(
        &mut self,
        w: &WaterParams,
        t: f64,
        raining: f64,
        track_c: f64,
        dew_c: f64,
        reported_step: u8,
    ) {
        let reported_step = reported_step.min(5);
        if t < self.t - 1.0 {
            // The clock went back (a rewind or a replay): carry on from the step LMU reports, at
            // the lower edge of its band (set by `clamp` below), as W from before says nothing
            self.t = t;
            self.step = reported_step;
            self.water = 0.0;
        } else if t > self.t {
            // While the clock stands still (paused, or the same row again), W holds
            let drying = drying_rate(w, track_c, dew_c);
            self.water = water_after(w, self.water, raining, drying, t - self.t);
            self.t = t;
        }
        // A reported change pins W at the threshold just crossed
        if reported_step > self.step {
            self.water = w.up[usize::from(reported_step) - 1];
        } else if reported_step < self.step {
            self.water = w.down[usize::from(reported_step)];
        }
        self.step = reported_step;
        self.clamp(w);
    }

    /// Keeps W inside the band of the step LMU reports: from the falling threshold below it up to
    /// just under the rising one above it
    fn clamp(&mut self, w: &WaterParams) {
        let step = usize::from(self.step);
        let low = if step > 0 { w.down[step - 1] } else { 0.0 };
        let high = if step < 5 {
            w.up[step].next_down()
        } else {
            f64::INFINITY
        };
        // `max`/`min` rather than `clamp`, which panics on odd fitted thresholds or a NaN
        self.water = self.water.max(low).min(high);
    }
}

/// The rain input for the tracker: the API's continuous `raining` when it answered, else the
/// typical `raining` at the plugin's rain `level`, else 0
pub fn raining_or_level(rain: &RainParams, raining: Option<f64>, level: Option<f64>) -> f64 {
    match (raining, level) {
        (Some(raining), _) if raining.is_finite() => raining,
        (_, Some(level)) => rain.level_raining[usize::from(level_of(level))],
        _ => 0.0,
    }
}

#[cfg(test)]
mod tracker_tests {
    use super::*;
    use crate::engineer::weather::test_model;

    const FAR: f64 = -100.0;

    #[test]
    fn pins_at_the_crossed_threshold() {
        let w = test_model::water();
        let mut tracker = Tracker::start(&w, 0.0, 1, None, false);
        tracker.advance(&w, 10.0, 0.15, 30.0, FAR, 2);
        assert_eq!(tracker.water, w.up[1]);
        assert_eq!(tracker.step, 2);

        let mut tracker = Tracker::start(&w, 0.0, 3, Some(30.0), false);
        tracker.advance(&w, 10.0, 0.0, 30.0, FAR, 2);
        assert_eq!(tracker.water, w.down[2]);
        assert_eq!(tracker.step, 2);
    }

    #[test]
    fn clamps_into_the_reported_band() {
        let w = test_model::water();
        let mut tracker = Tracker::start(&w, 0.0, 2, None, false);
        tracker.water = 2.0 * w.up[3];
        tracker.advance(&w, 2.0, 0.0, 30.0, FAR, 2);
        assert!(tracker.water < w.up[2]);
        assert!(tracker.water > 0.999 * w.up[2]);
        assert_eq!(step_after(&w, 2, tracker.water), 2);

        // A dry step the model would leave too early is held at its lower edge
        tracker.water = 0.0;
        tracker.advance(&w, 4.0, 0.0, 30.0, FAR, 2);
        assert_eq!(tracker.water, w.down[1]);
    }

    #[test]
    fn starts_in_the_reported_band() {
        let w = test_model::water();
        // Loads in rain: the load water, already in step 0's band
        let tracker = Tracker::start(&w, 0.0, 0, None, true);
        assert_eq!(tracker.water, w.load_rain_water);
        // A wet start whose water lands outside the reported step is clamped into it
        let tracker = Tracker::start(&w, 0.0, 1, Some(100.0), false);
        assert!(tracker.water < w.up[1] && tracker.water >= w.down[0]);
    }

    #[test]
    fn follows_the_water_equation_between_changes() {
        let w = test_model::water();
        let mut tracker = Tracker::start(&w, 0.0, 3, Some(25.0), false);
        let start = tracker.water;
        tracker.advance(&w, 60.0, 0.0, 35.0, FAR, 3);
        let k = drying_rate(&w, 35.0, FAR);
        assert!((tracker.water - water_after(&w, start, 0.0, k, 60.0)).abs() < 1e-12);
        assert_eq!(tracker.t, 60.0);
    }

    #[test]
    fn holds_while_the_clock_stands_still() {
        let w = test_model::water();
        let mut tracker = Tracker::start(&w, 100.0, 3, Some(25.0), false);
        let before = tracker.clone();
        tracker.advance(&w, 100.0, 0.5, 35.0, FAR, 3);
        assert_eq!(tracker, before);
        // A small step back (jitter) neither integrates nor moves the clock back
        tracker.advance(&w, 99.5, 0.5, 35.0, FAR, 3);
        assert_eq!(tracker, before);
    }

    #[test]
    fn restarts_when_the_clock_goes_back() {
        let w = test_model::water();
        let mut tracker = Tracker::start(&w, 0.0, 0, None, false);
        tracker.advance(&w, 600.0, 0.3, 35.0, FAR, 0);
        tracker.advance(&w, 610.0, 0.3, 35.0, FAR, 4);
        assert_eq!(tracker.step, 4);
        tracker.advance(&w, 600.0, 0.3, 35.0, FAR, 1);
        assert_eq!(tracker.t, 600.0);
        assert_eq!(tracker.step, 1);
        assert_eq!(tracker.water, w.down[0]);
    }

    #[test]
    fn falls_back_to_the_level_when_the_api_is_silent() {
        let rain = test_model::rain();
        assert_eq!(raining_or_level(&rain, Some(0.12), Some(0.15)), 0.12);
        assert_eq!(
            raining_or_level(&rain, None, Some(0.15)),
            rain.level_raining[2]
        );
        assert_eq!(raining_or_level(&rain, None, None), 0.0);
        assert_eq!(
            raining_or_level(&rain, Some(f64::NAN), Some(1.0)),
            rain.level_raining[5]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::test_model::water as params;

    #[test]
    fn dew_point_matches_magnus() {
        assert!((dew_point_c(40.0, 0.55) - 29.2).abs() < 0.2);
    }

    #[test]
    fn drying_scales_with_track_c() {
        let w = params();
        let far = -100.0;
        let r35 = drying_rate(&w, 35.0, far);
        let r175 = drying_rate(&w, 17.5, far);
        assert!((r175 / r35 - 0.5).abs() < 1e-9);
    }

    #[test]
    fn drying_slows_near_dew_point_and_stays_finite() {
        let w = params();
        assert!(drying_rate(&w, 30.0, 29.2) < 0.5 * drying_rate(&w, 30.0, -100.0));
        for (t, td) in [
            (10.0, 15.0),
            (0.0, -5.0),
            (-5.0, -10.0),
            (20.0, 20.0),
            (f64::NAN, 10.0),
            (10.0, f64::NAN),
        ] {
            let r = drying_rate(&w, t, td);
            assert!(r.is_finite() && r >= 0.0, "{t} over {td}: {r}");
        }
        // A track at or below the dew point, or at 0 °C, still dries, slowly
        assert!(drying_rate(&w, 10.0, 15.0) > 0.0);
        assert!(drying_rate(&w, 0.0, -5.0) > 0.0);
        let zero_d = WaterParams {
            dew_d: 0.0,
            ..params()
        };
        let r = drying_rate(&zero_d, 20.0, 20.0);
        assert!(r.is_finite() && r >= 0.0);
    }

    #[test]
    fn water_relaxes_to_equilibrium() {
        let w = params();
        let k = drying_rate(&w, 35.0, -100.0);
        let eq = w.c * 0.15f64.powf(w.p) / k;
        assert!((water_after(&w, 0.0, 0.15, k, 1e6) - eq).abs() < 1e-6);
        assert!((water_after(&w, 2.0, 0.0, k, 296.0) - 2.0 * (-k * 296.0).exp()).abs() < 1e-9);
        // No drying: W only fills
        assert!(
            (water_after(&w, 1.0, 0.15, 0.0, 10.0) - (1.0 + 10.0 * w.c * 0.15f64.powf(w.p))).abs()
                < 1e-12
        );
    }

    #[test]
    fn steps_have_hysteresis() {
        let w = params(); // up = [1, 1.87, 3.34, 6.84, 13.06], down = [0.01, 0.31, 1.62, 6.84, 13.06]
        assert_eq!(step_after(&w, 0, 1.0), 1); // reaches up[0]
        assert_eq!(step_after(&w, 2, 1.7), 2); // under up[2], above down[1]: stays
        assert_eq!(step_after(&w, 2, 0.2), 1); // under down[1]: drops one step
        assert_eq!(step_after(&w, 1, 0.005), 0); // under down[0]
        assert_eq!(step_after(&w, 0, 20.0), 5);
        assert_eq!(step_after(&w, 5, 0.0), 0);
    }

    #[test]
    fn wetness_rises_smoothly_through_a_step_and_holds_while_drying() {
        let w = params(); // up = [1, 1.87, 3.34, 6.84, 13.06], down = [0.01, 0.31, 1.62, 6.84, 13.06]
        let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
        // Step 0: from dry to step 1's value as W reaches up[0]
        assert_eq!(wetness(&w, 0, 0.0), 0.0);
        assert!(close(wetness(&w, 0, 0.5), 0.025));
        // Step 1 halfway from up[0] to up[1]: halfway from 5% to 12.5%
        assert!(close(wetness(&w, 1, 1.435), 0.0875));
        // Rising: each step-up meets the next step's value from both sides
        for k in 0..4u8 {
            let at = w.up[usize::from(k)];
            assert!(close(wetness(&w, k, at), wetness(&w, k + 1, at)), "step {k}");
            assert!(close(wetness(&w, k + 1, at), STEPS[usize::from(k) + 1]));
        }
        // Drying below the threshold that brought the step: the step's own value
        assert_eq!(wetness(&w, 2, w.down[1]), STEPS[2]);
        // The wettest step, and odd inputs
        assert_eq!(wetness(&w, 5, 0.0), STEPS[5]);
        assert_eq!(wetness(&w, 9, 100.0), STEPS[5]);
        assert_eq!(wetness(&w, 1, f64::NAN), STEPS[1]);
        assert_eq!(wetness(&w, 3, 1e9), STEPS[4]);
    }

    #[test]
    fn starting_water_from_the_setting_or_rain_at_load() {
        let w = params();
        assert_eq!(
            starting_water(&w, Some(73.0), true),
            73.0 * w.wet_start_scale
        );
        assert_eq!(starting_water(&w, None, true), w.load_rain_water);
        assert_eq!(starting_water(&w, Some(0.0), true), w.load_rain_water);
        assert_eq!(starting_water(&w, None, false), 0.0);
    }
}
