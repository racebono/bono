//! Engineer v2's analyst (`ENGINEER_V2_ANALYST.md`): the slow background strategist that keeps a
//! living race brief for the answer path and writes proactive race calls.

#[cfg_attr(not(test), allow(dead_code))]
// used by the analyst worker and the answer path, still to be built
pub mod brief;

#[cfg_attr(not(test), allow(dead_code))]
// used by the analyst worker, still to be built
pub mod gate;

#[cfg_attr(not(test), allow(dead_code))]
// used by the analyst worker, still to be built
pub mod digest;

#[cfg_attr(not(test), allow(dead_code))]
// used by the analyst worker, still to be built
pub mod prompt;

#[cfg_attr(not(test), allow(dead_code))]
// used by the analyst worker, still to be built
pub mod client;

#[cfg_attr(not(test), allow(dead_code))]
// scored by the strategy engine, still to be wired
pub mod plan;

#[cfg_attr(not(test), allow(dead_code))]
// started by the engineer, still to be wired
pub mod worker;
