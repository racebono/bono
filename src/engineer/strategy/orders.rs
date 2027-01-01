//! Engine-native driver strategy orders (`adjust_strategy`): per-stint fuel targets,
//! fuel margin overrides, aero-damage residual suppression, stop-lap pins, and compound
//! preferences that feed directly into `SearchSession`, `Simulator`, `calibration`, and
//! `derived` without a background LLM loop.

use super::Compound;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Driver-stated constraints and overrides read directly by the strategy engine.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DriverStrategyOrders {
    /// Per-stint fuel targets keyed by absolute 1-based race stint number
    /// (`stint = our_pit_stops + 1`: stint 1 = start, stint 2 = after 1st stop, ...).
    /// Entries with `stint < current_stint` clear automatically on `OurStopFinished`.
    pub stint_fuel: BTreeMap<u32, StintFuelTarget>,
    /// Optional target for the final stint of the race (e.g. `Some(StintFuelTarget::Push)`
    /// for "save early so I can push the final stint"), evaluated when `stint_fuel` has no
    /// explicit entry for that stint. Race-scoped.
    pub final_stint_fuel: Option<StintFuelTarget>,
    /// Fallback target for all other stints not in `stint_fuel` (defaults to
    /// `Auto { max_save_pct: None }`). Race-scoped.
    pub default_fuel: StintFuelTarget,
    /// Race-scoped minimum fuel/VE margin in laps (overrides `FUEL_MARGIN_LAPS`,
    /// `TO_FLAG_FILL_MARGIN_LAPS` / `TO_FINISH_MARGIN_LAPS`, and PR 2's 0.25-lap save cushion).
    pub fuel_margin_laps: Option<f64>,
    /// Zero `damage_residual_s` ("that loss was traffic, not aero damage").
    /// Stores `(body_severity, parts_detached)` observed when set; clears automatically on
    /// `OurStopFinished` OR if live `(body_severity, parts_detached)` worsens.
    pub ignore_damage_pace_loss: Option<(u32, bool)>,
    /// Stint-scoped pit lap constraint (`MinLap(u32)` / `ExactLap(u32)`). Clears on
    /// `OurStopFinished`.
    pub stop_lap: Option<StopLapOrder>,
    /// Stint-scoped compound constraint (`Prefer(Compound)` / `Avoid(Compound)` / `AvoidWet`).
    /// Clears on `OurStopFinished`.
    pub compound_preference: Option<CompoundOrder>,
    /// Race-scoped confirmation adopting Bono's live fuel-saving plan across stints without
    /// pinning a fixed percentage. Explicit per-stint `Push`/`SavePct`/`TargetBurn` orders still
    /// take precedence. Persists across `on_pit_stop_finished`; ends when Bono calls off the save.
    #[serde(default)]
    pub accept_save_plan: bool,
}

/// Fuel target for one race stint.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum StintFuelTarget {
    /// Engine optimizes fuel saving up to `max_save_pct` (`None` = profile `s_max`).
    Auto { max_save_pct: Option<f64> },
    /// Explicit per-lap usage target in primary resource units (% VE/lap or L/lap).
    TargetBurn(f64),
    /// Explicit percentage reduction below push burn (0..100).
    SavePct(f64),
    /// Flat-out push (0% saving).
    Push,
}

impl Default for StintFuelTarget {
    fn default() -> Self {
        Self::Auto { max_save_pct: None }
    }
}

/// Stint-scoped pit stop timing constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopLapOrder {
    /// Do not pit before the end of this lap unless safety overrides.
    MinLap(u32),
    /// Pit at the end of this exact lap unless safety overrides.
    ExactLap(u32),
}

/// Stint-scoped tyre compound preference or veto.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompoundOrder {
    Prefer(Compound),
    Avoid(Compound),
    AvoidWet,
}

