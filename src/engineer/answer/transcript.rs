//! What was said on the radio in the turns before, kept by desktop rather than by a provider:
//! Easy and Hard can be different providers from one turn to the next, so each turn sends them
//! this instead of a provider's message array. It has only what was spoken, never old snapshots or
//! tool results. Notes for the next turn (unheard answers, pit changes whose turn was lost) go
//! with its question, as v1's do (see `Engineer::unheard`).

use serde::Serialize;
use std::collections::VecDeque;

/// How many exchanges [`SpokenTranscript::for_answer`] keeps (the design's 6–10)
pub const ANSWER_EXCHANGES: usize = 8;
/// How many exchanges [`SpokenTranscript::for_orchestrator`] is asked for (the design's 3–5)
#[allow(dead_code)] // the website picks the Orchestrator's own
pub const ORCHESTRATOR_EXCHANGES: usize = 4;
/// How many proactive calls [`SpokenTranscript::for_commentary`] keeps alongside the last pilot
/// exchange
pub const COMMENTARY_PROACTIVE_CALLS: usize = 3;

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
#[derive(Clone)]
enum Said {
    /// The pilot's question and the engineer's spoken answer
    Exchange { user: String, assistant: String },
    /// A call the engineer made on its own, already prefixed for the model
    ProactiveCall(String),
}

/// The last exchanges and proactive calls said on the radio.
///
/// Calls stay in order between the exchanges and are trimmed with them, oldest first. As many calls
/// as exchanges are kept at most: the transcript stays bounded when the pilot says nothing for a
/// long time, and an engineer who talks a lot doesn't forget what the pilot said.
#[derive(Clone)]
pub struct SpokenTranscript {
    max_exchanges: usize,
    said: VecDeque<Said>,
}

