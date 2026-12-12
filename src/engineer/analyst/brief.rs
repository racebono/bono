//! The living brief the analyst keeps for the answer path, the proactive call it may propose, and
//! when the brief goes stale (`ENGINEER_V2_ANALYST.md`, "The Living Brief & Proactive Call
//! Output").
//!
//! The brief holds standing judgment, not live figures: the answer path reads those from
//! `strategy_now`, `weather_now` and telemetry alongside it.

pub use crate::engineer::proactive::ProactiveCallCandidate;
use crate::sim::pit::{CornerMap, Fit};
use serde::{Deserialize, Serialize};
use std::{
    fmt::{self, Write},
    sync::{Arc, Mutex, PoisonError},
};

/// Most words the brief's text fields may take together, so the answer path's prompt stays fast
/// and cheap
const MAX_BRIEF_WORDS: usize = 250;

/// Fewest laps a published brief's `after_laps:N` tag waits. The wake gate already wakes the
/// analyst on the race's events, so a shorter timer only has it re-check a quiet race every lap or
/// two.
pub const MIN_BRIEF_AFTER_LAPS: u32 = 5;

/// The wetness step from which slicks and wets cross over (`weather::STEPS`: 12.5% wet)
pub const CROSSOVER_WETNESS_STEP: u8 = 2;

/// How the brief stands towards the strategy engine's ranking
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Posture {
    TrustEngine,
    OverrideEngine,
    WaitAndSee,
}

impl Posture {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TrustEngine => "trust_engine",
            Self::OverrideEngine => "override_engine",
            Self::WaitAndSee => "wait_and_see",
        }
    }
}

/// A change in the race that makes the brief stale, written as a tag (`"fcy_ends"`,
/// `"after_laps:3"`) so the desktop can check it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum InvalidateTag {
    FcyEnds,
    FcyStarts,
    OurPitStop,
    WetnessStepChange,
    RainLevelChange,
    /// This many laps after the brief's (at least 1; a published brief's are limited by
    /// [`Brief::limit_after_laps`])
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

    /// Whether the race differs this way between `baseline` and `now`. A change that reverts
    /// (FCY ends, then a new one starts) stops showing here, so `BriefStore` keeps staleness once
    /// seen.
    pub(crate) fn fired(self, baseline: &BriefCheckState, now: &BriefCheckState) -> bool {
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

/// The analyst's standing judgment on the race, for the answer path
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Brief {
    pub posture: Posture,
    /// The decision: what we do, and what we don't
    pub call: String,
    pub why: String,
    /// What the pilot said on the radio that bears on the call
    #[serde(default)]
    pub pilot_context: Option<String>,
    /// "If this happens: do that" lines
    pub contingencies: Vec<String>,
    pub invalidate_when: Vec<InvalidateTag>,
    /// A short note for the answer path on what else would make the brief stale
    #[serde(default)]
    pub invalidate_note: Option<String>,
}

/// What the analyst returns from a wake: always a brief, and a call only when one is earned
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalystOutput {
    pub brief: Brief,
    pub proactive_call: Option<ProactiveCallCandidate>,
    /// The stop the desktop prepares in the pit menu, when the analyst calls or pre-stages one.
    /// Missing from older Bono Cloud answers.
    #[serde(default)]
    pub pit_setup: Option<PitSetup>,
}

/// How much fuel or virtual energy the prepared stop leaves with
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PitFuelMode {
    /// Enough to reach the flag, worked out live by the desktop and kept up to date lap by lap
    ToFinish,
    /// A full tank, or 100% energy
    Full,
    /// `fuel_leave_l` or `energy_leave_pct`
    Exact,
    /// Whatever level the menu has, left as set: it may be a full tank, so it doesn't mean no fuel
    Keep,
}

/// The pit menu the analyst wants for the stop it calls or pre-stages (`bono-web`'s schema)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PitSetup {
    pub fuel_mode: PitFuelMode,
    #[serde(default)]
    pub fuel_leave_l: Option<f64>,
    #[serde(default)]
    pub energy_leave_pct: Option<f64>,
    /// Exact mountable compound name from PIT_MENU_AND_TYRES (e.g. "Wet", "Medium"),
    /// `"no_change"` to keep the fitted tyres (cancelling any staged change), or null to leave as
    /// set
    #[serde(default)]
    pub tyres: Option<String>,
    /// Per corner (`fl`, `fr`, `rl`, `rr`), the tyre to fit as PIT_MENU_AND_TYRES lists it, or
    /// null to keep that corner's; when set it wins over `tyres`
    #[serde(default)]
    pub tyres_by_corner: Option<CornerMap<Fit>>,
    /// Exact repair option as listed under PIT_MENU_AND_TYRES's `repair:` line, or null to leave
    /// as set
    #[serde(default)]
    pub repair: Option<String>,
    /// True when the stop is for the end of this lap (BoxNow / urgent); false when pre-staging an
    /// approaching stop
    pub for_this_lap: bool,
}

