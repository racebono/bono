//! What the engineer's scheduled requests count from: the game clock and the laps the pilot
//! completes, added up across sessions, and the latest result of every condition.

use super::*;
use crate::engineer::commentary::pulse::PulseSample;
use std::collections::BTreeSet;

/// A scheduled request's condition, as the data thread knows it
pub type ConditionId = u64;

/// The latest check of a condition
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionState {
    /// The statement returned at least one row
    True,
    /// The statement returned no rows
    False,
    /// The statement failed
    Failed,
}

/// Wire-compatibility stub for `/api/cloud/v1/answer`'s `situation.brief_status` until the cloud
/// backend retires the field; desktop always sends [`BriefStatus::Absent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum BriefStatus {
    Fresh,
    /// Something it was to be dropped on has happened, and a new one is on its way
    Stale,
    /// There is none
    Absent,
}

/// A car's last complete lap, as `lap_stats` has it
#[derive(Clone, Copy, Debug)]
pub struct LastLap {
    pub vehicle: i64,
    pub lap: i64,
    /// The official time, else the telemetry's
    pub time_s: Option<f64>,
    /// Whether it was invalid; none while the line may yet cancel it (see
    /// `derived::Stream::verdict_pending`)
    pub invalid: Option<bool>,
    /// Driven whole, without a stop or a full course yellow
    pub green: bool,
    /// Litres it used, none when not measured
    pub fuel_used_l: Option<f64>,
    /// Percent of virtual energy it used, none when the car's isn't a fraction (see
    /// `derived::Lap::energy_used_pct`)
    pub energy_used_pct: Option<f64>,
    /// Closest non-pit on-track gap ahead on the lap (s)
    pub min_gap_ahead_s: Option<f64>,
    /// Share of non-pit samples within 1 s of a car ahead (0–1)
    pub close_ahead_share: Option<f64>,
    /// Slower-class cars overtaken on track on the lap
    pub slower_cars_lapped: i64,
    /// Faster-class cars that lapped this car on the lap
    pub faster_cars_passed_by: i64,
    /// Whether this car closely followed a same-class car on the lap
    pub same_class_close: bool,
}

/// How far a leading car is ahead of the player in the race, as `cars_now` has it
/// (`race_gap_to_player_s`, `race_laps_to_player`)
#[derive(Clone, Copy, Debug)]
pub struct LeaderGap {
    pub vehicle: i64,
    pub seconds: Option<f64>,
    pub laps: Option<i64>,
}

/// A tyre's wear, as `wheels_now` has it
#[derive(Clone, Copy, Debug, Default)]
pub struct TyreWear {
    pub life_left_pct: Option<f64>,
    /// This stint's wear per lap, in percent
    pub per_lap_pct: Option<f64>,
}

/// The active game session in the recording's current epoch, without the simulator id (see
/// [`Progress::game_session`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSession {
    pub key: String,
    pub session_type: crate::provider::bono_cloud::SessionType,
    pub expected_minutes: u32,
}

/// What the data thread has measured, published about once a second for the engineer's schedule
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// Goes up with every snapshot, so a reader can tell a new one from one it has seen
    pub seq: u64,
    /// The recording's current weekend
    pub weekend: Option<i64>,
    /// The recording's current epoch
    pub epoch: Option<i64>,
    /// The reasons of the epochs started since the last snapshot, oldest first
    pub new_epochs: Vec<String>,
    /// The current session's type
    pub session_type: Option<String>,
    /// The active game session in the recording's current epoch, once both track and session
    /// type are known (excluding empty/lobby rows)
    pub session: Option<LiveSession>,
    /// The pilot's fuel and virtual energy outlook, for `quick`, with the car it's of (see
    /// `derived::strategy_line`)
    pub strategy: Option<(i64, String)>,
    /// The strategy search's outlook, for `quick`'s `STRATEGY_NOW` in place of `strategy` (whose
    /// text it ends with), with the car it's of; none outside races and until the search has
    /// published one (see `feed::strategy_now_line`)
    pub strategy_now: Option<(i64, String)>,
    pub fuel_save: Option<(i64, String)>,
    pub fuel_profile: Option<super::derived::fuel_save::FuelSaveProfile>,
    pub fuel_capabilities: Option<super::derived::fuel_save::CarFuelCapabilities>,
    pub short_shift: Option<super::derived::fuel_save::ShortShiftProfile>,
    pub last_lap_saving_obs: Option<(i64, i64, super::derived::fuel_save::LapSavingObs)>,
    /// The player's last complete lap, for `quick`'s `LAPS`
    pub last_lap: Option<LastLap>,
    /// The race gaps to the player of the cars leading the race or a class, for `quick`'s `LAPS`,
    /// with the car they're to
    pub leader_gaps: Option<(i64, Vec<LeaderGap>)>,
    /// The player's tyres' wear, by wheel, for `quick`'s `TYRES`, with the car they're of
    pub tyre_wear: Option<(i64, [TyreWear; 4])>,
    /// The evidence for dry or wet tyres while conditions change, for `quick`'s `CONDITIONS`, with
    /// the car it's of (see `derived::conditions_line`)
    pub changing_conditions: Option<(i64, String)>,
    /// The races still to start, their length and plan, for `quick` (see
    /// `derived::sessions_line`)
    pub sessions: Option<String>,
    /// Seconds of game clock, added up across sessions (see [`Counters`])
    pub clock_s: f64,
    /// Laps the pilot completed, added up across sessions (see [`Counters`])
    pub laps: u64,
    /// The latest check of every condition
    pub conditions: BTreeMap<ConditionId, ConditionState>,
    /// The conditions checked for this snapshot: the others weren't reached within the tick's
    /// budget, and their result in `conditions` is an older one
    pub checked: BTreeSet<ConditionId>,
    /// The player's race now, for the race analyst's wake gate: none outside races, and while the
    /// tables of how things are now aren't written (see `derived::race_now`)
    pub race: Option<RaceNow>,
    /// The session for the engineer's commentary, in every kind of session: none while the tables
    /// of how things are now aren't written (see `pulse::pulse_sample`)
    pub pulse: Option<PulseSample>,
}

