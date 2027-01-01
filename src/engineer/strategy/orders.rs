//! Engine-native driver strategy orders (`adjust_strategy`): per-stint fuel targets,
//! fuel margin overrides, aero-damage residual suppression, stop-lap pins, and compound
//! preferences that feed directly into `SearchSession`, `Simulator`, `calibration`, and
//! `derived` without a background LLM loop.

use super::Compound;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum number of lap-bounded phases allowed inside one stint fuel schedule.
pub const MAX_STINT_FUEL_PHASES: usize = 4;

/// Driver-stated constraints and overrides read directly by the strategy engine.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DriverStrategyOrders {
    /// Per-stint fuel schedules keyed by absolute 1-based race stint number
    /// (`stint = our_pit_stops + 1`: stint 1 = start, stint 2 = after 1st stop, ...).
    /// Entries with `stint < current_stint` clear automatically on `OurStopFinished`.
    pub stint_fuel: BTreeMap<u32, StintFuelSchedule>,
    /// Optional schedule for the final stint of the race (e.g. `Some(StintFuelTarget::Push.into())`
    /// for "save early so I can push the final stint"), evaluated when `stint_fuel` has no
    /// explicit entry for that stint. Race-scoped.
    pub final_stint_fuel: Option<StintFuelSchedule>,
    /// Fallback schedule for all other stints not in `stint_fuel` (defaults to
    /// `Auto { max_save_pct: None }`). Race-scoped.
    pub default_fuel: StintFuelSchedule,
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

/// Fuel target for one race lap / stint phase.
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

/// Lap boundary ending a phase inside a multi-phase stint schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhaseBound {
    /// Exclusive upper bound on 1-based race lap: active while `race_lap < until_lap`;
    /// the next phase starts on `until_lap`.
    UntilRaceLap(u32),
    /// Duration in stint laps (`>= 1`, cumulative across preceding `StintLaps` phases).
    StintLaps(u32),
}

/// One lap-bounded phase inside a multi-phase stint fuel schedule.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FuelPhase {
    pub target: StintFuelTarget,
    /// `Some(bound)` for every phase except the final phase; `None` for the final phase.
    pub bound: Option<PhaseBound>,
}

/// Fuel schedule for one race stint: either a constant target or `1..=4` ordered explicit phases.
#[derive(Clone, Debug, PartialEq)]
pub enum StintFuelSchedule {
    Constant(StintFuelTarget),
    /// Ordered explicit phases (`Push`, `SavePct`, `TargetBurn` only — never `Auto`).
    Phases(Vec<FuelPhase>),
}

impl Default for StintFuelSchedule {
    fn default() -> Self {
        Self::Constant(StintFuelTarget::default())
    }
}

impl From<StintFuelTarget> for StintFuelSchedule {
    fn from(target: StintFuelTarget) -> Self {
        Self::Constant(target)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StintFuelScheduleWire {
    Constant(StintFuelTarget),
    Phases(Vec<FuelPhase>),
}

impl Serialize for StintFuelSchedule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Constant(t) => t.serialize(serializer),
            Self::Phases(phases) => phases.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for StintFuelSchedule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match StintFuelScheduleWire::deserialize(deserializer)? {
            StintFuelScheduleWire::Constant(t) => Ok(Self::Constant(t)),
            StintFuelScheduleWire::Phases(phases) => {
                Self::phases(phases).map_err(serde::de::Error::custom)
            }
        }
    }
}