impl SpokenTranscript {
    /// An empty transcript keeping `max_exchanges` exchanges, and as many proactive calls (see
    /// [`ANSWER_EXCHANGES`]).
    pub fn new(max_exchanges: usize) -> Self {
        Self {
            max_exchanges,
            said: VecDeque::new(),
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
        let is_call = |said: &Said| matches!(said, Said::ProactiveCall(_));
        let calls = self.said.iter().filter(|said| is_call(said)).count();
        if calls > self.max_exchanges
            && let Some(oldest) = self.said.iter().position(is_call)
        {
            self.said.remove(oldest);
        }
        // The calls before the oldest exchange kept go with the exchanges before it
        let mut exchanges = self.said.iter().filter(|said| !is_call(said)).count();
        while exchanges > self.max_exchanges
            || (exchanges == self.max_exchanges && self.said.front().is_some_and(is_call))
        {
            if self.said.pop_front().is_some_and(|said| !is_call(&said)) {
                exchanges -= 1;
            }
        }
    }

    /// Everything kept, oldest first, for Easy and Hard.
    pub fn for_answer(&self) -> Vec<TranscriptEntry> {
        entries(self.said.iter())
    }

    /// The last pilot exchange and up to the last [`COMMENTARY_PROACTIVE_CALLS`] proactive calls,
    /// in chronological order, for unasked commentary remarks.
    pub fn for_commentary(&self) -> Vec<TranscriptEntry> {
        let last_exchange = self
            .said
            .iter()
            .rposition(|said| matches!(said, Said::Exchange { .. }));
        let first_call = self
            .said
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, said)| matches!(said, Said::ProactiveCall(_)))
            .nth(COMMENTARY_PROACTIVE_CALLS - 1)
            .map_or(0, |(i, _)| i);
        entries(self.said.iter().enumerate().filter_map(|(i, said)| {
            let keep = match said {
                Said::Exchange { .. } => Some(i) == last_exchange,
                Said::ProactiveCall(_) => i >= first_call,
            };
            keep.then_some(said)
        }))
    }

    /// The last `max_exchanges` exchanges and the proactive calls among and after them, oldest
    /// first, for the Orchestrator (see [`ORCHESTRATOR_EXCHANGES`]). Everything kept if there are
    /// fewer exchanges.
    #[cfg_attr(not(test), allow(dead_code))] // the website picks the Orchestrator's own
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

    /// Forgets everything kept, for a new session, weekend or a manual reset.
    pub fn clear(&mut self) {
        self.said.clear();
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

/// Normalizes `transcript` followed by `current_user` into a message sequence that always starts
/// with `Role::User`, strictly alternates `User` and `Assistant`, and ends with `Role::User`.
///
/// Leading `Assistant` entries (proactive/commentary calls played before the pilot's first turn)
/// are prefixed onto the first `User` entry (or onto `current_user` when `transcript` has no
/// `User` entries), and consecutive entries with the same role are merged with `"\n\n"`.
pub fn normalize_messages(
    transcript: &[TranscriptEntry],
    current_user: String,
) -> Vec<TranscriptEntry> {
    let mut leading = Vec::new();
    let mut iter = transcript
        .iter()
        .filter(|entry| !entry.text.trim().is_empty())
        .peekable();
    while let Some(entry) = iter.peek() {
        if entry.role != Role::Assistant {
            break;
        }
        leading.push(entry.text.as_str());
        iter.next();
    }

    let mut messages: Vec<TranscriptEntry> = Vec::new();
    for entry in iter {
        if let Some(last) = messages.last_mut()
            && last.role == entry.role
        {
            last.text.push_str("\n\n");
            last.text.push_str(&entry.text);
        } else {
            messages.push(entry.clone());
        }
    }

    if let Some(last) = messages.last_mut()
        && last.role == Role::User
    {
        last.text.push_str("\n\n");
        last.text.push_str(&current_user);
    } else {
        messages.push(TranscriptEntry {
            role: Role::User,
            text: current_user,
        });
    }

    if !leading.is_empty() {
        let prefix = leading.join("\n\n");
        let first = &mut messages[0];
        first.text = format!("{prefix}\n\n{}", first.text);
    }
    messages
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

        // Trimmed with the exchange it came after
        for i in 0..7 {
            transcript.push_exchange(format!("question {i}"), format!("answer {i}"));
        }
        assert_eq!(transcript.for_answer()[2], call);
        transcript.push_exchange("question 7".into(), "answer 7".into());
        assert!(!transcript.for_answer().contains(&call));
        assert_eq!(transcript.for_answer().len(), 16);
    }

    #[test]
    fn many_calls_dont_push_out_what_the_pilot_said() {
        let mut transcript = SpokenTranscript::new(8);
        transcript.push_exchange("Front left feels dead.".into(), "Copy.".into());
        for i in 0..20 {
            transcript.push_proactive_call(format!("call {i}"));
        }
        let said = transcript.for_answer();
        assert_eq!(said.len(), 10);
        assert_eq!(said[0], entry(Role::User, "Front left feels dead."));
        assert_eq!(said[2], entry(Role::Assistant, "[Proactive call] call 12"));
        assert_eq!(said[9], entry(Role::Assistant, "[Proactive call] call 19"));
    }

    #[test]
    fn clear_resets_history() {
        let mut transcript = SpokenTranscript::new(8);
        transcript.push_exchange("Gap behind?".into(), "Ruiz is 1.4 seconds behind.".into());
        transcript.push_proactive_call("FCY, box this lap.".into());

        transcript.clear();

        assert!(transcript.for_answer().is_empty());
        assert!(transcript.for_orchestrator(4).is_empty());
        assert!(transcript.for_commentary().is_empty());
    }

    #[test]
    fn for_commentary_keeps_last_exchange_and_last_three_proactive_calls_in_order() {
        let mut transcript = SpokenTranscript::new(8);
        assert!(transcript.for_commentary().is_empty());

        // Calls only: capped at 3
        for i in 0..5 {
            transcript.push_proactive_call(format!("early {i}"));
        }
        assert_eq!(
            transcript.for_commentary(),
            vec![
                entry(Role::Assistant, "[Proactive call] early 2"),
                entry(Role::Assistant, "[Proactive call] early 3"),
                entry(Role::Assistant, "[Proactive call] early 4"),
            ]
        );

        // Mix of exchanges and calls: keeps only the latest exchange and the 3 latest calls,
        // preserving their original chronological order
        let mut transcript = SpokenTranscript::new(8);
        transcript.push_exchange("Old question?".into(), "Old answer.".into());
        transcript.push_proactive_call("call 0".into());
        transcript.push_proactive_call("call 1".into());
        transcript.push_exchange("Gap behind?".into(), "Two seconds.".into());
        transcript.push_proactive_call("call 2".into());
        transcript.push_proactive_call("call 3".into());

        assert_eq!(
            transcript.for_commentary(),
            vec![
                entry(Role::Assistant, "[Proactive call] call 1"),
                entry(Role::User, "Gap behind?"),
                entry(Role::Assistant, "Two seconds."),
                entry(Role::Assistant, "[Proactive call] call 2"),
                entry(Role::Assistant, "[Proactive call] call 3"),
            ]
        );

        // Exchanges only: keeps only the last exchange
        let mut transcript = SpokenTranscript::new(8);
        for i in 0..4 {
            transcript.push_exchange(format!("q{i}"), format!("a{i}"));
        }
        assert_eq!(
            transcript.for_commentary(),
            vec![entry(Role::User, "q3"), entry(Role::Assistant, "a3")]
        );
    }

    #[test]
    fn normalize_messages_guarantees_alternating_user_first() {
        // Empty transcript
        assert_eq!(
            normalize_messages(&[], "Fuel?".into()),
            vec![entry(Role::User, "Fuel?")]
        );
        // Leading proactive calls before any pilot turn fold into current_user
        assert_eq!(
            normalize_messages(
                &[entry(Role::Assistant, "[Proactive call] Best lap.")],
                "Gap?".into()
            ),
            vec![entry(Role::User, "[Proactive call] Best lap.\n\nGap?")]
        );
        // Leading proactive calls + exchange + consecutive trailing proactive calls
        let raw = vec![
            entry(Role::Assistant, "[Proactive call] Best lap."),
            entry(Role::Assistant, "[Proactive call] Clean exit."),
            entry(Role::User, "Gap?"),
            entry(Role::Assistant, "Two seconds."),
            entry(Role::Assistant, "[Proactive call] Moreau pitted."),
        ];
        assert_eq!(
            normalize_messages(&raw, "Fuel?".into()),
            vec![
                entry(
                    Role::User,
                    "[Proactive call] Best lap.\n\n[Proactive call] Clean exit.\n\nGap?"
                ),
                entry(Role::Assistant, "Two seconds.\n\n[Proactive call] Moreau pitted."),
                entry(Role::User, "Fuel?"),
            ]
        );
    }

    #[test]
    fn normalize_messages_skips_empty_and_whitespace_entries() {
        let raw = vec![
            entry(Role::Assistant, "   "),
            entry(Role::User, "Gap?"),
            entry(Role::Assistant, ""),
            entry(Role::User, "Fuel?"),
            entry(Role::Assistant, "Ten laps."),
            entry(Role::User, "Tyres?"),
            entry(Role::Assistant, "\n\t "),
        ];
        assert_eq!(
            normalize_messages(&raw, "Pit?".into()),
            vec![
                entry(Role::User, "Gap?\n\nFuel?"),
                entry(Role::Assistant, "Ten laps."),
                entry(Role::User, "Tyres?\n\nPit?"),
            ]
        );
    }
}
