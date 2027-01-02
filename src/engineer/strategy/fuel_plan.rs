//! Single published fuel plan owned by the strategy engine.
//!
//! Combines calibrated push burn, integer Monte Carlo remaining-lap distribution (`nominal` +
//! `extra_lap_prob`), driver strategy orders, and push-burn exit fill into one structure consumed
//! by `stint now`, `autopit`, `FuelSaveTracker`, and the one-row `fuel_plan_now` SQLite table.

use super::orders::{DriverStrategyOrders, StintFuelSchedule, StintFuelTarget, effective_burn};
use crate::engineer::tool::{LeaveLevel, ToFinish};

/// Share of simulated races needing an extra lap above which `stint now` surfaces borderline risk.
pub const BORDERLINE_EXTRA_LAP_DISPLAY_PROB: f64 = 0.10;
/// Share of simulated races needing an extra lap above which `autopit` sizes exit fill for +1 lap.
pub const EXTRA_LAP_FILL_PROB: f64 = 0.15;

/// Strategy-owned fuel/VE outlook at a search root, paired with live fuel level at read time.
#[derive(Clone, Debug, PartialEq)]
pub struct FuelPlan {
    pub at_s: f64,
    pub root_lap: u32,
    pub root_pit_stops: u32,
    pub uses_energy: bool,
    pub tank_capacity: f64,
    pub margin_laps: f64,
    /// Calibrated push burn per lap (L/lap or % VE/lap) — never contaminated by saving laps.
    pub push_burn: f64,
    /// Planned burn per lap for the next stint after a stop (push burn for `Auto`/`Push`, or
    /// opening-phase burn for multi-phase next-stint schedules; exit fills integrate per-lap).
    pub next_stint_burn: f64,
    /// Full planned schedule for the next stint after a stop, used to integrate exit fill levels.
    pub next_stint_schedule: StintFuelSchedule,
    /// Median integer remaining laps from the start of `root_lap` across simulated races.
    pub nominal_laps_to_flag: u32,
    /// High-quantile integer remaining laps (smallest lap count exceeded in < 15% of races),
    /// used to size pit-stop exit fuel safely even under mixed dry/rain forecasts.
    pub fill_laps_to_flag: u32,
    /// Share of simulated races (`0.0..=1.0`) requiring more than `nominal_laps_to_flag` laps.
    pub extra_lap_prob: f64,
    pub nominal_target_burn: f64,
    pub nominal_save_pct: f64,
    pub extra_lap_target_burn: f64,
    pub extra_lap_save_pct: f64,
    pub active_target: StintFuelTarget,
    /// Leave-with level when boxing at the end of `root_lap`, sized at `next_stint_burn`,
    /// covering `fill_laps_to_flag` plus `margin_laps`, capped at `tank_capacity`.
    pub exit_level_to_finish: Option<f64>,
}

/// Inputs required to construct a [`FuelPlan`] from a search root and its simulated race outcomes.
pub struct FuelPlanInput<'a> {
    pub at_s: f64,
    pub root_lap: u32,
    pub root_stint_start_lap: u32,
    pub root_pit_stops: u32,
    pub uses_energy: bool,
    pub tank_capacity: f64,
    pub push_burn: f64,
    pub live_level: f64,
    pub lap_fraction: f64,
    /// Remaining integer laps from the start of `root_lap` across simulated races.
    pub simulated_remaining_laps: &'a [u32],
    pub orders: &'a DriverStrategyOrders,
    pub is_final_stint: bool,
    pub is_next_stint_final: bool,
    pub default_margin_laps: f64,
}

fn target_burn_and_save_pct(live_level: f64, push_burn: f64, remaining_laps: f64) -> (f64, f64) {
    if !live_level.is_finite()
        || live_level < 0.0
        || !push_burn.is_finite()
        || push_burn <= 0.0
        || !remaining_laps.is_finite()
        || remaining_laps <= 1e-6
    {
        return (push_burn.max(0.0), 0.0);
    }
    let allowed = live_level / remaining_laps;
    if allowed >= push_burn {
        (push_burn, 0.0)
    } else {
        let save_pct = ((1.0 - allowed / push_burn) * 100.0).clamp(0.0, 100.0);
        (allowed, save_pct)
    }
}