/// The parts of the race the invalidation tags are checked against
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BriefCheckState {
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

/// A published brief and the race it was written for
#[derive(Clone, Debug, PartialEq)]
pub struct BriefSnapshot {
    pub as_of_session_time_s: f64,
    /// What woke the analyst (e.g. `full_course_yellow`)
    pub trigger: String,
    /// The race when the wake's digest was built (not when the brief came back), to check the
    /// tags against: a pit stop during the wake must still fire `our_pit_stop`
    pub baseline: BriefCheckState,
    /// The brief calls our stop at the end of `baseline.lap`
    pub box_this_lap: bool,
    pub brief: Brief,
}

/// Why a brief or proactive call can't be published
#[derive(Clone, Debug, PartialEq)]
pub enum BriefValidationError {
    EmptyCall,
    /// The brief takes this many words, more than `MAX_BRIEF_WORDS`
    TooLong(usize),
    EmptyProactiveCall,
    /// The proactive call contains this character, which can't be spoken
    UnspokenCharacter(char),
    /// The proactive call takes this many words, more than `proactive::MAX_CALL_WORDS`
    ProactiveCallTooLong(usize),
}

impl fmt::Display for BriefValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCall => f.write_str("the brief has no call"),
            Self::TooLong(words) => {
                write!(
                    f,
                    "the brief takes {words} words, more than {MAX_BRIEF_WORDS}"
                )
            }
            Self::EmptyProactiveCall => f.write_str("the proactive call has no text"),
            Self::UnspokenCharacter(c) => {
                write!(
                    f,
                    "the proactive call contains {c:?}, which can't be spoken"
                )
            }
            Self::ProactiveCallTooLong(words) => write!(
                f,
                "the proactive call takes {words} words, more than {}",
                crate::engineer::proactive::MAX_CALL_WORDS
            ),
        }
    }
}

impl std::error::Error for BriefValidationError {}

impl Brief {
    /// Checks the brief before it's published: a call, and few enough words
    pub fn validate(&self) -> Result<(), BriefValidationError> {
        if self.call.trim().is_empty() {
            return Err(BriefValidationError::EmptyCall);
        }
        let words = [&self.call, &self.why]
            .into_iter()
            .chain(&self.pilot_context)
            .chain(&self.contingencies)
            .chain(&self.invalidate_note)
            .map(|text| text.split_whitespace().count())
            .sum();
        if words > MAX_BRIEF_WORDS {
            return Err(BriefValidationError::TooLong(words));
        }
        Ok(())
    }

    /// Limits the brief's `after_laps:N` tags, so they can't have the analyst poll the race:
    /// dropped from a `trust_engine` brief, which the gate's events and the strategy engine keep
    /// current, and raised to [`MIN_BRIEF_AFTER_LAPS`] otherwise. The other tags are kept.
    pub fn limit_after_laps(&mut self) {
        if self.posture == Posture::TrustEngine {
            (self.invalidate_when).retain(|tag| !matches!(tag, InvalidateTag::AfterLaps(_)));
            return;
        }
        for tag in &mut self.invalidate_when {
            if let InvalidateTag::AfterLaps(laps) = tag {
                *laps = (*laps).max(MIN_BRIEF_AFTER_LAPS);
            }
        }
    }
}

