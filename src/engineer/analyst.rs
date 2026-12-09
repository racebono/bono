//! Engineer v2's analyst (`ENGINEER_V2_ANALYST.md`): the slow background strategist that keeps a
//! living race brief for the answer path and writes proactive race calls.

#[cfg(test)]
mod bench;
pub mod autopit;
pub mod brief;
pub mod client;
pub mod digest;
pub mod gate;
#[cfg_attr(not(test), allow(dead_code))]
// scored by the strategy engine, still to be wired
pub mod plan;
pub mod prompt;
pub mod session;
pub mod worker;
