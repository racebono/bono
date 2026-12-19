//! When the analyst wakes (`ENGINEER_V2_ANALYST.md`, "Wake Gate & Session Lifecycle"): in races
//! only, on the race's inflection points, never every lap.
//!
//! Urgent changes start a wake at once, superseding one in flight. Standard ones wait for the wake
//! in flight and the cooldown, and batch into one wake. One wake runs at a time. In the pit lane,
//! only urgent changes, our finished stop and the race's first brief wake.
//!
//! A pure state machine: the worker passes the race in, with the time, tick after tick.

use super::brief::{BriefCheckState, BriefSnapshot, CROSSOVER_WETNESS_STEP, InvalidateTag};
use crate::engineer::proactive::ProactiveThresholds;
use std::{mem, time::Duration};

/// The gate's thresholds
#[derive(Clone, Debug, PartialEq)]
pub struct WakeConfig {
    /// Least time between the starts of two wakes before a standard reason may start another, so
    /// clustered events batch into one wake. Our finished pit stop doesn't wait for it: it comes
    /// once a stop, and the brief must cover the new stint at once.
    pub standard_cooldown: Duration,
    /// The shorter cooldown of a brief invalidated by the weather while strategy is in play (see
    /// `GateInput::strategy_pressure`): a genuine wetness or rain step wakes at once, but rain
    /// flickering between two levels can't wake the analyst more often than this
    pub weather_cooldown: Duration,
    /// What counts as a surprising rival stop, shared with the proactive calls
    pub thresholds: ProactiveThresholds,
    /// Laps after a surprising rival stop woke the analyst in which only a nearby rival's wakes it
    /// again at the same wetness step, so a wave of stops doesn't wake it over and over
    pub rival_surprise_cooldown_laps: u32,
    /// How much the most damaged mechanical part (0-1) must worsen to wake the analyst. In LMU
    /// recordings it moves only at impacts, a hard one adding 5–15%
    pub damage_delta_threshold: f64,
    /// How many laps before the projected stop to wake the analyst, once a stint
    pub pit_approach_laps: u32,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            standard_cooldown: Duration::from_secs(180),
            weather_cooldown: Duration::from_secs(15),
            thresholds: ProactiveThresholds::default(),
            rival_surprise_cooldown_laps: 3,
            damage_delta_threshold: 0.05,
            pit_approach_laps: 3,
        }
    }
}

/// Why the analyst wakes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Read by name (`as_str`) from the benchmark's cases (`bench.rs`)
#[cfg_attr(test, derive(serde::Deserialize), serde(rename_all = "snake_case"))]
pub enum WakeReason {
    // Urgent: start at once, superseding a wake in flight
    /// A full course yellow started or ended
    FcyChange,
    /// The session's phase changed
    PhaseChange,
    /// The most damaged mechanical part worsened by `damage_delta_threshold`, or the bodywork
    /// took a hit
    Damage,
    /// A tyre went flat, or a wheel or parts came off
    FlatOrDetached,
    Overheating,
    /// We got a new penalty
    Penalty,
    /// One more track-limits point brings a penalty
    TrackLimitWarning,
    /// The answer path flagged the pilot's remark as bearing on strategy
    PilotRadio,
    /// The pit menu didn't take all of the stop called for this lap, even tried again: it's
    /// re-planned around what it didn't take
    PitPrepFailed,

    // Standard: wait for the wake in flight and the cooldown
    /// The race's first brief, once the strategy engine settles
    InitialBaseline,
    /// The strategy engine's top move changed and held, and the brief doesn't cover it (a
    /// different call this lap wakes urgently; a near-term `follows` shift waits for the cooldown)
    StrategyFlipHeld,
    /// A weather change surprised both the forecast and the plan
    WeatherSurprise,
    /// A rival pitted when the strategy engine didn't expect it
    RivalSurpriseStop,
    /// We entered the mandatory pit window
    PitWindowEntered,
    /// Our projected stop is a few laps away
    ApproachingStop,
    /// Waits for the wake in flight only, not the cooldown
    OurPitStopFinished,
    /// One of the current brief's `INVALIDATE_WHEN` tags fired. A wetness or rain tag firing
    /// while strategy is in play waits only for the shorter `weather_cooldown`.
    BriefInvalidated,
}

impl WakeReason {
    /// The reason's name, for the analyst's digest and the brief's trigger
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FcyChange => "fcy_change",
            Self::PhaseChange => "phase_change",
            Self::Damage => "damage",
            Self::FlatOrDetached => "flat_or_detached",
            Self::Overheating => "overheating",
            Self::Penalty => "penalty",
            Self::TrackLimitWarning => "track_limit_warning",
            Self::PilotRadio => "pilot_radio",
            Self::PitPrepFailed => "pit_prep_failed",
            Self::InitialBaseline => "initial_baseline",
            Self::StrategyFlipHeld => "strategy_flip_held",
            Self::WeatherSurprise => "weather_surprise",
            Self::RivalSurpriseStop => "rival_surprise_stop",
            Self::PitWindowEntered => "pit_window_entered",
            Self::ApproachingStop => "approaching_stop",
            Self::OurPitStopFinished => "our_pit_stop_finished",
            Self::BriefInvalidated => "brief_invalidated",
        }
    }
}

/// The race at one tick of the worker. The gate compares it with the previous ticks itself, except
/// for `unexpected_rival_stop`, `nearby_rival_stop` and `pilot_remark`: events the worker sets for
/// one tick only.
#[derive(Clone, Debug, PartialEq)]
pub struct GateInput {
    pub is_race: bool,
    /// Session time
    pub now_s: f64,
    /// Our car's lap
    pub lap: u32,
    pub under_fcy: bool,
    /// The session's phase (`green`, `full_course_yellow`, `stopped`, ...), if the simulator
    /// reports it. Only the race starting and a red flag starting or ending wake the analyst.
    pub phase: Option<String>,
    /// Our most damaged mechanical part (0-1)
    pub max_damage: f64,
    /// Our bodywork damage summed over the zones (1 some, 2 more a zone): a hit to another zone
    /// adds to it
    pub body_damage: u32,
    pub parts_detached: bool,
    /// A tyre flat or a wheel detached
    pub tire_flat_or_detached: bool,
    pub engine_overheating: bool,
    /// Our outstanding penalties
    pub penalties: u32,
    pub track_limit_points_left: Option<u32>,
    /// Whether the strategy engine has published plans this race (its first settled batch)
    pub strategy_settled: bool,
    /// The strategy engine's preferred plan changed and held (Track 2 `follows` shift: standard
    /// cooldown; see `proactive::StrategyFlipTracker`). Set for one tick only.
    pub strategy_flip: bool,
    /// The strategy engine's leading call this lap changed and held (Track 1
    /// `FlipKind::ImmediateMove`): wakes urgently so a late box-now / cancellation flip isn't
    /// trapped behind the standard cooldown. Set for one tick only.
    pub immediate_strategy_flip: bool,
    pub projected_stop_lap: Option<u32>,
    pub in_pit_window: bool,
    /// Our car's completed pit stops
    pub our_pit_stops: u32,
    /// When the latest weather change happened (`weather::surprise::Surprise::at`), if there was
    /// one. It wakes the analyst once, if it surprised both the forecast and the plan.
    pub weather_change_at: Option<f64>,
    /// The latest weather change surprised the forecast
    pub weather_forecast_surprising: bool,
    /// The latest weather change surprised the lap-start scenarios
    pub weather_plan_surprising: bool,
    /// Class rivals pitted this tick: the lowest chance (0-1) the strategy engine gave one of
    /// those stops. Set for one tick only.
    pub unexpected_rival_stop: Option<f64>,
    /// The same, of the rivals near us only (also counted in `unexpected_rival_stop`)
    pub nearby_rival_stop: Option<f64>,
    /// LMU's wetness step (an index into `weather::STEPS`)
    pub wetness_step: u8,
    /// The plugin's rain level (an index into `weather::LEVELS`)
    pub rain_level: u8,
    /// Strategy is in play: the strategy engine's top move isn't the one the brief covers, or it
    /// leads the best distinct call narrowly. The worker's to set.
    pub strategy_pressure: bool,
    /// The pilot's remark the answer path flagged as bearing on strategy. Set for one tick only.
    pub pilot_remark: Option<String>,
    /// The pit menu didn't take all of the stop called for this lap: the worker re-plans it. Set
    /// for one tick only.
    pub pit_prep_failed: bool,
    /// Our car is in the pit lane: nothing there to decide, and the engine's call flips as the
    /// stop is served (box now, then stay out). Only urgent changes (a strategy flip isn't one
    /// there), our finished stop and the race's first brief wake the analyst.
    pub in_pit_lane: bool,
}

