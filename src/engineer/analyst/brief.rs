//! The living brief the analyst keeps for the answer path, the proactive call it may propose, and
//! when the brief goes stale.
//!
//! The brief holds standing judgment, not live figures: the answer path reads those from
//! `strategy_now`, `weather_now` and telemetry alongside it.

pub use crate::engineer::{
    proactive::{BriefCheckState, InvalidateTag, ProactiveCallCandidate},
    strategy::autopit::{PitFuelMode, PitSetup},
};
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
}