impl BriefSnapshot {
    /// The brief's tags that have fired since it was written. Unless strategy is in play
    /// (`GateInput::strategy_pressure`), some weather changes don't count, as nothing the brief
    /// covers changes: drizzle stopping (rain level 1 to 0) on a track short of the slick-wet
    /// crossover, and a track already at the crossover getting wetter (a higher wetness step, or
    /// more of the rain already falling).
    pub fn fired_tags(
        &self,
        now: &BriefCheckState,
        strategy_pressure: bool,
    ) -> impl Iterator<Item = InvalidateTag> + '_ {
        let base = &self.baseline;
        let drizzle_stopped = base.rain_level == 1
            && now.rain_level == 0
            && base.wetness_step.max(now.wetness_step) < CROSSOVER_WETNESS_STEP;
        let wet = base.wetness_step >= CROSSOVER_WETNESS_STEP;
        let wetter = wet && now.wetness_step > base.wetness_step;
        let heavier_rain = wet && base.rain_level >= 1 && now.rain_level > base.rain_level;
        let now = *now;
        (self.brief.invalidate_when.iter().copied()).filter(move |tag| {
            let ignored = !strategy_pressure
                && match tag {
                    InvalidateTag::WetnessStepChange => wetter,
                    InvalidateTag::RainLevelChange => drizzle_stopped || heavier_rain,
                    _ => false,
                };
            tag.fired(base, &now) && !ignored
        })
    }

    /// Whether one of the brief's tags has fired since it was written ([`Self::fired_tags`]). A
    /// lap count lower than the brief's means a new session, so the brief is stale whatever its
    /// tags.
    pub fn is_stale(&self, now: &BriefCheckState, strategy_pressure: bool) -> bool {
        now.lap < self.baseline.lap || self.fired_tags(now, strategy_pressure).next().is_some()
    }

    /// The brief as compact text for the answer path, one field per line, marked if `stale`
    pub fn render_text(&self, stale: bool) -> String {
        let brief = &self.brief;
        let mut text = format!(
            "BRIEF as_of=L{} trigger={}",
            self.baseline.lap, self.trigger
        );
        if stale {
            text.push_str(" STALE");
        }
        // Writing to a String can't fail
        let _ = write!(
            text,
            "\nPOSTURE: {}\nCALL: {}\nWHY: {}",
            brief.posture.as_str(),
            one_line(&brief.call),
            one_line(&brief.why)
        );
        if let Some(context) = &brief.pilot_context {
            let _ = write!(text, "\nPILOT_CONTEXT: {}", one_line(context));
        }
        if !brief.contingencies.is_empty() {
            text.push_str("\nCONTINGENCIES:");
            for contingency in &brief.contingencies {
                let _ = write!(text, "\n- {}", one_line(contingency));
            }
        }
        let tags: Vec<String> = brief
            .invalidate_when
            .iter()
            .map(|tag| tag.to_string())
            .collect();
        let tags = if tags.is_empty() {
            "none".into()
        } else {
            tags.join(", ")
        };
        let _ = write!(text, "\nINVALIDATE_WHEN: {tags}");
        if let Some(note) = &brief.invalidate_note {
            let _ = write!(text, " | note: {}", one_line(note));
        }
        text
    }
}

/// `text` with its line breaks and runs of spaces turned into single spaces, so a field can't
/// break the brief's one-field-per-line layout
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The latest published brief, shared between the analyst worker and its readers, and whether it
/// has gone stale. Staleness sticks until the next brief, so a change that reverts (FCY ends, then
/// a new one starts) can't bring an expired brief back. The lock is only held to check and copy
/// the snapshot.
#[derive(Clone, Default)]
pub struct BriefStore(Arc<Mutex<Option<(BriefSnapshot, bool)>>>);

impl BriefStore {
    /// Replaces the brief, with its `after_laps:N` tags limited ([`Brief::limit_after_laps`]) so
    /// every reader (the wake gate, the stale mark, the rendered brief) checks the same tags
    pub fn publish(&self, mut snap: BriefSnapshot) {
        snap.brief.limit_after_laps();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((snap, false));
    }

    /// Drops the brief (e.g. when the session ends)
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The latest brief and whether it's stale at `now` (with strategy in play or not, see
    /// [`BriefSnapshot::fired_tags`]) or was at an earlier read, if there is one
    pub fn read_current(
        &self,
        now: &BriefCheckState,
        strategy_pressure: bool,
    ) -> Option<(BriefSnapshot, bool)> {
        let mut current = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (snap, stale) = current.as_mut()?;
        *stale = *stale || snap.is_stale(now, strategy_pressure);
        Some((snap.clone(), *stale))
    }

