//! The race analyst: the slow background strategist that keeps a living race brief for the
//! answer path and writes proactive race calls.

#[cfg(test)]
mod bench;
pub use crate::engineer::strategy::autopit;
pub mod brief;
pub mod client;
pub mod digest;
pub mod gate;
pub use crate::engineer::strategy::plan;
pub mod prompt;
pub mod session;
pub mod worker;
