//! The race engineer's unasked remarks: what happens on track that's worth one, and the mood of
//! the session that colours how he talks. Every simulator, every kind of session.

pub mod mood;
pub mod pulse;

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