    /// The latest brief and whether it was stale at the last [`Self::read_current`], without
    /// checking it again: for readers that don't know the race as the tags read it. The worker
    /// checks it at every tick, so this lags the race by a tick at most.
    pub fn read_last(&self) -> Option<(BriefSnapshot, bool)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::proactive::{CallDeadline, CallPriority};

    fn sample_brief(invalidate_when: Vec<InvalidateTag>) -> Brief {
        Brief {
            posture: Posture::OverrideEngine,
            call: "Box now under FCY for Mediums and fuel to the flag.".into(),
            why: "FCY cuts the pit loss and bunches the field.".into(),
            pilot_context: Some("Pilot reported the front left feeling vague.".into()),
            contingencies: vec!["If FCY ends before pit entry: stay out.".into()],
            invalidate_when,
            invalidate_note: Some("if rain reaches level 2 before pit entry".into()),
        }
    }

    fn sample_snapshot(baseline: BriefCheckState, tags: Vec<InvalidateTag>) -> BriefSnapshot {
        BriefSnapshot {
            as_of_session_time_s: 1800.0,
            trigger: "full_course_yellow".into(),
            baseline,
            box_this_lap: false,
            brief: sample_brief(tags),
        }
    }

    fn valid_output() -> AnalystOutput {
        AnalystOutput {
            brief: sample_brief(vec![InvalidateTag::FcyEnds]),
            proactive_call: Some(ProactiveCallCandidate {
                text: "Full course yellow, box this lap for mediums.".into(),
                lang: "en".into(),
                priority: CallPriority::Urgent,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: vec![InvalidateTag::FcyEnds],
            }),
            pit_setup: None,
        }
    }

    fn output_with_call(call: &str) -> AnalystOutput {
        let mut output = valid_output();
        output.brief.call = call.into();
        output
    }

    fn output_with_words(words: usize) -> AnalystOutput {
        let mut output = valid_output();
        output.brief.why = vec!["word"; words].join(" ");
        output
    }

    fn output_with_proactive(text: &str) -> AnalystOutput {
        let mut output = valid_output();
        output.proactive_call.as_mut().unwrap().text = text.into();
        output
    }