impl DriverStrategyOrders {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Resolves the effective fuel target for 1-based race stint `stint`.
    /// Precedence: explicit `stint_fuel[stint]` -> `final_stint_fuel` (if `is_final_stint`)
    /// -> `default_fuel`.
    pub fn resolve_stint_target(&self, stint: u32, is_final_stint: bool) -> StintFuelTarget {
        if let Some(&target) = self.stint_fuel.get(&stint) {
            return target;
        }
        if is_final_stint
            && let Some(target) = self.final_stint_fuel
        {
            return target;
        }
        self.default_fuel
    }

    /// Clears stint-scoped orders after completing a pit stop into `new_stint` (`our_pit_stops + 1`).
    /// Later explicit `stint_fuel` entries (`>= new_stint`) and race-scoped settings persist.
    pub fn on_pit_stop_finished(&mut self, new_stint: u32) {
        self.stint_fuel.retain(|&stint, _| stint >= new_stint);
        self.stop_lap = None;
        self.compound_preference = None;
        self.ignore_damage_pace_loss = None;
    }

    /// Clears `ignore_damage_pace_loss` automatically if observed damage worsens beyond the
    /// `(body_severity, parts_detached)` snapshot recorded when the order was set.
    /// Returns `true` when the order was cleared.
    pub fn on_damage_observed(&mut self, body: u32, parts_detached: bool) -> bool {
        let Some((saved_body, saved_parts)) = self.ignore_damage_pace_loss else {
            return false;
        };
        if body > saved_body || (parts_detached && !saved_parts) {
            self.ignore_damage_pace_loss = None;
            true
        } else {
            false
        }
    }

    /// Compact one-line summary for `DRIVER_PLAN` in telemetry snapshots; `None` when all orders
    /// are at their defaults.
    pub fn snapshot_line(&self, current_stint: u32) -> Option<String> {
        if self.is_default() {
            return None;
        }
        let mut parts = Vec::new();
        parts.push(format!("stint_now={current_stint}"));
        for (&stint, &target) in &self.stint_fuel {
            parts.push(format!("stint {stint}: {}", target_text(target)));
        }
        if let Some(target) = self.final_stint_fuel {
            parts.push(format!("final stint: {}", target_text(target)));
        }
        if self.default_fuel != StintFuelTarget::default() {
            parts.push(format!("default: {}", target_text(self.default_fuel)));
        }
        if let Some(margin) = self.fuel_margin_laps {
            parts.push(format!("fuel margin {margin:.2} laps"));
        }
        if self.ignore_damage_pace_loss.is_some() {
            parts.push("ignore bodywork damage pace loss".into());
        }
        if let Some(stop_lap) = self.stop_lap {
            match stop_lap {
                StopLapOrder::MinLap(lap) => parts.push(format!("no pit before L{lap}")),
                StopLapOrder::ExactLap(lap) => parts.push(format!("box L{lap}")),
            }
        }
        if let Some(pref) = &self.compound_preference {
            match pref {
                CompoundOrder::Prefer(c) => parts.push(format!("prefer {}", c.name)),
                CompoundOrder::Avoid(c) => parts.push(format!("avoid {}", c.name)),
                CompoundOrder::AvoidWet => parts.push("avoid wet tyres".into()),
            }
        }
        if self.accept_save_plan {
            parts.push("accept save plan".into());
        }
        Some(parts.join(" | "))
    }
}

/// Effective burn per lap in PR 1 for `target` relative to `base_burn`:
/// - `TargetBurn(b)` uses `b` directly when positive and finite.
/// - `SavePct(pct)` scales `base_burn` down by `pct%`.
/// - `Auto` / `Push` keep `base_burn` unchanged in PR 1.
pub fn effective_burn(target: StintFuelTarget, base_burn: f64) -> f64 {
    match target {
        StintFuelTarget::Auto { .. } | StintFuelTarget::Push => base_burn,
        StintFuelTarget::TargetBurn(burn) => {
            if burn.is_finite() && burn > 0.0 {
                burn
            } else {
                base_burn
            }
        }
        StintFuelTarget::SavePct(pct) => {
            if pct.is_finite() && base_burn.is_finite() && base_burn > 0.0 {
                let factor = 1.0 - pct.clamp(0.0, 95.0) / 100.0;
                base_burn * factor
            } else {
                base_burn
            }
        }
    }
}