impl FuelPlan {
    pub fn build(input: FuelPlanInput<'_>) -> Option<Self> {
        if !input.push_burn.is_finite()
            || input.push_burn <= 0.0
            || !input.tank_capacity.is_finite()
            || input.tank_capacity <= 0.0
            || input.simulated_remaining_laps.is_empty()
        {
            return None;
        }
        let mut sorted = input.simulated_remaining_laps.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        // Median integer lap count so minority wet/dry tails do not distort the nominal race length.
        let nominal_laps_to_flag = sorted[(n - 1) / 2];
        let extra_count = sorted.iter().filter(|&&l| l > nominal_laps_to_flag).count();
        let extra_lap_prob = extra_count as f64 / n as f64;
        // Smallest lap count exceeded in strictly fewer than EXTRA_LAP_FILL_PROB (15%) of races.
        let fill_laps_to_flag = sorted
            .iter()
            .copied()
            .find(|&l| {
                (sorted.iter().filter(|&&x| x > l).count() as f64 / n as f64) < EXTRA_LAP_FILL_PROB
            })
            .unwrap_or(sorted[n - 1]);

        let frac = input.lap_fraction.clamp(0.0, 1.0);
        let rem_nom = (f64::from(nominal_laps_to_flag) - frac).max(0.0);
        let extra_delta = fill_laps_to_flag.saturating_sub(nominal_laps_to_flag).max(1);
        let rem_extra = rem_nom + f64::from(extra_delta);
        let (nominal_target_burn, nominal_save_pct) =
            target_burn_and_save_pct(input.live_level, input.push_burn, rem_nom);
        let (extra_lap_target_burn, extra_lap_save_pct) =
            target_burn_and_save_pct(input.live_level, input.push_burn, rem_extra);

        let margin_laps = input
            .orders
            .fuel_margin_laps
            .filter(|m| m.is_finite() && *m >= 0.0)
            .unwrap_or(input.default_margin_laps);

        let current_stint = input.root_pit_stops.saturating_add(1);
        let root_stint_lap = input
            .root_lap
            .saturating_sub(input.root_stint_start_lap.max(1))
            .saturating_add(1);
        let (_, active_target) = input.orders.resolve_target_at(
            current_stint,
            input.root_lap,
            root_stint_lap,
            input.is_final_stint,
        );
        let next_stint_schedule = input
            .orders
            .resolve_stint_schedule(current_stint.saturating_add(1), input.is_next_stint_final)
            .clone();
        let next_stint_burn = effective_burn(next_stint_schedule.resolve_at(1, 1).1, input.push_burn);

        let mut plan = Self {
            at_s: input.at_s,
            root_lap: input.root_lap,
            root_pit_stops: input.root_pit_stops,
            uses_energy: input.uses_energy,
            tank_capacity: input.tank_capacity,
            margin_laps,
            push_burn: input.push_burn,
            next_stint_burn,
            next_stint_schedule,
            nominal_laps_to_flag,
            fill_laps_to_flag,
            extra_lap_prob,
            nominal_target_burn,
            nominal_save_pct,
            extra_lap_target_burn,
            extra_lap_save_pct,
            active_target,
            exit_level_to_finish: None,
        };
        plan.exit_level_to_finish = plan.live_exit_level_to_finish(input.root_lap);
        Some(plan)
    }

    /// Leave-with level when boxing at the end of `current_lap`, advancing by
    /// `current_lap - root_lap` so lap-end top-ups and lap-0 calls stay exact across lap rollovers.
    pub fn live_exit_level_to_finish(&self, current_lap: u32) -> Option<f64> {
        let elapsed = current_lap.saturating_sub(self.root_lap);
        let laps_after_stop = self
            .fill_laps_to_flag
            .saturating_sub(elapsed)
            .saturating_sub(1);
        if laps_after_stop == 0 {
            Some(0.0)
        } else {
            let (laps_burn, final_lap_burn) =
                self.next_stint_schedule
                    .integrate_burn(1, laps_after_stop, self.push_burn);
            let raw = laps_burn + self.margin_laps * final_lap_burn;
            raw.is_finite()
                .then(|| raw.clamp(0.0, self.tank_capacity))
        }
    }

