//! The strategy engine: calibration from every session's laps and stops, then, in races, one
//! full-field simulator and a depth-1 search over our moves for the end of this lap.
//!
//! Plain Rust over data passed in, keeping no globals.

pub mod autopit;
pub mod calibration;
pub mod controller;
pub mod digest;
pub mod fuel_plan;
pub mod fuel_tracker;
pub mod math;
#[cfg(test)]
mod offline;
pub mod orders;
pub mod plan;
pub mod priors;
pub mod search;
pub mod simulator;
pub mod worker;

use std::collections::BTreeMap;

/// Default end-of-saving-stint fuel/VE safety cushion in laps (overridden when
/// `DriverStrategyOrders.fuel_margin_laps` is explicitly set).
pub const DEFAULT_SAVE_CUSHION_LAPS: f64 = 0.25;

/// Coarse strategic goal of a fuel/VE saving move, used as the stable key in
/// `StrategyFlipTracker` and `held_for` so small `save_pct` drift never causes flip churn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SaveGoal {
    /// Stretch the current tank to reach the flag without a final splash-and-dash.
    SkipFinalSplash,
    /// Distribute saving across remaining stints to eliminate at least one full pit stop.
    CutStopAcrossRace,
    /// Stretch the current stint to a forecast weather crossover, pit window, or pinned stop lap.
    BridgeToEvent,
    /// Follow an explicit driver per-stint `TargetBurn` / `SavePct` order.
    DriverOrder,
}

impl SaveGoal {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SkipFinalSplash => "skip final splash",
            Self::CutStopAcrossRace => "cut a stop",
            Self::BridgeToEvent => "bridge to event",
            Self::DriverOrder => "driver target",
        }
    }
}

/// One lap-bounded saving phase inside a stint plan.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SavePhase {
    pub save_pct: f64,
    pub bound: Option<orders::PhaseBound>,
}

/// Per-stint saving schedule carried by search moves: either a constant `save_pct` or ordered
/// lap-bounded phases.
#[derive(Clone, Debug, PartialEq)]
pub enum StintSaveSchedule {
    Constant(f64),
    Phases(Vec<SavePhase>),
}

impl From<f64> for StintSaveSchedule {
    fn from(save_pct: f64) -> Self {
        Self::constant(save_pct)
    }
}

impl StintSaveSchedule {
    pub fn constant(save_pct: f64) -> Self {
        let clamped = if save_pct.is_finite() {
            save_pct.clamp(0.0, 95.0)
        } else {
            0.0
        };
        Self::Constant(clamped)
    }

    pub fn phases(mut phases: Vec<SavePhase>) -> Self {
        for p in &mut phases {
            p.save_pct = if p.save_pct.is_finite() {
                p.save_pct.clamp(0.0, 95.0)
            } else {
                0.0
            };
        }
        if phases.is_empty() {
            return Self::Constant(0.0);
        }
        if phases.len() == 1 && phases[0].bound.is_none() {
            return Self::Constant(phases[0].save_pct);
        }
        Self::Phases(phases)
    }

    pub fn save_pct_at(&self, race_lap: u32, stint_lap: u32) -> f64 {
        match self {
            Self::Constant(v) => v.clamp(0.0, 95.0),
            Self::Phases(phases) => {
                let mut stint_end: u32 = 0;
                for phase in phases {
                    match phase.bound {
                        Some(orders::PhaseBound::UntilRaceLap(end)) => {
                            if race_lap < end {
                                return phase.save_pct.clamp(0.0, 95.0);
                            }
                        }
                        Some(orders::PhaseBound::StintLaps(dur)) => {
                            stint_end = stint_end.saturating_add(dur);
                            if stint_lap <= stint_end {
                                return phase.save_pct.clamp(0.0, 95.0);
                            }
                        }
                        None => return phase.save_pct.clamp(0.0, 95.0),
                    }
                }
                phases.last().map_or(0.0, |p| p.save_pct.clamp(0.0, 95.0))
            }
        }
    }

    pub fn max_save_pct(&self) -> f64 {
        match self {
            Self::Constant(v) => if v.is_finite() && *v > 0.0 { *v } else { 0.0 },
            Self::Phases(phases) => phases
                .iter()
                .map(|p| if p.save_pct.is_finite() && p.save_pct > 0.0 { p.save_pct } else { 0.0 })
                .fold(0.0, f64::max),
        }
    }