impl GateInput {
    /// The parts of the race a brief's invalidation tags are checked against
    pub fn check_state(&self) -> BriefCheckState {
        BriefCheckState {
            lap: self.lap,
            under_fcy: self.under_fcy,
            pit_stops: self.our_pit_stops,
            wetness_step: self.wetness_step,
            rain_level: self.rain_level,
        }
    }
}

/// The session phases that matter to the analyst
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RacePhase {
    BeforeGreen,
    /// Green or under a full course yellow, which wakes the analyst as `FcyChange`
    Racing,
    /// Red flag
    Stopped,
}

impl RacePhase {
    /// The simulator's `phase` as the analyst sees it, or `None` for one that changes nothing:
    /// LMU's pause (which can be on the grid), the session's end, and unknown ones
    fn of(phase: Option<&str>) -> Option<Self> {
        match phase? {
            "before_start" | "reconnaissance" | "grid_walk" | "formation_lap" | "countdown" => {
                Some(Self::BeforeGreen)
            }
            "green" | "full_course_yellow" => Some(Self::Racing),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

/// What the worker should do after a tick
#[derive(Clone, Debug, PartialEq)]
pub enum WakeDecision {
    None,
    /// Standard reasons are waiting for the wake in flight, the cooldown or the pit exit
    DeferCooldown,
    Start {
        urgent: bool,
        reasons: Vec<WakeReason>,
    },
    /// Cancel the wake in flight, dropping its result, and start one for these reasons (which
    /// include the cancelled wake's)
    Supersede {
        reasons: Vec<WakeReason>,
    },
}

/// Decides when the analyst wakes, from the race tick by tick. A tick outside a race, or with the
/// session time or our lap going back (a restart), starts it over.
pub struct WakeGate {
    config: WakeConfig,
    /// The previous tick, to see what changed: `None` before the race's first
    prev: Option<GateInput>,
    /// The latest phase that matters, kept through the ones that don't
    phase: Option<RacePhase>,
    /// The damage last woken for (or the race's first), lowered when the car is repaired
    damage_seen: f64,
    baseline_done: bool,
    /// Our completed pit stops when the approaching stop woke the analyst, so it wakes once a stint
    approach_woken_at_stops: Option<u32>,
    /// Our completed pit stops when that wake was last allowed again (see
    /// [`Self::retry_approaching_stop`]), so it is once a stint
    approach_retried_at_stops: Option<u32>,
    /// The session time of the brief whose invalidation woke the analyst, so it wakes once a brief
    invalidated_brief_s: Option<f64>,
    /// The weather change (`weather_change_at`) that woke the analyst, or that a weather tag's
    /// invalidation already covered
    weather_woken_at: Option<f64>,
    /// When a wetness or rain tag last invalidated the brief, so a weather surprise for the same
    /// change doesn't wake the analyst again
    weather_invalidated_s: Option<f64>,
    /// Our lap and the wetness step when a rival's stop last woke the analyst, and whether a
    /// nearby rival's stop was among it
    rival_woken_at: Option<(u32, u8, bool)>,
    /// The reasons of the wake in flight
    in_flight: Option<Vec<WakeReason>>,
    /// When the last wake started
    last_wake_s: Option<f64>,
    /// Standard reasons waiting for a wake
    pending: Vec<WakeReason>,
    /// The pending reasons include a brief the weather invalidated while strategy is in play:
    /// they wait for `weather_cooldown` only
    pending_weather: bool,
}

impl WakeGate {
    pub fn new(config: WakeConfig) -> Self {
        Self {
            config,
            prev: None,
            phase: None,
            damage_seen: 0.0,
            baseline_done: false,
            approach_woken_at_stops: None,
            approach_retried_at_stops: None,
            invalidated_brief_s: None,
            weather_woken_at: None,
            weather_invalidated_s: None,
            rival_woken_at: None,
            in_flight: None,
            last_wake_s: None,
            pending: Vec::new(),
            pending_weather: false,
        }
    }

    /// Whether the analyst should wake at this tick. `current_brief` is the latest published
    /// brief, to check its invalidation tags.
    pub fn evaluate(
        &mut self,
        input: &GateInput,
        current_brief: Option<&BriefSnapshot>,
    ) -> WakeDecision {
        let restarted = (self.prev.as_ref())
            .is_some_and(|prev| input.now_s < prev.now_s || input.lap < prev.lap);
        if !input.is_race || restarted {
            // A wake in flight still ends with `mark_finished`, or is superseded
            let in_flight = self.in_flight.take();
            *self = Self::new(self.config.clone());
            self.in_flight = in_flight;
        }
        if !input.is_race {
            return WakeDecision::None;
        }
        let urgent = self.urgent_reasons(input);
        for reason in self.standard_reasons(input, current_brief) {
            if !self.pending.contains(&reason) {
                self.pending.push(reason);
            }
        }
        self.prev = Some(input.clone());

        if !urgent.is_empty() {
            let mut reasons = urgent;
            let in_flight = self.in_flight.take();
            let superseding = in_flight.is_some();
            self.pending_weather = false;
            for reason in mem::take(&mut self.pending)
                .into_iter()
                .chain(in_flight.into_iter().flatten())
            {
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
            self.start(input.now_s, &reasons);
            return match superseding {
                true => WakeDecision::Supersede { reasons },
                false => WakeDecision::Start {
                    urgent: true,
                    reasons,
                },
            };
        }
        if self.pending.is_empty() {
            return WakeDecision::None;
        }
        // Reasons queued before the pit lane wait for its exit, unless our stop or the first brief
        // is among them
        let held_in_pit_lane = input.in_pit_lane
            && !(self.pending.iter()).any(|reason| {
                matches!(
                    reason,
                    WakeReason::OurPitStopFinished | WakeReason::InitialBaseline
                )
            });
        if held_in_pit_lane || self.in_flight.is_some() || !self.cooled_down(input.now_s) {
            return WakeDecision::DeferCooldown;
        }
        self.pending_weather = false;
        let reasons = mem::take(&mut self.pending);
        self.start(input.now_s, &reasons);
        WakeDecision::Start {
            urgent: false,
            reasons,
        }
    }

    /// The wake in flight ended. The worker must call it on every way a wake that wasn't
    /// superseded ends, errors included, or standard reasons wait for it forever. Reasons that
    /// waited for the wake start at a later `evaluate`, once the cooldown has passed.
    pub fn mark_finished(&mut self) {
        self.in_flight = None;
    }

    /// The pilot never heard the approaching stop's call: the stop wakes the analyst once more this
    /// stint, after the cooldown, if it's still ahead
    pub fn retry_approaching_stop(&mut self) {
        let retried = self.approach_retried_at_stops;
        if let Some(stops) = (self.approach_woken_at_stops).take_if(|at| retried != Some(*at)) {
            self.approach_retried_at_stops = Some(stops);
        }
    }

    fn start(&mut self, now_s: f64, reasons: &[WakeReason]) {
        self.in_flight = Some(reasons.to_vec());
        self.last_wake_s = Some(now_s);
    }

    fn cooled_down(&self, now_s: f64) -> bool {
        let cooldown = if self.pending.contains(&WakeReason::OurPitStopFinished) {
            Duration::ZERO
        } else if self.pending_weather {
            self.config.weather_cooldown
        } else {
            self.config.standard_cooldown
        };
        (self.last_wake_s).is_none_or(|last| now_s - last >= cooldown.as_secs_f64())
    }

    fn urgent_reasons(&mut self, now: &GateInput) -> Vec<WakeReason> {
        let mut reasons = Vec::new();
        if let Some(phase) = RacePhase::of(now.phase.as_deref()) {
            if self.phase.is_some_and(|seen| seen != phase) {
                reasons.push(WakeReason::PhaseChange);
            }
            self.phase = Some(phase);
        }
        match &self.prev {
            None => self.damage_seen = now.max_damage,
            Some(prev) => {
                if now.under_fcy != prev.under_fcy {
                    reasons.push(WakeReason::FcyChange);
                }
                self.damage_seen = self.damage_seen.min(now.max_damage);
                if now.max_damage >= self.damage_seen + self.config.damage_delta_threshold
                    || now.body_damage > prev.body_damage
                {
                    self.damage_seen = now.max_damage;
                    reasons.push(WakeReason::Damage);
                }
                if (now.tire_flat_or_detached && !prev.tire_flat_or_detached)
                    || (now.parts_detached && !prev.parts_detached)
                {
                    reasons.push(WakeReason::FlatOrDetached);
                }
                if now.engine_overheating && !prev.engine_overheating {
                    reasons.push(WakeReason::Overheating);
                }
                if now.penalties > prev.penalties {
                    reasons.push(WakeReason::Penalty);
                }
                if now.track_limit_points_left == Some(1)
                    && prev.track_limit_points_left.is_some_and(|left| left > 1)
                {
                    reasons.push(WakeReason::TrackLimitWarning);
                }
            }
        }
        // The wake for our finished stop already reads the plans from after it: a flip doesn't
        // start it over. If its brief doesn't cover the call, the worker's flip tracker reports
        // the flip again once the brief is out.
        let after_stop = (self.in_flight.as_ref())
            .is_some_and(|reasons| reasons.contains(&WakeReason::OurPitStopFinished));
        if now.strategy_settled
            && self.phase != Some(RacePhase::BeforeGreen)
            && self.baseline_done
            && now.immediate_strategy_flip
            && !now.in_pit_lane
            && !after_stop
        {
            reasons.push(WakeReason::StrategyFlipHeld);
        }
        if now.pilot_remark.is_some() {
            reasons.push(WakeReason::PilotRadio);
        }
        if now.pit_prep_failed {
            reasons.push(WakeReason::PitPrepFailed);
        }
        reasons
    }

    fn standard_reasons(
        &mut self,
        now: &GateInput,
        current_brief: Option<&BriefSnapshot>,
    ) -> Vec<WakeReason> {
        let mut reasons = Vec::new();
        // The race's first brief waits for the green flag
        if now.strategy_settled && self.phase != Some(RacePhase::BeforeGreen) {
            if !self.baseline_done {
                self.baseline_done = true;
                reasons.push(WakeReason::InitialBaseline);
            } else if now.strategy_flip && !now.immediate_strategy_flip && !now.in_pit_lane {
                reasons.push(WakeReason::StrategyFlipHeld);
            }
        }
        // The brief already calls our stop this lap, with the engine still behind it
        let boxing = current_brief.is_some_and(|brief| {
            brief.box_this_lap && now.lap == brief.baseline.lap && !now.strategy_pressure
        });
        // Weather and rivals change nothing about a stop under way, or called for this lap
        let stopping = now.in_pit_lane || boxing;
        if !stopping
            && let Some(at) = now.weather_change_at
            && Some(at) != self.weather_woken_at
            && now.weather_forecast_surprising
            && now.weather_plan_surprising
        {
            self.weather_woken_at = Some(at);
            // A wetness or rain tag already woke the analyst for this change
            let covered = (self.weather_invalidated_s).is_some_and(|invalidated_s| {
                (at - invalidated_s).abs() < self.config.standard_cooldown.as_secs_f64()
            });
            if !covered {
                reasons.push(WakeReason::WeatherSurprise);
            }
        }
        let surprising = |chance: Option<f64>| {
            chance.is_some_and(|p| self.config.thresholds.rival_stop_is_surprising(p))
        };
        let cooled = self.rival_woken_at.is_none_or(|(lap, wetness_step, _)| {
            wetness_step != now.wetness_step
                || now.lap >= lap + self.config.rival_surprise_cooldown_laps
        });
        // A nearby rival's stop still wakes inside the cooldown when the last wake had none, or
        // when it moves our strategy: not each car a field-wide wave brings near us
        let nearby = surprising(now.nearby_rival_stop);
        let nearby_news = nearby
            && (self.rival_woken_at)
                .is_none_or(|(.., was_nearby)| !was_nearby || now.strategy_pressure);
        if !stopping && surprising(now.unexpected_rival_stop) && (cooled || nearby_news) {
            self.rival_woken_at = Some((now.lap, now.wetness_step, nearby));
            reasons.push(WakeReason::RivalSurpriseStop);
        }
        if let Some(prev) = &self.prev {
            if now.in_pit_window && !prev.in_pit_window && !now.in_pit_lane {
                reasons.push(WakeReason::PitWindowEntered);
            }
            if now.our_pit_stops > prev.our_pit_stops {
                // The approaching stop still waiting for a wake is made
                self.pending
                    .retain(|reason| *reason != WakeReason::ApproachingStop);
                reasons.push(WakeReason::OurPitStopFinished);
            }
        }
        if now.in_pit_lane || now.projected_stop_lap.is_none_or(|stop| now.lap >= stop) {
            let queued = self.pending.len();
            self.pending
                .retain(|reason| *reason != WakeReason::ApproachingStop);
            if self.pending.len() < queued {
                self.approach_woken_at_stops = None;
            }
        }
        if let Some(stop) = now.projected_stop_lap
            && now.lap < stop
            && stop - now.lap <= self.config.pit_approach_laps
            && self.approach_woken_at_stops != Some(now.our_pit_stops)
            && !now.in_pit_lane
        {
            self.approach_woken_at_stops = Some(now.our_pit_stops);
            reasons.push(WakeReason::ApproachingStop);
        }
        let weather = |tag| {
            matches!(
                tag,
                InvalidateTag::WetnessStepChange | InvalidateTag::RainLevelChange
            )
        };
        if let Some(brief) = current_brief
            && self.invalidated_brief_s != Some(brief.as_of_session_time_s)
            && !now.in_pit_lane
            && brief.is_stale(&now.check_state(), now.strategy_pressure)
            // Boxing this lap, the weather alone waits
            && !(boxing
                && brief
                    .fired_tags(&now.check_state(), now.strategy_pressure)
                    .all(weather))
        {
            self.invalidated_brief_s = Some(brief.as_of_session_time_s);
            reasons.push(WakeReason::BriefInvalidated);
            if (brief.fired_tags(&now.check_state(), now.strategy_pressure)).any(weather) {
                self.weather_invalidated_s = Some(now.now_s);
                // Strategy is in play: the engine disagrees with the brief or leads narrowly, or
                // the wetness reached, left or crossed the slick-wet crossover step
                let (from, to) = (brief.baseline.wetness_step, now.wetness_step);
                let crossover = (from.min(to)..=from.max(to)).contains(&CROSSOVER_WETNESS_STEP);
                if now.strategy_pressure || crossover {
                    self.pending_weather = true;
                }
            }
        }
        reasons
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::analyst::brief::{Brief, MIN_BRIEF_AFTER_LAPS, Posture};

    fn dry_lap(lap: u32) -> GateInput {
        GateInput {
            is_race: true,
            now_s: lap as f64 * 100.0,
            lap,
            under_fcy: false,
            phase: Some("green".into()),
            max_damage: 0.0,
            body_damage: 0,
            parts_detached: false,
            tire_flat_or_detached: false,
            engine_overheating: false,
            penalties: 0,
            track_limit_points_left: Some(3),
            strategy_settled: true,
            strategy_flip: false,
            immediate_strategy_flip: false,
            projected_stop_lap: Some(30),
            in_pit_window: false,
            our_pit_stops: 0,
            weather_change_at: None,
            weather_forecast_surprising: false,
            weather_plan_surprising: false,
            unexpected_rival_stop: None,
            nearby_rival_stop: None,
            wetness_step: 0,
            rain_level: 0,
            strategy_pressure: false,
            pilot_remark: None,
            pit_prep_failed: false,
            in_pit_lane: false,
        }
    }

    /// A gate whose baseline wake started on lap 1 and finished
    fn baseline_done_gate() -> WakeGate {
        let mut gate = WakeGate::new(WakeConfig::default());
        assert_eq!(
            gate.evaluate(&dry_lap(1), None),
            WakeDecision::Start {
                urgent: false,
                reasons: vec![WakeReason::InitialBaseline]
            }
        );
        gate.mark_finished();
        gate
    }

    fn standard(reasons: Vec<WakeReason>) -> WakeDecision {
        WakeDecision::Start {
            urgent: false,
            reasons,
        }
    }

    #[test]
    fn silent_in_practice_and_qualifying_even_on_urgent_events() {
        let mut gate = WakeGate::new(WakeConfig::default());
        let input = GateInput {
            is_race: false,
            under_fcy: true,
            tire_flat_or_detached: true,
            ..dry_lap(5)
        };
        assert_eq!(gate.evaluate(&input, None), WakeDecision::None);
    }

    #[test]
    fn weather_surprise_requires_both_forecast_and_plan_scores() {
        let mut gate = baseline_done_gate();
        let change = |lap, at, forecast, plan| GateInput {
            weather_change_at: Some(at),
            weather_forecast_surprising: forecast,
            weather_plan_surprising: plan,
            ..dry_lap(lap)
        };
        assert_eq!(
            gate.evaluate(&change(10, 950.0, true, false), None),
            WakeDecision::None
        );
        assert_eq!(
            gate.evaluate(&change(11, 1050.0, false, true), None),
            WakeDecision::None
        );
        assert_eq!(
            gate.evaluate(&change(12, 1150.0, true, true), None),
            standard(vec![WakeReason::WeatherSurprise])
        );
        gate.mark_finished();
        // The same change, still the latest on later ticks, wakes once
        assert_eq!(
            gate.evaluate(&change(15, 1150.0, true, true), None),
            WakeDecision::None
        );
        assert_eq!(
            gate.evaluate(&change(16, 1550.0, true, true), None),
            standard(vec![WakeReason::WeatherSurprise])
        );
    }

    #[test]
    fn clustered_rival_stops_coalesce_within_cooldown_and_urgent_supersedes_in_flight() {
        let mut gate = baseline_done_gate();
        // Each nearby and moving our strategy, so each would wake
        let rival_stop = |now_s, prob| GateInput {
            now_s,
            unexpected_rival_stop: Some(prob),
            nearby_rival_stop: Some(prob),
            strategy_pressure: true,
            ..dry_lap(12)
        };
        // Rival 1's unexpected stop starts a standard wake
        assert_eq!(
            gate.evaluate(&rival_stop(600.0, 0.05), None),
            standard(vec![WakeReason::RivalSurpriseStop])
        );
        // Rivals 2..5 pit within 30 s while it's in flight: coalesced
        for dt in [5.0, 12.0, 20.0, 28.0] {
            assert_eq!(
                gate.evaluate(&rival_stop(600.0 + dt, 0.04), None),
                WakeDecision::DeferCooldown
            );
        }
        // An urgent FCY supersedes the wake in flight at once, keeping the reasons it carried
        let fcy = GateInput {
            now_s: 630.0,
            under_fcy: true,
            ..dry_lap(12)
        };
        assert_eq!(
            gate.evaluate(&fcy, None),
            WakeDecision::Supersede {
                reasons: vec![WakeReason::FcyChange, WakeReason::RivalSurpriseStop]
            }
        );
        // An expected stop doesn't wake
        assert_eq!(
            gate.evaluate(
                &GateInput {
                    under_fcy: true,
                    ..rival_stop(640.0, 0.5)
                },
                None
            ),
            WakeDecision::None
        );
    }

    #[test]
    fn a_wave_of_distant_rival_stops_wakes_once_in_a_few_laps() {
        let mut gate = baseline_done_gate();
        let mut tick = |lap, wetness_step, nearby, wakes: bool| {
            // Two minutes a lap, so each lap is past the standard cooldown
            let input = GateInput {
                now_s: lap as f64 * 200.0,
                unexpected_rival_stop: Some(0.05),
                nearby_rival_stop: nearby,
                wetness_step,
                ..dry_lap(lap)
            };
            let expected = match wakes {
                true => standard(vec![WakeReason::RivalSurpriseStop]),
                false => WakeDecision::None,
            };
            assert_eq!(gate.evaluate(&input, None), expected, "lap {lap}");
            gate.mark_finished();
        };
        tick(10, 0, None, true);
        tick(11, 0, None, false);
        // A nearby rival's still wakes, unless its stop was expected
        tick(12, 0, Some(0.5), false);
        tick(12, 0, Some(0.05), true);
        // Three laps counted from that wake
        tick(14, 0, None, false);
        tick(15, 0, None, true);
        // The track's wetness changed: another wave
        tick(16, 1, None, true);
        tick(17, 1, None, false);
    }

    #[test]
    fn a_wave_of_nearby_rival_stops_wakes_again_only_under_strategy_pressure() {
        let mut gate = baseline_done_gate();
        let mut tick = |lap, nearby: bool, strategy_pressure, wakes: bool| {
            let input = GateInput {
                now_s: lap as f64 * 200.0,
                unexpected_rival_stop: Some(0.05),
                nearby_rival_stop: nearby.then_some(0.05),
                strategy_pressure,
                ..dry_lap(lap)
            };
            let expected = match wakes {
                true => standard(vec![WakeReason::RivalSurpriseStop]),
                false => WakeDecision::None,
            };
            assert_eq!(gate.evaluate(&input, None), expected, "lap {lap}");
            gate.mark_finished();
        };
        // A distant car first: the nearby one after it still wakes, once
        tick(10, false, false, true);
        tick(11, true, false, true);
        // The wave bringing more cars near us, our strategy unmoved: no more
        tick(12, true, false, false);
        // One that moves our strategy wakes
        tick(13, true, true, true);
        tick(14, true, false, false);
        // Three laps on, the cooldown's over
        tick(16, true, false, true);
    }

    #[test]
    fn quiet_green_laps_after_baseline_never_wake() {
        let mut gate = baseline_done_gate();
        for lap in 2..=15 {
            assert_eq!(gate.evaluate(&dry_lap(lap), None), WakeDecision::None);
        }
    }

    #[test]
    fn pending_reasons_start_once_the_wake_finishes_and_the_cooldown_clears() {
        let mut gate = baseline_done_gate();
        // Each nearby and moving our strategy, so each would wake
        let rival_stop = |now_s| GateInput {
            now_s,
            unexpected_rival_stop: Some(0.05),
            nearby_rival_stop: Some(0.05),
            strategy_pressure: true,
            ..dry_lap(12)
        };
        let quiet = |now_s| GateInput {
            now_s,
            ..dry_lap(12)
        };
        assert_eq!(
            gate.evaluate(&rival_stop(600.0), None),
            standard(vec![WakeReason::RivalSurpriseStop])
        );
        assert_eq!(
            gate.evaluate(&rival_stop(610.0), None),
            WakeDecision::DeferCooldown
        );
        // Finished inside the 180 s cooldown: the follow-up waits for it
        gate.mark_finished();
        assert_eq!(
            gate.evaluate(&quiet(650.0), None),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&quiet(779.0), None),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&quiet(780.0), None),
            standard(vec![WakeReason::RivalSurpriseStop])
        );
        // Finished past the cooldown: the follow-up starts at the next tick
        assert_eq!(
            gate.evaluate(&rival_stop(790.0), None),
            WakeDecision::DeferCooldown
        );
        gate.mark_finished();
        assert_eq!(
            gate.evaluate(&quiet(1000.0), None),
            standard(vec![WakeReason::RivalSurpriseStop])
        );
        gate.mark_finished();
        assert_eq!(gate.evaluate(&quiet(1100.0), None), WakeDecision::None);
    }

    #[test]
    fn a_held_strategy_flip_wakes_the_analyst() {
        let mut gate = baseline_done_gate();
        let flip = |lap| GateInput {
            strategy_flip: true,
            ..dry_lap(lap)
        };
        assert_eq!(gate.evaluate(&dry_lap(5), None), WakeDecision::None);
        assert_eq!(
            gate.evaluate(&flip(6), None),
            standard(vec![WakeReason::StrategyFlipHeld])
        );
        gate.mark_finished();
        assert_eq!(gate.evaluate(&dry_lap(7), None), WakeDecision::None);
        // Not before the race's first brief: the baseline covers the plans then
        let mut fresh = WakeGate::new(WakeConfig::default());
        assert_eq!(
            fresh.evaluate(&flip(1), None),
            standard(vec![WakeReason::InitialBaseline])
        );

        // Within the 180 s cooldown: Track-2 follows shifts defer, Track-1 this-lap flips wake
        // urgently (and supersede an in-flight wake)
        let mut gate = baseline_done_gate();
        let shift_soon = GateInput {
            now_s: 140.0,
            strategy_flip: true,
            ..dry_lap(2)
        };
        assert_eq!(
            gate.evaluate(&shift_soon, None),
            WakeDecision::DeferCooldown
        );
        let immediate_soon = GateInput {
            now_s: 150.0,
            immediate_strategy_flip: true,
            ..dry_lap(2)
        };
        assert_eq!(
            gate.evaluate(&immediate_soon, None),
            WakeDecision::Start {
                urgent: true,
                reasons: vec![WakeReason::StrategyFlipHeld],
            }
        );
        // Supersedes while that wake is still in flight
        let immediate_again = GateInput {
            now_s: 160.0,
            immediate_strategy_flip: true,
            ..dry_lap(2)
        };
        assert_eq!(
            gate.evaluate(&immediate_again, None),
            WakeDecision::Supersede {
                reasons: vec![WakeReason::StrategyFlipHeld],
            }
        );
    }

    #[test]
    fn a_strategy_flip_does_not_supersede_the_wake_for_our_stop() {
        let stopped = |now_s| GateInput {
            now_s,
            our_pit_stops: 1,
            ..dry_lap(10)
        };
        let flip = |now_s| GateInput {
            immediate_strategy_flip: true,
            ..stopped(now_s)
        };
        let in_flight = || {
            let mut gate = baseline_done_gate();
            assert_eq!(gate.evaluate(&dry_lap(9), None), WakeDecision::None);
            assert_eq!(
                gate.evaluate(&stopped(1000.0), None),
                standard(vec![WakeReason::OurPitStopFinished])
            );
            gate
        };
        let mut gate = in_flight();
        assert_eq!(gate.evaluate(&flip(1004.0), None), WakeDecision::None);
        // Nothing was queued for later either, and once the wake ends a flip wakes as usual
        gate.mark_finished();
        assert_eq!(gate.evaluate(&stopped(1300.0), None), WakeDecision::None);
        assert_eq!(
            gate.evaluate(&flip(1301.0), None),
            WakeDecision::Start {
                urgent: true,
                reasons: vec![WakeReason::StrategyFlipHeld],
            }
        );

        // Other urgent changes still supersede it
        for (input, reason) in [
            (
                GateInput {
                    under_fcy: true,
                    ..flip(1004.0)
                },
                WakeReason::FcyChange,
            ),
            (
                GateInput {
                    max_damage: 0.5,
                    ..flip(1004.0)
                },
                WakeReason::Damage,
            ),
        ] {
            assert_eq!(
                in_flight().evaluate(&input, None),
                WakeDecision::Supersede {
                    reasons: vec![reason, WakeReason::OurPitStopFinished],
                }
            );
        }
    }

    #[test]
    fn our_stop_and_the_brief_it_invalidates_wake_once() {
        let mut gate = baseline_done_gate();
        let brief = BriefSnapshot {
            as_of_session_time_s: 150.0,
            trigger: "initial_baseline".into(),
            baseline: dry_lap(1).check_state(),
            box_this_lap: false,
            brief: Brief {
                posture: Posture::TrustEngine,
                call: "Stay out to lap 30.".into(),
                why: "Tyres hold.".into(),
                pilot_context: None,
                contingencies: vec![],
                invalidate_when: vec![InvalidateTag::OurPitStop],
                invalidate_note: None,
            },
        };
        assert_eq!(gate.evaluate(&dry_lap(9), Some(&brief)), WakeDecision::None);
        let stopped = |lap| GateInput {
            our_pit_stops: 1,
            ..dry_lap(lap)
        };
        assert_eq!(
            gate.evaluate(&stopped(10), Some(&brief)),
            standard(vec![
                WakeReason::OurPitStopFinished,
                WakeReason::BriefInvalidated
            ])
        );
        gate.mark_finished();
        assert_eq!(
            gate.evaluate(&stopped(11), Some(&brief)),
            WakeDecision::None
        );
    }

    #[test]
    fn published_after_laps_never_polls_every_few_laps() {
        use crate::engineer::analyst::brief::BriefStore;

        let store = BriefStore::default();
        let publish = |posture| {
            store.publish(BriefSnapshot {
                as_of_session_time_s: 100.0,
                trigger: "initial_baseline".into(),
                baseline: dry_lap(1).check_state(),
                box_this_lap: false,
                brief: Brief {
                    posture,
                    call: "Stay out to lap 30.".into(),
                    why: "Tyres hold.".into(),
                    pilot_context: None,
                    contingencies: vec![],
                    invalidate_when: vec![InvalidateTag::AfterLaps(2)],
                    invalidate_note: None,
                },
            })
        };
        // The gate reads the brief as published
        let evaluate = |gate: &mut WakeGate, lap| {
            let brief = store.read_last().map(|(snap, _)| snap);
            gate.evaluate(&dry_lap(lap), brief.as_ref())
        };

        // A trust_engine brief's timer is dropped: no wake however many laps pass
        publish(Posture::TrustEngine);
        let mut gate = baseline_done_gate();
        for lap in 2..=25 {
            assert_eq!(evaluate(&mut gate, lap), WakeDecision::None, "lap {lap}");
        }

        // A wait_and_see brief's after_laps:2 waits the floor's laps instead
        publish(Posture::WaitAndSee);
        let mut gate = baseline_done_gate();
        for lap in 2..1 + MIN_BRIEF_AFTER_LAPS {
            assert_eq!(evaluate(&mut gate, lap), WakeDecision::None, "lap {lap}");
        }
        assert_eq!(
            evaluate(&mut gate, 1 + MIN_BRIEF_AFTER_LAPS),
            standard(vec![WakeReason::BriefInvalidated])
        );
    }

    /// A brief written at `as_of_s` for the race at `baseline`, made stale by `tags`
    fn brief_at(as_of_s: f64, baseline: &GateInput, tags: Vec<InvalidateTag>) -> BriefSnapshot {
        BriefSnapshot {
            as_of_session_time_s: as_of_s,
            trigger: "initial_baseline".into(),
            baseline: baseline.check_state(),
            box_this_lap: false,
            brief: Brief {
                posture: Posture::WaitAndSee,
                call: "Stay out on slicks while the track holds.".into(),
                why: "Light drizzle.".into(),
                pilot_context: None,
                contingencies: vec![],
                invalidate_when: tags,
                invalidate_note: None,
            },
        }
    }

    #[test]
    fn a_weather_invalidation_in_play_skips_the_standard_cooldown() {
        let weather_tags = || {
            vec![
                InvalidateTag::WetnessStepChange,
                InvalidateTag::RainLevelChange,
            ]
        };
        let at = |now_s, wetness_step, rain_level, strategy_pressure| GateInput {
            now_s,
            wetness_step,
            rain_level,
            strategy_pressure,
            ..dry_lap(2)
        };

        // Into the crossover band (12.5% wet): wakes 30 s after the last wake, not 180 s
        let mut gate = baseline_done_gate();
        let brief = brief_at(100.0, &at(100.0, 1, 1, false), weather_tags());
        assert_eq!(
            gate.evaluate(&at(130.0, 2, 1, false), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
        // Drying out of the band counts too
        let mut gate = baseline_done_gate();
        let brief = brief_at(100.0, &at(100.0, 2, 1, false), weather_tags());
        assert_eq!(
            gate.evaluate(&at(130.0, 1, 1, false), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );

        // A step below the band while the engine disagrees with the brief, or leads narrowly
        let mut gate = baseline_done_gate();
        let brief = brief_at(100.0, &at(100.0, 0, 0, true), weather_tags());
        assert_eq!(
            gate.evaluate(&at(130.0, 1, 0, true), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
        gate.mark_finished();
        // Rain flickering back right after: held to the 15 s weather cooldown
        let brief = brief_at(130.0, &at(130.0, 1, 0, true), weather_tags());
        assert_eq!(
            gate.evaluate(&at(135.0, 1, 1, true), Some(&brief)),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&at(145.0, 1, 1, true), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
        // Not while a wake is in flight: the change waits for it
        let brief = brief_at(145.0, &at(145.0, 1, 1, true), weather_tags());
        assert_eq!(
            gate.evaluate(&at(170.0, 1, 2, true), Some(&brief)),
            WakeDecision::DeferCooldown
        );
        gate.mark_finished();
        assert_eq!(
            gate.evaluate(&at(171.0, 1, 2, true), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
    }

    #[test]
    fn routine_invalidations_still_wait_for_the_standard_cooldown() {
        let at = |now_s, lap, wetness_step, strategy_pressure| GateInput {
            now_s,
            wetness_step,
            strategy_pressure,
            ..dry_lap(lap)
        };

        // A drizzle step outside the crossover, with the engine agreeing with the brief
        let mut gate = baseline_done_gate();
        let tags = vec![InvalidateTag::WetnessStepChange];
        let brief = brief_at(100.0, &at(100.0, 1, 0, false), tags);
        assert_eq!(
            gate.evaluate(&at(130.0, 1, 1, false), Some(&brief)),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&at(150.0, 1, 0, false), Some(&brief)),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&at(279.0, 1, 0, false), Some(&brief)),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&at(280.0, 1, 0, false), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );

        // A lap timer, even in the crossover with strategy in play: only the weather tags skip it
        let mut gate = baseline_done_gate();
        let tags = vec![InvalidateTag::AfterLaps(MIN_BRIEF_AFTER_LAPS)];
        let brief = brief_at(100.0, &at(100.0, 1, 3, true), tags);
        let timer_up = 1 + MIN_BRIEF_AFTER_LAPS;
        assert_eq!(
            gate.evaluate(&at(130.0, timer_up, 3, true), Some(&brief)),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&at(280.0, timer_up, 3, true), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
    }

    #[test]
    fn pit_cycle_milestones_wake_once_a_stint() {
        let mut gate = baseline_done_gate();
        let mut tick = |input: GateInput, expected| {
            assert_eq!(gate.evaluate(&input, None), expected);
            if expected != WakeDecision::None {
                gate.mark_finished();
            }
        };
        tick(dry_lap(26), WakeDecision::None);
        tick(dry_lap(27), standard(vec![WakeReason::ApproachingStop]));
        tick(dry_lap(28), WakeDecision::None);
        let in_window = |lap| GateInput {
            in_pit_window: true,
            ..dry_lap(lap)
        };
        tick(in_window(29), standard(vec![WakeReason::PitWindowEntered]));
        // The projection still reads this lap's stop just after it: not the next stint's approach
        tick(
            GateInput {
                our_pit_stops: 1,
                ..in_window(30)
            },
            standard(vec![WakeReason::OurPitStopFinished]),
        );
        let next_stint = |lap| GateInput {
            our_pit_stops: 1,
            projected_stop_lap: Some(55),
            ..in_window(lap)
        };
        tick(next_stint(31), WakeDecision::None);
        tick(next_stint(51), WakeDecision::None);
        tick(next_stint(52), standard(vec![WakeReason::ApproachingStop]));
        tick(next_stint(53), WakeDecision::None);
    }

    #[test]
    fn an_unheard_approaching_stop_wakes_once_more_while_still_ahead() {
        let approaching = || standard(vec![WakeReason::ApproachingStop]);
        // A gate the approaching stop on lap 30 just woke, on lap 27
        let woken = || {
            let mut gate = baseline_done_gate();
            assert_eq!(gate.evaluate(&dry_lap(27), None), approaching());
            gate.mark_finished();
            gate
        };
        let at = |lap, now_s| GateInput {
            now_s,
            ..dry_lap(lap)
        };

        // It waits for the cooldown, however often it's asked for meanwhile
        let mut gate = woken();
        gate.retry_approaching_stop();
        gate.retry_approaching_stop();
        assert_eq!(
            gate.evaluate(&at(28, 2790.0), None),
            WakeDecision::DeferCooldown
        );
        assert_eq!(gate.evaluate(&at(28, 2880.0), None), approaching());
        gate.mark_finished();
        // Unheard again: no more wakes this stint
        gate.retry_approaching_stop();
        assert_eq!(gate.evaluate(&at(29, 3100.0), None), WakeDecision::None);
        // The next stint has its own, and its own retry
        let next_stint = |lap| GateInput {
            our_pit_stops: 1,
            projected_stop_lap: Some(55),
            ..dry_lap(lap)
        };
        assert_eq!(
            gate.evaluate(&next_stint(31), None),
            standard(vec![WakeReason::OurPitStopFinished])
        );
        gate.mark_finished();
        for lap in [52, 54] {
            assert_eq!(gate.evaluate(&next_stint(lap), None), approaching());
            gate.mark_finished();
            gate.retry_approaching_stop();
        }

        // On the stop's lap, or in the pit lane, there's nothing left to announce
        let mut gate = woken();
        gate.retry_approaching_stop();
        assert_eq!(gate.evaluate(&dry_lap(30), None), WakeDecision::None);
        let mut gate = woken();
        gate.retry_approaching_stop();
        let pit_lane = GateInput {
            in_pit_lane: true,
            ..dry_lap(29)
        };
        assert_eq!(gate.evaluate(&pit_lane, None), WakeDecision::None);

        // Still waiting for the cooldown when we reach the stop lap or pit lane: dropped
        let mut gate = woken();
        gate.retry_approaching_stop();
        assert_eq!(
            gate.evaluate(&at(28, 2790.0), None),
            WakeDecision::DeferCooldown
        );
        assert_eq!(gate.evaluate(&at(30, 2900.0), None), WakeDecision::None);
        // A one-tick projected_stop_lap blip while pending re-arms the stop once it returns
        let mut gate = woken();
        gate.retry_approaching_stop();
        assert_eq!(
            gate.evaluate(&at(28, 2790.0), None),
            WakeDecision::DeferCooldown
        );
        let blip = GateInput {
            projected_stop_lap: None,
            ..at(28, 2800.0)
        };
        assert_eq!(gate.evaluate(&blip, None), WakeDecision::None);
        assert_eq!(gate.evaluate(&at(28, 2900.0), None), approaching());
        // Still waiting for the cooldown when the stop is made: only the stop wakes
        let mut gate = woken();
        gate.retry_approaching_stop();
        assert_eq!(
            gate.evaluate(&at(28, 2790.0), None),
            WakeDecision::DeferCooldown
        );
        let stopped = GateInput {
            our_pit_stops: 1,
            projected_stop_lap: Some(55),
            ..at(28, 2800.0)
        };
        assert_eq!(
            gate.evaluate(&stopped, None),
            standard(vec![WakeReason::OurPitStopFinished])
        );
        // Nothing to retry before the first
        let mut gate = baseline_done_gate();
        gate.retry_approaching_stop();
        assert_eq!(gate.evaluate(&dry_lap(27), None), approaching());
    }

    #[test]
    fn urgent_changes_wake_on_the_change_only() {
        let mut gate = baseline_done_gate();
        let urgent = |reasons| WakeDecision::Start {
            urgent: true,
            reasons,
        };
        let mut lap = 2;
        let mut check = |gate: &mut WakeGate, input: GateInput, expected| {
            lap += 1;
            let input = GateInput {
                lap,
                now_s: lap as f64 * 100.0,
                ..input
            };
            assert_eq!(gate.evaluate(&input, None), expected);
            if expected != WakeDecision::None {
                gate.mark_finished();
            }
        };
        let base = dry_lap(0);
        // Damage wakes once it worsens by the threshold since it last woke
        let damaged = |max_damage| GateInput {
            max_damage,
            ..base.clone()
        };
        check(&mut gate, damaged(0.03), WakeDecision::None);
        // A crash's few percent of aero
        check(&mut gate, damaged(0.078), urgent(vec![WakeReason::Damage]));
        check(&mut gate, damaged(0.1), WakeDecision::None);
        check(&mut gate, damaged(0.13), urgent(vec![WakeReason::Damage]));
        // Repaired, then damaged again
        check(&mut gate, damaged(0.0), WakeDecision::None);
        check(&mut gate, damaged(0.1), urgent(vec![WakeReason::Damage]));
        // Each hit to the bodywork wakes, another zone's with one already at 2 too; a repair
        // doesn't
        let hit = |body_damage| GateInput {
            body_damage,
            ..damaged(0.1)
        };
        check(&mut gate, hit(2), urgent(vec![WakeReason::Damage]));
        check(&mut gate, hit(2), WakeDecision::None);
        check(&mut gate, hit(4), urgent(vec![WakeReason::Damage]));
        check(&mut gate, hit(0), WakeDecision::None);
        let base = damaged(0.1);
        check(
            &mut gate,
            GateInput {
                parts_detached: true,
                engine_overheating: true,
                ..base.clone()
            },
            urgent(vec![WakeReason::FlatOrDetached, WakeReason::Overheating]),
        );
        check(
            &mut gate,
            GateInput {
                parts_detached: true,
                tire_flat_or_detached: true,
                ..base.clone()
            },
            urgent(vec![WakeReason::FlatOrDetached]),
        );
        check(
            &mut gate,
            GateInput {
                penalties: 1,
                ..base.clone()
            },
            urgent(vec![WakeReason::Penalty]),
        );
        check(
            &mut gate,
            GateInput {
                penalties: 1,
                ..base.clone()
            },
            WakeDecision::None,
        );
        check(
            &mut gate,
            GateInput {
                track_limit_points_left: Some(2),
                ..base.clone()
            },
            WakeDecision::None,
        );
        check(
            &mut gate,
            GateInput {
                track_limit_points_left: Some(1),
                ..base.clone()
            },
            urgent(vec![WakeReason::TrackLimitWarning]),
        );
        check(
            &mut gate,
            GateInput {
                pilot_remark: Some("front left feels dead".into()),
                ..base.clone()
            },
            urgent(vec![WakeReason::PilotRadio]),
        );
        check(
            &mut gate,
            GateInput {
                pit_prep_failed: true,
                ..base.clone()
            },
            urgent(vec![WakeReason::PitPrepFailed]),
        );
        check(
            &mut gate,
            GateInput {
                phase: Some("stopped".into()),
                ..base.clone()
            },
            urgent(vec![WakeReason::PhaseChange]),
        );
    }

    #[test]
    fn only_the_race_start_and_a_red_flag_change_the_phase() {
        let mut gate = WakeGate::new(WakeConfig::default());
        let mut now_s = 0.0;
        let mut tick = |phase: &str, under_fcy, expected| {
            now_s += 10.0;
            let input = GateInput {
                now_s,
                phase: Some(phase.into()),
                under_fcy,
                ..dry_lap(0)
            };
            assert_eq!(gate.evaluate(&input, None), expected, "{phase}");
            if expected != WakeDecision::None {
                gate.mark_finished();
            }
        };
        let urgent = |reasons| WakeDecision::Start {
            urgent: true,
            reasons,
        };
        // The strategy engine has settled on the grid, but the first brief waits for the green flag
        for phase in [
            "before_start",
            "reconnaissance",
            "grid_walk",
            "formation_lap",
            "paused",
            "countdown",
        ] {
            tick(phase, false, WakeDecision::None);
        }
        tick(
            "green",
            false,
            urgent(vec![WakeReason::PhaseChange, WakeReason::InitialBaseline]),
        );
        tick(
            "full_course_yellow",
            true,
            urgent(vec![WakeReason::FcyChange]),
        );
        tick("paused", true, WakeDecision::None);
        tick("green", false, urgent(vec![WakeReason::FcyChange]));
        tick("stopped", false, urgent(vec![WakeReason::PhaseChange]));
        tick("green", false, urgent(vec![WakeReason::PhaseChange]));
        tick("over", false, WakeDecision::None);
    }

    #[test]
    fn in_the_pit_lane_strategy_flips_and_the_approach_hold_but_urgent_events_and_our_stop_wake() {
        let urgent = |reasons| WakeDecision::Start {
            urgent: true,
            reasons,
        };
        // Lap 28, two laps from the projected stop
        let pit = |now_s| GateInput {
            now_s,
            in_pit_lane: true,
            ..dry_lap(28)
        };
        let mut gate = baseline_done_gate();
        // Leaving the box, the engine's call flips (box now, then stay out): no wake
        let flips = GateInput {
            immediate_strategy_flip: true,
            ..pit(2800.0)
        };
        assert_eq!(gate.evaluate(&flips, None), WakeDecision::None);
        let shift = GateInput {
            strategy_flip: true,
            ..pit(2801.0)
        };
        assert_eq!(gate.evaluate(&shift, None), WakeDecision::None);
        // Urgent events still wake
        let radio = GateInput {
            pilot_remark: Some("rears are gone".into()),
            ..pit(2802.0)
        };
        assert_eq!(
            gate.evaluate(&radio, None),
            urgent(vec![WakeReason::PilotRadio])
        );
        gate.mark_finished();
        let penalty = GateInput {
            penalties: 1,
            ..pit(2803.0)
        };
        assert_eq!(
            gate.evaluate(&penalty, None),
            urgent(vec![WakeReason::Penalty])
        );
        // Our stop waits for the wake in flight, not the cooldown
        let stopped = |now_s| GateInput {
            our_pit_stops: 1,
            penalties: 1,
            projected_stop_lap: Some(55),
            ..pit(now_s)
        };
        assert_eq!(
            gate.evaluate(&stopped(2810.0), None),
            WakeDecision::DeferCooldown
        );
        gate.mark_finished();
        assert_eq!(
            gate.evaluate(&stopped(2811.0), None),
            standard(vec![WakeReason::OurPitStopFinished])
        );
        gate.mark_finished();
        assert_eq!(gate.evaluate(&stopped(2820.0), None), WakeDecision::None);

        // The approaching stop waits for the pit exit (a drive-through doesn't count as our stop)
        let mut gate = baseline_done_gate();
        assert_eq!(gate.evaluate(&pit(2800.0), None), WakeDecision::None);
        let out = GateInput {
            now_s: 2830.0,
            ..dry_lap(28)
        };
        assert_eq!(
            gate.evaluate(&out, None),
            standard(vec![WakeReason::ApproachingStop])
        );
    }

    #[test]
    fn a_weather_tag_invalidation_covers_the_surprise_for_the_same_change() {
        let at = |now_s, rain_level, change_at: Option<f64>| GateInput {
            now_s,
            rain_level,
            weather_change_at: change_at,
            weather_forecast_surprising: true,
            weather_plan_surprising: true,
            ..dry_lap(10)
        };
        let mut gate = baseline_done_gate();
        let brief = brief_at(
            500.0,
            &at(500.0, 0, None),
            vec![InvalidateTag::RainLevelChange],
        );
        // Rain starts: the brief's tag wakes the analyst
        assert_eq!(
            gate.evaluate(&at(1000.0, 1, None), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
        gate.mark_finished();
        // The weather surprise for the same change follows: covered
        assert_eq!(
            gate.evaluate(&at(1091.0, 1, Some(1091.0)), Some(&brief)),
            WakeDecision::None
        );
        assert_eq!(
            gate.evaluate(&at(1300.0, 1, Some(1091.0)), Some(&brief)),
            WakeDecision::None
        );
        // A later change still surprises
        let brief = brief_at(1100.0, &at(1100.0, 1, None), vec![]);
        assert_eq!(
            gate.evaluate(&at(1500.0, 1, Some(1500.0)), Some(&brief)),
            standard(vec![WakeReason::WeatherSurprise])
        );
        // Without a weather tag's invalidation, the surprise wakes as before
        let mut gate = baseline_done_gate();
        assert_eq!(
            gate.evaluate(&at(1091.0, 1, Some(1091.0)), Some(&brief)),
            standard(vec![WakeReason::WeatherSurprise])
        );
    }

    #[test]
    fn drizzle_stopping_short_of_the_crossover_wakes_only_with_strategy_in_play() {
        let at = |now_s, wetness_step, rain_level, strategy_pressure| GateInput {
            now_s,
            wetness_step,
            rain_level,
            strategy_pressure,
            ..dry_lap(10)
        };
        let tags = || vec![InvalidateTag::RainLevelChange];
        let mut gate = baseline_done_gate();
        let brief = brief_at(900.0, &at(900.0, 1, 1, false), tags());
        assert_eq!(
            gate.evaluate(&at(993.0, 1, 0, false), Some(&brief)),
            WakeDecision::None
        );
        assert_eq!(
            gate.evaluate(&at(1100.0, 1, 0, false), Some(&brief)),
            WakeDecision::None
        );
        // The engine now disagrees with the brief: the change counts, at the weather cooldown
        assert_eq!(
            gate.evaluate(&at(1101.0, 1, 0, true), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
        // In the crossover it counts on its own
        let mut gate = baseline_done_gate();
        let brief = brief_at(900.0, &at(900.0, 2, 1, false), tags());
        assert_eq!(
            gate.evaluate(&at(993.0, 2, 0, false), Some(&brief)),
            standard(vec![WakeReason::BriefInvalidated])
        );
    }

    #[test]
    fn in_the_pit_lane_standard_reasons_wait_or_drop() {
        // Everything standard at once: a weather surprise that also fires the brief's tag, a
        // rival's surprise stop and the pit window opening
        let busy = |now_s, in_pit_lane| GateInput {
            now_s,
            in_pit_lane,
            rain_level: 1,
            weather_change_at: Some(500.0),
            weather_forecast_surprising: true,
            weather_plan_surprising: true,
            unexpected_rival_stop: Some(0.05),
            nearby_rival_stop: Some(0.05),
            in_pit_window: true,
            ..dry_lap(10)
        };
        let mut gate = baseline_done_gate();
        let brief = brief_at(100.0, &dry_lap(1), vec![InvalidateTag::RainLevelChange]);
        assert_eq!(
            gate.evaluate(&busy(1000.0, true), Some(&brief)),
            WakeDecision::None
        );
        // Out of the lane: the weather still counts, the one-tick rival stop and the window's
        // opening are gone
        let out = GateInput {
            unexpected_rival_stop: None,
            nearby_rival_stop: None,
            ..busy(1030.0, false)
        };
        assert_eq!(
            gate.evaluate(&out, Some(&brief)),
            standard(vec![
                WakeReason::WeatherSurprise,
                WakeReason::BriefInvalidated
            ])
        );

        // The race's first brief doesn't wait for the pit exit
        let mut gate = WakeGate::new(WakeConfig::default());
        let from_the_pits = GateInput {
            in_pit_lane: true,
            ..dry_lap(1)
        };
        assert_eq!(
            gate.evaluate(&from_the_pits, None),
            standard(vec![WakeReason::InitialBaseline])
        );
    }

    #[test]
    fn a_reason_queued_before_the_pit_lane_waits_for_its_exit_or_our_stop() {
        let at = |now_s, in_pit_lane, our_pit_stops| GateInput {
            now_s,
            in_pit_lane,
            our_pit_stops,
            ..dry_lap(2)
        };
        // A rival's surprise stop inside the cooldown, queued on track
        let queued = || {
            let mut gate = baseline_done_gate();
            let rival = GateInput {
                unexpected_rival_stop: Some(0.05),
                ..at(150.0, false, 0)
            };
            assert_eq!(gate.evaluate(&rival, None), WakeDecision::DeferCooldown);
            gate
        };
        let mut gate = queued();
        assert_eq!(
            gate.evaluate(&at(300.0, true, 0), None),
            WakeDecision::DeferCooldown
        );
        assert_eq!(
            gate.evaluate(&at(330.0, false, 0), None),
            standard(vec![WakeReason::RivalSurpriseStop])
        );

        // Our stop takes it along
        let mut gate = queued();
        assert_eq!(
            gate.evaluate(&at(170.0, true, 1), None),
            standard(vec![
                WakeReason::RivalSurpriseStop,
                WakeReason::OurPitStopFinished
            ])
        );

        // So does an urgent change
        let mut gate = queued();
        let urgent = GateInput {
            under_fcy: true,
            max_damage: 0.5,
            ..at(170.0, true, 0)
        };
        assert_eq!(
            gate.evaluate(&urgent, None),
            WakeDecision::Start {
                urgent: true,
                reasons: vec![
                    WakeReason::FcyChange,
                    WakeReason::Damage,
                    WakeReason::RivalSurpriseStop
                ]
            }
        );
    }

    #[test]
    fn only_a_wetness_change_at_the_crossover_skips_the_standard_cooldown() {
        for (from, to, fast) in [(5, 4, false), (4, 3, false), (3, 2, true), (3, 1, true)] {
            let at = |now_s, wetness_step| GateInput {
                now_s,
                wetness_step,
                rain_level: 1,
                ..dry_lap(2)
            };
            let mut gate = baseline_done_gate();
            let tags = vec![InvalidateTag::WetnessStepChange];
            let brief = brief_at(100.0, &at(100.0, from), tags);
            let expected = match fast {
                true => standard(vec![WakeReason::BriefInvalidated]),
                false => WakeDecision::DeferCooldown,
            };
            assert_eq!(
                gate.evaluate(&at(130.0, to), Some(&brief)),
                expected,
                "{from} to {to}"
            );
            if !fast {
                assert_eq!(
                    gate.evaluate(&at(280.0, to), Some(&brief)),
                    standard(vec![WakeReason::BriefInvalidated])
                );
            }
        }
    }

    #[test]
    fn boxing_this_lap_holds_the_weather_and_rivals_until_the_next_lap() {
        let boxing = |tags| BriefSnapshot {
            box_this_lap: true,
            ..brief_at(900.0, &dry_lap(10), tags)
        };
        let rain = || boxing(vec![InvalidateTag::RainLevelChange]);
        let busy = |now_s, lap| GateInput {
            now_s,
            rain_level: 1,
            weather_change_at: Some(950.0),
            weather_forecast_surprising: true,
            weather_plan_surprising: true,
            unexpected_rival_stop: Some(0.05),
            nearby_rival_stop: Some(0.05),
            ..dry_lap(lap)
        };
        let all = || {
            standard(vec![
                WakeReason::WeatherSurprise,
                WakeReason::RivalSurpriseStop,
                WakeReason::BriefInvalidated,
            ])
        };
        let mut gate = baseline_done_gate();
        assert_eq!(
            gate.evaluate(&busy(1000.0, 10), Some(&rain())),
            WakeDecision::None
        );
        // Still out on the next lap: they count again
        assert_eq!(gate.evaluate(&busy(1100.0, 11), Some(&rain())), all());

        // So they do with strategy in play
        let mut gate = baseline_done_gate();
        let pressure = GateInput {
            strategy_pressure: true,
            ..busy(1000.0, 10)
        };
        assert_eq!(gate.evaluate(&pressure, Some(&rain())), all());

        // The engine turning against the stop, a yellow and the pilot still wake
        let quiet = |now_s| GateInput {
            now_s,
            ..dry_lap(10)
        };
        for (input, reason) in [
            (
                GateInput {
                    immediate_strategy_flip: true,
                    ..quiet(1000.0)
                },
                WakeReason::StrategyFlipHeld,
            ),
            (
                GateInput {
                    under_fcy: true,
                    ..quiet(1000.0)
                },
                WakeReason::FcyChange,
            ),
            (
                GateInput {
                    pilot_remark: Some("rears are gone".into()),
                    ..quiet(1000.0)
                },
                WakeReason::PilotRadio,
            ),
        ] {
            let mut gate = baseline_done_gate();
            assert_eq!(
                gate.evaluate(&quiet(950.0), Some(&rain())),
                WakeDecision::None
            );
            assert_eq!(
                gate.evaluate(&input, Some(&rain())),
                WakeDecision::Start {
                    urgent: true,
                    reasons: vec![reason]
                }
            );
        }

        // A tag that isn't the weather's still invalidates the brief
        let mut gate = baseline_done_gate();
        let brief = boxing(vec![
            InvalidateTag::RainLevelChange,
            InvalidateTag::OurPitStop,
        ]);
        let stopped = GateInput {
            our_pit_stops: 1,
            rain_level: 1,
            ..quiet(1000.0)
        };
        assert_eq!(
            gate.evaluate(&quiet(950.0), Some(&brief)),
            WakeDecision::None
        );
        assert_eq!(
            gate.evaluate(&stopped, Some(&brief)),
            standard(vec![
                WakeReason::OurPitStopFinished,
                WakeReason::BriefInvalidated
            ])
        );
    }

    #[test]
    fn a_restart_starts_the_gate_over() {
        let mut gate = baseline_done_gate();
        assert_eq!(gate.evaluate(&dry_lap(30), None), WakeDecision::None);
        // Session time and lap go back: a new baseline at once, with no cooldown or old state
        assert_eq!(
            gate.evaluate(&dry_lap(1), None),
            standard(vec![WakeReason::InitialBaseline])
        );
    }
}
