//! Rain as steps between the plugin's levels, at rates set by the forecast stretch in force
//! (`rain_model.py`): a continuous-time chain that only ever moves one level at a time.

use super::{Forecast, ForecastPoint, LEVELS, RainParams};
use rand::RngExt;

/// The log of the rate a blocked move gets (rain rising at or above the sky's level), so a wrong
/// sky level makes a move unlikely rather than impossible
pub(super) const BLOCKED: f64 = -12.0;

/// The nearest of the plugin's rain [`LEVELS`], as an index
pub fn level_of(rain: f64) -> u8 {
    let mut nearest = 0;
    for (i, level) in LEVELS.iter().enumerate() {
        if (rain - level).abs() < (rain - LEVELS[nearest]).abs() {
            nearest = i;
        }
    }
    nearest as u8
}

/// How far ahead of the forecast rain comes: `min(lead_fraction × length, lead_cap_s)`
pub fn lead_s(r: &RainParams, length_s: f64) -> f64 {
    (r.lead_fraction * length_s).min(r.lead_cap_s)
}

/// The forecast point whose stretch contains `t`: each point covers the session around it, split
/// halfway to the next point. `None` when there are no points.
pub fn stretch(f: &Forecast, t: f64) -> Option<&ForecastPoint> {
    stretch_led(f, 0.0, t)
}

/// The forecast point in force at `max(t, 0) + lead`. Counted on the same boundaries that
/// `next_boundary` returns, so at a boundary it's always the new stretch, whatever the rounding.
pub(super) fn stretch_led(f: &Forecast, lead: f64, t: f64) -> Option<&ForecastPoint> {
    // Before the session's clock starts, the first stretch is in force
    let t = t.max(0.0);
    let i = boundaries(f, lead).take_while(|&boundary| boundary <= t).count();
    f.points.get(i)
}

/// The session times at which the stretch in force at `t + lead` changes, in order
fn boundaries(f: &Forecast, lead: f64) -> impl Iterator<Item = f64> + '_ {
    f.points
        .windows(2)
        .map(move |pair| (pair[0].fraction + pair[1].fraction) / 2.0 * f.length_s - lead)
}

/// The next time after `t` at which the stretch in force at `max(t, 0) + lead` changes, or
/// infinity
pub(super) fn next_boundary(f: &Forecast, lead: f64, t: f64) -> f64 {
    if t < 0.0 {
        return 0.0;
    }
    boundaries(f, lead)
        .find(|&boundary| boundary > t)
        .unwrap_or(f64::INFINITY)
}

/// The rain level the sky of a forecast point implies
pub fn sky_level(r: &RainParams, sky: i64) -> u8 {
    r.sky_level[sky.clamp(0, 10) as usize]
}

/// The two possible next levels from `level` and their rates per second: up first, then down.
/// A move that can't happen (down from dry, up from the top) has rate 0. Without a forecast
/// point: when dry, rain starts at the chance-0 baseline; once raining, the sky ceiling is
/// unknown rather than clear, so rain may still intensify or ease at neutral chance (0.5).
pub fn rates(r: &RainParams, level: u8, point: Option<&ForecastPoint>) -> [(u8, f64); 2] {
    let level = level.min(5);
    let (chance, sky) = match point {
        Some(p) => (p.rain_chance, sky_level(r, p.sky)),
        None if level == 0 => (0.0, 0),
        None => (0.5, 5),
    };
    let up = match level {
        0 => r.on.rate(chance),
        5 => 0.0,
        _ if level < sky => r.up.rate(chance),
        _ => BLOCKED.exp(),
    };
    let down = match level {
        0 => 0.0,
        1 => r.off.rate(chance),
        _ if level > sky => r.back.rate(chance),
        _ => r.down.rate(chance),
    };
    [((level + 1).min(5), up), (level.saturating_sub(1), down)]
}

