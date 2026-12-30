//! Per-lap lift-and-coast (LiCo) physics model, hybrid/engine map capability gate, and
//! lightweight empirical short-shifting model.
//!
//! Runs directly on the derived thread's in-memory lap `Sample` buffer (< 1 ms/lap, zero extra
//! SQLite reads) across LMU, iRacing, and RaceRoom.

use super::{Sample, insert, integer, real, text_or_null};
use rusqlite::{Connection, types::Value};
use std::collections::BTreeMap;

/// Universal straight-line coasting deceleration prior: `a_coast(v) = c0 + c2 * v^2`.
pub(crate) const PRIOR_C0: f64 = 1.2;
pub(crate) const PRIOR_C2: f64 = 3.5e-4;
/// Minimum straight-line coasting sample pairs before shrinking `(c0, c2)` away from prior.
pub(crate) const MIN_STRAIGHT_COAST_SAMPLES: usize = 20;

const STRAIGHT_STEER_MAX: f64 = 0.05;
const COAST_PEDAL_MAX: f64 = 0.02;
const MIN_COAST_SPEED_MPS: f64 = 15.0;
const MIN_DT_S: f64 = 0.005;
const MAX_DT_S: f64 = 0.25;
const MIN_COAST_DECEL: f64 = 0.2;
const MAX_COAST_DECEL: f64 = 12.0;
const MAX_LIFT_M: f64 = 250.0;
const LIFT_STEP_M: f64 = 25.0;
const INTEGRATE_DX_M: f64 = 2.0;
const MAX_MARGINAL_COST_S_PER_PCT: f64 = 0.5;
const MAX_PROFILE_SAVE_PCT: f64 = 20.0;
const RPM_BIN_WIDTH: u32 = 250;
const MIN_BIN_TIME_S: f64 = 0.5;
const SHORT_SHIFT_DROP_RPM: f64 = 400.0;
const SHORT_SHIFT_MIN_COUNT: usize = 3;
const SHORT_SHIFT_HEAVY_SAVE_PCT: f64 = 4.5;
const SHORT_SHIFT_RATE_DROP_FRAC: f64 = 0.05;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BrakingZone {
    pub turn_index: usize,
    pub name: String,
    pub start_m: f64,
    pub apex_m: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CoastModel {
    c0: f64,
    c2: f64,
    samples: usize,
    sum_1: f64,
    sum_x: f64,
    sum_xx: f64,
    sum_y: f64,
    sum_xy: f64,
}

impl Default for CoastModel {
    fn default() -> Self {
        Self::new()
    }
}

impl CoastModel {
    pub fn new() -> Self {
        Self {
            c0: PRIOR_C0,
            c2: PRIOR_C2,
            samples: 0,
            sum_1: 0.0,
            sum_x: 0.0,
            sum_xx: 0.0,
            sum_y: 0.0,
            sum_xy: 0.0,
        }
    }

    pub fn c0(&self) -> f64 {
        self.c0
    }

    pub fn c2(&self) -> f64 {
        self.c2
    }

    pub fn straight_samples(&self) -> usize {
        self.samples
    }

    pub fn decel(&self, speed_mps: f64) -> f64 {
        self.c0 + self.c2 * speed_mps * speed_mps
    }

    /// Updates the quadratic straight-line coasting model strictly from straight-line off-throttle
    /// samples (`throttle < 0.02`, `brake < 0.02`, `speed > 15 m/s`, outside corners and
    /// `|steering| < 0.05`). Keeps the universal prior until `>= 20` straight samples accumulate.
    pub(super) fn update_straight_samples(&mut self, samples: &[Sample], corners: &[(f64, f64)]) {
        for pair in samples.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if !is_straight_coast_sample(a, corners) || !is_straight_coast_sample(b, corners) {
                continue;
            }
            let (Some(ta), Some(tb), Some(va), Some(vb)) =
                (a.session_time, b.session_time, a.speed, b.speed)
            else {
                continue;
            };
            let dt = tb - ta;
            if !dt.is_finite() || !(MIN_DT_S..=MAX_DT_S).contains(&dt) {
                continue;
            }
            let decel = (va - vb) / dt;
            if !decel.is_finite() || !(MIN_COAST_DECEL..=MAX_COAST_DECEL).contains(&decel) {
                continue;
            }
            let v_mid = 0.5 * (va + vb);
            let x = v_mid * v_mid;
            self.samples += 1;
            self.sum_1 += 1.0;
            self.sum_x += x;
            self.sum_xx += x * x;
            self.sum_y += decel;
            self.sum_xy += x * decel;
        }
        if self.samples < MIN_STRAIGHT_COAST_SAMPLES {
            return;
        }
        // Bayesian ridge shrinkage toward universal prior `(PRIOR_C0, PRIOR_C2)` so even
        // single-speed coast observations shrink smoothly without collinearity blowup.
        const LAMBDA0: f64 = 25.0;
        const V_REF2: f64 = 70.0 * 70.0;
        const LAMBDA2: f64 = 25.0 * V_REF2 * V_REF2;

        let a00 = self.sum_1 + LAMBDA0;
        let a01 = self.sum_x;
        let a11 = self.sum_xx + LAMBDA2;
        let b0 = self.sum_y + LAMBDA0 * PRIOR_C0;
        let b1 = self.sum_xy + LAMBDA2 * PRIOR_C2;
        let det = a00 * a11 - a01 * a01;
        if det.is_finite() && det > 1e-12 {
            let c0 = (a11 * b0 - a01 * b1) / det;
            let c2 = (a00 * b1 - a01 * b0) / det;
            if c0.is_finite() && c2.is_finite() {
                self.c0 = c0.clamp(0.3, 4.0);
                self.c2 = c2.clamp(5e-5, 1.5e-3);
            }
        }
    }
}

fn in_any_corner(d: f64, corners: &[(f64, f64)]) -> bool {
    corners.iter().any(|&(start, end)| {
        if start <= end {
            d >= start && d <= end
        } else {
            d >= start || d <= end
        }
    })
}

