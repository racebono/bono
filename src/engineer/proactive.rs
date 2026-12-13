//! When a change in the race earns an unasked radio call, and the call the analyst hands the
//! desktop to say (`ENGINEER_V2_PROACTIVE.md`, sections 1 and 2).
//!
//! Pure rules and types: nothing here waits, reads the database or talks to the model.

use super::{
    analyst::brief::{BriefCheckState, BriefValidationError, InvalidateTag},
    strategy::{
        LeadDelta, Move,
        search::{StopForecast, StrategySnapshot},
    },
    tool::call_text,
    weather::surprise::Surprise,
};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Most words a proactive call may take, so it stays terse and fits on a straight
pub const MAX_CALL_WORDS: usize = 40;

/// Characters a proactive call may not contain besides control characters: it's spoken as is,
/// so no markdown or symbols
const UNSPOKEN: [char; 4] = ['*', '#', '`', '/'];

/// The oldest a proactive call may get before it's dropped unsaid, in session or wall-clock
/// seconds
pub const MAX_CALL_AGE_S: f64 = 180.0;

/// The shortest and longest `after_seconds` deadline, in seconds
const AFTER_SECONDS: std::ops::RangeInclusive<f64> = 5.0..=MAX_CALL_AGE_S;

/// What counts as surprising or held, for the strategy engine's wakes, the analyst's wake gate and
/// the proactive calls alike. Starting defaults, to tune in evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct ProactiveThresholds {
    /// A weather change surprises when it was at least this unlikely under the forecast (0-1)...
    pub weather_forecast_min: f64,
    /// ...and at least this unlikely under the scenarios the plan was made with (0-1)
    pub weather_plan_min: f64,
    /// A rival's stop surprises when the strategy engine gave it less than this chance (0-1)
    pub rival_surprise_max_prob: f64,
    /// Races the current root must have simulated before a new leading move can hold within it
    pub flip_min_races: usize,
    /// Published snapshots in a row of the current root the new move must lead
    pub flip_min_snapshots: u32,
    /// A paired lead in places is clear past this many standard errors...
    pub lead_pos_z: f64,
    /// ...and this many places
    pub lead_pos_min: f64,
    /// A paired lead in time is clear past this many standard errors...
    pub lead_time_z: f64,
    /// ...and this many seconds
    pub lead_time_min_s: f64,
    /// Our projected next stop counts once this share of races (0-1) makes it...
    pub follows_min_share: f64,
    /// ...and it's at most this many laps away
    pub follows_action_laps: u32,
    /// A projected stop that moved at least this many laps (or changed compound) has shifted
    pub follows_min_lap_shift: u32,
    /// Re-roots in a row a shifted projected stop must hold for
    pub follows_min_restarts: u32,
}

impl Default for ProactiveThresholds {
    fn default() -> Self {
        Self {
            weather_forecast_min: 0.75,
            weather_plan_min: 0.85,
            rival_surprise_max_prob: 0.15,
            flip_min_races: 256,
            flip_min_snapshots: 2,
            lead_pos_z: 2.0,
            lead_pos_min: 0.15,
            lead_time_z: 2.0,
            lead_time_min_s: 2.0,
            follows_min_share: 0.6,
            follows_action_laps: 5,
            follows_min_lap_shift: 3,
            follows_min_restarts: 3,
        }
    }
}

impl ProactiveThresholds {
    /// Whether a weather change surprised both the forecast and the plan. A change the plan's
    /// scenarios didn't judge (`plan` is `None`) never does, nor does wetness alone (its forecast
    /// score is 0).
    pub fn weather_is_surprising(&self, s: &Surprise) -> bool {
        s.forecast >= self.weather_forecast_min
            && s.plan.is_some_and(|plan| plan >= self.weather_plan_min)
    }

    /// Whether a rival's stop, given this chance by the strategy engine, surprised it
    pub fn rival_stop_is_surprising(&self, prob: f64) -> bool {
        prob < self.rival_surprise_max_prob
    }

