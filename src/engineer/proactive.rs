//! When a change in the race earns an unasked radio call, and the call the analyst hands the
//! desktop to say.
//!
//! Pure rules and types: nothing here waits, reads the database or talks to the model.

use super::{
    strategy::{
        LeadDelta, Move,
        search::{StopForecast, StopTyreAction, StrategySnapshot},
        worker::SETTLE_RACES,
    },
    tool::{call_boxes_now, call_text},
    weather::surprise::Surprise,
};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The parts of the race that proactive call invalidation tags are checked against
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CallCheckState {
    /// Our car's lap
    pub lap: u32,
    pub under_fcy: bool,
    /// Our car's completed pit stops
    pub pit_stops: u32,
    /// LMU's wetness step (an index into `weather::STEPS`)
    pub wetness_step: u8,
    /// The plugin's rain level (an index into `weather::LEVELS`)
    pub rain_level: u8,
}

/// A change in the race that makes a queued proactive call stale, written as a tag
/// (`"fcy_ends"`, `"after_laps:3"`)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum InvalidateTag {
    FcyEnds,
    FcyStarts,
    OurPitStop,
    WetnessStepChange,
    RainLevelChange,
    /// This many laps after the call's baseline (at least 1)
    AfterLaps(u32),
}

impl InvalidateTag {
    /// The tag written as `text`, if it is one
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "fcy_ends" => Self::FcyEnds,
            "fcy_starts" => Self::FcyStarts,
            "our_pit_stop" => Self::OurPitStop,
            "wetness_step_change" => Self::WetnessStepChange,
            "rain_level_change" => Self::RainLevelChange,
            _ => {
                let laps: u32 = text.strip_prefix("after_laps:")?.parse().ok()?;
                if laps == 0 {
                    return None;
                }
                Self::AfterLaps(laps)
            }
        })
    }

    /// Whether the race differs this way between `baseline` and `now`
    pub(crate) fn fired(self, baseline: &CallCheckState, now: &CallCheckState) -> bool {
        match self {
            Self::FcyEnds => baseline.under_fcy && !now.under_fcy,
            Self::FcyStarts => !baseline.under_fcy && now.under_fcy,
            Self::OurPitStop => now.pit_stops != baseline.pit_stops,
            Self::WetnessStepChange => now.wetness_step != baseline.wetness_step,
            Self::RainLevelChange => now.rain_level != baseline.rain_level,
            Self::AfterLaps(laps) => now.lap >= baseline.lap.saturating_add(laps),
        }
    }
}

impl fmt::Display for InvalidateTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FcyEnds => f.write_str("fcy_ends"),
            Self::FcyStarts => f.write_str("fcy_starts"),
            Self::OurPitStop => f.write_str("our_pit_stop"),
            Self::WetnessStepChange => f.write_str("wetness_step_change"),
            Self::RainLevelChange => f.write_str("rain_level_change"),
            Self::AfterLaps(laps) => write!(f, "after_laps:{laps}"),
        }
    }
}

impl TryFrom<String> for InvalidateTag {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text).ok_or_else(|| format!("unknown invalidate_when tag {text:?}"))
    }
}

impl From<InvalidateTag> for String {
    fn from(tag: InvalidateTag) -> Self {
        tag.to_string()
    }
}

/// Why a proactive call candidate can't be spoken as written
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub enum CallValidationError {
    EmptyProactiveCall,
    /// The proactive call contains this character, which can't be spoken
    UnspokenCharacter(char),
    /// The proactive call takes this many words, more than [`MAX_CALL_WORDS`]
    ProactiveCallTooLong(usize),
}

#[cfg(test)]
impl fmt::Display for CallValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyProactiveCall => f.write_str("the proactive call has no text"),
            Self::UnspokenCharacter(c) => {
                write!(
                    f,
                    "the proactive call contains {c:?}, which can't be spoken"
                )
            }
            Self::ProactiveCallTooLong(words) => write!(
                f,
                "the proactive call takes {words} words, more than {MAX_CALL_WORDS}"
            ),
        }
    }
}

#[cfg(test)]
impl std::error::Error for CallValidationError {}