    /// Whether this published plan still matches the live race state (same stint, non-regressing
    /// lap and session clock). Rejects stale plans from an earlier stint or previous race session
    /// during the window before the strategy worker clears `published.fuel_plan`.
    pub fn matches_live(&self, pit_stops: u32, lap: u32, session_time_s: f64) -> bool {
        self.root_pit_stops == pit_stops
            && lap >= self.root_lap
            && session_time_s.is_finite()
            && session_time_s >= self.at_s - 1.0
    }

    /// Remaining nominal laps from `(current_lap, lap_fraction)`, keeping progress live even if
    /// the root is up to a lap old.
    pub fn live_nominal_laps_remaining(&self, current_lap: u32, lap_fraction: f64) -> f64 {
        let elapsed = current_lap.saturating_sub(self.root_lap);
        let frac = if lap_fraction.is_finite() {
            lap_fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        (f64::from(self.nominal_laps_to_flag) - f64::from(elapsed) - frac).max(0.0)
    }

    /// Live push-burn margin in laps relative to nominal laps to the chequered flag.
    pub fn live_margin_laps(&self, current_level: f64, current_lap: u32, lap_fraction: f64) -> f64 {
        let rem = self.live_nominal_laps_remaining(current_lap, lap_fraction);
        if !current_level.is_finite() || self.push_burn <= 0.0 {
            return -rem;
        }
        current_level / self.push_burn - rem
    }

    /// Builds a [`ToFinish`] leave-with target for `autopit` on `current_lap` without querying the
    /// derived thread.
    pub fn live_to_finish(&self, current_lap: u32) -> ToFinish {
        let level = self
            .live_exit_level_to_finish(current_lap)
            .map(|leave| LeaveLevel {
                leave,
                per_lap: self.next_stint_burn,
            });
        if self.uses_energy {
            ToFinish {
                fuel_l: None,
                energy_pct: level,
            }
        } else {
            ToFinish {
                fuel_l: level,
                energy_pct: None,
            }
        }
    }

    /// Formats the `stint now:` clause for `STRATEGY_NOW` so prompts never contradict the search.
    pub fn stint_now_text(
        &self,
        current_level: f64,
        current_lap: u32,
        lap_fraction: f64,
    ) -> String {
        let (kind, unit) = if self.uses_energy {
            ("VE", "%")
        } else {
            ("fuel", " L")
        };
        let laps_left = if current_level.is_finite() && self.push_burn > 0.0 {
            (current_level / self.push_burn).max(0.0)
        } else {
            0.0
        };
        let rem_nom = self.live_nominal_laps_remaining(current_lap, lap_fraction);
        let margin = self.live_margin_laps(current_level, current_lap, lap_fraction);
        let extra_delta = self
            .fill_laps_to_flag
            .saturating_sub(self.nominal_laps_to_flag)
            .max(1);
        let (_, live_nom_save) = target_burn_and_save_pct(current_level, self.push_burn, rem_nom);
        let (_, live_extra_save) = target_burn_and_save_pct(
            current_level,
            self.push_burn,
            rem_nom + f64::from(extra_delta),
        );

        let mut parts = vec![format!(
            "{kind} {:.2}{unit}/lap (push), {laps_left:.1} laps left",
            self.push_burn
        )];
        let mut flag = format!("to the flag {rem_nom:.1} laps");
        if margin >= 0.0 {
            flag.push_str(&format!(": enough, {margin:.1} laps spare"));
        } else {
            flag.push_str(&format!(
                ": {:.1} laps short ({live_nom_save:.1}% save)",
                -margin
            ));
        }
        if self.extra_lap_prob >= BORDERLINE_EXTRA_LAP_DISPLAY_PROB {
            let lap_word = if extra_delta == 1 { "lap" } else { "laps" };
            flag.push_str(&format!(
                "; borderline +{extra_delta} {lap_word} ({:.0}%): {live_extra_save:.1}% save",
                self.extra_lap_prob * 100.0
            ));
        }
        if let Some(exit) = self.live_exit_level_to_finish(current_lap) {
            flag.push_str(&format!(", box end of lap leaves with {exit:.1}{unit}"));
        }
        parts.push(flag);
        parts.join(" | ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borderline_race_reports_both_nominal_and_extra_lap_targets_without_cliff() {
        let mut rem = vec![15_u32; 65];
        rem.extend(vec![16_u32; 35]);
        let orders = DriverStrategyOrders::default();
        let plan = FuelPlan::build(FuelPlanInput {
            at_s: 4000.0,
            root_lap: 42,
            root_stint_start_lap: 25,
            root_pit_stops: 1,
            uses_energy: false,
            tank_capacity: 75.0,
            push_burn: 2.60,
            live_level: 37.7,
            lap_fraction: 0.0,
            simulated_remaining_laps: &rem,
            orders: &orders,
            is_final_stint: true,
            is_next_stint_final: true,
            default_margin_laps: 0.5,
        })
        .expect("FuelPlan must build");

        assert_eq!(plan.nominal_laps_to_flag, 15);
        assert!((plan.extra_lap_prob - 0.35).abs() < 1e-6);
        assert!(
            (plan.nominal_save_pct - 3.333).abs() < 0.15,
            "{}",
            plan.nominal_save_pct
        );
        assert!(
            (plan.extra_lap_save_pct - 9.375).abs() < 0.15,
            "{}",
            plan.extra_lap_save_pct
        );
        // Boxing at end of L42 leaves 14 nominal + 1 extra (prob 0.35 >= 0.15) + 0.5 margin = 15.5 * 2.60 = 40.3 L
        let exit = plan.exit_level_to_finish.expect("exit fill");
        assert!((exit - 40.3).abs() < 0.2, "got {exit}");

        let text = plan.stint_now_text(37.7, 42, 0.0);
        assert!(text.starts_with("fuel 2.60 L/lap"), "{text}");
        assert!(text.contains("borderline"), "{text}");
        assert!(text.contains("35%"), "{text}");
    }

    #[test]
    fn exit_fill_uses_next_stint_push_burn_even_when_current_stint_is_saving() {
        let rem = vec![26_u32; 100]; // lap 30 in progress + 25 full laps after box
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(1, StintFuelTarget::SavePct(6.0).into());
        let plan = FuelPlan::build(FuelPlanInput {
            at_s: 3000.0,
            root_lap: 30,
            root_stint_start_lap: 1,
            root_pit_stops: 0,
            uses_energy: false,
            tank_capacity: 75.0,
            push_burn: 2.60,
            live_level: 3.0,
            lap_fraction: 0.5,
            simulated_remaining_laps: &rem,
            orders: &orders,
            is_final_stint: false,
            is_next_stint_final: true,
            default_margin_laps: 0.5,
        })
        .expect("FuelPlan must build");

        // 25 laps after box + 0.5 margin = 25.5 * 2.60 = 66.3 L (NOT 25.5 * 2.444 = 62.3 L).
        let exit = plan.exit_level_to_finish.expect("exit fill");
        assert!((exit - 66.3).abs() < 0.2, "got {exit}");
        let tf = plan.live_to_finish(30);
        assert!((tf.fuel_l.unwrap().leave - 66.3).abs() < 0.2);
        assert!((tf.fuel_l.unwrap().per_lap - 2.60).abs() < 1e-6);
    }

    #[test]
    fn mixed_weather_spread_sizes_fill_from_high_quantile_and_advances_on_lap_rollover() {
        let orders = DriverStrategyOrders::default();
        // 20% rain (21 laps), 80% dry (24 laps): likely race is 24 laps, NOT 21.
        let mut dry_likely = vec![21_u32; 20];
        dry_likely.extend(vec![24_u32; 80]);
        let plan_dry = FuelPlan::build(FuelPlanInput {
            at_s: 2000.0,
            root_lap: 20,
            root_stint_start_lap: 1,
            root_pit_stops: 0,
            uses_energy: false,
            tank_capacity: 100.0,
            push_burn: 2.60,
            live_level: 55.0,
            lap_fraction: 0.0,
            simulated_remaining_laps: &dry_likely,
            orders: &orders,
            is_final_stint: false,
            is_next_stint_final: true,
            default_margin_laps: 1.0,
        })
        .unwrap();
        assert_eq!(plan_dry.nominal_laps_to_flag, 24);
        // 23 laps after stop + 1.0 margin = 24.0 * 2.60 = 62.4 L
        assert!(
            (plan_dry.exit_level_to_finish.unwrap() - 62.4).abs() < 0.2,
            "mixed dry-likely fill must cover 24 dry laps, got {:?}",
            plan_dry.exit_level_to_finish
        );

        // 75% rain (21 laps), 5% (22), 20% dry (24): nominal is 21, but 20% >= 15% need 24 laps!
        let mut rain_likely = vec![21_u32; 75];
        rain_likely.extend(vec![22_u32; 5]);
        rain_likely.extend(vec![24_u32; 20]);
        let plan_rain = FuelPlan::build(FuelPlanInput {
            at_s: 2000.0,
            root_lap: 20,
            root_stint_start_lap: 1,
            root_pit_stops: 0,
            uses_energy: false,
            tank_capacity: 100.0,
            push_burn: 2.60,
            live_level: 55.0,
            lap_fraction: 0.0,
            simulated_remaining_laps: &rain_likely,
            orders: &orders,
            is_final_stint: false,
            is_next_stint_final: true,
            default_margin_laps: 1.0,
        })
        .unwrap();
        assert_eq!(plan_rain.nominal_laps_to_flag, 21);
        assert!(
            (plan_rain.exit_level_to_finish.unwrap() - 62.4).abs() < 0.2,
            "fill must use 85th-percentile 24 laps (not nominal+1 = 22), got {:?}",
            plan_rain.exit_level_to_finish
        );
        let text_l20 = plan_rain.stint_now_text(55.0, 20, 0.0);
        assert!(
            text_l20.contains("+3 laps"),
            "3-lap spread must not claim +1 lap: {text_l20}"
        );

        // Rolling over to lap 21 before a new root publishes must advance exit fuel by 1 lap:
        // 22 laps after stop + 1.0 margin = 23.0 * 2.60 = 59.8 L.
        let text_l21 = plan_rain.stint_now_text(52.4, 21, 0.0);
        assert!(
            text_l21.contains("59.8 L"),
            "exit fuel must decrement on lap rollover (expected 59.8 L): {text_l21}"
        );
    }

    #[test]
    fn matches_live_rejects_stale_stint_lap_and_session_rollbacks() {
        let orders = DriverStrategyOrders::default();
        let rem = vec![15_u32; 50];
        let plan = FuelPlan::build(FuelPlanInput {
            at_s: 3000.0,
            root_lap: 30,
            root_stint_start_lap: 16,
            root_pit_stops: 1,
            uses_energy: false,
            tank_capacity: 75.0,
            push_burn: 2.60,
            live_level: 39.0,
            lap_fraction: 0.2,
            simulated_remaining_laps: &rem,
            orders: &orders,
            is_final_stint: true,
            is_next_stint_final: true,
            default_margin_laps: 0.5,
        })
        .unwrap();
        assert!(plan.matches_live(1, 30, 3000.0));
        assert!(plan.matches_live(1, 31, 3095.0));
        assert!(plan.matches_live(1, 30, 2999.5)); // small clock jitter tolerance
        assert!(!plan.matches_live(2, 31, 3100.0)); // completed pit stop
        assert!(!plan.matches_live(0, 30, 3000.0)); // earlier stint / new race
        assert!(!plan.matches_live(1, 1, 3005.0)); // lap rolled back (new race)
        assert!(!plan.matches_live(1, 30, 100.0)); // session clock rolled back (new race)
        assert!(!plan.matches_live(1, 30, f64::NAN));
    }

    #[test]
    fn exit_fill_integrates_multi_phase_next_stint_schedule() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};
        let rem = vec![21_u32; 50]; // 1 lap in progress + 20 full post-stop laps
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            2,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(10.0),
                    bound: Some(PhaseBound::StintLaps(10)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let plan = FuelPlan::build(FuelPlanInput {
            at_s: 2000.0,
            root_lap: 25,
            root_stint_start_lap: 1,
            root_pit_stops: 0,
            uses_energy: false,
            tank_capacity: 75.0,
            push_burn: 2.5,
            live_level: 3.0,
            lap_fraction: 0.5,
            simulated_remaining_laps: &rem,
            orders: &orders,
            is_final_stint: false,
            is_next_stint_final: true,
            default_margin_laps: 0.5,
        })
        .expect("FuelPlan must build");

        let expected = 10.0 * 2.25 + 10.0 * 2.5 + 0.5 * 2.5;
        let exit = plan.exit_level_to_finish.expect("exit fill");
        assert!(
            (exit - expected).abs() < 1e-6,
            "got {exit:.4}, expected {expected:.4}"
        );
    }
}