    /// Whether a paired lead stands clear of the noise, in places or in time. With no other call
    /// to compare against (`None`), the lead is the only one there is.
    pub fn lead_is_clear(&self, lead: Option<LeadDelta>) -> bool {
        let Some(lead) = lead else {
            return true;
        };
        (lead.pos_mean > self.lead_pos_z * lead.pos_se && lead.pos_mean >= self.lead_pos_min)
            || (lead.time_s_mean > self.lead_time_z * lead.time_s_se
                && lead.time_s_mean >= self.lead_time_min_s)
    }
}

/// How soon a proactive call must be said
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallPriority {
    /// Must act this lap: said at once anywhere on track, after the spotter and the pilot
    Urgent,
    /// Has time to wait for a straight long enough for it
    Normal,
}

/// When a proactive call stops being worth saying, written as a tag (`"pit_entry_this_lap"`,
/// `"end_of_lap"`, `"after_laps:2"`, `"after_seconds:45"`)
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CallDeadline {
    PitEntryThisLap,
    EndOfLap,
    /// Once our lap is this many past the call's (at least 1)
    AfterLaps(u32),
    /// Once this many seconds of session time have passed since the call's (5 to 180)
    AfterSeconds(f64),
}

impl CallDeadline {
    /// The deadline written as `text`, if it is one: an `after_seconds` out of range is brought
    /// into it
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "pit_entry_this_lap" => Self::PitEntryThisLap,
            "end_of_lap" => Self::EndOfLap,
            _ => {
                if let Some(laps) = text.strip_prefix("after_laps:") {
                    let laps: u32 = laps.parse().ok()?;
                    if laps == 0 {
                        return None;
                    }
                    return Some(Self::AfterLaps(laps));
                }
                let seconds: f64 = text.strip_prefix("after_seconds:")?.parse().ok()?;
                if !seconds.is_finite() || seconds <= 0.0 {
                    return None;
                }
                Self::AfterSeconds(seconds.clamp(*AFTER_SECONDS.start(), *AFTER_SECONDS.end()))
            }
        })
    }
}

impl fmt::Display for CallDeadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PitEntryThisLap => f.write_str("pit_entry_this_lap"),
            Self::EndOfLap => f.write_str("end_of_lap"),
            Self::AfterLaps(laps) => write!(f, "after_laps:{laps}"),
            Self::AfterSeconds(seconds) => write!(f, "after_seconds:{seconds}"),
        }
    }
}

impl TryFrom<String> for CallDeadline {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text).ok_or_else(|| format!("unknown deadline {text:?}"))
    }
}

impl From<CallDeadline> for String {
    fn from(deadline: CallDeadline) -> Self {
        deadline.to_string()
    }
}

/// A call the analyst proposes to say on the radio unprompted
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProactiveCallCandidate {
    /// One line of plain speech in the pilot's language: no markdown or symbols, at most
    /// [`MAX_CALL_WORDS`] words
    pub text: String,
    /// The pilot's language, as two letters
    pub lang: String,
    pub priority: CallPriority,
    pub deadline: CallDeadline,
    /// What makes it stale before its deadline, as for the brief
    #[serde(default)]
    pub invalidate_when: Vec<InvalidateTag>,
}

impl ProactiveCallCandidate {
    /// Checks the call can be spoken as is. A bad call is dropped on its own: the brief that came
    /// with it can still be published.
    pub fn validate(&self) -> Result<(), BriefValidationError> {
        if self.text.trim().is_empty() {
            return Err(BriefValidationError::EmptyProactiveCall);
        }
        if let Some(c) = (self.text.chars()).find(|c| c.is_control() || UNSPOKEN.contains(c)) {
            return Err(BriefValidationError::UnspokenCharacter(c));
        }
        let words = self.text.split_whitespace().count();
        if words > MAX_CALL_WORDS {
            return Err(BriefValidationError::ProactiveCallTooLong(words));
        }
        Ok(())
    }
}