    #[test]
    fn invalidate_tag_round_trips_fixed_variants_and_after_laps() {
        assert_eq!(
            InvalidateTag::parse("fcy_ends"),
            Some(InvalidateTag::FcyEnds)
        );
        assert_eq!(
            InvalidateTag::parse("after_laps:3"),
            Some(InvalidateTag::AfterLaps(3))
        );
        // A short timer still parses: the store limits it, so a wake isn't wasted on it
        assert_eq!(
            serde_json::from_str::<InvalidateTag>(r#""after_laps:1""#).unwrap(),
            InvalidateTag::AfterLaps(1)
        );
        assert_eq!(InvalidateTag::parse("after_laps:0"), None);
        assert_eq!(InvalidateTag::parse("unknown_tag"), None);
        assert_eq!(
            serde_json::to_string(&InvalidateTag::AfterLaps(3)).unwrap(),
            r#""after_laps:3""#
        );
        assert_eq!(
            serde_json::from_str::<InvalidateTag>(r#""our_pit_stop""#).unwrap(),
            InvalidateTag::OurPitStop
        );
    }

    #[test]
    fn brief_is_stale_when_fcy_ends_or_pit_completed_or_laps_elapsed() {
        let baseline = BriefCheckState {
            lap: 23,
            under_fcy: true,
            pit_stops: 0,
            wetness_step: 1,
            rain_level: 1,
        };
        let snap = sample_snapshot(
            baseline,
            vec![
                InvalidateTag::FcyEnds,
                InvalidateTag::OurPitStop,
                InvalidateTag::AfterLaps(4),
            ],
        );
        assert!(!snap.is_stale(
            &BriefCheckState {
                lap: 26,
                ..baseline
            },
            false
        ));
        assert!(snap.is_stale(
            &BriefCheckState {
                under_fcy: false,
                ..baseline
            },
            false
        ));
        assert!(snap.is_stale(
            &BriefCheckState {
                pit_stops: 1,
                ..baseline
            },
            false
        ));
        assert!(snap.is_stale(
            &BriefCheckState {
                lap: 27,
                ..baseline
            },
            false
        ));
    }

    #[test]
    fn drizzle_stopping_short_of_the_crossover_fires_only_with_strategy_in_play() {
        let tags = vec![InvalidateTag::RainLevelChange];
        let state = |wetness_step, rain_level| BriefCheckState {
            lap: 10,
            under_fcy: false,
            pit_stops: 0,
            wetness_step,
            rain_level,
        };
        let stale =
            |from, to, pressure| sample_snapshot(from, tags.clone()).is_stale(&to, pressure);
        // Rain 1 to 0 on a damp track, with the engine agreeing with the brief: not stale
        assert!(!stale(state(1, 1), state(1, 0), false));
        assert!(!stale(state(0, 1), state(1, 0), false));
        // With strategy in play, at or from the crossover, or rain starting: stale
        assert!(stale(state(1, 1), state(1, 0), true));
        assert!(stale(state(2, 1), state(1, 0), false));
        assert!(stale(state(1, 1), state(2, 0), false));
        assert!(stale(state(1, 0), state(1, 1), false));
        assert!(stale(state(1, 2), state(1, 0), false));
        // Another tag still fires on its own
        let mut snap = sample_snapshot(state(1, 1), tags.clone());
        snap.brief
            .invalidate_when
            .push(InvalidateTag::WetnessStepChange);
        assert!(snap.is_stale(&state(0, 0), false));
        assert_eq!(
            snap.fired_tags(&state(0, 0), false).collect::<Vec<_>>(),
            [InvalidateTag::WetnessStepChange]
        );
    }

    #[test]
    fn a_wet_track_getting_wetter_fires_only_with_strategy_in_play() {
        let state = |wetness_step, rain_level| BriefCheckState {
            lap: 10,
            under_fcy: false,
            pit_stops: 0,
            wetness_step,
            rain_level,
        };
        let stale =
            |tag, from, to, pressure| sample_snapshot(from, vec![tag]).is_stale(&to, pressure);
        let wetness = InvalidateTag::WetnessStepChange;
        let rain = InvalidateTag::RainLevelChange;
        // Wetter, or raining harder, from the crossover up: only with strategy in play
        for (tag, from, to) in [
            (wetness, state(2, 1), state(3, 1)),
            (wetness, state(4, 3), state(5, 3)),
            (rain, state(2, 1), state(2, 2)),
            (rain, state(4, 4), state(4, 5)),
        ] {
            assert!(!stale(tag, from, to, false), "{from:?} to {to:?}");
            assert!(stale(tag, from, to, true), "{from:?} to {to:?}");
        }
        // Rain starting, reaching the crossover, drying and easing still count
        for (tag, from, to) in [
            (rain, state(3, 0), state(3, 1)),
            (rain, state(1, 1), state(1, 2)),
            (wetness, state(1, 1), state(2, 1)),
            (wetness, state(0, 1), state(3, 1)),
            (wetness, state(5, 1), state(4, 1)),
            (rain, state(4, 3), state(4, 2)),
        ] {
            assert!(stale(tag, from, to, false), "{from:?} to {to:?}");
        }
    }

    #[test]
    fn publish_drops_after_laps_on_trust_engine_and_raises_it_otherwise() {
        let baseline = BriefCheckState {
            lap: 10,
            under_fcy: false,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
        };
        let at_lap = |lap| BriefCheckState { lap, ..baseline };
        let store = BriefStore::default();
        let tags = vec![InvalidateTag::FcyStarts, InvalidateTag::AfterLaps(2)];

        let mut trust = sample_snapshot(baseline, tags.clone());
        trust.brief.posture = Posture::TrustEngine;
        store.publish(trust);
        let (snap, stale) = store.read_current(&at_lap(40), false).unwrap();
        assert_eq!(snap.brief.invalidate_when, [InvalidateTag::FcyStarts]);
        assert!(!stale);
        let text = snap.render_text(false);
        assert!(text.contains("INVALIDATE_WHEN: fcy_starts |"));

        for posture in [Posture::WaitAndSee, Posture::OverrideEngine] {
            let mut snap = sample_snapshot(baseline, tags.clone());
            snap.brief.posture = posture;
            store.publish(snap);
            assert!(!store.read_current(&at_lap(14), false).unwrap().1);
            let (snap, stale) = store.read_current(&at_lap(15), false).unwrap();
            assert!(stale);
            assert_eq!(
                snap.brief.invalidate_when,
                [InvalidateTag::FcyStarts, InvalidateTag::AfterLaps(5)]
            );
        }

        // A longer timer is kept as written
        let mut long = sample_snapshot(baseline, vec![InvalidateTag::AfterLaps(8)]);
        long.brief.posture = Posture::WaitAndSee;
        store.publish(long);
        assert!(!store.read_current(&at_lap(17), false).unwrap().1);
        assert!(store.read_current(&at_lap(18), false).unwrap().1);
    }

    #[test]
    fn validate_rejects_empty_call_overlong_brief_and_markdown_in_proactive_call() {
        assert!(output_with_call("").brief.validate().is_err());
        assert!(output_with_words(280).brief.validate().is_err());
        let output = output_with_proactive("**Box now!**");
        assert!(output.proactive_call.unwrap().validate().is_err());
        assert!(
            output_with_proactive("Box now.\nStay out.")
                .proactive_call
                .unwrap()
                .validate()
                .is_err()
        );
        let output = valid_output();
        assert!(output.brief.validate().is_ok());
        assert!(output.proactive_call.unwrap().validate().is_ok());
    }

    #[test]
    fn analyst_output_reads_the_settled_proactive_call() {
        let json = r#"{
            "brief": {"posture": "override_engine", "call": "Box under the FCY.",
                "why": "Cheap stop.", "contingencies": [], "invalidate_when": ["fcy_ends"]},
            "proactive_call": {"text": "Box this lap for mediums.", "lang": "en",
                "priority": "urgent", "deadline": "pit_entry_this_lap",
                "invalidate_when": ["fcy_ends", "our_pit_stop"]}
        }"#;
        let output: AnalystOutput = serde_json::from_str(json).unwrap();
        let call = output.proactive_call.unwrap();
        assert_eq!(call.priority, CallPriority::Urgent);
        assert_eq!(call.deadline, CallDeadline::PitEntryThisLap);
        assert_eq!(
            call.invalidate_when,
            [InvalidateTag::FcyEnds, InvalidateTag::OurPitStop]
        );
        // The old fields aren't the schema any more
        let old = r#"{"text": "Box.", "lang": "en", "urgency": "immediate",
            "expires": "end_of_lap"}"#;
        assert!(serde_json::from_str::<ProactiveCallCandidate>(old).is_err());
    }