/// Most words a proactive call may take, so it stays terse and fits on a straight
#[cfg(test)]
pub const MAX_CALL_WORDS: usize = 40;

/// Characters a proactive call may not contain besides control characters: it's spoken as is,
/// so no markdown or symbols
#[cfg(test)]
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
    /// Races the current root must have simulated before a new leading move can hold within it
    pub flip_min_races: usize,
    /// Published snapshots in a row of the current root the new move must lead, unless the root has
    /// run `SETTLE_RACES` or we can't stay out: then one is enough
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

    /// Whether a paired lead stands clear of the noise, in places or in time. With no other call
    /// to compare against (`None`), the lead is the only one there is.
    pub fn lead_is_clear(&self, lead: Option<LeadDelta>) -> bool {
        let Some(lead) = lead else {
            return true;
        };
        (lead.pos_mean > self.lead_pos_z * lead.pos_se && lead.pos_mean >= self.lead_pos_min)
            || (lead.pos_mean >= 0.0
                && lead.time_s_mean > self.lead_time_z * lead.time_s_se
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

#[cfg(test)]
impl ProactiveCallCandidate {
    /// Checks the call can be spoken as is.
    pub fn validate(&self) -> Result<(), CallValidationError> {
        if self.text.trim().is_empty() {
            return Err(CallValidationError::EmptyProactiveCall);
        }
        if let Some(c) = (self.text.chars()).find(|c| c.is_control() || UNSPOKEN.contains(c)) {
            return Err(CallValidationError::UnspokenCharacter(c));
        }
        let words = self.text.split_whitespace().count();
        if words > MAX_CALL_WORDS {
            return Err(CallValidationError::ProactiveCallTooLong(words));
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
    /// The race when the call was built, to check its deadline and tags against
    pub baseline: CallCheckState,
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
    /// It started playing
    Played,
    /// It was dropped before it started
    Dropped,
}

impl CallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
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
    /// When `committed_move` boxes now, whether it leaves on wet tyres
    committed_wets: Option<bool>,
    /// Its projected next stop: compound (lower case) and lap
    committed_follows: Option<(String, u32)>,
    /// The current root's leading call
    root: Option<RootLead>,
    /// A shifted next stop, and the re-roots it held for
    shift: Option<Shift>,
    /// The flip last reported, not reported again until the next commit
    fired: Option<FlipKind>,
    /// When `fired` is an immediate box now, whether it leaves on wet tyres
    fired_wets: Option<bool>,
}

/// One root's leading call and how many of its snapshots in a row it led
struct RootLead {
    at_s: f64,
    /// Races the root had simulated at the last snapshot counted
    races: usize,
    call: String,
    leaves_on_wets: Option<bool>,
    snapshots: u32,
    /// Snapshots in a row on this root where any box now led
    box_snapshots: u32,
    /// Snapshots in a row on this root where a box now of the same tyre kind led
    kind_snapshots: u32,
}

/// A shifted projected stop, and the roots it held for
struct Shift {
    compound: String,
    lap: u32,
    root_s: f64,
    restarts: u32,
}

/// Whether a move call string represents staying out on track (either push or fuel-saving).
fn call_stays_out(call: &str) -> bool {
    call == "stay out" || call.starts_with("stay out save:")
}

/// Whether two immediate-move call strings represent the same lap-level decision (treating plain
/// `"stay out"` and `"stay out save: ..."` as equivalent stay-out calls so transitions between
/// them fall through to `FollowsShift` instead of firing spurious `ImmediateMove` flips).
fn same_immediate_call(a: &str, b: &str) -> bool {
    a == b || (call_stays_out(a) && call_stays_out(b))
}

/// Stable comparison key for a projected next stop's tyre plan: `"keep"` for fuel-only stops,
/// or the lowercase compound name when changing tyres.
fn follows_key(stop: &StopForecast) -> String {
    match stop.tyre_action {
        StopTyreAction::Keep => "keep".into(),
        StopTyreAction::FullSet | StopTyreAction::Partial => stop.compound.name.to_lowercase(),
    }
}

impl StrategyFlipTracker {
    pub fn new(thresholds: ProactiveThresholds) -> Self {
        Self {
            thresholds,
            committed_move: None,
            committed_wets: None,
            committed_follows: None,
            root: None,
            shift: None,
            fired: None,
            fired_wets: None,
        }
    }

    /// Forgets everything, for a new race
    pub fn reset(&mut self) {
        *self = Self::new(self.thresholds.clone());
    }

    /// The controller now covers `move_id` (see `call_text`), whether it leaves on wets (`leaves_on_wets`),
    /// and its projected next stop: flips are counted from them
    pub fn commit(
        &mut self,
        move_id: Option<String>,
        leaves_on_wets: Option<bool>,
        follows: Option<&StopForecast>,
    ) {
        self.committed_move = move_id;
        self.committed_wets = leaves_on_wets;
        self.committed_follows = follows.map(|stop| (follows_key(stop), stop.lap_median));
        self.shift = None;
        self.fired = None;
        self.fired_wets = None;
    }

    /// Evaluates a fresh-lap `BoxNow` snapshot as a new flip from `"stay out"` without discarding
    /// the prior lap's box commitment if the snapshot has not yet held or cleared lead thresholds
    /// (preserving `CancelStop` if a subsequent settled `StayOut` wins instead).
    pub fn observe_reissue_box(
        &mut self,
        current_lap: u32,
        snap: &StrategySnapshot,
    ) -> Option<FlipKind> {
        let prev_move = self.committed_move.replace("stay out".into());
        let prev_wets = self.committed_wets.take();
        let prev_follows = self.committed_follows.take();
        let prev_fired = self.fired.take();
        let prev_fired_wets = self.fired_wets.take();
        let flip = self.observe(current_lap, snap);
        if flip.is_none() {
            self.committed_move = prev_move;
            self.committed_wets = prev_wets;
            self.committed_follows = prev_follows;
            self.fired = prev_fired;
            self.fired_wets = prev_fired_wets;
        }
        flip
    }

    /// Seeds `committed_follows` from the first settled `StayOut` stop forecast when the tracker
    /// was pre-committed to `"stay out"` with no forecast yet, preventing an unchanged projected
    /// stop from firing a spurious `FollowsShift` 4–5 laps out.
    pub fn seed_follows_if_unset(&mut self, follows: Option<&StopForecast>) {
        if self.committed_move.as_deref().is_some_and(call_stays_out)
            && self.committed_follows.is_none()
            && let Some(stop) = follows
            && stop.share >= self.thresholds.follows_min_share
        {
            self.committed_follows = Some((follows_key(stop), stop.lap_median));
        }
    }

    /// The flip `snap` shows against the committed plan, once it has held; each is reported once
    /// until the next commit. With nothing committed yet, `snap`'s plan is committed instead.
    /// `current_lap`: our car's lap.
    pub fn observe(&mut self, current_lap: u32, snap: &StrategySnapshot) -> Option<FlipKind> {
        let top = snap.plans.first()?;
        let call = call_text(&top.r#move);
        let boxes = matches!(top.r#move, Move::BoxNow(_));
        let wets = top.leaves_on_wets.filter(|_| boxes);
        // How many of the root's snapshots in a row the call (and boxing / tyre kind) led, each
        // snapshot counted once
        match &mut self.root {
            Some(root) if root.at_s == snap.at_s => {
                if snap.races_simulated > root.races {
                    root.races = snap.races_simulated;
                    root.snapshots = if same_immediate_call(&root.call, &call) {
                        root.snapshots + 1
                    } else {
                        1
                    };
                    root.box_snapshots = if boxes { root.box_snapshots + 1 } else { 0 };
                    root.kind_snapshots = match wets {
                        Some(_) if root.leaves_on_wets == wets => root.kind_snapshots + 1,
                        Some(_) => 1,
                        None => 0,
                    };
                    root.call = call.clone();
                    root.leaves_on_wets = wets;
                } else if !same_immediate_call(&root.call, &call) {
                    *root = RootLead {
                        at_s: snap.at_s,
                        races: snap.races_simulated,
                        call: call.clone(),
                        leaves_on_wets: wets,
                        snapshots: 1,
                        box_snapshots: u32::from(boxes),
                        kind_snapshots: u32::from(wets.is_some()),
                    };
                }
            }
            _ => {
                self.root = Some(RootLead {
                    at_s: snap.at_s,
                    races: snap.races_simulated,
                    call: call.clone(),
                    leaves_on_wets: wets,
                    snapshots: 1,
                    box_snapshots: u32::from(boxes),
                    kind_snapshots: u32::from(wets.is_some()),
                });
            }
        }
        // The first plans seen are the baseline the race's first brief covers
        let Some(committed) = &self.committed_move else {
            self.commit(Some(call), wets, top.follows.as_ref());
            return None;
        };
        let t = &self.thresholds;

        // A different call this lap
        if !same_immediate_call(&call, committed) {
            self.shift = None;
            // A flip to boxing only has to beat staying out, however close the tyres to fit are.
            // Once we box, by the brief or the flip last reported, a wet/dry switch only has to
            // beat the other kind, while same-kind tyres must lead clearly.
            let (known, known_wets) = match &self.fired {
                Some(FlipKind::ImmediateMove(call)) => (call.as_str(), self.fired_wets),
                _ => (committed.as_str(), self.committed_wets),
            };
            let to_box = boxes && !call_boxes_now(known);
            let kind_flip = boxes
                && call_boxes_now(known)
                && known_wets.is_some()
                && wets.is_some()
                && known_wets != wets;
            let must_box = to_box && top.lead_over_stay_out.is_none();
            let lead = if to_box {
                top.lead_over_stay_out
            } else if kind_flip {
                top.lead_over_other_kind
            } else {
                top.lead_over_distinct_call
            };
            let snapshots = self.root.as_ref().map_or(0, |root| {
                if to_box {
                    root.box_snapshots
                } else if kind_flip {
                    root.kind_snapshots
                } else {
                    root.snapshots
                }
            });
            let lead_clear = t.lead_is_clear(lead);
            let held = (top.held_for >= 2 && lead_clear)
                || must_box
                || snap.races_simulated >= SETTLE_RACES.max(t.flip_min_races)
                || (snap.races_simulated >= t.flip_min_races && snapshots >= t.flip_min_snapshots);
            let clear = (to_box && top.stay_out_over_dry_cap) || lead_clear;
            if !held || !clear {
                return None;
            }
            let flip = self.fire(FlipKind::ImmediateMove(call));
            if flip.is_some() {
                self.fired_wets = wets;
            }
            return flip;
        }

        // Back to the committed call before a brief covered an earlier flip: the next flip is fresh
        if matches!(self.fired, Some(FlipKind::ImmediateMove(_))) {
            self.fired = None;
            self.fired_wets = None;
        }

        // Staying out still leads: has our next stop shifted, soon?
        let near = (top.r#move.stays_out())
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
        let compound = follows_key(stop);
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
            (Some(FlipKind::ImmediateMove(a)), FlipKind::ImmediateMove(b)) => {
                same_immediate_call(a, b)
            }
            (fired, flip) => fired.as_ref() == Some(flip),
        };
        if same {
            return None;
        }
        self.fired = Some(flip.clone());
        if matches!(flip, FlipKind::FollowsShift { .. }) {
            self.fired_wets = None;
        }
        Some(flip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::strategy::{
        Compound, FuelTarget, PitServiceChoice, WakeEvent,
        search::{Expected, PlanSummary},
    };

    fn delta(pos_mean: f64, pos_se: f64, time_s_mean: f64, time_s_se: f64) -> LeadDelta {
        LeadDelta {
            pos_mean,
            pos_se,
            time_s_mean,
            time_s_se,
        }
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
    fn lead_is_clear_rejects_time_lead_with_negative_position_mean() {
        let t = ProactiveThresholds::default();
        assert!(!t.lead_is_clear(Some(delta(-0.04, 0.05, 3.5, 0.5))));
        assert!(t.lead_is_clear(Some(delta(0.0, 0.05, 3.5, 0.5))));
        assert!(t.lead_is_clear(Some(delta(0.20, 0.05, 0.2, 0.5))));
        assert!(t.lead_is_clear(None));
    }

    #[test]
    fn candidate_validate_rejects_empty_markdown_and_overlong() {
        assert_eq!(
            candidate("  ").validate(),
            Err(CallValidationError::EmptyProactiveCall)
        );
        assert_eq!(
            candidate("Box **now**").validate(),
            Err(CallValidationError::UnspokenCharacter('*'))
        );
        assert_eq!(
            candidate("Box now\nfor wets").validate(),
            Err(CallValidationError::UnspokenCharacter('\n'))
        );
        let words = |n: usize| vec!["word"; n].join(" ");
        assert_eq!(
            candidate(&words(41)).validate(),
            Err(CallValidationError::ProactiveCallTooLong(41))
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
            tyre_action: StopTyreAction::FullSet,
        }
    }

    fn move_wets(m: &Move) -> Option<bool> {
        match m {
            Move::BoxNow(service) => service
                .tyres
                .iter()
                .flatten()
                .next()
                .map(|t| t.compound.wet),
            _ => None,
        }
    }

    fn plan(
        r#move: Move,
        held_for: u32,
        lead: Option<LeadDelta>,
        follows: Option<StopForecast>,
    ) -> PlanSummary {
        let leaves_on_wets = move_wets(&r#move);
        PlanSummary {
            r#move,
            rank: 1,
            expected: Expected {
                races: 64,
                pos_mean: 3.0,
                pos_p10: 2.0,
                pos_p90: 4.0,
                laps_mean: 40.0,
                stops_mean: 0.0,
                time_s_mean: 3600.0,
                time_s_p10: 3590.0,
                time_s_p90: 3610.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: lead,
            lead_over_distinct_call: lead,
            leaves_on_wets,
            lead_over_stay_out: lead,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for,
            hinges_on: vec![],
            follows,
            outlap_traffic: None,
        }
    }

    fn snap(at_s: f64, races_simulated: usize, top: PlanSummary) -> StrategySnapshot {
        StrategySnapshot {
            at_s,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated,
            moves_evaluated: 2,
            plans: vec![top],
            advisory_save: None,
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
        assert!(
            tracker
                .observe(10, &snap(95.0, 64, plan(Move::StayOut, 2, CLEAR, None)))
                .is_some()
        );

        tracker.commit(Some(call_text(&Move::StayOut)), None, None);
        // 64, 128, 192: too few races; 256 after 4 snapshots in a row: fires, once
        assert_eq!(
            converge(&mut tracker, &wets(), CLEAR),
            [false, false, false, true, false]
        );

        // Cancelling a committed box back to staying out
        let mut cancel = StrategyFlipTracker::new(ProactiveThresholds::default());
        cancel.commit(Some(call_text(&wets())), Some(true), None);
        let fired = (1..=5)
            .map(|n| {
                let s = snap(200.0, 64 * n, plan(Move::StayOut, 1, CLEAR, None));
                cancel.observe(10, &s)
            })
            .collect::<Vec<_>>();
        assert_eq!(fired[3], Some(FlipKind::ImmediateMove("stay out".into())));

        // A first look already past 256 races needs a second snapshot
        let mut late = StrategyFlipTracker::new(ProactiveThresholds::default());
        late.commit(Some(call_text(&Move::StayOut)), None, None);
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
        held.commit(Some(call_text(&Move::StayOut)), None, None);
        assert!(
            held.observe(10, &snap(400.0, 64, plan(wets(), 2, CLEAR, None)))
                .is_some()
        );

        // A lead within the noise never fires
        let mut noisy = StrategyFlipTracker::new(ProactiveThresholds::default());
        noisy.commit(Some(call_text(&Move::StayOut)), None, None);
        let noise = Some(delta(0.0, 0.0, 1.0, 0.8));
        assert_eq!(converge(&mut noisy, &wets(), noise), [false; 5]);

        // A fuel-only change isn't a flip
        let mut fuel = StrategyFlipTracker::new(ProactiveThresholds::default());
        fuel.commit(
            Some(call_text(&box_now("Medium", FuelTarget::Full))),
            Some(false),
            None,
        );
        let shorter = box_now("Medium", FuelTarget::ShortFillLaps(8.0));
        assert_eq!(converge(&mut fuel, &shorter, CLEAR), [false; 5]);
    }

    /// Boxing now by `stay_out` over staying out (`None`: we can't), the next tyres 0.5 s behind
    fn boxing(compound: &str, stay_out: Option<LeadDelta>) -> PlanSummary {
        PlanSummary {
            lead_over_stay_out: stay_out,
            ..plan(
                box_now(compound, FuelTarget::ToFlag),
                1,
                Some(delta(0.0, 0.0, 0.5, 0.4)),
                None,
            )
        }
    }

    fn covering(m: &Move) -> StrategyFlipTracker {
        let mut tracker = StrategyFlipTracker::new(ProactiveThresholds::default());
        tracker.commit(Some(call_text(m)), move_wets(m), None);
        tracker
    }

    #[test]
    fn a_flip_to_boxing_is_judged_against_staying_out_not_the_next_tyres() {
        // Clear of staying out, the tyres close: it fires, held over two snapshots as ever
        let mut tracker = covering(&Move::StayOut);
        let at = |races| snap(100.0, races, boxing("Medium", CLEAR));
        assert_eq!(tracker.observe(10, &at(256)), None);
        assert_eq!(
            tracker.observe(10, &at(320)),
            Some(FlipKind::ImmediateMove("box now: new medium".into()))
        );
        // The close tyres taking the lead isn't another flip, before the brief covers it or after
        let hard = |at_s| snap(at_s, 512, boxing("Hard", CLEAR));
        assert_eq!(tracker.observe(10, &hard(110.0)), None);
        tracker.commit(Some("box now: new medium".into()), Some(false), None);
        assert_eq!(tracker.observe(10, &hard(120.0)), None);
        // Clearly better tyres of the same kind are
        let mut soft = boxing("Soft", CLEAR);
        soft.lead_over_distinct_call = CLEAR;
        assert!(tracker.observe(10, &snap(130.0, 512, soft)).is_some());

        // Too close to staying out, however far the next tyres are behind
        let mut tracker = covering(&Move::StayOut);
        let mut close = boxing("Medium", Some(delta(0.0, 0.0, 1.0, 0.8)));
        close.lead_over_distinct_call = CLEAR;
        assert_eq!(tracker.observe(10, &snap(100.0, 4096, close)), None);
    }

    #[test]
    fn alternating_tyre_siblings_still_hold_a_flip_to_boxing() {
        let mut tracker = covering(&Move::StayOut);
        assert_eq!(
            tracker.observe(10, &snap(100.0, 192, boxing("Medium", CLEAR))),
            None
        );
        assert_eq!(
            tracker.observe(10, &snap(100.0, 256, boxing("Hard", CLEAR))),
            Some(FlipKind::ImmediateMove("box now: new hard".into()))
        );
    }

    #[test]
    fn returning_to_the_committed_call_lets_the_next_box_flip_fire_again() {
        let mut tracker = covering(&Move::StayOut);
        assert_eq!(
            tracker.observe(10, &snap(100.0, 512, boxing("Medium", CLEAR))),
            Some(FlipKind::ImmediateMove("box now: new medium".into()))
        );
        // Staying out briefly leads: clears the reported flip
        assert_eq!(
            tracker.observe(10, &snap(105.0, 64, plan(Move::StayOut, 1, CLEAR, None))),
            None
        );
        // Same tyre or sibling fires again against StayOut
        assert_eq!(
            tracker.observe(10, &snap(110.0, 512, boxing("Medium", CLEAR))),
            Some(FlipKind::ImmediateMove("box now: new medium".into()))
        );
        assert_eq!(
            tracker.observe(10, &snap(115.0, 64, plan(Move::StayOut, 1, CLEAR, None))),
            None
        );
        assert_eq!(
            tracker.observe(10, &snap(120.0, 512, boxing("Hard", CLEAR))),
            Some(FlipKind::ImmediateMove("box now: new hard".into()))
        );
    }

    #[test]
    fn a_wrong_wet_or_dry_call_corrects_even_when_the_right_kind_has_close_siblings() {
        let mut tracker = covering(&Move::StayOut);
        // Early forced box fires on wets at 64 races
        assert_eq!(
            tracker.observe(22, &snap(100.0, 64, boxing("Wet", None))),
            Some(FlipKind::ImmediateMove("box now: new wet".into()))
        );
        // Slicks clearly beat wets, though slick siblings are within noise of each other
        let slick = |compound| PlanSummary {
            lead_over_other_kind: CLEAR,
            ..boxing(compound, None)
        };
        // Still waits to hold (forced box only skips holding for the initial box decision)
        assert_eq!(
            tracker.observe(22, &snap(100.0, 128, slick("Medium"))),
            None
        );
        // Alternating slick siblings hold across two snapshots once past flip_min_races
        assert_eq!(
            tracker.observe(22, &snap(100.0, 256, slick("Hard"))),
            Some(FlipKind::ImmediateMove("box now: new hard".into()))
        );
        // Once on slicks, a close slick sibling doesn't fire again
        assert_eq!(
            tracker.observe(22, &snap(100.0, 512, slick("Medium"))),
            None
        );
    }

    #[test]
    fn a_box_leading_through_the_run_dry_gate_fires_once_held() {
        // Negative time lead against StayOut, but StayOut exceeded the run-dry cap
        let gated = PlanSummary {
            stay_out_over_dry_cap: true,
            ..boxing("Medium", Some(delta(0.0, 0.0, -21.0, 2.0)))
        };
        // Still waits to hold (not a forced stop: avoids firing on 1/64 dry noise, even across two
        // 64-race roots with held_for >= 2)
        let mut tracker = covering(&Move::StayOut);
        let noisy_held = PlanSummary {
            held_for: 2,
            ..gated.clone()
        };
        assert_eq!(tracker.observe(22, &snap(100.0, 64, noisy_held)), None);
        assert_eq!(tracker.observe(22, &snap(100.0, 192, gated.clone())), None);
        assert_eq!(
            tracker.observe(22, &snap(100.0, 256, gated.clone())),
            Some(FlipKind::ImmediateMove("box now: new medium".into()))
        );
        // A first look already past flip_min_races still needs a second snapshot
        let mut late = covering(&Move::StayOut);
        assert_eq!(late.observe(22, &snap(100.0, 256, gated.clone())), None);
        assert_eq!(
            late.observe(22, &snap(100.0, 320, gated)),
            Some(FlipKind::ImmediateMove("box now: new medium".into()))
        );
    }

    #[test]
    fn a_stop_we_cant_avoid_flips_on_its_first_snapshot() {
        let conditional = Move::BoxOpposite {
            target_vehicle_id: 4,
            service: PitServiceChoice::keep(FuelTarget::ToFlag),
        };
        for covered in [Move::StayOut, conditional] {
            let mut tracker = covering(&covered);
            let forced = |at_s, compound| snap(at_s, 64, boxing(compound, None));
            assert!(tracker.observe(22, &forced(100.0, "Medium")).is_some());
            // Once, whichever of the close tyres leads after
            assert_eq!(tracker.observe(22, &forced(101.0, "Hard")), None);
            assert_eq!(tracker.observe(22, &forced(102.0, "Medium")), None);
        }
    }

    #[test]
    fn tracker_track2_fires_on_near_term_follows_shift_held_for_three_restarts() {
        let staying = |follows| plan(Move::StayOut, 5, CLEAR, Some(follows));
        let tracker = || {
            let mut tracker = StrategyFlipTracker::new(ProactiveThresholds::default());
            tracker.commit(
                Some("stay out".into()),
                None,
                Some(&stop(22, "Medium", 0.9)),
            );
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
        jitter.commit(Some("stay out".into()), None, Some(&stop(15, "Wet", 0.9)));
        assert!(quiet(jitter, 12, stop(17, "Wet", 0.9)));
        // Three laps on the same compound is a shift
        let mut later = StrategyFlipTracker::new(ProactiveThresholds::default());
        later.commit(Some("stay out".into()), None, Some(&stop(15, "Wet", 0.9)));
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

    #[test]
    fn flip_tracker_ignores_small_save_pct_drift_within_same_save_goal() {
        use crate::engineer::strategy::{SaveGoal, StintFuelPlan};

        let mut tracker = StrategyFlipTracker::new(ProactiveThresholds::default());
        let save_plan = |pct: f64| {
            let m = Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, pct),
            };
            plan(m, 2, Some(delta(0.5, 0.1, 12.0, 1.0)), None)
        };
        // Commit at 3.4% save
        assert_eq!(tracker.observe(10, &snap(1000.0, 512, save_plan(3.4))), None);
        // Drift to 3.6% under same SaveGoal must NOT fire a flip!
        assert_eq!(tracker.observe(11, &snap(1100.0, 512, save_plan(3.6))), None);
    }

    #[test]
    fn stay_out_and_stay_out_save_transitions_fire_follows_shift_not_immediate_move() {
        use crate::engineer::strategy::{SaveGoal, StintFuelPlan};

        let mut tracker = StrategyFlipTracker::new(ProactiveThresholds::default());
        let save_move = Move::StayOutSave {
            goal: SaveGoal::CutStopAcrossRace,
            plan: StintFuelPlan::single_stint(1, 3.5),
        };
        let mut save_with_med = plan(
            save_move.clone(),
            2,
            Some(delta(0.5, 0.1, 12.0, 1.0)),
            None,
        );
        save_with_med.follows = Some(stop(20, "Medium", 0.9));

        // Commit StayOutSave with follows = (Medium, lap 20)
        assert_eq!(tracker.observe(18, &snap(1000.0, 512, save_with_med)), None);

        // Rain arrives: plans[0] becomes plain StayOut with follows = (Wet, lap 19), even with
        // a clear lead over StayOutSave. Must fall through to FollowsShift, NOT ImmediateMove!
        let mut stay_wet = plan(
            Move::StayOut,
            2,
            Some(delta(0.8, 0.1, 15.0, 1.0)),
            None,
        );
        stay_wet.follows = Some(stop(19, "Wet", 0.9));
        let flips: Vec<_> = (0..3)
            .map(|n| {
                tracker.observe(
                    18,
                    &snap(1100.0 + 10.0 * n as f64, 512, stay_wet.clone()),
                )
            })
            .collect();
        assert_eq!(
            flips,
            [
                None,
                None,
                Some(FlipKind::FollowsShift {
                    lap_median: 19,
                    compound: "wet".into(),
                }),
            ],
            "StayOutSave -> StayOut must fire FollowsShift, never ImmediateMove"
        );

        // Symmetric: StayOut committed with (Medium, lap 20) -> StayOutSave shifting stop to
        // lap 23 (3 laps later, still within follows_action_laps=5) fires FollowsShift too.
        let mut sym = StrategyFlipTracker::new(ProactiveThresholds::default());
        sym.commit(Some("stay out".into()), None, Some(&stop(20, "Medium", 0.9)));
        let mut save_later = plan(
            save_move.clone(),
            2,
            Some(delta(0.6, 0.1, 12.0, 1.0)),
            None,
        );
        save_later.follows = Some(stop(23, "Medium", 0.9));
        let sym_flips: Vec<_> = (0..3)
            .map(|n| {
                sym.observe(
                    18,
                    &snap(1200.0 + 10.0 * n as f64, 512, save_later.clone()),
                )
            })
            .collect();
        assert_eq!(
            sym_flips,
            [
                None,
                None,
                Some(FlipKind::FollowsShift {
                    lap_median: 23,
                    compound: "medium".into(),
                }),
            ],
            "StayOut -> StayOutSave must fire FollowsShift, never ImmediateMove"
        );

        // Meanwhile BoxNow -> StayOutSave must STILL fire ImmediateMove (CancelStop)!
        let mut cancel = StrategyFlipTracker::new(ProactiveThresholds::default());
        cancel.commit(Some("box now: medium".into()), Some(false), None);
        let save_cancel = plan(
            save_move,
            2,
            Some(delta(0.6, 0.1, 10.0, 1.0)),
            None,
        );
        assert!(
            matches!(
                cancel.observe(18, &snap(1300.0, 512, save_cancel)),
                Some(FlipKind::ImmediateMove(_))
            ),
            "BoxNow -> StayOutSave must still fire ImmediateMove"
        );
    }
}