/// A call on its way to the radio: the analyst's candidate and the race it was written for
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedCall {
    /// Counts up through the race, to match its outcome to it
    pub id: u64,
    pub candidate: ProactiveCallCandidate,
    /// The race when the wake's digest was built, to check its deadline and tags against
    pub baseline: BriefCheckState,
    pub baseline_session_time_s: f64,
    /// The strategy engine's leading call it follows (see `call_text`), when it says to follow
    /// the engine on a flip: dropped once the engine leads with another
    pub strategy_move_id: Option<String>,
    /// The recording's epoch it was written in
    pub epoch: i64,
}

/// What became of a proactive call
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallStatus {
    Pending,
    /// It started playing
    Played,
    /// It was dropped before it started
    Dropped,
}

impl CallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Played => "played",
            Self::Dropped => "dropped",
        }
    }
}

/// A proactive call's outcome, reported back to the analyst
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallOutcome {
    pub id: u64,
    pub status: CallStatus,
}

/// A change in the strategy engine's preferred plan that held
#[derive(Clone, Debug, PartialEq)]
pub enum FlipKind {
    /// A different call this lap (see `call_text`): boxing now, or staying out after all
    ImmediateMove(String),
    /// Staying out still leads, but our next stop moved: to this lap, on this compound (lower
    /// case)
    FollowsShift { lap_median: u32, compound: String },
}

/// Watches the strategy engine's snapshots for a change in the preferred plan that held, against
/// the plan last committed to (the one the brief covers). Two speeds: a different call this lap
/// holds within one root, fast enough to beat pit entry; a shifted next stop while staying out
/// must hold across re-roots.
pub struct StrategyFlipTracker {
    thresholds: ProactiveThresholds,
    /// The call the brief covers: until there's one, the first leading call seen
    committed_move: Option<String>,
    /// Its projected next stop: compound (lower case) and lap
    committed_follows: Option<(String, u32)>,
    /// The current root's leading call
    root: Option<RootLead>,
    /// A shifted next stop, and the re-roots it held for
    shift: Option<Shift>,
    /// The flip last reported, not reported again until the next commit
    fired: Option<FlipKind>,
}

/// One root's leading call and how many of its snapshots in a row it led
struct RootLead {
    at_s: f64,
    /// Races the root had simulated at the last snapshot counted
    races: usize,
    call: String,
    snapshots: u32,
}

/// A shifted projected stop, and the roots it held for
struct Shift {
    compound: String,
    lap: u32,
    root_s: f64,
    restarts: u32,
}

impl StrategyFlipTracker {
    pub fn new(thresholds: ProactiveThresholds) -> Self {
        Self {
            thresholds,
            committed_move: None,
            committed_follows: None,
            root: None,
            shift: None,
            fired: None,
        }
    }

    /// Forgets everything, for a new race
    pub fn reset(&mut self) {
        *self = Self::new(self.thresholds.clone());
    }

    /// The call the brief covers (see `call_text`), once there is one
    pub fn committed_move(&self) -> Option<&str> {
        self.committed_move.as_deref()
    }

    /// The brief now covers `move_id` (see `call_text`) and its projected next stop: flips are
    /// counted from them
    pub fn commit(&mut self, move_id: Option<String>, follows: Option<&StopForecast>) {
        self.committed_move = move_id;
        self.committed_follows =
            follows.map(|stop| (stop.compound.name.to_lowercase(), stop.lap_median));
        self.shift = None;
        self.fired = None;
    }

