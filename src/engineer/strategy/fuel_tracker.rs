//! Pure-Rust closed-loop fuel/VE saving coaching state machine (`FuelSaveTracker`).
//!
//! Runs alongside `StrategyController` / `PulseTracker` (gated on `has_strategy_engine()`),
//! deciding when to auto-adopt or propose saving, confirming on-target execution, distinguishing
//! true over-lifting from free slipstream/FCY fuel surpluses, coaching under-saving with cooldown,
//! auto-backing off unheeded engine-initiated saving, and managing dual-gated `TargetBanked`
//! hysteresis while always respecting explicit driver multi-stint schedules.

use super::{
    Move, SaveGoal,
    orders::DriverStrategyOrders,
    search::StrategySnapshot,
    simulator::FUEL_MARGIN_LAPS,
};
use crate::{
    config::AutoFuelSaving,
    engineer::tool::derived::fuel_save::{
        CarFuelCapabilities, FuelSaveProfile, LapSavingObs, ShortShiftProfile, ZoneCue,
    },
};

/// Minimum clean green laps completed before engine-initiated saving may fire or propose.
pub const MIN_GREEN_LAPS_INITIATE: u32 = 3;
/// Minimum consecutive search restarts `advisory_save` must lead before initiating or proposing.
pub const MIN_RESTARTS_INITIATE: u32 = 2;
/// Maximum run-dry probability for initiating saving or clearing the `TargetBanked` dual gate.
pub const MAX_P_DRY_GATE: f64 = 0.015;
/// Minimum expected time gain (s) for `Auto` initiation.
pub const AUTO_MIN_GAIN_S: f64 = 8.0;
/// Maximum `save_pct` (%) for automatic initiation (`Auto` mode); heavier wins propose only.
pub const AUTO_MAX_SAVE_PCT: f64 = 6.0;
/// Additional lap buffer above effective push margin required to declare `TargetBanked`.
pub const TARGET_BANKED_EXTRA_LAPS: f64 = 0.25;
/// Cooldown (laps) between repeated over-saving or under-saving coaching cues.
pub const COACH_COOLDOWN_LAPS: u32 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FuelSaveState {
    #[default]
    Idle,
    Proposed,
    ActiveAuto,
    ActiveDriverOrder,
    TargetBanked,
    BackedOff,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FuelSaveCue {
    pub goal: SaveGoal,
    pub stint: u32,
    pub save_pct: f64,
    pub target_burn: f64,
    pub uses_energy: bool,
    pub zones: Vec<ZoneCue>,
    pub motor_map_step_up: bool,
    pub short_shift_rpm: Option<u32>,
    pub gain_s: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FuelSaveEvent {
    AutoInitiate { cue: FuelSaveCue },
    Proposed { cue: FuelSaveCue },
    OnTarget { cue: FuelSaveCue },
    OverSavingEaseOff { cue: FuelSaveCue },
    OverSavingDropZone { cue: FuelSaveCue },
    UnderSavingTrying { cue: FuelSaveCue },
    SilentIgnoreNudge { cue: FuelSaveCue },
    AutoBackoff { stint: u32 },
    TargetBanked { stint: u32, clear_adoption: bool },
    Aborted { stint: u32, clear_adoption: bool },
    SyncAdoption(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LapFeedback {
    pub lap: u32,
    pub clean_green: bool,
    pub actual_burn: Option<f64>,
    pub obs: LapSavingObs,
}

pub struct FuelTrackerTick<'a> {
    pub epoch: i64,
    pub lap: u32,
    pub pit_stops: u32,
    pub in_pit_lane: bool,
    pub finished_or_retired: bool,
    pub clean_green_laps_completed: u32,
    pub mode: AutoFuelSaving,
    pub strategy: Option<&'a StrategySnapshot>,
    pub orders: &'a DriverStrategyOrders,
    pub profile: Option<&'a FuelSaveProfile>,
    pub capabilities: Option<&'a CarFuelCapabilities>,
    pub short_shift: Option<&'a ShortShiftProfile>,
    pub base_push_burn: Option<f64>,
    pub uses_energy: bool,
    pub push_margin_laps_to_target: Option<f64>,
    pub last_lap: Option<LapFeedback>,
    /// Logged/context only — intentionally never gates initiation.
    pub rival_behind_s: Option<f64>,
}

/// Effective push fuel margin (laps) used as the baseline for `TargetBanked`'s `+ 0.25`-lap gate.
pub fn effective_push_margin_laps(orders: &DriverStrategyOrders) -> f64 {
    orders
        .fuel_margin_laps
        .filter(|m| m.is_finite() && *m >= 0.0)
        .unwrap_or(FUEL_MARGIN_LAPS)
}

/// Minimum expected time gain (s) to speak a one-time `Proposed` offer.
pub const PROPOSE_MIN_GAIN_S: f64 = 4.0;

#[derive(Clone, Debug, Default)]
pub struct FuelSaveTracker {
    epoch: Option<i64>,
    stint: u32,
    state: FuelSaveState,
    last_feedback_lap: Option<u32>,
    last_banked_snap_at_s: Option<f64>,
    banked_snapshots: u32,
    active_save_pct: Option<f64>,
    active_goal: Option<SaveGoal>,
    announced_save_pct: Option<f64>,
    announced_zone_count: Option<usize>,
    on_target_confirmed: bool,
    over_lift_streak: u32,
    under_save_streak: u32,
    zero_coast_clean_streak: u32,
    zero_coast_total_streak: u32,
    silent_nudge_sent: bool,
    post_nudge_zero_coast: u32,
    last_coach_lap: Option<u32>,
    proposed_this_stint: bool,
    banked_this_stint: bool,
    /// True after `AutoInitiate` until a post-adoption snapshot (`advisory_save.is_none()`)
    /// confirms the worker has adopted saving, preventing premature `Aborted` on the stale
    /// pre-adoption snapshot.
    awaiting_adopted_snapshot: bool,
}

impl FuelSaveTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn state(&self) -> FuelSaveState {
        self.state
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.state,
            FuelSaveState::ActiveAuto | FuelSaveState::ActiveDriverOrder
        )
    }

    fn reset_stint(&mut self, new_stint: u32) {
        self.stint = new_stint;
        self.state = FuelSaveState::Idle;
        self.last_banked_snap_at_s = None;
        self.banked_snapshots = 0;
        self.active_save_pct = None;
        self.active_goal = None;
        self.announced_save_pct = None;
        self.announced_zone_count = None;
        self.on_target_confirmed = false;
        self.over_lift_streak = 0;
        self.under_save_streak = 0;
        self.zero_coast_clean_streak = 0;
        self.zero_coast_total_streak = 0;
        self.silent_nudge_sent = false;
        self.post_nudge_zero_coast = 0;
        self.last_coach_lap = None;
        self.proposed_this_stint = false;
        self.banked_this_stint = false;
        self.awaiting_adopted_snapshot = false;
    }

    fn reset_streaks(&mut self) {
        self.last_banked_snap_at_s = None;
        self.banked_snapshots = 0;
        self.on_target_confirmed = false;
        self.over_lift_streak = 0;
        self.under_save_streak = 0;
        self.zero_coast_clean_streak = 0;
        self.zero_coast_total_streak = 0;
        self.silent_nudge_sent = false;
        self.post_nudge_zero_coast = 0;
    }

    pub fn tick(&mut self, tick: &FuelTrackerTick<'_>) -> Vec<FuelSaveEvent> {
        let mut events = Vec::new();
        let current_stint = tick.pit_stops.saturating_add(1);

        if self.epoch != Some(tick.epoch) {
            self.reset();
            self.epoch = Some(tick.epoch);
            self.stint = current_stint;
        }

        if tick.finished_or_retired {
            let was_auto = self.state == FuelSaveState::ActiveAuto;
            self.state = FuelSaveState::Idle;
            self.active_save_pct = None;
            if was_auto {
                events.push(FuelSaveEvent::SyncAdoption(false));
            }
            return events;
        }

        if current_stint != self.stint {
            let was_auto = self.state == FuelSaveState::ActiveAuto;
            self.reset_stint(current_stint);
            if was_auto {
                events.push(FuelSaveEvent::SyncAdoption(false));
            }
        }

        if tick.in_pit_lane {
            return events;
        }

        let is_final_stint = tick
            .strategy
            .and_then(|s| s.plans.first())
            .is_some_and(|p| p.follows.is_none());
        let driver_target = tick
            .orders
            .resolve_stint_target(current_stint, is_final_stint);
        let base_burn = tick
            .base_push_burn
            .or_else(|| tick.profile.map(|p| p.lap_burn))
            .filter(|b| b.is_finite() && *b > 0.0);

        match driver_target {
            super::orders::StintFuelTarget::TargetBurn(burn)
            | super::orders::StintFuelTarget::SavePct(burn) => {
                let (req_save_pct, target_burn) = match driver_target {
                    super::orders::StintFuelTarget::TargetBurn(b) => {
                        let pct = base_burn
                            .map_or(0.0, |base| ((1.0 - b / base) * 100.0).clamp(0.0, 95.0));
                        (pct, b)
                    }
                    super::orders::StintFuelTarget::SavePct(_) => {
                        let pct = burn.clamp(0.0, 95.0);
                        let tb = base_burn.map_or(0.0, |base| base * (1.0 - pct / 100.0));
                        (pct, tb)
                    }
                    _ => unreachable!(),
                };
                if self.state == FuelSaveState::ActiveAuto {
                    events.push(FuelSaveEvent::SyncAdoption(false));
                }
                if self.state != FuelSaveState::ActiveDriverOrder {
                    self.state = FuelSaveState::ActiveDriverOrder;
                    self.reset_streaks();
                    self.announced_save_pct = Some(req_save_pct);
                    self.announced_zone_count =
                        tick.profile.map(|p| p.zones_for_target(req_save_pct).len());
                    self.last_feedback_lap = tick.last_lap.map(|fb| fb.lap);
                }
                let goal = active_goal_from_strategy(tick.strategy).unwrap_or(if is_final_stint {
                    SaveGoal::SkipFinalSplash
                } else {
                    SaveGoal::CutStopAcrossRace
                });
                self.active_save_pct = Some(req_save_pct);
                self.active_goal = Some(goal);

                // TargetBanked is disabled on unanchored non-final explicit driver orders so an
                // early-stint burn target is never cancelled just because plain StayOut + future
                // stops clears p_dry.
                let allow_banked = is_final_stint || tick.orders.stop_lap.is_some();
                if allow_banked && self.check_target_banked(tick) {
                    self.state = FuelSaveState::TargetBanked;
                    self.banked_this_stint = true;
                    self.active_save_pct = None;
                    events.push(FuelSaveEvent::TargetBanked {
                        stint: current_stint,
                        clear_adoption: false,
                    });
                    return events;
                }

                self.process_active_feedback(
                    tick,
                    current_stint,
                    goal,
                    req_save_pct,
                    target_burn,
                    base_burn,
                    true,
                    &mut events,
                );
                return events;
            }
            super::orders::StintFuelTarget::Push => {
                let was_auto = self.state == FuelSaveState::ActiveAuto;
                if self.state != FuelSaveState::BackedOff {
                    self.state = FuelSaveState::Idle;
                }
                self.active_save_pct = None;
                if was_auto {
                    events.push(FuelSaveEvent::SyncAdoption(false));
                }
                return events;
            }
            super::orders::StintFuelTarget::Auto { max_save_pct } => {
                if self.state == FuelSaveState::ActiveDriverOrder {
                    self.state = FuelSaveState::Idle;
                    self.active_save_pct = None;
                    self.reset_streaks();
                }
                if self.state == FuelSaveState::BackedOff {
                    return events;
                }
                if self.state == FuelSaveState::ActiveAuto {
                    self.tick_active_auto(tick, current_stint, base_burn, &mut events);
                    return events;
                }
                self.tick_idle_or_proposed(
                    tick,
                    current_stint,
                    max_save_pct,
                    base_burn,
                    &mut events,
                );
            }
        }

        events
    }

    fn tick_active_auto(
        &mut self,
        tick: &FuelTrackerTick<'_>,
        current_stint: u32,
        base_burn: Option<f64>,
        events: &mut Vec<FuelSaveEvent>,
    ) {
        let Some(snap) = tick.strategy else {
            return;
        };
        let top = snap.plans.first();
        if matches!(top.map(|p| &p.r#move), Some(Move::StayOutSave { .. })) {
            self.awaiting_adopted_snapshot = false;
        }

        // Check TargetBanked dual gate before Aborted so banking cleanly reports TargetBanked
        // rather than Aborted when StayOut retakes plans[0].
        if self.check_target_banked(tick) {
            self.state = FuelSaveState::TargetBanked;
            self.banked_this_stint = true;
            self.active_save_pct = None;
            self.awaiting_adopted_snapshot = false;
            events.push(FuelSaveEvent::TargetBanked {
                stint: current_stint,
                clear_adoption: true,
            });
            return;
        }

        // Check abort conditions: forced/tactical BoxNow, or post-adoption flip away from saving
        // (when not already half-way through clearing TargetBanked), or required save > s_max.
        let flipped_to_box = matches!(top.map(|p| &p.r#move), Some(Move::BoxNow(_)));
        let post_adoption_not_saving = !self.awaiting_adopted_snapshot
            && snap.advisory_save.is_none()
            && !matches!(top.map(|p| &p.r#move), Some(Move::StayOutSave { .. }))
            && self.banked_snapshots == 0;
        if flipped_to_box || post_adoption_not_saving {
            self.state = FuelSaveState::Idle;
            self.active_save_pct = None;
            self.awaiting_adopted_snapshot = false;
            events.push(FuelSaveEvent::Aborted {
                stint: current_stint,
                clear_adoption: true,
            });
            return;
        }

        let (goal, req_save_pct) = match top.map(|p| &p.r#move) {
            Some(Move::StayOutSave { goal, plan }) => (*goal, plan.save_pct_for(current_stint)),
            _ => match (self.active_goal, self.active_save_pct) {
                (Some(g), Some(pct)) => (g, pct),
                _ => return,
            },
        };

        if let Some(profile) = tick.profile
            && req_save_pct > profile.s_max + 1e-3
        {
            self.state = FuelSaveState::Idle;
            self.active_save_pct = None;
            self.awaiting_adopted_snapshot = false;
            events.push(FuelSaveEvent::Aborted {
                stint: current_stint,
                clear_adoption: true,
            });
            return;
        }

        self.active_goal = Some(goal);
        self.active_save_pct = Some(req_save_pct);
        let target_burn = base_burn.map_or(0.0, |b| b * (1.0 - req_save_pct / 100.0));

        self.process_active_feedback(
            tick,
            current_stint,
            goal,
            req_save_pct,
            target_burn,
            base_burn,
            false,
            events,
        );
    }

    fn tick_idle_or_proposed(
        &mut self,
        tick: &FuelTrackerTick<'_>,
        current_stint: u32,
        max_save_pct: Option<f64>,
        base_burn: Option<f64>,
        events: &mut Vec<FuelSaveEvent>,
    ) {
        if tick.mode == AutoFuelSaving::Off {
            return;
        }
        let Some(snap) = tick.strategy else {
            return;
        };
        let Some(adv) = snap.advisory_save.as_ref() else {
            return;
        };
        let Move::StayOutSave { goal, plan } = &adv.r#move else {
            return;
        };
        let req_save_pct = plan.save_pct_for(current_stint);
        if !req_save_pct.is_finite() || req_save_pct <= 0.1 {
            return;
        }
        if max_save_pct.is_some_and(|cap| req_save_pct > cap + 1e-6) {
            return;
        }
        if let Some(profile) = tick.profile
            && req_save_pct > profile.s_max + 1e-3
        {
            return;
        }

        // Certainty gate (intentionally NO rival_behind gate).
        if tick.clean_green_laps_completed < MIN_GREEN_LAPS_INITIATE
            || adv.held_for < MIN_RESTARTS_INITIATE
            || adv.expected.p_dry > MAX_P_DRY_GATE
        {
            return;
        }

        // Re-entry deadband after TargetBanked: stay quiet unless >= 1.5% save or StayOut p_dry > 3%.
        if self.banked_this_stint || self.state == FuelSaveState::TargetBanked {
            let stay_p_dry = snap
                .plans
                .iter()
                .find(|p| matches!(p.r#move, Move::StayOut))
                .map_or(0.0, |p| p.expected.p_dry);
            if req_save_pct < 1.5 && stay_p_dry <= 0.03 {
                return;
            }
        }

        let gain_s = adv.lead_over_next.map_or(0.0, |l| l.time_s_mean);
        let target_burn = base_burn.map_or(0.0, |b| b * (1.0 - req_save_pct / 100.0));
        let cue = build_cue(tick, *goal, current_stint, req_save_pct, target_burn, Some(gain_s));

        let auto_clear = tick.mode == AutoFuelSaving::Auto
            && gain_s >= AUTO_MIN_GAIN_S
            && req_save_pct <= AUTO_MAX_SAVE_PCT;
        if auto_clear {
            self.state = FuelSaveState::ActiveAuto;
            self.reset_streaks();
            self.active_goal = Some(*goal);
            self.active_save_pct = Some(req_save_pct);
            self.announced_save_pct = Some(req_save_pct);
            self.announced_zone_count = Some(cue.zones.len());
            self.last_coach_lap = Some(tick.lap);
            self.last_feedback_lap = tick.last_lap.map(|fb| fb.lap);
            self.awaiting_adopted_snapshot = true;
            events.push(FuelSaveEvent::AutoInitiate { cue });
            return;
        }

        if !self.proposed_this_stint
            && gain_s >= PROPOSE_MIN_GAIN_S
            && matches!(tick.mode, AutoFuelSaving::Propose | AutoFuelSaving::Auto)
        {
            self.state = FuelSaveState::Proposed;
            self.proposed_this_stint = true;
            events.push(FuelSaveEvent::Proposed { cue });
        }
    }

    fn check_target_banked(&mut self, tick: &FuelTrackerTick<'_>) -> bool {
        let Some(snap) = tick.strategy else {
            return false;
        };
        if self
            .last_banked_snap_at_s
            .is_some_and(|prev| (snap.at_s - prev).abs() < 1e-6)
        {
            return self.banked_snapshots >= 2;
        }
        self.last_banked_snap_at_s = Some(snap.at_s);
        let stay_clears = snap
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::StayOut))
            .is_some_and(|p| p.expected.p_dry <= MAX_P_DRY_GATE);
        let margin_needed = effective_push_margin_laps(tick.orders) + TARGET_BANKED_EXTRA_LAPS;
        let margin_clears = tick
            .push_margin_laps_to_target
            .is_some_and(|m| m.is_finite() && m >= margin_needed);
        if stay_clears && margin_clears {
            self.banked_snapshots = self.banked_snapshots.saturating_add(1);
        } else {
            self.banked_snapshots = 0;
        }
        self.banked_snapshots >= 2
    }

    #[allow(clippy::too_many_arguments)]
    fn process_active_feedback(
        &mut self,
        tick: &FuelTrackerTick<'_>,
        current_stint: u32,
        goal: SaveGoal,
        req_save_pct: f64,
        target_burn: f64,
        base_burn: Option<f64>,
        is_driver_order: bool,
        events: &mut Vec<FuelSaveEvent>,
    ) {
        let Some(fb) = tick.last_lap else {
            return;
        };
        if self.last_feedback_lap == Some(fb.lap) {
            return;
        }
        self.last_feedback_lap = Some(fb.lap);

        let actual_save_pct = fb
            .actual_burn
            .zip(base_burn)
            .filter(|&(act, base)| act.is_finite() && base.is_finite() && base > 0.0)
            .map(|(act, base)| (1.0 - act / base) * 100.0);
        let obs_coast = fb.obs.observed_coast_save_pct.unwrap_or(0.0);
        let trying = obs_coast >= 1.0 || fb.obs.observed_short_shift;
        let cooldown_ok = self
            .last_coach_lap
            .is_none_or(|last| tick.lap.saturating_sub(last) >= COACH_COOLDOWN_LAPS);
        let cue = build_cue(tick, goal, current_stint, req_save_pct, target_burn, None);

        // Free-tow / FCY surplus step-down: if required save dropped >= 1.5% and shed a lift zone
        // (or dropped >= 2.0%), let the driver drop that zone without blaming over-lifting.
        if let Some(prev_announced) = self.announced_save_pct
            && prev_announced - req_save_pct >= 1.5
            && (self
                .announced_zone_count
                .is_none_or(|prev_z| cue.zones.len() < prev_z)
                || prev_announced - req_save_pct >= 2.0)
            && cooldown_ok
        {
            self.announced_save_pct = Some(req_save_pct);
            self.announced_zone_count = Some(cue.zones.len());
            self.last_coach_lap = Some(tick.lap);
            self.over_lift_streak = 0;
            events.push(FuelSaveEvent::OverSavingDropZone { cue });
            return;
        }

        // Silent ignore vs trying tracking (for engine-initiated Auto saves only).
        let short_of_target = actual_save_pct.is_some_and(|s| req_save_pct - s >= 1.0);
        let unmet_target = actual_save_pct.is_none_or(|s| s < req_save_pct - 0.6);
        if !trying && unmet_target {
            if !is_driver_order {
                self.over_lift_streak = 0;
                self.under_save_streak = 0;
                self.zero_coast_total_streak = self.zero_coast_total_streak.saturating_add(1);
                if fb.clean_green {
                    self.zero_coast_clean_streak = self.zero_coast_clean_streak.saturating_add(1);
                }
                if !self.silent_nudge_sent {
                    if self.zero_coast_clean_streak >= 3 || self.zero_coast_total_streak >= 5 {
                        self.silent_nudge_sent = true;
                        self.post_nudge_zero_coast = 0;
                        self.last_coach_lap = Some(tick.lap);
                        events.push(FuelSaveEvent::SilentIgnoreNudge { cue });
                    }
                } else {
                    self.post_nudge_zero_coast = self.post_nudge_zero_coast.saturating_add(1);
                    if self.post_nudge_zero_coast >= 2 {
                        self.state = FuelSaveState::BackedOff;
                        self.active_save_pct = None;
                        self.awaiting_adopted_snapshot = false;
                        events.push(FuelSaveEvent::AutoBackoff {
                            stint: current_stint,
                        });
                    }
                }
                return;
            }
        } else {
            self.zero_coast_clean_streak = 0;
            self.zero_coast_total_streak = 0;
            self.post_nudge_zero_coast = 0;
        }

        if !fb.clean_green {
            return;
        }
        let Some(actual_save) = actual_save_pct else {
            return;
        };

        // 1. On Target (confirm once per stint when trying and within +/- 0.6%).
        if trying && (actual_save - req_save_pct).abs() <= 0.6 {
            self.over_lift_streak = 0;
            self.under_save_streak = 0;
            if !self.on_target_confirmed {
                self.on_target_confirmed = true;
                events.push(FuelSaveEvent::OnTarget { cue });
            }
            return;
        }

        // 2. Over-Saving: distinguish true over-lifting from free tow / FCY surplus.
        if actual_save - req_save_pct >= 1.5 {
            self.under_save_streak = 0;
            if obs_coast >= req_save_pct + 1.0 {
                self.over_lift_streak = self.over_lift_streak.saturating_add(1);
                if self.over_lift_streak >= 2 && cooldown_ok {
                    self.over_lift_streak = 0;
                    self.announced_save_pct = Some(req_save_pct);
                    self.announced_zone_count = Some(cue.zones.len());
                    self.last_coach_lap = Some(tick.lap);
                    events.push(FuelSaveEvent::OverSavingEaseOff { cue });
                }
            } else {
                // Free slipstream/FCY surplus: never blame over-lifting!
                self.over_lift_streak = 0;
            }
            return;
        }
        self.over_lift_streak = 0;

        // 3. Under-Saving (trying on Auto, or any short lap on an explicit driver order).
        if short_of_target && (trying || is_driver_order) {
            self.under_save_streak = self.under_save_streak.saturating_add(1);
            if self.under_save_streak >= 2 && cooldown_ok {
                self.under_save_streak = 0;
                self.last_coach_lap = Some(tick.lap);
                events.push(FuelSaveEvent::UnderSavingTrying { cue });
            }
        } else {
            self.under_save_streak = 0;
        }
    }
}

fn active_goal_from_strategy(strategy: Option<&StrategySnapshot>) -> Option<SaveGoal> {
    match &strategy?.plans.first()?.r#move {
        Move::StayOutSave { goal, .. } => Some(*goal),
        _ => None,
    }
}

fn build_cue(
    tick: &FuelTrackerTick<'_>,
    goal: SaveGoal,
    stint: u32,
    save_pct: f64,
    target_burn: f64,
    gain_s: Option<f64>,
) -> FuelSaveCue {
    let zones = tick
        .profile
        .map(|p| p.zones_for_target(save_pct).into_iter().take(3).collect())
        .unwrap_or_default();
    let motor_map_step_up = tick
        .capabilities
        .and_then(CarFuelCapabilities::motor_map_advice)
        .is_some();
    let short_shift_rpm = tick
        .short_shift
        .and_then(|ss| ss.coaching_rpm(save_pct));
    FuelSaveCue {
        goal,
        stint,
        save_pct,
        target_burn,
        uses_energy: tick.uses_energy,
        zones,
        motor_map_step_up,
        short_shift_rpm,
        gain_s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            Compound, LeadDelta, StintFuelPlan, WakeEvent,
            orders::StintFuelTarget,
            search::{Expected, PlanSummary, StopForecast, StopTyreAction},
        },
        tool::derived::fuel_save::{CurvePoint, FuelSaveProfile, LiftStep, RankedZone},
    };

    fn test_profile() -> FuelSaveProfile {
        FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 2.0,
                    dt_ideal_s: 0.08,
                    dt_fixed_s: 0.24,
                },
                CurvePoint {
                    save_pct: 4.0,
                    dt_ideal_s: 0.18,
                    dt_fixed_s: 0.52,
                },
                CurvePoint {
                    save_pct: 6.0,
                    dt_ideal_s: 0.32,
                    dt_fixed_s: 0.90,
                },
                CurvePoint {
                    save_pct: 8.0,
                    dt_ideal_s: 0.55,
                    dt_fixed_s: 1.45,
                },
            ],
            s_max: 8.0,
            ranked_zones: vec![
                RankedZone {
                    turn_index: 1,
                    name: "Turn 1".into(),
                    brake_start_m: 900.0,
                    max_lift_m: 150.0,
                    max_save_pct: 3.0,
                    best_cost_s_per_pct: 0.04,
                    steps: vec![
                        LiftStep {
                            lift_m: 75.0,
                            save_pct: 1.5,
                            dt_ideal_s: 0.06,
                            dt_fixed_s: 0.18,
                        },
                        LiftStep {
                            lift_m: 150.0,
                            save_pct: 3.0,
                            dt_ideal_s: 0.13,
                            dt_fixed_s: 0.38,
                        },
                    ],
                },
                RankedZone {
                    turn_index: 4,
                    name: "Roggia".into(),
                    brake_start_m: 2100.0,
                    max_lift_m: 125.0,
                    max_save_pct: 2.5,
                    best_cost_s_per_pct: 0.05,
                    steps: vec![
                        LiftStep {
                            lift_m: 75.0,
                            save_pct: 1.5,
                            dt_ideal_s: 0.075,
                            dt_fixed_s: 0.22,
                        },
                        LiftStep {
                            lift_m: 125.0,
                            save_pct: 2.5,
                            dt_ideal_s: 0.14,
                            dt_fixed_s: 0.40,
                        },
                    ],
                },
                RankedZone {
                    turn_index: 8,
                    name: "Ascari".into(),
                    brake_start_m: 3800.0,
                    max_lift_m: 100.0,
                    max_save_pct: 2.5,
                    best_cost_s_per_pct: 0.07,
                    steps: vec![LiftStep {
                        lift_m: 100.0,
                        save_pct: 2.5,
                        dt_ideal_s: 0.175,
                        dt_fixed_s: 0.50,
                    }],
                },
            ],
            uses_energy: true,
            lap_burn: 3.5,
            wot_burn_rate: 0.05,
        }
    }

    fn expected(p_dry: f64) -> Expected {
        Expected {
            races: 256,
            pos_mean: 3.0,
            pos_p10: 2.0,
            pos_p90: 4.0,
            laps_mean: 30.0,
            time_s_mean: 3000.0,
            time_s_p10: 2990.0,
            time_s_p90: 3010.0,
            p_dry,
            p_out_of_tyres: 0.0,
        }
    }

    fn plan_summary(
        r#move: Move,
        p_dry: f64,
        gain_s: f64,
        held_for: u32,
        follows: Option<StopForecast>,
    ) -> PlanSummary {
        PlanSummary {
            r#move,
            rank: 1,
            expected: expected(p_dry),
            lead_over_next: Some(LeadDelta {
                pos_mean: 0.5,
                pos_se: 0.1,
                time_s_mean: gain_s,
                time_s_se: 1.0,
            }),
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for,
            hinges_on: Vec::new(),
            follows,
            outlap_traffic: None,
        }
    }

    fn snap_advisory(
        at_s: f64,
        stint: u32,
        save_pct: f64,
        gain_s: f64,
        held_for: u32,
        p_dry: f64,
        stay_p_dry: f64,
    ) -> StrategySnapshot {
        StrategySnapshot {
            at_s,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans: vec![plan_summary(Move::StayOut, stay_p_dry, 0.0, 2, None)],
            advisory_save: Some(plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: StintFuelPlan::single_stint(stint, save_pct),
                },
                p_dry,
                gain_s,
                held_for,
                None,
            )),
            rivals: Vec::new(),
        }
    }

    fn snap_active(
        at_s: f64,
        stint: u32,
        save_pct: f64,
        stay_p_dry: f64,
        follows: Option<StopForecast>,
    ) -> StrategySnapshot {
        StrategySnapshot {
            at_s,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans: vec![
                plan_summary(
                    Move::StayOutSave {
                        goal: SaveGoal::SkipFinalSplash,
                        plan: StintFuelPlan::single_stint(stint, save_pct),
                    },
                    0.0,
                    15.0,
                    3,
                    follows.clone(),
                ),
                plan_summary(Move::StayOut, stay_p_dry, 0.0, 0, follows),
            ],
            advisory_save: None,
            rivals: Vec::new(),
        }
    }

    fn make_tick<'a>(
        lap: u32,
        pit_stops: u32,
        mode: AutoFuelSaving,
        strategy: Option<&'a StrategySnapshot>,
        orders: &'a DriverStrategyOrders,
        profile: &'a FuelSaveProfile,
    ) -> FuelTrackerTick<'a> {
        FuelTrackerTick {
            epoch: 1,
            lap,
            pit_stops,
            in_pit_lane: false,
            finished_or_retired: false,
            clean_green_laps_completed: lap.saturating_sub(1),
            mode,
            strategy,
            orders,
            profile: Some(profile),
            capabilities: None,
            short_shift: None,
            base_push_burn: Some(3.5),
            uses_energy: true,
            push_margin_laps_to_target: Some(-0.5),
            last_lap: None,
            rival_behind_s: None,
        }
    }

    #[test]
    fn auto_initiate_respects_certainty_gate_and_ignores_rival_behind() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Lap 2 (< 3 clean green laps): must not initiate
        let s_lap2 = snap_advisory(200.0, 1, 4.0, 15.0, 2, 0.0, 0.0);
        let t = make_tick(2, 0, AutoFuelSaving::Auto, Some(&s_lap2), &orders, &profile);
        assert!(tracker.tick(&t).is_empty(), "must not initiate on lap 2");

        // Lap 4, restarts < 2: must not initiate
        let s_r1 = snap_advisory(400.0, 1, 4.0, 15.0, 1, 0.0, 0.0);
        let t = make_tick(4, 0, AutoFuelSaving::Auto, Some(&s_r1), &orders, &profile);
        assert!(tracker.tick(&t).is_empty(), "must not initiate on held_for=1");

        // Lap 4, gain < 8 s: must not auto-initiate
        let s_small = snap_advisory(405.0, 1, 4.0, 3.0, 2, 0.0, 0.0);
        let t = make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s_small),
            &orders,
            &profile,
        );
        assert!(
            !tracker
                .tick(&t)
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "must not auto-initiate with gain < 8 s"
        );

        // Lap 4, save_pct > 6%: must not auto-initiate
        let s_heavy = snap_advisory(410.0, 1, 7.0, 15.0, 2, 0.0, 0.0);
        let t = make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s_heavy),
            &orders,
            &profile,
        );
        assert!(
            !tracker
                .tick(&t)
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "must not auto-initiate when save_pct > 6%"
        );

        // Lap 4, all gates clear + rival right behind (0.7 s): MUST auto-initiate and name zones!
        let mut tracker = FuelSaveTracker::new();
        let s_ok = snap_advisory(420.0, 1, 4.0, 15.0, 2, 0.0, 0.0);
        let mut t = make_tick(4, 0, AutoFuelSaving::Auto, Some(&s_ok), &orders, &profile);
        t.rival_behind_s = Some(0.7);
        let caps = CarFuelCapabilities {
            sim: "lmu".into(),
            vehicle_class: "Hyper".into(),
            motor_map_name: Some("VM_ELECTRIC_MOTOR_MAP".into()),
            motor_map_step: Some(1),
            motor_map_max_step: Some(3),
            limited_by_fuel: true,
            battery_soc: Some(0.6),
        };
        t.capabilities = Some(&caps);
        let events = tracker.tick(&t);
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        assert_eq!(events.len(), 1);
        match &events[0] {
            FuelSaveEvent::AutoInitiate { cue } => {
                assert!((cue.save_pct - 4.0).abs() < 0.05);
                assert!(
                    (1..=3).contains(&cue.zones.len()),
                    "expected 1..=3 lift zones: {:?}",
                    cue.zones
                );
                assert!(cue.motor_map_step_up);
            }
            other => panic!("expected AutoInitiate, got {other:?}"),
        }
    }

    #[test]
    fn propose_mode_speaks_once_without_adopting_and_off_stays_silent() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let snap = snap_advisory(400.0, 1, 4.0, 15.0, 2, 0.0, 0.0);

        // Propose mode: speaks Proposed once, does NOT adopt.
        let mut tracker = FuelSaveTracker::new();
        let t1 = make_tick(4, 0, AutoFuelSaving::Propose, Some(&snap), &orders, &profile);
        let ev1 = tracker.tick(&t1);
        assert_eq!(ev1.len(), 1);
        assert!(matches!(ev1[0], FuelSaveEvent::Proposed { .. }));
        assert_eq!(tracker.state(), FuelSaveState::Proposed);
        assert!(!tracker.is_active(), "Propose must not adopt saving");
        let t2 = make_tick(5, 0, AutoFuelSaving::Propose, Some(&snap), &orders, &profile);
        assert!(
            tracker.tick(&t2).is_empty(),
            "Propose must fire at most once per stint"
        );

        // Off mode: completely silent on engine suggestions.
        let mut off_tracker = FuelSaveTracker::new();
        let t_off = make_tick(4, 0, AutoFuelSaving::Off, Some(&snap), &orders, &profile);
        assert!(off_tracker.tick(&t_off).is_empty());
        assert_eq!(off_tracker.state(), FuelSaveState::Idle);
    }

    #[test]
    fn on_target_confirms_once_then_stays_quiet() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let s0 = snap_advisory(400.0, 1, 4.0, 15.0, 2, 0.0, 0.0);
        let _ = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // Lap 5: clean lap saving 4.0% (burn 3.36 vs 3.50 push) -> OnTarget once.
        let s1 = snap_active(500.0, 1, 4.0, 0.1, None);
        let mut t5 = make_tick(5, 0, AutoFuelSaving::Auto, Some(&s1), &orders, &profile);
        t5.last_lap = Some(LapFeedback {
            lap: 4,
            clean_green: true,
            actual_burn: Some(3.36),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(3.9),
                observed_short_shift: false,
            },
        });
        let ev5 = tracker.tick(&t5);
        assert!(
            matches!(ev5.as_slice(), [FuelSaveEvent::OnTarget { .. }]),
            "expected OnTarget confirmation, got {ev5:?}"
        );

        // Lap 6: another on-target lap -> stays completely quiet.
        let mut t6 = make_tick(6, 0, AutoFuelSaving::Auto, Some(&s1), &orders, &profile);
        t6.last_lap = Some(LapFeedback {
            lap: 5,
            clean_green: true,
            actual_burn: Some(3.36),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(4.0),
                observed_short_shift: false,
            },
        });
        assert!(
            tracker.tick(&t6).is_empty(),
            "subsequent on-target laps must stay quiet"
        );
    }

    #[test]
    fn over_saving_distinguishes_over_lifting_from_free_tow_surplus() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();

        // Case A: Free tow / FCY surplus — burn beats 4% target by 2% (6% actual save -> 3.29),
        // but driver only coasted 3.8% (< 4.0 + 1.0). Must NOT emit OverSavingEaseOff!
        let mut tow_tracker = FuelSaveTracker::new();
        let s0 = snap_advisory(400.0, 1, 4.0, 15.0, 2, 0.0, 0.0);
        let _ = tow_tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        let s_same = snap_active(500.0, 1, 4.0, 0.1, None);
        for lap in [5_u32, 6, 7] {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_same), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.29),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(3.8),
                    observed_short_shift: false,
                },
            });
            let ev = tow_tracker.tick(&t);
            assert!(
                !ev.iter()
                    .any(|e| matches!(e, FuelSaveEvent::OverSavingEaseOff { .. })),
                "free tow surplus must NEVER emit OverSavingEaseOff: {ev:?}"
            );
        }
        // Once surplus drops required save by >= 1.5% (4.0% -> 2.0%) dropping a full lift zone,
        // emit OverSavingDropZone.
        let s_dropped = snap_active(800.0, 1, 2.0, 0.1, None);
        let mut t8 = make_tick(8, 0, AutoFuelSaving::Auto, Some(&s_dropped), &orders, &profile);
        t8.last_lap = Some(LapFeedback {
            lap: 7,
            clean_green: true,
            actual_burn: Some(3.29),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(2.2),
                observed_short_shift: false,
            },
        });
        let ev8 = tow_tracker.tick(&t8);
        assert!(
            matches!(ev8.as_slice(), [FuelSaveEvent::OverSavingDropZone { .. }]),
            "expected OverSavingDropZone once zone drops >= 1.5%, got {ev8:?}"
        );

        // Case B: True over-lifting — burn beats 4% target by 2% AND observed coast is 5.8%
        // (>= 4.0 + 1.0) for 2 clean laps -> emits OverSavingEaseOff.
        let mut lift_tracker = FuelSaveTracker::new();
        let _ = lift_tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        // Advance past initiation cooldown (lap 4 -> lap 7+)
        let mut t7 = make_tick(7, 0, AutoFuelSaving::Auto, Some(&s_same), &orders, &profile);
        t7.last_lap = Some(LapFeedback {
            lap: 6,
            clean_green: true,
            actual_burn: Some(3.29),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(5.8),
                observed_short_shift: false,
            },
        });
        assert!(lift_tracker.tick(&t7).is_empty(), "needs 2 clean laps");
        let mut t8 = make_tick(8, 0, AutoFuelSaving::Auto, Some(&s_same), &orders, &profile);
        t8.last_lap = Some(LapFeedback {
            lap: 7,
            clean_green: true,
            actual_burn: Some(3.29),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(5.8),
                observed_short_shift: false,
            },
        });
        let ev_over = lift_tracker.tick(&t8);
        assert!(
            matches!(ev_over.as_slice(), [FuelSaveEvent::OverSavingEaseOff { .. }]),
            "true over-lifting for 2 clean laps must emit OverSavingEaseOff, got {ev_over:?}"
        );
    }

    #[test]
    fn under_saving_trying_coaches_with_cooldown() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let s0 = snap_advisory(400.0, 1, 5.0, 15.0, 2, 0.0, 0.0);
        let _ = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        let s_act = snap_active(500.0, 1, 5.0, 0.1, None);
        // Driver tries (2.0% coast) but only saves 2.0% (burn 3.43 vs 3.325 target, short by 3%).
        let mut coached_laps = Vec::new();
        for lap in 7..=12_u32 {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_act), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.43),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(2.0),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            if ev
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::UnderSavingTrying { .. }))
            {
                coached_laps.push(lap);
            }
        }
        assert_eq!(
            coached_laps.len(),
            2,
            "expected two cooldown-spaced UnderSavingTrying calls, got {coached_laps:?}"
        );
        assert!(
            coached_laps[1] - coached_laps[0] >= COACH_COOLDOWN_LAPS,
            "cooldown must be >= {COACH_COOLDOWN_LAPS} laps, got {coached_laps:?}"
        );
    }

    #[test]
    fn silent_ignore_nudges_once_then_auto_backoffs_engine_save_to_stint_push() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let s0 = snap_advisory(400.0, 1, 4.0, 15.0, 2, 0.0, 0.0);
        let _ = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        let s_act = snap_active(500.0, 1, 4.0, 0.1, None);

        // 3 clean zero-coast laps -> 1 nudge on lap 7.
        for lap in 5..=7_u32 {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_act), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.50),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(0.0),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            if lap < 7 {
                assert!(ev.is_empty(), "lap {lap} should not nudge yet: {ev:?}");
            } else {
                assert!(
                    matches!(ev.as_slice(), [FuelSaveEvent::SilentIgnoreNudge { .. }]),
                    "expected SilentIgnoreNudge on 3rd clean zero-coast lap, got {ev:?}"
                );
            }
        }
        // 2 more zero-coast laps -> AutoBackoff on lap 9.
        for lap in 8..=9_u32 {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_act), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.50),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(0.1),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            if lap == 8 {
                assert!(ev.is_empty());
            } else {
                assert_eq!(ev, vec![FuelSaveEvent::AutoBackoff { stint: 1 }]);
                assert_eq!(tracker.state(), FuelSaveState::BackedOff);
                assert!(!tracker.is_active());
            }
        }
    }

    #[test]
    fn target_banked_uses_dual_gate_and_reentry_deadband() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let s0 = snap_advisory(400.0, 1, 4.0, 15.0, 2, 0.0, 0.05);
        let _ = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));

        // Gate 1 met (plain StayOut p_dry = 0.0), Gate 2 NOT met (margin 0.15 < 0.05 + 0.25 = 0.30):
        let s1 = snap_active(500.0, 1, 1.0, 0.0, None);
        let mut t1 = make_tick(6, 0, AutoFuelSaving::Auto, Some(&s1), &orders, &profile);
        t1.push_margin_laps_to_target = Some(0.15);
        assert!(tracker.tick(&t1).is_empty(), "margin below 0.30 must not bank");

        // Both gates met on 1st snapshot (needs >= 2 snapshots):
        let s2 = snap_active(600.0, 1, 0.5, 0.0, None);
        let mut t2 = make_tick(7, 0, AutoFuelSaving::Auto, Some(&s2), &orders, &profile);
        t2.push_margin_laps_to_target = Some(0.35);
        assert!(tracker.tick(&t2).is_empty(), "1st banked snapshot must wait for 2nd");

        // 2nd snapshot -> TargetBanked!
        let s3 = snap_active(700.0, 1, 0.5, 0.0, None);
        let mut t3 = make_tick(8, 0, AutoFuelSaving::Auto, Some(&s3), &orders, &profile);
        t3.push_margin_laps_to_target = Some(0.35);
        assert_eq!(
            tracker.tick(&t3),
            vec![FuelSaveEvent::TargetBanked {
                stint: 1,
                clear_adoption: true
            }]
        );
        assert_eq!(tracker.state(), FuelSaveState::TargetBanked);

        // Re-entry deadband: 1.0% save with StayOut p_dry = 0.02 (<= 3%) must NOT re-initiate!
        let s_small = snap_advisory(800.0, 1, 1.0, 12.0, 2, 0.0, 0.02);
        let t_dead = make_tick(9, 0, AutoFuelSaving::Auto, Some(&s_small), &orders, &profile);
        assert!(
            tracker.tick(&t_dead).is_empty(),
            "1.0% save must stay inside re-entry deadband"
        );

        // Re-entry: >= 1.5% save (or StayOut p_dry > 3%) re-initiates cleanly.
        let s_reenter = snap_advisory(900.0, 1, 2.0, 12.0, 2, 0.0, 0.04);
        let t_re = make_tick(
            10,
            0,
            AutoFuelSaving::Auto,
            Some(&s_reenter),
            &orders,
            &profile,
        );
        let ev_re = tracker.tick(&t_re);
        assert!(
            matches!(ev_re.as_slice(), [FuelSaveEvent::AutoInitiate { .. }]),
            "expected re-entry above deadband, got {ev_re:?}"
        );
    }

    #[test]
    fn explicit_multi_stint_driver_order_coaches_even_when_off_and_never_prematurely_banks_or_backoffs()
    {
        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(1, StintFuelTarget::TargetBurn(3.3));
        orders.stint_fuel.insert(2, StintFuelTarget::TargetBurn(3.3));
        orders.stint_fuel.insert(3, StintFuelTarget::Push);

        let mut tracker = FuelSaveTracker::new();
        let follows = Some(StopForecast {
            share: 0.9,
            lap_p10: 19,
            lap_median: 20,
            lap_p90: 21,
            compound: Compound::from_name("Medium"),
            compound_share: 0.9,
            tyre_action: StopTyreAction::FullSet,
        });

        // Stint 1 with auto_fuel_saving = Off: must activate ActiveDriverOrder, must NOT fire
        // premature TargetBanked even when StayOut p_dry == 0 and push_margin is high, and must
        // NOT fire AutoBackoff after 5 zero-coast laps (instead coaching under-saving).
        let mut coached_stint1 = false;
        for lap in 2..=8_u32 {
            let snap = snap_active(f64::from(lap) * 100.0, 1, 5.7, 0.0, follows.clone());
            let mut t = make_tick(lap, 0, AutoFuelSaving::Off, Some(&snap), &orders, &profile);
            t.push_margin_laps_to_target = Some(2.0);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.50), // push burn, short of 3.30 target!
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(0.0),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            assert_eq!(tracker.state(), FuelSaveState::ActiveDriverOrder);
            for e in &ev {
                assert!(
                    !matches!(
                        e,
                        FuelSaveEvent::TargetBanked { .. }
                            | FuelSaveEvent::AutoBackoff { .. }
                            | FuelSaveEvent::SilentIgnoreNudge { .. }
                    ),
                    "explicit non-final driver order must never prematurely bank or auto-backoff: {ev:?}"
                );
                if matches!(e, FuelSaveEvent::UnderSavingTrying { .. }) {
                    coached_stint1 = true;
                }
            }
        }
        assert!(
            coached_stint1,
            "explicit driver order on stint 1 must coach even when auto_fuel_saving == Off"
        );

        // Pit stop 1 -> Stint 2 (TargetBurn(3.3)): still actively coached.
        let snap_s2 = snap_active(2100.0, 2, 5.7, 0.0, follows);
        let t_s2 = make_tick(21, 1, AutoFuelSaving::Off, Some(&snap_s2), &orders, &profile);
        let _ = tracker.tick(&t_s2);
        assert_eq!(tracker.state(), FuelSaveState::ActiveDriverOrder);
        assert!(tracker.is_active());

        // Pit stop 2 -> Stint 3 (Push): switches cleanly to Idle and stops coaching.
        let snap_s3 = StrategySnapshot {
            at_s: 4100.0,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![plan_summary(Move::StayOut, 0.0, 0.0, 2, None)],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let t_s3 = make_tick(41, 2, AutoFuelSaving::Off, Some(&snap_s3), &orders, &profile);
        let ev_s3 = tracker.tick(&t_s3);
        assert_eq!(tracker.state(), FuelSaveState::Idle);
        assert!(!tracker.is_active());
        assert!(ev_s3.is_empty());
    }
}