impl StintFuelSchedule {
    /// Validates and constructs a multi-phase schedule. Enforces `1..=MAX_STINT_FUEL_PHASES`,
    /// explicit-only targets (no `Auto`), and bounds on all phases except the last. Normalizes a
    /// single unbounded phase to [`Self::Constant`].
    pub fn phases(phases: Vec<FuelPhase>) -> Result<Self, String> {
        if phases.is_empty() || phases.len() > MAX_STINT_FUEL_PHASES {
            return Err(format!(
                "phases must contain between 1 and {MAX_STINT_FUEL_PHASES} entries"
            ));
        }
        let mut has_until_lap = false;
        let mut has_stint_laps = false;
        for (idx, phase) in phases.iter().enumerate() {
            if matches!(phase.target, StintFuelTarget::Auto { .. }) {
                return Err("auto mode is only allowed as a whole-stint target, not inside phases".into());
            }
            let is_last = idx + 1 == phases.len();
            match (is_last, phase.bound) {
                (true, Some(_)) => {
                    return Err("the final phase must not specify a lap bound".into());
                }
                (false, None) => {
                    return Err("every phase except the last must specify a lap bound".into());
                }
                (false, Some(PhaseBound::UntilRaceLap(0)))
                | (false, Some(PhaseBound::StintLaps(0))) => {
                    return Err("phase lap bounds must be >= 1".into());
                }
                (false, Some(PhaseBound::UntilRaceLap(_))) => has_until_lap = true,
                (false, Some(PhaseBound::StintLaps(_))) => has_stint_laps = true,
                _ => {}
            }
        }
        if has_until_lap && has_stint_laps {
            return Err("phases cannot mix until_lap and laps bounds".into());
        }
        if phases.len() == 1 {
            return Ok(Self::Constant(phases[0].target));
        }
        Ok(Self::Phases(phases))
    }

    pub fn is_multi_phase(&self) -> bool {
        matches!(self, Self::Phases(p) if p.len() > 1)
    }

    /// Resolves `(phase_idx, target)` active on 1-based `(race_lap, stint_lap)`.
    pub fn resolve_at(&self, race_lap: u32, stint_lap: u32) -> (usize, StintFuelTarget) {
        match self {
            Self::Constant(target) => (0, *target),
            Self::Phases(phases) => {
                let mut stint_end: u32 = 0;
                for (idx, phase) in phases.iter().enumerate() {
                    match phase.bound {
                        Some(PhaseBound::UntilRaceLap(end)) => {
                            if race_lap < end {
                                return (idx, phase.target);
                            }
                        }
                        Some(PhaseBound::StintLaps(dur)) => {
                            stint_end = stint_end.saturating_add(dur);
                            if stint_lap <= stint_end {
                                return (idx, phase.target);
                            }
                        }
                        None => return (idx, phase.target),
                    }
                }
                phases
                    .last()
                    .map_or((0, StintFuelTarget::default()), |p| {
                        (phases.len() - 1, p.target)
                    })
            }
        }
    }

    /// Returns `(next_race_lap, next_target)` for the phase immediately following the one active
    /// on `(race_lap, stint_lap)`, given this stint's 1-based `stint_start_lap`.
    pub fn next_transition_lap(
        &self,
        race_lap: u32,
        stint_lap: u32,
        stint_start_lap: u32,
    ) -> Option<(u32, StintFuelTarget)> {
        let Self::Phases(phases) = self else {
            return None;
        };
        let mut stint_end: u32 = 0;
        for (idx, phase) in phases.iter().enumerate() {
            match phase.bound {
                Some(PhaseBound::UntilRaceLap(end)) => {
                    if race_lap < end {
                        return phases.get(idx + 1).map(|next| (end, next.target));
                    }
                }
                Some(PhaseBound::StintLaps(dur)) => {
                    stint_end = stint_end.saturating_add(dur);
                    if stint_lap <= stint_end {
                        let next_race_lap = stint_start_lap.max(1).saturating_add(stint_end);
                        return phases.get(idx + 1).map(|next| (next_race_lap, next.target));
                    }
                }
                None => return None,
            }
        }
        None
    }

    /// True if the active phase or any later phase in this stint is `SavePct` or `TargetBurn`.
    pub fn has_explicit_saving_from(&self, race_lap: u32, stint_lap: u32) -> bool {
        match self {
            Self::Constant(t) => matches!(
                t,
                StintFuelTarget::TargetBurn(_) | StintFuelTarget::SavePct(_)
            ),
            Self::Phases(phases) => {
                let (idx, _) = self.resolve_at(race_lap, stint_lap);
                phases[idx..].iter().any(|p| {
                    matches!(
                        p.target,
                        StintFuelTarget::TargetBurn(_) | StintFuelTarget::SavePct(_)
                    )
                })
            }
        }
    }