impl Progress {
    /// The active [`crate::provider::bono_cloud::GameSession`] for `sim`, if the recording's
    /// current epoch has one.
    pub fn game_session(
        &self,
        sim: &'static str,
    ) -> Option<crate::provider::bono_cloud::GameSession> {
        let session = self.session.as_ref()?;
        Some(crate::provider::bono_cloud::GameSession {
            key: session.key.clone(),
            sim,
            session_type: session.session_type,
            expected_minutes: session.expected_minutes,
            weekend: self.weekend,
        })
    }
}

/// The player's race as the race analyst's wake gate reads it, from `race_state`, `cars_now` and
/// `wheels_now`
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RaceNow {
    pub session_time_s: f64,
    /// The player's lap
    pub lap: u32,
    /// The session's phase (`green`, `full_course_yellow`, ...), if the simulator reports it
    pub phase: Option<String>,
    pub under_fcy: bool,
    /// The most damaged mechanical part (0-1)
    pub max_damage: f64,
    /// Worst-wheel suspension damage (0-1)
    pub suspension_damage: f64,
    /// Aerodynamic damage (0-1)
    pub aero_damage: f64,
    /// True when the simulator reported an explicit aero-damage reading (not NULL/stale REST drop).
    pub aero_damage_known: bool,
    /// Bodywork damage summed over the zones (1 some, 2 more a zone)
    pub body_damage: u32,
    pub parts_detached: bool,
    /// A tyre flat or a wheel detached
    pub tire_flat_or_detached: bool,
    pub engine_overheating: bool,
    pub penalties: u32,
    pub track_limit_points_left: Option<u32>,
    /// The pit window is open
    pub in_pit_window: bool,
    pub pit_stops: u32,
    /// 1-based race lap on which our current stint started (`stints.start_lap`, `0` = default -> `1`)
    pub stint_start_lap: u32,
    /// Current front/rear compounds reported for our car
    pub front_compound: Option<String>,
    pub rear_compound: Option<String>,
    /// Whether our car is currently in pit lane
    pub in_pit_lane: bool,
    /// Whether our car has finished, DNF'd, been DQ'd, or retired to the garage
    pub finished_or_retired: bool,
    /// Current fuel remaining in litres (`stints.fuel_l`), for true push-burn margin checks
    pub fuel_left_l: Option<f64>,
    /// Current virtual energy remaining in percent (`stints.energy_left_pct`)
    pub energy_left_pct: Option<f64>,
    /// Fractional progress through the current lap (`stints.lap_fraction`, 0..=1)
    pub lap_fraction: Option<f64>,
    /// Estimated fractional laps needed from now to the chequered flag (`stints.laps_needed`)
    pub laps_needed: Option<f64>,
}

/// The furthest the session clock can step back without the recorder starting a new epoch (see
/// `went_back` in `bono_sim::recorder`), in seconds
const SMALL_REWIND_S: f64 = 1.0;

/// The game clock and the laps the pilot completes, added up across sessions. Each observation
/// adds how far the session clock and the lap count moved forward since the last one, only within
/// one epoch: a new epoch, or a missing value, starts a new baseline instead of a jump, and a
/// paused or rewound clock adds nothing. Laps count only past the most seen in the epoch, so a
/// count that dips and recovers isn't counted twice. A lap added while the pilot is in the garage
/// isn't a lap driven (the game adds one on returning to the garage after a lap), so it moves the
/// baseline without counting.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    epoch: Option<i64>,
    session_time_s: Option<f64>,
    /// The most completed laps seen since the baseline
    laps_completed: Option<i64>,
    clock_s: f64,
    laps: u64,
}