    #[test]
    fn pit_setup_is_optional_and_reads_every_mode() {
        let brief = r#""brief": {"posture": "trust_engine", "call": "Stay out.", "why": "Fine.",
            "contingencies": [], "invalidate_when": []}, "proactive_call": null"#;
        // Older answers have no `pit_setup`, newer ones may send it null
        for json in [
            format!("{{{brief}}}"),
            format!(r#"{{{brief}, "pit_setup": null}}"#),
        ] {
            let output: AnalystOutput = serde_json::from_str(&json).unwrap();
            assert_eq!(output.pit_setup, None);
        }
        for (fuel, mode) in [
            ("to_finish", PitFuelMode::ToFinish),
            ("full", PitFuelMode::Full),
            ("exact", PitFuelMode::Exact),
            ("keep", PitFuelMode::Keep),
        ] {
            for repair in [Some("Reparar carrocería"), None] {
                let json = format!(
                    r#"{{{brief}, "pit_setup": {{"fuel_mode": "{fuel}", "energy_leave_pct": 62.5,
                    "tyres": "Wet", "repair": {}, "for_this_lap": true}}}}"#,
                    serde_json::json!(repair)
                );
                let setup = serde_json::from_str::<AnalystOutput>(&json)
                    .unwrap()
                    .pit_setup
                    .unwrap();
                assert_eq!(
                    setup,
                    PitSetup {
                        fuel_mode: mode,
                        fuel_leave_l: None,
                        energy_leave_pct: Some(62.5),
                        tyres: Some("Wet".into()),
                        tyres_by_corner: None,
                        repair: repair.map(Into::into),
                        for_this_lap: true,
                    }
                );
                // And back, as `bono-web` writes it
                let back = serde_json::to_value(&setup).unwrap();
                assert_eq!(back["fuel_mode"], fuel);
                assert_eq!(back["repair"], serde_json::json!(repair));
            }
        }
        // The nullable fields may be left out
        let bare =
            format!(r#"{{{brief}, "pit_setup": {{"fuel_mode": "keep", "for_this_lap": false}}}}"#);
        let setup = serde_json::from_str::<AnalystOutput>(&bare)
            .unwrap()
            .pit_setup
            .unwrap();
        assert_eq!((setup.tyres, setup.repair), (None, None));
        let unknown =
            format!(r#"{{{brief}, "pit_setup": {{"fuel_mode": "half", "for_this_lap": false}}}}"#);
        assert!(serde_json::from_str::<AnalystOutput>(&unknown).is_err());
    }

    #[test]
    fn pit_setup_reads_bono_webs_tyres_by_corner() {
        let json = r#"{"fuel_mode": "keep", "fuel_leave_l": null, "energy_leave_pct": null,
            "tyres": null, "tyres_by_corner": {"fl": {"compound": "Medium", "used": false,
            "tread_pct": null}, "fr": null, "rl": null, "rr": null}, "repair": null,
            "for_this_lap": true}"#;
        let setup: PitSetup = serde_json::from_str(json).unwrap();
        let corners = setup.tyres_by_corner.unwrap();
        assert_eq!(
            corners.fl,
            Some(Fit {
                compound: "Medium".into(),
                used: false,
                tread_pct: None,
            })
        );
        assert_eq!((corners.fr, corners.rl, corners.rr), (None, None, None));
        let none = json.replace(
            r#"{"fl": {"compound": "Medium", "used": false,
            "tread_pct": null}, "fr": null, "rl": null, "rr": null}"#,
            "null",
        );
        let setup: PitSetup = serde_json::from_str(&none).unwrap();
        assert_eq!(setup.tyres_by_corner, None);
    }

    #[test]
    fn brief_store_preserves_previous_snapshot_and_flags_stale_reads() {
        let store = BriefStore::default();
        let baseline = BriefCheckState {
            lap: 10,
            under_fcy: true,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
        };
        store.publish(sample_snapshot(baseline, vec![InvalidateTag::FcyEnds]));
        let (snap, stale) = store
            .read_current(
                &BriefCheckState {
                    under_fcy: false,
                    ..baseline
                },
                false,
            )
            .unwrap();
        assert_eq!(snap.baseline.lap, 10);
        assert!(stale);
        // A new FCY doesn't bring the expired brief back
        assert!(store.read_current(&baseline, false).unwrap().1);
        store.publish(sample_snapshot(baseline, vec![InvalidateTag::FcyEnds]));
        assert!(!store.read_current(&baseline, false).unwrap().1);
        store.clear();
        assert!(store.read_current(&baseline, false).is_none());
    }

    #[test]
    fn render_text_lists_the_brief_and_marks_it_stale() {
        let baseline = BriefCheckState {
            lap: 23,
            under_fcy: true,
            pit_stops: 0,
            wetness_step: 1,
            rain_level: 1,
        };
        let snap = sample_snapshot(
            baseline,
            vec![InvalidateTag::FcyEnds, InvalidateTag::AfterLaps(3)],
        );
        assert_eq!(
            snap.render_text(false),
            "BRIEF as_of=L23 trigger=full_course_yellow\n\
             POSTURE: override_engine\n\
             CALL: Box now under FCY for Mediums and fuel to the flag.\n\
             WHY: FCY cuts the pit loss and bunches the field.\n\
             PILOT_CONTEXT: Pilot reported the front left feeling vague.\n\
             CONTINGENCIES:\n\
             - If FCY ends before pit entry: stay out.\n\
             INVALIDATE_WHEN: fcy_ends, after_laps:3 | note: if rain reaches level 2 before pit entry"
        );
        assert!(
            snap.render_text(true)
                .starts_with("BRIEF as_of=L23 trigger=full_course_yellow STALE\n")
        );
    }
}
