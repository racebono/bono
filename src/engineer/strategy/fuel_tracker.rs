//! Pure-Rust closed-loop fuel/VE saving coaching state machine (`FuelSaveTracker`).
//!
//! Runs alongside `StrategyController` / `PulseTracker` (gated on `has_strategy_engine()`),
//! deciding when to auto-adopt or propose saving, confirming on-target execution, distinguishing
//! true over-lifting from free slipstream/FCY fuel surpluses, coaching under-saving with cooldown,
//! auto-backing off unheeded engine-initiated saving, and managing dual-gated `TargetBanked`
//! hysteresis while always respecting explicit driver multi-stint schedules.

use super::{
    DEFAULT_SAVE_CUSHION_LAPS, Move, SaveGoal,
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
/// Minimum paired position gain (places, > 2 SE) for `Auto` initiation — handles timed-race
/// last-lap splashes where finishing a lap down truncates `common_lap_times` `time_s_mean`.
pub const AUTO_MIN_POS_GAIN: f64 = 0.50;
/// Minimum paired position gain (places, > 2 SE) to speak a one-time `Proposed` offer.
pub const PROPOSE_MIN_POS_GAIN: f64 = 0.25;
/// Minimum signal-to-noise ratio (`pos_mean / pos_se`) required for position-based initiation.
const POS_GAIN_Z: f64 = 2.0;
/// Maximum `save_pct` (%) for automatic initiation (`Auto` mode); heavier wins propose only.
pub const AUTO_MAX_SAVE_PCT: f64 = 6.0;
/// Additional lap buffer above effective push margin required to declare `TargetBanked`.
pub const TARGET_BANKED_EXTRA_LAPS: f64 = 0.25;
/// Cooldown (laps) between repeated over-saving or under-saving coaching cues.
pub const COACH_COOLDOWN_LAPS: u32 = 3;
/// Default periodic fuel-saving progress update cadence (laps) while actively saving.
pub const FUEL_UPDATE_INTERVAL_LAPS: u32 = 3;
/// Minimum required-saving shift (percentage points, held for 2 snapshots) to emit an update.
const TARGET_SHIFT_MIN_PCT: f64 = 1.0;
/// Maximum `plain_stay.stops_mean - save_plan.stops_mean` gap to consider the stop delta closed.
const PAIRED_STOPS_GAP_MAX: f64 = 0.05;
/// Minimum drop in `plain_stay.stops_mean` from baseline to treat a closed gap as banked (not failed).
const PAIRED_STOPS_DROP_MIN: f64 = 0.50;
/// Races a root needs before [`FuelSaveTracker`] acts on it. The worker publishes from 64 races, few
/// enough for chance alone to start, end or change a save.
pub(crate) const MIN_ROOT_RACES: usize = 256;
/// Minimum extra mean stops above Bono's last offered save plan before warning on a weak explicit order.
const WEAK_ORDER_EXTRA_STOPS_MIN: f64 = 0.50;

/// One-shot fuel-saving speech kinds that `StrategyController` can re-arm if dropped before playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuelSaveDropKind {
    Proposed,
    TargetBanked,
    Aborted,
    WeakSaveOrder,
    PhaseTransition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhaseCueHint {
    UntilLap(u32),
    PushForNow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoPhaseMode {
    OpeningPush,
    Saving,
}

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
    pub phase_hint: Option<PhaseCueHint>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FuelSaveEvent {
    AutoInitiate { cue: FuelSaveCue },
    Proposed { cue: FuelSaveCue },
    PhaseTransition {
        lap: u32,
        next_cue: Option<FuelSaveCue>,
    },
    OnTarget { cue: FuelSaveCue },
    OverSavingEaseOff { cue: FuelSaveCue },
    OverSavingDropZone { cue: FuelSaveCue },
    UnderSavingTrying { cue: FuelSaveCue },
    SilentIgnoreNudge { cue: FuelSaveCue },
    AutoBackoff { stint: u32 },
    TargetBanked { stint: u32, clear_adoption: bool },
    Aborted { stint: u32, clear_adoption: bool },
    OrderConflict {
        cue: FuelSaveCue,
        active_target: super::orders::StintFuelTarget,
    },
    ProgressUpdate {
        cue: FuelSaveCue,
        actual_save_pct: f64,
        margin_laps: Option<f64>,
        push_from_lap: Option<u32>,
    },
    WeakSaveOrder {
        active_save_pct: f64,
        order_stops_mean: f64,
        offered_stops_mean: f64,
    },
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
    pub stint_start_lap: u32,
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
    /// Current fuel (L) or virtual energy (% VE) left, used for save-then-push lap arithmetic.
    pub fuel_left: Option<f64>,
    /// Current lap progress fraction in `0.0..=1.0`, used for save-then-push lap arithmetic.
    pub lap_fraction: Option<f64>,
    /// Remaining laps to the chequered flag from current position (`FuelPlan` nominal laps).
    pub laps_to_flag: Option<f64>,
    pub last_lap: Option<LapFeedback>,
    /// Most recent completed lap number even while its validity verdict (`LastLap.invalid`) is
    /// still pending, so newly activated saving never scores that pre-saving lap once it settles.
    pub last_completed_lap: Option<u32>,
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

/// Computes remaining fuel/VE margin in laps at **push burn** against the active saving target
/// (chequered flag on the final stint, `orders.stop_lap` on an anchored non-final stint, or
/// projected `follows.lap_median` on an unanchored non-final stint). Returns `None` if remaining
/// resource, push burn, or target laps cannot be determined.
pub fn compute_push_margin_laps_to_target(
    fuel_left: Option<f64>,
    base_push_burn: Option<f64>,
    current_lap: u32,
    lap_fraction: Option<f64>,
    laps_to_flag: Option<f64>,
    orders: &DriverStrategyOrders,
    strategy: Option<&StrategySnapshot>,
) -> Option<f64> {
    let remaining = fuel_left.filter(|v| v.is_finite() && *v >= 0.0)?;
    let push_burn = base_push_burn.filter(|b| b.is_finite() && *b > 0.0)?;
    let frac = lap_fraction
        .filter(|f| f.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let stay_plan = active_stay_plan(orders, strategy);
    let top = stay_plan.or_else(|| strategy.and_then(|s| s.plans.first()));
    let is_final_stint = stay_plan.is_some_and(plan_reaches_flag);
    let flag_laps = laps_to_flag.filter(|n| n.is_finite() && *n > 0.0);

    let target_laps = if is_final_stint {
        flag_laps?
    } else if let Some(super::orders::StopLapOrder::ExactLap(stop_lap)) = orders.stop_lap {
        if stop_lap < current_lap {
            return None;
        }
        let to_stop = f64::from(stop_lap - current_lap) + (1.0 - frac);
        flag_laps.map_or(to_stop, |flag| to_stop.min(flag))
    } else if let Some(super::orders::StopLapOrder::MinLap(min_lap)) = orders.stop_lap {
        let stop_lap = top.and_then(|p| p.follows.as_ref())?.lap_median.max(min_lap);
        if stop_lap < current_lap {
            return None;
        }
        let to_stop = f64::from(stop_lap - current_lap) + (1.0 - frac);
        flag_laps.map_or(to_stop, |flag| to_stop.min(flag))
    } else if let Some(follows) = top.and_then(|p| p.follows.as_ref()) {
        if follows.lap_median < current_lap {
            return None;
        }
        let to_stop = f64::from(follows.lap_median - current_lap) + (1.0 - frac);
        flag_laps.map_or(to_stop, |flag| to_stop.min(flag))
    } else {
        flag_laps?
    };

    Some(remaining / push_burn - target_laps)
}

/// Computes the 1-based lap number from which the pilot can switch back to full push while still
/// reaching `target_lap` (the planned pit-stop lap, or flag lap on the final stint) with
/// `cushion_laps` of push fuel in hand, assuming they keep burning `actual_burn` until then.
/// Returns `None` when not saving, when already able to push now, or when no full push lap exists
/// strictly before `target_lap`.
pub fn compute_push_from_lap(
    current_lap: u32,
    lap_fraction: f64,
    target_lap: f64,
    fuel_left: f64,
    push_burn: f64,
    actual_burn: f64,
    cushion_laps: f64,
) -> Option<u32> {
    if !lap_fraction.is_finite()
        || !target_lap.is_finite()
        || !fuel_left.is_finite()
        || fuel_left < 0.0
        || !push_burn.is_finite()
        || push_burn <= 0.0
        || !actual_burn.is_finite()
        || actual_burn <= 0.0
        || !cushion_laps.is_finite()
        || cushion_laps < 0.0
    {
        return None;
    }
    let saved_per_lap = push_burn - actual_burn;
    if saved_per_lap <= 1e-6 {
        return None;
    }
    let frac = lap_fraction.clamp(0.0, 1.0);
    let remaining_laps = (target_lap - f64::from(current_lap)) + (1.0 - frac);
    if remaining_laps <= 1.0 {
        return None;
    }
    let shortfall = (remaining_laps + cushion_laps) * push_burn - fuel_left;
    if shortfall <= 0.0 {
        return None;
    }
    let save_laps_needed = shortfall / saved_per_lap;
    if !save_laps_needed.is_finite() || save_laps_needed >= remaining_laps {
        return None;
    }
    let push_lap = (f64::from(current_lap) + frac + save_laps_needed).ceil() as u32;
    (push_lap > current_lap && f64::from(push_lap) < target_lap).then_some(push_lap)
}

/// Resolves the target lap number (planned stop lap on non-final stints, or continuous flag lap
/// on the final stint) matching `compute_push_margin_laps_to_target`.
fn target_lap_for_stint(
    current_lap: u32,
    lap_fraction: f64,
    laps_to_flag: Option<f64>,
    orders: &DriverStrategyOrders,
    strategy: Option<&StrategySnapshot>,
) -> Option<f64> {
    let frac = lap_fraction.clamp(0.0, 1.0);
    let stay_plan = active_stay_plan(orders, strategy);
    let top = stay_plan.or_else(|| strategy.and_then(|s| s.plans.first()));
    let is_final_stint = stay_plan.is_some_and(plan_reaches_flag);
    let flag_lap = laps_to_flag
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| f64::from(current_lap) - 1.0 + frac + n);

    if is_final_stint {
        return flag_lap;
    }
    let stop_lap = match orders.stop_lap {
        Some(super::orders::StopLapOrder::ExactLap(l)) => Some(l),
        Some(super::orders::StopLapOrder::MinLap(min_l)) => {
            top.and_then(|p| p.follows.as_ref()).map(|f| f.lap_median.max(min_l))
        }
        None => top.and_then(|p| p.follows.as_ref()).map(|f| f.lap_median),
    };
    if let Some(stop_lap) = stop_lap {
        if stop_lap < current_lap {
            return None;
        }
        let stop = f64::from(stop_lap);
        Some(flag_lap.map_or(stop, |flag| stop.min(flag)))
    } else {
        flag_lap
    }
}

/// Projected next stop lap for the current stint (for last-3-laps fuel countdown updates).
fn projected_stop_lap(
    orders: &DriverStrategyOrders,
    strategy: Option<&StrategySnapshot>,
) -> Option<u32> {
    let stay_plan = active_stay_plan(orders, strategy);
    let top = stay_plan.or_else(|| strategy.and_then(|s| s.plans.first()));
    if stay_plan.is_some_and(plan_reaches_flag) {
        return None;
    }
    match orders.stop_lap {
        Some(super::orders::StopLapOrder::ExactLap(l)) => Some(l),
        Some(super::orders::StopLapOrder::MinLap(min_l)) => {
            top.and_then(|p| p.follows.as_ref()).map(|f| f.lap_median.max(min_l))
        }
        None => top.and_then(|p| p.follows.as_ref()).map(|f| f.lap_median),
    }
}

/// Minimum `plain_stay.stops_mean - save_plan.stops_mean` required for an accepted live save plan
/// to initiate or stay live in `plans[1..]`.
pub(crate) const ACCEPT_SAVE_MIN_STOPS_CUT: f64 = 0.25;

/// Returns the first valid saving plan in `snap.plans` for `accept_save_plan`: prefers a leading
/// (`plans[0]`) valid save (stop-cutting `CutStopAcrossRace | SkipFinalSplash`, or `BridgeToEvent`
/// when it wins `plans[0]`), otherwise the first stop-cutting `CutStopAcrossRace | SkipFinalSplash`
/// in `plans[1..]` that passes `MAX_P_DRY_GATE` and cuts at least `ACCEPT_SAVE_MIN_STOPS_CUT` stops
/// vs plain `StayOut`. A leading save may cut fewer when it gains enough for Bono to have offered
/// it, so accepting that offer starts it.
pub(crate) fn find_accepted_save_plan<'a>(
    snap: &'a StrategySnapshot,
) -> Option<&'a super::search::PlanSummary> {
    let plain_stay = snap.plans.iter().find(|p| matches!(p.r#move, Move::StayOut));
    let cuts_stops = |p: &super::search::PlanSummary, leads: bool| {
        plain_stay.is_none_or(|st| {
            let cut = st.expected.stops_mean - p.expected.stops_mean;
            cut >= ACCEPT_SAVE_MIN_STOPS_CUT
                || (leads
                    && cut > PAIRED_STOPS_GAP_MAX
                    && offer_gain_clears(p.lead_over_stay_out))
        })
    };
    let valid_save = |p: &super::search::PlanSummary, leads: bool| {
        p.expected.p_dry <= MAX_P_DRY_GATE
            && match p.r#move {
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash,
                    ..
                } => cuts_stops(p, leads),
                Move::StayOutSave {
                    goal: SaveGoal::BridgeToEvent,
                    ..
                } => leads,
                _ => false,
            }
    };
    if let Some(first) = snap.plans.first()
        && valid_save(first, true)
    {
        return Some(first);
    }
    snap.plans.iter().skip(1).find(|p| valid_save(p, false))
}

/// Whether `snap.advisory_save` holds a live saving move that `SearchSession` will actually adopt
/// once `SyncAdoption(true)` or `accept_save_plan` takes effect (excludes push-blocked advisories).
fn has_adoptable_advisory(
    snap: &StrategySnapshot,
    orders: &DriverStrategyOrders,
    current_stint: u32,
    race_lap: u32,
    stint_lap: u32,
) -> bool {
    snap.advisory_save.as_ref().is_some_and(|adv| {
        !matches!(
            adv.r#move,
            Move::StayOutSave { goal, .. }
                if goal_blocked_by_push(orders, current_stint, race_lap, stint_lap, goal)
        )
    })
}

/// Returns the active staying-out plan for stop-lap, push-margin, and final-stint checks: prefers
/// the active accepted saving plan when `accept_save_plan` is enabled, otherwise a leading
/// `StayOutSave`, falling back to the first `stays_out()` plan.
pub(crate) fn active_stay_plan<'a>(
    orders: &DriverStrategyOrders,
    strategy: Option<&'a StrategySnapshot>,
) -> Option<&'a super::search::PlanSummary> {
    let snap = strategy?;
    if orders.accept_save_plan
        && let Some(save) = find_accepted_save_plan(snap)
    {
        return Some(save);
    }
    if let Some(first) = snap.plans.first()
        && matches!(first.r#move, Move::StayOutSave { .. })
    {
        return Some(first);
    }
    snap.plans.iter().find(|p| p.r#move.stays_out())
}
/// Maximum `StopForecast::share` for a staying-out plan to count as reaching the chequered flag
/// (final stint / dual-gate hold band) rather than projecting another stop.
const FINAL_STINT_MAX_STOP_SHARE: f64 = 0.50;
/// Maximum `StopForecast::share` for plain `StayOut` to clear `TargetBanked` on a final stint
/// (at least 95% of push-pace simulations reach the flag without a splash).
const TARGET_BANKED_MAX_STOP_SHARE: f64 = 0.05;

/// Whether `goal` conflicts with an explicit `Push` driver order on its target stint scope
/// (`SkipFinalSplash` stretches to the flag -> final stint; `CutStopAcrossRace` and
/// `BridgeToEvent` have a pit stop ahead -> non-final stint). Shared by `SearchSession` and
/// `FuelSaveTracker` so adoption and tracker initiation can never diverge.
pub(crate) fn goal_blocked_by_push(
    orders: &super::orders::DriverStrategyOrders,
    stint: u32,
    race_lap: u32,
    stint_lap: u32,
    goal: SaveGoal,
) -> bool {
    match goal {
        SaveGoal::SkipFinalSplash => matches!(
            orders.resolve_target_at(stint, race_lap, stint_lap, true).1,
            super::orders::StintFuelTarget::Push
        ),
        SaveGoal::CutStopAcrossRace | SaveGoal::BridgeToEvent => matches!(
            orders.resolve_target_at(stint, race_lap, stint_lap, false).1,
            super::orders::StintFuelTarget::Push
        ),
        SaveGoal::DriverOrder => false,
    }
}

/// Whether a staying-out plan projects reaching the chequered flag without another stop (ignoring
/// rare Monte Carlo outlier stops below 50% share).
pub(crate) fn plan_reaches_flag(plan: &super::search::PlanSummary) -> bool {
    plan.follows
        .as_ref()
        .is_none_or(|f| f.share < FINAL_STINT_MAX_STOP_SHARE)
}

/// Whether a plain push `Move::StayOut` plan actually reaches the active saving target without
/// taking an extra/earlier stop: true on final stints (`follows` absent or `<= max_flag_stop_share`)
/// or when anchored on an `ExactLap(L)` whose stop lap `plain_stay` reaches
/// (`follows.lap_median >= L`).
fn plain_stay_reaches_target(
    plain_stay: &super::search::PlanSummary,
    orders: &DriverStrategyOrders,
    max_flag_stop_share: f64,
) -> bool {
    if plain_stay
        .follows
        .as_ref()
        .is_none_or(|f| f.share <= max_flag_stop_share)
    {
        return true;
    }
    if let Some(super::orders::StopLapOrder::ExactLap(target_lap)) = orders.stop_lap {
        return plain_stay
            .follows
            .as_ref()
            .is_some_and(|f| f.lap_median >= target_lap);
    }
    false
}

/// Minimum expected time gain (s) to speak a one-time `Proposed` offer.
pub const PROPOSE_MIN_GAIN_S: f64 = 4.0;

/// `plan`'s peak saving percentage for `stint` when it is a real saving within the pilot's
/// `max_save_pct` cap and what the car can save (`profile.s_max`), otherwise `None`.
pub(crate) fn usable_save_pct(
    plan: &super::StintFuelPlan,
    stint: u32,
    max_save_pct: Option<f64>,
    profile: Option<&FuelSaveProfile>,
) -> Option<f64> {
    let pct = plan.max_save_pct_for(stint);
    (pct.is_finite()
        && pct > 0.1
        && max_save_pct.is_none_or(|cap| pct <= cap + 1e-6)
        && profile.is_none_or(|p| pct <= p.s_max + 1e-3))
    .then_some(pct)
}

/// Whether a saving plan's `lead` over the best plan without it is enough for Bono to offer it.
pub(crate) fn offer_gain_clears(lead: Option<super::LeadDelta>) -> bool {
    lead.is_some_and(|l| {
        (l.time_s_mean >= PROPOSE_MIN_GAIN_S && l.pos_mean >= 0.0)
            || (l.pos_mean >= PROPOSE_MIN_POS_GAIN && l.pos_mean > POS_GAIN_Z * l.pos_se)
    })
}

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
    /// True once an active save aborts on this stint: Bono starts and offers no more saves in it
    /// until the pilot accepts one anew. An acceptance from before the abort doesn't count.
    aborted_this_stint: bool,
    /// Explicit driver target that already banked on this stint, preventing infinite
    /// `TargetBanked` / `UnderSavingTrying` loops until the driver changes the target or the
    /// re-entry deadband is breached.
    banked_driver_target: Option<super::orders::StintFuelTarget>,
    /// True after `AutoInitiate` until a post-adoption snapshot (`advisory_save.is_none()` on a
    /// newer `at_s`, or `StayOutSave` in `plans[0]`) confirms the worker has adopted saving.
    awaiting_adopted_snapshot: bool,
    adopted_snap_at_s: Option<f64>,
    last_abort_snap_at_s: Option<f64>,
    abort_snapshots: u32,
    /// Stint on which the pilot already heard the case for saving (an offer, a started save or an
    /// `OrderConflict`), so a later `Push` order isn't argued with.
    conflict_warned_stint: Option<u32>,
    /// `plain_stay.expected.stops_mean` and `save_plan.expected.stops_mean` recorded when saving
    /// began (when saving cut > `PAIRED_STOPS_GAP_MAX` stops), used to distinguish genuine
    /// stop-count banking from a failed save.
    baseline_push_stops_mean: Option<f64>,
    baseline_save_stops_mean: Option<f64>,
    /// Last observed `save_plan.expected.stops_mean` while saving still cut stops, used as a
    /// comparison fallback if the save move disappears from `plans`.
    last_save_stops_mean: Option<f64>,
    last_paired_snap_at_s: Option<f64>,
    paired_banked_snapshots: u32,
    paired_failed_snapshots: u32,
    /// `stops_mean` and target save percentage of the last stop-cutting plan Bono offered on this
    /// stint, used to warn once if an explicit driver `SavePct`/`TargetBurn` order averages >= 0.5
    /// stops more.
    last_offered_save_stops_mean: Option<f64>,
    last_offered_save_pct: Option<f64>,
    /// Most recent `Move::StayOut` `stops_mean` seen in this stint (cached before `DriverOrder`
    /// replaces `Move::StayOut` in `SearchSession`), used by `WeakSaveOrder` to tell whether an
    /// explicit order already cuts stops after a weather shift.
    last_plain_stay_stops_mean: Option<f64>,
    /// `(last_snap_at_s, consecutive_snaps)` while `|req_save_pct - announced_save_pct| >= 1.0`.
    pending_target_shift: Option<(f64, u32)>,
    /// Last lap on which any fuel-saving status, confirmation, or coaching cue was emitted.
    last_update_lap: Option<u32>,
    /// True after `UnderSavingTrying` until the pilot logs a clean lap back on or ahead of target.
    needs_recovery_confirm: bool,
    weak_order_warned_stint: Option<u32>,
    weak_order_checked_target: Option<super::orders::StintFuelTarget>,
    weak_order_eval_target: Option<super::orders::StintFuelTarget>,
    weak_order_eval_snaps: u32,
    last_weak_order_snap_at_s: Option<f64>,
    weak_order_snaps: u32,
    /// True when an `Idle` final stint has observed tight push margin, enabling a one-shot
    /// `TargetBanked` once the driver builds >= effective margin + 0.25 laps.
    idle_final_stint_saw_tight: bool,
    /// Deferred re-emit flags set when the scheduler drops a one-shot `TargetBanked` or `Aborted`,
    /// together with the resolved `StintFuelTarget` active when the call was originally emitted so
    /// a subsequent driver order change discards the stale re-emit.
    reemit_banked: bool,
    reemit_aborted: bool,
    reemit_driver_target: Option<super::orders::StintFuelTarget>,
    last_resolved_driver_target: Option<super::orders::StintFuelTarget>,
    /// Tracks `orders.accept_save_plan` across ticks and whether a `Push` order was observed while
    /// `BackedOff`, so explicitly re-accepting saving after `AutoBackoff` exits `BackedOff`.
    last_accept_save_plan: bool,
    backed_off_saw_push: bool,
    /// Last resolved explicit driver-order `(stint, active_schedule, phase_idx)` for detecting
    /// genuine intra-stint phase boundary transitions on the same schedule.
    last_order_phase: Option<(u32, super::orders::StintFuelSchedule, usize)>,
    /// Current phase mode of a stateless `ActiveAuto` multi-phase plan (`OpeningPush` vs `Saving`).
    active_auto_phase: Option<AutoPhaseMode>,
    auto_phase_flip_snaps: u32,
    last_auto_phase_snap_at_s: Option<f64>,
    /// Most recent emitted `PhaseTransition` `(stint, lap, next_cue)` and pending re-emit slot if
    /// dropped before speaking.
    last_emitted_phase_transition: Option<(u32, u32, Option<FuelSaveCue>)>,
    reemit_phase_transition: Option<(u32, Option<FuelSaveCue>)>,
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

    /// Whether no save will be started or offered in `stint`: one was called off there, the pilot
    /// turned saving down, or the next tick will see that they cancelled the accepted plan.
    pub(crate) fn stays_quiet_in(&self, stint: u32, accept_save_plan: bool) -> bool {
        !accept_save_plan
            && (self.last_accept_save_plan
                || (self.stint == stint
                    && (self.aborted_this_stint || self.state == FuelSaveState::BackedOff)))
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.state,
            FuelSaveState::ActiveAuto | FuelSaveState::ActiveDriverOrder
        )
    }

    /// Records the `stops_mean` and target saving percentage of a stop-cutting saving plan Bono
    /// explicitly mentioned (e.g. in the L3 race-plan brief) so a weak explicit
    /// `SavePct`/`TargetBurn` order can still warn without false-warning on Bono's own figure.
    pub fn note_offered_save_plan(&mut self, stops_mean: f64, save_pct: f64) {
        if stops_mean.is_finite() {
            self.last_offered_save_stops_mean = Some(stops_mean);
        }
        if save_pct.is_finite() && save_pct > 0.1 {
            self.last_offered_save_pct = Some(save_pct);
        }
    }

    /// Re-arms a dropped one-shot fuel-saving speech call so it can re-emit on a later free tick
    /// while the stint and state still match.
    pub fn rearm_dropped(&mut self, kind: FuelSaveDropKind) {
        match kind {
            FuelSaveDropKind::Proposed => {
                self.proposed_this_stint = false;
                self.conflict_warned_stint = None;
                if self.state == FuelSaveState::Proposed {
                    self.state = FuelSaveState::Idle;
                }
            }
            FuelSaveDropKind::TargetBanked => {
                if self.state == FuelSaveState::TargetBanked {
                    self.reemit_banked = true;
                    self.reemit_driver_target = self.last_resolved_driver_target;
                }
            }
            FuelSaveDropKind::Aborted => {
                if self.state == FuelSaveState::Idle {
                    self.reemit_aborted = true;
                    self.reemit_driver_target = self.last_resolved_driver_target;
                }
            }
            FuelSaveDropKind::WeakSaveOrder => {
                self.weak_order_warned_stint = None;
                self.weak_order_checked_target = None;
                self.weak_order_eval_target = None;
                self.weak_order_eval_snaps = 0;
                self.weak_order_snaps = 0;
                self.last_weak_order_snap_at_s = None;
            }
            FuelSaveDropKind::PhaseTransition => {
                if let Some((stint, lap, cue)) = self.last_emitted_phase_transition.clone()
                    && stint == self.stint
                {
                    self.reemit_phase_transition = Some((lap, cue));
                    self.reemit_driver_target = self.last_resolved_driver_target;
                }
            }
        }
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
        self.aborted_this_stint = false;
        self.banked_driver_target = None;
        self.awaiting_adopted_snapshot = false;
        self.adopted_snap_at_s = None;
        self.last_abort_snap_at_s = None;
        self.abort_snapshots = 0;
        self.baseline_push_stops_mean = None;
        self.baseline_save_stops_mean = None;
        self.last_save_stops_mean = None;
        self.last_paired_snap_at_s = None;
        self.paired_banked_snapshots = 0;
        self.paired_failed_snapshots = 0;
        self.last_offered_save_stops_mean = None;
        self.last_offered_save_pct = None;
        self.last_plain_stay_stops_mean = None;
        self.pending_target_shift = None;
        self.last_update_lap = None;
        self.needs_recovery_confirm = false;
        self.weak_order_warned_stint = None;
        self.weak_order_checked_target = None;
        self.weak_order_eval_target = None;
        self.weak_order_eval_snaps = 0;
        self.last_weak_order_snap_at_s = None;
        self.weak_order_snaps = 0;
        self.idle_final_stint_saw_tight = false;
        self.reemit_banked = false;
        self.reemit_aborted = false;
        self.reemit_driver_target = None;
        self.last_resolved_driver_target = None;
        self.backed_off_saw_push = false;
        self.last_order_phase = None;
        self.active_auto_phase = None;
        self.auto_phase_flip_snaps = 0;
        self.last_auto_phase_snap_at_s = None;
        self.last_emitted_phase_transition = None;
        self.reemit_phase_transition = None;
    }

    fn reset_streaks(&mut self) {
        self.last_banked_snap_at_s = None;
        self.banked_snapshots = 0;
        self.last_abort_snap_at_s = None;
        self.abort_snapshots = 0;
        self.auto_phase_flip_snaps = 0;
        self.last_auto_phase_snap_at_s = None;
        self.baseline_push_stops_mean = None;
        self.baseline_save_stops_mean = None;
        self.last_save_stops_mean = None;
        self.last_paired_snap_at_s = None;
        self.paired_banked_snapshots = 0;
        self.paired_failed_snapshots = 0;
        self.pending_target_shift = None;
        self.last_update_lap = None;
        self.needs_recovery_confirm = false;
        self.weak_order_eval_target = None;
        self.weak_order_eval_snaps = 0;
        self.last_weak_order_snap_at_s = None;
        self.weak_order_snaps = 0;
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

        // Wait for the root to refine: under a second as a rule, and nothing below is lost meanwhile.
        if tick.in_pit_lane
            || tick
                .strategy
                .is_some_and(|s| s.races_simulated < MIN_ROOT_RACES)
        {
            return events;
        }

        if let Some(plain) = tick
            .strategy
            .and_then(|s| s.plans.iter().find(|p| matches!(p.r#move, Move::StayOut)))
        {
            self.last_plain_stay_stops_mean = Some(plain.expected.stops_mean);
        }

        let prev_accept_save_plan = self.last_accept_save_plan;
        // A new race may start with the old one's acceptance until the worker clears it with the
        // old snapshot, so one counts only once there's a snapshot to act on.
        self.last_accept_save_plan = tick.orders.accept_save_plan
            && (prev_accept_save_plan || tick.strategy.is_some());

        let is_final_stint = active_stay_plan(tick.orders, tick.strategy)
            .is_some_and(plan_reaches_flag);
        let stint_start_lap = tick.stint_start_lap.max(1);
        let stint_lap = tick.lap.saturating_sub(stint_start_lap).saturating_add(1);
        let active_schedule = tick
            .orders
            .resolve_stint_schedule(current_stint, is_final_stint);
        let (phase_idx, driver_target) = active_schedule.resolve_at(tick.lap, stint_lap);
        let has_later_saving = active_schedule.has_explicit_saving_from(tick.lap, stint_lap);
        let accept_revoked = prev_accept_save_plan && !tick.orders.accept_save_plan;
        if tick.orders.accept_save_plan && !prev_accept_save_plan {
            self.aborted_this_stint = false;
        }
        let order_changed = accept_revoked
            || self
                .reemit_driver_target
                .is_some_and(|prev| prev != driver_target);
        self.last_resolved_driver_target = Some(driver_target);
        let box_now_leads = tick
            .strategy
            .and_then(|s| s.plans.first())
            .is_some_and(|p| matches!(p.r#move, Move::BoxNow(_)));

        // Re-emit dropped one-shot transitions once radio is free, discarding stale re-emits if
        // the driver changed their order or `BoxNow` now leads on a pit-in lap.
        if self.reemit_banked {
            self.reemit_banked = false;
            self.reemit_driver_target = None;
            if self.state == FuelSaveState::TargetBanked && !order_changed && !box_now_leads {
                events.push(FuelSaveEvent::TargetBanked {
                    stint: current_stint,
                    clear_adoption: false,
                });
                return events;
            }
        }
        if self.reemit_aborted {
            self.reemit_aborted = false;
            self.reemit_driver_target = None;
            if self.aborted_this_stint
                && self.state == FuelSaveState::Idle
                && !order_changed
                && !box_now_leads
            {
                events.push(FuelSaveEvent::Aborted {
                    stint: current_stint,
                    clear_adoption: false,
                });
                return events;
            }
        }
        if let Some((lap, next_cue)) = self.reemit_phase_transition.take() {
            self.reemit_driver_target = None;
            if !order_changed && !box_now_leads {
                events.push(FuelSaveEvent::PhaseTransition { lap, next_cue });
                return events;
            }
        }

        let base_burn = tick
            .base_push_burn
            .or_else(|| tick.profile.map(|p| p.lap_burn))
            .filter(|b| b.is_finite() && *b > 0.0);

        let prev_order_phase = self.last_order_phase.take();
        self.last_order_phase = Some((current_stint, active_schedule.clone(), phase_idx));
        if let Some((prev_stint, prev_sched, prev_idx)) = prev_order_phase
            && prev_stint == current_stint
            && prev_sched == *active_schedule
            && phase_idx > prev_idx
            && active_schedule.is_multi_phase()
        {
            // Advance feedback lap floor past the previous phase's final lap so async `LastLap`
            // verdicts from the prior phase never trigger false coaching against the new phase.
            let boundary_lap = tick.lap.saturating_sub(1);
            let floor = tick
                .last_lap
                .map(|fb| fb.lap)
                .into_iter()
                .chain(tick.last_completed_lap)
                .chain(std::iter::once(boundary_lap))
                .max();
            self.last_feedback_lap = match (self.last_feedback_lap, floor) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            self.reset_streaks();

            // If a final-stint / ExactLap save-then-push order already emitted TargetBanked early,
            // suppress a duplicate PhaseTransition when until_lap arrives on the Push tail.
            let already_banked_to_push = self.state == FuelSaveState::TargetBanked
                && self.banked_this_stint
                && matches!(driver_target, super::orders::StintFuelTarget::Push);
            if !already_banked_to_push {
                let next_cue = match driver_target {
                    super::orders::StintFuelTarget::Push => {
                        if self.state == FuelSaveState::ActiveAuto {
                            events.push(FuelSaveEvent::SyncAdoption(false));
                        }
                        self.state = FuelSaveState::Idle;
                        self.active_save_pct = None;
                        self.banked_driver_target = None;
                        None
                    }
                    super::orders::StintFuelTarget::SavePct(p) => {
                        let req_save_pct = p.clamp(0.0, 95.0);
                        let target_burn =
                            base_burn.map_or(0.0, |base| base * (1.0 - req_save_pct / 100.0));
                        let goal = active_goal_from_strategy(tick.strategy).unwrap_or(
                            if is_final_stint {
                                SaveGoal::SkipFinalSplash
                            } else {
                                SaveGoal::CutStopAcrossRace
                            },
                        );
                        let hint = active_schedule
                            .next_transition_lap(tick.lap, stint_lap, stint_start_lap)
                            .and_then(|(until, next_t)| {
                                matches!(next_t, super::orders::StintFuelTarget::Push)
                                    .then_some(PhaseCueHint::UntilLap(until))
                            });
                        self.state = FuelSaveState::ActiveDriverOrder;
                        self.active_goal = Some(goal);
                        self.active_save_pct = Some(req_save_pct);
                        self.announced_save_pct = Some(req_save_pct);
                        self.last_update_lap = Some(tick.lap);
                        let cue = build_cue(
                            tick,
                            goal,
                            current_stint,
                            req_save_pct,
                            target_burn,
                            None,
                            hint,
                        );
                        self.announced_zone_count = Some(cue.zones.len());
                        Some(cue)
                    }
                    super::orders::StintFuelTarget::TargetBurn(b) => {
                        let req_save_pct = base_burn
                            .map_or(0.0, |base| ((1.0 - b / base) * 100.0).clamp(0.0, 95.0));
                        let goal = active_goal_from_strategy(tick.strategy).unwrap_or(
                            if is_final_stint {
                                SaveGoal::SkipFinalSplash
                            } else {
                                SaveGoal::CutStopAcrossRace
                            },
                        );
                        let hint = active_schedule
                            .next_transition_lap(tick.lap, stint_lap, stint_start_lap)
                            .and_then(|(until, next_t)| {
                                matches!(next_t, super::orders::StintFuelTarget::Push)
                                    .then_some(PhaseCueHint::UntilLap(until))
                            });
                        self.state = FuelSaveState::ActiveDriverOrder;
                        self.active_goal = Some(goal);
                        self.active_save_pct = Some(req_save_pct);
                        self.announced_save_pct = Some(req_save_pct);
                        self.last_update_lap = Some(tick.lap);
                        let cue = build_cue(
                            tick,
                            goal,
                            current_stint,
                            req_save_pct,
                            b,
                            None,
                            hint,
                        );
                        self.announced_zone_count = Some(cue.zones.len());
                        Some(cue)
                    }
                    super::orders::StintFuelTarget::Auto { .. } => None,
                };
                self.last_emitted_phase_transition =
                    Some((current_stint, tick.lap, next_cue.clone()));
                events.push(FuelSaveEvent::PhaseTransition {
                    lap: tick.lap,
                    next_cue,
                });
                return events;
            }
        }

        // The pilot cancelled the accepted plan: stay quiet for the rest of the stint, even if no
        // save was running or they ordered `Push` too, so a later one doesn't start against their
        // wish. An explicit saving target still applies below.
        if accept_revoked
            && matches!(
                driver_target,
                super::orders::StintFuelTarget::Push | super::orders::StintFuelTarget::Auto { .. }
            )
        {
            if self.state == FuelSaveState::ActiveAuto {
                events.push(FuelSaveEvent::SyncAdoption(false));
            }
            self.state = FuelSaveState::BackedOff;
            self.backed_off_saw_push = false;
            self.active_save_pct = None;
            self.awaiting_adopted_snapshot = false;
            self.adopted_snap_at_s = None;
            self.reset_streaks();
        }

        match driver_target {
            super::orders::StintFuelTarget::TargetBurn(burn)
            | super::orders::StintFuelTarget::SavePct(burn) => {
                // If this exact explicit target already banked on this stint, stay in TargetBanked
                // unless the driver changes their order or the re-entry deadband is breached.
                if self.state == FuelSaveState::TargetBanked
                    && self.banked_driver_target == Some(driver_target)
                {
                    let stay_p_dry = tick
                        .strategy
                        .and_then(|s| {
                            s.plans.iter().find(|p| {
                                matches!(
                                    p.r#move,
                                    Move::StayOut
                                        | Move::StayOutSave {
                                            goal: SaveGoal::DriverOrder,
                                            ..
                                        }
                                )
                            })
                        })
                        .map_or(0.0, |p| p.expected.p_dry);
                    let margin_breached = tick.push_margin_laps_to_target.is_some_and(|m| {
                        m.is_finite() && m < effective_push_margin_laps(tick.orders)
                    });
                    if stay_p_dry <= 0.03 && !margin_breached {
                        return events;
                    }
                    self.banked_driver_target = None;
                } else if self.banked_driver_target.is_some()
                    && self.banked_driver_target != Some(driver_target)
                {
                    self.banked_driver_target = None;
                    self.banked_this_stint = false;
                }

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
                    self.reemit_banked = false;
                    self.reemit_aborted = false;
                    self.announced_save_pct = Some(req_save_pct);
                    self.announced_zone_count =
                        tick.profile.map(|p| p.zones_for_target(req_save_pct).len());
                    self.last_update_lap = Some(tick.lap);
                    self.last_feedback_lap = tick
                        .last_lap
                        .map(|fb| fb.lap)
                        .or(tick.last_completed_lap);
                }
                let goal = active_goal_from_strategy(tick.strategy).unwrap_or(if is_final_stint {
                    SaveGoal::SkipFinalSplash
                } else {
                    SaveGoal::CutStopAcrossRace
                });
                self.active_save_pct = Some(req_save_pct);
                self.active_goal = Some(goal);

                // TargetBanked is disabled on unanchored non-final explicit driver orders (and
                // `MinLap`, which is only a lower bound) so an early-stint burn target is never
                // cancelled just because plain StayOut + future stops clears p_dry.
                let allow_banked = is_final_stint
                    || matches!(
                        tick.orders.stop_lap,
                        Some(super::orders::StopLapOrder::ExactLap(_))
                    );
                if allow_banked && self.check_target_banked(tick, true, false) {
                    self.state = FuelSaveState::TargetBanked;
                    self.banked_this_stint = true;
                    self.banked_driver_target = Some(driver_target);
                    self.active_save_pct = None;
                    events.push(FuelSaveEvent::TargetBanked {
                        stint: current_stint,
                        clear_adoption: false,
                    });
                    return events;
                }

                // Warn once if an explicit saving order averages >= 0.5 more stops than Bono's
                // last offered saving plan for this stint (no prior offer -> stay silent).
                // - Require a matching `SaveGoal::DriverOrder` plan (within 0.5% of `req_save_pct`)
                //   so stale pre-order `StayOut` or older `DriverOrder` snapshots never warn falsely.
                // - Judge each `driver_target` once after two matching roots so a later weather
                //   shift cannot trigger a stale warning against an older dry offer.
                // - Do not warn when the pilot pinned at least Bono's own offered percentage
                //   (single-stint pin of a multi-stint offer) or when the order already cuts >= 0.5
                //   stops relative to plain `StayOut` (e.g. rain added +1 stop to all plans).
                if self.weak_order_eval_target != Some(driver_target) {
                    self.weak_order_eval_target = Some(driver_target);
                    self.weak_order_eval_snaps = 0;
                    self.weak_order_snaps = 0;
                    self.last_weak_order_snap_at_s = None;
                }
                if let Some(offered_stops) = self.last_offered_save_stops_mean
                    && self.weak_order_warned_stint != Some(current_stint)
                    && self.weak_order_checked_target != Some(driver_target)
                    && let Some(snap) = tick.strategy
                    && let Some(order_plan) = snap.plans.iter().find(|p| {
                        matches!(
                            &p.r#move,
                            Move::StayOutSave {
                                goal: SaveGoal::DriverOrder,
                                plan,
                            } if (plan.save_pct_at(current_stint, tick.lap, stint_lap) - req_save_pct).abs() <= 0.5
                        )
                    })
                {
                    let distinct_snap = self
                        .last_weak_order_snap_at_s
                        .is_none_or(|prev| (snap.at_s - prev).abs() >= 1e-6);
                    if distinct_snap {
                        self.last_weak_order_snap_at_s = Some(snap.at_s);
                        self.weak_order_eval_snaps = self.weak_order_eval_snaps.saturating_add(1);
                        let order_stops = order_plan.expected.stops_mean;
                        let cuts_vs_plain = snap
                            .plans
                            .iter()
                            .find(|p| matches!(p.r#move, Move::StayOut))
                            .map(|st| st.expected.stops_mean)
                            .or(self.last_plain_stay_stops_mean)
                            .is_some_and(|ps| ps - order_stops >= WEAK_ORDER_EXTRA_STOPS_MIN);
                        let matches_offered_pct = self
                            .last_offered_save_pct
                            .is_some_and(|offered_pct| req_save_pct >= offered_pct - 0.5);
                        if !cuts_vs_plain
                            && !matches_offered_pct
                            && order_stops >= offered_stops + WEAK_ORDER_EXTRA_STOPS_MIN
                        {
                            self.weak_order_snaps = self.weak_order_snaps.saturating_add(1);
                        } else {
                            self.weak_order_snaps = 0;
                        }
                    }
                    if self.weak_order_snaps >= 2 {
                        self.weak_order_warned_stint = Some(current_stint);
                        self.weak_order_checked_target = Some(driver_target);
                        self.weak_order_snaps = 0;
                        events.push(FuelSaveEvent::WeakSaveOrder {
                            active_save_pct: req_save_pct,
                            order_stops_mean: order_plan.expected.stops_mean,
                            offered_stops_mean: offered_stops,
                        });
                        return events;
                    } else if self.weak_order_eval_snaps >= 2 && self.weak_order_snaps == 0 {
                        self.weak_order_checked_target = Some(driver_target);
                    }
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
                if self.state == FuelSaveState::BackedOff {
                    self.backed_off_saw_push = true;
                } else if !(self.state == FuelSaveState::TargetBanked && self.banked_this_stint) {
                    self.state = FuelSaveState::Idle;
                }
                self.active_save_pct = None;
                self.banked_driver_target = None;
                if was_auto {
                    events.push(FuelSaveEvent::SyncAdoption(false));
                }
                if !has_later_saving && !self.banked_this_stint {
                    self.check_push_order_conflict(tick, current_stint, base_burn, &mut events);
                }
                return events;
            }
            super::orders::StintFuelTarget::Auto { max_save_pct } => {
                self.banked_driver_target = None;
                if self.state == FuelSaveState::ActiveDriverOrder {
                    self.state = FuelSaveState::Idle;
                    self.active_save_pct = None;
                    self.reset_streaks();
                }
                if self.state == FuelSaveState::BackedOff {
                    if tick.orders.accept_save_plan
                        && (!prev_accept_save_plan || self.backed_off_saw_push)
                    {
                        self.state = FuelSaveState::Idle;
                        self.backed_off_saw_push = false;
                        self.reset_streaks();
                    } else {
                        return events;
                    }
                }
                if self.state == FuelSaveState::ActiveAuto {
                    if !tick.orders.accept_save_plan && tick.mode != AutoFuelSaving::Auto {
                        self.state = FuelSaveState::Idle;
                        self.active_save_pct = None;
                        self.awaiting_adopted_snapshot = false;
                        self.adopted_snap_at_s = None;
                        self.reset_streaks();
                        events.push(FuelSaveEvent::SyncAdoption(false));
                        return events;
                    }
                    self.tick_active_auto(tick, current_stint, base_burn, &mut events);
                    return events;
                }
                self.tick_idle_or_proposed(
                    tick,
                    current_stint,
                    is_final_stint,
                    max_save_pct,
                    base_burn,
                    &mut events,
                );
            }
        }

        events
    }

    /// Calls off the running save. That ends the pilot's acceptance too (the controller clears the
    /// order), so only accepting a save again starts one in this stint.
    fn abort_save(&mut self, current_stint: u32, events: &mut Vec<FuelSaveEvent>) {
        self.state = FuelSaveState::Idle;
        self.aborted_this_stint = true;
        self.last_accept_save_plan = false;
        self.active_save_pct = None;
        self.awaiting_adopted_snapshot = false;
        self.adopted_snap_at_s = None;
        // A later weak saving order mustn't be compared with the plan that failed.
        self.last_offered_save_stops_mean = None;
        self.last_offered_save_pct = None;
        self.reset_streaks();
        events.push(FuelSaveEvent::Aborted {
            stint: current_stint,
            clear_adoption: true,
        });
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
        let stint_start_lap = tick.stint_start_lap.max(1);
        let stint_lap = tick.lap.saturating_sub(stint_start_lap).saturating_add(1);
        if self.active_goal.is_some_and(|g| {
            goal_blocked_by_push(tick.orders, current_stint, tick.lap, stint_lap, g)
        }) {
            self.state = FuelSaveState::Idle;
            self.active_goal = None;
            self.active_save_pct = None;
            self.awaiting_adopted_snapshot = false;
            self.adopted_snap_at_s = None;
            self.reset_streaks();
            events.push(FuelSaveEvent::SyncAdoption(false));
            self.check_push_order_conflict(tick, current_stint, base_burn, events);
            return;
        }
        let top = snap.plans.first();
        let best_stay = snap.plans.iter().find(|p| p.r#move.stays_out());
        let best_stay_save = best_stay.filter(|p| matches!(p.r#move, Move::StayOutSave { .. }));
        let best_stay_is_save = best_stay_save.is_some();
        let adoptable_advisory =
            has_adoptable_advisory(snap, tick.orders, current_stint, tick.lap, stint_lap);
        if best_stay_is_save
            || (!adoptable_advisory
                && self
                    .adopted_snap_at_s
                    .is_none_or(|prev| snap.at_s > prev + 1e-6))
        {
            self.awaiting_adopted_snapshot = false;
        }

        // Defensive re-sync: if we are already past initial adoption confirmation (`!awaiting`)
        // yet the worker published an unadopted non-push-blocked snapshot (`advisory_save`),
        // re-sync adoption immediately so tracker and worker never stay desynchronized.
        if !self.awaiting_adopted_snapshot && !best_stay_is_save && adoptable_advisory {
            self.awaiting_adopted_snapshot = true;
            self.adopted_snap_at_s = Some(snap.at_s);
            events.push(FuelSaveEvent::SyncAdoption(true));
            return;
        }

        // While `BoxNow` leads, keep quiet so nothing competes with an urgent "Box this lap". The
        // stop itself ends the save; if we stay out instead, it carries on where it was.
        if matches!(top.map(|p| &p.r#move), Some(Move::BoxNow(_))) {
            return;
        }

        // Paired `stops_mean` banked vs failed check for stop-cutting goals (`CutStopAcrossRace`
        // and `SkipFinalSplash`, never `BridgeToEvent`):
        // - Gap closed (`plain_stay - ref_save <= 0.05`) AND `plain_stay` dropped >= required_drop
        //   from baseline (`p_dry <= 0.015`) -> banked!
        // - Gap closed AND `plain_stay` did NOT drop enough -> failed save (`Aborted`), NOT banked!
        let accepted_save = tick
            .orders
            .accept_save_plan
            .then(|| find_accepted_save_plan(snap))
            .flatten();
        let live_save = accepted_save.or(best_stay_save);
        let active_goal = live_save
            .and_then(|p| match &p.r#move {
                Move::StayOutSave { goal, .. } => Some(*goal),
                _ => None,
            })
            .or(self.active_goal);
        let mut paired_banked_now = false;
        let mut paired_nearly_banked = false;
        let mut live_save_still_cuts_stop = false;
        if let Some(goal) = active_goal
            && matches!(
                goal,
                SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash
            )
            && !self.awaiting_adopted_snapshot
        {
            let plain_stay = snap
                .plans
                .iter()
                .find(|p| matches!(p.r#move, Move::StayOut));
            let save_plan = live_save
                .filter(|p| {
                    p.expected.p_dry <= MAX_P_DRY_GATE
                        && matches!(p.r#move, Move::StayOutSave { goal: g, .. } if g == goal)
                })
                .or_else(|| {
                    snap.plans.iter().find(|p| {
                        p.expected.p_dry <= MAX_P_DRY_GATE
                            && matches!(
                                p.r#move,
                                Move::StayOutSave {
                                    goal: g,
                                    ..
                                } if g == goal
                            )
                    })
                });
            if let Some(plain) = plain_stay {
                if let Some(save) = save_plan {
                    let cut = plain.expected.stops_mean - save.expected.stops_mean;
                    live_save_still_cuts_stop = cut >= ACCEPT_SAVE_MIN_STOPS_CUT
                        || (best_stay_is_save && cut > PAIRED_STOPS_GAP_MAX);
                }
                // Lazily capture baseline if the initiating snapshot did not include plain StayOut.
                if self.baseline_push_stops_mean.is_none()
                    && let Some(save) = save_plan
                    && live_save_still_cuts_stop
                {
                    self.baseline_push_stops_mean = Some(plain.expected.stops_mean);
                    self.baseline_save_stops_mean = Some(save.expected.stops_mean);
                    self.last_save_stops_mean = Some(save.expected.stops_mean);
                }
                if let Some(baseline) = self.baseline_push_stops_mean
                    && let Some(ref_save) = save_plan
                        .map(|s| s.expected.stops_mean)
                        .or(self.last_save_stops_mean)
                {
                    let gap = plain.expected.stops_mean - ref_save;
                    let push_drop = baseline - plain.expected.stops_mean;
                    let initial_gap = self
                        .baseline_save_stops_mean
                        .map_or(1.0, |bs| (baseline - bs).max(PAIRED_STOPS_GAP_MAX));
                    let required_drop = (initial_gap * 0.5).min(PAIRED_STOPS_DROP_MIN);
                    let distinct_snap = self
                        .last_paired_snap_at_s
                        .is_none_or(|prev| (snap.at_s - prev).abs() >= 1e-6);
                    // At most half the initial gap, so a small save that works closes it only once
                    // push has dropped by `required_drop`.
                    let gap_closed = gap <= PAIRED_STOPS_GAP_MAX.min(initial_gap * 0.5)
                        || (save_plan.is_none() && gap < ACCEPT_SAVE_MIN_STOPS_CUT);
                    if distinct_snap {
                        self.last_paired_snap_at_s = Some(snap.at_s);
                        if gap_closed {
                            if push_drop >= required_drop && plain.expected.p_dry <= MAX_P_DRY_GATE
                            {
                                self.paired_banked_snapshots =
                                    self.paired_banked_snapshots.saturating_add(1);
                                self.paired_failed_snapshots = 0;
                            } else if push_drop < required_drop {
                                self.paired_failed_snapshots =
                                    self.paired_failed_snapshots.saturating_add(1);
                                self.paired_banked_snapshots = 0;
                            } else {
                                self.paired_banked_snapshots = 0;
                                self.paired_failed_snapshots = 0;
                            }
                        } else {
                            self.paired_banked_snapshots = 0;
                            self.paired_failed_snapshots = 0;
                            if let Some(save) = save_plan {
                                // Adjust the paired baseline for shared regime shifts (e.g. rain
                                // arriving or clearing moves both plain and save together). Use
                                // baseline-relative deltas with a minimum shift deadband so
                                // zero-mean Monte Carlo jitter can never ratchet the baseline.
                                const PAIRED_REGIME_SHIFT_MIN: f64 = 0.20;
                                if let (Some(bp), Some(bs)) = (
                                    self.baseline_push_stops_mean,
                                    self.baseline_save_stops_mean,
                                ) {
                                    let d_push = plain.expected.stops_mean - bp;
                                    let d_save = save.expected.stops_mean - bs;
                                    let common = if d_push > 0.0 && d_save > 0.0 {
                                        d_push.min(d_save)
                                    } else if d_push < 0.0 && d_save < 0.0 {
                                        d_push.max(d_save)
                                    } else {
                                        0.0
                                    };
                                    if common.abs()
                                        >= PAIRED_REGIME_SHIFT_MIN.min(initial_gap * 0.5)
                                    {
                                        self.baseline_push_stops_mean =
                                            Some((bp + common).max(0.0));
                                        self.baseline_save_stops_mean =
                                            Some((bs + common).max(0.0));
                                    }
                                }
                                self.last_save_stops_mean = Some(save.expected.stops_mean);
                            }
                        }
                    }
                    paired_banked_now = gap_closed
                        && push_drop >= required_drop
                        && plain.expected.p_dry <= MAX_P_DRY_GATE;
                    paired_nearly_banked = !gap_closed
                        && gap < ACCEPT_SAVE_MIN_STOPS_CUT
                        && push_drop >= required_drop
                        && plain.expected.p_dry <= MAX_P_DRY_GATE;
                    if self.paired_failed_snapshots >= 2 {
                        self.abort_save(current_stint, events);
                        return;
                    }
                    if goal == SaveGoal::CutStopAcrossRace && self.paired_banked_snapshots >= 2 {
                        self.state = FuelSaveState::TargetBanked;
                        self.banked_this_stint = true;
                        self.active_save_pct = None;
                        self.awaiting_adopted_snapshot = false;
                        self.adopted_snap_at_s = None;
                        self.reset_streaks();
                        events.push(FuelSaveEvent::TargetBanked {
                            stint: current_stint,
                            clear_adoption: true,
                        });
                        return;
                    }
                }
            }
        }

        // Check TargetBanked dual gate before Aborted so banking cleanly reports TargetBanked
        // rather than Aborted when StayOut retakes plans[0].
        // - Skip while a live stop-cutting save still cuts >= ACCEPT_SAVE_MIN_STOPS_CUT stops, or
        //   any more than PAIRED_STOPS_GAP_MAX while a save leads.
        // - For `CutStopAcrossRace` with a paired baseline, rely exclusively on the paired
        //   `stops_mean` gate above so a disappeared/failed save under `ExactLap` emits `Aborted`
        //   rather than falsely banking on reaching `ExactLap`.
        let use_paired_only = active_goal == Some(SaveGoal::CutStopAcrossRace)
            && self.baseline_push_stops_mean.is_some();
        if !live_save_still_cuts_stop
            && !use_paired_only
            && self.check_target_banked(tick, false, paired_banked_now)
        {
            self.state = FuelSaveState::TargetBanked;
            self.banked_this_stint = true;
            self.active_save_pct = None;
            self.awaiting_adopted_snapshot = false;
            self.adopted_snap_at_s = None;
            self.reset_streaks();
            events.push(FuelSaveEvent::TargetBanked {
                stint: current_stint,
                clear_adoption: true,
            });
            return;
        }

        // Check post-adoption flip away from saving:
        // - Inside the dual-gate cushion band (`Move::StayOut` is the best stay-out plan with
        //   `p_dry <= 0.015`, reaches the saving target without an earlier stop, and
        //   `0.0 <= push_margin < effective_margin + 0.25`), hold `ActiveAuto` so the driver
        //   finishes banking cleanly.
        // - Outside the band (e.g., rain shifting a stop earlier), require 2 distinct post-adoption
        //   roots before emitting `Aborted`. A root that closed the gap only as it refined doesn't
        //   count: the paired check above judged it earlier and banks from the next one.
        // - Judge `best_stay` rather than `plans[0]` so a leading conditional box
        //   (`BoxOpposite`/`Mirror`) neither aborts a winning save nor masks a failed one.
        let has_live_save_in_plans = accepted_save.is_some();
        let post_adoption_not_saving = !self.awaiting_adopted_snapshot
            && !adoptable_advisory
            && best_stay.is_none_or(|p| matches!(p.r#move, Move::StayOut))
            && !(tick.orders.accept_save_plan && has_live_save_in_plans);
        if post_adoption_not_saving {
            let in_dual_gate_band = !use_paired_only
                && best_stay.is_some_and(|p| {
                    matches!(p.r#move, Move::StayOut)
                        && p.expected.p_dry <= MAX_P_DRY_GATE
                        && plain_stay_reaches_target(p, tick.orders, FINAL_STINT_MAX_STOP_SHARE)
                })
                && tick
                    .push_margin_laps_to_target
                    .is_some_and(|m| m.is_finite() && m >= 0.0);
            if in_dual_gate_band
                || paired_banked_now
                || paired_nearly_banked
                || self.banked_snapshots > 0
                || self.paired_banked_snapshots > 0
            {
                self.abort_snapshots = 0;
                self.last_abort_snap_at_s = None;
            } else {
                let distinct_snap = self
                    .last_abort_snap_at_s
                    .is_none_or(|prev| (snap.at_s - prev).abs() >= 1e-6);
                if distinct_snap {
                    self.last_abort_snap_at_s = Some(snap.at_s);
                    self.abort_snapshots = self.abort_snapshots.saturating_add(1);
                }
                if self.abort_snapshots >= 2 {
                    self.abort_save(current_stint, events);
                    return;
                }
            }
        } else {
            self.abort_snapshots = 0;
            self.last_abort_snap_at_s = None;
        }

        let stint_start_lap = tick.stint_start_lap.max(1);
        let stint_lap = tick.lap.saturating_sub(stint_start_lap).saturating_add(1);
        let (goal, cur_save_pct, max_save_pct) = match live_save
            .and_then(|p| match &p.r#move {
                Move::StayOutSave { goal, plan } => Some((
                    *goal,
                    plan.save_pct_at(current_stint, tick.lap, stint_lap),
                    plan.max_save_pct_for(current_stint),
                )),
                _ => None,
            })
            .or_else(|| {
                self.active_goal
                    .zip(self.active_save_pct)
                    .map(|(g, pct)| (g, pct, pct))
            })
        {
            Some(triple) => triple,
            None => return,
        };

        if let Some(profile) = tick.profile
            && max_save_pct > profile.s_max + 1e-3
        {
            self.abort_save(current_stint, events);
            return;
        }

        // Stateless ActiveAuto OpeningPush -> Saving transition with 2-snapshot debounce:
        // stay quiet while the live winning save move is still in an opening push phase (or
        // absent while awaiting adoption / during a noisy root); only flip to Saving once a live
        // StayOutSave calls for active saving across 2 distinct snapshots.
        if self.active_auto_phase == Some(AutoPhaseMode::OpeningPush) {
            let live_cur_save_pct = live_save.and_then(|p| match &p.r#move {
                Move::StayOutSave { plan, .. } => {
                    Some(plan.save_pct_at(current_stint, tick.lap, stint_lap))
                }
                _ => None,
            });
            let Some(live_pct) = live_cur_save_pct.filter(|&p| p > 0.1) else {
                self.auto_phase_flip_snaps = 0;
                self.last_auto_phase_snap_at_s = None;
                return;
            };
            let distinct = self
                .last_auto_phase_snap_at_s
                .is_none_or(|prev| (snap.at_s - prev).abs() >= 1e-6);
            if distinct {
                self.last_auto_phase_snap_at_s = Some(snap.at_s);
                self.auto_phase_flip_snaps = self.auto_phase_flip_snaps.saturating_add(1);
            }
            if self.auto_phase_flip_snaps >= 2 {
                self.active_auto_phase = Some(AutoPhaseMode::Saving);
                self.auto_phase_flip_snaps = 0;
                self.reset_streaks();
                let boundary_lap = tick.lap.saturating_sub(1);
                let floor = tick
                    .last_lap
                    .map(|fb| fb.lap)
                    .into_iter()
                    .chain(tick.last_completed_lap)
                    .chain(std::iter::once(boundary_lap))
                    .max();
                self.last_feedback_lap = match (self.last_feedback_lap, floor) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                self.active_goal = Some(goal);
                self.active_save_pct = Some(live_pct);
                self.announced_save_pct = Some(live_pct);
                self.last_update_lap = Some(tick.lap);
                let target_burn = base_burn.map_or(0.0, |b| b * (1.0 - live_pct / 100.0));
                let cue = build_cue(
                    tick,
                    goal,
                    current_stint,
                    live_pct,
                    target_burn,
                    None,
                    None,
                );
                self.announced_zone_count = Some(cue.zones.len());
                self.last_emitted_phase_transition =
                    Some((current_stint, tick.lap, Some(cue.clone())));
                events.push(FuelSaveEvent::PhaseTransition {
                    lap: tick.lap,
                    next_cue: Some(cue),
                });
            }
            return;
        }
        if cur_save_pct <= 0.1 {
            return;
        }
        let req_save_pct = cur_save_pct;

        self.active_goal = Some(goal);
        self.active_save_pct = Some(req_save_pct);
        if let Some(p) = live_save
            && matches!(
                p.r#move,
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash,
                    ..
                }
            )
            && p.expected.p_dry <= MAX_P_DRY_GATE
        {
            self.last_offered_save_stops_mean = Some(p.expected.stops_mean);
            self.last_offered_save_pct = Some(req_save_pct);
        }
        if let Some(prev_announced) = self.announced_save_pct
            && (req_save_pct - prev_announced).abs() >= TARGET_SHIFT_MIN_PCT
        {
            match self.pending_target_shift {
                Some((last_at, _)) if (snap.at_s - last_at).abs() < 1e-6 => {}
                Some((_, count)) => {
                    self.pending_target_shift = Some((snap.at_s, count.saturating_add(1)));
                }
                None => {
                    self.pending_target_shift = Some((snap.at_s, 1));
                }
            }
        } else {
            self.pending_target_shift = None;
        }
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
        is_final_stint: bool,
        max_save_pct: Option<f64>,
        base_burn: Option<f64>,
        events: &mut Vec<FuelSaveEvent>,
    ) {
        let accepted = tick.orders.accept_save_plan;
        if !accepted && tick.mode == AutoFuelSaving::Off {
            return;
        }
        let Some(snap) = tick.strategy else {
            return;
        };

        // Final-stint "free to push" clearance even when the tracker started Idle (e.g. post-stop
        // stint 2 where the pilot saved slightly without an active saving order). Only fires when
        // margin first appeared below the clear threshold so it never duplicates the pit-exit brief.
        if is_final_stint
            && !self.banked_this_stint
            && matches!(self.state, FuelSaveState::Idle | FuelSaveState::Proposed)
        {
            let margin_needed = effective_push_margin_laps(tick.orders) + TARGET_BANKED_EXTRA_LAPS;
            if tick
                .push_margin_laps_to_target
                .is_some_and(|m| m.is_finite() && m < margin_needed)
            {
                self.idle_final_stint_saw_tight = true;
            }
            if self.idle_final_stint_saw_tight && self.check_target_banked(tick, false, false) {
                self.state = FuelSaveState::TargetBanked;
                self.banked_this_stint = true;
                self.idle_final_stint_saw_tight = false;
                events.push(FuelSaveEvent::TargetBanked {
                    stint: current_stint,
                    clear_adoption: false,
                });
                return;
            }
        }

        if self.aborted_this_stint {
            return;
        }

        // Under `accept_save_plan`, SearchSession promotes stop-cutting saving moves straight into
        // `plans` (leaving `advisory_save` as `None`). Never initiate from `plans[1..]` when
        // `BoxNow` leads `plans[0]` (e.g. on pit-in laps), and keep `BridgeToEvent` out of accepted
        // initiation.
        let plain_stay = snap
            .plans
            .iter()
            .find(|p| matches!(p.r#move, Move::StayOut));
        let box_now_leads = snap
            .plans
            .first()
            .is_some_and(|p| matches!(p.r#move, Move::BoxNow(_)));
        let cuts_stops = |p: &super::search::PlanSummary| {
            plain_stay.is_none_or(|st| {
                st.expected.stops_mean - p.expected.stops_mean >= ACCEPT_SAVE_MIN_STOPS_CUT
            })
        };
        let (candidate, initiated_from_plans) = if accepted {
            if box_now_leads {
                return;
            }
            if let Some(plan) = find_accepted_save_plan(snap) {
                (Some(plan), true)
            } else {
                (
                    snap.advisory_save.as_ref().filter(|p| match p.r#move {
                        Move::StayOutSave {
                            goal: SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash,
                            ..
                        } => cuts_stops(p),
                        Move::StayOutSave {
                            goal: SaveGoal::BridgeToEvent,
                            ..
                        } => p.held_for > 0,
                        _ => false,
                    }),
                    false,
                )
            }
        } else {
            (snap.advisory_save.as_ref(), false)
        };
        let Some(adv) = candidate else {
            return;
        };
        let Move::StayOutSave { goal, plan } = &adv.r#move else {
            return;
        };
        let stint_start_lap = tick.stint_start_lap.max(1);
        let stint_lap = tick.lap.saturating_sub(stint_start_lap).saturating_add(1);
        if goal_blocked_by_push(tick.orders, current_stint, tick.lap, stint_lap, *goal) {
            self.check_push_order_conflict(tick, current_stint, base_burn, events);
            return;
        }
        let Some(max_req_pct) =
            usable_save_pct(plan, current_stint, max_save_pct, tick.profile)
        else {
            return;
        };
        let cur_pct = plan.save_pct_at(current_stint, tick.lap, stint_lap);
        let (is_opening_push, req_save_pct) = if cur_pct <= 0.1 {
            // Only treat as opening push if there is an actual upcoming saving phase; an expired
            // save-then-push snapshot (past its until_lap) has no upcoming saving phase and must
            // wait for the next re-root rather than initiating PushForNow.
            let Some((_, upcoming_pct)) = plan
                .first_saving_phase(current_stint, tick.lap, stint_lap, stint_start_lap)
                .filter(|&(_, p)| p > 0.1)
            else {
                return;
            };
            (true, upcoming_pct)
        } else {
            (false, cur_pct)
        };
        let phase_hint = if is_opening_push {
            Some(PhaseCueHint::PushForNow)
        } else if let Some((until_lap, next_pct)) = plan
            .by_stint
            .get(&current_stint)
            .and_then(|s| s.next_transition_lap(tick.lap, stint_lap, stint_start_lap))
            && next_pct <= 0.1
        {
            Some(PhaseCueHint::UntilLap(until_lap))
        } else {
            None
        };

        // Certainty gate (intentionally NO rival_behind gate); `accept_save_plan` skips the
        // automatic initiation wait / gain thresholds while still honoring `p_dry`.
        if adv.expected.p_dry > MAX_P_DRY_GATE {
            return;
        }
        if !accepted
            && (tick.clean_green_laps_completed < MIN_GREEN_LAPS_INITIATE
                || adv.held_for < MIN_RESTARTS_INITIATE)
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
            if max_req_pct < 1.5 && stay_p_dry <= 0.03 {
                return;
            }
        }

        let lead = adv.lead_over_next;
        let gain_s = lead.map_or(0.0, |l| l.time_s_mean);
        let pos_gain = lead.map_or(0.0, |l| l.pos_mean);
        let pos_se = lead.map_or(f64::INFINITY, |l| l.pos_se);
        let pos_significant = pos_gain > POS_GAIN_Z * pos_se;
        let auto_gain_clear = (gain_s >= AUTO_MIN_GAIN_S && pos_gain >= 0.0)
            || (pos_gain >= AUTO_MIN_POS_GAIN && pos_significant);
        let target_burn = base_burn.map_or(0.0, |b| b * (1.0 - req_save_pct / 100.0));
        let cue_gain_s = (gain_s >= 1.0).then_some(gain_s);
        let cue = build_cue(
            tick,
            *goal,
            current_stint,
            req_save_pct,
            target_burn,
            cue_gain_s,
            phase_hint,
        );

        let auto_clear = accepted
            || (tick.mode == AutoFuelSaving::Auto
                && auto_gain_clear
                && max_req_pct <= AUTO_MAX_SAVE_PCT);
        if auto_clear {
            self.state = FuelSaveState::ActiveAuto;
            self.reset_streaks();
            self.active_auto_phase = Some(if is_opening_push {
                AutoPhaseMode::OpeningPush
            } else {
                AutoPhaseMode::Saving
            });
            self.reemit_banked = false;
            self.reemit_aborted = false;
            self.active_goal = Some(*goal);
            self.active_save_pct = Some(req_save_pct);
            self.announced_save_pct = Some(req_save_pct);
            self.announced_zone_count = Some(cue.zones.len());
            self.last_coach_lap = Some(tick.lap);
            self.last_update_lap = Some(tick.lap);
            self.last_feedback_lap = tick
                .last_lap
                .map(|fb| fb.lap)
                .or(tick.last_completed_lap);
            self.awaiting_adopted_snapshot = !initiated_from_plans
                && has_adoptable_advisory(snap, tick.orders, current_stint, tick.lap, stint_lap);
            self.adopted_snap_at_s = Some(snap.at_s);
            if matches!(
                goal,
                SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash
            ) {
                self.last_offered_save_stops_mean = Some(adv.expected.stops_mean);
                self.last_offered_save_pct = Some(req_save_pct);
                if let Some(plain) = snap
                    .plans
                    .iter()
                    .find(|p| matches!(p.r#move, Move::StayOut))
                    && plain.expected.stops_mean - adv.expected.stops_mean > PAIRED_STOPS_GAP_MAX
                {
                    self.baseline_push_stops_mean = Some(plain.expected.stops_mean);
                    self.baseline_save_stops_mean = Some(adv.expected.stops_mean);
                    self.last_save_stops_mean = Some(adv.expected.stops_mean);
                }
            }
            self.conflict_warned_stint = Some(current_stint);
            events.push(FuelSaveEvent::AutoInitiate { cue });
            return;
        }

        if !self.proposed_this_stint
            && offer_gain_clears(adv.lead_over_next)
            && matches!(tick.mode, AutoFuelSaving::Propose | AutoFuelSaving::Auto)
        {
            self.state = FuelSaveState::Proposed;
            self.proposed_this_stint = true;
            if matches!(
                goal,
                SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash
            ) {
                self.last_offered_save_stops_mean = Some(adv.expected.stops_mean);
                self.last_offered_save_pct = Some(req_save_pct);
            }
            self.conflict_warned_stint = Some(current_stint);
            events.push(FuelSaveEvent::Proposed { cue });
        }
    }

    fn check_push_order_conflict(
        &mut self,
        tick: &FuelTrackerTick<'_>,
        current_stint: u32,
        base_burn: Option<f64>,
        events: &mut Vec<FuelSaveEvent>,
    ) {
        if tick.mode == AutoFuelSaving::Off
            || self.state == FuelSaveState::BackedOff
            || self.conflict_warned_stint == Some(current_stint)
        {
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
        if !matches!(
            goal,
            SaveGoal::SkipFinalSplash | SaveGoal::CutStopAcrossRace
        ) {
            return;
        }
        let Some(req_save_pct) = usable_save_pct(plan, current_stint, None, tick.profile) else {
            return;
        };
        if tick.clean_green_laps_completed < MIN_GREEN_LAPS_INITIATE
            || adv.held_for < MIN_RESTARTS_INITIATE
            || adv.expected.p_dry > MAX_P_DRY_GATE
            || !offer_gain_clears(adv.lead_over_next)
        {
            return;
        }
        let gain_s = adv.lead_over_next.map_or(0.0, |l| l.time_s_mean);
        let target_burn = base_burn.map_or(0.0, |b| b * (1.0 - req_save_pct / 100.0));
        let cue = build_cue(
            tick,
            *goal,
            current_stint,
            req_save_pct,
            target_burn,
            (gain_s >= 1.0).then_some(gain_s),
            None,
        );
        self.conflict_warned_stint = Some(current_stint);
        self.last_offered_save_stops_mean = Some(adv.expected.stops_mean);
        self.last_offered_save_pct = Some(req_save_pct);
        events.push(FuelSaveEvent::OrderConflict {
            cue,
            active_target: super::orders::StintFuelTarget::Push,
        });
    }

    fn check_target_banked(
        &mut self,
        tick: &FuelTrackerTick<'_>,
        is_driver_order: bool,
        paired_stops_banked: bool,
    ) -> bool {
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
            .find(|p| {
                matches!(p.r#move, Move::StayOut)
                    || (is_driver_order
                        && matches!(
                            p.r#move,
                            Move::StayOutSave {
                                goal: SaveGoal::DriverOrder,
                                ..
                            }
                        ))
            })
            .is_some_and(|p| {
                p.expected.p_dry <= MAX_P_DRY_GATE
                    && (is_driver_order
                        || paired_stops_banked
                        || plain_stay_reaches_target(p, tick.orders, TARGET_BANKED_MAX_STOP_SHARE))
            });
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
        if self.last_feedback_lap.is_some_and(|last| fb.lap <= last) {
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
        let cue = build_cue(tick, goal, current_stint, req_save_pct, target_burn, None, None);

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
            self.pending_target_shift = None;
            self.last_coach_lap = Some(tick.lap);
            self.last_update_lap = Some(tick.lap);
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
                        self.last_update_lap = Some(tick.lap);
                        events.push(FuelSaveEvent::SilentIgnoreNudge { cue });
                    }
                } else {
                    self.post_nudge_zero_coast = self.post_nudge_zero_coast.saturating_add(1);
                    if self.post_nudge_zero_coast >= 2 {
                        self.state = FuelSaveState::BackedOff;
                        self.active_goal = None;
                        self.active_save_pct = None;
                        self.awaiting_adopted_snapshot = false;
                        self.conflict_warned_stint = Some(current_stint);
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

        let compute_push_lap = || -> Option<u32> {
            if actual_save <= req_save_pct + 0.5 {
                return None;
            }
            let fuel_left = tick.fuel_left?;
            let push_burn = base_burn?;
            let actual_burn = fb.actual_burn?;
            let frac = tick.lap_fraction.unwrap_or(0.0);
            let target_lap =
                target_lap_for_stint(tick.lap, frac, tick.laps_to_flag, tick.orders, tick.strategy)?;
            let cushion = tick
                .orders
                .fuel_margin_laps
                .filter(|m| m.is_finite() && *m >= 0.0)
                .unwrap_or(DEFAULT_SAVE_CUSHION_LAPS);
            compute_push_from_lap(
                tick.lap,
                frac,
                target_lap,
                fuel_left,
                push_burn,
                actual_burn,
                cushion,
            )
        };

        // 1. On Target (confirm once initially, or on first clean recovery after UnderSavingTrying).
        let on_target_band = (actual_save - req_save_pct).abs() <= 0.6;
        if (trying || is_driver_order) && self.needs_recovery_confirm && actual_save >= req_save_pct - 0.6
        {
            self.needs_recovery_confirm = false;
            self.on_target_confirmed = true;
            self.over_lift_streak = 0;
            self.under_save_streak = 0;
            self.announced_save_pct = Some(req_save_pct);
            self.pending_target_shift = None;
            self.last_update_lap = Some(tick.lap);
            if on_target_band {
                events.push(FuelSaveEvent::OnTarget { cue });
            } else {
                let push_from_lap = compute_push_lap();
                events.push(FuelSaveEvent::ProgressUpdate {
                    cue,
                    actual_save_pct: actual_save,
                    margin_laps: tick.push_margin_laps_to_target,
                    push_from_lap,
                });
            }
            return;
        }
        if trying && on_target_band && !self.on_target_confirmed {
            self.over_lift_streak = 0;
            self.under_save_streak = 0;
            self.on_target_confirmed = true;
            self.announced_save_pct = Some(req_save_pct);
            self.pending_target_shift = None;
            self.last_update_lap = Some(tick.lap);
            events.push(FuelSaveEvent::OnTarget { cue });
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
                    self.pending_target_shift = None;
                    self.last_coach_lap = Some(tick.lap);
                    self.last_update_lap = Some(tick.lap);
                    events.push(FuelSaveEvent::OverSavingEaseOff { cue });
                }
                // Wait for the 2-lap streak to complete rather than emitting a routine update on
                // lap 1 followed by OverSavingEaseOff on lap 2.
                return;
            } else {
                // Free slipstream/FCY surplus: never blame over-lifting!
                self.over_lift_streak = 0;
            }
        } else {
            self.over_lift_streak = 0;
        }

        // 3. Under-Saving (trying on Auto, or any short lap on an explicit driver order).
        if short_of_target && (trying || is_driver_order) {
            self.under_save_streak = self.under_save_streak.saturating_add(1);
            if self.under_save_streak >= 2 && cooldown_ok {
                self.under_save_streak = 0;
                self.needs_recovery_confirm = true;
                self.last_coach_lap = Some(tick.lap);
                self.last_update_lap = Some(tick.lap);
                self.announced_save_pct = Some(req_save_pct);
                self.pending_target_shift = None;
                events.push(FuelSaveEvent::UnderSavingTrying { cue });
            }
            return;
        } else {
            self.under_save_streak = 0;
        }

        // 4. Periodic progress update (every 3 laps by default, on a 2-snapshot target shift >= 1%,
        // or on each of the last 3 laps before the projected pit stop).
        let target_shift_confirmed = self.pending_target_shift.is_some_and(|(_, n)| n >= 2);
        let due_periodic = self
            .last_update_lap
            .is_none_or(|last| tick.lap.saturating_sub(last) >= FUEL_UPDATE_INTERVAL_LAPS);
        let in_last_3_laps = projected_stop_lap(tick.orders, tick.strategy).is_some_and(|stop| {
            let until = stop.saturating_sub(tick.lap);
            (1..=3).contains(&until)
        }) && self.last_update_lap != Some(tick.lap);

        if target_shift_confirmed || due_periodic || in_last_3_laps {
            self.last_update_lap = Some(tick.lap);
            self.announced_save_pct = Some(req_save_pct);
            self.pending_target_shift = None;
            if actual_save >= req_save_pct - 0.6 {
                self.on_target_confirmed = true;
            }
            let push_from_lap = compute_push_lap();
            events.push(FuelSaveEvent::ProgressUpdate {
                cue,
                actual_save_pct: actual_save,
                margin_laps: tick.push_margin_laps_to_target,
                push_from_lap,
            });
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
    phase_hint: Option<PhaseCueHint>,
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
        phase_hint,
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
            stops_mean: 0.0,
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
                pos_mean: if gain_s >= AUTO_MIN_GAIN_S { 0.5 } else { 0.1 },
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
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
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
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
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
            stint_start_lap: 1,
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
            fuel_left: None,
            lap_fraction: None,
            laps_to_flag: None,
            last_lap: None,
            last_completed_lap: None,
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
        orders.stint_fuel.insert(1, StintFuelTarget::TargetBurn(3.3).into());
        orders.stint_fuel.insert(2, StintFuelTarget::TargetBurn(3.3).into());
        orders.stint_fuel.insert(3, StintFuelTarget::Push.into());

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
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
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

    #[test]
    fn planned_box_now_does_not_emit_competing_aborted_and_post_stop_plan_keeps_adoption() {
        use super::super::{FuelTarget, PitServiceChoice, StintFuelPlan};

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        // Enter ActiveAuto on stint 1.
        let s0 = snap_advisory(400.0, 1, 3.5, 14.0, 2, 0.0, 0.05);
        let ev0 = tracker.tick(&make_tick(4, 0, AutoFuelSaving::Auto, Some(&s0), &orders, &profile));
        assert!(matches!(ev0.as_slice(), [FuelSaveEvent::AutoInitiate { .. }]));

        // Case A: Scheduled BoxNow WITH saving post_stop_plan -> stay quiet, do NOT abort or drop adoption.
        let mut post = StintFuelPlan::new();
        post.by_stint.insert(2, 3.5.into());
        let box_with_post = Move::BoxNow(PitServiceChoice {
            post_stop_plan: Some(post),
            ..PitServiceChoice::keep(FuelTarget::Full)
        });
        let snap_post = StrategySnapshot {
            at_s: 500.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![plan_summary(box_with_post, 0.0, 0.0, 2, None)],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let ev_post = tracker.tick(&make_tick(
            18,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_post),
            &orders,
            &profile,
        ));
        assert!(
            ev_post.is_empty(),
            "scheduled BoxNow with saving post_stop_plan must stay quiet instead of emitting Aborted: {ev_post:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // Case B: Tactical/rain BoxNow WITHOUT saving post_stop_plan -> stay quiet too, NO
        // competing `Aborted` speech event that could race/drop urgent BoxNow!
        let snap_box = StrategySnapshot {
            at_s: 600.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![plan_summary(
                Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
                0.0,
                0.0,
                2,
                None,
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let ev_box = tracker.tick(&make_tick(
            19,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_box),
            &orders,
            &profile,
        ));
        assert!(ev_box.is_empty(), "{ev_box:?}");
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // The stop itself ends the save.
        let ev_stop = tracker.tick(&make_tick(20, 1, AutoFuelSaving::Auto, None, &orders, &profile));
        assert_eq!(ev_stop, vec![FuelSaveEvent::SyncAdoption(false)]);
        assert_eq!(tracker.state(), FuelSaveState::Idle);
    }

    #[test]
    fn explicit_driver_order_target_banked_fires_once_and_does_not_loop() {
        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(1, StintFuelTarget::SavePct(3.3).into());
        let mut tracker = FuelSaveTracker::new();

        // Final stint (`follows: None`) where StayOutSave(DriverOrder) replaced plain StayOut.
        let make_driver_snap = |at_s: f64| StrategySnapshot {
            at_s,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: super::super::StintFuelPlan::single_stint(1, 3.3),
                },
                0.0,
                0.0,
                2,
                None,
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // 2 snapshots with push margin >= 0.30 -> banks once.
        let s1 = make_driver_snap(500.0);
        let mut t1 = make_tick(10, 0, AutoFuelSaving::Off, Some(&s1), &orders, &profile);
        t1.push_margin_laps_to_target = Some(0.35);
        assert!(tracker.tick(&t1).is_empty());

        let s2 = make_driver_snap(600.0);
        let mut t2 = make_tick(11, 0, AutoFuelSaving::Off, Some(&s2), &orders, &profile);
        t2.push_margin_laps_to_target = Some(0.36);
        assert_eq!(
            tracker.tick(&t2),
            vec![FuelSaveEvent::TargetBanked {
                stint: 1,
                clear_adoption: false,
            }]
        );
        assert_eq!(tracker.state(), FuelSaveState::TargetBanked);

        // Next 4 ticks while driver pushes flat out (`push_margin = 0.28 >= 0.05`):
        // must stay in TargetBanked with ZERO events (no TargetBanked loop, no UnderSavingTrying)!
        for i in 0..4_u32 {
            let s = make_driver_snap(700.0 + f64::from(i) * 100.0);
            let mut t = make_tick(12 + i, 0, AutoFuelSaving::Off, Some(&s), &orders, &profile);
            t.push_margin_laps_to_target = Some(0.28);
            t.last_lap = Some(LapFeedback {
                lap: 11 + i,
                clean_green: true,
                actual_burn: Some(3.50),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(0.0),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            assert!(
                ev.is_empty(),
                "banked explicit order must not loop TargetBanked or coach UnderSavingTrying on tick {i}: {ev:?}"
            );
            assert_eq!(tracker.state(), FuelSaveState::TargetBanked);
        }

        // Changing the explicit order target clears the banked lock and resumes coaching.
        orders.stint_fuel.insert(1, StintFuelTarget::SavePct(5.0).into());
        let s_new = make_driver_snap(1200.0);
        let mut t_new = make_tick(16, 0, AutoFuelSaving::Off, Some(&s_new), &orders, &profile);
        t_new.push_margin_laps_to_target = Some(0.20);
        let _ = tracker.tick(&t_new);
        assert_eq!(tracker.state(), FuelSaveState::ActiveDriverOrder);
    }

    #[test]
    fn dual_gate_cushion_band_does_not_prematurely_abort_and_stuck_awaiting_clears() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Enter ActiveAuto on snapshot at_s = 400.0, then confirm adoption on at_s = 450.0 so
        // `awaiting_adopted_snapshot` is false BEFORE entering the 0.05..0.30 cushion band.
        let s0 = snap_advisory(400.0, 1, 3.5, 14.0, 2, 0.0, 0.05);
        assert!(matches!(
            tracker
                .tick(&make_tick(4, 0, AutoFuelSaving::Auto, Some(&s0), &orders, &profile))
                .as_slice(),
            [FuelSaveEvent::AutoInitiate { .. }]
        ));
        let s_adopted = snap_active(450.0, 1, 3.5, 0.0, None);
        assert!(tracker
            .tick(&make_tick(
                4,
                0,
                AutoFuelSaving::Auto,
                Some(&s_adopted),
                &orders,
                &profile,
            ))
            .is_empty());

        // Scenario A: Inside the 0.05..0.30-lap dual-gate cushion band (`push_margin = +0.12`),
        // plain StayOut takes plans[0] with p_dry == 0.0 while StayOutSave sits at #2.
        // Must NOT emit Aborted; once margin reaches +0.35 on 2 snapshots, emits TargetBanked!
        let make_stay_leads = |at_s: f64| StrategySnapshot {
            at_s,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![
                plan_summary(Move::StayOut, 0.0, 0.0, 2, None),
                plan_summary(
                    Move::StayOutSave {
                        goal: SaveGoal::SkipFinalSplash,
                        plan: super::super::StintFuelPlan::single_stint(1, 1.2),
                    },
                    -0.5,
                    0.0,
                    0,
                    None,
                ),
            ],
            advisory_save: None,
            rivals: Vec::new(),
        };
        for i in 0..3_u32 {
            let s = make_stay_leads(500.0 + f64::from(i) * 50.0);
            let mut t = make_tick(5 + i, 0, AutoFuelSaving::Auto, Some(&s), &orders, &profile);
            t.push_margin_laps_to_target = Some(0.12);
            let ev = tracker.tick(&t);
            assert!(
                ev.is_empty(),
                "0.05..0.30 dual-gate cushion band must NOT fire premature Aborted: {ev:?}"
            );
            assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        }

        // Scenario B: Fresh tracker where first post-adoption snapshot (`at_s = 500.0`,
        // `advisory_save = None`) immediately flips away from saving (`StayOut` leads with
        // negative push margin = -0.8, meaning saving is no longer viable). `awaiting_adopted_snapshot`
        // must clear (not stay stuck forever!), and after 2 distinct snapshots `Aborted` fires.
        let mut tracker_b = FuelSaveTracker::new();
        let _ = tracker_b.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        let s_abort1 = StrategySnapshot {
            at_s: 500.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(Move::StayOut, 0.0, 0.0, 2, None)],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut ta1 = make_tick(5, 0, AutoFuelSaving::Auto, Some(&s_abort1), &orders, &profile);
        ta1.push_margin_laps_to_target = Some(-0.8);
        assert!(
            tracker_b.tick(&ta1).is_empty(),
            "first post-adoption StayOut snapshot must require 2-snapshot confirmation before Aborted"
        );
        let mut s_abort2 = s_abort1;
        s_abort2.at_s = 600.0;
        let mut ta2 = make_tick(6, 0, AutoFuelSaving::Auto, Some(&s_abort2), &orders, &profile);
        ta2.push_margin_laps_to_target = Some(-0.8);
        assert_eq!(
            tracker_b.tick(&ta2),
            vec![FuelSaveEvent::Aborted {
                stint: 1,
                clear_adoption: true,
            }],
            "second post-adoption StayOut snapshot outside dual-gate band must clear awaiting_adopted_snapshot and emit Aborted"
        );
    }

    #[test]
    fn switching_mode_off_or_propose_mid_stint_stops_active_auto_saving() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        for new_mode in [AutoFuelSaving::Off, AutoFuelSaving::Propose] {
            let mut tracker = FuelSaveTracker::new();
            let s0 = snap_advisory(400.0, 1, 3.5, 14.0, 2, 0.0, 0.05);
            assert!(matches!(
                tracker
                    .tick(&make_tick(4, 0, AutoFuelSaving::Auto, Some(&s0), &orders, &profile))
                    .as_slice(),
                [FuelSaveEvent::AutoInitiate { .. }]
            ));
            assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

            let s1 = snap_active(500.0, 1, 3.5, 0.0, None);
            let ev = tracker.tick(&make_tick(5, 0, new_mode, Some(&s1), &orders, &profile));
            assert_eq!(
                ev,
                vec![FuelSaveEvent::SyncAdoption(false)],
                "switching auto_fuel_saving to {new_mode:?} mid-stint must emit SyncAdoption(false)"
            );
            assert_eq!(tracker.state(), FuelSaveState::Idle);
            assert!(!tracker.is_active());
        }
    }

    #[test]
    fn push_margin_to_target_uses_push_burn_not_saving_burn_and_handles_stop_lap() {
        use super::super::orders::StopLapOrder;

        let orders = DriverStrategyOrders::default();
        let final_snap = StrategySnapshot {
            at_s: 500.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(Move::StayOut, 0.0, 0.0, 2, None)],
            advisory_save: None,
            rivals: Vec::new(),
        };
        // Final stint: 10 laps left, 34.6% VE, push burn 3.50%/lap (saving burn 3.325 would look
        // like +0.41 laps, but true push-burn margin is 34.6/3.50 - 10 = -0.114 < 0.30).
        let m_short = compute_push_margin_laps_to_target(
            Some(34.6),
            Some(3.50),
            20,
            Some(0.0),
            Some(10.0),
            &orders,
            Some(&final_snap),
        )
        .expect("push margin");
        assert!(
            m_short < 0.0,
            "34.6% VE at 3.50%/lap push burn over 10 laps must be negative (-0.114), got {m_short:.3}"
        );

        // Once saved to 36.2% VE: 36.2 / 3.50 - 10.0 = +0.343 >= 0.30 -> clears Gate 2.
        let m_banked = compute_push_margin_laps_to_target(
            Some(36.2),
            Some(3.50),
            20,
            Some(0.0),
            Some(10.0),
            &orders,
            Some(&final_snap),
        )
        .expect("push margin");
        assert!(
            m_banked >= 0.30,
            "36.2% VE at 3.50%/lap push burn over 10 laps must clear 0.30, got {m_banked:.3}"
        );

        // Non-final stint anchored on stop_lap = ExactLap(20) at lap 12 (frac 0.0 -> 9 laps to
        // pit entry), even though 45 laps remain to the chequered flag!
        let mut anchored = DriverStrategyOrders::default();
        anchored.stop_lap = Some(StopLapOrder::ExactLap(20));
        let non_final_snap = StrategySnapshot {
            at_s: 500.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::StayOut,
                0.0,
                0.0,
                2,
                Some(StopForecast {
                    share: 0.9,
                    lap_p10: 19,
                    lap_median: 20,
                    lap_p90: 21,
                    compound: Compound::from_name("Medium"),
                    compound_share: 0.9,
                    tyre_action: StopTyreAction::FullSet,
                }),
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let m_stop = compute_push_margin_laps_to_target(
            Some(32.6),
            Some(3.50),
            12,
            Some(0.0),
            Some(45.0),
            &anchored,
            Some(&non_final_snap),
        )
        .expect("stop_lap push margin");
        assert!(
            (m_stop - (32.6 / 3.50 - 9.0)).abs() < 1e-6 && m_stop >= 0.30,
            "non-final stop_lap=20 margin at lap 12 must measure to lap 20 (9 laps), not 45 laps to flag: got {m_stop:.3}"
        );

        // Missing base_push_burn returns None (never banks on unknown push burn).
        assert_eq!(
            compute_push_margin_laps_to_target(
                Some(36.2),
                None,
                20,
                Some(0.0),
                Some(10.0),
                &orders,
                Some(&final_snap),
            ),
            None
        );
    }

    #[test]
    fn auto_initiate_when_box_now_leads_waits_for_adopted_snapshot_without_looping() {
        use super::super::{FuelTarget, PitServiceChoice};

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let snap = StrategySnapshot {
            at_s: 400.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![plan_summary(
                Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
                0.0,
                0.0,
                2,
                None,
            )],
            advisory_save: Some(plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: super::super::StintFuelPlan::single_stint(1, 3.5),
                },
                0.0,
                12.0,
                2,
                None,
            )),
            rivals: Vec::new(),
        };

        let ev1 = tracker.tick(&make_tick(
            15,
            0,
            AutoFuelSaving::Auto,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert!(matches!(ev1.as_slice(), [FuelSaveEvent::AutoInitiate { .. }]));
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // Next tick sees the SAME stale pre-adoption snapshot (`BoxNow` still at `plans[0]`,
        // `advisory_save.is_some()`). Must wait for the adopted snapshot instead of resetting to
        // `Idle` + `SyncAdoption(false)` and looping `AutoInitiate` every other tick!
        let ev2 = tracker.tick(&make_tick(
            15,
            0,
            AutoFuelSaving::Auto,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert!(
            ev2.is_empty(),
            "stale pre-adoption BoxNow snapshot must not undo AutoInitiate: {ev2:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
    }

    #[test]
    fn non_final_cut_stop_does_not_bank_loop_or_misreport_rain_shift_and_min_lap_respects_follows() {
        use super::super::orders::StopLapOrder;

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let make_follows = |lap_median: u32| {
            Some(StopForecast {
                share: 0.9,
                lap_p10: lap_median.saturating_sub(1),
                lap_median,
                lap_p90: lap_median + 1,
                compound: Compound::from_name("Medium"),
                compound_share: 0.9,
                tyre_action: StopTyreAction::FullSet,
            })
        };

        // Part A: ActiveAuto on non-final `CutStopAcrossRace` (`follows.lap_median = 20`) with
        // plain `Move::StayOut` (`follows.lap_median = 19`, `p_dry = 0.0`) and push_margin = +0.35.
        // Must NOT fire `TargetBanked` (which would immediately re-initiate in an infinite loop).
        let mut tracker = FuelSaveTracker::new();
        let s0 = snap_advisory(400.0, 1, 3.2, 14.0, 2, 0.0, 0.0);
        let _ = tracker.tick(&make_tick(
            10,
            0,
            AutoFuelSaving::Auto,
            Some(&s0),
            &orders,
            &profile,
        ));
        for step in 0..3_u32 {
            let s_cut = StrategySnapshot {
                at_s: 500.0 + f64::from(step) * 50.0,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 3,
                plans: vec![
                    plan_summary(
                        Move::StayOutSave {
                            goal: SaveGoal::CutStopAcrossRace,
                            plan: super::super::StintFuelPlan::single_stint(1, 3.2),
                        },
                        0.0,
                        12.0,
                        2,
                        make_follows(20),
                    ),
                    plan_summary(Move::StayOut, 0.0, 0.0, 0, make_follows(19)),
                ],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let mut t = make_tick(
                10 + step,
                0,
                AutoFuelSaving::Auto,
                Some(&s_cut),
                &orders,
                &profile,
            );
            t.push_margin_laps_to_target = Some(0.35);
            let ev = tracker.tick(&t);
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
                "non-final CutStopAcrossRace must NOT bank prematurely on plain StayOut p_dry==0: {ev:?}"
            );
        }

        // Part B: Rain arrives so plain `StayOut` (`follows.lap_median = 14`) overtakes
        // `StayOutSave` at `plans[0]`, yielding a large push margin (+3.5 laps) to lap 14.
        // After 2 snapshots, must emit `Aborted` (NOT `TargetBanked`)!
        let mut s_rain1 = StrategySnapshot {
            at_s: 700.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![plan_summary(Move::StayOut, 0.0, 5.0, 2, make_follows(14))],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut tr1 = make_tick(11, 0, AutoFuelSaving::Auto, Some(&s_rain1), &orders, &profile);
        tr1.push_margin_laps_to_target = Some(3.5);
        assert!(tracker.tick(&tr1).is_empty());
        s_rain1.at_s = 760.0;
        let mut tr2 = make_tick(12, 0, AutoFuelSaving::Auto, Some(&s_rain1), &orders, &profile);
        tr2.push_margin_laps_to_target = Some(3.5);
        assert_eq!(
            tracker.tick(&tr2),
            vec![FuelSaveEvent::Aborted {
                stint: 1,
                clear_adoption: true,
            }],
            "early rain stop overtaking non-final saving must emit Aborted, NOT TargetBanked"
        );

        // Part C: `StopLapOrder::MinLap(10)` with projected stop at lap 20 (currently lap 8):
        // margin must measure to lap 20 (13 laps), NOT lap 10 (3 laps), and must NOT allow
        // premature non-final explicit-order banking.
        let mut min_orders = DriverStrategyOrders::default();
        min_orders.stop_lap = Some(StopLapOrder::MinLap(10));
        min_orders
            .stint_fuel
            .insert(1, StintFuelTarget::SavePct(3.0).into());
        let s_min = StrategySnapshot {
            at_s: 800.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: super::super::StintFuelPlan::single_stint(1, 3.0),
                },
                0.0,
                0.0,
                2,
                make_follows(20),
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let margin = compute_push_margin_laps_to_target(
            Some(45.5), // 13.0 push laps at 3.50/lap
            Some(3.50),
            8,
            Some(0.0),
            Some(50.0),
            &min_orders,
            Some(&s_min),
        )
        .expect("margin to max(MinLap(10), follows=20)");
        assert!(
            margin.abs() < 0.05,
            "MinLap(10) with follows.lap_median=20 at lap 8 must measure against 13 laps (margin ~0.0), not lap 10 (margin +10.0): got {margin:.3}"
        );
    }

    #[test]
    fn active_auto_resyncs_adoption_if_worker_publishes_unadopted_advisory_snapshot() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        // Adopt saving and confirm adoption (`awaiting_adopted_snapshot == false`).
        let s0 = snap_advisory(400.0, 1, 3.5, 14.0, 2, 0.0, 0.05);
        assert!(matches!(
            tracker
                .tick(&make_tick(4, 0, AutoFuelSaving::Auto, Some(&s0), &orders, &profile))
                .as_slice(),
            [FuelSaveEvent::AutoInitiate { .. }]
        ));
        let s_adopted = snap_active(450.0, 1, 3.5, 0.0, None);
        assert!(tracker
            .tick(&make_tick(
                4,
                0,
                AutoFuelSaving::Auto,
                Some(&s_adopted),
                &orders,
                &profile,
            ))
            .is_empty());

        // Suppose worker lost adoption (e.g. after a drive-through) and now publishes an unadopted
        // snapshot (`plans[0] = StayOut`, `advisory_save = Some(StayOutSave)`). Tracker must
        // immediately re-emit `SyncAdoption(true)` instead of staying desynchronized!
        let s_desync = snap_advisory(550.0, 1, 3.5, 14.0, 2, 0.0, 0.05);
        let ev = tracker.tick(&make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&s_desync),
            &orders,
            &profile,
        ));
        assert_eq!(
            ev,
            vec![FuelSaveEvent::SyncAdoption(true)],
            "ActiveAuto seeing unadopted advisory_save snapshot must re-emit SyncAdoption(true)"
        );
    }

    #[test]
    fn box_now_leading_on_one_stop_stint1_does_not_trigger_final_stint_order_or_bypass_stop_lap() {
        use super::super::{FuelTarget, PitServiceChoice};
        use super::super::orders::StopLapOrder;

        let profile = test_profile();
        let mut orders = DriverStrategyOrders {
            default_fuel: StintFuelTarget::Push.into(),
            final_stint_fuel: Some(StintFuelTarget::SavePct(3.0).into()),
            stop_lap: Some(StopLapOrder::ExactLap(20)),
            ..DriverStrategyOrders::default()
        };
        let follows_20 = Some(StopForecast {
            share: 0.9,
            lap_p10: 19,
            lap_median: 20,
            lap_p90: 21,
            compound: Compound::from_name("Medium"),
            compound_share: 0.9,
            tyre_action: StopTyreAction::FullSet,
        });
        // 1-stop race on stint 1: BoxNow takes the only stop (`follows: None`), while StayOut
        // still has a planned stop at lap 20 (`follows: Some(20)`). Stint 1 is NOT final!
        let snap = StrategySnapshot {
            at_s: 500.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![
                plan_summary(
                    Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
                    0.0,
                    2.0,
                    2,
                    None,
                ),
                plan_summary(Move::StayOut, 0.0, 0.0, 0, follows_20),
            ],
            advisory_save: None,
            rivals: Vec::new(),
        };

        let mut tracker = FuelSaveTracker::new();
        let _ = tracker.tick(&make_tick(
            12,
            0,
            AutoFuelSaving::Off,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert_eq!(
            tracker.state(),
            FuelSaveState::Idle,
            "BoxNow(follows: None) leading on 1-stop stint 1 must NOT activate final_stint_fuel on stint 1"
        );

        // And compute_push_margin_laps_to_target must use ExactLap(20) (9 laps from lap 12), NOT
        // 45 laps_to_flag!
        let margin = compute_push_margin_laps_to_target(
            Some(32.6),
            Some(3.50),
            12,
            Some(0.0),
            Some(45.0),
            &orders,
            Some(&snap),
        )
        .expect("margin to ExactLap(20)");
        assert!(
            margin >= 0.30,
            "BoxNow(follows: None) on stint 1 must not misclassify as final stint and bypass ExactLap(20): got {margin:.3}"
        );
        orders.stop_lap = None;
        let margin_follows = compute_push_margin_laps_to_target(
            Some(32.6),
            Some(3.50),
            12,
            Some(0.0),
            Some(45.0),
            &orders,
            Some(&snap),
        )
        .expect("margin to StayOut follows=20");
        assert!(
            margin_follows >= 0.30,
            "without stop_lap, non-final stint with BoxNow leading must measure to StayOut follows=20: got {margin_follows:.3}"
        );
    }

    #[test]
    fn active_auto_box_now_does_not_emit_target_banked_when_plans1_has_margin() {
        use super::super::{FuelTarget, PitServiceChoice};

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Enter ActiveAuto via qualifying advisory_save.
        let adv_snap = snap_advisory(400.0, 1, 3.5, 14.0, 2, 0.0, 0.4);
        let mut t1 = make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&adv_snap),
            &orders,
            &profile,
        );
        t1.clean_green_laps_completed = 3;
        let ev1 = tracker.tick(&t1);
        assert!(ev1.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })));

        // Snapshot 1 clears the dual-gate once (banked_snapshots = 1) while still saving.
        let save_snap = snap_active(450.0, 1, 3.5, 0.0, None);
        let mut t_pre = make_tick(
            9,
            0,
            AutoFuelSaving::Auto,
            Some(&save_snap),
            &orders,
            &profile,
        );
        t_pre.clean_green_laps_completed = 8;
        t_pre.push_margin_laps_to_target = Some(0.8);
        let ev_pre = tracker.tick(&t_pre);
        assert!(ev_pre.is_empty());

        // Post-adoption snapshot 2: BoxNow suddenly leads (e.g. rain / worn tyres), while
        // plans[1] StayOut still has low p_dry and surplus push margin. Must stay quiet, NOT emit
        // TargetBanked!
        let box_snap = StrategySnapshot {
            at_s: 500.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![
                plan_summary(
                    Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
                    0.0,
                    12.0,
                    2,
                    None,
                ),
                plan_summary(Move::StayOut, 0.0, 0.0, 0, None),
            ],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut t2 = make_tick(
            10,
            0,
            AutoFuelSaving::Auto,
            Some(&box_snap),
            &orders,
            &profile,
        );
        t2.clean_green_laps_completed = 9;
        t2.push_margin_laps_to_target = Some(0.8);
        let ev2 = tracker.tick(&t2);
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        assert!(ev2.is_empty(), "{ev2:?}");
    }

    #[test]
    fn initiating_while_completed_lap_verdict_pending_does_not_score_pre_saving_lap() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();

        // 1. AutoInitiate while lap 4 just finished and its validity verdict is still pending
        //    (`last_lap: None`, `last_completed_lap: Some(4)`).
        let mut auto_tracker = FuelSaveTracker::new();
        let adv_snap = snap_advisory(400.0, 1, 3.5, 14.0, 2, 0.0, 0.4);
        let mut t_init = make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&adv_snap),
            &orders,
            &profile,
        );
        t_init.clean_green_laps_completed = 3;
        t_init.last_lap = None;
        t_init.last_completed_lap = Some(4);
        let ev_init = auto_tracker.tick(&t_init);
        assert!(
            ev_init
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. }))
        );

        let active_snap = snap_active(405.0, 1, 3.5, 0.4, None);
        // Lap 4's verdict settles right after initiation with 0% coasting (it was a push lap!).
        let mut t_l4 = make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&active_snap),
            &orders,
            &profile,
        );
        t_l4.last_completed_lap = Some(4);
        t_l4.last_lap = Some(LapFeedback {
            lap: 4,
            clean_green: true,
            actual_burn: Some(3.5),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(0.0),
                observed_short_shift: false,
            },
        });
        assert!(auto_tracker.tick(&t_l4).is_empty());

        // Two real zero-coast laps (laps 5 and 6) must NOT trigger SilentIgnoreNudge early (needs
        // 3 real saving laps: laps 5, 6, 7).
        for lap in 5..=6_u32 {
            let mut t = make_tick(
                lap + 1,
                0,
                AutoFuelSaving::Auto,
                Some(&active_snap),
                &orders,
                &profile,
            );
            t.last_completed_lap = Some(lap);
            t.last_lap = Some(LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(0.0),
                    observed_short_shift: false,
                },
            });
            let ev = auto_tracker.tick(&t);
            assert!(
                !ev.iter()
                    .any(|e| matches!(e, FuelSaveEvent::SilentIgnoreNudge { .. })),
                "pre-saving lap 4 must not count toward SilentIgnoreNudge streak (fired early on lap {lap}): {ev:?}"
            );
        }
        // Third real zero-coast lap (lap 7) fires SilentIgnoreNudge as expected.
        let mut t_l7 = make_tick(
            8,
            0,
            AutoFuelSaving::Auto,
            Some(&active_snap),
            &orders,
            &profile,
        );
        t_l7.last_completed_lap = Some(7);
        t_l7.last_lap = Some(LapFeedback {
            lap: 7,
            clean_green: true,
            actual_burn: Some(3.5),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(0.0),
                observed_short_shift: false,
            },
        });
        assert!(
            auto_tracker
                .tick(&t_l7)
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::SilentIgnoreNudge { .. })),
            "SilentIgnoreNudge must still fire after 3 real saving laps (laps 5-7)"
        );

        // 2. ActiveDriverOrder entry while lap 4's validity verdict is pending.
        let mut order_tracker = FuelSaveTracker::new();
        let mut driver_orders = DriverStrategyOrders::default();
        driver_orders
            .stint_fuel
            .insert(1, StintFuelTarget::SavePct(4.0).into());
        let mut to_init = make_tick(
            5,
            0,
            AutoFuelSaving::Off,
            Some(&active_snap),
            &driver_orders,
            &profile,
        );
        to_init.last_lap = None;
        to_init.last_completed_lap = Some(4);
        assert!(order_tracker.tick(&to_init).is_empty());
        assert_eq!(order_tracker.state(), FuelSaveState::ActiveDriverOrder);

        // Lap 4 settles (push burn, trying=true) -> must be ignored as pre-saving!
        let mut to_l4 = make_tick(
            5,
            0,
            AutoFuelSaving::Off,
            Some(&active_snap),
            &driver_orders,
            &profile,
        );
        to_l4.last_completed_lap = Some(4);
        to_l4.last_lap = Some(LapFeedback {
            lap: 4,
            clean_green: true,
            actual_burn: Some(3.5),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(1.5),
                observed_short_shift: false,
            },
        });
        assert!(order_tracker.tick(&to_l4).is_empty());

        // Single real under-saving lap (lap 5) must NOT trigger UnderSavingTrying (requires 2).
        let mut to_l5 = make_tick(
            6,
            0,
            AutoFuelSaving::Off,
            Some(&active_snap),
            &driver_orders,
            &profile,
        );
        to_l5.last_completed_lap = Some(5);
        to_l5.last_lap = Some(LapFeedback {
            lap: 5,
            clean_green: true,
            actual_burn: Some(3.48),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(1.5),
                observed_short_shift: false,
            },
        });
        let ev_l5 = order_tracker.tick(&to_l5);
        assert!(
            !ev_l5
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::UnderSavingTrying { .. })),
            "pre-saving lap 4 must not count toward UnderSavingTrying streak: {ev_l5:?}"
        );
    }

    #[test]
    fn timed_race_last_lap_splash_auto_initiates_and_proposes_on_clear_position_gain() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();

        let snap_with_lead = |at_s: f64, save_pct: f64, pos_mean: f64, pos_se: f64, time_s_mean: f64| {
            let mut adv = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: StintFuelPlan::single_stint(2, save_pct),
                },
                0.0,
                time_s_mean,
                2,
                None,
            );
            adv.lead_over_next = Some(LeadDelta {
                pos_mean,
                pos_se,
                time_s_mean,
                time_s_se: 1.0,
            });
            StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 4,
                plans: vec![plan_summary(Move::StayOut, 0.0, 0.0, 2, None)],
                advisory_save: Some(adv),
                rivals: Vec::new(),
            }
        };

        // 1. Timed race where push takes a last-lap splash (finishes 1 lap down): common_lap_times
        //    truncates time_s_mean to -0.1 s, while SkipFinalSplash gains +0.85 +/- 0.08 places!
        //    Must AutoInitiate cleanly and omit the truncated negative gain_s.
        let mut t_auto = FuelSaveTracker::new();
        let snap_pos_win = snap_with_lead(2900.0, 3.8, 0.85, 0.08, -0.1);
        let tick = make_tick(29, 1, AutoFuelSaving::Auto, Some(&snap_pos_win), &orders, &profile);
        let ev = t_auto.tick(&tick);
        assert_eq!(t_auto.state(), FuelSaveState::ActiveAuto);
        match ev.as_slice() {
            [FuelSaveEvent::AutoInitiate { cue }] => {
                assert_eq!(
                    cue.gain_s, None,
                    "truncated/negative common-lap time_s_mean must not be passed as cue.gain_s"
                );
            }
            other => panic!("expected AutoInitiate on clear +0.85 pos gain, got {other:?}"),
        }

        // 2. Noisy position gain (0.60 <= 2 * 0.40) with tiny dT must stay quiet.
        let mut t_noisy = FuelSaveTracker::new();
        let snap_noisy = snap_with_lead(2910.0, 3.8, 0.60, 0.40, 1.0);
        let tick_noisy = make_tick(29, 1, AutoFuelSaving::Auto, Some(&snap_noisy), &orders, &profile);
        assert!(t_noisy.tick(&tick_noisy).is_empty());

        // 3. Heavy save (> 6.0%) with clear position win proposes once without adopting.
        let mut t_heavy = FuelSaveTracker::new();
        let snap_heavy = snap_with_lead(2920.0, 6.5, 0.85, 0.08, -0.1);
        let tick_heavy = make_tick(29, 1, AutoFuelSaving::Auto, Some(&snap_heavy), &orders, &profile);
        let ev_heavy = t_heavy.tick(&tick_heavy);
        assert_eq!(t_heavy.state(), FuelSaveState::Proposed);
        match ev_heavy.as_slice() {
            [FuelSaveEvent::Proposed { cue }] => assert_eq!(cue.gain_s, None),
            other => panic!("expected Proposed for heavy >6% position win, got {other:?}"),
        }

        // 4. Modest clear position gain (+0.35 +/- 0.08) in Propose mode speaks Proposed.
        let mut t_prop = FuelSaveTracker::new();
        let snap_prop = snap_with_lead(2930.0, 3.8, 0.35, 0.08, 0.5);
        let tick_prop = make_tick(29, 1, AutoFuelSaving::Propose, Some(&snap_prop), &orders, &profile);
        assert!(matches!(
            t_prop.tick(&tick_prop).as_slice(),
            [FuelSaveEvent::Proposed { .. }]
        ));

        // 5. Negative position gain (-0.20) despite large time gain (+12.0 s) must NOT initiate.
        let mut t_neg = FuelSaveTracker::new();
        let snap_neg = snap_with_lead(2940.0, 3.8, -0.20, 0.05, 12.0);
        let tick_neg = make_tick(29, 1, AutoFuelSaving::Auto, Some(&snap_neg), &orders, &profile);
        assert!(t_neg.tick(&tick_neg).is_empty());
    }

    #[test]
    fn low_share_outlier_stop_forecast_does_not_falsely_abort_or_break_final_stint() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let stop_with_share = |lap_median: u32, share: f64| StopForecast {
            share,
            lap_p10: lap_median,
            lap_median,
            lap_p90: lap_median,
            compound: super::super::Compound {
                name: "Hard".into(),
                wet: false,
            },
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        };

        // Enter ActiveAuto on SkipFinalSplash.
        let mut tracker = FuelSaveTracker::new();
        let adv = snap_advisory(3000.0, 2, 3.8, 12.0, 2, 0.0, 0.0);
        let mut t0 = make_tick(30, 1, AutoFuelSaving::Auto, Some(&adv), &orders, &profile);
        t0.clean_green_laps_completed = 20;
        assert!(matches!(
            tracker.tick(&t0).as_slice(),
            [FuelSaveEvent::AutoInitiate { .. }]
        ));

        // Driver saves enough that plain StayOut regains plans[0] inside the dual-gate cushion
        // band (push_margin = +0.10..+0.20), with a residual low-share stop forecast (22% then 2%
        // of seeds still splashing on L37). Must hold ActiveAuto, NOT falsely emit Aborted!
        for (idx, (at_s, share, margin)) in
            [(3500.0, 0.22, 0.10), (3600.0, 0.02, 0.20)].into_iter().enumerate()
        {
            let snap = StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![plan_summary(
                    Move::StayOut,
                    0.0,
                    0.0,
                    2,
                    Some(stop_with_share(37, share)),
                )],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let mut t = make_tick(
                35 + idx as u32,
                1,
                AutoFuelSaving::Auto,
                Some(&snap),
                &orders,
                &profile,
            );
            t.push_margin_laps_to_target = Some(margin);
            let ev = tracker.tick(&t);
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "low-share residual splash forecast ({:.0}%) inside cushion band must not emit Aborted: {ev:?}",
                share * 100.0
            );
            assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        }

        // Once margin clears +0.35 with <= 5% residual stop share across 2 snapshots -> TargetBanked!
        let mut banked = false;
        for at_s in [3650.0, 3680.0] {
            let snap = StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![plan_summary(
                    Move::StayOut,
                    0.0,
                    0.0,
                    2,
                    Some(stop_with_share(37, 0.02)),
                )],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let mut t = make_tick(36, 1, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
            t.push_margin_laps_to_target = Some(0.35);
            if tracker
                .tick(&t)
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. }))
            {
                banked = true;
            }
        }
        assert!(
            banked && tracker.state() == FuelSaveState::TargetBanked,
            "2% residual stop share with +0.35 push margin must bank cleanly"
        );

        // High-share stop forecast (e.g. 85% rain stop) still triggers Aborted after 2 snapshots.
        let mut t_abort = FuelSaveTracker::new();
        assert!(matches!(
            t_abort.tick(&t0).as_slice(),
            [FuelSaveEvent::AutoInitiate { .. }]
        ));
        let mut aborted = false;
        for at_s in [3200.0, 3250.0] {
            let snap = StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![plan_summary(
                    Move::StayOut,
                    0.0,
                    0.0,
                    2,
                    Some(stop_with_share(33, 0.85)),
                )],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let mut t = make_tick(32, 1, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
            t.push_margin_laps_to_target = Some(0.15);
            if t_abort
                .tick(&t)
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::Aborted { .. }))
            {
                aborted = true;
            }
        }
        assert!(aborted, "high-share (85%) projected stop must still emit Aborted");

        // Final-stint explicit order still activates even when 3% of MC seeds project an outlier stop.
        let mut order_tracker = FuelSaveTracker::new();
        let mut final_orders = DriverStrategyOrders::default();
        final_orders.final_stint_fuel = Some(StintFuelTarget::SavePct(3.0).into());
        let snap_outlier = StrategySnapshot {
            at_s: 4000.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::StayOut,
                0.0,
                0.0,
                2,
                Some(stop_with_share(59, 0.03)),
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let t_ord = make_tick(
            42,
            1,
            AutoFuelSaving::Off,
            Some(&snap_outlier),
            &final_orders,
            &profile,
        );
        let _ = order_tracker.tick(&t_ord);
        assert_eq!(
            order_tracker.state(),
            FuelSaveState::ActiveDriverOrder,
            "3% outlier stop forecast must not disable final_stint_fuel on the final stint"
        );
    }

    #[test]
    fn push_order_emits_one_time_order_conflict_when_saving_avoids_splash() {
        let mut tracker = FuelSaveTracker::new();
        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.default_fuel = StintFuelTarget::Push.into();

        let mut plan = StintFuelPlan::new();
        plan.by_stint.insert(2, 5.0.into());
        let mut adv = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::SkipFinalSplash,
                plan,
            },
            0.0,
            24.0,
            2,
            None,
        );
        adv.lead_over_next = Some(LeadDelta {
            pos_mean: 1.6,
            pos_se: 0.2,
            time_s_mean: 24.0,
            time_s_se: 1.5,
        });
        let snap = StrategySnapshot {
            at_s: 3600.0,
            root_lap: 36,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![plan_summary(
                Move::StayOut,
                0.0,
                0.0,
                2,
                Some(StopForecast {
                    share: 0.95,
                    lap_p10: 54,
                    lap_median: 55,
                    lap_p90: 55,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                }),
            )],
            advisory_save: Some(adv),
            rivals: Vec::new(),
        };

        let tick1 = make_tick(36, 1, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
        let ev1 = tracker.tick(&tick1);
        assert!(
            ev1.iter().any(|e| matches!(
                e,
                FuelSaveEvent::OrderConflict {
                    active_target: StintFuelTarget::Push,
                    ..
                }
            )),
            "active Push order hiding an avoidable splash stop must emit OrderConflict: {ev1:?}"
        );

        // Must NOT repeat on subsequent ticks of the same stint.
        let tick2 = make_tick(37, 1, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
        let ev2 = tracker.tick(&tick2);
        assert!(
            ev2.is_empty(),
            "OrderConflict must fire at most once per stint: {ev2:?}"
        );
    }

    #[test]
    fn final_stint_push_blocks_skip_final_splash_auto_initiate_and_aborts_active_auto() {
        let mut tracker = FuelSaveTracker::new();
        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.final_stint_fuel = Some(StintFuelTarget::Push.into());

        let mut plan = StintFuelPlan::new();
        plan.by_stint.insert(2, 5.0.into());
        let mut adv = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::SkipFinalSplash,
                plan,
            },
            0.0,
            24.0,
            2,
            None,
        );
        adv.lead_over_next = Some(LeadDelta {
            pos_mean: 1.6,
            pos_se: 0.2,
            time_s_mean: 24.0,
            time_s_se: 1.5,
        });
        // StayOut needs a splash stop (follows.share = 0.95 -> is_final_stint = false),
        // while final_stint_fuel = Push with default_fuel = Auto!
        let snap = StrategySnapshot {
            at_s: 3600.0,
            root_lap: 36,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![plan_summary(
                Move::StayOut,
                0.0,
                0.0,
                2,
                Some(StopForecast {
                    share: 0.95,
                    lap_p10: 54,
                    lap_median: 55,
                    lap_p90: 55,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                }),
            )],
            advisory_save: Some(adv),
            rivals: Vec::new(),
        };

        let tick1 = make_tick(36, 1, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
        let ev1 = tracker.tick(&tick1);
        assert_eq!(
            tracker.state(),
            FuelSaveState::Idle,
            "final_stint_fuel=Push must not enter ActiveAuto for SkipFinalSplash: {ev1:?}"
        );
        assert!(
            !ev1.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. } | FuelSaveEvent::Proposed { .. })),
            "final_stint_fuel=Push must emit neither AutoInitiate nor Proposed: {ev1:?}"
        );
        assert!(
            ev1.iter().any(|e| matches!(
                e,
                FuelSaveEvent::OrderConflict {
                    active_target: StintFuelTarget::Push,
                    ..
                }
            )),
            "final_stint_fuel=Push with avoidable SkipFinalSplash must emit OrderConflict: {ev1:?}"
        );

        // Also test applying `final_stint_fuel = Push` while ALREADY in `ActiveAuto` for
        // `SkipFinalSplash`: must immediately clear adoption and return to `Idle`.
        let mut active_tracker = FuelSaveTracker::new();
        let auto_orders = DriverStrategyOrders::default();
        let ev_init = active_tracker.tick(&make_tick(
            36,
            1,
            AutoFuelSaving::Auto,
            Some(&snap),
            &auto_orders,
            &profile,
        ));
        assert!(ev_init
            .iter()
            .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })));
        assert_eq!(active_tracker.state(), FuelSaveState::ActiveAuto);

        let ev_clear = active_tracker.tick(&make_tick(
            37,
            1,
            AutoFuelSaving::Auto,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert_eq!(
            active_tracker.state(),
            FuelSaveState::Idle,
            "setting final_stint_fuel=Push while ActiveAuto on SkipFinalSplash must exit ActiveAuto: {ev_clear:?}"
        );
        assert!(
            ev_clear
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::SyncAdoption(false))),
            "exiting ActiveAuto on final_stint_fuel=Push must emit SyncAdoption(false): {ev_clear:?}"
        );
    }

    #[test]
    fn auto_backoff_suppresses_subsequent_push_order_conflict() {
        let mut tracker = FuelSaveTracker::new();
        let profile = test_profile();
        let auto_orders = DriverStrategyOrders::default();

        let mut plan = StintFuelPlan::new();
        plan.by_stint.insert(2, 5.0.into());
        let mut adv = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::SkipFinalSplash,
                plan: plan.clone(),
            },
            0.0,
            24.0,
            2,
            None,
        );
        adv.lead_over_next = Some(LeadDelta {
            pos_mean: 1.6,
            pos_se: 0.2,
            time_s_mean: 24.0,
            time_s_se: 1.5,
        });
        let init_snap = StrategySnapshot {
            at_s: 3600.0,
            root_lap: 36,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![plan_summary(
                Move::StayOut,
                0.0,
                0.0,
                2,
                Some(StopForecast {
                    share: 0.95,
                    lap_p10: 54,
                    lap_median: 55,
                    lap_p90: 55,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                }),
            )],
            advisory_save: Some(adv.clone()),
            rivals: Vec::new(),
        };

        // Initiate ActiveAuto on lap 36.
        let ev0 = tracker.tick(&make_tick(
            36,
            1,
            AutoFuelSaving::Auto,
            Some(&init_snap),
            &auto_orders,
            &profile,
        ));
        assert!(ev0
            .iter()
            .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })));

        // Adopted snapshot with StayOutSave leading; driver ignores saving for 5 clean laps
        // (3 laps -> SilentIgnoreNudge, +2 laps -> AutoBackoff).
        let adopted_snap = StrategySnapshot {
            at_s: 3700.0,
            root_lap: 37,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![adv],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut backed_off = false;
        for lap in 37..=42 {
            let mut t = make_tick(
                lap,
                1,
                AutoFuelSaving::Auto,
                Some(&adopted_snap),
                &auto_orders,
                &profile,
            );
            t.last_completed_lap = Some(lap - 1);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: LapSavingObs::default(),
            });
            let ev = tracker.tick(&t);
            if ev
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoBackoff { stint: 2 }))
            {
                backed_off = true;
                break;
            }
        }
        assert!(backed_off, "expected AutoBackoff after ignored saving laps");
        assert_eq!(tracker.state(), FuelSaveState::BackedOff);

        // Controller applies BackoffStintToPush(2) -> orders.stint_fuel[2] = Push, and search
        // re-roots publishing SkipFinalSplash in advisory_save again. Must NOT emit OrderConflict!
        let mut backoff_orders = DriverStrategyOrders::default();
        backoff_orders.stint_fuel.insert(2, StintFuelTarget::Push.into());
        let after_ev = tracker.tick(&make_tick(
            43,
            1,
            AutoFuelSaving::Auto,
            Some(&init_snap),
            &backoff_orders,
            &profile,
        ));
        assert!(
            !after_ev
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::OrderConflict { .. })),
            "BackedOff stint must not emit spurious OrderConflict right after AutoBackoff: {after_ev:?}"
        );
    }

    #[test]
    fn accept_save_plan_activates_immediately_even_below_gain_thresholds_and_in_propose_mode() {
        let profile = test_profile();
        let mut orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut tracker = FuelSaveTracker::new();

        // Gain is only +1.5 s (well below AUTO_MIN_GAIN_S=8.0 and PROPOSE_MIN_GAIN_S=4.0),
        // mode is Propose, and save move is already in `plans` (adopted via accept_save_plan).
        let mut save_plan = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.5),
            },
            0.0,
            1.5,
            1,
            None,
        );
        save_plan.expected.stops_mean = 1.05;
        let mut stay_plan = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay_plan.expected.stops_mean = 2.0;
        let snap = StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![save_plan, stay_plan],
            advisory_save: None,
            rivals: Vec::new(),
        };

        let ev = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Propose,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                FuelSaveEvent::AutoInitiate { cue } if (cue.save_pct - 4.5).abs() < 1e-6
            )),
            "accept_save_plan must activate immediately even in Propose mode below gain thresholds: {ev:?}"
        );

        // Explicit current-stint SavePct overrides accept_save_plan.
        orders.stint_fuel.insert(1, StintFuelTarget::SavePct(4.0).into());
        let _ = tracker.tick(&make_tick(
            5,
            0,
            AutoFuelSaving::Propose,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert_eq!(tracker.state(), FuelSaveState::ActiveDriverOrder);

        // Explicit current-stint Push overrides accept_save_plan.
        orders.stint_fuel.insert(1, StintFuelTarget::Push.into());
        let _ = tracker.tick(&make_tick(
            6,
            0,
            AutoFuelSaving::Propose,
            Some(&snap),
            &orders,
            &profile,
        ));
        assert_eq!(tracker.state(), FuelSaveState::Idle);
    }

    #[test]
    fn paired_stops_mean_distinguishes_banked_from_failed_save_and_ignores_bridge() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let make_follows = |lap: u32| {
            Some(StopForecast {
                share: 1.0,
                lap_p10: lap.saturating_sub(1),
                lap_median: lap,
                lap_p90: lap + 1,
                compound: Compound::from_name("Medium"),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            })
        };
        let make_snap = |at_s: f64,
                         goal: Option<SaveGoal>,
                         save_stops: f64,
                         stay_stops: f64,
                         stay_p_dry: f64| {
            let mut plans = Vec::new();
            if let Some(goal) = goal {
                let mut sp = plan_summary(
                    Move::StayOutSave {
                        goal,
                        plan: StintFuelPlan::single_stint(1, 5.0),
                    },
                    0.0,
                    12.0,
                    2,
                    make_follows(28),
                );
                sp.expected.stops_mean = save_stops;
                plans.push(sp);
            }
            let mut st = plan_summary(Move::StayOut, stay_p_dry, 0.0, 0, make_follows(27));
            st.expected.stops_mean = stay_stops;
            plans.push(st);
            StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans,
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Subcase A: multi-stop & rain-safe banking (baseline 2.25 -> 1.27 vs save 1.25).
        let mut t_bank = FuelSaveTracker::new();
        let s0 = make_snap(100.0, Some(SaveGoal::CutStopAcrossRace), 1.25, 2.25, 0.0);
        let _ = t_bank.tick(&make_tick(5, 0, AutoFuelSaving::Auto, Some(&s0), &orders, &profile));
        assert_eq!(t_bank.state(), FuelSaveState::ActiveAuto);
        let s1 = make_snap(200.0, Some(SaveGoal::CutStopAcrossRace), 1.25, 1.27, 0.0);
        assert!(t_bank.tick(&make_tick(25, 0, AutoFuelSaving::Auto, Some(&s1), &orders, &profile)).is_empty());
        let s2 = make_snap(300.0, Some(SaveGoal::CutStopAcrossRace), 1.25, 1.27, 0.0);
        let ev_bank = t_bank.tick(&make_tick(26, 0, AutoFuelSaving::Auto, Some(&s2), &orders, &profile));
        assert!(
            ev_bank.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { stint: 1, clear_adoption: true })),
            "paired stops_mean drop (2.25 -> 1.27 matching 1.25) must emit TargetBanked: {ev_bank:?}"
        );

        // Subcase B (RF-2): failed save where both converge to 2.0 (push did NOT drop >= 0.5) -> Aborted!
        let mut t_fail = FuelSaveTracker::new();
        let f0 = make_snap(100.0, Some(SaveGoal::CutStopAcrossRace), 1.05, 2.0, 0.0);
        let _ = t_fail.tick(&make_tick(5, 0, AutoFuelSaving::Auto, Some(&f0), &orders, &profile));
        let f1 = make_snap(200.0, Some(SaveGoal::CutStopAcrossRace), 2.0, 2.0, 0.0);
        assert!(t_fail.tick(&make_tick(15, 0, AutoFuelSaving::Auto, Some(&f1), &orders, &profile)).is_empty());
        let f2 = make_snap(300.0, Some(SaveGoal::CutStopAcrossRace), 2.0, 2.0, 0.0);
        let ev_fail = t_fail.tick(&make_tick(16, 0, AutoFuelSaving::Auto, Some(&f2), &orders, &profile));
        assert!(
            ev_fail.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { stint: 1, clear_adoption: true })),
            "failed save (both at 2.0 stops, push did not drop) must emit Aborted, NOT TargetBanked: {ev_fail:?}"
        );
        assert!(
            !ev_fail.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "failed save must NEVER emit TargetBanked: {ev_fail:?}"
        );

        // Subcase C: save move disappears from plans while plain_stay drops to last_save_stops_mean -> TargetBanked!
        let mut t_gone = FuelSaveTracker::new();
        let g0 = make_snap(100.0, Some(SaveGoal::CutStopAcrossRace), 1.25, 2.25, 0.0);
        let _ = t_gone.tick(&make_tick(5, 0, AutoFuelSaving::Auto, Some(&g0), &orders, &profile));
        let g1 = make_snap(200.0, None, 0.0, 1.26, 0.0);
        assert!(t_gone.tick(&make_tick(25, 0, AutoFuelSaving::Auto, Some(&g1), &orders, &profile)).is_empty());
        let g2 = make_snap(300.0, None, 0.0, 1.26, 0.0);
        let ev_gone = t_gone.tick(&make_tick(26, 0, AutoFuelSaving::Auto, Some(&g2), &orders, &profile));
        assert!(
            ev_gone.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { stint: 1, clear_adoption: true })),
            "disappeared save move with plain_stay matching last_save_stops_mean must emit TargetBanked: {ev_gone:?}"
        );

        // Subcase D: BridgeToEvent must NOT falsely bank via paired stops_mean.
        let mut t_bridge = FuelSaveTracker::new();
        let bridge_orders = DriverStrategyOrders::default();
        let mut b0_adv = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::BridgeToEvent,
                plan: StintFuelPlan::single_stint(1, 4.0),
            },
            0.0,
            14.0,
            2,
            make_follows(20),
        );
        b0_adv.expected.stops_mean = 1.0;
        let mut b0_stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, make_follows(18));
        b0_stay.expected.stops_mean = 2.0;
        let b0 = StrategySnapshot {
            at_s: 100.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![b0_stay],
            advisory_save: Some(b0_adv),
            rivals: Vec::new(),
        };
        let _ = t_bridge.tick(&make_tick(5, 0, AutoFuelSaving::Auto, Some(&b0), &bridge_orders, &profile));
        assert_eq!(t_bridge.state(), FuelSaveState::ActiveAuto);
        let b1 = make_snap(200.0, Some(SaveGoal::BridgeToEvent), 1.0, 1.0, 0.0);
        let b2 = make_snap(300.0, Some(SaveGoal::BridgeToEvent), 1.0, 1.0, 0.0);
        let ev_b1 = t_bridge.tick(&make_tick(15, 0, AutoFuelSaving::Auto, Some(&b1), &bridge_orders, &profile));
        let ev_b2 = t_bridge.tick(&make_tick(16, 0, AutoFuelSaving::Auto, Some(&b2), &bridge_orders, &profile));
        assert!(
            !ev_b1.iter().chain(&ev_b2).any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "BridgeToEvent must not bank via paired stops_mean: {ev_b1:?} {ev_b2:?}"
        );
    }

    #[test]
    fn final_stint_free_to_push_fires_even_when_tracker_was_idle() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let make_final_snap = |at_s: f64| StrategySnapshot {
            at_s,
            root_lap: 31,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![plan_summary(Move::StayOut, 0.0, 0.0, 2, None)],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // Enter Stint 2 (final stint) in Idle with tight margin (0.15 < 0.5 + 0.25).
        let s0 = make_final_snap(1000.0);
        let mut t0 = make_tick(31, 1, AutoFuelSaving::Auto, Some(&s0), &orders, &profile);
        t0.push_margin_laps_to_target = Some(0.15);
        assert!(tracker.tick(&t0).is_empty());
        assert_eq!(tracker.state(), FuelSaveState::Idle);

        // Margin clears >= 0.75 for 2 distinct snapshots -> TargetBanked once (clear_adoption: false).
        let s1 = make_final_snap(1100.0);
        let mut t1 = make_tick(32, 1, AutoFuelSaving::Auto, Some(&s1), &orders, &profile);
        t1.push_margin_laps_to_target = Some(0.80);
        assert!(tracker.tick(&t1).is_empty());

        let s2 = make_final_snap(1200.0);
        let mut t2 = make_tick(33, 1, AutoFuelSaving::Auto, Some(&s2), &orders, &profile);
        t2.push_margin_laps_to_target = Some(0.85);
        let ev2 = tracker.tick(&t2);
        assert_eq!(
            ev2,
            vec![FuelSaveEvent::TargetBanked {
                stint: 2,
                clear_adoption: false,
            }]
        );

        // Stays quiet on subsequent ticks.
        let s3 = make_final_snap(1300.0);
        let mut t3 = make_tick(34, 1, AutoFuelSaving::Auto, Some(&s3), &orders, &profile);
        t3.push_margin_laps_to_target = Some(0.90);
        assert!(tracker.tick(&t3).is_empty());
    }

    #[test]
    fn weak_explicit_save_order_warns_once_when_stops_mean_exceeds_last_offered_plan() {
        let profile = test_profile();
        let auto_orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Bono proposes a 1-stop saving plan (stops_mean = 1.05).
        let mut offer_snap = snap_advisory(300.0, 1, 5.0, 6.0, 2, 0.0, 0.0);
        offer_snap.advisory_save.as_mut().unwrap().expected.stops_mean = 1.05;
        let ev_offer = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Propose,
            Some(&offer_snap),
            &auto_orders,
            &profile,
        ));
        assert!(ev_offer.iter().any(|e| matches!(e, FuelSaveEvent::Proposed { .. })));

        // Driver sets weak explicit SavePct(3.9) simulating stops_mean = 1.95 (>= 1.05 + 0.5).
        let mut weak_orders = DriverStrategyOrders::default();
        weak_orders.stint_fuel.insert(1, StintFuelTarget::SavePct(3.9).into());
        let make_order_snap = |at_s: f64| {
            let mut order_plan = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: StintFuelPlan::single_stint(1, 3.9),
                },
                0.0,
                0.0,
                1,
                Some(StopForecast {
                    share: 1.0,
                    lap_p10: 28,
                    lap_median: 28,
                    lap_p90: 29,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                }),
            );
            order_plan.expected.stops_mean = 1.95;
            StrategySnapshot {
                at_s,
                root_lap: 5,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 2,
                plans: vec![order_plan],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        let s1 = make_order_snap(400.0);
        assert!(tracker.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s1), &weak_orders, &profile)).is_empty());
        let s2 = make_order_snap(500.0);
        let ev2 = tracker.tick(&make_tick(6, 0, AutoFuelSaving::Propose, Some(&s2), &weak_orders, &profile));
        assert!(
            ev2.iter().any(|e| matches!(
                e,
                FuelSaveEvent::WeakSaveOrder {
                    active_save_pct,
                    order_stops_mean,
                    offered_stops_mean,
                } if (*active_save_pct - 3.9).abs() < 1e-6
                    && (*order_stops_mean - 1.95).abs() < 1e-6
                    && (*offered_stops_mean - 1.05).abs() < 1e-6
            )),
            "expected WeakSaveOrder on 2nd snapshot, got {ev2:?}"
        );
        // Does not repeat on 3rd snapshot.
        let s3 = make_order_snap(600.0);
        assert!(tracker.tick(&make_tick(7, 0, AutoFuelSaving::Propose, Some(&s3), &weak_orders, &profile)).is_empty());

        // With no prior offer, stays silent.
        let mut fresh = FuelSaveTracker::new();
        assert!(fresh.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s1), &weak_orders, &profile)).is_empty());
        assert!(fresh.tick(&make_tick(6, 0, AutoFuelSaving::Propose, Some(&s2), &weak_orders, &profile)).is_empty());
    }

    #[test]
    fn periodic_fuel_update_every_3_laps_target_shift_1pct_recovery_and_last_3_laps_before_stop() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();
        let make_stop = |lap: u32| {
            Some(StopForecast {
                share: 1.0,
                lap_p10: lap,
                lap_median: lap,
                lap_p90: lap,
                compound: Compound::from_name("Medium"),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            })
        };

        // Initiate at lap 4 with 4.0% target.
        let s0 = snap_advisory(400.0, 1, 4.0, 15.0, 2, 0.0, 0.0);
        let _ = tracker.tick(&make_tick(4, 0, AutoFuelSaving::Auto, Some(&s0), &orders, &profile));

        // Lap 5: on target (4.0%, burn 3.36) -> OnTarget.
        let s_40 = snap_active(500.0, 1, 4.0, 0.1, make_stop(20));
        let mut t5 = make_tick(5, 0, AutoFuelSaving::Auto, Some(&s_40), &orders, &profile);
        t5.last_lap = Some(LapFeedback {
            lap: 4,
            clean_green: true,
            actual_burn: Some(3.36),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(4.0),
                observed_short_shift: false,
            },
        });
        assert!(matches!(tracker.tick(&t5).as_slice(), [FuelSaveEvent::OnTarget { .. }]));

        // Laps 6 & 7: steadily saving 4.9% (burn 3.3285, inside +0.6..+1.5 deadband) -> quiet;
        // Lap 8 (3 laps after L5): fires periodic ProgressUpdate!
        for lap in [6_u32, 7] {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_40), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.3285),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(4.8),
                    observed_short_shift: false,
                },
            });
            assert!(tracker.tick(&t).is_empty(), "lap {lap} should wait for 3-lap interval");
        }
        let mut t8 = make_tick(8, 0, AutoFuelSaving::Auto, Some(&s_40), &orders, &profile);
        t8.last_lap = Some(LapFeedback {
            lap: 7,
            clean_green: true,
            actual_burn: Some(3.3285),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(4.8),
                observed_short_shift: false,
            },
        });
        let ev8 = tracker.tick(&t8);
        assert!(
            matches!(ev8.as_slice(), [FuelSaveEvent::ProgressUpdate { actual_save_pct, .. }] if (*actual_save_pct - 4.9).abs() < 0.2),
            "expected periodic ProgressUpdate at L8 (3 laps after L5), got {ev8:?}"
        );

        // Target shift >= 1.0% (4.0 -> 5.2%): 1st snap at L9 stays quiet, 2nd snap at L10 fires ProgressUpdate.
        let s_shift1 = snap_active(900.0, 1, 5.2, 0.1, make_stop(20));
        let mut t9 = make_tick(9, 0, AutoFuelSaving::Auto, Some(&s_shift1), &orders, &profile);
        t9.last_lap = Some(LapFeedback {
            lap: 8,
            clean_green: true,
            actual_burn: Some(3.3285),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(4.9),
                observed_short_shift: false,
            },
        });
        assert!(tracker.tick(&t9).is_empty(), "1-snap target shift must not fire immediately");

        let s_shift2 = snap_active(1000.0, 1, 5.2, 0.1, make_stop(20));
        let mut t10 = make_tick(10, 0, AutoFuelSaving::Auto, Some(&s_shift2), &orders, &profile);
        t10.last_lap = Some(LapFeedback {
            lap: 9,
            clean_green: true,
            actual_burn: Some(3.318), // 5.2% save
            obs: LapSavingObs {
                observed_coast_save_pct: Some(5.1),
                observed_short_shift: false,
            },
        });
        let ev10 = tracker.tick(&t10);
        assert!(
            matches!(ev10.as_slice(), [FuelSaveEvent::ProgressUpdate { cue, .. }] if (cue.save_pct - 5.2).abs() < 1e-6),
            "2-snap target shift >= 1.0% must emit ProgressUpdate, got {ev10:?}"
        );

        // Under-saving for 2 laps (L11-L12) -> UnderSavingTrying at L12; recovery on L13 -> OnTarget confirmation!
        for lap in [11_u32, 12] {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_shift2), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.43), // 2.0% save vs 5.2% target
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(2.0),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            if lap == 12 {
                assert!(matches!(ev.as_slice(), [FuelSaveEvent::UnderSavingTrying { .. }]), "got {ev:?}");
            }
        }
        let mut t13 = make_tick(13, 0, AutoFuelSaving::Auto, Some(&s_shift2), &orders, &profile);
        t13.last_lap = Some(LapFeedback {
            lap: 12,
            clean_green: true,
            actual_burn: Some(3.318), // back on 5.2%
            obs: LapSavingObs {
                observed_coast_save_pct: Some(5.2),
                observed_short_shift: false,
            },
        });
        let ev13 = tracker.tick(&t13);
        assert!(
            matches!(ev13.as_slice(), [FuelSaveEvent::OnTarget { .. }]),
            "recovery back onto target after UnderSavingTrying must confirm, got {ev13:?}"
        );

        // Last 3 laps before stop (stop at L20 -> L17, L18, L19): fires ProgressUpdate each lap.
        for lap in [17_u32, 18, 19] {
            let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&s_shift2), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.318),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(5.2),
                    observed_short_shift: false,
                },
            });
            let ev = tracker.tick(&t);
            assert!(
                matches!(ev.as_slice(), [FuelSaveEvent::ProgressUpdate { .. }]),
                "last 3 laps before stop (lap {lap}/20) must emit ProgressUpdate, got {ev:?}"
            );
        }
    }

    #[test]
    fn push_from_lap_arithmetic_only_reported_when_ahead_of_required_save() {
        // Stint 1 from lap 5 (frac 0.0) to stop lap 29 (25 laps remaining), push_burn = 2.64 L/lap,
        // cushion = 0.25 laps -> needed at push = 25.25 * 2.64 = 66.66 L.
        // With fuel_left = 63.16 L (shortfall = 3.50 L -> ~5.3% average save required):
        // - Saving 8.0% (actual_burn = 2.4288, saving 0.2112/lap) needs 16.57 laps -> push from L22 (< 29).
        let ahead = compute_push_from_lap(5, 0.0, 29.0, 63.16, 2.64, 2.64 * 0.92, 0.25);
        assert_eq!(ahead, Some(22));
        // - Saving 5.3% (right on required rate, actual_burn = 2.50008): no push phase before L29 -> None.
        let on_rate = compute_push_from_lap(5, 0.0, 29.0, 63.16, 2.64, 2.64 * 0.947, 0.25);
        assert_eq!(on_rate, None);
        // - Saving less than required (3.0%) -> None.
        let behind = compute_push_from_lap(5, 0.0, 29.0, 63.16, 2.64, 2.64 * 0.97, 0.25);
        assert_eq!(behind, None);
        // - Already have enough fuel to push (fuel_left = 70.0 L) -> None.
        let banked = compute_push_from_lap(5, 0.0, 29.0, 70.0, 2.64, 2.64 * 0.92, 0.25);
        assert_eq!(banked, None);
    }

    #[test]
    fn accept_save_plan_does_not_abort_when_save_plan_ranks_second_while_still_cutting_a_stop() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut tracker = FuelSaveTracker::new();
        let make_snap = |at_s: f64, stay_first: bool| {
            let mut save = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 5.0),
                },
                0.0,
                if stay_first { -0.5 } else { 2.0 },
                2,
                None,
            );
            save.expected.stops_mean = 1.05;
            let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
            stay.expected.stops_mean = 2.0;
            let plans = if stay_first {
                vec![stay, save]
            } else {
                vec![save, stay]
            };
            StrategySnapshot {
                at_s,
                root_lap: 5,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans,
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        let s0 = make_snap(100.0, false);
        let _ = tracker.tick(&make_tick(4, 0, AutoFuelSaving::Propose, Some(&s0), &orders, &profile));
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // StayOut temporarily edges ahead at plans[0], while CutStopAcrossRace remains in plans[1]
        // still cutting a stop (1.05 vs 2.0): accepted plan must NOT abort!
        for (lap, at_s) in [(5_u32, 200.0), (6, 300.0), (7, 400.0)] {
            let s = make_snap(at_s, true);
            let ev = tracker.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "accepted save plan still cutting stops in plans[1] must not abort on L{lap}: {ev:?}"
            );
            assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        }
    }

    #[test]
    fn progress_update_when_meeting_target_prevents_next_lap_on_target_chatter() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut tracker = FuelSaveTracker::new();
        let snap = |at_s: f64| StrategySnapshot {
            at_s,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![
                {
                    let mut p = plan_summary(
                        Move::StayOutSave {
                            goal: SaveGoal::CutStopAcrossRace,
                            plan: StintFuelPlan::single_stint(1, 4.0),
                        },
                        0.0,
                        2.0,
                        2,
                        None,
                    );
                    p.expected.stops_mean = 1.02;
                    p
                },
                {
                    let mut s = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
                    s.expected.stops_mean = 2.0;
                    s
                },
            ],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // L7: initiate (4.0% target)
        let s7 = snap(700.0);
        let _ = tracker.tick(&make_tick(7, 0, AutoFuelSaving::Propose, Some(&s7), &orders, &profile));
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // L8-L9: driver saves 4.9% (just above +0.6% on_target_band, below +1.5% over-save)
        for (lap, at_s) in [(8_u32, 800.0), (9, 900.0)] {
            let s = snap(at_s);
            let mut t = make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile);
            t.last_lap = Some(LapFeedback {
                lap: lap - 1,
                clean_green: true,
                actual_burn: Some(3.5 * (1.0 - 0.049)),
                obs: LapSavingObs {
                    observed_coast_save_pct: Some(4.8),
                    observed_short_shift: false,
                },
            });
            let _ = tracker.tick(&t);
        }

        // L10: 3-lap periodic ProgressUpdate fires (4.9% vs 4.0% target).
        let s10 = snap(1000.0);
        let mut t10 = make_tick(10, 0, AutoFuelSaving::Propose, Some(&s10), &orders, &profile);
        t10.last_lap = Some(LapFeedback {
            lap: 9,
            clean_green: true,
            actual_burn: Some(3.5 * (1.0 - 0.049)),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(4.8),
                observed_short_shift: false,
            },
        });
        let ev10 = tracker.tick(&t10);
        assert!(
            ev10.iter().any(|e| matches!(e, FuelSaveEvent::ProgressUpdate { .. })),
            "expected L10 ProgressUpdate, got {ev10:?}"
        );

        // L11: driver hits 4.1% (inside ±0.6% on_target_band) — must NOT chatter OnTarget
        // the very next lap after ProgressUpdate already confirmed we're hitting/beating target!
        let s11 = snap(1100.0);
        let mut t11 = make_tick(11, 0, AutoFuelSaving::Propose, Some(&s11), &orders, &profile);
        t11.last_lap = Some(LapFeedback {
            lap: 10,
            clean_green: true,
            actual_burn: Some(3.5 * (1.0 - 0.041)),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(4.0),
                observed_short_shift: false,
            },
        });
        let ev11 = tracker.tick(&t11);
        assert!(
            !ev11.iter().any(|e| matches!(e, FuelSaveEvent::OnTarget { .. })),
            "must not emit redundant OnTarget on L11 right after L10 ProgressUpdate: {ev11:?}"
        );
    }

    #[test]
    fn accept_save_plan_does_not_loop_after_target_banked_or_aborted_or_non_stop_cutting_save() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let make_snap = |at_s: f64, save_pct: f64, save_stops: f64, stay_stops: f64| {
            let mut save = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, save_pct),
                },
                0.0,
                1.0,
                2,
                None,
            );
            save.expected.stops_mean = save_stops;
            let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
            stay.expected.stops_mean = stay_stops;
            StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![stay, save],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Case A: Non-stop-cutting save (both 1.0 stops, e.g. laps_left + 1) must NOT initiate.
        let mut t_idle = FuelSaveTracker::new();
        let s_noop = make_snap(100.0, 5.0, 1.0, 1.0);
        let ev = t_idle.tick(&make_tick(10, 0, AutoFuelSaving::Propose, Some(&s_noop), &orders, &profile));
        assert!(ev.is_empty(), "non-stop-cutting save must not initiate under accept_save_plan: {ev:?}");
        assert_eq!(t_idle.state(), FuelSaveState::Idle);

        // Case B: Failed save (Aborted) followed by another tick with the same failed save in plans
        // must NOT re-initiate an infinite AutoInitiate <-> Aborted loop.
        let mut t_fail = FuelSaveTracker::new();
        let s_init = make_snap(100.0, 5.0, 2.25, 3.25);
        let _ = t_fail.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s_init), &orders, &profile));
        assert_eq!(t_fail.state(), FuelSaveState::ActiveAuto);
        let s_f1 = make_snap(200.0, 5.0, 3.25, 3.25);
        let _ = t_fail.tick(&make_tick(9, 0, AutoFuelSaving::Propose, Some(&s_f1), &orders, &profile));
        let s_f2 = make_snap(300.0, 5.0, 3.25, 3.25);
        let ev_abort = t_fail.tick(&make_tick(10, 0, AutoFuelSaving::Propose, Some(&s_f2), &orders, &profile));
        assert!(ev_abort.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })), "{ev_abort:?}");
        let s_f3 = make_snap(400.0, 5.0, 3.25, 3.25);
        let ev_after = t_fail.tick(&make_tick(11, 0, AutoFuelSaving::Propose, Some(&s_f3), &orders, &profile));
        assert!(ev_after.is_empty(), "must not re-initiate after Aborted when save cuts 0 stops: {ev_after:?}");
        assert_eq!(t_fail.state(), FuelSaveState::Idle);

        // Case C: Banked save (TargetBanked) followed by another tick with a 5.0% non-stop-cutting
        // save still in plans must NOT re-initiate an infinite TargetBanked <-> AutoInitiate loop.
        let mut t_bank = FuelSaveTracker::new();
        let _ = t_bank.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s_init), &orders, &profile));
        let s_b1 = make_snap(200.0, 5.0, 2.25, 2.27);
        let _ = t_bank.tick(&make_tick(9, 0, AutoFuelSaving::Propose, Some(&s_b1), &orders, &profile));
        let s_b2 = make_snap(300.0, 5.0, 2.25, 2.27);
        let ev_bank = t_bank.tick(&make_tick(10, 0, AutoFuelSaving::Propose, Some(&s_b2), &orders, &profile));
        assert!(ev_bank.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })), "{ev_bank:?}");
        let s_b3 = make_snap(400.0, 5.0, 2.25, 2.27);
        let ev_after_bank = t_bank.tick(&make_tick(11, 0, AutoFuelSaving::Propose, Some(&s_b3), &orders, &profile));
        assert!(
            ev_after_bank.is_empty(),
            "must not re-initiate after TargetBanked when save cuts 0 stops: {ev_after_bank:?}"
        );
        assert_eq!(t_bank.state(), FuelSaveState::TargetBanked);
    }

    #[test]
    fn fractional_stops_mean_baseline_banks_instead_of_falsely_aborting() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut tracker = FuelSaveTracker::new();
        let make_snap = |at_s: f64, save_stops: f64, stay_stops: f64| {
            let mut save = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 5.0),
                },
                0.0,
                1.0,
                2,
                None,
            );
            save.expected.stops_mean = save_stops;
            let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
            stay.expected.stops_mean = stay_stops;
            StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![save, stay],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Fractional baseline: plain=1.50, save=1.00 (gap 0.50).
        let s0 = make_snap(100.0, 1.00, 1.50);
        let _ = tracker.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s0), &orders, &profile));
        let s1 = make_snap(150.0, 1.00, 1.50);
        let _ = tracker.tick(&make_tick(6, 0, AutoFuelSaving::Propose, Some(&s1), &orders, &profile));

        // Plain StayOut drops to 1.02 (drop = 0.48, gap = 0.02): must emit TargetBanked, NOT Aborted!
        let s2 = make_snap(200.0, 1.00, 1.02);
        let _ = tracker.tick(&make_tick(15, 0, AutoFuelSaving::Propose, Some(&s2), &orders, &profile));
        let s3 = make_snap(300.0, 1.00, 1.02);
        let ev = tracker.tick(&make_tick(16, 0, AutoFuelSaving::Propose, Some(&s3), &orders, &profile));
        assert!(
            ev.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "fractional 1.50 -> 1.02 drop must bank, not abort: {ev:?}"
        );
    }

    #[test]
    fn reemit_banked_and_aborted_respect_box_now_and_changed_driver_order() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut tracker = FuelSaveTracker::new();
        let make_snap = |at_s: f64, plans: Vec<PlanSummary>| StrategySnapshot {
            at_s,
            root_lap: 20,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans,
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut save = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            1.0,
            2,
            None,
        );
        save.expected.stops_mean = 1.0;
        let mut stay_2 = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay_2.expected.stops_mean = 2.0;
        let mut stay_1 = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay_1.expected.stops_mean = 1.02;
        let box_now = plan_summary(
            Move::BoxNow(crate::engineer::strategy::PitServiceChoice::keep(
                crate::engineer::strategy::FuelTarget::Full,
            )),
            0.0,
            5.0,
            2,
            None,
        );

        let s0 = make_snap(100.0, vec![save.clone(), stay_2]);
        let _ = tracker.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s0), &orders, &profile));
        let s1 = make_snap(200.0, vec![stay_1.clone(), save.clone()]);
        let _ = tracker.tick(&make_tick(20, 0, AutoFuelSaving::Propose, Some(&s1), &orders, &profile));
        let s2 = make_snap(300.0, vec![stay_1.clone(), save.clone()]);
        let ev = tracker.tick(&make_tick(21, 0, AutoFuelSaving::Propose, Some(&s2), &orders, &profile));
        assert!(ev.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })));

        // Dropped TargetBanked must NOT re-emit on a pit-in lap where BoxNow leads.
        tracker.rearm_dropped(FuelSaveDropKind::TargetBanked);
        let s_box = make_snap(400.0, vec![box_now, stay_1.clone()]);
        let ev_box = tracker.tick(&make_tick(22, 0, AutoFuelSaving::Propose, Some(&s_box), &orders, &profile));
        assert!(
            !ev_box.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "re-armed TargetBanked must not speak when BoxNow leads: {ev_box:?}"
        );

        // Dropped TargetBanked must be discarded if pilot switches to an explicit SavePct order.
        tracker.rearm_dropped(FuelSaveDropKind::TargetBanked);
        let mut ord_changed = orders.clone();
        ord_changed.stint_fuel.insert(1, StintFuelTarget::SavePct(6.0).into());
        let s_after = make_snap(500.0, vec![stay_1]);
        let ev_ord = tracker.tick(&make_tick(23, 0, AutoFuelSaving::Propose, Some(&s_after), &ord_changed, &profile));
        assert!(
            !ev_ord.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "re-armed TargetBanked must be discarded after driver changes order: {ev_ord:?}"
        );
    }

    #[test]
    fn accept_save_plan_does_not_loop_when_box_now_leads_or_when_plans1_is_non_stop_cutting_or_bridge() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let make_snap = |at_s: f64, plans: Vec<PlanSummary>, advisory: Option<PlanSummary>| StrategySnapshot {
            at_s,
            root_lap: 15,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans,
            advisory_save: advisory,
            rivals: Vec::new(),
        };
        let box_now = plan_summary(
            Move::BoxNow(crate::engineer::strategy::PitServiceChoice::keep(
                crate::engineer::strategy::FuelTarget::Full,
            )),
            0.0,
            5.0,
            2,
            None,
        );
        let mut stay_2 = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay_2.expected.stops_mean = 2.0;
        let mut save_cut = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.5),
            },
            0.0,
            1.0,
            2,
            None,
        );
        save_cut.expected.stops_mean = 1.0;

        // 1. BoxNow leads plans[0]: accept_save_plan must NOT initiate from plans[1..], avoiding
        //    an infinite AutoInitiate <-> SyncAdoption(false) loop on pit-in laps!
        let mut t_box = FuelSaveTracker::new();
        let s_box = make_snap(100.0, vec![box_now, stay_2.clone(), save_cut.clone()], None);
        let ev_box = t_box.tick(&make_tick(15, 0, AutoFuelSaving::Propose, Some(&s_box), &orders, &profile));
        assert!(
            !ev_box.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "must not AutoInitiate from plans[1..] when BoxNow leads plans[0]: {ev_box:?}"
        );
        assert_eq!(t_box.state(), FuelSaveState::Idle);

        // 2. plans = [StayOut(2.0), CutStop(3.0%, stops=1.98), CutStop(5.5%, stops=1.0)]:
        //    must initiate 5.5% and stay ActiveAuto without falsely aborting on plans[1]'s 1.98!
        let mut save_weak = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 3.0),
            },
            0.0,
            -0.5,
            1,
            None,
        );
        save_weak.expected.stops_mean = 1.98;
        let mut t_dual = FuelSaveTracker::new();
        for (lap, at_s) in [(10_u32, 100.0), (11, 200.0), (12, 300.0), (13, 400.0)] {
            let s = make_snap(at_s, vec![stay_2.clone(), save_weak.clone(), save_cut.clone()], None);
            let ev = t_dual.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "non-stop-cutting plans[1] must not abort active stop-cutting plans[2] on L{lap}: {ev:?}"
            );
            assert_eq!(t_dual.state(), FuelSaveState::ActiveAuto);
        }
        assert!((t_dual.active_save_pct.unwrap_or(0.0) - 5.5).abs() < 1e-6);

        // 3. A losing BridgeToEvent in advisory_save (held_for == 0) must NOT initiate under
        //    accept_save_plan!
        let mut bridge = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::BridgeToEvent,
                plan: StintFuelPlan::single_stint(1, 4.0),
            },
            0.0,
            -2.0,
            0,
            None,
        );
        bridge.expected.stops_mean = 1.0;
        let mut t_bridge = FuelSaveTracker::new();
        let s_br = make_snap(100.0, vec![stay_2], Some(bridge));
        let ev_br = t_bridge.tick(&make_tick(10, 0, AutoFuelSaving::Propose, Some(&s_br), &orders, &profile));
        assert!(
            !ev_br.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "accept_save_plan must not auto-initiate losing BridgeToEvent from advisory_save: {ev_br:?}"
        );
    }

    #[test]
    fn adoptable_advisory_and_bridge_under_accept_save_plan_never_block_aborts_or_confirmations() {
        let profile = test_profile();
        let make_snap = |at_s: f64, plans: Vec<PlanSummary>, advisory: Option<PlanSummary>| StrategySnapshot {
            at_s,
            root_lap: 15,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans,
            advisory_save: advisory,
            rivals: Vec::new(),
        };
        let future_stop = Some(StopForecast {
            share: 1.0,
            lap_p10: 28,
            lap_median: 28,
            lap_p90: 28,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let mut stay_2 = plan_summary(Move::StayOut, 0.0, 0.0, 0, future_stop.clone());
        stay_2.expected.stops_mean = 2.0;
        let mut save_cut = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.4),
            },
            0.0,
            1.0,
            2,
            future_stop.clone(),
        );
        save_cut.expected.stops_mean = 1.02;
        let mut save_weak_top = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 3.2),
            },
            0.0,
            0.2,
            1,
            future_stop,
        );
        save_weak_top.expected.stops_mean = 1.98;
        let mut push_blocked_splash = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::SkipFinalSplash,
                plan: StintFuelPlan::single_stint(1, 4.0),
            },
            0.0,
            0.5,
            0,
            None,
        );
        push_blocked_splash.expected.stops_mean = 1.0;

        // Subcase A: Push-blocked advisory in snap.advisory_save must NEVER jam awaiting_adopted
        // or block Aborted when CutStopAcrossRace disappears from plans!
        let orders_final_push = DriverStrategyOrders {
            accept_save_plan: true,
            final_stint_fuel: Some(StintFuelTarget::Push.into()),
            ..DriverStrategyOrders::default()
        };
        let mut t_a = FuelSaveTracker::new();
        let s0 = make_snap(
            100.0,
            vec![stay_2.clone(), save_cut.clone()],
            Some(push_blocked_splash.clone()),
        );
        let ev0 = t_a.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s0), &orders_final_push, &profile));
        assert!(ev0.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })));
        assert!(!t_a.awaiting_adopted_snapshot, "initiating from plans must not await adoption");

        // Save disappears while push-blocked advisory remains -> must Aborted after 2 snapshots!
        let s1 = make_snap(200.0, vec![stay_2.clone()], Some(push_blocked_splash.clone()));
        let _ = t_a.tick(&make_tick(9, 0, AutoFuelSaving::Propose, Some(&s1), &orders_final_push, &profile));
        let s2 = make_snap(300.0, vec![stay_2.clone()], Some(push_blocked_splash.clone()));
        let ev2 = t_a.tick(&make_tick(10, 0, AutoFuelSaving::Propose, Some(&s2), &orders_final_push, &profile));
        assert!(
            ev2.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
            "disappearance must emit Aborted even with non-adoptable advisory present: {ev2:?}"
        );

        // Also BoxNow leading plans[0] must stay quiet even with push-blocked advisory.
        let mut t_a_box = FuelSaveTracker::new();
        let _ = t_a_box.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s0), &orders_final_push, &profile));
        assert_eq!(t_a_box.state(), FuelSaveState::ActiveAuto);
        let box_now = plan_summary(
            Move::BoxNow(crate::engineer::strategy::PitServiceChoice::keep(
                crate::engineer::strategy::FuelTarget::Full,
            )),
            0.0,
            5.0,
            2,
            None,
        );
        let s_box = make_snap(200.0, vec![box_now, stay_2.clone()], Some(push_blocked_splash));
        let ev_box = t_a_box.tick(&make_tick(9, 0, AutoFuelSaving::Propose, Some(&s_box), &orders_final_push, &profile));
        assert!(ev_box.is_empty(), "{ev_box:?}");

        // Subcase B: Propose mode offers winning BridgeToEvent (held_for = 2), pilot says "hazlo"
        // (accept_save_plan = true) -> immediately initiates BridgeToEvent, stays ActiveAuto while
        // BridgeToEvent leads plans[0], and cleanly aborts without re-initiating once StayOut
        // retakes plans[0]!
        let bridge_win = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::BridgeToEvent,
                plan: StintFuelPlan::single_stint(1, 4.0),
            },
            0.0,
            10.0,
            2,
            None,
        );
        let mut t_b = FuelSaveTracker::new();
        let default_orders = DriverStrategyOrders::default();
        let s_prop = make_snap(100.0, vec![stay_2.clone()], Some(bridge_win.clone()));
        let ev_prop = t_b.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_prop), &default_orders, &profile));
        assert!(ev_prop.iter().any(|e| matches!(e, FuelSaveEvent::Proposed { .. })));

        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let ev_acc = t_b.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_prop), &accepted, &profile));
        assert!(
            ev_acc.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { cue } if cue.goal == SaveGoal::BridgeToEvent)),
            "confirming Bono's proposed BridgeToEvent via accept_save_plan must initiate it: {ev_acc:?}"
        );
        // Post-adoption snapshot with BridgeToEvent leading plans[0]: stays ActiveAuto.
        let s_br_top = make_snap(200.0, vec![bridge_win.clone(), stay_2.clone()], None);
        let ev_br_top = t_b.tick(&make_tick(6, 0, AutoFuelSaving::Propose, Some(&s_br_top), &accepted, &profile));
        assert!(!ev_br_top.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })));
        assert_eq!(t_b.state(), FuelSaveState::ActiveAuto);

        // Rain clears: StayOut retakes plans[0], BridgeToEvent drops to plans[1] -> Aborted after 2
        // snapshots and stays Idle on the next tick!
        let s_br_lost1 = make_snap(300.0, vec![stay_2.clone(), bridge_win.clone()], None);
        let _ = t_b.tick(&make_tick(7, 0, AutoFuelSaving::Propose, Some(&s_br_lost1), &accepted, &profile));
        let s_br_lost2 = make_snap(400.0, vec![stay_2.clone(), bridge_win.clone()], None);
        let ev_br_ab = t_b.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s_br_lost2), &accepted, &profile));
        assert!(
            ev_br_ab.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
            "losing BridgeToEvent in plans[1] must abort cleanly: {ev_br_ab:?}"
        );
        let s_br_lost3 = make_snap(500.0, vec![stay_2.clone(), bridge_win], None);
        let ev_br_idle = t_b.tick(&make_tick(9, 0, AutoFuelSaving::Propose, Some(&s_br_lost3), &accepted, &profile));
        assert!(
            !ev_br_idle.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "losing BridgeToEvent in plans[1] must NOT re-initiate after abort: {ev_br_idle:?}"
        );

        // Subcase C: Non-stop-cutting plans[0] (3.2%, 1.98 stops) ahead of stop-cutting plans[2]
        // (5.4%, 1.02 stops) must stay ActiveAuto on 5.4% without falsely aborting on plans[0]!
        let mut t_c = FuelSaveTracker::new();
        for (lap, at_s) in [(10_u32, 100.0), (11, 200.0), (12, 300.0)] {
            let s = make_snap(
                at_s,
                vec![save_weak_top.clone(), stay_2.clone(), save_cut.clone()],
                None,
            );
            let ev = t_c.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &accepted, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "non-stop-cutting plans[0] must not abort active stop-cutting plans[2]: {ev:?}"
            );
            assert_eq!(t_c.state(), FuelSaveState::ActiveAuto);
        }
        assert!((t_c.active_save_pct.unwrap_or(0.0) - 5.4).abs() < 1e-6);
    }

    #[test]
    fn paired_stops_mean_tracks_shared_weather_shifts_without_false_bank_or_abort() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let make_snap = |at_s: f64, save_stops: f64, stay_stops: f64| {
            let mut save = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 5.0),
                },
                0.0,
                1.0,
                2,
                None,
            );
            save.expected.stops_mean = save_stops;
            let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
            stay.expected.stops_mean = stay_stops;
            StrategySnapshot {
                at_s,
                root_lap: 12,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![save, stay],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Case A: Rain forecast adds +1 wet stop at initiation (plain=3.0, save=2.0), then rain
        // clears (plain=2.0, save=1.0), then dry save FAILS (plain=2.0, save=2.0) -> MUST emit
        // Aborted, NOT TargetBanked!
        let mut t_clear = FuelSaveTracker::new();
        for (lap, at_s, save_s, stay_s) in [
            (5_u32, 100.0, 2.0, 3.0),
            (6, 200.0, 2.0, 3.0),
            (10, 300.0, 1.0, 2.0),
            (11, 400.0, 1.0, 2.0),
            (15, 500.0, 2.0, 2.0),
        ] {
            let s = make_snap(at_s, save_s, stay_s);
            let _ = t_clear.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile));
        }
        let s_fail2 = make_snap(600.0, 2.0, 2.0);
        let ev_fail = t_clear.tick(&make_tick(16, 0, AutoFuelSaving::Propose, Some(&s_fail2), &orders, &profile));
        assert!(
            ev_fail.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
            "failed save after rain clears must emit Aborted, not TargetBanked: {ev_fail:?}"
        );
        assert!(!ev_fail.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })));

        // Case B: Start dry (plain=2.0, save=1.0), rain arrives (+1 stop on both -> 3.0 vs 2.0),
        // then pilot genuinely banks the dry stop cut (plain=2.0, save=2.0) -> MUST emit
        // TargetBanked, NOT Aborted!
        let mut t_rain = FuelSaveTracker::new();
        for (lap, at_s, save_s, stay_s) in [
            (5_u32, 100.0, 1.0, 2.0),
            (6, 200.0, 1.0, 2.0),
            (10, 300.0, 2.0, 3.0),
            (11, 400.0, 2.0, 3.0),
            (15, 500.0, 2.0, 2.0),
        ] {
            let s = make_snap(at_s, save_s, stay_s);
            let _ = t_rain.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile));
        }
        let s_bank2 = make_snap(600.0, 2.0, 2.0);
        let ev_bank = t_rain.tick(&make_tick(16, 0, AutoFuelSaving::Propose, Some(&s_bank2), &orders, &profile));
        assert!(
            ev_bank.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "genuinely banked save after rain arrives must emit TargetBanked, not Aborted: {ev_bank:?}"
        );
        assert!(
            !ev_bank.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. }))
        );
    }

    #[test]
    fn paired_stops_mean_ignores_monte_carlo_jitter_ratchet() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let make_snap = |at_s: f64, save_stops: f64, stay_stops: f64| {
            let mut save = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 5.0),
                },
                0.0,
                1.0,
                2,
                None,
            );
            save.expected.stops_mean = save_stops;
            let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
            stay.expected.stops_mean = stay_stops;
            StrategySnapshot {
                at_s,
                root_lap: 12,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 3,
                plans: vec![save, stay],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Case A: Failed save (save climbs 0.90 -> 2.10) while plain jitters cyclically around
        // 2.10 (`2.02 -> 2.10 -> 2.18`, zero net trend): step-by-step diffs ratchet baseline up
        // by +0.60+ and falsely emit TargetBanked unless baseline-relative diffs are used!
        let mut t_fail = FuelSaveTracker::new();
        let mut t = 100.0;
        let s0 = make_snap(t, 0.90, 2.10);
        let _ = t_fail.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s0), &orders, &profile));
        let plain_jitter = [2.02, 2.10, 2.18];
        for i in 0..18_u32 {
            t += 50.0;
            let save_s = 0.90 + f64::from(i + 1) * 0.05;
            let plain_s = plain_jitter[(i as usize) % plain_jitter.len()];
            let s = make_snap(t, save_s, plain_s);
            let _ = t_fail.tick(&make_tick(6 + i, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile));
        }
        let sf1 = make_snap(t + 50.0, 2.10, 2.10);
        let _ = t_fail.tick(&make_tick(25, 0, AutoFuelSaving::Propose, Some(&sf1), &orders, &profile));
        let sf2 = make_snap(t + 100.0, 2.10, 2.10);
        let ev_fail = t_fail.tick(&make_tick(26, 0, AutoFuelSaving::Propose, Some(&sf2), &orders, &profile));
        assert!(
            ev_fail.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
            "failed save under MC jitter must emit Aborted, not TargetBanked: {ev_fail:?}"
        );

        // Case B: Banked save (plain drops 2.10 -> 0.90) while save jitters cyclically around
        // 0.90 (`0.98 -> 0.90 -> 0.82`, zero net trend): must NOT ratchet baseline down and
        // falsely emit Aborted!
        let mut t_bank = FuelSaveTracker::new();
        let mut tb = 100.0;
        let sb0 = make_snap(tb, 0.90, 2.10);
        let _ = t_bank.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&sb0), &orders, &profile));
        let save_jitter = [0.98, 0.90, 0.82];
        for i in 0..18_u32 {
            tb += 50.0;
            let plain_s = 2.10 - f64::from(i + 1) * 0.05;
            let save_s = save_jitter[(i as usize) % save_jitter.len()];
            let s = make_snap(tb, save_s, plain_s);
            let _ = t_bank.tick(&make_tick(6 + i, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile));
        }
        let sb1 = make_snap(tb + 50.0, 0.90, 0.90);
        let _ = t_bank.tick(&make_tick(25, 0, AutoFuelSaving::Propose, Some(&sb1), &orders, &profile));
        let sb2 = make_snap(tb + 100.0, 0.90, 0.90);
        let ev_bank = t_bank.tick(&make_tick(26, 0, AutoFuelSaving::Propose, Some(&sb2), &orders, &profile));
        assert!(
            ev_bank.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "banked save under MC jitter must emit TargetBanked, not Aborted: {ev_bank:?}"
        );
    }

    #[test]
    fn accept_save_plan_with_exact_lap_does_not_loop_target_banked_while_cutting_stop() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            stop_lap: Some(crate::engineer::strategy::orders::StopLapOrder::ExactLap(20)),
            ..DriverStrategyOrders::default()
        };
        let stop20 = Some(StopForecast {
            share: 1.0,
            lap_p10: 20,
            lap_median: 20,
            lap_p90: 20,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let mut save = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            1.0,
            2,
            stop20.clone(),
        );
        save.expected.stops_mean = 1.0;
        let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, stop20);
        stay.expected.stops_mean = 2.0;

        let mut tracker = FuelSaveTracker::new();
        for (lap, at_s) in [(10_u32, 100.0), (11, 200.0), (12, 300.0), (13, 400.0), (14, 500.0)] {
            let snap = StrategySnapshot {
                at_s,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 2,
                plans: vec![save.clone(), stay.clone()],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let mut tick = make_tick(lap, 0, AutoFuelSaving::Propose, Some(&snap), &orders, &profile);
            // Push pace easily reaches ExactLap(20) with +0.50 laps in hand, yet CutStopAcrossRace
            // still cuts a full stop later in the race (1.0 vs 2.0): must NOT emit TargetBanked!
            tick.push_margin_laps_to_target = Some(0.50);
            let ev = tracker.tick(&tick);
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
                "ExactLap + accept_save_plan must not emit TargetBanked while still cutting a stop (L{lap}): {ev:?}"
            );
            assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);
        }
    }

    #[test]
    fn weak_save_order_handles_later_rain_shift_matching_offered_pct_and_stop_cutting_order() {
        let profile = test_profile();
        let make_driver_snap = |at_s: f64, pct: f64, order_stops: f64, plain_stops: Option<f64>| {
            let mut ord_plan = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: StintFuelPlan::single_stint(1, pct),
                },
                0.0,
                0.0,
                1,
                None,
            );
            ord_plan.expected.stops_mean = order_stops;
            let mut plans = vec![ord_plan];
            if let Some(ps) = plain_stops {
                let mut st = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
                st.expected.stops_mean = ps;
                plans.push(st);
            }
            StrategySnapshot {
                at_s,
                root_lap: 10,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 2,
                plans,
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Case A: Later rain forecast shifts stops_mean after order already verified clean ->
        // must NOT emit a stale WeakSaveOrder!
        let mut t_a = FuelSaveTracker::new();
        let mut adv = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            10.0,
            2,
            None,
        );
        adv.expected.stops_mean = 1.0;
        let mut stay2 = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay2.expected.stops_mean = 2.0;
        let s_prop = StrategySnapshot {
            at_s: 100.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay2.clone()],
            advisory_save: Some(adv.clone()),
            rivals: Vec::new(),
        };
        let default_orders = DriverStrategyOrders::default();
        let _ = t_a.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_prop), &default_orders, &profile));
        let mut ord42 = DriverStrategyOrders::default();
        ord42.stint_fuel.insert(1, StintFuelTarget::SavePct(4.2).into());
        for (lap, at_s) in [(6_u32, 200.0), (7, 300.0)] {
            let s = make_driver_snap(at_s, 4.2, 1.05, Some(2.0));
            let _ = t_a.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &ord42, &profile));
        }
        // 10 laps later rain forecast adds a stop (+1.0): order_stops=2.0 vs old offered 1.0.
        for (lap, at_s) in [(16_u32, 1200.0), (17, 1300.0)] {
            let s = make_driver_snap(at_s, 4.2, 2.0, None);
            let ev = t_a.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &ord42, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "later rain forecast shift must not trigger stale WeakSaveOrder: {ev:?}"
            );
        }

        // Case B: Driver enters the exact offered percentage (5.0%) on stint 1 of a multi-stint
        // offer (so DriverOrder simulates 2.0 stops with stint 2 at push) -> must NOT warn!
        let mut t_b = FuelSaveTracker::new();
        let _ = t_b.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_prop), &default_orders, &profile));
        let mut ord50 = DriverStrategyOrders::default();
        ord50.stint_fuel.insert(1, StintFuelTarget::SavePct(5.0).into());
        for (lap, at_s) in [(6_u32, 200.0), (7, 300.0)] {
            let s = make_driver_snap(at_s, 5.0, 2.0, Some(2.0));
            let ev = t_b.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &ord50, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "pinning Bono's own offered 5.0% must not trigger WeakSaveOrder: {ev:?}"
            );
        }

        // Case C: Rain forecast arrived BEFORE pilot set SavePct(4.2): SearchSession publishes
        // StayOut(3.0) while in Auto, then replaces Move::StayOut with DriverOrder(4.2%, 2.0)
        // (no StayOut inside the DriverOrder snapshot!). Cuts a full stop vs cached StayOut(3.0)
        // -> must NOT warn!
        let mut t_c = FuelSaveTracker::new();
        let _ = t_c.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_prop), &default_orders, &profile));
        let mut stay3 = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay3.expected.stops_mean = 3.0;
        let s_rain = StrategySnapshot {
            at_s: 400.0,
            root_lap: 8,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay3],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let _ = t_c.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s_rain), &default_orders, &profile));
        for (lap, at_s) in [(9_u32, 500.0), (10, 600.0)] {
            // Live snapshots under DriverOrder do NOT contain Move::StayOut!
            let s = make_driver_snap(at_s, 4.2, 2.0, None);
            let ev = t_c.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &ord42, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "order cutting 1.0 stop vs cached pre-order StayOut(3.0) must not warn: {ev:?}"
            );
        }

        // Case D: OrderConflict offers 4.0% under a Push order, pilot pins SavePct(4.0) on stint 1
        // (multi-stint offer -> DriverOrder simulates 2.0 stops) -> must NOT warn!
        let mut t_d = FuelSaveTracker::new();
        let mut adv4 = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.0),
            },
            0.0,
            10.0,
            2,
            None,
        );
        adv4.expected.stops_mean = 1.0;
        let s_conf = StrategySnapshot {
            at_s: 100.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay2.clone()],
            advisory_save: Some(adv4),
            rivals: Vec::new(),
        };
        let mut push_ord = DriverStrategyOrders::default();
        push_ord.stint_fuel.insert(1, StintFuelTarget::Push.into());
        let ev_conf = t_d.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_conf), &push_ord, &profile));
        assert!(ev_conf.iter().any(|e| matches!(e, FuelSaveEvent::OrderConflict { .. })));
        let mut ord40 = DriverStrategyOrders::default();
        ord40.stint_fuel.insert(1, StintFuelTarget::SavePct(4.0).into());
        for (lap, at_s) in [(6_u32, 200.0), (7, 300.0)] {
            let s = make_driver_snap(at_s, 4.0, 2.0, None);
            let ev = t_d.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &ord40, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "pinning exact OrderConflict offered 4.0% must not warn: {ev:?}"
            );
        }

        // Case E: ActiveAuto initiates at 5.0%, live target shifts down to 3.4%, then pilot pins
        // SavePct(3.4) -> must NOT warn against the stale 5.0% initial offer!
        let mut t_e = FuelSaveTracker::new();
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut save5 = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            5.0,
            2,
            None,
        );
        save5.expected.stops_mean = 1.0;
        let mut save34 = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 3.4),
            },
            0.0,
            5.0,
            2,
            None,
        );
        save34.expected.stops_mean = 1.0;
        let s_init = StrategySnapshot {
            at_s: 100.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![save5, stay2.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let _ = t_e.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&s_init), &accepted, &profile));
        let s_shift = StrategySnapshot {
            at_s: 200.0,
            root_lap: 8,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![save34, stay2],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let _ = t_e.tick(&make_tick(8, 0, AutoFuelSaving::Propose, Some(&s_shift), &accepted, &profile));
        let mut ord34 = DriverStrategyOrders::default();
        ord34.stint_fuel.insert(1, StintFuelTarget::SavePct(3.4).into());
        for (lap, at_s) in [(9_u32, 300.0), (10, 400.0)] {
            let s = make_driver_snap(at_s, 3.4, 2.0, None);
            let ev = t_e.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &ord34, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "pinning shifted live target 3.4% must not warn against old 5.0% offer: {ev:?}"
            );
        }
    }

    #[test]
    fn exact_lap_failed_save_aborts_and_infeasible_plans1_save_does_not_corrupt_banked_baseline() {
        let profile = test_profile();

        // 1. CutStopAcrossRace + ExactLap(20): when CutStopAcrossRace fails and disappears while
        //    push still needs 2.0 stops (reaching L20 with +0.50 margin), MUST emit Aborted, NOT
        //    TargetBanked!
        let orders_exact = DriverStrategyOrders {
            accept_save_plan: true,
            stop_lap: Some(crate::engineer::strategy::orders::StopLapOrder::ExactLap(20)),
            ..DriverStrategyOrders::default()
        };
        let stop20 = Some(StopForecast {
            share: 1.0,
            lap_p10: 20,
            lap_median: 20,
            lap_p90: 20,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let mut save = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            1.0,
            2,
            stop20.clone(),
        );
        save.expected.stops_mean = 1.0;
        let mut stay2 = plan_summary(Move::StayOut, 0.0, 0.0, 0, stop20);
        stay2.expected.stops_mean = 2.0;

        let mut t_ex = FuelSaveTracker::new();
        let s0 = StrategySnapshot {
            at_s: 100.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![save, stay2.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut tk0 = make_tick(10, 0, AutoFuelSaving::Propose, Some(&s0), &orders_exact, &profile);
        tk0.push_margin_laps_to_target = Some(0.50);
        let _ = t_ex.tick(&tk0);
        assert_eq!(t_ex.state(), FuelSaveState::ActiveAuto);

        // Save fails and vanishes from plans while plain StayOut still needs 2.0 stops.
        let s1 = StrategySnapshot {
            at_s: 200.0,
            root_lap: 11,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay2.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut tk1 = make_tick(11, 0, AutoFuelSaving::Propose, Some(&s1), &orders_exact, &profile);
        tk1.push_margin_laps_to_target = Some(0.50);
        let ev1 = t_ex.tick(&tk1);
        assert!(!ev1.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })));

        let mut s2 = s1;
        s2.at_s = 300.0;
        s2.root_lap = 12;
        let mut tk2 = make_tick(12, 0, AutoFuelSaving::Propose, Some(&s2), &orders_exact, &profile);
        tk2.push_margin_laps_to_target = Some(0.50);
        let ev2 = t_ex.tick(&tk2);
        assert!(
            ev2.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
            "disappeared CutStopAcrossRace under ExactLap must emit Aborted, not TargetBanked: {ev2:?}"
        );
        assert!(!ev2.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })));

        // 2. Multi-stop 3->2 bank where an infeasible (p_dry = 0.25) next-tier 2->1 CutStopAcrossRace
        //    is retained in plans[1..]: must NOT shift baseline down or turn TargetBanked into Aborted!
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut stay3 = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay3.expected.stops_mean = 3.0;
        let mut save_3to2 = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            2.0,
            2,
            None,
        );
        save_3to2.expected.stops_mean = 2.0;

        let mut t_dry = FuelSaveTracker::new();
        let sd0 = StrategySnapshot {
            at_s: 100.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![save_3to2, stay3],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let _ = t_dry.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&sd0), &accepted, &profile));
        assert_eq!(t_dry.state(), FuelSaveState::ActiveAuto);

        // Pilot banks 3->2: plain StayOut drops to 2.0 (p_dry=0.0), while plans[1] has an
        // infeasible 2->1 CutStopAcrossRace with p_dry=0.25!
        let mut stay_banked = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay_banked.expected.stops_mean = 2.0;
        let mut infeasible_next_tier = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 8.0),
            },
            0.25,
            -5.0,
            0,
            None,
        );
        infeasible_next_tier.expected.stops_mean = 1.0;

        let sd1 = StrategySnapshot {
            at_s: 200.0,
            root_lap: 15,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![stay_banked.clone(), infeasible_next_tier.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let _ = t_dry.tick(&make_tick(15, 0, AutoFuelSaving::Propose, Some(&sd1), &accepted, &profile));
        let mut sd2 = sd1;
        sd2.at_s = 300.0;
        sd2.root_lap = 16;
        let ev_d2 = t_dry.tick(&make_tick(16, 0, AutoFuelSaving::Propose, Some(&sd2), &accepted, &profile));
        assert!(
            ev_d2.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })),
            "infeasible p_dry=0.25 plans[1] save must not corrupt baseline or turn bank into Aborted: {ev_d2:?}"
        );

        // 3. Paired gap closing smoothly through the 0.05..0.25 band (`StayOut` leads `[StayOut, save]`
        //    falling 2.0 -> 1.20 -> 1.12 -> 1.02 -> 1.02): must hold ActiveAuto through 1.20/1.12
        //    and emit ONLY TargetBanked (never Aborted just before banking)!
        let mut t_band = FuelSaveTracker::new();
        let mut stay_init = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
        stay_init.expected.stops_mean = 2.0;
        let mut save_1 = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            1.0,
            2,
            None,
        );
        save_1.expected.stops_mean = 1.0;
        let snap_for = |at_s: f64, lap: u32, stay_stops: f64| {
            let mut st = plan_summary(Move::StayOut, 0.0, 0.0, 0, None);
            st.expected.stops_mean = stay_stops;
            StrategySnapshot {
                at_s,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 2,
                plans: vec![st, save_1.clone()],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };
        let sb0 = snap_for(100.0, 5, 2.0);
        let _ = t_band.tick(&make_tick(5, 0, AutoFuelSaving::Propose, Some(&sb0), &accepted, &profile));
        assert_eq!(t_band.state(), FuelSaveState::ActiveAuto);

        let mut saw_banked = false;
        for (lap, at_s, stay_s) in [
            (15_u32, 200.0, 1.20),
            (16, 300.0, 1.12),
            (17, 400.0, 1.02),
            (18, 500.0, 1.02),
        ] {
            let s = snap_for(at_s, lap, stay_s);
            let ev = t_band.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &accepted, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "nearly-banked gap {stay_s} must hold until TargetBanked, not Aborted (L{lap}): {ev:?}"
            );
            if ev.iter().any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. })) {
                saw_banked = true;
            }
        }
        assert!(saw_banked, "closing through 1.20 -> 1.12 -> 1.02 -> 1.02 must emit TargetBanked");
    }

    #[test]
    fn accept_save_plan_recovers_from_backed_off_and_tracks_plans1_stop_lap_for_margins() {
        let profile = test_profile();
        let mut tracker = FuelSaveTracker::new();
        let mut save = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 5.0),
            },
            0.0,
            1.0,
            2,
            Some(StopForecast {
                share: 1.0,
                lap_p10: 28,
                lap_median: 28,
                lap_p90: 28,
                compound: Compound::from_name("Medium"),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            }),
        );
        save.expected.stops_mean = 1.0;
        let mut stay = plan_summary(
            Move::StayOut,
            0.0,
            0.0,
            0,
            Some(StopForecast {
                share: 1.0,
                lap_p10: 20,
                lap_median: 20,
                lap_p90: 20,
                compound: Compound::from_name("Medium"),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            }),
        );
        stay.expected.stops_mean = 2.0;

        // Put tracker into BackedOff via Auto -> Push backoff, then pilot accepts save plan!
        let snap_plans = StrategySnapshot {
            at_s: 500.0,
            root_lap: 12,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![stay, save],
            advisory_save: None,
            rivals: Vec::new(),
        };
        tracker.epoch = Some(1);
        tracker.stint = 1;
        tracker.state = FuelSaveState::BackedOff;
        let mut push_orders = DriverStrategyOrders::default();
        push_orders.stint_fuel.insert(1, StintFuelTarget::Push.into());
        let _ = tracker.tick(&make_tick(12, 0, AutoFuelSaving::Auto, Some(&snap_plans), &push_orders, &profile));
        assert_eq!(tracker.state(), FuelSaveState::BackedOff);

        // Pilot changes mind and says "run the save plan" -> accept_save_plan=true clears Push!
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let ev_rec = tracker.tick(&make_tick(13, 0, AutoFuelSaving::Propose, Some(&snap_plans), &accepted, &profile));
        assert!(
            ev_rec.iter().any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "re-accepting after AutoBackoff must exit BackedOff and AutoInitiate: {ev_rec:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // Push margin against plans = [StayOut(L20), CutStopAcrossRace(L28)] under accept_save_plan
        // must measure against L28 (active save plan), NOT L20 (StayOut)!
        let margin = compute_push_margin_laps_to_target(
            Some(50.0), // 50 / 2.5 = 20 push laps
            Some(2.5),
            13,
            Some(0.0),
            Some(45.0),
            &accepted,
            Some(&snap_plans),
        )
        .unwrap();
        // From L13 (0.0 fraction) to L28 = 16 laps -> margin = 20 - 16 = +4.0 (vs +12.0 if L20!).
        assert!(
            (margin - 4.0).abs() < 0.01,
            "margin must target active plans[1] save stop L28 (+4.0), not plans[0] StayOut L20: got {margin}"
        );
    }

    #[test]
    fn weak_save_order_ignores_stale_pre_order_stay_out_and_mismatched_driver_order_pct() {
        let profile = test_profile();
        let mut tracker = FuelSaveTracker::new();
        tracker.epoch = Some(1);
        tracker.stint = 1;
        tracker.note_offered_save_plan(1.05, 5.0);

        let mut strong_orders = DriverStrategyOrders::default();
        strong_orders.stint_fuel.insert(1, StintFuelTarget::SavePct(5.5).into());

        // Two distinct stale pre-order StayOut snapshots (push pace, stops_mean=2.0) arrive before
        // worker re-roots DriverOrder(5.5%): must NOT fire false WeakSaveOrder!
        for (lap, at_s) in [(5_u32, 400.0), (6, 420.0)] {
            let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 1, None);
            stay.expected.stops_mean = 2.0;
            let snap = StrategySnapshot {
                at_s,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 2,
                plans: vec![stay],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let ev = tracker.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&snap), &strong_orders, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "stale pre-order StayOut must not trigger false WeakSaveOrder: {ev:?}"
            );
        }

        // Also two stale DriverOrder(3.9%) snapshots after upgrading order to 5.5%: must NOT fire!
        for (lap, at_s) in [(7_u32, 500.0), (8, 520.0)] {
            let mut old_order = plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: StintFuelPlan::single_stint(1, 3.9),
                },
                0.0,
                0.0,
                1,
                None,
            );
            old_order.expected.stops_mean = 1.95;
            let snap = StrategySnapshot {
                at_s,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 2,
                plans: vec![old_order],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let ev = tracker.tick(&make_tick(lap, 0, AutoFuelSaving::Propose, Some(&snap), &strong_orders, &profile));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::WeakSaveOrder { .. })),
                "stale DriverOrder(3.9%) must not trigger WeakSaveOrder for SavePct(5.5): {ev:?}"
            );
        }
    }

    #[test]
    fn vanished_cut_stop_save_under_rain_shift_banks_instead_of_hanging_in_hold_band() {
        let profile = test_profile();
        let mut tracker = FuelSaveTracker::new();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };

        // Start CutStopAcrossRace at 2.0 / 1.0 baseline.
        let stop22 = Some(StopForecast {
            share: 0.99,
            lap_p10: 21,
            lap_median: 22,
            lap_p90: 23,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let stop29 = Some(StopForecast {
            share: 0.99,
            lap_p10: 28,
            lap_median: 29,
            lap_p90: 30,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let mut stay_init = plan_summary(Move::StayOut, 0.0, 0.0, 1, stop22);
        stay_init.expected.stops_mean = 2.0;
        let mut save_init = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.5),
            },
            0.0,
            10.0,
            2,
            stop29.clone(),
        );
        save_init.expected.stops_mean = 1.0;
        let snap_init = StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![save_init, stay_init],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let ev_init = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_init),
            &orders,
            &profile,
        ));
        assert!(
            ev_init
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "expected AutoInitiate: {ev_init:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // Now driver banks enough that CutStopAcrossRace drops below 0.1% and stops being
        // generated (`save_plan = None`), while ~20% rain risk shifts StayOut to 1.20 stops
        // (gap = 0.20 against frozen last_save_stops_mean = 1.0, push_drop = 0.80 >= 0.50).
        // Two distinct snapshots must emit TargetBanked rather than hanging in ActiveAuto forever!
        let mut banked = false;
        for (lap, at_s) in [(25_u32, 2400.0), (26, 2500.0), (27, 2600.0)] {
            let mut stay_rain = plan_summary(Move::StayOut, 0.0, 0.0, 1, stop29.clone());
            stay_rain.expected.stops_mean = 1.20;
            let snap = StrategySnapshot {
                at_s,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 256,
                moves_evaluated: 1,
                plans: vec![stay_rain],
                advisory_save: None,
                rivals: Vec::new(),
            };
            let ev = tracker.tick(&make_tick(
                lap,
                0,
                AutoFuelSaving::Auto,
                Some(&snap),
                &orders,
                &profile,
            ));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "banked vanished save under rain shift must not abort: {ev:?}"
            );
            if ev
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. }))
            {
                banked = true;
                break;
            }
        }
        assert!(
            banked,
            "vanished CutStopAcrossRace with StayOut at 1.20 (push_drop=0.80) must emit TargetBanked, not hang in {:?}!",
            tracker.state()
        );
    }

    #[test]
    fn revoking_accept_save_plan_exits_active_auto_in_auto_mode() {
        let profile = test_profile();
        let mut tracker = FuelSaveTracker::new();
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };

        // In default Auto mode, accept an 8% / +1.5 s save that Auto would NOT initiate itself
        // (> AUTO_MAX_SAVE_PCT = 6.0 and < AUTO_MIN_GAIN_S = 8.0).
        let stop22 = Some(StopForecast {
            share: 0.99,
            lap_p10: 21,
            lap_median: 22,
            lap_p90: 23,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let stop29 = Some(StopForecast {
            share: 0.99,
            lap_p10: 28,
            lap_median: 29,
            lap_p90: 30,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        });
        let mut stay = plan_summary(Move::StayOut, 0.0, 0.0, 0, stop22);
        stay.expected.stops_mean = 2.0;
        let mut save = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 8.0),
            },
            0.0,
            1.5,
            2,
            stop29,
        );
        save.expected.stops_mean = 1.0;
        let snap = StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![save, stay],
            advisory_save: None,
            rivals: Vec::new(),
        };

        let ev_init = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&snap),
            &accepted,
            &profile,
        ));
        assert!(
            ev_init
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "accept_save_plan should initiate 8% / +1.5 s save: {ev_init:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::ActiveAuto);

        // Pilot cancels the accepted saving plan while still in default Auto mode:
        // must immediately exit ActiveAuto -> Idle and emit SyncAdoption(false).
        let cancelled = DriverStrategyOrders::default();
        let mut snap2 = snap.clone();
        snap2.at_s = 500.0;
        snap2.root_lap = 5;
        let ev_cancel = tracker.tick(&make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&snap2),
            &cancelled,
            &profile,
        ));
        assert!(
            ev_cancel
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::SyncAdoption(false))),
            "revoking accept_save_plan in Auto mode must emit SyncAdoption(false): {ev_cancel:?}"
        );
        assert_eq!(
            tracker.state(),
            FuelSaveState::BackedOff,
            "revoking accept_save_plan in Auto mode must exit ActiveAuto into BackedOff"
        );

        // Subsequent tick in Auto mode with the same 8% / +1.5 s save must stay BackedOff.
        let mut snap3 = snap;
        snap3.at_s = 600.0;
        snap3.root_lap = 6;
        let ev_after = tracker.tick(&make_tick(
            6,
            0,
            AutoFuelSaving::Auto,
            Some(&snap3),
            &cancelled,
            &profile,
        ));
        assert!(
            !ev_after
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "8% / +1.5 s save must not re-initiate after cancel: {ev_after:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::BackedOff);

        // Also test a 4.0% / +12.0 s save that DOES clear Auto's gain & pct gates: revoking
        // accept_save_plan must stay BackedOff and NOT restart AutoInitiate on subsequent ticks,
        // while re-accepting exits BackedOff cleanly!
        let mut tracker2 = FuelSaveTracker::new();
        let mut save_strong = plan_summary(
            Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.0),
            },
            0.0,
            12.0,
            2,
            snap3.plans[0].follows.clone(),
        );
        save_strong.expected.stops_mean = 1.0;
        let mut stay_strong = snap3.plans[1].clone();
        stay_strong.expected.stops_mean = 2.0;
        let snap_strong_init = StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![save_strong.clone(), stay_strong.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut tk4 = make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_strong_init),
            &accepted,
            &profile,
        );
        tk4.clean_green_laps_completed = 4;
        assert!(
            tracker2
                .tick(&tk4)
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. }))
        );
        assert_eq!(tracker2.state(), FuelSaveState::ActiveAuto);

        // Revoke accept_save_plan -> must enter BackedOff with SyncAdoption(false).
        let mut snap_strong_cancel = snap_strong_init.clone();
        snap_strong_cancel.at_s = 500.0;
        snap_strong_cancel.root_lap = 5;
        let mut tk5 = make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_strong_cancel),
            &cancelled,
            &profile,
        );
        tk5.clean_green_laps_completed = 5;
        let ev5 = tracker2.tick(&tk5);
        assert!(
            ev5.iter()
                .any(|e| matches!(e, FuelSaveEvent::SyncAdoption(false))),
            "revoking strong accepted save must emit SyncAdoption(false): {ev5:?}"
        );
        assert_eq!(tracker2.state(), FuelSaveState::BackedOff);

        // Subsequent advisory snapshot with held_for=2 passing all Auto gates must NOT restart!
        let snap_strong_adv = StrategySnapshot {
            at_s: 600.0,
            root_lap: 6,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay_strong.clone()],
            advisory_save: Some(save_strong.clone()),
            rivals: Vec::new(),
        };
        let mut tk6 = make_tick(
            6,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_strong_adv),
            &cancelled,
            &profile,
        );
        tk6.clean_green_laps_completed = 6;
        let ev6 = tracker2.tick(&tk6);
        assert!(
            !ev6.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "strong 4% / +12 s save must NOT restart AutoInitiate after explicit revoke: {ev6:?}"
        );
        assert_eq!(tracker2.state(), FuelSaveState::BackedOff);

        // Re-accepting exits BackedOff cleanly and re-initiates ActiveAuto.
        let mut snap_reaccept = snap_strong_adv;
        snap_reaccept.at_s = 700.0;
        snap_reaccept.root_lap = 7;
        let mut tk7 = make_tick(
            7,
            0,
            AutoFuelSaving::Auto,
            Some(&snap_reaccept),
            &accepted,
            &profile,
        );
        tk7.clean_green_laps_completed = 7;
        let ev7 = tracker2.tick(&tk7);
        assert!(
            ev7.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "re-accepting after cancel must exit BackedOff and AutoInitiate: {ev7:?}"
        );
        assert_eq!(tracker2.state(), FuelSaveState::ActiveAuto);
    }

    #[test]
    fn cancelling_while_a_dropped_call_waits_to_replay_still_backs_off() {
        let profile = test_profile();
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let cancelled = DriverStrategyOrders::default();
        for (state, kind) in [
            (FuelSaveState::Idle, FuelSaveDropKind::Aborted),
            (FuelSaveState::TargetBanked, FuelSaveDropKind::TargetBanked),
        ] {
            let mut tracker = FuelSaveTracker::new();
            let mut snap = snap_advisory(400.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
            snap.advisory_save = None;
            let mode = AutoFuelSaving::Auto;
            let _ = tracker.tick(&make_tick(5, 0, mode, Some(&snap), &accepted, &profile));
            tracker.state = state;
            tracker.rearm_dropped(kind);

            let ev = tracker.tick(&make_tick(6, 0, mode, Some(&snap), &cancelled, &profile));
            assert!(ev.is_empty(), "{kind:?}: {ev:?}");
            assert_eq!(tracker.state(), FuelSaveState::BackedOff, "{kind:?}");
        }
    }

    #[test]
    fn accepting_an_offered_save_that_cuts_few_stops_starts_it_once() {
        let profile = test_profile();
        let mode = AutoFuelSaving::Auto;
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        // The save avoids a splash in 20% of races: a 0.20-stop cut.
        let offer = |at_s: f64, gain_s: f64| {
            let mut snap = snap_advisory(at_s, 1, 4.0, gain_s, 2, 0.0, 0.0);
            snap.plans[0].expected.stops_mean = 0.20;
            snap
        };
        // Once accepted, the search adopts the save as the leading plan.
        let adopted = |at_s: f64, goal: SaveGoal, gain_s: f64| {
            let mut snap = offer(at_s, gain_s);
            let mut save = snap.advisory_save.take().unwrap();
            save.r#move = Move::StayOutSave {
                goal,
                plan: StintFuelPlan::single_stint(1, 4.0),
            };
            save.lead_over_stay_out = save.lead_over_next;
            snap.plans.insert(0, save);
            snap
        };

        let mut tracker = FuelSaveTracker::new();
        let snap = offer(400.0, 5.0);
        let auto = DriverStrategyOrders::default();
        let ev = tracker.tick(&make_tick(5, 0, mode, Some(&snap), &auto, &profile));
        assert!(
            ev.iter().any(|e| matches!(e, FuelSaveEvent::Proposed { .. })),
            "{ev:?}"
        );
        let snap = adopted(500.0, SaveGoal::SkipFinalSplash, 5.0);
        let ev = tracker.tick(&make_tick(6, 0, mode, Some(&snap), &accepted, &profile));
        assert!(
            ev.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "{ev:?}"
        );

        // It starts once and keeps running while it leads, even when plain push already reaches an
        // exact stop lap with fuel in hand (which would otherwise bank and restart it each root)
        // and its gain dips below the offer threshold for one snapshot.
        for goal in [SaveGoal::SkipFinalSplash, SaveGoal::CutStopAcrossRace] {
            let mut orders = accepted.clone();
            orders.stop_lap = Some(super::super::orders::StopLapOrder::ExactLap(20));
            let mut tracker = FuelSaveTracker::new();
            let mut started = 0;
            for lap in 5..12 {
                let gain_s = if lap == 8 { 3.0 } else { 5.0 };
                let mut snap = adopted(f64::from(lap) * 100.0, goal, gain_s);
                snap.plans[1].follows = Some(StopForecast {
                    share: 0.20,
                    lap_p10: 19,
                    lap_median: 20,
                    lap_p90: 21,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                });
                let mut t = make_tick(lap, 0, mode, Some(&snap), &orders, &profile);
                t.push_margin_laps_to_target = Some(2.0);
                let ev = tracker.tick(&t);
                started += ev
                    .iter()
                    .filter(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. }))
                    .count();
                assert!(
                    !ev.iter().any(|e| matches!(
                        e,
                        FuelSaveEvent::TargetBanked { .. } | FuelSaveEvent::Aborted { .. }
                    )),
                    "{goal:?} lap {lap}: {ev:?}"
                );
            }
            assert_eq!(started, 1, "{goal:?}");
        }

        // A save too weak to offer still isn't started.
        let mut tracker = FuelSaveTracker::new();
        let snap = adopted(500.0, SaveGoal::SkipFinalSplash, 1.5);
        let ev = tracker.tick(&make_tick(6, 0, mode, Some(&snap), &accepted, &profile));
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn a_save_that_cuts_few_stops_reports_banked_or_aborted_correctly() {
        let profile = test_profile();
        // Runs a save that cuts `cut` stops, then either push drops to the save's stops or the
        // save rises to push's, and returns the events that ended it.
        let run = |accept: bool, exact_lap: bool, succeeds: bool, cut: f64| {
            let orders = DriverStrategyOrders {
                accept_save_plan: accept,
                stop_lap: exact_lap.then_some(super::super::orders::StopLapOrder::ExactLap(20)),
                ..DriverStrategyOrders::default()
            };
            let mut tracker = FuelSaveTracker::new();
            let mut started = 0;
            let mut ended = Vec::new();
            for lap in 5..13 {
                let mut snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 10.0, 2, 0.0, 0.0);
                let mut save = snap.advisory_save.take().unwrap();
                save.r#move = Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 4.0),
                };
                save.lead_over_stay_out = save.lead_over_next;
                // The scheduled stop at lap 20, plus a splash in a share `cut` of races.
                let running = lap < 8;
                save.expected.stops_mean = if running || succeeds { 1.0 } else { 1.0 + cut };
                let push = &mut snap.plans[0];
                push.expected.stops_mean = if !running && succeeds { 1.0 } else { 1.0 + cut };
                push.follows = Some(StopForecast {
                    share: 1.0,
                    lap_p10: 19,
                    lap_median: 20,
                    lap_p90: 21,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                });
                if lap == 5 && !accept {
                    snap.advisory_save = Some(save);
                } else {
                    snap.plans.insert(if running { 0 } else { 1 }, save);
                }
                let mut t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
                t.push_margin_laps_to_target = Some(2.0);
                for e in tracker.tick(&t) {
                    match e {
                        FuelSaveEvent::AutoInitiate { .. } => started += 1,
                        FuelSaveEvent::TargetBanked { .. } => ended.push("banked"),
                        FuelSaveEvent::Aborted { .. } => ended.push("aborted"),
                        _ => {}
                    }
                }
            }
            assert_eq!(started, 1);
            ended
        };
        for cut in [0.10, 0.20, 0.40] {
            for accept in [true, false] {
                for exact_lap in [true, false] {
                    let case = format!("cut {cut} accept {accept} exact_lap {exact_lap}");
                    assert_eq!(run(accept, exact_lap, true, cut), ["banked"], "{case}");
                    assert_eq!(run(accept, exact_lap, false, cut), ["aborted"], "{case}");
                }
            }
        }
    }

    /// Ticks an accepted `CutStopAcrossRace` save through `(lap, races, save_stops, push_stops)`
    /// snapshots, the save leading while it gains, and returns when it started and how it ended.
    fn run_accepted_save(snaps: &[(u32, usize, f64, f64)]) -> Vec<(u32, &'static str)> {
        run_accepted_save_with(snaps, |_, _| {})
    }

    /// [`run_accepted_save`], with `edit` applied to each lap's snapshot.
    fn run_accepted_save_with(
        snaps: &[(u32, usize, f64, f64)],
        edit: impl Fn(u32, &mut StrategySnapshot),
    ) -> Vec<(u32, &'static str)> {
        let profile = test_profile();
        let mut orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let mut tracker = FuelSaveTracker::new();
        let mut calls = Vec::new();
        for &(lap, races, save_stops, push_stops) in snaps {
            let gain_s = 60.0 * (push_stops - save_stops);
            let mut snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, gain_s, 2, 0.0, 0.0);
            snap.races_simulated = races;
            let mut save = snap.advisory_save.take().unwrap();
            save.r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.0),
            };
            save.lead_over_stay_out = save.lead_over_next;
            save.expected.stops_mean = save_stops;
            snap.plans[0].expected.stops_mean = push_stops;
            snap.plans.insert(if gain_s > 0.0 { 0 } else { 1 }, save);
            edit(lap, &mut snap);
            let t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
            for e in tracker.tick(&t) {
                match e {
                    FuelSaveEvent::AutoInitiate { .. } => calls.push((lap, "start")),
                    FuelSaveEvent::TargetBanked { .. } => calls.push((lap, "banked")),
                    FuelSaveEvent::Aborted { .. } => {
                        calls.push((lap, "aborted"));
                        // The controller ends the acceptance.
                        orders.accept_save_plan = false;
                    }
                    _ => {}
                }
            }
        }
        calls
    }

    #[test]
    fn a_small_save_that_works_gradually_is_banked() {
        let push = [1.08, 1.08, 1.07, 1.06, 1.048, 1.042, 1.03, 1.02];
        let snaps: Vec<_> = (5..).zip(push).map(|(lap, p)| (lap, 512, 1.0, p)).collect();
        assert_eq!(run_accepted_save(&snaps), [(5, "start"), (12, "banked")]);
    }

    #[test]
    fn a_small_forecast_shift_does_not_flip_how_a_small_save_ends() {
        // Rain risk clears for both, then the save fails.
        let clears = [
            (5, 512, 1.12, 1.27),
            (6, 512, 1.0, 1.15),
            (7, 512, 1.15, 1.15),
            (8, 512, 1.15, 1.15),
        ];
        assert_eq!(run_accepted_save(&clears), [(5, "start"), (8, "aborted")]);
        // Rain risk grows for both, then the save works.
        let grows = [
            (5, 512, 1.0, 1.15),
            (6, 512, 1.12, 1.27),
            (7, 512, 1.12, 1.12),
            (8, 512, 1.12, 1.12),
        ];
        assert_eq!(run_accepted_save(&grows), [(5, "start"), (8, "banked")]);
    }

    #[test]
    fn a_new_roots_first_few_races_neither_end_nor_restart_a_save() {
        // Each root first publishes 64 noisy races, then settles.
        let running = [
            (5, 512, 1.0, 1.10),
            (6, 64, 1.0, 1.03),
            (6, 512, 1.0, 1.10),
            (7, 64, 1.0, 1.03),
            (7, 512, 1.0, 1.10),
        ];
        assert_eq!(run_accepted_save(&running), [(5, "start")]);
        // Whether it banked or failed, the noise doesn't start it again...
        for (save, push, end) in [(1.0, 1.02, "banked"), (1.10, 1.12, "aborted")] {
            let mut snaps = vec![
                (5, 512, 1.0, 1.10),
                (6, 512, save, push),
                (7, 512, save, push),
                (8, 64, save, save + 0.10),
                (8, 512, save, push),
            ];
            assert_eq!(run_accepted_save(&snaps), [(5, "start"), (7, end)]);
            // ...but a settled root does, unless Bono called it off.
            snaps.push((9, 512, save, save + 0.20));
            let mut calls = vec![(5, "start"), (7, end)];
            if end == "banked" {
                calls.push((9, "start"));
            }
            assert_eq!(run_accepted_save(&snaps), calls);
        }
    }

    #[test]
    fn a_root_replaced_early_does_not_change_how_a_save_ends() {
        // Lap 6's root is replaced after 64 races, e.g. as a rival pits.
        let end = |save: f64, push: f64| {
            run_accepted_save(&[
                (5, 512, 1.0, 1.4),
                (6, 64, save, push),
                (7, 64, save, push),
                (7, 512, save, push),
                (8, 512, save, push),
            ])
        };
        assert_eq!(end(1.0, 1.0), [(5, "start"), (8, "banked")]);
        assert_eq!(end(1.4, 1.4), [(5, "start"), (8, "aborted")]);
        // The gap closes only as lap 6's root refines, after it was judged at 256 races.
        let refined = [
            (5, 512, 1.0, 1.4),
            (6, 256, 1.0, 1.06),
            (6, 512, 1.0, 1.0),
            (7, 64, 1.0, 1.0),
            (7, 256, 1.0, 1.0),
            (8, 256, 1.0, 1.0),
        ];
        assert_eq!(run_accepted_save(&refined), [(5, "start"), (8, "banked")]);
        // Noise on two short roots doesn't end a save that still works.
        let running = [
            (5, 512, 1.0, 1.10),
            (6, 64, 1.0, 1.0),
            (7, 64, 1.0, 1.0),
            (7, 512, 1.0, 1.10),
        ];
        assert_eq!(run_accepted_save(&running), [(5, "start")]);
    }

    #[test]
    fn a_box_now_that_leads_for_a_while_does_not_end_or_restart_a_save() {
        let box_now = || {
            let keep = super::super::PitServiceChoice::keep(super::super::FuelTarget::ToFlag);
            plan_summary(Move::BoxNow(keep), 0.0, 0.5, 1, None)
        };
        for races in [64, 512] {
            // Boxing leads as a root opens (64) or for a whole root (512), but the pilot stays out.
            let box_leads = |lap, snap: &mut StrategySnapshot| {
                if (6..8).contains(&lap) && snap.races_simulated == races {
                    snap.plans.insert(0, box_now());
                }
            };
            let running = [
                (5, 512, 1.0, 1.4),
                (6, 64, 1.0, 1.4),
                (6, 512, 1.0, 1.4),
                (7, 64, 1.0, 1.4),
                (7, 512, 1.0, 1.4),
                (8, 512, 1.0, 1.4),
            ];
            assert_eq!(
                run_accepted_save_with(&running, box_leads),
                [(5, "start")],
                "{races}"
            );
            // A save that worked is still called banked once staying out leads again.
            let works = [
                (5, 512, 1.0, 1.4),
                (6, 64, 1.0, 1.0),
                (7, 64, 1.0, 1.0),
                (8, 512, 1.0, 1.0),
                (9, 512, 1.0, 1.0),
            ];
            assert_eq!(
                run_accepted_save_with(&works, box_leads),
                [(5, "start"), (9, "banked")],
                "{races}"
            );
        }
    }

    #[test]
    fn a_conditional_box_that_leads_does_not_abort_a_save_bono_started() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let service = || super::super::PitServiceChoice::keep(super::super::FuelTarget::ToFlag);
        let opposite = Move::BoxOpposite {
            target_vehicle_id: 7,
            service: service(),
        };
        let mirror = Move::Mirror {
            target_vehicle_id: 7,
            service: service(),
        };
        for (leader, aborts) in [(opposite, false), (mirror, false), (Move::StayOut, true)] {
            let mut tracker = FuelSaveTracker::new();
            let mut aborted = false;
            for lap in 5..10 {
                let mut snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
                snap.plans[0].expected.stops_mean = 2.0;
                let save = snap.advisory_save.as_mut().unwrap();
                save.r#move = Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 4.0),
                };
                save.expected.stops_mean = 1.0;
                if lap > 5 {
                    // Adopted, so the save is an ordinary plan; `leader` ranks above it from lap 7.
                    let save = snap.advisory_save.take().unwrap();
                    snap.plans.insert(0, save);
                    if lap > 6 {
                        let mut first = plan_summary(leader.clone(), 0.0, 12.0, 1, None);
                        first.expected.stops_mean = 2.0;
                        snap.plans.insert(0, first);
                    }
                }
                let t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
                let ev = tracker.tick(&t);
                if lap == 5 {
                    assert!(
                        ev.iter()
                            .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
                        "{ev:?}"
                    );
                }
                aborted |= ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. }));
            }
            assert_eq!(aborted, aborts, "{leader:?}");
        }
    }

    #[test]
    fn a_save_that_works_only_as_a_root_refines_is_not_aborted() {
        let snaps = [
            (5, 512, 1.0, 1.4),
            (6, 256, 1.0, 1.06),
            (6, 512, 1.0, 1.0),
            (7, 256, 1.0, 1.0),
            (8, 512, 1.0, 1.0),
            (9, 512, 1.0, 1.0),
        ];
        // Lap 7's root opens a little over the run-dry cap, so it can't count as banked.
        let calls = run_accepted_save_with(&snaps, |lap, snap| {
            if lap == 7 {
                snap.plans[0].expected.p_dry = 0.02;
            }
        });
        assert_eq!(calls, [(5, "start"), (9, "banked")]);
    }

    #[test]
    fn a_new_roots_first_few_races_do_not_offer_a_save_or_argue_for_one() {
        let profile = test_profile();
        let auto = DriverStrategyOrders::default();
        let mut push = DriverStrategyOrders::default();
        push.stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::Push.into());
        for orders in [&auto, &push] {
            let mut tracker = FuelSaveTracker::new();
            for lap in 5..10 {
                // The save gains 1 s, but each root's first races make it look like 9 s.
                for (races, gain_s) in [(64, 9.0), (512, 1.0)] {
                    let at_s = f64::from(lap) * 100.0;
                    let mut snap = snap_advisory(at_s, 1, 4.0, gain_s, 2, 0.0, 0.0);
                    snap.races_simulated = races;
                    let mode = AutoFuelSaving::Auto;
                    let ev = tracker.tick(&make_tick(lap, 0, mode, Some(&snap), orders, &profile));
                    assert!(ev.is_empty(), "lap {lap}, {races} races: {ev:?}");
                }
            }
        }
    }

    #[test]
    fn a_new_roots_first_few_races_do_not_bank_a_splash_save() {
        let profile = test_profile();
        let orders = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        // The fuel reaches the flag unless the race runs a lap longer, as it does in 10% of
        // races, or `settled` of them from lap 8. Each root first publishes 64 lucky races.
        let run = |settled: f64| {
            let mut tracker = FuelSaveTracker::new();
            let mut calls = Vec::new();
            for lap in 5..12 {
                let share = if lap < 8 { 0.10 } else { settled };
                for (races, share) in [(64, if lap == 5 { share } else { 0.03 }), (512, share)] {
                    let gain_s = 60.0 * share;
                    let at_s = f64::from(lap) * 100.0;
                    let mut snap = snap_advisory(at_s, 1, 4.0, gain_s, 2, 0.0, 0.0);
                    snap.races_simulated = races;
                    let mut save = snap.advisory_save.take().unwrap();
                    save.lead_over_stay_out = save.lead_over_next;
                    let push = &mut snap.plans[0];
                    push.expected.stops_mean = share;
                    push.follows = Some(StopForecast {
                        share,
                        lap_p10: 29,
                        lap_median: 30,
                        lap_p90: 31,
                        compound: Compound::from_name("Medium"),
                        compound_share: 1.0,
                        tyre_action: StopTyreAction::Keep,
                    });
                    snap.plans.insert(0, save);
                    let mode = AutoFuelSaving::Auto;
                    let mut t = make_tick(lap, 0, mode, Some(&snap), &orders, &profile);
                    t.push_margin_laps_to_target = Some(1.0);
                    for e in tracker.tick(&t) {
                        match e {
                            FuelSaveEvent::AutoInitiate { .. } => calls.push((lap, "start")),
                            FuelSaveEvent::TargetBanked { .. } => calls.push((lap, "banked")),
                            FuelSaveEvent::Aborted { .. } => calls.push((lap, "aborted")),
                            _ => {}
                        }
                    }
                }
            }
            calls
        };
        assert_eq!(run(0.10), [(5, "start")]);
        assert_eq!(run(0.02), [(5, "start"), (9, "banked")]);
    }

    #[test]
    fn cancelling_the_plan_together_with_push_stays_quiet_for_the_stint() {
        let profile = test_profile();
        let mode = AutoFuelSaving::Auto;
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let cleared = DriverStrategyOrders::default();
        let mut push = DriverStrategyOrders::default();
        push.stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::Push.into());

        // Accepted before any save was available, then "cancel it, I'm pushing this stint".
        let mut tracker = FuelSaveTracker::new();
        let mut none = snap_advisory(400.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
        none.advisory_save = None;
        let _ = tracker.tick(&make_tick(5, 0, mode, Some(&none), &accepted, &profile));
        // A save shows up, and the Push order is later cleared: neither reopens it.
        for (lap, orders) in [(6, &push), (7, &push), (8, &cleared), (9, &cleared)] {
            let snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
            let ev = tracker.tick(&make_tick(lap, 0, mode, Some(&snap), orders, &profile));
            assert!(ev.is_empty(), "lap {lap}: {ev:?}");
        }

        // Accepting again still works.
        let mut snap = snap_active(1000.0, 1, 4.0, 0.0, None);
        snap.plans[1].expected.stops_mean = 1.0;
        let ev = tracker.tick(&make_tick(10, 0, mode, Some(&snap), &accepted, &profile));
        assert!(
            ev.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn push_after_bono_offered_a_save_does_not_reopen_it() {
        let profile = test_profile();
        let auto = DriverStrategyOrders::default();
        let mut push = DriverStrategyOrders::default();
        push.stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::Push.into());

        // Bono starts (Auto) or proposes (Propose) a save, then the pilot orders Push. The search
        // keeps publishing the save, but Bono already made the case for it.
        for mode in [AutoFuelSaving::Auto, AutoFuelSaving::Propose] {
            let mut tracker = FuelSaveTracker::new();
            let snap = snap_advisory(400.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
            let ev = tracker.tick(&make_tick(5, 0, mode, Some(&snap), &auto, &profile));
            assert!(
                ev.iter().any(|e| matches!(
                    e,
                    FuelSaveEvent::AutoInitiate { .. } | FuelSaveEvent::Proposed { .. }
                )),
                "{ev:?}"
            );
            for lap in 6..9 {
                let snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
                let ev = tracker.tick(&make_tick(lap, 0, mode, Some(&snap), &push, &profile));
                assert!(
                    !ev.iter()
                        .any(|e| matches!(e, FuelSaveEvent::OrderConflict { .. })),
                    "{mode:?} lap {lap}: {ev:?}"
                );
            }
        }

        // An offer that never played doesn't count: the pilot hasn't heard the case for saving.
        let mut tracker = FuelSaveTracker::new();
        let snap = snap_advisory(400.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
        let mode = AutoFuelSaving::Propose;
        let _ = tracker.tick(&make_tick(5, 0, mode, Some(&snap), &auto, &profile));
        tracker.rearm_dropped(FuelSaveDropKind::Proposed);
        let ev = tracker.tick(&make_tick(6, 0, mode, Some(&snap), &push, &profile));
        assert!(
            ev.iter()
                .any(|e| matches!(e, FuelSaveEvent::OrderConflict { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn revoking_accept_save_plan_while_idle_blocks_later_auto_initiate() {
        let profile = test_profile();
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let cancelled = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Accepted while no save is available: the tracker stays Idle.
        let mut none = snap_advisory(400.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
        none.advisory_save = None;
        let _ = tracker.tick(&make_tick(
            4,
            0,
            AutoFuelSaving::Auto,
            Some(&none),
            &accepted,
            &profile,
        ));
        assert_eq!(tracker.state(), FuelSaveState::Idle);

        // The pilot cancels. Nothing was adopted, so there is no adoption to undo.
        let mut none2 = none.clone();
        none2.at_s = 500.0;
        let ev = tracker.tick(&make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&none2),
            &cancelled,
            &profile,
        ));
        assert!(ev.is_empty(), "{ev:?}");
        assert_eq!(tracker.state(), FuelSaveState::BackedOff);

        // A save clearing every Auto gate later in the stint must not start on its own.
        let strong = snap_advisory(600.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
        let ev = tracker.tick(&make_tick(
            6,
            0,
            AutoFuelSaving::Auto,
            Some(&strong),
            &cancelled,
            &profile,
        ));
        assert!(ev.is_empty(), "{ev:?}");
        assert_eq!(tracker.state(), FuelSaveState::BackedOff);
    }

    #[test]
    fn aborted_auto_save_does_not_restart_in_same_stint_but_explicit_accept_and_next_stint_work() {
        let profile = test_profile();
        let auto_orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Lap 5: Bono auto-initiates a CutStopAcrossRace save.
        let mut s5 = snap_advisory(500.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
        s5.plans[0].expected.stops_mean = 2.0;
        if let Some(adv) = s5.advisory_save.as_mut() {
            adv.r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.0),
            };
            adv.expected.stops_mean = 1.0;
        }
        let ev5 = tracker.tick(&make_tick(
            5,
            0,
            AutoFuelSaving::Auto,
            Some(&s5),
            &auto_orders,
            &profile,
        ));
        assert!(
            ev5.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "expected AutoInitiate on L5, got {ev5:?}"
        );

        // Laps 6-7: adopted, StayOut retakes plans[0] for two roots -> Aborted.
        for lap in [6u32, 7] {
            let mut s = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
            s.plans[0].expected.stops_mean = 1.7;
            let mut save = s.advisory_save.take().unwrap();
            save.r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.0),
            };
            save.expected.stops_mean = 1.0;
            s.plans.push(save);
            let ev = tracker.tick(&make_tick(
                lap,
                0,
                AutoFuelSaving::Auto,
                Some(&s),
                &auto_orders,
                &profile,
            ));
            if lap == 7 {
                assert!(
                    ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                    "expected Aborted on L7, got {ev:?}"
                );
            }
        }

        // Lap 8-9: strong advisory returns in the same stint -> must NOT auto-initiate or propose.
        for lap in [8u32, 9] {
            let mut s = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
            s.plans[0].expected.stops_mean = 2.0;
            if let Some(adv) = s.advisory_save.as_mut() {
                adv.r#move = Move::StayOutSave {
                    goal: SaveGoal::CutStopAcrossRace,
                    plan: StintFuelPlan::single_stint(1, 4.0),
                };
                adv.expected.stops_mean = 1.0;
            }
            let ev = tracker.tick(&make_tick(
                lap,
                0,
                AutoFuelSaving::Auto,
                Some(&s),
                &auto_orders,
                &profile,
            ));
            assert!(
                ev.is_empty(),
                "L{lap}: must not auto-restart or re-propose after abort in same stint, got {ev:?}"
            );
        }

        // The opening race plan mustn't suggest a save Bono won't start.
        assert!(tracker.stays_quiet_in(1, false));

        // Next stint resets the abort latch so Auto initiation works again.
        let mut next_stint_tracker = tracker.clone();
        let mut s20 = snap_advisory(2000.0, 2, 4.0, 12.0, 2, 0.0, 0.0);
        s20.plans[0].expected.stops_mean = 2.0;
        if let Some(adv) = s20.advisory_save.as_mut() {
            adv.r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(2, 4.0),
            };
            adv.expected.stops_mean = 1.0;
        }
        let ev20 = next_stint_tracker.tick(&make_tick(
            20,
            1,
            AutoFuelSaving::Auto,
            Some(&s20),
            &auto_orders,
            &profile,
        ));
        assert!(
            ev20.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "next stint should allow Auto initiation again, got {ev20:?}"
        );

        // Explicit driver accept in the same stint still starts the save.
        let mut s10 = snap_advisory(1000.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
        s10.plans[0].expected.stops_mean = 2.0;
        let mut save10 = s10.advisory_save.take().unwrap();
        save10.r#move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan::single_stint(1, 4.0),
        };
        save10.expected.stops_mean = 1.0;
        s10.plans.insert(0, save10);
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let ev10 = tracker.tick(&make_tick(
            10,
            0,
            AutoFuelSaving::Auto,
            Some(&s10),
            &accepted,
            &profile,
        ));
        assert!(
            ev10.iter()
                .any(|e| matches!(e, FuelSaveEvent::AutoInitiate { .. })),
            "explicit driver accept should still start saving after an Auto abort, got {ev10:?}"
        );
    }

    #[test]
    fn an_accepted_save_that_aborts_restarts_only_when_accepted_again() {
        // The save's run-dry share goes over the cap on laps 6 and 7, then drops back under it.
        let snaps: Vec<_> = (5..11).map(|lap| (lap, 512, 1.0, 2.0)).collect();
        let calls = run_accepted_save_with(&snaps, |lap, snap| {
            if (6..8).contains(&lap) {
                snap.plans[0].expected.p_dry = 0.02;
                snap.plans.swap(0, 1);
            }
        });
        assert_eq!(calls, [(5, "start"), (7, "aborted")]);

        let profile = test_profile();
        let accepted = DriverStrategyOrders {
            accept_save_plan: true,
            ..DriverStrategyOrders::default()
        };
        let cleared = DriverStrategyOrders::default();
        let with_target = |target: StintFuelTarget| {
            let mut orders = DriverStrategyOrders::default();
            orders.stint_fuel.insert(1, target.into());
            orders
        };
        let push = with_target(StintFuelTarget::Push);
        let weak_save = with_target(StintFuelTarget::SavePct(2.0));
        // What the pilot says after the abort, before accepting a save again on lap 10.
        for (next, dropped) in [
            (&cleared, false),
            (&cleared, true),
            (&accepted, true),
            (&push, false),
            (&weak_save, false),
        ] {
            let mut tracker = FuelSaveTracker::new();
            let mut calls = Vec::new();
            for lap in 5..11 {
                let mut snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 60.0, 2, 0.0, 0.0);
                snap.plans[0].expected.stops_mean = 2.0;
                let mut save = snap.advisory_save.take().unwrap();
                save.expected.stops_mean = 1.0;
                let orders = match lap {
                    5..8 | 10 => &accepted,
                    _ => next,
                };
                if orders.accept_save_plan {
                    // It loses to pushing on laps 6 and 7.
                    snap.plans.insert(usize::from((6..8).contains(&lap)), save);
                    if (6..8).contains(&lap) {
                        snap.plans[1].expected.p_dry = 0.02;
                    }
                } else {
                    let mut order = snap.plans[0].clone();
                    order.r#move = Move::StayOutSave {
                        goal: SaveGoal::DriverOrder,
                        plan: StintFuelPlan::single_stint(1, 2.0),
                    };
                    snap.plans.push(order);
                    snap.advisory_save = Some(save);
                }
                let t = make_tick(lap, 0, AutoFuelSaving::Auto, Some(&snap), orders, &profile);
                for e in tracker.tick(&t) {
                    match e {
                        FuelSaveEvent::AutoInitiate { .. } => calls.push((lap, "start")),
                        FuelSaveEvent::Aborted { .. } => calls.push((lap, "aborted")),
                        FuelSaveEvent::WeakSaveOrder { .. } => calls.push((lap, "weak")),
                        _ => {}
                    }
                }
                if lap == 7 && dropped {
                    tracker.rearm_dropped(FuelSaveDropKind::Aborted);
                }
            }
            let mut expected = vec![(5, "start"), (7, "aborted")];
            if next.accept_save_plan {
                // Accepted again before the dropped call replays.
                expected.push((8, "start"));
            } else {
                if dropped {
                    expected.push((8, "aborted"));
                }
                expected.push((10, "start"));
            }
            assert_eq!(calls, expected, "{next:?}");
        }
    }

    #[test]
    fn conditional_box_leading_aborts_failed_save_and_updates_live_save_pct() {
        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let opposite = Move::BoxOpposite {
            target_vehicle_id: 7,
            service: super::super::PitServiceChoice::keep(super::super::FuelTarget::ToFlag),
        };

        // Case A: BoxOpposite leads plans[0], and StayOut beats StayOutSave (save lost/failed).
        // Tracker must abort after 2 roots instead of coaching a dead save indefinitely.
        let mut tracker = FuelSaveTracker::new();
        let mut aborted = false;
        for lap in 5..9 {
            let mut snap = snap_advisory(f64::from(lap) * 100.0, 1, 4.0, 12.0, 2, 0.0, 0.0);
            snap.plans[0].expected.stops_mean = 2.0;
            let save = snap.advisory_save.as_mut().unwrap();
            save.r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 4.0),
            };
            save.expected.stops_mean = 1.0;
            if lap > 5 {
                let save = snap.advisory_save.take().unwrap();
                if lap == 6 {
                    snap.plans.insert(0, save);
                } else {
                    // StayOut is now ahead of StayOutSave, while BoxOpposite leads plans[0].
                    snap.plans.push(save);
                    let mut cond = plan_summary(opposite.clone(), 0.0, 12.0, 1, None);
                    cond.expected.stops_mean = 2.0;
                    snap.plans.insert(0, cond);
                }
            }
            let ev = tracker.tick(&make_tick(
                lap,
                0,
                AutoFuelSaving::Auto,
                Some(&snap),
                &orders,
                &profile,
            ));
            aborted |= ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. }));
        }
        assert!(
            aborted,
            "failed save behind StayOut must abort even while BoxOpposite leads plans[0]"
        );

        // Case B: BoxOpposite leads plans[0], while StayOutSave(6.0%) still beats StayOut.
        // Coached percentage must update from 4.0% to 6.0% instead of freezing.
        let mut tracker = FuelSaveTracker::new();
        for lap in 5..8 {
            let pct = if lap >= 7 { 6.0 } else { 4.0 };
            let mut snap = snap_advisory(f64::from(lap) * 100.0, 1, pct, 12.0, 2, 0.0, 0.0);
            snap.plans[0].expected.stops_mean = 2.0;
            let save = snap.advisory_save.as_mut().unwrap();
            save.r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, pct),
            };
            save.expected.stops_mean = 1.0;
            if lap > 5 {
                let save = snap.advisory_save.take().unwrap();
                snap.plans.insert(0, save);
                if lap >= 7 {
                    let mut cond = plan_summary(opposite.clone(), 0.0, 12.0, 1, None);
                    cond.expected.stops_mean = 2.0;
                    snap.plans.insert(0, cond);
                }
            }
            let ev = tracker.tick(&make_tick(
                lap,
                0,
                AutoFuelSaving::Auto,
                Some(&snap),
                &orders,
                &profile,
            ));
            assert!(
                !ev.iter().any(|e| matches!(e, FuelSaveEvent::Aborted { .. })),
                "L{lap}: live winning save must not abort under BoxOpposite, got {ev:?}"
            );
        }
        assert_eq!(
            tracker.active_save_pct,
            Some(6.0),
            "coached save percentage must stay live while BoxOpposite leads"
        );
    }

    #[test]
    fn driver_order_save_then_push_coaches_save_without_over_lift_nag_and_announces_push_on_until_lap() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(20)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        // Non-final stint (follows: Some(lap 25))
        let make_snap = |at_s: f64| StrategySnapshot {
            at_s,
            root_lap: 15,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: StintFuelPlan::single_stint(1, 8.0),
                },
                0.0,
                0.0,
                2,
                Some(StopForecast {
                    share: 1.0,
                    lap_p10: 25,
                    lap_median: 25,
                    lap_p90: 25,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::FullSet,
                }),
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };

        let mut tracker = FuelSaveTracker::new();
        for lap in 15..20 {
            let s = make_snap(f64::from(lap) * 100.0);
            let mut t = make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile);
            t.stint_start_lap = 1;
            t.push_margin_laps_to_target = Some(1.0);
            if lap > 15 {
                // Lifting 8.0% cleanly against ordered 8.0% -> never OverSavingEaseOff or TargetBanked
                t.last_lap = Some(LapFeedback {
                    lap: lap - 1,
                    clean_green: true,
                    actual_burn: Some(profile.lap_burn * 0.92),
                    obs: LapSavingObs {
                        observed_coast_save_pct: Some(8.0),
                        observed_short_shift: false,
                    },
                });
            }
            let ev = tracker.tick(&t);
            assert!(
                !ev.iter().any(|e| matches!(
                    e,
                    FuelSaveEvent::OverSavingEaseOff { .. } | FuelSaveEvent::TargetBanked { .. }
                )),
                "L{lap}: non-final save-then-push must not nag OverSavingEaseOff or TargetBanked early: {ev:?}"
            );
        }

        // Lap 20: crosses UntilRaceLap(20) -> emits PhaseTransition { lap: 20, next_cue: None }
        let s20 = make_snap(2000.0);
        let mut t20 = make_tick(20, 0, AutoFuelSaving::Propose, Some(&s20), &orders, &profile);
        t20.stint_start_lap = 1;
        let ev20 = tracker.tick(&t20);
        assert!(
            ev20.iter().any(|e| matches!(
                e,
                FuelSaveEvent::PhaseTransition {
                    lap: 20,
                    next_cue: None
                }
            )),
            "L20 must emit PhaseTransition(push), got {ev20:?}"
        );

        // Lap 21+: stays silent while pushing
        let s21 = make_snap(2100.0);
        let mut t21 = make_tick(21, 0, AutoFuelSaving::Propose, Some(&s21), &orders, &profile);
        t21.stint_start_lap = 1;
        let ev21 = tracker.tick(&t21);
        assert!(
            !ev21.iter().any(|e| matches!(e, FuelSaveEvent::PhaseTransition { .. })),
            "L21 must stay silent after transition, got {ev21:?}"
        );
    }

    #[test]
    fn driver_order_step_down_resets_streaks_and_ignores_late_prior_phase_feedback() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(15)),
                },
                FuelPhase {
                    target: StintFuelTarget::SavePct(4.0),
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let mut tracker = FuelSaveTracker::new();
        let mut t14 = make_tick(14, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t14.stint_start_lap = 1;
        let _ = tracker.tick(&t14);

        // Lap 15 tick A: crosses boundary before Lap 14 verdict settles
        let mut t15a = make_tick(15, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t15a.stint_start_lap = 1;
        t15a.last_completed_lap = Some(14);
        let ev15a = tracker.tick(&t15a);
        assert!(
            ev15a.iter().any(|e| matches!(
                e,
                FuelSaveEvent::PhaseTransition {
                    lap: 15,
                    next_cue: Some(cue)
                } if (cue.save_pct - 4.0).abs() < 1e-6
            )),
            "L15 must emit PhaseTransition(4.0%), got {ev15a:?}"
        );

        // Lap 15 tick B: Lap 14's 8.0% saving telemetry arrives asynchronously -> must NOT be
        // scored against the 4.0% phase (no false OverSavingEaseOff or streak increment!)
        let mut t15b = make_tick(15, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t15b.stint_start_lap = 1;
        t15b.last_lap = Some(LapFeedback {
            lap: 14,
            clean_green: true,
            actual_burn: Some(profile.lap_burn * 0.92),
            obs: LapSavingObs {
                observed_coast_save_pct: Some(8.0),
                observed_short_shift: false,
            },
        });
        let ev15b = tracker.tick(&t15b);
        assert!(
            !ev15b
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::OverSavingEaseOff { .. })),
            "late Lap 14 feedback must not trigger OverSavingEaseOff on Lap 15: {ev15b:?}"
        );
        assert_eq!(
            tracker.over_lift_streak, 0,
            "late Lap 14 feedback must not increment over_lift_streak"
        );
    }

    #[test]
    fn driver_order_opening_push_phase_suppresses_order_conflict_and_starts_save_on_boundary() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: Some(PhaseBound::UntilRaceLap(8)),
                },
                FuelPhase {
                    target: StintFuelTarget::SavePct(6.0),
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let mut tracker = FuelSaveTracker::new();
        for lap in 5..8 {
            let snap = snap_advisory(f64::from(lap) * 100.0, 1, 5.0, 12.0, 3, 0.0, 0.0);
            let mut t = make_tick(lap, 0, AutoFuelSaving::Propose, Some(&snap), &orders, &profile);
            t.stint_start_lap = 1;
            let ev = tracker.tick(&t);
            assert!(
                !ev.iter().any(|e| matches!(
                    e,
                    FuelSaveEvent::OrderConflict { .. } | FuelSaveEvent::SilentIgnoreNudge { .. }
                )),
                "L{lap}: opening Push phase must not emit OrderConflict or SilentIgnoreNudge: {ev:?}"
            );
        }

        // Lap 8: switches to SavePct(6.0)
        let mut t8 = make_tick(8, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t8.stint_start_lap = 1;
        let ev8 = tracker.tick(&t8);
        assert!(
            ev8.iter().any(|e| matches!(
                e,
                FuelSaveEvent::PhaseTransition {
                    lap: 8,
                    next_cue: Some(cue)
                } if (cue.save_pct - 6.0).abs() < 1e-6
            )),
            "L8 must emit PhaseTransition(6.0%), got {ev8:?}"
        );
        assert_eq!(tracker.state(), FuelSaveState::ActiveDriverOrder);
    }

    #[test]
    fn driver_order_save_then_push_banks_early_on_final_stint_or_exact_lap() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(20)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        // Final stint (`follows: None`)
        let make_final_snap = |at_s: f64| StrategySnapshot {
            at_s,
            root_lap: 17,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::StayOutSave {
                    goal: SaveGoal::DriverOrder,
                    plan: StintFuelPlan::single_stint(1, 8.0),
                },
                0.0,
                0.0,
                2,
                None,
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };

        let mut tracker = FuelSaveTracker::new();
        // L16-L17: FCY banks fuel early (2 distinct snaps with margin >= 0.30)
        let mut banked = false;
        for (lap, at_s) in [(16, 1600.0), (17, 1700.0)] {
            let s = make_final_snap(at_s);
            let mut t = make_tick(lap, 0, AutoFuelSaving::Propose, Some(&s), &orders, &profile);
            t.stint_start_lap = 1;
            t.push_margin_laps_to_target = Some(0.45);
            let ev = tracker.tick(&t);
            banked |= ev
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::TargetBanked { .. }));
        }
        assert!(banked, "final-stint save-then-push must bank early on L17");

        // L20: reaches UntilRaceLap(20) after already banking early -> suppress duplicate PhaseTransition!
        let s20 = make_final_snap(2000.0);
        let mut t20 = make_tick(20, 0, AutoFuelSaving::Propose, Some(&s20), &orders, &profile);
        t20.stint_start_lap = 1;
        t20.push_margin_laps_to_target = Some(0.50);
        let ev20 = tracker.tick(&t20);
        assert!(
            !ev20
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { .. })),
            "L20 must suppress duplicate PhaseTransition after early TargetBanked: {ev20:?}"
        );
    }

    #[test]
    fn active_auto_push_then_save_stateless_transitions_when_traffic_clears_early() {
        use super::super::{SavePhase, StintSaveSchedule, orders::PhaseBound};

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let push_then_save_plan = StintFuelPlan {
            by_stint: std::collections::BTreeMap::from([(
                1,
                StintSaveSchedule::phases(vec![
                    SavePhase {
                        save_pct: 0.0,
                        bound: Some(PhaseBound::UntilRaceLap(9)),
                    },
                    SavePhase {
                        save_pct: 5.5,
                        bound: None,
                    },
                ]),
            )]),
            stop_saving_when_banked: true,
        };
        let mut snap5 = snap_advisory(500.0, 1, 5.5, 12.0, 2, 0.0, 0.0);
        snap5.plans[0].expected.stops_mean = 2.0;
        snap5.advisory_save.as_mut().unwrap().r#move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: push_then_save_plan.clone(),
        };
        snap5.advisory_save.as_mut().unwrap().expected.stops_mean = 1.0;

        let mut tracker = FuelSaveTracker::new();
        let mut t5 = make_tick(5, 0, AutoFuelSaving::Auto, Some(&snap5), &orders, &profile);
        t5.stint_start_lap = 1;
        let ev5 = tracker.tick(&t5);
        assert!(
            ev5.iter().any(|e| matches!(
                e,
                FuelSaveEvent::AutoInitiate { cue }
                    if cue.phase_hint == Some(PhaseCueHint::PushForNow)
                        && (cue.save_pct - 5.5).abs() < 1e-6
            )),
            "AutoInitiate must carry PhaseCueHint::PushForNow and upcoming 5.5%, got {ev5:?}"
        );

        // Lap 6: still in opening push (plan.save_pct_at(1, 6, 6) == 0.0) -> stay quiet!
        let mut snap6 = snap5.clone();
        snap6.at_s = 600.0;
        let adv6 = snap6.advisory_save.take().unwrap();
        snap6.plans.insert(0, adv6);
        let mut t6 = make_tick(6, 0, AutoFuelSaving::Auto, Some(&snap6), &orders, &profile);
        t6.stint_start_lap = 1;
        let ev6 = tracker.tick(&t6);
        assert!(
            ev6.is_empty(),
            "L6 opening push must stay quiet, got {ev6:?}"
        );

        // Lap 7: traffic cleared early -> steady 5.0% wins #1 across 2 distinct snapshots ->
        // transitions to Saving and emits PhaseTransition(5.0%)!
        let mut snap7a = snap6.clone();
        snap7a.at_s = 700.0;
        snap7a.plans[0].r#move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan::single_stint(1, 5.0),
        };
        let mut t7a = make_tick(7, 0, AutoFuelSaving::Auto, Some(&snap7a), &orders, &profile);
        t7a.stint_start_lap = 1;
        let ev7a = tracker.tick(&t7a);
        assert!(
            ev7a.is_empty(),
            "first snapshot of OpeningPush -> Saving must debounce, got {ev7a:?}"
        );

        let mut snap7b = snap7a;
        snap7b.at_s = 710.0;
        let mut t7b = make_tick(7, 0, AutoFuelSaving::Auto, Some(&snap7b), &orders, &profile);
        t7b.stint_start_lap = 1;
        let ev7b = tracker.tick(&t7b);
        assert!(
            ev7b.iter().any(|e| matches!(
                e,
                FuelSaveEvent::PhaseTransition {
                    lap: 7,
                    next_cue: Some(cue)
                } if (cue.save_pct - 5.0).abs() < 1e-6
            )),
            "second distinct snapshot must emit PhaseTransition(5.0%), got {ev7b:?}"
        );
    }

    #[test]
    fn phase_transition_rearms_when_dropped_and_discards_if_order_changes_or_box_now_leads() {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        orders.stint_fuel.insert(
            1,
            StintFuelSchedule::phases(vec![
                FuelPhase {
                    target: StintFuelTarget::SavePct(8.0),
                    bound: Some(PhaseBound::UntilRaceLap(20)),
                },
                FuelPhase {
                    target: StintFuelTarget::Push,
                    bound: None,
                },
            ])
            .unwrap(),
        );
        let mut tracker = FuelSaveTracker::new();
        let mut t19 = make_tick(19, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t19.stint_start_lap = 1;
        let _ = tracker.tick(&t19);

        let mut t20 = make_tick(20, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t20.stint_start_lap = 1;
        let ev20 = tracker.tick(&t20);
        assert!(
            ev20.iter()
                .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { lap: 20, next_cue: None }))
        );

        // 1. Re-arm on drop -> re-emits on next clean tick
        tracker.rearm_dropped(FuelSaveDropKind::PhaseTransition);
        let ev_re = tracker.tick(&t20);
        assert!(
            ev_re
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { lap: 20, next_cue: None })),
            "re-armed PhaseTransition must re-emit: {ev_re:?}"
        );

        // 2. Re-arm then change order -> discarded
        tracker.rearm_dropped(FuelSaveDropKind::PhaseTransition);
        let mut changed = orders.clone();
        changed
            .stint_fuel
            .insert(1, StintFuelTarget::SavePct(5.0).into());
        let mut t_changed = make_tick(20, 0, AutoFuelSaving::Propose, None, &changed, &profile);
        t_changed.stint_start_lap = 1;
        let ev_ch = tracker.tick(&t_changed);
        assert!(
            !ev_ch
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { .. })),
            "re-armed PhaseTransition must discard when driver order changes: {ev_ch:?}"
        );

        // 3. Re-arm then BoxNow leads -> discarded
        let mut tracker2 = FuelSaveTracker::new();
        let _ = tracker2.tick(&t19);
        let _ = tracker2.tick(&t20);
        tracker2.rearm_dropped(FuelSaveDropKind::PhaseTransition);
        let box_snap = StrategySnapshot {
            at_s: 2010.0,
            root_lap: 20,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![plan_summary(
                Move::BoxNow(super::super::PitServiceChoice::keep(
                    super::super::FuelTarget::Full,
                )),
                0.0,
                0.0,
                2,
                None,
            )],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut t_box = make_tick(20, 0, AutoFuelSaving::Propose, Some(&box_snap), &orders, &profile);
        t_box.stint_start_lap = 1;
        let ev_box = tracker2.tick(&t_box);
        assert!(
            !ev_box
                .iter()
                .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { .. })),
            "re-armed PhaseTransition must discard when BoxNow leads: {ev_box:?}"
        );
    }

    #[test]
    fn opening_push_does_not_flip_to_saving_when_live_save_is_absent() {
        use super::super::orders::PhaseBound;
        use super::super::{SavePhase, StintSaveSchedule};

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let push_then_save_plan = StintFuelPlan {
            by_stint: std::collections::BTreeMap::from([(
                1,
                StintSaveSchedule::phases(vec![
                    SavePhase {
                        save_pct: 0.0,
                        bound: Some(PhaseBound::UntilRaceLap(10)),
                    },
                    SavePhase {
                        save_pct: 5.5,
                        bound: None,
                    },
                ]),
            )]),
            stop_saving_when_banked: true,
        };
        let make_snap = |at_s: f64| {
            let mut snap = snap_advisory(at_s, 1, 5.5, 12.0, 2, 0.0, 0.0);
            snap.plans[0].expected.stops_mean = 2.0;
            snap.advisory_save.as_mut().unwrap().r#move = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: push_then_save_plan.clone(),
            };
            snap.advisory_save.as_mut().unwrap().expected.stops_mean = 1.0;
            snap
        };
        let mut tracker = FuelSaveTracker::new();
        let s1 = make_snap(500.0);
        let mut t1 = make_tick(5, 0, AutoFuelSaving::Auto, Some(&s1), &orders, &profile);
        t1.stint_start_lap = 1;
        let ev1 = tracker.tick(&t1);
        assert!(
            ev1.iter().any(|e| matches!(
                e,
                FuelSaveEvent::AutoInitiate { cue }
                    if cue.phase_hint == Some(PhaseCueHint::PushForNow)
            )),
            "must initiate PushForNow: {ev1:?}"
        );
        // Next two distinct snapshots before adoption lands (live_save is still None in `plans`):
        // must NOT fall back to active_save_pct (5.5%) and emit a spurious PhaseTransition!
        for at_s in [505.0, 510.0] {
            let s = make_snap(at_s);
            let mut t = make_tick(5, 0, AutoFuelSaving::Auto, Some(&s), &orders, &profile);
            t.stint_start_lap = 1;
            let ev = tracker.tick(&t);
            assert!(
                !ev.iter()
                    .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { .. })),
                "OpeningPush must not flip to Saving while live_save is None: {ev:?}"
            );
        }
    }

    #[test]
    fn expired_save_then_push_advisory_is_not_misclassified_as_push_for_now() {
        use super::super::orders::PhaseBound;
        use super::super::{SavePhase, StintSaveSchedule};

        let profile = test_profile();
        let orders = DriverStrategyOrders::default();
        let save_then_push = StintFuelPlan {
            by_stint: std::collections::BTreeMap::from([(
                1,
                StintSaveSchedule::phases(vec![
                    SavePhase {
                        save_pct: 5.5,
                        bound: Some(PhaseBound::UntilRaceLap(20)),
                    },
                    SavePhase {
                        save_pct: 0.0,
                        bound: None,
                    },
                ]),
            )]),
            stop_saving_when_banked: true,
        };
        let mut snap = snap_advisory(1900.0, 1, 5.5, 12.0, 2, 0.0, 0.0);
        snap.plans[0].expected.stops_mean = 2.0;
        snap.advisory_save.as_mut().unwrap().r#move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: save_then_push,
        };
        snap.advisory_save.as_mut().unwrap().expected.stops_mean = 1.0;

        // Tick has advanced to lap 20 (past until_lap = 20) before re-root publishes:
        // cur_pct == 0.0 and no upcoming saving phase -> must NOT emit PushForNow!
        let mut tracker = FuelSaveTracker::new();
        let mut t20 = make_tick(20, 0, AutoFuelSaving::Auto, Some(&snap), &orders, &profile);
        t20.stint_start_lap = 1;
        let ev = tracker.tick(&t20);
        assert!(
            ev.is_empty(),
            "expired save-then-push advisory must not initiate PushForNow: {ev:?}"
        );
    }

    #[test]
    fn mid_stint_activation_of_multi_phase_default_or_final_schedule_does_not_emit_spurious_transition()
    {
        use super::super::orders::{FuelPhase, PhaseBound, StintFuelSchedule};

        let profile = test_profile();
        let mut orders = DriverStrategyOrders::default();
        let mut tracker = FuelSaveTracker::new();

        // Tick 1 on lap 10 under Constant(Auto)
        let mut t10a = make_tick(10, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t10a.stint_start_lap = 1;
        let _ = tracker.tick(&t10a);

        // Now driver configures default_fuel = [SavePct(6) StintLaps(5), Push] mid-stint at lap 10
        // (already in phase_idx = 1 > 0, never ran phase 0): must NOT emit PhaseTransition!
        orders.default_fuel = StintFuelSchedule::phases(vec![
            FuelPhase {
                target: StintFuelTarget::SavePct(6.0),
                bound: Some(PhaseBound::StintLaps(5)),
            },
            FuelPhase {
                target: StintFuelTarget::Push,
                bound: None,
            },
        ])
        .unwrap();
        let mut t10b = make_tick(10, 0, AutoFuelSaving::Propose, None, &orders, &profile);
        t10b.stint_start_lap = 1;
        let ev = tracker.tick(&t10b);
        assert!(
            !ev.iter()
                .any(|e| matches!(e, FuelSaveEvent::PhaseTransition { .. })),
            "switching to a multi-phase schedule mid-stint must not emit spurious PhaseTransition: {ev:?}"
        );
    }
}