    /// Integrates per-lap burn over `laps` consecutive laps beginning at 1-based `start_stint_lap`,
    /// returning `(total_burn, final_lap_burn)`.
    pub fn integrate_burn(&self, start_stint_lap: u32, laps: u32, push_burn: f64) -> (f64, f64) {
        if laps == 0 {
            return (0.0, push_burn);
        }
        match self {
            Self::Constant(target) => {
                let burn = effective_burn(*target, push_burn);
                (burn * f64::from(laps), burn)
            }
            Self::Phases(_) => {
                let mut total = 0.0;
                let mut last_burn = push_burn;
                for i in 0..laps {
                    let stint_lap = start_stint_lap.saturating_add(i);
                    let (_, target) = self.resolve_at(stint_lap, stint_lap);
                    last_burn = effective_burn(target, push_burn);
                    total += last_burn;
                }
                (total, last_burn)
            }
        }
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

    /// Resolves the effective fuel schedule for 1-based race stint `stint`.
    /// Precedence: explicit `stint_fuel[stint]` -> `final_stint_fuel` (if `is_final_stint`)
    /// -> `default_fuel`.
    pub fn resolve_stint_schedule(&self, stint: u32, is_final_stint: bool) -> &StintFuelSchedule {
        if let Some(schedule) = self.stint_fuel.get(&stint) {
            return schedule;
        }
        if is_final_stint
            && let Some(schedule) = &self.final_stint_fuel
        {
            return schedule;
        }
        &self.default_fuel
    }

    /// Resolves `(phase_idx, target)` for 1-based `(stint, race_lap, stint_lap)`.
    pub fn resolve_target_at(
        &self,
        stint: u32,
        race_lap: u32,
        stint_lap: u32,
        is_final_stint: bool,
    ) -> (usize, StintFuelTarget) {
        self.resolve_stint_schedule(stint, is_final_stint)
            .resolve_at(race_lap, stint_lap)
    }

    /// Convenience resolver returning the stint's constant target (or lap-1 opening target for
    /// multi-phase schedules). Prefer [`Self::resolve_target_at`] whenever lap context is known.
    pub fn resolve_stint_target(&self, stint: u32, is_final_stint: bool) -> StintFuelTarget {
        self.resolve_target_at(stint, 1, 1, is_final_stint).1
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
        for (&stint, schedule) in &self.stint_fuel {
            parts.push(format!("stint {stint}: {}", schedule_text(schedule)));
        }
        if let Some(schedule) = &self.final_stint_fuel {
            parts.push(format!("final stint: {}", schedule_text(schedule)));
        }
        if self.default_fuel != StintFuelSchedule::default() {
            parts.push(format!("default: {}", schedule_text(&self.default_fuel)));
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

pub(crate) fn schedule_text(schedule: &StintFuelSchedule) -> String {
    match schedule {
        StintFuelSchedule::Constant(target) => target_text(*target),
        StintFuelSchedule::Phases(phases) => phases
            .iter()
            .map(|p| {
                let base = target_text(p.target);
                match p.bound {
                    Some(PhaseBound::UntilRaceLap(lap)) => format!("{base} until L{lap}"),
                    Some(PhaseBound::StintLaps(laps)) => format!("{base} for {laps}L"),
                    None => base,
                }
            })
            .collect::<Vec<_>>()
            .join(" -> "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stint_scoped_orders_clear_on_stop_while_later_stints_persist() {
        let mut orders = DriverStrategyOrders {
            stint_fuel: BTreeMap::from([
                (1, StintFuelTarget::Push.into()),
                (2, StintFuelTarget::TargetBurn(3.3).into()),
                (3, StintFuelTarget::Push.into()),
            ]),
            final_stint_fuel: Some(StintFuelTarget::Push.into()),
            default_fuel: StintFuelTarget::Auto {
                max_save_pct: Some(4.0),
            }
            .into(),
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
            Some(&StintFuelSchedule::Constant(StintFuelTarget::TargetBurn(3.3)))
        );
        assert_eq!(
            orders.stint_fuel.get(&3),
            Some(&StintFuelSchedule::Constant(StintFuelTarget::Push))
        );
        assert_eq!(orders.stop_lap, None);
        assert_eq!(orders.compound_preference, None);
        assert_eq!(orders.ignore_damage_pace_loss, None);
        assert!(orders.accept_save_plan);
        assert_eq!(orders.fuel_margin_laps, Some(0.5));
        assert_eq!(
            orders.final_stint_fuel,
            Some(StintFuelSchedule::Constant(StintFuelTarget::Push))
        );
        assert_eq!(
            orders.default_fuel,
            StintFuelSchedule::Constant(StintFuelTarget::Auto {
                max_save_pct: Some(4.0),
            })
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

    #[test]
    fn stint_fuel_schedule_resolves_until_race_lap_and_stint_laps_exclusively() {
        let save_then_push = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(8.0),
                bound: Some(PhaseBound::UntilRaceLap(20)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .expect("valid save-then-push schedule");
        assert_eq!(save_then_push.resolve_at(19, 19), (0, StintFuelTarget::SavePct(8.0)));
        assert_eq!(save_then_push.resolve_at(20, 20), (1, StintFuelTarget::Push));
        assert_eq!(
            save_then_push.next_transition_lap(19, 19, 1),
            Some((20, StintFuelTarget::Push))
        );
        assert_eq!(save_then_push.next_transition_lap(20, 20, 1), None);

        let three_phase = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: Some(PhaseBound::StintLaps(3)),
            },
            FuelPhase {
                target: StintFuelTarget::SavePct(6.0),
                bound: Some(PhaseBound::StintLaps(10)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .expect("valid 3-phase stint-laps schedule");
        assert_eq!(three_phase.resolve_at(26, 1), (0, StintFuelTarget::Push));
        assert_eq!(three_phase.resolve_at(28, 3), (0, StintFuelTarget::Push));
        assert_eq!(three_phase.resolve_at(29, 4), (1, StintFuelTarget::SavePct(6.0)));
        assert_eq!(three_phase.resolve_at(38, 13), (1, StintFuelTarget::SavePct(6.0)));
        assert_eq!(three_phase.resolve_at(39, 14), (2, StintFuelTarget::Push));
        assert_eq!(
            three_phase.next_transition_lap(27, 2, 26),
            Some((29, StintFuelTarget::SavePct(6.0)))
        );
        assert_eq!(
            three_phase.next_transition_lap(30, 5, 26),
            Some((39, StintFuelTarget::Push))
        );
    }

    #[test]
    fn stint_fuel_schedule_rejects_auto_inside_phases_and_deserializes_legacy_target() {
        let err = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::Auto { max_save_pct: None },
                bound: Some(PhaseBound::UntilRaceLap(10)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ]);
        assert!(err.is_err(), "Auto must be rejected inside Phases");

        let push: StintFuelSchedule = serde_json::from_str("\"Push\"").unwrap();
        assert_eq!(push, StintFuelSchedule::Constant(StintFuelTarget::Push));
        let save: StintFuelSchedule = serde_json::from_str("{\"SavePct\":5.0}").unwrap();
        assert_eq!(
            save,
            StintFuelSchedule::Constant(StintFuelTarget::SavePct(5.0))
        );
        let auto: StintFuelSchedule =
            serde_json::from_str("{\"Auto\":{\"max_save_pct\":4.0}}").unwrap();
        assert_eq!(
            auto,
            StintFuelSchedule::Constant(StintFuelTarget::Auto {
                max_save_pct: Some(4.0)
            })
        );
    }

    #[test]
    fn integrate_burn_matches_phase_sum() {
        let sched = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(10.0),
                bound: Some(PhaseBound::StintLaps(10)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .unwrap();
        let (total, final_lap) = sched.integrate_burn(1, 20, 2.5);
        let expected = 10.0 * 2.25 + 10.0 * 2.5;
        assert!((total - expected).abs() < 1e-9, "got {total}, expected {expected}");
        assert!((final_lap - 2.5).abs() < 1e-9, "got {final_lap}");
    }

    #[test]
    fn phases_rejects_mixed_until_lap_and_stint_laps_bounds() {
        let mixed = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(8.0),
                bound: Some(PhaseBound::UntilRaceLap(10)),
            },
            FuelPhase {
                target: StintFuelTarget::SavePct(4.0),
                bound: Some(PhaseBound::StintLaps(5)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ]);
        assert!(
            mixed.is_err(),
            "mixing UntilRaceLap and StintLaps inside one schedule must be rejected"
        );
    }
}
