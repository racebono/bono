//! The living brief the analyst keeps for the answer path, the proactive call it may propose, and
//! when the brief goes stale (`ENGINEER_V2_ANALYST.md`, "The Living Brief & Proactive Call
//! Output").
//!
//! The brief holds standing judgment, not live figures: the answer path reads those from
//! `strategy_now`, `weather_now` and telemetry alongside it.

use serde::{Deserialize, Serialize};
use std::{
    fmt::{self, Write},
    sync::{Arc, PoisonError, RwLock},
};

/// Most words the brief's `call`, `why`, `pilot_context` and `contingencies` may take together,
/// so the answer path's prompt stays fast and cheap
const MAX_BRIEF_WORDS: usize = 250;

/// Characters a proactive call may not contain: it's spoken as is, so no markdown or symbols
const UNSPOKEN: [char; 5] = ['*', '#', '`', '/', '\n'];

/// How the brief stands towards the strategy engine's ranking
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Posture {
    TrustEngine,
    OverrideEngine,
    WaitAndSee,
}

impl Posture {
    fn as_str(self) -> &'static str {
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
    /// This many laps after the brief's (at least 1)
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

    /// Whether the race has changed this way between `baseline` and `now`
    fn fired(self, baseline: &BriefCheckState, now: &BriefCheckState) -> bool {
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
    pub pilot_context: Option<String>,
    /// "If this happens: do that" lines
    pub contingencies: Vec<String>,
    pub invalidate_when: Vec<InvalidateTag>,
    /// A short note for the answer path on what else would make the brief stale
    pub invalidate_note: Option<String>,
}

/// A call the analyst proposes to say on the radio unprompted (provisional until the proactive
/// calls design settles its schema)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProactiveCallCandidate {
    /// Plain spoken text in the pilot's language
    pub text: String,
    pub lang: String,
    pub urgency: String,
    /// When the call is no longer worth saying (e.g. `pit_entry_this_lap`)
    pub expires: String,
}

/// What the analyst returns from a wake: always a brief, and a call only when one is earned
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalystOutput {
    pub brief: Brief,
    pub proactive_call: Option<ProactiveCallCandidate>,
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
    pub as_of_lap: u32,
    pub as_of_session_time_s: f64,
    /// What woke the analyst (e.g. `full_course_yellow`)
    pub trigger: String,
    /// The race when the brief was written, to check its tags against
    pub baseline: BriefCheckState,
    pub brief: Brief,
}

/// Why the analyst's output can't be published
#[derive(Clone, Debug, PartialEq)]
pub enum BriefValidationError {
    EmptyCall,
    /// The brief takes this many words, more than `MAX_BRIEF_WORDS`
    TooLong(usize),
    EmptyProactiveCall,
    /// The proactive call contains this character, which can't be spoken
    UnspokenCharacter(char),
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
        }
    }
}

impl std::error::Error for BriefValidationError {}

impl BriefSnapshot {
    /// Checks the analyst's output before it's published: a call, a compact brief, and a
    /// proactive call that can be spoken as is
    pub fn validate(output: &AnalystOutput) -> Result<(), BriefValidationError> {
        let brief = &output.brief;
        if brief.call.trim().is_empty() {
            return Err(BriefValidationError::EmptyCall);
        }
        let words = [&brief.call, &brief.why]
            .into_iter()
            .chain(&brief.pilot_context)
            .chain(&brief.contingencies)
            .map(|text| text.split_whitespace().count())
            .sum();
        if words > MAX_BRIEF_WORDS {
            return Err(BriefValidationError::TooLong(words));
        }
        if let Some(call) = &output.proactive_call {
            if call.text.trim().is_empty() {
                return Err(BriefValidationError::EmptyProactiveCall);
            }
            if let Some(c) = call.text.chars().find(|c| UNSPOKEN.contains(c)) {
                return Err(BriefValidationError::UnspokenCharacter(c));
            }
        }
        Ok(())
    }

    /// Whether one of the brief's tags has fired since it was written. A lap count lower than the
    /// brief's means a new session, so the brief is stale whatever its tags.
    pub fn is_stale(&self, now: &BriefCheckState) -> bool {
        now.lap < self.baseline.lap
            || (self.brief.invalidate_when.iter()).any(|tag| tag.fired(&self.baseline, now))
    }

