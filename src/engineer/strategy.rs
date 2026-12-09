//! Engineer v2's strategy engine (`ENGINEER_V2_STRATEGY.md`): calibration from every session's
//! laps and stops, then, in races, one full-field simulator and a depth-1 search over our moves
//! for the end of this lap.
//!
//! Plain Rust over data passed in, keeping no globals.

pub mod calibration;
pub mod math;
#[cfg(test)]
mod offline;
pub mod priors;
pub mod search;
pub mod simulator;
pub mod worker;

/// A tyre compound as LMU names it. Names differ by car and language, so only wet or dry is read
/// from the name; v1 mounts matched sets, so one compound stands for all four tyres.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Compound {
    /// The name as the standings or the pit menu give it
    pub name: String,
    pub wet: bool,
}

impl Compound {
    /// A name holding "wet", "rain" or "inter" (any case) is a wet compound, anything else a dry
    /// slick
    pub fn from_name(name: &str) -> Self {
        let lower = name.to_lowercase();
        let wet = ["wet", "rain", "inter"].iter().any(|w| lower.contains(w));
        Self {
            name: name.to_owned(),
            wet,
        }
    }
}

/// One corner's tyre on a simulated car. Corners go FL, FR, RL, RR, as `sim::pit::Corner`
#[derive(Clone, Debug, PartialEq)]
pub struct CornerTyre {
    pub compound: Compound,
    /// Laps this corner's tyre has run; a used tyre starts at the laps its tread is worth
    pub laps: f64,
    /// Ours only: tread left (%)
    pub tread_pct: Option<f64>,
    pub flat: bool,
    pub detached: bool,
}

impl CornerTyre {
    /// Four corners of one compound, `laps` laps old, with `tread_pct` left
    pub fn matched(compound: &Compound, laps: f64, tread_pct: Option<f64>) -> [CornerTyre; 4] {
        std::array::from_fn(|_| CornerTyre {
            compound: compound.clone(),
            laps,
            tread_pct,
            flat: false,
            detached: false,
        })
    }
}

/// How much fuel or virtual energy a stop adds
#[derive(Clone, Debug, PartialEq)]
pub enum FuelTarget {
    /// Enough to reach the flag
    ToFlag,
    /// A full tank, or 100% energy
    Full,
    /// Enough for this many laps, short of the flag
    ShortFillLaps(f64),
}

/// What a stop does
#[derive(Clone, Debug, PartialEq)]
pub struct PitServiceChoice {
    /// The compound fitted, or kept when `change_tyres` is false
    pub compound: Compound,
    /// All four tyres changed, else all four kept
    pub change_tyres: bool,
    pub fuel: FuelTarget,
    pub repair_bodywork: bool,
}

/// One of our moves for the end of the current lap
#[derive(Clone, Debug, PartialEq)]
pub enum Move {
    StayOut,
    BoxNow(PitServiceChoice),
    /// Box with `service` if the target stays out this lap, else stay out
    BoxOpposite {
        target_vehicle_id: i64,
        service: PitServiceChoice,
    },
    /// Box with `service` if the target pits this lap, else stay out
    Mirror {
        target_vehicle_id: i64,
        service: PitServiceChoice,
    },
}

/// A move's paired lead over the next, in both units, over the same simulated races
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LeadDelta {
    /// Class positions gained (positive: this move finishes higher)
    pub pos_mean: f64,
    pub pos_se: f64,
    /// Seconds gained at the flag
    pub time_s_mean: f64,
    pub time_s_se: f64,
}

/// What woke the engine to refit and re-root its search
#[derive(Clone, Debug, PartialEq)]
pub enum WakeEvent {
    /// We finished a lap
    LapFinished,
    /// A flat or detached wheel, detached parts, or our damage past its threshold
    Damage,
    /// The session phase or the full-course yellow changed
    PhaseChanged,
    /// The rain level or the wetness step changed
    WeatherChanged,
    /// A class rival's pit state changed
    RivalPitStateChanged { vehicle_id: i64, pit: RivalPit },
    /// Our own pit stop finished
    OurStopFinished,
    /// The pit menu didn't take a stop the analyst called: what it offers may have changed
    PitMenuChanged,
    /// The weather surprise crossed its threshold
    WeatherSurprise,
}

/// How a class rival's pit state changed, from its `pit_state` in the standings. LMU reports
/// `none`, `requested`, `entering` (in the pit lane, on the way to its box) and `exiting` (from
/// arriving at the box until it drives off), then NULL to the lane's end and `none` back on track;
/// `stopped` never appears. From none to requested is `Requested`; to entering, or to exiting when
/// the entry wasn't seen, is `Entered`; back to none, the stop done or a request cancelled, is
/// `Left`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RivalPit {
    Requested,
    Entered,
    Left,
}
