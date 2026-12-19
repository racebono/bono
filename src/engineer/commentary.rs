//! The race engineer's unasked remarks: what happens on track that's worth one, and the mood of
//! the session that colours how he talks. Every simulator, every kind of session.
//!
//! The data thread publishes a [`PulseSample`](pulse::PulseSample) about once a second. The
//! [session](session::CommentarySession) hands it to a [worker](worker) in the background, whose
//! [`PulseTracker`](pulse::PulseTracker) picks the moments worth a word. Bono Cloud writes each
//! into a [`QueuedCommentary`], which the engineer says when the radio is quiet.

pub mod mood;
pub mod pulse;
pub mod session;
pub mod worker;

use crate::config::ArrayStr;

/// What became of a moment once it was handed over to be spoken
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentaryOutcome {
    /// The pilot heard it
    Played,
    /// Nobody heard it: it expired, something more important took its place, or it failed
    Dropped,
    /// The engineer had nothing to say about it
    Silenced,
}

/// A remark ready to be said
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedCommentary {
    /// The moment it's about
    pub id: u64,
    pub text: String,
    pub lang: ArrayStr<2>,
    /// The session it's about, and when in it the moment was
    pub epoch: i64,
    pub baseline_session_time_s: f64,
    /// Still worth hearing once the player has finished
    pub allow_after_finish: bool,
    /// Warns the pilot of something to act on (see [`CommentaryMoment::warning`]): it waits longer
    /// for a straight than the rest
    ///
    /// [`CommentaryMoment::warning`]: pulse::CommentaryMoment::warning
    pub warning: bool,
    /// The player's place in class that it's only true in, if it's about a pass or a battle
    pub place: Option<i64>,
}