pub(crate) fn target_text(target: StintFuelTarget) -> String {
    match target {
        StintFuelTarget::Auto { max_save_pct: None } => "auto".into(),
        StintFuelTarget::Auto {
            max_save_pct: Some(max),
        } => format!("auto (max save {max:.1}%)"),
        StintFuelTarget::TargetBurn(burn) => format!("target {burn:.2}/lap"),
        StintFuelTarget::SavePct(pct) => format!("save {pct:.1}%"),
        StintFuelTarget::Push => "push".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stint_scoped_orders_clear_on_stop_while_later_stints_persist() {
        let mut orders = DriverStrategyOrders {
            stint_fuel: BTreeMap::from([
                (1, StintFuelTarget::Push),
                (2, StintFuelTarget::TargetBurn(3.3)),
                (3, StintFuelTarget::Push),
            ]),
            final_stint_fuel: Some(StintFuelTarget::Push),
            default_fuel: StintFuelTarget::Auto {
                max_save_pct: Some(4.0),
            },
            fuel_margin_laps: Some(0.5),
            ignore_damage_pace_loss: Some((2, false)),
            stop_lap: Some(StopLapOrder::ExactLap(25)),
            compound_preference: Some(CompoundOrder::AvoidWet),
            accept_save_plan: true,
        };

        orders.on_pit_stop_finished(2);

        assert!(!orders.stint_fuel.contains_key(&1));
        assert_eq!(
            orders.stint_fuel.get(&2),
            Some(&StintFuelTarget::TargetBurn(3.3))
        );
        assert_eq!(orders.stint_fuel.get(&3), Some(&StintFuelTarget::Push));
        assert_eq!(orders.stop_lap, None);
        assert_eq!(orders.compound_preference, None);
        assert_eq!(orders.ignore_damage_pace_loss, None);
        assert!(orders.accept_save_plan);
        assert_eq!(orders.fuel_margin_laps, Some(0.5));
        assert_eq!(orders.final_stint_fuel, Some(StintFuelTarget::Push));
        assert_eq!(
            orders.default_fuel,
            StintFuelTarget::Auto {
                max_save_pct: Some(4.0),
            }
        );
        assert_eq!(
            orders.resolve_stint_target(2, false),
            StintFuelTarget::TargetBurn(3.3)
        );
        assert_eq!(orders.resolve_stint_target(4, true), StintFuelTarget::Push);
        assert_eq!(
            orders.resolve_stint_target(4, false),
            StintFuelTarget::Auto {
                max_save_pct: Some(4.0),
            }
        );
    }

    #[test]
    fn ignore_damage_clears_on_worse_impact_but_persists_when_unchanged() {
        let mut orders = DriverStrategyOrders {
            ignore_damage_pace_loss: Some((2, false)),
            ..DriverStrategyOrders::default()
        };

        assert!(!orders.on_damage_observed(2, false));
        assert_eq!(orders.ignore_damage_pace_loss, Some((2, false)));

        assert!(orders.on_damage_observed(3, false));
        assert_eq!(orders.ignore_damage_pace_loss, None);

        orders.ignore_damage_pace_loss = Some((2, false));
        assert!(orders.on_damage_observed(2, true));
        assert_eq!(orders.ignore_damage_pace_loss, None);
    }

    #[test]
    fn accept_save_plan_persists_across_pit_stop_and_renders_in_snapshot() {
        let mut orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        assert!(!orders.is_default());
        orders.on_pit_stop_finished(2);
        assert!(orders.accept_save_plan);
        assert!(!orders.is_default());
        let line = orders
            .snapshot_line(2)
            .expect("accept_save_plan must render in snapshot_line");
        assert!(
            line.contains("accept save plan"),
            "snapshot_line should mention accept save plan, got: {line}"
        );
    }
}