    pub fn is_multi_phase(&self) -> bool {
        matches!(self, Self::Phases(p) if p.len() > 1)
    }

    pub fn has_any_saving(&self) -> bool {
        self.max_save_pct() > 1e-3
    }

    /// Returns `(start_lap_if_upcoming, save_pct)` for the active or first upcoming saving phase
    /// from `(race_lap, stint_lap)`. When already in a saving phase, returns `Some((None, pct))`.
    pub fn first_saving_phase(
        &self,
        race_lap: u32,
        stint_lap: u32,
        stint_start_lap: u32,
    ) -> Option<(Option<u32>, f64)> {
        match self {
            Self::Constant(v) => (*v > 1e-3).then_some((None, *v)),
            Self::Phases(phases) => {
                let mut stint_end: u32 = 0;
                let mut active_idx = phases.len().saturating_sub(1);
                let mut active_end_lap: Option<u32> = None;
                for (idx, phase) in phases.iter().enumerate() {
                    match phase.bound {
                        Some(orders::PhaseBound::UntilRaceLap(end)) => {
                            if race_lap < end {
                                active_idx = idx;
                                active_end_lap = Some(end);
                                break;
                            }
                        }
                        Some(orders::PhaseBound::StintLaps(dur)) => {
                            stint_end = stint_end.saturating_add(dur);
                            if stint_lap <= stint_end {
                                active_idx = idx;
                                active_end_lap = Some(stint_start_lap.max(1).saturating_add(stint_end));
                                break;
                            }
                        }
                        None => {
                            active_idx = idx;
                            active_end_lap = None;
                            break;
                        }
                    }
                }
                if phases[active_idx].save_pct > 1e-3 {
                    return Some((None, phases[active_idx].save_pct));
                }
                let mut boundary = active_end_lap;
                for phase in &phases[active_idx + 1..] {
                    if phase.save_pct > 1e-3 {
                        return Some((boundary, phase.save_pct));
                    }
                    boundary = match phase.bound {
                        Some(orders::PhaseBound::UntilRaceLap(end)) => Some(end),
                        Some(orders::PhaseBound::StintLaps(dur)) => {
                            boundary.map(|b| b.saturating_add(dur))
                        }
                        None => None,
                    };
                }
                None
            }
        }
    }

    /// Returns `(next_race_lap, next_save_pct)` for the phase immediately after the active one.
    pub fn next_transition_lap(
        &self,
        race_lap: u32,
        stint_lap: u32,
        stint_start_lap: u32,
    ) -> Option<(u32, f64)> {
        let Self::Phases(phases) = self else {
            return None;
        };
        let mut stint_end: u32 = 0;
        for (idx, phase) in phases.iter().enumerate() {
            match phase.bound {
                Some(orders::PhaseBound::UntilRaceLap(end)) => {
                    if race_lap < end {
                        return phases.get(idx + 1).map(|next| (end, next.save_pct));
                    }
                }
                Some(orders::PhaseBound::StintLaps(dur)) => {
                    stint_end = stint_end.saturating_add(dur);
                    if stint_lap <= stint_end {
                        let next_lap = stint_start_lap.max(1).saturating_add(stint_end);
                        return phases.get(idx + 1).map(|next| (next_lap, next.save_pct));
                    }
                }
                None => return None,
            }
        }
        None
    }
}

/// Planned per-stint fuel/VE saving schedule across the current and remaining race stints.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StintFuelPlan {
    /// 1-based race stint number -> planned saving schedule (`0.0..=95.0`, `0.0` = push).
    pub by_stint: BTreeMap<u32, StintSaveSchedule>,
    /// True for `Auto` stop-cutting moves (`SkipFinalSplash`, `CutStopAcrossRace`) that drop to
    /// flat-out push once remaining stints are covered at push burn (+ banked margin). False for
    /// `BridgeToEvent` and explicit `DriverOrder`.
    pub stop_saving_when_banked: bool,
}

impl StintFuelPlan {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn single_stint(stint: u32, save_pct: f64) -> Self {
        let mut by_stint = BTreeMap::new();
        by_stint.insert(stint, StintSaveSchedule::constant(save_pct));
        Self {
            by_stint,
            stop_saving_when_banked: false,
        }
    }

    pub fn save_pct_at(&self, stint: u32, race_lap: u32, stint_lap: u32) -> f64 {
        self.by_stint
            .get(&stint)
            .map_or(0.0, |s| s.save_pct_at(race_lap, stint_lap))
    }