    /// The brief as compact text for the answer path, marked stale if it is at `now`
    pub fn render_text(&self, now: Option<&BriefCheckState>) -> String {
        let brief = &self.brief;
        let mut text = format!("BRIEF as_of=L{} trigger={}", self.as_of_lap, self.trigger);
        if now.is_some_and(|now| self.is_stale(now)) {
            text.push_str(" STALE");
        }
        // Writing to a String can't fail
        let _ = write!(
            text,
            "\nPOSTURE: {}\nCALL: {}\nWHY: {}",
            brief.posture.as_str(),
            brief.call,
            brief.why
        );
        if let Some(context) = &brief.pilot_context {
            let _ = write!(text, "\nPILOT_CONTEXT: {context}");
        }
        if !brief.contingencies.is_empty() {
            text.push_str("\nCONTINGENCIES:");
            for contingency in &brief.contingencies {
                let _ = write!(text, "\n- {contingency}");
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
            let _ = write!(text, " | note: {note}");
        }
        text
    }
}

/// The latest published brief, shared between the analyst worker and its readers. The lock is
/// only held to copy the snapshot in or out.
#[derive(Clone, Default)]
pub struct BriefStore(Arc<RwLock<Option<BriefSnapshot>>>);

impl BriefStore {
    /// Replaces the brief
    pub fn publish(&self, snap: BriefSnapshot) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(snap);
    }

    /// Drops the brief (e.g. when the session ends)
    pub fn clear(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The latest brief and whether it's stale at `now`, if there is one
    pub fn read_current(&self, now: &BriefCheckState) -> Option<(BriefSnapshot, bool)> {
        let snap = (self.0.read())
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let stale = snap.is_stale(now);
        Some((snap, stale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            as_of_lap: baseline.lap,
            as_of_session_time_s: 1800.0,
            trigger: "full_course_yellow".into(),
            baseline,
            brief: sample_brief(tags),
        }
    }

    fn valid_output() -> AnalystOutput {
        AnalystOutput {
            brief: sample_brief(vec![InvalidateTag::FcyEnds]),
            proactive_call: Some(ProactiveCallCandidate {
                text: "Full course yellow, box this lap for mediums.".into(),
                lang: "en".into(),
                urgency: "immediate".into(),
                expires: "pit_entry_this_lap".into(),
            }),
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
        assert!(!snap.is_stale(&BriefCheckState {
            lap: 26,
            ..baseline
        }));
        assert!(snap.is_stale(&BriefCheckState {
            under_fcy: false,
            ..baseline
        }));
        assert!(snap.is_stale(&BriefCheckState {
            pit_stops: 1,
            ..baseline
        }));
        assert!(snap.is_stale(&BriefCheckState {
            lap: 27,
            ..baseline
        }));
    }

    #[test]
    fn validate_rejects_empty_call_overlong_brief_and_markdown_in_proactive_call() {
        assert!(BriefSnapshot::validate(&output_with_call("")).is_err());
        assert!(BriefSnapshot::validate(&output_with_words(280)).is_err());
        assert!(BriefSnapshot::validate(&output_with_proactive("**Box now!**")).is_err());
        assert!(BriefSnapshot::validate(&valid_output()).is_ok());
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
            .read_current(&BriefCheckState {
                under_fcy: false,
                ..baseline
            })
            .unwrap();
        assert_eq!(snap.as_of_lap, 10);
        assert!(stale);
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
            snap.render_text(Some(&baseline)),
            "BRIEF as_of=L23 trigger=full_course_yellow\n\
             POSTURE: override_engine\n\
             CALL: Box now under FCY for Mediums and fuel to the flag.\n\
             WHY: FCY cuts the pit loss and bunches the field.\n\
             PILOT_CONTEXT: Pilot reported the front left feeling vague.\n\
             CONTINGENCIES:\n\
             - If FCY ends before pit entry: stay out.\n\
             INVALIDATE_WHEN: fcy_ends, after_laps:3 | note: if rain reaches level 2 before pit entry"
        );
        let stale = BriefCheckState {
            under_fcy: false,
            ..baseline
        };
        assert!(
            snap.render_text(Some(&stale))
                .starts_with("BRIEF as_of=L23 trigger=full_course_yellow STALE\n")
        );
    }
}
