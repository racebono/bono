//! What was said on the radio in the turns before, kept by desktop rather than by a provider:
//! Easy and Hard can be different providers from one turn to the next, so each turn sends them
//! this instead of a provider's message array. It has only what was spoken, never old snapshots or
//! tool results.

use serde::Serialize;
use std::collections::VecDeque;

/// How many exchanges [`SpokenTranscript::for_answer`] keeps (the design's 6–10)
pub const ANSWER_EXCHANGES: usize = 8;
/// How many exchanges [`SpokenTranscript::for_orchestrator`] is asked for (the design's 3–5)
pub const ORCHESTRATOR_EXCHANGES: usize = 4;

/// Who said it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The pilot
    User,
    /// The engineer
    Assistant,
}

/// One thing said, as the `/api/cloud/v1/answer` request's `transcript` has it
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TranscriptEntry {
    pub role: Role,
    pub text: String,
}

/// One thing kept, oldest first in [`SpokenTranscript`]
enum Said {
    /// The pilot's question and the engineer's spoken answer
    Exchange { user: String, assistant: String },
    /// A call the engineer made on its own, already prefixed for the model
    ProactiveCall(String),
}

/// The last exchanges and proactive calls said on the radio, and the notes for the next turn.
///
/// A proactive call counts like an exchange against the limit, so the transcript stays bounded
/// even when the pilot says nothing for a long time; calls stay in order between the exchanges and
/// are trimmed with them, oldest first.
pub struct SpokenTranscript {
    max_exchanges: usize,
    said: VecDeque<Said>,
    /// Unheard answers, pit changes whose turn was dropped and scheduled requests that fired,
    /// told with the next turn
    notes: Vec<String>,
}

impl SpokenTranscript {
    /// An empty transcript keeping `max_exchanges` exchanges and proactive calls (see
    /// [`ANSWER_EXCHANGES`]).
    pub fn new(max_exchanges: usize) -> Self {
        Self {
            max_exchanges,
            said: VecDeque::new(),
            notes: Vec::new(),
        }
    }

    /// Keeps the pilot's question and the engineer's spoken answer.
    pub fn push_exchange(&mut self, user: String, assistant: String) {
        self.push(Said::Exchange { user, assistant });
    }

    /// Keeps a proactive call. Only for one actually played over the radio, never for one that
    /// expired unplayed.
    pub fn push_proactive_call(&mut self, text: String) {
        self.push(Said::ProactiveCall(format!("[Proactive call] {text}")));
    }

    fn push(&mut self, said: Said) {
        self.said.push_back(said);
        while self.said.len() > self.max_exchanges {
            self.said.pop_front();
        }
    }

    /// Adds a note to tell with the next turn.
    pub fn push_note(&mut self, note: String) {
        self.notes.push(note);
    }

    /// The notes to tell with this turn, which aren't told again.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Everything kept, oldest first, for Easy and Hard.
    pub fn for_answer(&self) -> Vec<TranscriptEntry> {
        entries(self.said.iter())
    }

    /// The last `max_exchanges` exchanges and the proactive calls among and after them, oldest
    /// first, for the Orchestrator (see [`ORCHESTRATOR_EXCHANGES`]). Everything kept if there are
    /// fewer exchanges.
    pub fn for_orchestrator(&self, max_exchanges: usize) -> Vec<TranscriptEntry> {
        let start = self
            .said
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, said)| matches!(said, Said::Exchange { .. }))
            .nth(max_exchanges.saturating_sub(1))
            .map_or(0, |(i, _)| i);
        entries(self.said.range(start..))
    }

    /// Forgets everything kept and every note, for a new session, weekend or a manual reset.
    pub fn clear(&mut self) {
        self.said.clear();
        self.notes.clear();
    }
}

fn entries<'a>(said: impl Iterator<Item = &'a Said>) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    for said in said {
        match said {
            Said::Exchange { user, assistant } => {
                entries.push(TranscriptEntry {
                    role: Role::User,
                    text: user.clone(),
                });
                entries.push(TranscriptEntry {
                    role: Role::Assistant,
                    text: assistant.clone(),
                });
            }
            Said::ProactiveCall(text) => {
                entries.push(TranscriptEntry {
                    role: Role::Assistant,
                    text: text.clone(),
                });
            }
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(role: Role, text: &str) -> TranscriptEntry {
        TranscriptEntry {
            role,
            text: text.to_string(),
        }
    }

    #[test]
    fn trims_to_max_exchanges_oldest_first() {
        let mut transcript = SpokenTranscript::new(8);
        for i in 0..12 {
            transcript.push_exchange(format!("question {i}"), format!("answer {i}"));
        }

        let answer = transcript.for_answer();
        assert_eq!(answer.len(), 16);
        assert_eq!(answer[0], entry(Role::User, "question 4"));
        assert_eq!(answer[1], entry(Role::Assistant, "answer 4"));
        assert_eq!(answer[15], entry(Role::Assistant, "answer 11"));

        let orchestrator = transcript.for_orchestrator(4);
        assert_eq!(orchestrator.len(), 8);
        assert_eq!(orchestrator[0], entry(Role::User, "question 8"));
        assert_eq!(orchestrator[7], entry(Role::Assistant, "answer 11"));
    }

    #[test]
    fn includes_played_proactive_calls_for_both_orchestrator_and_answer() {
        let mut transcript = SpokenTranscript::new(8);
        transcript.push_exchange("Gap behind?".into(), "Ruiz is 1.4 seconds behind.".into());
        transcript.push_proactive_call("FCY, box this lap.".into());

        let call = entry(Role::Assistant, "[Proactive call] FCY, box this lap.");
        let expected = vec![
            entry(Role::User, "Gap behind?"),
            entry(Role::Assistant, "Ruiz is 1.4 seconds behind."),
            call.clone(),
        ];
        assert_eq!(transcript.for_answer(), expected);
        assert_eq!(transcript.for_orchestrator(4), expected);

        // A call counts like an exchange: trimmed with the oldest once it's that old
        for i in 0..7 {
            transcript.push_exchange(format!("question {i}"), format!("answer {i}"));
        }
        assert_eq!(transcript.for_answer()[0], call);
        transcript.push_exchange("question 7".into(), "answer 7".into());
        assert!(!transcript.for_answer().contains(&call));
    }

    #[test]
    fn clear_resets_history_and_notes() {
        let mut transcript = SpokenTranscript::new(8);
        transcript.push_exchange("Gap behind?".into(), "Ruiz is 1.4 seconds behind.".into());
        transcript.push_proactive_call("FCY, box this lap.".into());
        transcript.push_note("The pilot didn't hear: box this lap.".into());

        transcript.clear();

        assert!(transcript.for_answer().is_empty());
        assert!(transcript.for_orchestrator(4).is_empty());
        assert!(transcript.take_notes().is_empty());
    }
}
