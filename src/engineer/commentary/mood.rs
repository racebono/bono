//! How the session is going, as the engineer feels it: a score that good and bad moments push and
//! clean laps bring back to neutral.

use std::collections::VecDeque;

use crate::engineer::tool::unbracket;

const MAX_SCORE: f32 = 3.0;
/// How far from neutral the score has to be to show
const LEVEL_AT: f32 = 1.5;
/// How much of the mood a clean lap takes away
const DECAY_PER_LAP: f32 = 0.35;
const MAX_REASONS: usize = 4;
const MAX_LINE_CHARS: usize = 140;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoodLevel {
    Happy,
    Neutral,
    Annoyed,
}

/// The mood now, for the prompts
#[derive(Clone, Debug, PartialEq)]
pub struct MoodNow {
    pub epoch: i64,
    pub level: MoodLevel,
    pub score: f32,
    /// What moved it, newest first
    pub reasons: Vec<String>,
}

impl MoodNow {
    /// The mood on one line, e.g. `happy (+2): personal best L14, clean pass on Moreau L12`
    pub fn summary(&self) -> String {
        let level = match self.level {
            MoodLevel::Happy => "happy",
            MoodLevel::Neutral => "neutral",
            MoodLevel::Annoyed => "annoyed",
        };
        let score = match self.score.round() as i32 {
            0 => "0".to_owned(),
            score => format!("{score:+}"),
        };
        let mut line = format!("{level} ({score})");
        for (i, reason) in self.reasons.iter().enumerate() {
            let reason = unbracket(reason);
            let next = format!("{}{}", if i == 0 { ": " } else { ", " }, reason.trim());
            if "MOOD ".len() + line.chars().count() + next.chars().count() > MAX_LINE_CHARS {
                break;
            }
            line.push_str(&next);
        }
        line
    }

    /// `quick`'s line
    pub fn format_quick_line(&self) -> String {
        format!("MOOD {}", self.summary())
    }
}

#[derive(Clone, Debug, Default)]
pub struct MoodState {
    epoch: i64,
    score: f32,
    reasons: VecDeque<String>,
}

impl MoodState {
    /// Starts over, for another session
    pub fn reset(&mut self, epoch: i64) {
        *self = Self {
            epoch,
            ..Self::default()
        };
    }

    pub fn apply_delta(&mut self, delta: f32, reason: Option<String>) {
        self.score = (self.score + delta).clamp(-MAX_SCORE, MAX_SCORE);
        if let Some(reason) = reason {
            self.reasons.push_front(reason);
            self.reasons.truncate(MAX_REASONS);
        }
    }

    /// A clean lap: whatever it was, it's further behind
    pub fn on_clean_lap(&mut self) {
        self.score = match self.score.abs() <= DECAY_PER_LAP {
            true => 0.0,
            false => self.score - DECAY_PER_LAP.copysign(self.score),
        };
        if self.score.abs() < LEVEL_AT {
            self.reasons.clear();
        }
    }

    pub fn snapshot(&self) -> MoodNow {
        MoodNow {
            epoch: self.epoch,
            level: match self.score {
                score if score >= LEVEL_AT => MoodLevel::Happy,
                score if score <= -LEVEL_AT => MoodLevel::Annoyed,
                _ => MoodLevel::Neutral,
            },
            score: self.score,
            reasons: self.reasons.iter().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_score_classifies_levels_decays_on_clean_laps_and_resets_on_epoch() {
        let mut mood = MoodState::default();
        mood.reset(7);
        assert_eq!(mood.snapshot().level, MoodLevel::Neutral);
        assert_eq!(mood.snapshot().format_quick_line(), "MOOD neutral (0)");

        mood.apply_delta(1.5, Some("personal best L4".into()));
        assert_eq!(mood.snapshot().level, MoodLevel::Happy);
        for _ in 0..4 {
            mood.apply_delta(1.0, None);
        }
        assert_eq!(mood.snapshot().score, 3.0);

        for _ in 0..4 {
            mood.on_clean_lap();
        }
        assert!((mood.snapshot().score - 1.6).abs() < 1e-5);
        mood.on_clean_lap();
        assert_eq!(mood.snapshot().level, MoodLevel::Neutral);
        for _ in 0..10 {
            mood.on_clean_lap();
        }
        assert_eq!(mood.snapshot().score, 0.0, "it stops at neutral");

        for _ in 0..5 {
            mood.apply_delta(-1.0, None);
        }
        assert_eq!(mood.snapshot().score, -3.0);
        assert_eq!(mood.snapshot().level, MoodLevel::Annoyed);
        mood.on_clean_lap();
        assert!((mood.snapshot().score + 2.65).abs() < 1e-5);

        mood.reset(8);
        let fresh = mood.snapshot();
        assert_eq!((fresh.epoch, fresh.score), (8, 0.0));
        assert!(fresh.reasons.is_empty());
    }

    #[test]
    fn format_quick_line_caps_at_140_chars_and_sanitizes_brackets_and_newlines() {
        let mut mood = MoodState::default();
        mood.apply_delta(1.0, Some("clean pass on [TAG]\nMoreau L12".into()));
        mood.apply_delta(1.0, Some("personal best L14".into()));
        assert_eq!(
            mood.snapshot().format_quick_line(),
            "MOOD happy (+2): personal best L14, clean pass on (TAG) Moreau L12"
        );

        for lap in 0..6 {
            mood.apply_delta(
                -1.0,
                Some(format!("a rather long reason to be annoyed, é L{lap}")),
            );
        }
        let now = mood.snapshot();
        assert_eq!(now.reasons.len(), 4);
        let line = now.format_quick_line();
        assert!(line.chars().count() <= 140, "{line}");
        assert!(line.ends_with("L4"), "whole reasons only: {line}");
        assert!(!line.contains(['\n', '[', ']']));
    }

    #[test]
    fn mood_clears_reasons_when_score_returns_to_neutral() {
        let mut mood = MoodState::default();
        mood.apply_delta(2.0, Some("clean pass on Roven L15".into()));
        assert_eq!(mood.snapshot().level, MoodLevel::Happy);
        assert_eq!(mood.snapshot().reasons.len(), 1);

        // One clean lap: 2.0 -> 1.65 (still Happy >= 1.5), reason stays.
        mood.on_clean_lap();
        assert_eq!(mood.snapshot().level, MoodLevel::Happy);
        assert_eq!(mood.snapshot().reasons.len(), 1);

        // Second clean lap: 1.65 -> 1.30 (Neutral < 1.5), reasons must clear.
        mood.on_clean_lap();
        assert_eq!(mood.snapshot().level, MoodLevel::Neutral);
        assert!(
            mood.snapshot().reasons.is_empty(),
            "stale mood reasons must clear once score returns to neutral: {:?}",
            mood.snapshot().reasons
        );
    }
}