impl Counters {
    /// Takes the newest values of the pilot's session clock and completed laps, and whether the
    /// pilot is in the garage
    pub(crate) fn observe(
        &mut self,
        epoch: Option<i64>,
        session_time_s: Option<f64>,
        laps_completed: Option<i64>,
        in_garage: bool,
    ) {
        let mut session_time_s = session_time_s;
        let mut laps_completed = laps_completed;
        if epoch == self.epoch {
            if let (Some(last), Some(now)) = (self.session_time_s, session_time_s) {
                if now > last {
                    self.clock_s += now - last;
                } else if last - now <= SMALL_REWIND_S {
                    // The recorder keeps a step back this small in the same epoch: counting on
                    // from it would count the same stretch of clock twice
                    session_time_s = Some(last);
                }
            }
            if let (Some(most), Some(now)) = (self.laps_completed, laps_completed) {
                if now > most && !in_garage {
                    self.laps += (now - most) as u64;
                }
                laps_completed = Some(now.max(most));
            }
        }
        self.epoch = epoch;
        self.session_time_s = session_time_s;
        self.laps_completed = laps_completed;
    }

    /// Seconds of game clock counted so far
    pub(crate) fn clock_s(&self) -> f64 {
        self.clock_s
    }

    /// Laps completed so far
    pub(crate) fn laps(&self) -> u64 {
        self.laps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_epoch_starting_higher_adds_nothing() {
        // The writer resuming: a new epoch that carries on from further along
        let mut counters = Counters::default();
        counters.observe(Some(1), Some(100.0), Some(3), false);
        counters.observe(Some(2), Some(400.0), Some(5), false);
        assert_eq!((counters.clock_s(), counters.laps()), (0.0, 0));
        counters.observe(Some(2), Some(401.0), Some(6), false);
        assert_eq!((counters.clock_s(), counters.laps()), (1.0, 1));
    }

    #[test]
    fn small_rewind_is_not_counted_twice() {
        let mut counters = Counters::default();
        counters.observe(Some(1), Some(100.0), None, false);
        counters.observe(Some(1), Some(99.2), None, false);
        counters.observe(Some(1), Some(100.5), None, false);
        assert!((counters.clock_s() - 0.5).abs() < 1e-9);

        // Further back is a new baseline, as the recorder would start a new epoch there
        counters.observe(Some(1), Some(50.0), None, false);
        counters.observe(Some(1), Some(51.0), None, false);
        assert!((counters.clock_s() - 1.5).abs() < 1e-9);
    }

    #[test]
    fn laps_dipping_and_recovering_count_once() {
        // A scoring row with an older lap count, between two newer ones
        let mut counters = Counters::default();
        for laps in [3, 4, 3, 4, 5] {
            counters.observe(Some(1), None, Some(laps), false);
        }
        assert_eq!(counters.laps(), 2);
    }

    #[test]
    fn missing_values_add_nothing() {
        let mut counters = Counters::default();
        counters.observe(Some(1), Some(10.0), Some(2), false);
        counters.observe(Some(1), Some(11.0), Some(3), false);
        counters.observe(Some(1), None, None, false);
        assert_eq!((counters.clock_s(), counters.laps()), (1.0, 1));

        // The values after the gap are a new baseline, not a jump from before it.
        counters.observe(Some(1), Some(20.0), Some(6), false);
        assert_eq!((counters.clock_s(), counters.laps()), (1.0, 1));
        counters.observe(Some(1), Some(21.5), Some(7), false);
        assert_eq!((counters.clock_s(), counters.laps()), (2.5, 2));
    }

    #[test]
    fn laps_added_in_the_garage_are_not_counted() {
        // The game adds a lap on returning to the garage after a lap: the lap was counted when the
        // line was crossed
        let mut counters = Counters::default();
        counters.observe(Some(1), None, Some(6), false);
        counters.observe(Some(1), None, Some(7), false);
        assert_eq!(counters.laps(), 1);
        counters.observe(Some(1), None, Some(8), true);
        counters.observe(Some(1), None, Some(8), true);
        assert_eq!(counters.laps(), 1);

        // Leaving the garage doesn't count it afterwards, but the laps driven from there on do
        counters.observe(Some(1), None, Some(8), false);
        assert_eq!(counters.laps(), 1);
        counters.observe(Some(1), None, Some(9), false);
        assert_eq!(counters.laps(), 2);
    }
}
