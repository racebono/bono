//! The hidden water W behind LMU's wetness steps:
//! `dW/dt = c·r^p − b·(T/35)·(1 − e^(−max(T − Td, 0)/D))·W`, with the steps as thresholds on W.

use super::WaterParams;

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

/// W at the start of a session: the "wet at start" setting scaled, or the load-in-rain amount
/// when the session loads in rain without one, else 0.
pub fn starting_water(w: &WaterParams, wet_start: Option<f64>, raining_at_load: bool) -> f64 {
    match wet_start {
        Some(wet) if wet > 0.0 => w.wet_start_scale * wet,
        _ if raining_at_load => w.load_rain_water,
        _ => 0.0,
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