/// The first rain move after `t` and before `until`, if any: its time and the new level. The
/// rates come from the stretch in force at `t + lead`, re-read at each stretch boundary.
pub fn next_move(
    r: &RainParams,
    f: &Forecast,
    level: u8,
    t: f64,
    until: f64,
    rate_mult: f64,
    rng: &mut impl rand::Rng,
) -> Option<(f64, u8)> {
    let lead = lead_s(r, f.length_s);
    let mut t = t;
    while t < until {
        let [(up_to, up), (down_to, down)] = rates(r, level, stretch_led(f, lead, t));
        let total = (up + down) * rate_mult;
        let stretch_end = next_boundary(f, lead, t).min(until);
        if total > 0.0 {
            // An exponential wait; past the stretch's end the rates change, and since the wait
            // is memoryless the draw simply starts again there
            let wait = -(1.0 - rng.random::<f64>()).ln() / total;
            if t + wait < stretch_end {
                let to = if rng.random::<f64>() * (up + down) < up {
                    up_to
                } else {
                    down_to
                };
                return Some((t + wait, to));
            }
        }
        t = stretch_end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::test_model::{flat_forecast, rain};
    use rand::{SeedableRng, rngs::StdRng};

    /// The rain level after `dt` seconds from `level` at `t`, every rate multiplied by `rate_mult`
    fn advance_rain(
        r: &RainParams,
        f: &Forecast,
        level: u8,
        t: f64,
        dt: f64,
        rate_mult: f64,
        rng: &mut impl rand::Rng,
    ) -> u8 {
        let (mut level, mut t, end) = (level, t, t + dt);
        while let Some((at, to)) = next_move(r, f, level, t, end, rate_mult, rng) {
            (level, t) = (to, at);
        }
        level
    }

    #[test]
    fn at_a_boundary_the_new_stretch_is_in_force() {
        // A length whose boundaries don't round back to the points' halfway fractions
        let mut f = flat_forecast(0.0, 6, 1700.1);
        for point in &mut f.points[2..] {
            point.rain_chance = 0.8;
        }
        let lead = lead_s(&rain(), f.length_s);
        // 127.5075 s: the 0.5 point's stretch begins, led by 510.03 s
        let boundary = next_boundary(&f, lead, 0.0);
        assert_eq!(stretch_led(&f, lead, boundary).unwrap().rain_chance, 0.8);
        assert_eq!(stretch_led(&f, lead, boundary.next_down()).unwrap().rain_chance, 0.0);
    }

    #[test]
    fn level_of_is_the_nearest_level() {
        assert_eq!(level_of(0.0), 0);
        assert_eq!(level_of(0.05), 1);
        assert_eq!(level_of(0.149), 2);
        assert_eq!(level_of(1.0), 5);
        assert_eq!(level_of(1.4), 5);
        assert_eq!(level_of(-0.1), 0);
        assert_eq!(level_of(f64::NAN), 0);
    }

    #[test]
    fn lead_is_capped() {
        let r = rain();
        assert!((lead_s(&r, 900.0) - 270.0).abs() < 1e-9);
        assert_eq!(lead_s(&r, 10_800.0), 1500.0);
    }

    #[test]
    fn stretches_split_halfway() {
        let mut f = flat_forecast(0.0, 0, 1000.0);
        for (i, point) in f.points.iter_mut().enumerate() {
            point.sky = i as i64;
        }
        assert_eq!(stretch(&f, 120.0).unwrap().sky, 0);
        assert_eq!(stretch(&f, 130.0).unwrap().sky, 1);
        assert_eq!(stretch(&f, 625.0).unwrap().sky, 3);
        assert_eq!(stretch(&f, 990.0).unwrap().sky, 4);
        assert_eq!(stretch(&f, 5000.0).unwrap().sky, 4);
        assert_eq!(stretch(&f, -50.0).unwrap().sky, 0);
        f.points.clear();
        assert!(stretch(&f, 120.0).is_none());
    }

    #[test]
    fn blocked_moves_use_the_floor() {
        let r = rain();
        let f = flat_forecast(0.5, 6, 1000.0); // light rain: level 2
        let [(up_to, up), (down_to, down)] = rates(&r, 2, f.points.first());
        assert_eq!((up_to, down_to), (3, 1));
        assert_eq!(up, (-12.0f64).exp());
        assert_eq!(down, r.down.rate(0.5));
        // Below the sky's level rain may rise; above it, it falls back
        assert_eq!(rates(&r, 1, f.points.first())[0].1, r.up.rate(0.5));
        assert_eq!(rates(&r, 4, f.points.first())[1].1, r.back.rate(0.5));
        // Dry with no point uses the chance-0 baseline; once raining with no point, the sky
        // ceiling is unknown so escalation isn't blocked and rates use neutral chance (0.5)
        assert_eq!(rates(&r, 0, None), [(1, r.on.rate(0.0)), (0, 0.0)]);
        assert_eq!(rates(&r, 1, None), [(2, r.up.rate(0.5)), (0, r.off.rate(0.5))]);
        assert_eq!(rates(&r, 2, None), [(3, r.up.rate(0.5)), (1, r.down.rate(0.5))]);
        assert_eq!(rates(&r, 5, None)[0], (5, 0.0));
    }

    #[test]
    fn moves_one_level_at_a_time() {
        let r = rain();
        for sky in 0..=10 {
            let f = flat_forecast(0.5, sky, 1000.0);
            for level in 0..=5u8 {
                for (to, rate) in rates(&r, level, f.points.first()) {
                    assert!(rate == 0.0 || to.abs_diff(level) == 1, "{level} -> {to}");
                }
            }
        }

        let f = flat_forecast(0.5, 8, 3600.0);
        let mut rng = StdRng::seed_from_u64(6);
        let (mut level, mut moves) = (0, 0);
        for i in 0..10_000 {
            let next = advance_rain(&r, &f, level, i as f64, 1.0, 1.0, &mut rng);
            assert!(next.abs_diff(level) <= 1 && next <= 5, "{level} -> {next}");
            moves += usize::from(next != level);
            level = next;
        }
        assert!(moves > 10, "only {moves} moves");
    }

    #[test]
    fn wetter_forecast_starts_rain_sooner() {
        let r = rain();
        let mut rng = StdRng::seed_from_u64(7);
        let mean_wait = |chance: f64, rng: &mut StdRng| {
            let f = flat_forecast(chance, 8, 7200.0);
            let total: f64 = (0..2000)
                .map(|_| next_move(&r, &f, 0, 0.0, 7200.0, 1.0, rng).map_or(7200.0, |(t, _)| t))
                .sum();
            total / 2000.0
        };
        let wet = mean_wait(0.9, &mut rng);
        let dry = mean_wait(0.1, &mut rng);
        assert!(wet < dry, "{wet} s under 90% vs {dry} s under 10%");
        // The on rate under 90% is exp(-9.43 + 5.69 × 0.9) per second: a mean wait of ~74 s
        assert!((wet - 74.0).abs() < 10.0, "{wet}");
    }

    #[test]
    fn rate_multiplier_scales_every_move() {
        let r = rain();
        let f = flat_forecast(0.5, 8, 7200.0);
        let mut rng = StdRng::seed_from_u64(8);
        assert_eq!(next_move(&r, &f, 2, 0.0, 7200.0, 0.0, &mut rng), None);
        assert_eq!(advance_rain(&r, &f, 3, 0.0, 7200.0, 0.0, &mut rng), 3);
    }
}