    /// Convenience accessor for constant stints (resolves at lap 1). Prefer [`Self::save_pct_at`]
    /// or [`Self::max_save_pct_for`] whenever lap context or peak save is relevant.
    pub fn save_pct_for(&self, stint: u32) -> f64 {
        self.save_pct_at(stint, 1, 1)
    }

    pub fn max_save_pct_for(&self, stint: u32) -> f64 {
        self.by_stint
            .get(&stint)
            .map_or(0.0, StintSaveSchedule::max_save_pct)
    }

    pub fn is_multi_phase_in(&self, stint: u32) -> bool {
        self.by_stint
            .get(&stint)
            .is_some_and(StintSaveSchedule::is_multi_phase)
    }

    pub fn has_any_saving_in(&self, stint: u32) -> bool {
        self.by_stint
            .get(&stint)
            .is_some_and(StintSaveSchedule::has_any_saving)
    }

    pub fn has_any_saving(&self) -> bool {
        self.by_stint.values().any(StintSaveSchedule::has_any_saving)
    }

    pub fn first_saving_phase(
        &self,
        stint: u32,
        race_lap: u32,
        stint_lap: u32,
        stint_start_lap: u32,
    ) -> Option<(Option<u32>, f64)> {
        self.by_stint
            .get(&stint)
            .and_then(|s| s.first_saving_phase(race_lap, stint_lap, stint_start_lap))
    }
}

/// Active fuel/VE saving state carried on our car (`is_us`) during a simulated race.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveSave {
    /// Per-stint planned saving schedule (1-based stint -> `save_pct` in `[0, 100]`).
    pub plan: StintFuelPlan,
    /// Active saving percentage (`0..100`) on the current stint (`0.0` = flat-out push).
    pub save_pct: f64,
    /// Lap-time penalty (s/lap) applied on the current stint (`Δt(save_pct, η)`).
    pub lap_cost_s: f64,
}

/// A tyre compound as LMU names it. Names differ by car and language, so only wet or dry is read
/// from the name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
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
    /// Remaining cold-tyre temperature deficit (°C) below steady-state operating temperature
    pub warmup_deficit_c: f64,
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
            warmup_deficit_c: 0.0,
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

/// A tyre a stop fits on one corner
#[derive(Clone, Debug, PartialEq)]
pub struct TyreFit {
    pub compound: Compound,
    /// `Some(tread left, %)` for a used tyre from the garage, `None` for a new one
    pub used_tread_pct: Option<f64>,
}

impl TyreFit {
    /// "new Medium", or "used Medium 88%"
    fn text(&self) -> String {
        match self.used_tread_pct {
            None => format!("new {}", self.compound.name),
            Some(tread) => format!("used {} {tread:.0}%", self.compound.name),
        }
    }
}

/// The corners' names, FL FR RL RR
pub(crate) const CORNER_NAMES: [&str; 4] = ["FL", "FR", "RL", "RR"];

/// What a stop does
#[derive(Clone, Debug, PartialEq)]
pub struct PitServiceChoice {
    /// Per corner, FL FR RL RR: `None` keeps the corner's tyre
    pub tyres: [Option<TyreFit>; 4],
    pub fuel: FuelTarget,
    pub repair_bodywork: bool,
    /// Optional per-stint fuel saving plan carried into the post-stop stints (e.g. `BoxNow(Full)`
    /// followed by saving across remaining stints to cut a later stop).
    pub post_stop_plan: Option<StintFuelPlan>,
}

impl PitServiceChoice {
    /// A new set of `compound` on all four corners, without a repair
    pub fn new_set(compound: Compound, fuel: FuelTarget) -> Self {
        Self {
            tyres: std::array::from_fn(|_| {
                Some(TyreFit {
                    compound: compound.clone(),
                    used_tread_pct: None,
                })
            }),
            fuel,
            repair_bodywork: false,
            post_stop_plan: None,
        }
    }

    /// Every tyre kept, without a repair
    pub fn keep(fuel: FuelTarget) -> Self {
        Self {
            tyres: [None, None, None, None],
            fuel,
            repair_bodywork: false,
            post_stop_plan: None,
        }
    }

    /// How many corners take a tyre, new or used
    pub fn corners_changed(&self) -> u8 {
        self.tyres.iter().filter(|t| t.is_some()).count() as u8
    }