fn is_straight_coast_sample(s: &Sample, corners: &[(f64, f64)]) -> bool {
    if s.in_pit {
        return false;
    }
    let Some(v) = s.speed.filter(|v| v.is_finite() && *v > MIN_COAST_SPEED_MPS) else {
        return false;
    };
    let _ = v;
    let Some(thr) = s.throttle.filter(|t| t.is_finite()) else {
        return false;
    };
    let Some(brk) = s.brake.filter(|b| b.is_finite()) else {
        return false;
    };
    if thr >= COAST_PEDAL_MAX || brk >= COAST_PEDAL_MAX {
        return false;
    }
    if let Some(steer) = s.steering.filter(|st| st.is_finite())
        && steer.abs() >= STRAIGHT_STEER_MAX
    {
        return false;
    }
    if let Some(d) = s.lap_distance.filter(|d| d.is_finite())
        && in_any_corner(d, corners)
    {
        return false;
    }
    true
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LiftStep {
    pub lift_m: f64,
    pub save_pct: f64,
    pub dt_ideal_s: f64,
    pub dt_fixed_s: f64,
}

impl LiftStep {
    fn cost_for_ranking(&self) -> f64 {
        self.dt_ideal_s
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RankedZone {
    pub turn_index: usize,
    pub name: String,
    pub brake_start_m: f64,
    pub max_lift_m: f64,
    pub max_save_pct: f64,
    pub best_cost_s_per_pct: f64,
    pub steps: Vec<LiftStep>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CurvePoint {
    pub save_pct: f64,
    pub dt_ideal_s: f64,
    pub dt_fixed_s: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ZoneCue {
    pub turn_index: usize,
    pub name: String,
    pub lift_m: f64,
    pub save_pct: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FuelSaveProfile {
    pub curve: Vec<CurvePoint>,
    pub s_max: f64,
    pub ranked_zones: Vec<RankedZone>,
    pub uses_energy: bool,
    pub lap_burn: f64,
    pub wot_burn_rate: f64,
}

#[derive(Clone, Copy)]
struct TracePoint {
    d: f64,
    t: f64,
    v: f64,
    throttle: f64,
    brake: f64,
    resource: Option<f64>,
}

fn resource_of(s: &Sample, uses_energy: bool) -> Option<f64> {
    if uses_energy {
        s.energy
            .filter(|e| e.is_finite() && *e >= 0.0 && *e <= 1.0)
            .map(|e| e * 100.0)
    } else {
        s.fuel.filter(|f| f.is_finite() && *f >= 0.0)
    }
}

fn interp_trace(pts: &[TracePoint], x: f64) -> Option<(f64, f64)> {
    if pts.is_empty() || x < pts.first()?.d - 1e-6 || x > pts.last()?.d + 1e-6 {
        return None;
    }
    let idx = pts.partition_point(|p| p.d < x);
    if idx == 0 {
        return Some((pts[0].t, pts[0].v));
    }
    if idx >= pts.len() {
        let last = pts.last()?;
        return Some((last.t, last.v));
    }
    let a = pts[idx - 1];
    let b = pts[idx];
    let span = b.d - a.d;
    let frac = if span > 1e-9 {
        ((x - a.d) / span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some((a.t + frac * (b.t - a.t), a.v + frac * (b.v - a.v)))
}

fn convex_zone_steps(raw: Vec<LiftStep>) -> Vec<LiftStep> {
    // Keep strictly increasing save_pct points on the lower convex hull starting from origin (0, 0).
    let mut hull: Vec<LiftStep> = Vec::new();
    for step in raw {
        if step.save_pct <= 1e-4 || step.dt_ideal_s <= 0.0 || step.dt_fixed_s <= 0.0 {
            continue;
        }
        if hull.last().is_some_and(|prev| step.save_pct <= prev.save_pct + 1e-4) {
            continue;
        }
        while hull.len() >= 2 {
            let p1 = &hull[hull.len() - 2];
            let p2 = &hull[hull.len() - 1];
            let slope_prev =
                (p2.cost_for_ranking() - p1.cost_for_ranking()) / (p2.save_pct - p1.save_pct);
            let slope_next =
                (step.cost_for_ranking() - p2.cost_for_ranking()) / (step.save_pct - p2.save_pct);
            if slope_next <= slope_prev + 1e-9 {
                hull.pop();
            } else {
                break;
            }
        }
        if hull.len() == 1 {
            let p = &hull[0];
            let slope_prev = p.cost_for_ranking() / p.save_pct;
            let slope_next =
                (step.cost_for_ranking() - p.cost_for_ranking()) / (step.save_pct - p.save_pct);
            if slope_next <= slope_prev + 1e-9 {
                hull.pop();
            }
        }
        hull.push(step);
    }
    hull
}

/// Builds the cleaned monotonic lap trace used by both `FuelSaveProfile::from_lap_with_bounds`
/// and zone-independent WOT burn rate estimation.
fn build_trace_points(
    samples: &[Sample],
    uses_energy: bool,
    start: Option<f64>,
    track_length: Option<f64>,
) -> Vec<TracePoint> {
    let length = track_length.filter(|l| l.is_finite() && *l > 100.0);
    let crossing = length.and_then(|len| super::line_crossing_after_start(samples, start, len));
    let mut pts: Vec<TracePoint> = Vec::with_capacity(samples.len());
    let mut top = 0.0_f64;
    let mut last_d = -1.0_f64;
    for s in samples {
        if s.in_pit {
            continue;
        }
        let (Some(raw_d), Some(t), Some(v), Some(throttle), Some(brake)) = (
            s.lap_distance.filter(|v| v.is_finite() && *v >= 0.0),
            s.session_time.filter(|v| v.is_finite()),
            s.speed.filter(|v| v.is_finite() && *v >= 0.0),
            s.throttle.filter(|v| v.is_finite()),
            s.brake.filter(|v| v.is_finite()),
        ) else {
            continue;
        };
        if crossing.is_some_and(|c| t < c) {
            continue;
        }
        let d = if let Some(len) = length {
            let d = raw_d.min(len);
            if !super::believable(top, d, len) {
                continue;
            }
            top = top.max(d);
            d
        } else {
            // Without track length, discard short pre-line wrap tails when distance wraps back
            // near the start/finish line.
            if last_d >= 0.0
                && raw_d + 500.0 < last_d
                && (pts.len() < 32
                    || pts
                        .last()
                        .zip(pts.first())
                        .is_some_and(|(b, a)| b.d - a.d < 500.0))
            {
                pts.clear();
                last_d = -1.0;
            }
            raw_d
        };
        if d <= last_d + 1e-3 {
            continue;
        }
        last_d = d;
        pts.push(TracePoint {
            d,
            t,
            v,
            throttle,
            brake,
            resource: resource_of(s, uses_energy),
        });
    }
    pts
}

/// Estimates WOT burn rate (resource units / s) across contiguous WOT runs in `pts`, independent
/// of whether any braking zone had an unlifted approach straight.
fn wot_burn_rate_from_trace(pts: &[TracePoint], lap_burn: f64) -> Option<f64> {
    let mut wot_time = 0.0;
    let mut wot_burn = 0.0;
    let mut run_start: Option<(f64, f64)> = None;
    let mut run_end: Option<(f64, f64)> = None;
    let close_run = |start: &mut Option<(f64, f64)>,
                     end: &mut Option<(f64, f64)>,
                     wt: &mut f64,
                     wb: &mut f64| {
        if let (Some((t0, r0)), Some((t1, r1))) = (*start, *end)
            && t1 > t0
        {
            *wt += t1 - t0;
            if r0 >= r1 {
                *wb += r0 - r1;
            }
        }
        *start = None;
        *end = None;
    };
    for p in pts {
        let is_wot = p.throttle > 0.90 && p.brake < COAST_PEDAL_MAX && p.v > MIN_COAST_SPEED_MPS;
        if is_wot && let Some(res) = p.resource {
            if run_start.is_none() {
                run_start = Some((p.t, res));
            }
            run_end = Some((p.t, res));
        } else {
            close_run(&mut run_start, &mut run_end, &mut wot_time, &mut wot_burn);
        }
    }
    close_run(&mut run_start, &mut run_end, &mut wot_time, &mut wot_burn);

    if wot_time <= 0.5 {
        return None;
    }
    let wot_burn_rate = if wot_burn > 1e-6 {
        wot_burn / wot_time
    } else {
        (0.90 * lap_burn) / wot_time
    };
    (wot_burn_rate.is_finite() && wot_burn_rate > 0.0).then_some(wot_burn_rate)
}

/// Zone-independent WOT burn rate estimation for measuring `observed_coast_save_pct` even on a
/// Lap-1 saving lap where every braking zone was lifted > 120 m before braking.
pub(super) fn estimate_wot_burn_rate(
    samples: &[Sample],
    uses_energy: bool,
    start: Option<f64>,
    track_length: Option<f64>,
) -> Option<f64> {
    let pts = build_trace_points(samples, uses_energy, start, track_length);
    if pts.len() < 16 {
        return None;
    }
    let first_res = pts.iter().find_map(|p| p.resource)?;
    let last_res = pts.iter().rev().find_map(|p| p.resource)?;
    let lap_burn = first_res - last_res;
    if !lap_burn.is_finite() || lap_burn <= 1e-6 {
        return None;
    }
    wot_burn_rate_from_trace(&pts, lap_burn)
}

impl FuelSaveProfile {
    /// Builds the per-lap lift-and-coast counterfactual profile from the in-memory lap trace.
    #[cfg(test)]
    pub(super) fn from_lap(
        samples: &[Sample],
        zones: &[BrakingZone],
        coast: &CoastModel,
        uses_energy: bool,
    ) -> Option<Self> {
        Self::from_lap_with_bounds(samples, zones, coast, uses_energy, None, None)
    }

    /// Builds the per-lap lift-and-coast counterfactual profile from the in-memory lap trace,
    /// using the same S/F line crossing and monotonic distance filtering as `Trace::build` so
    /// stale pre-line wrap-around samples never discard the rest of the lap.
    pub(super) fn from_lap_with_bounds(
        samples: &[Sample],
        zones: &[BrakingZone],
        coast: &CoastModel,
        uses_energy: bool,
        start: Option<f64>,
        track_length: Option<f64>,
    ) -> Option<Self> {
        if zones.is_empty() {
            return None;
        }
        let pts = build_trace_points(samples, uses_energy, start, track_length);
        if pts.len() < 16 {
            return None;
        }
        let first_res = pts.iter().find_map(|p| p.resource)?;
        let last_res = pts.iter().rev().find_map(|p| p.resource)?;
        let lap_burn = first_res - last_res;
        if !lap_burn.is_finite() || lap_burn <= 1e-6 {
            return None;
        }
        let wot_burn_rate = wot_burn_rate_from_trace(&pts, lap_burn)?;

        let mut sorted_zones = zones.to_vec();
        sorted_zones.sort_by(|a, b| a.start_m.total_cmp(&b.start_m));

        let mut ranked_zones = Vec::new();
        for (zi, zone) in sorted_zones.iter().enumerate() {
            if !zone.start_m.is_finite()
                || !zone.apex_m.is_finite()
                || zone.apex_m <= zone.start_m + 10.0
            {
                continue;
            }
            let Some((t_brake_start, v_brake_start)) = interp_trace(&pts, zone.start_m) else {
                continue;
            };
            let Some((t_apex, v_apex)) = interp_trace(&pts, zone.apex_m) else {
                continue;
            };
            let t_brake_orig = t_apex - t_brake_start;
            if t_brake_orig <= 0.2 || v_brake_start <= v_apex + 3.0 {
                continue;
            }

            // Walk backwards from braking start past any brief pedal-transition / light-brake ramp
            // (or existing straight-line LiCo coast) to locate where WOT actually ended, then trace
            // the WOT approach straight while tolerating brief upshift throttle cuts (<= 0.20 s).
            let prev_apex = if zi > 0 {
                sorted_zones[zi - 1].apex_m
            } else {
                0.0
            };
            let start_idx = pts.partition_point(|p| p.d < zone.start_m);
            let mut k = start_idx;
            let mut wot_end = None;
            while k > 0 {
                k -= 1;
                let p = pts[k];
                if p.d < prev_apex || zone.start_m - p.d > 120.0 {
                    break;
                }
                if p.throttle >= 0.85 && p.brake < 0.05 && p.v > MIN_COAST_SPEED_MPS {
                    wot_end = Some((k, p.d));
                    break;
                }
                if zone.start_m - p.d > 25.0 && p.brake >= 0.15 {
                    break;
                }
            }
            let Some((wot_idx, wot_end_m)) = wot_end else {
                continue;
            };
            let Some((t_wot_end, _)) = interp_trace(&pts, wot_end_m) else {
                continue;
            };

            let mut approach_start = wot_end_m;
            let mut dip_start_t: Option<f64> = None;
            let mut j = wot_idx;
            while j > 0 {
                j -= 1;
                let p = pts[j];
                if p.d < prev_apex
                    || wot_end_m - p.d > MAX_LIFT_M + 5.0
                    || p.v <= MIN_COAST_SPEED_MPS
                    || p.brake >= 0.08
                {
                    break;
                }
                if p.throttle >= 0.85 {
                    dip_start_t = None;
                    approach_start = p.d;
                } else {
                    let dip_t0 = *dip_start_t.get_or_insert(p.t);
                    if dip_t0 - p.t > 0.20 {
                        break;
                    }
                }
            }
            let max_approach = (wot_end_m - approach_start).min(MAX_LIFT_M);
            if max_approach < LIFT_STEP_M {
                continue;
            }

            let mut raw_steps = Vec::new();
            let mut lift_m = LIFT_STEP_M;
            while lift_m <= max_approach + 1e-6 {
                let x0 = wot_end_m - lift_m;
                let Some((t0, v0)) = interp_trace(&pts, x0) else {
                    lift_m += LIFT_STEP_M;
                    continue;
                };
                let t_rec_wot = t_wot_end - t0;
                let t_rec_straight = t_brake_start - t0;
                if t_rec_wot <= 0.05 || t_rec_straight <= 0.05 || v0 <= v_apex + 2.0 {
                    lift_m += LIFT_STEP_M;
                    continue;
                }
                let save_pct = (100.0 * wot_burn_rate * t_rec_wot / lap_burn).clamp(0.0, 15.0);

                // Integrate coast velocity forward from x0 to start_m (and beyond to intersection).
                let mut x = x0;
                let mut v = v0;
                let mut t_coast = 0.0;
                let mut reached_board = false;
                let mut v_board = v0;
                let mut t_coast_board = 0.0;
                let mut dt_ideal: Option<f64> = None;

                while x < zone.apex_m {
                    let next_x = if !reached_board && x + INTEGRATE_DX_M >= zone.start_m {
                        zone.start_m
                    } else {
                        (x + INTEGRATE_DX_M).min(zone.apex_m)
                    };
                    let dx = next_x - x;
                    if dx <= 1e-9 {
                        break;
                    }
                    let a = coast.decel(v);
                    let v2 = v * v - 2.0 * a * dx;
                    if v2 <= 1.0 {
                        break;
                    }
                    let v_next = v2.sqrt();
                    let dt_step = 2.0 * dx / (v + v_next);
                    let t_next = t_coast + dt_step;

                    if !reached_board && (next_x - zone.start_m).abs() < 1e-6 {
                        reached_board = true;
                        v_board = v_next;
                        t_coast_board = t_next;
                    } else if reached_board && dt_ideal.is_none() {
                        if let Some((t_rec_x, v_rec_x)) = interp_trace(&pts, next_x)
                            && v_next >= v_rec_x
                        {
                            // Coast curve started below recorded speed at `start_m` and intersects
                            // the steeper recorded braking trace from below inside `[x, next_x]`.
                            let prev_rec_v = interp_trace(&pts, x).map_or(v_brake_start, |(_, rv)| rv);
                            let d0 = prev_rec_v - v;
                            let d1 = v_rec_x - v_next;
                            let frac = if (d0 - d1).abs() > 1e-9 {
                                (d0 / (d0 - d1)).clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            let x_int = x + frac * dx;
                            let t_coast_int = t_coast + frac * dt_step;
                            let t_rec_int = interp_trace(&pts, x_int).map_or(t_rec_x, |(rt, _)| rt);
                            dt_ideal = Some((t_coast_int - (t_rec_int - t0)).max(1e-4));
                            break;
                        }
                    }

                    x = next_x;
                    v = v_next;
                    t_coast = t_next;
                    if v <= v_apex {
                        break;
                    }
                }

                if reached_board && v_board > v_apex {
                    let t_brake_fixed =
                        t_brake_orig * (v_brake_start + v_apex) / (v_board + v_apex);
                    let dt_fixed = (t_coast_board - t_rec_straight) + (t_brake_fixed - t_brake_orig);
                    let dt_ideal = dt_ideal.unwrap_or(dt_fixed * 0.65).max(1e-4);
                    let dt_fixed = dt_fixed.max(dt_ideal * 1.05 + 1e-4);
                    if dt_fixed.is_finite() && dt_ideal.is_finite() && save_pct > 1e-4 {
                        raw_steps.push(LiftStep {
                            lift_m,
                            save_pct,
                            dt_ideal_s: dt_ideal,
                            dt_fixed_s: dt_fixed,
                        });
                    }
                }
                lift_m += LIFT_STEP_M;
            }

            let steps = convex_zone_steps(raw_steps);
            if let (Some(first), Some(last)) = (steps.first(), steps.last()) {
                ranked_zones.push(RankedZone {
                    turn_index: zone.turn_index,
                    name: zone.name.clone(),
                    brake_start_m: zone.start_m,
                    max_lift_m: last.lift_m,
                    max_save_pct: last.save_pct,
                    best_cost_s_per_pct: first.cost_for_ranking() / first.save_pct,
                    steps,
                });
            }
        }

        if ranked_zones.is_empty() {
            return None;
        }
        ranked_zones.sort_by(|a, b| a.best_cost_s_per_pct.total_cmp(&b.best_cost_s_per_pct));

        // Greedily build the global Pareto convex curve `Δt(s, η)` up to `MAX_MARGINAL_COST_S_PER_PCT`.
        let mut idx = vec![0usize; ranked_zones.len()];
        let mut cur_save = 0.0;
        let mut cur_ideal = 0.0;
        let mut cur_fixed = 0.0;
        let mut curve = vec![CurvePoint {
            save_pct: 0.0,
            dt_ideal_s: 0.0,
            dt_fixed_s: 0.0,
        }];

        loop {
            let mut best: Option<(usize, f64, f64, f64, f64)> = None;
            for (zi, zone) in ranked_zones.iter().enumerate() {
                let next_i = idx[zi];
                if next_i >= zone.steps.len() {
                    continue;
                }
                let next_s = &zone.steps[next_i];
                let (prev_save, prev_ideal, prev_fixed) = if next_i == 0 {
                    (0.0, 0.0, 0.0)
                } else {
                    let prev = &zone.steps[next_i - 1];
                    (prev.save_pct, prev.dt_ideal_s, prev.dt_fixed_s)
                };
                let d_save = next_s.save_pct - prev_save;
                let d_ideal = next_s.dt_ideal_s - prev_ideal;
                let d_fixed = next_s.dt_fixed_s - prev_fixed;
                if d_save <= 1e-6 {
                    continue;
                }
                let marg = d_ideal / d_save;
                if best.is_none_or(|b| marg < b.1) {
                    best = Some((zi, marg, d_save, d_ideal, d_fixed));
                }
            }
            let Some((zi, marg, d_save, d_ideal, d_fixed)) = best else {
                break;
            };
            if marg > MAX_MARGINAL_COST_S_PER_PCT {
                break;
            }
            idx[zi] += 1;
            if cur_save + d_save >= MAX_PROFILE_SAVE_PCT {
                let frac = ((MAX_PROFILE_SAVE_PCT - cur_save) / d_save).clamp(0.0, 1.0);
                cur_save = MAX_PROFILE_SAVE_PCT;
                cur_ideal += frac * d_ideal;
                cur_fixed += frac * d_fixed;
                curve.push(CurvePoint {
                    save_pct: cur_save,
                    dt_ideal_s: cur_ideal,
                    dt_fixed_s: cur_fixed,
                });
                break;
            }
            cur_save += d_save;
            cur_ideal += d_ideal;
            cur_fixed += d_fixed;
            curve.push(CurvePoint {
                save_pct: cur_save,
                dt_ideal_s: cur_ideal,
                dt_fixed_s: cur_fixed,
            });
        }

        let s_max = curve.last().map_or(0.0, |p| p.save_pct);
        if s_max <= 1e-3 {
            return None;
        }
        Some(Self {
            curve,
            s_max,
            ranked_zones,
            uses_energy,
            lap_burn,
            wot_burn_rate,
        })
    }

    /// Interpolated lap-time cost (s) for saving `save_pct` (%) at execution efficiency `eta` in
    /// `[0, 1]` (`1.0` = ideal brake shift, `0.0` = fixed brake board). Returns `None` above
    /// `s_max`.
    pub fn lap_cost_s(&self, save_pct: f64, eta: f64) -> Option<f64> {
        if !save_pct.is_finite() || save_pct < 0.0 {
            return Some(0.0);
        }
        if save_pct <= 1e-9 {
            return Some(0.0);
        }
        if save_pct > self.s_max + 1e-6 {
            return None;
        }
        let eta = eta.clamp(0.0, 1.0);
        let target = save_pct.min(self.s_max);
        let idx = self.curve.partition_point(|p| p.save_pct < target);
        let (ideal, fixed) = if idx == 0 {
            (self.curve[0].dt_ideal_s, self.curve[0].dt_fixed_s)
        } else if idx >= self.curve.len() {
            let last = self.curve.last()?;
            (last.dt_ideal_s, last.dt_fixed_s)
        } else {
            let a = &self.curve[idx - 1];
            let b = &self.curve[idx];
            let span = b.save_pct - a.save_pct;
            let frac = if span > 1e-9 {
                ((target - a.save_pct) / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (
                a.dt_ideal_s + frac * (b.dt_ideal_s - a.dt_ideal_s),
                a.dt_fixed_s + frac * (b.dt_fixed_s - a.dt_fixed_s),
            )
        };
        Some(fixed + eta * (ideal - fixed))
    }

    /// Maximum number of braking zones named in a single radio coaching cue.
    pub const MAX_COACHING_ZONES: usize = 3;

    /// Optimal lift-distance coaching cues across up to [`Self::MAX_COACHING_ZONES`] (3) zones to
    /// hit `save_pct` (%), sorted by save contribution descending. Constrains the marginal-cost
    /// allocator to at most 3 active zones so the spoken lifts actually sum to `save_pct` instead
    /// of spreading thinly across every corner and truncating afterward.
    pub fn zones_for_target(&self, save_pct: f64) -> Vec<ZoneCue> {
        if !save_pct.is_finite() || save_pct <= 1e-3 || self.ranked_zones.is_empty() {
            return Vec::new();
        }
        let goal = save_pct.min(self.s_max);
        let mut idx = vec![0usize; self.ranked_zones.len()];
        let mut lift_alloc = vec![0.0_f64; self.ranked_zones.len()];
        let mut save_alloc = vec![0.0_f64; self.ranked_zones.len()];
        let mut active_zones = 0usize;
        let mut total = 0.0;

        while total + 1e-4 < goal {
            let mut best: Option<(usize, f64, f64, f64, f64)> = None;
            for (zi, zone) in self.ranked_zones.iter().enumerate() {
                if active_zones >= Self::MAX_COACHING_ZONES && save_alloc[zi] == 0.0 {
                    continue;
                }
                let next_i = idx[zi];
                if next_i >= zone.steps.len() {
                    continue;
                }
                let next_s = &zone.steps[next_i];
                let (prev_save, prev_lift, prev_cost) = if next_i == 0 {
                    (0.0, 0.0, 0.0)
                } else {
                    let prev = &zone.steps[next_i - 1];
                    (prev.save_pct, prev.lift_m, prev.cost_for_ranking())
                };
                let d_save = next_s.save_pct - prev_save;
                if d_save <= 1e-6 {
                    continue;
                }
                let marg = (next_s.cost_for_ranking() - prev_cost) / d_save;
                if best.is_none_or(|b| marg < b.1) {
                    best = Some((zi, marg, d_save, prev_lift, next_s.lift_m));
                }
            }
            let Some((zi, marg, d_save, prev_lift, next_lift)) = best else {
                break;
            };
            if marg > MAX_MARGINAL_COST_S_PER_PCT {
                break;
            }
            if save_alloc[zi] == 0.0 {
                active_zones += 1;
            }
            idx[zi] += 1;
            let rem = goal - total;
            if d_save <= rem + 1e-6 {
                lift_alloc[zi] = next_lift;
                save_alloc[zi] += d_save;
                total += d_save;
            } else {
                let frac = (rem / d_save).clamp(0.0, 1.0);
                lift_alloc[zi] = prev_lift + frac * (next_lift - prev_lift);
                save_alloc[zi] += rem;
                break;
            }
        }

        let mut cues: Vec<ZoneCue> = self
            .ranked_zones
            .iter()
            .enumerate()
            .filter_map(|(zi, z)| {
                let lift_m = (lift_alloc[zi] / 5.0).round() * 5.0;
                (save_alloc[zi] > 0.05 && lift_m >= 5.0).then(|| ZoneCue {
                    turn_index: z.turn_index,
                    name: z.name.clone(),
                    lift_m,
                    save_pct: save_alloc[zi],
                })
            })
            .collect();
        cues.sort_by(|a, b| b.save_pct.total_cmp(&a.save_pct));
        cues
    }
}

/// Measures the straight-line coasting saving observed on a lap (`0..=40` %), returning `Some(0.0)`
/// on a clean zero-coast push lap so callers can distinguish measured 0% coast from missing data.
pub(super) fn observed_coast_save_pct(
    samples: &[Sample],
    corners: &[(f64, f64)],
    wot_burn_rate: f64,
    lap_burn: f64,
) -> Option<f64> {
    if !wot_burn_rate.is_finite()
        || wot_burn_rate <= 0.0
        || !lap_burn.is_finite()
        || lap_burn <= 1e-6
    {
        return None;
    }
    let mut valid_pairs = 0usize;
    let mut coast_time_s = 0.0;
    for pair in samples.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a.in_pit || b.in_pit {
            continue;
        }
        let (Some(ta), Some(tb)) = (a.session_time, b.session_time) else {
            continue;
        };
        let dt = tb - ta;
        if !dt.is_finite() || !(MIN_DT_S..=MAX_DT_S).contains(&dt) {
            continue;
        }
        valid_pairs += 1;
        if is_straight_coast_sample(a, corners) && is_straight_coast_sample(b, corners) {
            coast_time_s += dt;
        }
    }
    if valid_pairs == 0 {
        return None;
    }
    let saved = coast_time_s * wot_burn_rate;
    Some((100.0 * saved / (lap_burn + saved)).clamp(0.0, 40.0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MotorMapAdvice {
    StepUp(i32),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CarFuelCapabilities {
    pub sim: String,
    pub vehicle_class: String,
    pub motor_map_name: Option<String>,
    pub motor_map_step: Option<i64>,
    pub motor_map_max_step: Option<i64>,
    pub limited_by_fuel: bool,
    pub battery_soc: Option<f64>,
}

impl CarFuelCapabilities {
    /// Strict engine/motor map advice gate:
    /// - Only LMU (`iracing` / `rrre` return `None` in v1)
    /// - Only fuel-limited Hypercars (`limited_by == "fuel"`, never VE-limited)
    /// - Only multi-step `VM_ELECTRIC_MOTOR_MAP` (`max_step > 1`, never 2-step `Race`/`Safety-car`)
    /// - Only when battery SoC `> 25%` and current step has headroom to step up by +1.
    pub fn motor_map_advice(&self) -> Option<MotorMapAdvice> {
        if !self.sim.eq_ignore_ascii_case("lmu") {
            return None;
        }
        if !self.limited_by_fuel {
            return None;
        }
        let is_hyper = self.vehicle_class.to_ascii_lowercase().contains("hyper");
        let is_electric_map = self
            .motor_map_name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("VM_ELECTRIC_MOTOR_MAP"));
        if !is_hyper || !is_electric_map {
            return None;
        }
        let max_step = self.motor_map_max_step?;
        if max_step <= 1 {
            return None;
        }
        let step = self.motor_map_step?;
        if step >= max_step {
            return None;
        }
        let soc = self.battery_soc.filter(|s| s.is_finite())?;
        if soc <= 0.25 {
            return None;
        }
        Some(MotorMapAdvice::StepUp(1))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ShortShiftProfile {
    /// 250-RPM WOT bin -> `(total_burn, total_time_s)`
    rpm_bins: BTreeMap<u32, (f64, f64)>,
    /// Per-gear push baseline upshift RPM samples (capped to recent 32)
    baseline_upshifts: BTreeMap<i64, Vec<f64>>,
    /// Smallest positive single-sample resource decrement seen during WOT (`~0.392%` on LMU
    /// quantized VE vs `~0.001-0.02` on continuous fuel), used to guard `plateau_knee_rpm`
    /// against integer VE quantization jitter.
    min_pos_dr: Option<f64>,
}

impl ShortShiftProfile {
    pub fn new() -> Self {
        Self::default()
    }

    /// Processes one lap's WOT RPM burn curve and upshift points. Returns `true` when the driver
    /// short-shifted (median drop `>= 400 RPM` below push baseline across `>= 3` upshifts).
    pub(super) fn update_lap(
        &mut self,
        samples: &[Sample],
        uses_energy: bool,
        is_clean_green: bool,
    ) -> bool {
        let upshifts = extract_upshifts(samples);
        let mut drops = Vec::new();
        for &(gear, rpm) in &upshifts {
            if let Some(base) = self.baseline_median(gear) {
                drops.push(base - rpm);
            }
        }
        let observed_short_shift = if drops.len() >= SHORT_SHIFT_MIN_COUNT {
            median_f64(&mut drops) >= SHORT_SHIFT_DROP_RPM
        } else {
            false
        };

        if is_clean_green && !observed_short_shift {
            for &(gear, rpm) in &upshifts {
                let hist = self.baseline_upshifts.entry(gear).or_default();
                hist.push(rpm);
                if hist.len() > 32 {
                    hist.remove(0);
                }
            }
        }

        if is_clean_green {
            for pair in samples.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                if a.in_pit || b.in_pit {
                    continue;
                }
                let (Some(ta), Some(tb), Some(va), Some(thr_a), Some(brk_a), Some(gear), Some(rpm)) = (
                    a.session_time,
                    b.session_time,
                    a.speed,
                    a.throttle,
                    a.brake,
                    a.gear,
                    a.engine_rpm,
                ) else {
                    continue;
                };
                let thr_b = b.throttle.unwrap_or(0.0);
                let brk_b = b.brake.unwrap_or(1.0);
                let dt = tb - ta;
                if !dt.is_finite()
                    || !(MIN_DT_S..=MAX_DT_S).contains(&dt)
                    || thr_a <= 0.95
                    || thr_b <= 0.95
                    || brk_a >= COAST_PEDAL_MAX
                    || brk_b >= COAST_PEDAL_MAX
                    || gear < 1
                    || b.gear != Some(gear)
                    || va <= MIN_COAST_SPEED_MPS
                    || rpm <= 1000.0
                {
                    continue;
                }
                let (Some(ra), Some(rb)) = (resource_of(a, uses_energy), resource_of(b, uses_energy))
                else {
                    continue;
                };
                let dr = ra - rb;
                if dr.is_finite() && dr >= 0.0 {
                    if dr > 1e-6 {
                        self.min_pos_dr = Some(self.min_pos_dr.map_or(dr, |cur| cur.min(dr)));
                    }
                    let bin = ((rpm / f64::from(RPM_BIN_WIDTH)).floor() as u32) * RPM_BIN_WIDTH;
                    let entry = self.rpm_bins.entry(bin).or_insert((0.0, 0.0));
                    entry.0 += dr;
                    entry.1 += dt;
                }
            }
        }

        observed_short_shift
    }

    fn baseline_median(&self, gear: i64) -> Option<f64> {
        let hist = self.baseline_upshifts.get(&gear)?;
        if hist.is_empty() {
            return None;
        }
        let mut sorted = hist.clone();
        Some(median_f64(&mut sorted))
    }

    fn min_populated_bin_time_s(&self) -> f64 {
        let total_time: f64 = self.rpm_bins.values().map(|&(_, t)| t).sum();
        MIN_BIN_TIME_S.max(total_time * 0.02)
    }

    /// Highest RPM bin strictly below the top-end WOT burn plateau where burn rate drops by at
    /// least 5% relative to the top populated RPM band. Sparse rev-limiter bins (< 2% of total WOT
    /// time) and quantized VE bins whose drop does not clear integer quantization uncertainty
    /// (`±1 quantum / time`, requiring >= 2 quanta per bin) are ignored so quantization jitter
    /// never creates a false knee inside a flat BoP VE plateau. Returns `None` if no meaningful
    /// drop exists.
    pub fn plateau_knee_rpm(&self) -> Option<u32> {
        let min_time = self.min_populated_bin_time_s();
        let quantum = self.min_pos_dr.filter(|&q| q > 0.1).unwrap_or(0.0);
        let min_burn = if quantum > 0.0 { 2.0 * quantum } else { 0.0 };
        let populated: Vec<(u32, f64, f64)> = self
            .rpm_bins
            .iter()
            .filter(|&(_, &(burn, time))| time >= min_time && burn > 0.0 && burn >= min_burn)
            .map(|(&bin, &(burn, time))| (bin, burn / time, time))
            .collect();
        if populated.len() < 2 {
            return None;
        }
        let (top_bin, top_rate_last, top_time_last) = *populated.last()?;
        // Anchor top rate to the highest populated bin (weighted with its immediate neighbor only
        // when the top bin itself is relatively small, keeping linear curves responsive).
        let (top_rate, top_time) = {
            let mut sum_burn = 0.0;
            let mut sum_time = 0.0;
            for &(bin, rate, time) in populated.iter().rev() {
                if top_bin.saturating_sub(bin) <= RPM_BIN_WIDTH && sum_time < min_time * 3.0 {
                    sum_burn += rate * time;
                    sum_time += time;
                } else {
                    break;
                }
            }
            if sum_time > 0.0 {
                (sum_burn / sum_time, sum_time)
            } else {
                (top_rate_last, top_time_last)
            }
        };
        if top_rate <= 0.0 {
            return None;
        }
        let top_burn = top_rate * top_time;
        let quant_err = |burn: f64| quantum.max(2.0 * (burn * quantum).sqrt());
        let top_floor = if quantum > 0.0 {
            (top_rate - quant_err(top_burn) / top_time).max(0.0)
        } else {
            top_rate
        };
        if top_floor <= 0.0 {
            return None;
        }
        let threshold = top_floor * (1.0 - SHORT_SHIFT_RATE_DROP_FRAC);
        for &(bin, rate, time) in populated.iter().rev().skip(1) {
            let rate_ceil = if quantum > 0.0 {
                let burn = rate * time;
                rate + quant_err(burn) / time
            } else {
                rate
            };
            if rate_ceil <= threshold {
                // Round to nearest 100 RPM for clean spoken radio cues.
                return Some(((bin + 50) / 100) * 100);
            }
        }
        None
    }

    /// Additive short-shift RPM coaching cue for heavy saves (`> 4.5%`), guaranteed strictly below
    /// any flat top-end VE plateau.
    pub fn coaching_rpm(&self, save_pct: f64) -> Option<u32> {
        if !save_pct.is_finite() || save_pct <= SHORT_SHIFT_HEAVY_SAVE_PCT {
            return None;
        }
        self.plateau_knee_rpm()
    }

    #[cfg(test)]
    pub fn top_populated_rpm(&self) -> Option<u32> {
        let min_time = self.min_populated_bin_time_s();
        self.rpm_bins
            .iter()
            .rev()
            .find(|&(_, &(burn, time))| time >= min_time && burn > 0.0)
            .map(|(&bin, _)| bin)
    }
}

fn extract_upshifts(samples: &[Sample]) -> Vec<(i64, f64)> {
    let mut shifts = Vec::new();
    let mut last_engaged: Option<(usize, i64, f64)> = None;
    for (i, cur) in samples.iter().enumerate() {
        if cur.in_pit {
            last_engaged = None;
            continue;
        }
        let (Some(g1), Some(t1)) = (cur.gear, cur.session_time) else {
            continue;
        };
        if !t1.is_finite() {
            continue;
        }
        if g1 == 0 {
            // LMU reports gear 0 (neutral) for ~0.05-0.08 s on every shift: bridge neutral gaps
            // while keeping the last engaged gear sample as the shift origin.
            continue;
        }
        if g1 < 1 {
            last_engaged = None;
            continue;
        }
        if let Some((prev_idx, g0, t0)) = last_engaged
            && g1 == g0 + 1
            && t1 > t0
            && t1 - t0 <= 0.5
            && cur.speed.is_some_and(|v| v > MIN_COAST_SPEED_MPS)
        {
            // Scan back up to 0.35 s from `prev_idx` on gear `g0` to capture peak shift RPM.
            let mut peak_rpm = samples[prev_idx]
                .engine_rpm
                .filter(|r| r.is_finite() && *r > 1000.0);
            let mut j = prev_idx;
            while j > 0 {
                j -= 1;
                let s = &samples[j];
                if s.in_pit || s.gear != Some(g0) {
                    break;
                }
                if s.session_time.is_some_and(|tj| t0 - tj > 0.35) {
                    break;
                }
                if let Some(rpm) = s.engine_rpm.filter(|r| r.is_finite() && *r > 1000.0) {
                    peak_rpm = Some(peak_rpm.map_or(rpm, |p| p.max(rpm)));
                }
            }
            if let Some(rpm) = peak_rpm {
                shifts.push((g0, rpm));
            }
        }
        last_engaged = Some((i, g1, t1));
    }
    shifts
}

fn median_f64(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        0.5 * (values[mid - 1] + values[mid])
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LapSavingObs {
    pub observed_coast_save_pct: Option<f64>,
    pub observed_short_shift: bool,
}

/// Per-car fuel-saving physics state maintained in memory on the derived thread for the player.
#[derive(Clone, Debug, Default)]
pub(crate) struct PlayerFuelSave {
    pub coast: CoastModel,
    pub short_shift: ShortShiftProfile,
    pub profile: Option<FuelSaveProfile>,
    pub profile_is_push: bool,
    pub profile_lap: Option<i64>,
    pub last_obs: Option<(i64, LapSavingObs)>,
    #[cfg(test)]
    pub lap_profiles: BTreeMap<i64, FuelSaveProfile>,
    #[cfg(test)]
    pub lap_obs: BTreeMap<i64, LapSavingObs>,
    #[cfg(test)]
    pub lap_compute_us: Vec<u64>,
}

/// Compact single-line `FUEL_SAVE:` snapshot summary across LMU, iRacing, and RaceRoom.
pub(crate) fn format_snapshot_line(
    profile: Option<&FuelSaveProfile>,
    caps: Option<&CarFuelCapabilities>,
    short_shift: Option<&ShortShiftProfile>,
    last_obs: Option<&LapSavingObs>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(profile) = profile {
        let unit = if profile.uses_energy { "VE" } else { "fuel" };
        let top: Vec<String> = profile
            .ranked_zones
            .iter()
            .take(3)
            .map(|z| {
                format!(
                    "{} (up to {:.0}m, {:.2}s/%)",
                    z.name, z.max_lift_m, z.best_cost_s_per_pct
                )
            })
            .collect();
        parts.push(format!(
            "{unit} LiCo max {:.1}%, cheapest zones: {}",
            profile.s_max,
            top.join(", ")
        ));
    }
    if let Some(caps) = caps
        && let Some(MotorMapAdvice::StepUp(delta)) = caps.motor_map_advice()
    {
        parts.push(format!(
            "motor map: +{delta} VM_ELECTRIC_MOTOR_MAP available"
        ));
    }
    if let Some(ss) = short_shift
        && let Some(knee) = ss.plateau_knee_rpm()
    {
        parts.push(format!("heavy-save short-shift below {knee} RPM"));
    }
    if let Some(obs) = last_obs {
        let mut obs_bits = Vec::new();
        if let Some(pct) = obs.observed_coast_save_pct
            && pct >= 0.5
        {
            obs_bits.push(format!("coast {pct:.1}%"));
        }
        if obs.observed_short_shift {
            obs_bits.push("short-shifting".into());
        }
        if !obs_bits.is_empty() {
            parts.push(format!("last lap observed: {}", obs_bits.join(", ")));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

/// Writes the current fuel-saving profile and ranked braking zones into `fuel_save_now`.
pub(crate) fn write_fuel_save_now(
    conn: &Connection,
    profile: Option<&FuelSaveProfile>,
    caps: Option<&CarFuelCapabilities>,
    short_shift: Option<&ShortShiftProfile>,
    coast: Option<&CoastModel>,
    last_obs: Option<&LapSavingObs>,
) -> rusqlite::Result<()> {
    let Some(summary) = format_snapshot_line(profile, caps, short_shift, last_obs) else {
        return Ok(());
    };
    let advice_str = caps
        .and_then(CarFuelCapabilities::motor_map_advice)
        .map(|MotorMapAdvice::StepUp(d)| format!("+{d} VM_ELECTRIC_MOTOR_MAP"));
    let knee_rpm = short_shift
        .and_then(ShortShiftProfile::plateau_knee_rpm)
        .map(i64::from);
    insert(
        conn,
        "fuel_save_now",
        vec![
            ("kind", Value::Text("summary".into())),
            ("rank", Value::Integer(0)),
            ("turn_index", Value::Null),
            ("turn_name", Value::Null),
            ("brake_start_m", Value::Null),
            ("max_lift_m", Value::Null),
            ("max_save_pct", real(profile.map(|p| p.s_max))),
            ("cost_s_per_pct", Value::Null),
            ("coast_c0", real(coast.map(CoastModel::c0))),
            ("coast_c2", real(coast.map(CoastModel::c2))),
            ("motor_map_advice", text_or_null(advice_str.as_deref())),
            ("short_shift_knee_rpm", integer(knee_rpm)),
            (
                "last_coast_save_pct",
                real(last_obs.and_then(|o| o.observed_coast_save_pct)),
            ),
            (
                "last_short_shift",
                Value::Integer(i64::from(last_obs.is_some_and(|o| o.observed_short_shift))),
            ),
            ("summary", Value::Text(summary)),
        ],
    )?;
    if let Some(profile) = profile {
        for (rank, zone) in profile.ranked_zones.iter().enumerate() {
            insert(
                conn,
                "fuel_save_now",
                vec![
                    ("kind", Value::Text("zone".into())),
                    ("rank", Value::Integer(rank as i64 + 1)),
                    ("turn_index", Value::Integer(zone.turn_index as i64)),
                    ("turn_name", Value::Text(zone.name.clone())),
                    ("brake_start_m", real(Some(zone.brake_start_m))),
                    ("max_lift_m", real(Some(zone.max_lift_m))),
                    ("max_save_pct", real(Some(zone.max_save_pct))),
                    ("cost_s_per_pct", real(Some(zone.best_cost_s_per_pct))),
                    ("coast_c0", Value::Null),
                    ("coast_c2", Value::Null),
                    ("motor_map_advice", Value::Null),
                    ("short_shift_knee_rpm", Value::Null),
                    ("last_coast_save_pct", Value::Null),
                    ("last_short_shift", Value::Null),
                    (
                        "summary",
                        Value::Text(format!(
                            "{}: lift up to {:.0} m (up to {:.1}%, {:.2} s/%)",
                            zone.name, zone.max_lift_m, zone.max_save_pct, zone.best_cost_s_per_pct
                        )),
                    ),
                ],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_at(
        t: f64,
        d: f64,
        v: f64,
        throttle: f64,
        brake: f64,
        steering: f64,
        gear: i64,
        rpm: f64,
        fuel: f64,
        energy: f64,
    ) -> Sample {
        Sample {
            id: (t * 100.0) as i64 + 1,
            vehicle: 1,
            is_player: true,
            session_time: Some(t),
            lap: Some(1),
            lap_start: Some(0.0),
            lap_distance: Some(d),
            speed: Some(v),
            throttle: Some(throttle),
            brake: Some(brake),
            steering: Some(steering),
            gear: Some(gear),
            engine_rpm: Some(rpm),
            fuel: Some(fuel),
            energy: Some(energy),
            ..Sample::default()
        }
    }

    #[test]
    fn coast_model_ignores_mid_corner_samples_and_shrinks_after_20_straight_samples() {
        let mut model = CoastModel::new();
        assert_eq!(model.c0(), PRIOR_C0);
        assert_eq!(model.c2(), PRIOR_C2);

        // 500 off-throttle cornering samples (|steering| = 0.25, decel 4.5 m/s^2)
        let mut corner_samples = Vec::new();
        let mut t = 0.0;
        let mut d = 100.0;
        let mut v = 70.0;
        for i in 0..500 {
            if i % 50 == 0 {
                v = 70.0;
                t += 1.0; // break pair continuity between synthetic bursts
            }
            corner_samples.push(sample_at(t, d, v, 0.0, 0.0, 0.25, 4, 5500.0, 50.0, 0.8));
            let dt = 0.02;
            d += v * dt;
            v = (v - 4.5 * dt).max(20.0);
            t += dt;
        }
        model.update_straight_samples(&corner_samples, &[]);
        assert_eq!(
            (model.c0(), model.c2()),
            (PRIOR_C0, PRIOR_C2),
            "mid-corner coasting must never contaminate straight-line prior"
        );
        assert_eq!(model.straight_samples(), 0);

        // 25 straight-line coast samples (|steering| < 0.05) with decel 2.8 m/s^2 at ~75 m/s
        // Prior at 75 m/s is 1.2 + 3.5e-4 * 75^2 = 3.16875 m/s^2.
        let prior_75 = model.decel(75.0);
        let mut straight_samples = Vec::new();
        let mut t = 100.0;
        let mut d = 500.0;
        for i in 0..26 {
            let v = 75.0 - 2.8 * (i as f64 * 0.02);
            straight_samples.push(sample_at(t, d, v, 0.0, 0.0, 0.01, 6, 7000.0, 49.0, 0.78));
            d += v * 0.02;
            t += 0.02;
        }
        model.update_straight_samples(&straight_samples, &[(100.0, 300.0)]);
        assert_eq!(model.straight_samples(), 25);
        let after_75 = model.decel(75.0);
        assert!(
            after_75 < prior_75 && after_75 > 2.8,
            "expected smooth shrinkage from prior {prior_75:.3} toward 2.800, got {after_75:.3}"
        );
    }

    #[test]
    fn lico_counterfactual_ranks_long_high_speed_straight_cheaper_than_short_straight() {
        let dt = 0.05;
        let mut samples = Vec::new();
        let mut t = 0.0;
        let mut d = 0.0;
        let mut fuel = 50.0;
        let wot_rate = 0.04; // L/s

        // Straight 1: 0..900 m (approaches Vmax 85 m/s over final 400 m)
        let mut v: f64 = 45.0;
        while d < 900.0 {
            let a = ((85.0 - v) * 0.35).clamp(0.05, 8.0);
            samples.push(sample_at(t, d, v, 1.0, 0.0, 0.0, 6, 7500.0, fuel, 0.0));
            d += v * dt;
            v = (v + a * dt).min(85.0);
            fuel -= wot_rate * dt;
            t += dt;
        }
        let z1_start = d;
        while v > 25.0 {
            samples.push(sample_at(t, d, v, 0.0, 0.85, 0.0, 4, 5500.0, fuel, 0.0));
            d += v * dt;
            v = (v - 16.0 * dt).max(25.0);
            t += dt;
        }
        let z1_apex = d;

        // Short straight 2: ~250 m accelerating hard 25 -> 55 m/s
        let s2_start = d;
        while d < s2_start + 250.0 {
            let a = 4.8;
            samples.push(sample_at(t, d, v, 1.0, 0.0, 0.0, 4, 6800.0, fuel, 0.0));
            d += v * dt;
            v = (v + a * dt).min(55.0);
            fuel -= wot_rate * dt;
            t += dt;
        }
        let z2_start = d;
        while v > 25.0 {
            samples.push(sample_at(t, d, v, 0.0, 0.75, 0.0, 3, 5200.0, fuel, 0.0));
            d += v * dt;
            v = (v - 14.0 * dt).max(25.0);
            t += dt;
        }
        let z2_apex = d;

        for _ in 0..40 {
            samples.push(sample_at(t, d, v, 1.0, 0.0, 0.0, 4, 6500.0, fuel, 0.0));
            d += v * dt;
            v = (v + 3.0 * dt).min(50.0);
            fuel -= wot_rate * dt;
            t += dt;
        }

        let zones = vec![
            BrakingZone {
                turn_index: 1,
                name: "Turn 1".into(),
                start_m: z1_start,
                apex_m: z1_apex,
            },
            BrakingZone {
                turn_index: 2,
                name: "Turn 2".into(),
                start_m: z2_start,
                apex_m: z2_apex,
            },
        ];
        let coast = CoastModel::new();
        let profile = FuelSaveProfile::from_lap(&samples, &zones, &coast, false)
            .expect("valid profile on lap 1 with zero coasting");

        assert_eq!(profile.ranked_zones.len(), 2);
        assert_eq!(
            profile.ranked_zones[0].turn_index, 1,
            "long high-speed straight must rank #1"
        );
        assert!(
            profile.ranked_zones[1].best_cost_s_per_pct
                > 3.0 * profile.ranked_zones[0].best_cost_s_per_pct,
            "expected > 3x lower s/% cost on long straight: z1={:.4}, z2={:.4}",
            profile.ranked_zones[0].best_cost_s_per_pct,
            profile.ranked_zones[1].best_cost_s_per_pct
        );

        // Convexity, monotonicity, and ideal (eta=1) < fixed (eta=0)
        assert!(profile.s_max > 2.0, "s_max={}", profile.s_max);
        let s1 = profile.s_max * 0.25;
        let s2 = profile.s_max * 0.50;
        let s3 = profile.s_max * 0.75;
        let c1 = profile.lap_cost_s(s1, 0.5).unwrap();
        let c2 = profile.lap_cost_s(s2, 0.5).unwrap();
        let c3 = profile.lap_cost_s(s3, 0.5).unwrap();
        assert!(c1 > 0.0 && c2 > c1 && c3 > c2, "monotonic: {c1}, {c2}, {c3}");
        let slope1 = (c2 - c1) / (s2 - s1);
        let slope2 = (c3 - c2) / (s3 - s2);
        assert!(
            slope2 + 1e-6 >= slope1,
            "convexity violated: slope1={slope1:.4}, slope2={slope2:.4}"
        );
        let ideal = profile.lap_cost_s(s2, 1.0).unwrap();
        let fixed = profile.lap_cost_s(s2, 0.0).unwrap();
        assert!(
            ideal < fixed,
            "eta=1.0 ({ideal:.4}s) must be strictly cheaper than eta=0.0 ({fixed:.4}s)"
        );

        // Coaching zone allocation picks Turn 1 first
        let cues = profile.zones_for_target(s1);
        assert!(!cues.is_empty());
        assert_eq!(cues[0].turn_index, 1);
        assert!(cues[0].lift_m >= 20.0);

        // Zero straight coasting on this push lap -> observed_coast_save_pct == Some(0.0)
        let obs = observed_coast_save_pct(
            &samples,
            &[(z1_start, z1_apex), (z2_start, z2_apex)],
            profile.wot_burn_rate,
            profile.lap_burn,
        );
        assert_eq!(obs, Some(0.0));
    }

    #[test]
    fn motor_map_gate_blocks_ve_limited_hypercar_and_two_step_gt3_allows_fuel_limited_hypercar() {
        let ve_hyper = CarFuelCapabilities {
            sim: "lmu".into(),
            vehicle_class: "Hyper".into(),
            motor_map_name: Some("VM_ELECTRIC_MOTOR_MAP".into()),
            motor_map_step: Some(2),
            motor_map_max_step: Some(5),
            limited_by_fuel: false,
            battery_soc: Some(0.60),
        };
        assert_eq!(ve_hyper.motor_map_advice(), None);

        let fuel_hyper_ok = CarFuelCapabilities {
            limited_by_fuel: true,
            battery_soc: Some(0.40),
            ..ve_hyper.clone()
        };
        assert_eq!(
            fuel_hyper_ok.motor_map_advice(),
            Some(MotorMapAdvice::StepUp(1))
        );

        let fuel_hyper_low_soc = CarFuelCapabilities {
            limited_by_fuel: true,
            battery_soc: Some(0.15),
            ..ve_hyper.clone()
        };
        assert_eq!(fuel_hyper_low_soc.motor_map_advice(), None);

        let gt3_two_step = CarFuelCapabilities {
            sim: "lmu".into(),
            vehicle_class: "GT3".into(),
            motor_map_name: Some("VM_ENGINE_MIXTURE".into()),
            motor_map_step: Some(0),
            motor_map_max_step: Some(1),
            limited_by_fuel: true,
            battery_soc: None,
        };
        assert_eq!(gt3_two_step.motor_map_advice(), None);

        for sim in ["iracing", "rrre"] {
            let other = CarFuelCapabilities {
                sim: sim.into(),
                ..fuel_hyper_ok.clone()
            };
            assert_eq!(other.motor_map_advice(), None);
        }
    }

    #[test]
    fn short_shift_respects_flat_ve_plateau_and_detects_driver_short_shifting() {
        let mut hyper = ShortShiftProfile::new();
        let make_wot_lap = |points: &[(f64, f64, i64)], upshift_rpm: f64, uses_energy: bool| {
            let mut out = Vec::new();
            let mut t = 0.0;
            let mut d = 0.0;
            let mut res = if uses_energy { 1.0 } else { 60.0 };
            let dt = 0.05;
            for &(rpm, rate, gear) in points {
                for _ in 0..20 {
                    let (fuel, energy) = if uses_energy {
                        (50.0, res)
                    } else {
                        (res, 0.0)
                    };
                    out.push(sample_at(t, d, 65.0, 1.0, 0.0, 0.0, gear, rpm, fuel, energy));
                    t += dt;
                    d += 65.0 * dt;
                    res -= (if uses_energy { rate / 100.0 } else { rate }) * dt;
                }
            }
            for g in 2..=5 {
                let (fuel, energy) = if uses_energy { (50.0, res) } else { (res, 0.0) };
                out.push(sample_at(t, d, 65.0, 1.0, 0.0, 0.0, g, upshift_rpm, fuel, energy));
                t += dt;
                d += 65.0 * dt;
                out.push(sample_at(
                    t,
                    d,
                    66.0,
                    0.8,
                    0.0,
                    0.0,
                    g + 1,
                    upshift_rpm - 1200.0,
                    fuel,
                    energy,
                ));
                t += dt;
                d += 66.0 * dt;
            }
            out
        };

        let hyper_push = make_wot_lap(
            &[
                (6000.0, 0.044, 4),
                (6400.0, 0.048, 4),
                (6800.0, 0.051, 5),
                (7200.0, 0.051, 5),
                (7600.0, 0.051, 6),
            ],
            7600.0,
            true,
        );
        assert!(!hyper.update_lap(&hyper_push, true, true));
        assert_eq!(hyper.coaching_rpm(2.5), None);
        let hyper_cue = hyper
            .coaching_rpm(5.5)
            .expect("heavy save should coach below VE plateau knee");
        assert!(
            hyper_cue < 6800,
            "coaching RPM {hyper_cue} must stay strictly below flat 6800-7700 VE plateau"
        );

        let hyper_ss = make_wot_lap(
            &[(6000.0, 0.044, 4), (6800.0, 0.051, 5)],
            7000.0,
            true,
        );
        assert!(
            hyper.update_lap(&hyper_ss, true, true),
            "expected observed_short_shift when median upshift drops >= 400 RPM across >= 3 shifts"
        );

        let mut lmp2 = ShortShiftProfile::new();
        let lmp2_push = make_wot_lap(
            &[
                (5600.0, 0.026, 3),
                (6400.0, 0.030, 4),
                (7200.0, 0.0335, 5),
                (8000.0, 0.037, 6),
            ],
            8000.0,
            false,
        );
        assert!(!lmp2.update_lap(&lmp2_push, false, true));
        assert_eq!(lmp2.coaching_rpm(2.5), None);
        let lmp2_cue = lmp2
            .coaching_rpm(5.5)
            .expect("LMP2 linear RPM burn should return coaching RPM on heavy save");
        assert!(
            (6000..=7500).contains(&lmp2_cue),
            "unexpected LMP2 short-shift coaching RPM: {lmp2_cue}"
        );
    }

    #[test]
    fn fuel_save_now_table_and_snapshot_line_format_cleanly() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(super::super::TABLES).unwrap();
        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 4.5,
                    dt_ideal_s: 0.18,
                    dt_fixed_s: 0.34,
                },
            ],
            s_max: 4.5,
            ranked_zones: vec![RankedZone {
                turn_index: 1,
                name: "Roggia".into(),
                brake_start_m: 2100.0,
                max_lift_m: 150.0,
                max_save_pct: 4.5,
                best_cost_s_per_pct: 0.05,
                steps: vec![LiftStep {
                    lift_m: 150.0,
                    save_pct: 4.5,
                    dt_ideal_s: 0.18,
                    dt_fixed_s: 0.34,
                }],
            }],
            uses_energy: true,
            lap_burn: 3.4,
            wot_burn_rate: 0.051,
        };
        let caps = CarFuelCapabilities {
            sim: "lmu".into(),
            vehicle_class: "Hyper".into(),
            motor_map_name: Some("VM_ELECTRIC_MOTOR_MAP".into()),
            motor_map_step: Some(1),
            motor_map_max_step: Some(4),
            limited_by_fuel: true,
            battery_soc: Some(0.55),
        };
        let obs = LapSavingObs {
            observed_coast_save_pct: Some(3.2),
            observed_short_shift: false,
        };
        write_fuel_save_now(&conn, Some(&profile), Some(&caps), None, Some(&CoastModel::new()), Some(&obs))
            .unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM fuel_save_now", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
        let summary: String = conn
            .query_row(
                "SELECT summary FROM fuel_save_now WHERE kind = 'summary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(summary.contains("VE LiCo max 4.5%"), "{summary}");
        assert!(summary.contains("Roggia"), "{summary}");
        assert!(summary.contains("VM_ELECTRIC_MOTOR_MAP"), "{summary}");
        assert!(summary.contains("coast 3.2%"), "{summary}");
    }

    #[test]
    fn from_lap_ignores_stale_pre_line_lap_distance_wrap_samples() {
        // Real LMU recordings commonly start a new lap's sample buffer with 1-3 stale samples
        // carrying the previous lap's end-of-circuit `lap_distance` (e.g., 4985 m, 4995 m) right
        // before `lap_distance` wraps past S/F to ~5 m. `from_lap` must ignore those pre-wrap
        // samples just like `Trace::build` does.
        let dt = 0.05;
        let mut samples = vec![
            sample_at(99.90, 4985.0, 75.0, 1.0, 0.0, 0.0, 6, 7600.0, 50.02, 0.8004),
            sample_at(99.95, 4995.0, 75.0, 1.0, 0.0, 0.0, 6, 7600.0, 50.01, 0.8002),
        ];
        let mut t = 100.0;
        let mut d = 5.0;
        let mut fuel = 50.0;
        let wot_rate = 0.04;
        while d < 900.0 {
            let v = (45.0_f64 + (d / 900.0) * 35.0).min(80.0);
            samples.push(sample_at(t, d, v, 1.0, 0.0, 0.0, 6, 7500.0, fuel, 0.80));
            d += v * dt;
            t += dt;
            fuel -= wot_rate * dt;
        }
        let mut v = 80.0;
        while d < 1050.0 && v > 25.0 {
            samples.push(sample_at(t, d, v, 0.0, 0.9, 0.0, 3, 6000.0, fuel, 0.80));
            d += v * dt;
            v = (v - 18.0 * dt).max(25.0);
            t += dt;
        }
        let zones = vec![BrakingZone {
            turn_index: 1,
            name: "Turn 1".into(),
            start_m: 900.0,
            apex_m: 1030.0,
        }];
        let profile = FuelSaveProfile::from_lap(&samples, &zones, &CoastModel::new(), false)
            .expect("pre-line wrap samples must not discard the rest of the lap");
        assert!(profile.s_max > 0.5, "s_max={}", profile.s_max);
        assert_eq!(profile.ranked_zones[0].name, "Turn 1");
    }

    #[test]
    fn from_lap_tolerates_pedal_transition_and_upshift_cut_before_braking_zone() {
        // Real drivers lift off throttle and lightly touch brake in the 5-15 m before
        // `Trace::braking_zones`'s `BRAKE_ON` threshold, and gear upshifts briefly cut throttle on
        // the straight. Neither may collapse `max_approach` to 0.
        let dt = 0.05;
        let mut samples = Vec::new();
        let mut t = 100.0;
        let mut d = 5.0;
        let mut fuel = 50.0;
        let wot_rate = 0.04;
        while d < 888.0 {
            let v = (45.0_f64 + (d / 900.0) * 35.0).min(80.0);
            // Brief 1-sample upshift throttle cut around 780 m.
            let thr = if (778.0..=782.0).contains(&d) { 0.0 } else { 1.0 };
            samples.push(sample_at(t, d, v, thr, 0.0, 0.0, 6, 7500.0, fuel, 0.80));
            d += v * dt;
            t += dt;
            fuel -= wot_rate * dt * thr;
        }
        // 12 m pedal transition before `zone.start_m = 900.0`: throttle drops, brake ramps 0.05->0.10.
        while d < 900.0 {
            let v = 79.5;
            samples.push(sample_at(t, d, v, 0.0, 0.06, 0.0, 6, 7400.0, fuel, 0.80));
            d += v * dt;
            t += dt;
        }
        let mut v = 79.5;
        while d < 1050.0 && v > 25.0 {
            samples.push(sample_at(t, d, v, 0.0, 0.9, 0.0, 3, 6000.0, fuel, 0.80));
            d += v * dt;
            v = (v - 18.0 * dt).max(25.0);
            t += dt;
        }
        let zones = vec![BrakingZone {
            turn_index: 1,
            name: "Turn 1".into(),
            start_m: 900.0,
            apex_m: 1030.0,
        }];
        let profile = FuelSaveProfile::from_lap(&samples, &zones, &CoastModel::new(), false)
            .expect("pedal transition and upshift cut must not discard the braking zone");
        assert!(profile.s_max > 0.5, "s_max={}", profile.s_max);
        assert!(
            profile.ranked_zones[0].max_lift_m >= 150.0,
            "expected >= 150 m approach straight despite upshift cut, got {}",
            profile.ranked_zones[0].max_lift_m
        );
    }

    #[test]
    fn short_shift_ignores_sparse_rev_limiter_noise_bin_on_ve_plateau() {
        // Real Hypercar telemetry over many laps accumulates hundreds of seconds on a flat VE
        // plateau (7000-7750 RPM at 0.050 %/s), plus a tiny (< 1 s) noisy rev-limiter bin at
        // 8000 RPM that can read slightly higher (0.054 %/s) from quantization jitter.
        // That sparse top bin must NOT create a false knee at 7800 RPM inside the flat plateau.
        let mut prof = ShortShiftProfile::new();
        for bin in [7000_u32, 7250, 7500, 7750] {
            prof.rpm_bins.insert(bin, (0.050 * 40.0, 40.0));
        }
        // Sparse 0.6 s rev-limiter noise bin (+8% spike).
        prof.rpm_bins.insert(8000, (0.054 * 0.6, 0.6));
        assert_eq!(
            prof.coaching_rpm(5.5),
            None,
            "sparse rev-limiter bin must not create false knee inside flat VE plateau"
        );
    }

    #[test]
    fn extract_upshifts_detects_lmu_neutral_gap_shifts() {
        // LMU reports gear 0 (neutral) for ~0.05-0.08 s on every upshift (`g -> 0 -> 0 -> g+1`).
        let make_lmu_shift_lap = |upshift_rpm: f64| {
            let mut out = Vec::new();
            let mut t = 10.0;
            let mut d = 100.0;
            let mut fuel = 50.0;
            let dt = 0.02;
            for g in 2..=5_i64 {
                for step in 0..8 {
                    let rpm = upshift_rpm - 400.0 + (step as f64 / 7.0) * 400.0;
                    out.push(sample_at(t, d, 55.0, 1.0, 0.0, 0.0, g, rpm, fuel, 0.8));
                    t += dt;
                    d += 55.0 * dt;
                    fuel -= 0.04 * dt;
                }
                // 3 samples (~0.06 s) in neutral (gear 0) during LMU shift cut.
                for _ in 0..3 {
                    out.push(sample_at(
                        t,
                        d,
                        55.0,
                        0.0,
                        0.0,
                        0.0,
                        0,
                        upshift_rpm - 700.0,
                        fuel,
                        0.8,
                    ));
                    t += dt;
                    d += 55.0 * dt;
                }
                out.push(sample_at(
                    t,
                    d,
                    56.0,
                    1.0,
                    0.0,
                    0.0,
                    g + 1,
                    upshift_rpm - 1200.0,
                    fuel,
                    0.8,
                ));
                t += dt;
                d += 56.0 * dt;
            }
            out
        };

        let mut prof = ShortShiftProfile::new();
        let push = make_lmu_shift_lap(7800.0);
        assert!(!prof.update_lap(&push, false, true));
        assert!(
            !prof.baseline_upshifts.is_empty(),
            "LMU neutral-gap upshifts (g -> 0 -> g+1) must populate baseline_upshifts"
        );
        let short_shifted = make_lmu_shift_lap(7200.0);
        assert!(
            prof.update_lap(&short_shifted, false, true),
            "short-shifting 600 RPM early across neutral-gap LMU shifts must set observed_short_shift"
        );
    }

    #[test]
    fn short_shift_requires_median_drop_not_three_outlier_shifts() {
        let mut prof = ShortShiftProfile::new();
        let make_lap = |rpms: &[f64]| {
            let mut out = Vec::new();
            let mut t = 0.0;
            let mut d = 10.0;
            let dt = 0.05;
            for &rpm in rpms {
                out.push(sample_at(t, d, 55.0, 1.0, 0.0, 0.0, 3, rpm, 50.0, 0.8));
                t += dt;
                d += 55.0 * dt;
                out.push(sample_at(
                    t,
                    d,
                    56.0,
                    1.0,
                    0.0,
                    0.0,
                    4,
                    rpm - 1200.0,
                    50.0,
                    0.8,
                ));
                t += dt;
                d += 56.0 * dt;
            }
            out
        };
        let baseline_lap = make_lap(&[7800.0; 20]);
        assert!(!prof.update_lap(&baseline_lap, false, true));

        // 16 normal push shifts at 7800 RPM + 4 low traffic/kerb shifts at 7200 RPM:
        // median drop is 0 RPM, so this normal push lap must NOT be flagged as short-shifting.
        let mut mixed = vec![7800.0; 16];
        mixed.extend([7200.0; 4]);
        let mixed_lap = make_lap(&mixed);
        assert!(
            !prof.update_lap(&mixed_lap, false, true),
            "normal push lap with only 4 outlier low shifts out of 20 (median drop 0 RPM) must not flag short-shifting"
        );
    }

    #[test]
    fn plateau_knee_ignores_quantized_ve_jitter_on_flat_plateau() {
        // Simulate LMU 100/255 (~0.392157%) quantized virtual energy over a flat 6750-7750 RPM
        // plateau at true 0.051 %/s: early/mid-race bins accumulate integer VE quanta where a bin
        // with 3 ticks vs 5 ticks looks >5% lower purely from integer quantization jitter.
        let q = 100.0 / 255.0;
        let mut prof = ShortShiftProfile::new();
        let make_quantized_lap = |seed_offset: f64| {
            let mut out = Vec::new();
            let mut t = 0.0;
            let mut d = 0.0;
            let mut true_ve = 95.0 - seed_offset;
            let dt = 0.05;
            // Spend ~2.5 s per bin across flat plateau 6750..=7750 at identical 0.051 %/s rate.
            for &rpm in &[6800.0, 7050.0, 7300.0, 7550.0, 7800.0] {
                for _ in 0..50 {
                    let quant_ve = (true_ve / q).floor() * q / 100.0;
                    out.push(sample_at(t, d, 70.0, 1.0, 0.0, 0.0, 6, rpm, 50.0, quant_ve));
                    t += dt;
                    d += 70.0 * dt;
                    true_ve -= 0.051 * dt;
                }
            }
            out
        };
        for lap in 0..6 {
            let samples = make_quantized_lap(lap as f64 * 0.17);
            prof.update_lap(&samples, true, true);
            assert_eq!(
                prof.plateau_knee_rpm(),
                None,
                "flat quantized VE plateau must not emit a false knee on lap {}",
                lap + 1
            );
        }

        // Realistic gear-sweep test: 27 short RPM sweeps per lap through a flat 6750-7750 RPM VE
        // plateau at 20 Hz (`q = 100/255`) across 15 independent starting phases. Because integer
        // VE ticks land randomly across bins, quantization noise grows as `sqrt(N)` rather than ±1
        // total quantum; a naive ±1-quantum gate triggers false knees on >50% of runs.
        let mut false_knees = 0_u32;
        for seed in 0..15_u32 {
            let mut swept = ShortShiftProfile::new();
            let mut true_ve = 99.0 - f64::from(seed) * (q / 15.0);
            let mut t = 0.0_f64;
            let mut d = 0.0_f64;
            let dt = 0.05;
            let mut state = 0x9e37_79b9_u32.wrapping_mul(seed + 1);
            for _lap in 0..10_u32 {
                let mut out = Vec::new();
                for _sweep in 0..27_u32 {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    let steps = 16 + ((state >> 16) % 13);
                    for k in 0..steps {
                        let frac = k as f64 / steps as f64;
                        let rpm = 6750.0 + frac * 1150.0;
                        let quant_ve = (true_ve / q).floor() * q / 100.0;
                        out.push(sample_at(t, d, 70.0, 1.0, 0.0, 0.0, 5, rpm, 50.0, quant_ve));
                        t += dt;
                        d += 70.0 * dt;
                        true_ve -= 0.051 * dt;
                    }
                }
                swept.update_lap(&out, true, true);
            }
            if swept.plateau_knee_rpm().is_some() {
                false_knees += 1;
            }
        }
        assert_eq!(
            false_knees, 0,
            "swept flat quantized VE plateau emitted false knees on {false_knees}/15 runs"
        );
    }

    #[test]
    fn observed_coast_save_pct_uses_push_equivalent_denominator() {
        // 2.0 s straight-line coast at wot_burn_rate = 0.05 -> saved = 0.10.
        // Observed lap_burn = 0.90 -> push-equivalent burn = 1.00 -> true save = 10.0%
        // (NOT 100 * 0.10 / 0.90 = 11.11%).
        let mut samples = Vec::new();
        for i in 0..=20 {
            let t = i as f64 * 0.1;
            let d = 100.0 + i as f64 * 6.0;
            samples.push(sample_at(t, d, 60.0, 0.0, 0.0, 0.0, 5, 6500.0, 50.0, 0.8));
        }
        let pct = observed_coast_save_pct(&samples, &[], 0.05, 0.90)
            .expect("coast save pct must be computed");
        assert!(
            (pct - 10.0).abs() < 0.05,
            "expected push-equivalent 10.0% save (saved / (lap_burn + saved)), got {pct:.4}%"
        );
    }

    #[test]
    fn zones_for_target_never_emits_zero_meter_lift_cue() {
        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 1.7,
                    dt_ideal_s: 0.08,
                    dt_fixed_s: 0.16,
                },
            ],
            s_max: 1.7,
            ranked_zones: vec![
                RankedZone {
                    turn_index: 1,
                    name: "Turn 1".into(),
                    brake_start_m: 900.0,
                    max_lift_m: 100.0,
                    max_save_pct: 1.0,
                    best_cost_s_per_pct: 0.03,
                    steps: vec![LiftStep {
                        lift_m: 100.0,
                        save_pct: 1.0,
                        dt_ideal_s: 0.03,
                        dt_fixed_s: 0.06,
                    }],
                },
                RankedZone {
                    turn_index: 2,
                    name: "Turn 2".into(),
                    brake_start_m: 2000.0,
                    max_lift_m: 25.0,
                    max_save_pct: 0.70,
                    best_cost_s_per_pct: 0.05,
                    steps: vec![LiftStep {
                        lift_m: 25.0,
                        save_pct: 0.70,
                        dt_ideal_s: 0.035,
                        dt_fixed_s: 0.07,
                    }],
                },
            ],
            uses_energy: false,
            lap_burn: 3.5,
            wot_burn_rate: 0.05,
        };
        // Remainder on Turn 2 is 0.06% (> 0.05% threshold) -> frac = 0.06 / 0.70 -> lift = 2.14 m,
        // which rounds to 0 m. `zones_for_target` must filter out any cue rounding to < 5 m.
        let cues = profile.zones_for_target(1.06);
        assert!(!cues.is_empty());
        for cue in &cues {
            assert!(
                cue.lift_m >= 5.0,
                "zones_for_target must never emit a 0 m lift cue: {cues:?}"
            );
        }
    }

    #[test]
    fn zones_for_target_allocates_within_top_three_zones_to_hit_target() {
        let make_zone = |turn_index: usize, name: &str, cost: f64| RankedZone {
            turn_index,
            name: name.into(),
            brake_start_m: turn_index as f64 * 600.0,
            max_lift_m: 150.0,
            max_save_pct: 3.0,
            best_cost_s_per_pct: cost,
            steps: vec![
                LiftStep {
                    lift_m: 25.0,
                    save_pct: 0.6,
                    dt_ideal_s: 0.6 * 0.6 * cost,
                    dt_fixed_s: 0.6 * 0.6 * cost * 1.5,
                },
                LiftStep {
                    lift_m: 50.0,
                    save_pct: 1.2,
                    dt_ideal_s: 1.2 * 1.2 * cost,
                    dt_fixed_s: 1.2 * 1.2 * cost * 1.5,
                },
                LiftStep {
                    lift_m: 100.0,
                    save_pct: 2.2,
                    dt_ideal_s: 2.2 * 2.2 * cost,
                    dt_fixed_s: 2.2 * 2.2 * cost * 1.5,
                },
                LiftStep {
                    lift_m: 150.0,
                    save_pct: 3.0,
                    dt_ideal_s: 3.0 * 3.0 * cost,
                    dt_fixed_s: 3.0 * 3.0 * cost * 1.5,
                },
            ],
        };
        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 18.0,
                    dt_ideal_s: 1.5,
                    dt_fixed_s: 2.5,
                },
            ],
            s_max: 18.0,
            ranked_zones: vec![
                make_zone(1, "Inner Loop", 0.012),
                make_zone(2, "The Ninety", 0.015),
                make_zone(3, "The Heel", 0.020),
                make_zone(4, "Turn 11", 0.024),
                make_zone(5, "The Chute", 0.028),
                make_zone(6, "The Toe", 0.035),
            ],
            uses_energy: true,
            lap_burn: 4.4,
            wot_burn_rate: 0.08,
        };

        let cues = profile.zones_for_target(4.0);
        assert!(
            cues.len() <= 3,
            "zones_for_target must allocate across at most 3 spoken zones: {cues:?}"
        );
        let sum_pct: f64 = cues.iter().map(|c| c.save_pct).sum();
        assert!(
            sum_pct >= 3.9,
            "top 3 spoken zones must sum to the 4.0% target (not truncate after spreading across 6 zones): sum={sum_pct:.2}% cues={cues:?}"
        );
    }
}