    /// The flip `snap` shows against the committed plan, once it has held; each is reported once
    /// until the next commit. With nothing committed yet, `snap`'s plan is committed instead.
    /// `current_lap`: our car's lap.
    pub fn observe(&mut self, current_lap: u32, snap: &StrategySnapshot) -> Option<FlipKind> {
        let top = snap.plans.first()?;
        let call = call_text(&top.r#move);
        // How many of the root's snapshots in a row the call led, each snapshot counted once
        match &mut self.root {
            Some(root) if root.at_s == snap.at_s && root.call == call => {
                if snap.races_simulated > root.races {
                    root.races = snap.races_simulated;
                    root.snapshots += 1;
                }
            }
            _ => {
                self.root = Some(RootLead {
                    at_s: snap.at_s,
                    races: snap.races_simulated,
                    call: call.clone(),
                    snapshots: 1,
                })
            }
        }
        // The first plans seen are the baseline the race's first brief covers
        let Some(committed) = &self.committed_move else {
            self.commit(Some(call), top.follows.as_ref());
            return None;
        };
        let t = &self.thresholds;

        // A different call this lap
        if call != *committed {
            self.shift = None;
            let snapshots = self.root.as_ref().map_or(0, |root| root.snapshots);
            let held = top.held_for >= 2
                || (snap.races_simulated >= t.flip_min_races && snapshots >= t.flip_min_snapshots);
            if !held || !t.lead_is_clear(top.lead_over_distinct_call) {
                return None;
            }
            return self.fire(FlipKind::ImmediateMove(call));
        }

        // Staying out still leads: has our next stop shifted, soon?
        let near = (top.r#move == Move::StayOut)
            .then_some(top.follows.as_ref())
            .flatten()
            .filter(|stop| {
                stop.share >= t.follows_min_share
                    && stop.lap_median <= current_lap + t.follows_action_laps
            });
        let Some(stop) = near else {
            self.shift = None;
            return None;
        };
        let compound = stop.compound.name.to_lowercase();
        let moved = |c: &str, lap: u32| {
            c != compound || stop.lap_median.abs_diff(lap) >= t.follows_min_lap_shift
        };
        if (self.committed_follows.as_ref()).is_some_and(|(c, lap)| !moved(c, *lap)) {
            self.shift = None;
            return None;
        }
        let restarts = match &mut self.shift {
            Some(shift) if !moved(&shift.compound, shift.lap) => {
                if shift.root_s != snap.at_s {
                    shift.root_s = snap.at_s;
                    shift.restarts += 1;
                }
                shift.lap = stop.lap_median;
                shift.restarts
            }
            _ => {
                self.shift = Some(Shift {
                    compound: compound.clone(),
                    lap: stop.lap_median,
                    root_s: snap.at_s,
                    restarts: 1,
                });
                1
            }
        };
        if restarts < t.follows_min_restarts {
            return None;
        }
        self.fire(FlipKind::FollowsShift {
            lap_median: stop.lap_median,
            compound,
        })
    }

    /// `flip`, unless it's the one last reported: a shifted stop that only moved by a lap counts
    /// as the same
    fn fire(&mut self, flip: FlipKind) -> Option<FlipKind> {
        let same = match (&self.fired, &flip) {
            (
                Some(FlipKind::FollowsShift {
                    lap_median: a,
                    compound: x,
                }),
                FlipKind::FollowsShift {
                    lap_median: b,
                    compound: y,
                },
            ) => x == y && a.abs_diff(*b) < self.thresholds.follows_min_lap_shift,
            (fired, flip) => fired.as_ref() == Some(flip),
        };
        if same {
            return None;
        }
        self.fired = Some(flip.clone());
        Some(flip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::{
        strategy::{
            Compound, FuelTarget, PitServiceChoice, WakeEvent,
            search::{Expected, PlanSummary},
        },
        weather::surprise::Change,
    };

    fn surprise(forecast: f64, plan: Option<f64>, change: Change) -> Surprise {
        Surprise {
            forecast,
            plan,
            label: String::new(),
            at: 0.0,
            change,
        }
    }

    #[test]
    fn weather_surprise_requires_both_scores_and_ignores_none_plan() {
        let t = ProactiveThresholds::default();
        let rain = |forecast, plan| {
            t.weather_is_surprising(&surprise(forecast, plan, Change::RainStarted))
        };
        assert!(rain(0.75, Some(0.85)));
        assert!(!rain(0.74, Some(0.95)));
        assert!(!rain(0.95, Some(0.84)));
        assert!(!rain(0.95, None));
        assert!(!t.weather_is_surprising(&surprise(0.0, Some(0.99), Change::Wetter)));
        assert!(t.rival_stop_is_surprising(0.14));
        assert!(!t.rival_stop_is_surprising(0.15));
    }

    fn delta(pos_mean: f64, pos_se: f64, time_s_mean: f64, time_s_se: f64) -> LeadDelta {
        LeadDelta {
            pos_mean,
            pos_se,
            time_s_mean,
            time_s_se,
        }
    }

    #[test]
    fn lead_is_clear_checks_2sigma_and_allows_forced_none() {
        let t = ProactiveThresholds::default();
        assert!(t.lead_is_clear(None));
        assert!(t.lead_is_clear(Some(delta(0.20, 0.08, 0.0, 0.0))));
        assert!(!t.lead_is_clear(Some(delta(0.14, 0.01, 0.0, 0.0))));
        assert!(t.lead_is_clear(Some(delta(0.0, 0.0, 2.5, 1.0))));
        assert!(!t.lead_is_clear(Some(delta(0.0, 0.0, 2.5, 1.5))));
    }

    #[test]
    fn deadline_round_trips_and_validates() {
        for text in [
            "pit_entry_this_lap",
            "end_of_lap",
            "after_laps:2",
            "after_seconds:45",
        ] {
            let deadline = CallDeadline::parse(text).unwrap();
            assert_eq!(deadline.to_string(), text);
            let json = serde_json::to_string(&deadline).unwrap();
            assert_eq!(
                serde_json::from_str::<CallDeadline>(&json).unwrap(),
                deadline
            );
        }
        assert_eq!(
            CallDeadline::parse("after_laps:2"),
            Some(CallDeadline::AfterLaps(2))
        );
        assert_eq!(
            CallDeadline::parse("after_seconds:45"),
            Some(CallDeadline::AfterSeconds(45.0))
        );
        for bad in [
            "after_laps:0",
            "after_seconds:0",
            "after_seconds:-3",
            "after_seconds:NaN",
            "after_seconds:inf",
            "unknown",
        ] {
            assert_eq!(CallDeadline::parse(bad), None, "{bad}");
        }
        assert!(serde_json::from_str::<CallDeadline>("\"unknown\"").is_err());
        assert_eq!(
            CallDeadline::parse("after_seconds:2"),
            Some(CallDeadline::AfterSeconds(5.0))
        );
        assert_eq!(
            CallDeadline::parse("after_seconds:500"),
            Some(CallDeadline::AfterSeconds(180.0))
        );
    }

    fn candidate(text: &str) -> ProactiveCallCandidate {
        ProactiveCallCandidate {
            text: text.into(),
            lang: "en".into(),
            priority: CallPriority::Normal,
            deadline: CallDeadline::EndOfLap,
            invalidate_when: vec![],
        }
    }

    #[test]
    fn candidate_validate_rejects_empty_markdown_and_overlong() {
        assert_eq!(
            candidate("  ").validate(),
            Err(BriefValidationError::EmptyProactiveCall)
        );
        assert_eq!(
            candidate("Box **now**").validate(),
            Err(BriefValidationError::UnspokenCharacter('*'))
        );
        assert_eq!(
            candidate("Box now\nfor wets").validate(),
            Err(BriefValidationError::UnspokenCharacter('\n'))
        );
        let words = |n: usize| vec!["word"; n].join(" ");
        assert_eq!(
            candidate(&words(41)).validate(),
            Err(BriefValidationError::ProactiveCallTooLong(41))
        );
        assert_eq!(candidate(&words(40)).validate(), Ok(()));

        let json = r#"{"text":"Box this lap","lang":"en","priority":"urgent",
            "deadline":"pit_entry_this_lap","invalidate_when":["fcy_ends"]}"#;
        let call: ProactiveCallCandidate = serde_json::from_str(json).unwrap();
        assert_eq!(call.priority, CallPriority::Urgent);
        assert_eq!(call.deadline, CallDeadline::PitEntryThisLap);
        assert_eq!(call.invalidate_when, [InvalidateTag::FcyEnds]);
    }

    fn stop(lap_median: u32, compound: &str, share: f64) -> StopForecast {
        StopForecast {
            share,
            lap_p10: lap_median.saturating_sub(1),
            lap_median,
            lap_p90: lap_median + 1,
            compound: Compound::from_name(compound),
            compound_share: 1.0,
        }
    }

    fn plan(
        r#move: Move,
        held_for: u32,
        lead: Option<LeadDelta>,
        follows: Option<StopForecast>,
    ) -> PlanSummary {
        PlanSummary {
            r#move,
            rank: 1,
            expected: Expected {
                races: 64,
                pos_mean: 3.0,
                pos_p10: 2.0,
                pos_p90: 4.0,
                laps_mean: 40.0,
                time_s_mean: 3600.0,
                time_s_p10: 3590.0,
                time_s_p90: 3610.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: lead,
            lead_over_distinct_call: lead,
            held_for,
            hinges_on: vec![],
            follows,
            outlap_traffic: None,
        }
    }

    fn snap(at_s: f64, races_simulated: usize, top: PlanSummary) -> StrategySnapshot {
        StrategySnapshot {
            at_s,
            wake_event: WakeEvent::LapFinished,
            races_simulated,
            moves_evaluated: 2,
            plans: vec![top],
            rivals: vec![],
        }
    }

    fn box_now(compound: &str, fuel: FuelTarget) -> Move {
        Move::BoxNow(PitServiceChoice::new_set(
            Compound::from_name(compound),
            fuel,
        ))
    }

    fn wets() -> Move {
        box_now("Wet", FuelTarget::ToFlag)
    }

    const CLEAR: Option<LeadDelta> = Some(LeadDelta {
        pos_mean: 0.0,
        pos_se: 0.0,
        time_s_mean: 4.5,
        time_s_se: 0.4,
    });

    /// A new root at 100 s with `top` leading for one restart, observed at 64, 128, ... races:
    /// what the tracker reports at each
    fn converge(
        tracker: &mut StrategyFlipTracker,
        top: &Move,
        lead: Option<LeadDelta>,
    ) -> Vec<bool> {
        (1..=5)
            .map(|n| {
                let s = snap(100.0, 64 * n, plan(top.clone(), 1, lead, None));
                tracker.observe(10, &s).is_some()
            })
            .collect()
    }

    #[test]
    fn tracker_track1_converges_within_one_root_for_box_now_and_stay_out_cancel() {
        let mut tracker = StrategyFlipTracker::new(ProactiveThresholds::default());
        // The first plans seen are committed: they don't flip from anything
        assert_eq!(
            tracker.observe(10, &snap(90.0, 512, plan(wets(), 3, CLEAR, None))),
            None
        );
        assert_eq!(
            tracker.observe(10, &snap(90.0, 576, plan(wets(), 3, CLEAR, None))),
            None
        );
        assert!(tracker.observe(10, &snap(95.0, 64, plan(Move::StayOut, 2, CLEAR, None))).is_some());

        tracker.commit(Some(call_text(&Move::StayOut)), None);
        // 64, 128, 192: too few races; 256 after 4 snapshots in a row: fires, once
        assert_eq!(
            converge(&mut tracker, &wets(), CLEAR),
            [false, false, false, true, false]
        );

        // Cancelling a committed box back to staying out
        let mut cancel = StrategyFlipTracker::new(ProactiveThresholds::default());
        cancel.commit(Some(call_text(&wets())), None);
        let fired = (1..=5)
            .map(|n| {
                let s = snap(200.0, 64 * n, plan(Move::StayOut, 1, CLEAR, None));
                cancel.observe(10, &s)
            })
            .collect::<Vec<_>>();
        assert_eq!(fired[3], Some(FlipKind::ImmediateMove("stay out".into())));

        // A first look already past 256 races needs a second snapshot
        let mut late = StrategyFlipTracker::new(ProactiveThresholds::default());
        late.commit(Some(call_text(&Move::StayOut)), None);
        assert_eq!(
            late.observe(10, &snap(300.0, 320, plan(wets(), 1, CLEAR, None))),
            None
        );
        // The same snapshot read again doesn't count twice
        assert_eq!(
            late.observe(10, &snap(300.0, 320, plan(wets(), 1, CLEAR, None))),
            None
        );
        assert!(
            late.observe(10, &snap(300.0, 384, plan(wets(), 1, CLEAR, None)))
                .is_some()
        );

        // Held across a re-root is enough on its own
        let mut held = StrategyFlipTracker::new(ProactiveThresholds::default());
        held.commit(Some(call_text(&Move::StayOut)), None);
        assert!(
            held.observe(10, &snap(400.0, 64, plan(wets(), 2, CLEAR, None)))
                .is_some()
        );

        // A lead within the noise never fires
        let mut noisy = StrategyFlipTracker::new(ProactiveThresholds::default());
        noisy.commit(Some(call_text(&Move::StayOut)), None);
        let noise = Some(delta(0.0, 0.0, 1.0, 0.8));
        assert_eq!(converge(&mut noisy, &wets(), noise), [false; 5]);

        // A fuel-only change isn't a flip
        let mut fuel = StrategyFlipTracker::new(ProactiveThresholds::default());
        fuel.commit(Some(call_text(&box_now("Medium", FuelTarget::Full))), None);
        let shorter = box_now("Medium", FuelTarget::ShortFillLaps(8.0));
        assert_eq!(converge(&mut fuel, &shorter, CLEAR), [false; 5]);
    }

    #[test]
    fn tracker_track2_fires_on_near_term_follows_shift_held_for_three_restarts() {
        let staying = |follows| plan(Move::StayOut, 5, CLEAR, Some(follows));
        let tracker = || {
            let mut tracker = StrategyFlipTracker::new(ProactiveThresholds::default());
            tracker.commit(Some("stay out".into()), Some(&stop(22, "Medium", 0.9)));
            tracker
        };

        let mut wet_soon = tracker();
        assert_eq!(
            wet_soon.observe(12, &snap(1200.0, 256, staying(stop(15, "Wet", 0.85)))),
            None
        );
        // The same root again isn't a restart
        assert_eq!(
            wet_soon.observe(12, &snap(1200.0, 320, staying(stop(15, "Wet", 0.85)))),
            None
        );
        assert_eq!(
            wet_soon.observe(12, &snap(1300.0, 64, staying(stop(15, "Wet", 0.85)))),
            None
        );
        assert_eq!(
            wet_soon.observe(12, &snap(1400.0, 64, staying(stop(15, "Wet", 0.85)))),
            Some(FlipKind::FollowsShift {
                lap_median: 15,
                compound: "wet".into()
            })
        );
        // Reported once
        assert_eq!(
            wet_soon.observe(13, &snap(1500.0, 64, staying(stop(15, "Wet", 0.85)))),
            None
        );

        // Too far off, too few races, or two laps' jitter on the same compound: quiet
        let quiet = |mut tracker: StrategyFlipTracker, lap: u32, follows: StopForecast| {
            (0..4)
                .map(|n| {
                    tracker.observe(
                        lap,
                        &snap(1200.0 + 100.0 * n as f64, 64, staying(follows.clone())),
                    )
                })
                .all(|flip| flip.is_none())
        };
        assert!(quiet(tracker(), 12, stop(19, "Medium", 0.9)));
        assert!(quiet(tracker(), 12, stop(15, "Wet", 0.4)));
        let mut jitter = StrategyFlipTracker::new(ProactiveThresholds::default());
        jitter.commit(Some("stay out".into()), Some(&stop(15, "Wet", 0.9)));
        assert!(quiet(jitter, 12, stop(17, "Wet", 0.9)));
        // Three laps on the same compound is a shift
        let mut later = StrategyFlipTracker::new(ProactiveThresholds::default());
        later.commit(Some("stay out".into()), Some(&stop(15, "Wet", 0.9)));
        let flips: Vec<_> = (0..3)
            .map(|n| {
                let follows = staying(stop(12, "Wet", 0.9));
                later.observe(10, &snap(1200.0 + 100.0 * n as f64, 64, follows))
            })
            .collect();
        assert_eq!(
            flips,
            [
                None,
                None,
                Some(FlipKind::FollowsShift {
                    lap_median: 12,
                    compound: "wet".into()
                })
            ]
        );
    }
}