    /// The tyres as said aloud: "new Medium", "keep the tyres", "new Medium fronts, keep the
    /// rears", or per corner, "new Medium FL RL, used Medium 88% RR, keep FR"
    pub fn tyres_text(&self) -> String {
        // Each distinct fit (or keep, last) with the corners it goes on
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (c, tyre) in self.tyres.iter().enumerate() {
            let Some(tyre) = tyre else { continue };
            let text = tyre.text();
            match groups.iter_mut().find(|g| g.0 == text) {
                Some(g) => g.1.push(c),
                None => groups.push((text, vec![c])),
            }
        }
        let kept: Vec<usize> = (0..4).filter(|&c| self.tyres[c].is_none()).collect();
        if kept.len() == 4 {
            return "keep the tyres".into();
        }
        // Pairs go by name ("fronts") only when the stop splits the car in two
        let pairs = groups.len() + usize::from(!kept.is_empty()) == 2;
        let corners_text = |corners: &[usize]| corners_text(corners, pairs);
        let mut parts: Vec<String> = groups
            .into_iter()
            .map(|(text, corners)| match corners_text(&corners) {
                None => text,
                Some(corners) => format!("{text} {corners}"),
            })
            .collect();
        if let Some(corners) = corners_text(&kept) {
            let pair = kept.len() == 2 && !corners.contains(' ');
            let the = if pair || corners.ends_with("side") {
                "the "
            } else {
                ""
            };
            parts.push(format!("keep {the}{corners}"));
        }
        parts.join(", ")
    }
}

/// Corners as said aloud: `None` for all four; with `pairs`, "fronts", "rears", "left side" or
/// "right side"; else their names, "FL RL"
fn corners_text(corners: &[usize], pairs: bool) -> Option<String> {
    let text = match corners {
        [] | [0, 1, 2, 3] => return None,
        [0, 1] if pairs => "fronts".into(),
        [2, 3] if pairs => "rears".into(),
        [0, 2] if pairs => "left side".into(),
        [1, 3] if pairs => "right side".into(),
        _ => corners
            .iter()
            .map(|&c| CORNER_NAMES[c])
            .collect::<Vec<_>>()
            .join(" "),
    };
    Some(text)
}

/// Our tyres left for the rest of the weekend, as the pit menu lists them. The default is
/// unlimited new sets and no per-corner menu
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TyreInventory {
    /// New dry tyres left; `None`: unlimited. Wets are always free
    pub new_dry_left: Option<u32>,
    /// Per corner, FL FR RL RR, the used tyres its menu row lists
    pub used: [Vec<TyreFit>; 4],
    /// The menu fits each corner on its own; without it only matched new sets and keep
    pub per_corner: bool,
    /// The menu fits one compound to every changed corner and no used tyres
    pub one_compound: bool,
}

/// A used tyre matches a listed one within this much tread (%): the text rounds it to a whole
/// percent
pub(crate) const USED_TREAD_MATCH_PCT: f64 = 0.5;

impl TyreInventory {
    /// Whether a stop may fit `tyres` (per corner, `None` keeps it), else the rule it breaks
    pub fn allows(&self, tyres: &[Option<TyreFit>; 4]) -> Result<(), String> {
        let fitted: Vec<&TyreFit> = tyres.iter().flatten().collect();
        if fitted.is_empty() {
            return Err("the plan changes no tyre".into());
        }
        let new_dry = fitted
            .iter()
            .filter(|f| f.used_tread_pct.is_none() && !f.compound.wet)
            .count() as u32;
        if let Some(left) = self.new_dry_left
            && new_dry > left
        {
            return Err(match left {
                1 => "only 1 new dry tyre is left".into(),
                n => format!("only {n} new dry tyres are left"),
            });
        }
        let same = |a: &Compound, b: &Compound| a.name.eq_ignore_ascii_case(&b.name);
        let one_compound = fitted
            .iter()
            .all(|f| same(&f.compound, &fitted[0].compound));
        let any_used = fitted.iter().any(|f| f.used_tread_pct.is_some());
        if !self.per_corner && !(fitted.len() == 4 && one_compound && !any_used) {
            return Err("the pit menu fits only a new set of four or keeps the tyres".into());
        }
        if self.one_compound && !one_compound {
            return Err("the pit menu fits one compound to every changed tyre".into());
        }
        if self.one_compound && any_used {
            return Err("the pit menu doesn't fit used tyres".into());
        }
        for (c, tyre) in tyres.iter().enumerate() {
            let Some(TyreFit {
                compound,
                used_tread_pct: Some(tread),
            }) = tyre
            else {
                continue;
            };
            if self.used_at(c, compound, *tread).is_none() {
                return Err(format!(
                    "no used {} {tread:.0}% is listed for {}",
                    compound.name, CORNER_NAMES[c]
                ));
            }
        }
        Ok(())
    }

    /// Takes the tyres a stop fits from the inventory; `removed`, the tyres it takes off, join
    /// their corners' used tyres when their tread is known and they're whole
    pub fn take(&mut self, tyres: &[Option<TyreFit>; 4], removed: &[CornerTyre; 4]) {
        for (c, tyre) in tyres.iter().enumerate() {
            let Some(tyre) = tyre else { continue };
            match tyre.used_tread_pct {
                None if !tyre.compound.wet => {
                    if let Some(left) = &mut self.new_dry_left {
                        *left = left.saturating_sub(1);
                    }
                }
                None => {}
                Some(tread) => {
                    if let Some(i) = self.used_at(c, &tyre.compound, tread) {
                        self.used[c].remove(i);
                    }
                }
            }
            let off = &removed[c];
            if let Some(tread) = off.tread_pct.filter(|_| !off.flat && !off.detached) {
                self.used[c].push(TyreFit {
                    compound: off.compound.clone(),
                    used_tread_pct: Some(tread),
                });
            }
        }
    }

    /// The place in corner `c`'s used tyres of one of `compound` with `tread` left
    fn used_at(&self, c: usize, compound: &Compound, tread: f64) -> Option<usize> {
        self.used[c].iter().position(|f| {
            f.compound.name.eq_ignore_ascii_case(&compound.name)
                && f.used_tread_pct
                    .is_some_and(|t| (t - tread).abs() <= USED_TREAD_MATCH_PCT)
        })
    }
}

/// One of our moves for the end of the current lap
#[derive(Clone, Debug, PartialEq)]
pub enum Move {
    StayOut,
    /// Stay out this lap while executing a physics-backed per-stint fuel/VE saving plan.
    StayOutSave {
        goal: SaveGoal,
        plan: StintFuelPlan,
    },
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

impl Move {
    /// True when this move stays out on track at the end of the current lap (`StayOut` or
    /// `StayOutSave`).
    pub fn stays_out(&self) -> bool {
        matches!(self, Self::StayOut | Self::StayOutSave { .. })
    }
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
    /// The pilot updated or cleared strategy orders (`adjust_strategy`)
    OrdersChanged,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn medium() -> Compound {
        Compound::from_name("Medium")
    }

    fn new(compound: Compound) -> Option<TyreFit> {
        Some(TyreFit {
            compound,
            used_tread_pct: None,
        })
    }

    fn used(compound: Compound, tread: f64) -> Option<TyreFit> {
        Some(TyreFit {
            compound,
            used_tread_pct: Some(tread),
        })
    }

    #[test]
    fn the_inventory_names_the_rule_a_plan_breaks() {
        let inventory = TyreInventory {
            new_dry_left: Some(2),
            used: [
                vec![],
                vec![],
                vec![],
                used(medium(), 89.0).into_iter().collect(),
            ],
            per_corner: true,
            one_compound: false,
        };
        let fronts = [new(medium()), new(medium()), None, None];
        assert_eq!(inventory.allows(&fronts), Ok(()));
        let three = [new(medium()), new(medium()), new(medium()), None];
        assert_eq!(
            inventory.allows(&three),
            Err("only 2 new dry tyres are left".into())
        );
        assert!(inventory.allows(&[None, None, None, None]).is_err());
        assert_eq!(
            inventory.allows(&[None, None, None, used(medium(), 88.7)]),
            Ok(())
        );
        assert!(
            inventory
                .allows(&[None, None, None, used(medium(), 87.7)])
                .is_err()
        );
        assert!(
            inventory
                .allows(&[used(medium(), 89.0), None, None, None])
                .is_err()
        );
        let menu = TyreInventory::default();
        assert!(menu.allows(&fronts).is_err());
        assert_eq!(
            menu.allows(&PitServiceChoice::new_set(medium(), FuelTarget::ToFlag).tyres),
            Ok(())
        );
    }
}
