//! Prepared pit stops: the strategy controller's `pit_setup` set in the game's pit menu (and the
//! stop requested when it's for this lap), and a stop to the flag kept topped up lap by lap.
//!
//! Bono never touches the menu with the car in the pit lane or stopped in its box, outside green
//! or full course yellow running, or in a field the pilot changed since our last stop (on the
//! radio or the MFD): a field that no longer reads as Bono last saw or set it is the pilot's
//! until the stop. LMU itself changes the tyres and the repair when the car is damaged: those
//! aren't taken for the pilot's. What reads or writes the game runs on the runtime, through a
//! [`PitTool`] that takes turns with the conversation's.

use crate::{
    engineer::{
        pit::PitTool,
        strategy::{Compound, FuelTarget, PitServiceChoice},
        tool::ToFinish,
    },
    sim::pit::{
        Corner, CornerMap, Fit, NoChangeTag, Number, PitChange, PitMenu, Position, Resolved,
        StopOutcome, Tyre, TyreRequest, check,
    },
};
use bono_i18n::t;
use serde::{Deserialize, Serialize};
use std::{ops::RangeInclusive, sync::Arc, time::Duration};

/// How much fuel or virtual energy the prepared stop leaves with
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PitFuelMode {
    /// Enough to reach the flag, worked out live by the desktop and kept up to date lap by lap
    ToFinish,
    /// A full tank, or 100% energy
    Full,
    /// `fuel_leave_l` or `energy_leave_pct`
    Exact,
    /// Whatever level the menu has, left as set: it may be a full tank, so it doesn't mean no fuel
    Keep,
}

/// The pit menu the strategy controller wants for the stop it calls or pre-stages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PitSetup {
    pub fuel_mode: PitFuelMode,
    #[serde(default)]
    pub fuel_leave_l: Option<f64>,
    #[serde(default)]
    pub energy_leave_pct: Option<f64>,
    /// Exact mountable compound name from the pit menu (e.g. "Wet", "Medium"),
    /// `"no_change"` to keep the fitted tyres (cancelling any staged change), or null to leave as
    /// set
    #[serde(default)]
    pub tyres: Option<String>,
    /// Per corner (`fl`, `fr`, `rl`, `rr`), the tyre to fit, or null to keep that corner's;
    /// when set it wins over `tyres`
    #[serde(default)]
    pub tyres_by_corner: Option<CornerMap<Fit>>,
    /// Exact repair option as listed under the pit menu's repair row, or null to leave as set
    #[serde(default)]
    pub repair: Option<String>,
    /// True when the stop is for the end of this lap (BoxNow / urgent); false when pre-staging an
    /// approaching stop
    pub for_this_lap: bool,
}

/// Our car's damage, as the latest tick has it
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Damage {
    /// The most damaged mechanical part (0-1)
    max: f64,
    /// Bodywork damage summed over the zones (1 some, 2 more a zone)
    body: u32,
    parts_detached: bool,
    tire_flat_or_detached: bool,
}

impl Damage {
    pub fn new(max: f64, body: u32, parts_detached: bool, tire_flat_or_detached: bool) -> Self {
        Self {
            max,
            body,
            parts_detached,
            tire_flat_or_detached,
        }
    }

    pub fn of_race(race: &crate::engineer::tool::RaceNow) -> Self {
        Self::new(
            race.max_damage,
            race.body_damage,
            race.parts_detached,
            race.tire_flat_or_detached,
        )
    }

    /// Whether the car was damaged, or a tyre went flat, since `last`
    pub fn worse_than(&self, last: &Damage) -> bool {
        self.max > last.max
            || self.body > last.body
            || (self.parts_detached && !last.parts_detached)
            || (self.tire_flat_or_detached && !last.tire_flat_or_detached)
    }
}

/// What Bono last saw set in the menu, or set itself, since our last stop
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    /// Our car's completed stops when it was seen
    pit_stops: u32,
    /// Our car's damage when it was seen
    damage: Damage,
    fuel: Option<f64>,
    tyres: Option<[Option<Tyre>; 4]>,
    repair: Option<usize>,
    /// The fields the pilot changed since our last stop: left alone until the next
    pub edited: Edited,
}

/// The fields of the menu the pilot changed
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edited {
    pub fuel: bool,
    pub tyres: bool,
    pub repair: bool,
}

impl Seen {
    /// The menu now, after it was `last` seen, with our car's stops at `pit_stops` and its
    /// `damage`: a field that reads otherwise was changed by the pilot, except the tyres and the
    /// repair when the car was damaged in between, which LMU changes itself. Another stop count
    /// starts over.
    pub fn observe(last: Option<&Seen>, pit_stops: u32, damage: Damage, menu: &PitMenu) -> Seen {
        let mut now = Seen {
            pit_stops,
            damage,
            fuel: fuel_now(menu),
            tyres: tyres_now(menu),
            repair: repair_now(menu),
            edited: Edited::default(),
        };
        if let Some(last) = last.filter(|last| last.pit_stops == pit_stops) {
            let differs = |a: Option<f64>, b: Option<f64>| {
                a.zip(b).is_some_and(|(a, b)| (a - b).abs() > 1e-6)
            };
            let by_game = damage.worse_than(&last.damage);
            now.edited = Edited {
                fuel: last.edited.fuel || differs(last.fuel, now.fuel),
                tyres: last.edited.tyres
                    || (!by_game
                        && (last.tyres.as_ref())
                            .zip(now.tyres.as_ref())
                            .is_some_and(|(a, b)| a != b)),
                repair: last.edited.repair
                    || (!by_game && last.repair.zip(now.repair).is_some_and(|(a, b)| a != b)),
            };
        }
        now
    }

    /// Bono set the menu to `menu`: what it shows is ours, not the pilot's
    fn set_by_us(&mut self, menu: &PitMenu) {
        self.fuel = fuel_now(menu);
        self.tyres = tyres_now(menu);
        self.repair = repair_now(menu);
    }
}

/// Which level the menu sets the car leaving the box with
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    /// Virtual energy (%)
    Energy,
    /// Fuel (L)
    Fuel,
}

/// The level the menu sets, and which: energy for a car with virtual energy, else fuel
fn level(menu: &PitMenu) -> Option<(Level, &Number)> {
    (menu.energy_leave_pct.as_ref().map(|n| (Level::Energy, n)))
        .or_else(|| menu.fuel_leave_l.as_ref().map(|n| (Level::Fuel, n)))
}

fn fuel_now(menu: &PitMenu) -> Option<f64> {
    level(menu).map(|(_, n)| n.value)
}

fn tyres_now(menu: &PitMenu) -> Option<[Option<Tyre>; 4]> {
    let corners = menu.corners.as_ref()?;
    Some(
        corners
            .each_ref()
            .map(|c| c.fitted.and_then(|at| c.tyres.get(at)).cloned()),
    )
}

fn repair_now(menu: &PitMenu) -> Option<usize> {
    menu.repair.as_ref().map(|choice| choice.current)
}

/// Whether the menu may be changed with the car where it is: on track, not in the pit lane or
/// stopped in its box (nor anywhere unknown)
pub fn may_change(menu: &PitMenu) -> bool {
    matches!(menu.position, Position::OnTrack | Position::StopRequested)
}

/// The level `setup` asks for in the menu's field, and the levels the menu may show and still count
/// as set: `None` to leave it as set, `Err` if it can't be worked out here
pub fn fuel_target(
    setup: &PitSetup,
    menu: &PitMenu,
    to_finish: &ToFinish,
) -> Result<Option<(Level, f64, RangeInclusive<f64>)>, ()> {
    if setup.fuel_mode == PitFuelMode::Keep {
        return Ok(None);
    }
    let (field, number) = level(menu).ok_or(())?;
    // Within half a step it's as close as the menu goes
    let step = number.step.unwrap_or(0.0) / 2.0 + 1e-6;
    let (target, above) = match setup.fuel_mode {
        PitFuelMode::Keep => return Ok(None),
        // Up to half a lap's use over is close enough: a lap's use drifts more than that. Never
        // under, which comes up short of the flag
        PitFuelMode::ToFinish => {
            let need = match field {
                Level::Energy => to_finish.energy_pct,
                Level::Fuel => to_finish.fuel_l,
            };
            let need = need.ok_or(())?;
            (need.leave, (need.per_lap / 2.0).max(step))
        }
        PitFuelMode::Full => match field {
            Level::Energy => (number.max.unwrap_or(100.0), step),
            Level::Fuel => (number.max.ok_or(())?, step),
        },
        PitFuelMode::Exact => match field {
            Level::Energy => (setup.energy_leave_pct.ok_or(())?, step),
            Level::Fuel => (setup.fuel_leave_l.ok_or(())?, step),
        },
    };
    let low = number.min.unwrap_or(0.0);
    let target = target.min(number.max.unwrap_or(f64::INFINITY)).max(low);
    Ok(Some((field, target, target - step..=target + above)))
}

/// The tyres to fit for `compound`: new ones of it on all four corners, or none for `no_change`.
/// `None` if the menu already has that, `Err` if a corner doesn't offer it new
fn tyre_change(
    compound: &str,
    menu: &PitMenu,
    new_tyres_left: Option<u32>,
) -> Result<Option<CornerMap<TyreRequest>>, ()> {
    let corners = menu.corners.as_ref().ok_or(())?;
    let all = |request: TyreRequest| CornerMap {
        fl: Some(request.clone()),
        fr: Some(request.clone()),
        rl: Some(request.clone()),
        rr: Some(request),
    };
    if compound.eq_ignore_ascii_case("no_change") {
        let ticked = corners.iter().any(|c| c.fitted.is_some());
        return Ok(ticked.then(|| all(TyreRequest::NoChange(NoChangeTag::NoChange))));
    }
    let new = |c: &crate::sim::pit::CornerMenu, name: &str| {
        c.tyres.iter().any(|t| !t.used && t.compound == name)
    };
    // As the game names it: exactly, else regardless of case
    let name = (corners[0].tyres.iter())
        .filter(|t| !t.used)
        .find(|t| t.compound == compound)
        .or_else(|| {
            (corners[0].tyres.iter()).find(|t| !t.used && t.compound.eq_ignore_ascii_case(compound))
        })
        .map(|t| t.compound.clone())
        .ok_or(())?;
    if !corners.iter().all(|c| new(c, &name)) {
        return Err(());
    }
    if !Compound::from_name(&name).wet && new_tyres_left.is_some_and(|left| left < 4) {
        return Err(());
    }
    let fitted = |c: &crate::sim::pit::CornerMenu| {
        (c.fitted.and_then(|at| c.tyres.get(at))).is_some_and(|t| t.compound == name)
    };
    if corners.iter().all(fitted) {
        return Ok(None);
    }
    Ok(Some(all(TyreRequest::Fit(Fit {
        compound: name,
        used: false,
        tread_pct: None,
    }))))
}

/// The tyres to fit per corner, a `None` corner keeping its tyre: `None` if the menu already has
/// that, `Err` if the menu wouldn't take it (`sim::pit::check`) or it fits more new dry tyres than
/// `new_tyres_left`
fn corner_change(
    corners: &CornerMap<Fit>,
    menu: &PitMenu,
    new_tyres_left: Option<u32>,
) -> Result<Option<CornerMap<TyreRequest>>, ()> {
    let on = menu.corners.as_ref().ok_or(())?;
    let fits = corners.by_corner();
    let new_dry = (fits.iter().flatten())
        .filter(|fit| !fit.used && !Compound::from_name(&fit.compound).wet)
        .count();
    if new_tyres_left.is_some_and(|left| new_dry > left as usize) {
        return Err(());
    }
    let request = |fit: Option<&Fit>| {
        Some(match fit {
            Some(fit) => TyreRequest::Fit(fit.clone()),
            None => TyreRequest::NoChange(NoChangeTag::NoChange),
        })
    };
    let tyres = CornerMap {
        fl: request(fits[0]),
        fr: request(fits[1]),
        rl: request(fits[2]),
        rr: request(fits[3]),
    };
    let change = PitChange {
        tyres,
        ..PitChange::default()
    };
    let resolved = check(menu, &change).map_err(|_| ())?;
    let set = (0..4).all(|c| resolved.tyres[c] == Some(on[c].fitted));
    Ok((!set).then_some(change.tyres))
}

/// The repair `option` to select, as the game names it (its own words, in its language): `None` if
/// it's already selected, `Err` if the menu doesn't offer it
fn repair_change(option: &str, menu: &PitMenu) -> Result<Option<String>, ()> {
    let choice = menu.repair.as_ref().ok_or(())?;
    // As the game names it: exactly, else regardless of case
    let at = (choice.options.iter())
        .position(|o| o == option)
        .or_else(|| (choice.options.iter()).position(|o| o.eq_ignore_ascii_case(option)))
        .ok_or(())?;
    Ok((at != choice.current).then(|| choice.options[at].clone()))
}

/// What a prepared stop changes in a menu
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// None when the menu already has it all, or what's left is the pilot's
    pub change: Option<PitChange>,
    /// What it asked for that this menu can't take, or that couldn't be worked out
    pub unavailable: Vec<&'static str>,
    /// A field the pilot changed isn't as it asked for: left as the pilot set it
    pub kept: bool,
}

/// What `setup` changes in `menu`, around the fields the pilot `edited`; only its fuel when
/// `fuel_only`. Its tyres may take no more new dry ones than `new_tyres_left`
pub fn plan(
    setup: &PitSetup,
    menu: &PitMenu,
    to_finish: &ToFinish,
    edited: Edited,
    fuel_only: bool,
    new_tyres_left: Option<u32>,
) -> Plan {
    let mut change = PitChange::default();
    let mut unavailable = Vec::new();
    let mut kept = false;
    let now = fuel_now(menu).unwrap_or(f64::NAN);
    let fuel = fuel_target(setup, menu, to_finish)
        .map(|target| target.filter(|(_, _, set)| !set.contains(&now)));
    match fuel {
        Ok(None) => {}
        _ if edited.fuel => kept = true,
        Ok(Some((Level::Energy, target, _))) => change.energy_leave_pct = Some(target),
        Ok(Some((Level::Fuel, target, _))) => change.fuel_leave_l = Some(target),
        Err(()) => unavailable.push("fuel"),
    }
    if !fuel_only {
        let tyres = match (&setup.tyres_by_corner, setup.tyres.as_deref()) {
            (Some(corners), _) => corner_change(corners, menu, new_tyres_left),
            (None, Some(compound)) => tyre_change(compound, menu, new_tyres_left),
            (None, None) => Ok(None),
        };
        match tyres {
            Ok(None) => {}
            _ if edited.tyres => kept = true,
            Ok(Some(tyres)) => change.tyres = tyres,
            Err(()) => unavailable.push("tyres"),
        }
        let repair =
            (setup.repair.as_deref()).map_or(Ok(None), |option| repair_change(option, menu));
        match repair {
            Ok(None) => {}
            _ if edited.repair => kept = true,
            Ok(repair) => change.repair = repair,
            Err(()) => unavailable.push("repair"),
        }
    }
    Plan {
        change: (change != PitChange::default()).then_some(change),
        unavailable,
        kept,
    }
}

/// What `change` sets otherwise than `menu` has it, for the log: e.g. `energy 70.0% -> 66.0%`
fn change_text(menu: &PitMenu, change: &Resolved) -> String {
    let mut parts = Vec::new();
    if let (Some(now), Some(to)) = (&menu.energy_leave_pct, change.energy_leave_pct) {
        parts.push(format!("energy {:.1}% -> {to:.1}%", now.value));
    }
    if let (Some(now), Some(to)) = (&menu.fuel_leave_l, change.fuel_leave_l) {
        parts.push(format!("fuel {:.1} L -> {to:.1} L", now.value));
    }
    for corner in Corner::ALL {
        if let (Some(corners), Some(to)) = (&menu.corners, change.tyres[corner as usize]) {
            let on = &corners[corner as usize];
            let tyre = |at: Option<usize>| {
                (at.and_then(|at| on.tyres.get(at))).map_or("no change".into(), Tyre::describe)
            };
            if to != on.fitted {
                let (now, to) = (tyre(on.fitted), tyre(to));
                parts.push(format!("{} tyre {now} -> {to}", corner.name()));
            }
        }
    }
    if let (Some(repair), Some(to)) = (&menu.repair, change.repair) {
        let option = |at: usize| repair.options.get(at).map_or("", String::as_str);
        let (now, to) = (option(repair.current), option(to));
        parts.push(format!("repair {now:?} -> {to:?}"));
    }
    parts.join("; ")
}

/// What a prepare did, for the call it goes with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing written or requested: the menu had it already, or the car can't be prepared where
    /// it is
    Unchanged,
    /// A field the pilot changed isn't as asked for, and was left: the rest is as asked for
    Kept,
    /// Written or the stop requested, and the menu shows all of it
    Set,
    /// Something asked for isn't done: not offered, not taken, or the change or the stop request
    /// failed
    Incomplete,
}

impl Outcome {
    /// A few words to add to the call, in the pilot's language `lang`: none when nothing changed or
    /// the pilot's own settings were left
    pub fn words(self, lang: &str) -> Option<&'static str> {
        match self {
            Self::Unchanged | Self::Kept => None,
            Self::Set => Some(t!("radio.pit_menu_set": lang)),
            Self::Incomplete => Some(t!("radio.pit_menu_incomplete": lang)),
        }
    }
}

/// The menu as seen by the prepares and syncs of one race session, one at a time
pub type SeenStore = Arc<tokio::sync::Mutex<Option<Seen>>>;

/// More tries at a menu that didn't take all of a prepared stop: each reads the menu again and
/// writes what's still missing
pub const PREPARE_RETRIES: u32 = 2;

/// The wait before each of those tries, for the game to settle. A guess, not measured.
pub const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Builds a [`PitSetup`] from a strategy engine [`PitServiceChoice`]. Leaves `repair: None` when
/// `respect_game_repair` is true so LMU's own damage selection stands without locale-hardcoded
/// strings.
pub fn setup_from_service(
    service: &PitServiceChoice,
    for_this_lap: bool,
    energy_per_lap: Option<f64>,
    fuel_per_lap: Option<f64>,
    current_energy_pct: Option<f64>,
    current_fuel_l: Option<f64>,
    fuel_margin_laps: Option<f64>,
) -> PitSetup {
    let (fuel_mode, fuel_leave_l, energy_leave_pct) = match service.fuel {
        FuelTarget::ToFlag => (PitFuelMode::ToFinish, None, None),
        FuelTarget::Full => (PitFuelMode::Full, None, None),
        FuelTarget::ShortFillLaps(laps) => {
            let margin = fuel_margin_laps
                .filter(|m| m.is_finite() && *m >= 0.0)
                .unwrap_or(super::simulator::FUEL_MARGIN_LAPS);
            if laps.is_finite() && laps > 0.0 {
                if let Some(per_lap) = energy_per_lap.filter(|p| p.is_finite() && *p > 0.0) {
                    let cur = current_energy_pct
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .unwrap_or(0.0);
                    let target = ((laps + margin) * per_lap).max(cur);
                    (PitFuelMode::Exact, None, Some(target.clamp(0.0, 100.0)))
                } else if let Some(per_lap) = fuel_per_lap.filter(|p| p.is_finite() && *p > 0.0) {
                    let cur = current_fuel_l
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .unwrap_or(0.0);
                    let target = ((laps + margin) * per_lap).max(cur);
                    (PitFuelMode::Exact, Some(target.max(0.0)), None)
                } else {
                    (PitFuelMode::Full, None, None)
                }
            } else {
                (PitFuelMode::Full, None, None)
            }
        }
    };
    let all_keep = service.tyres.iter().all(Option::is_none);
    let matched_new = service.tyres[0]
        .as_ref()
        .filter(|first| {
            first.used_tread_pct.is_none()
                && service.tyres[1..].iter().all(|t| t.as_ref() == Some(first))
        })
        .map(|first| first.compound.name.clone());
    let (tyres, tyres_by_corner) = if all_keep {
        (Some("no_change".to_owned()), None)
    } else if let Some(name) = matched_new {
        (Some(name), None)
    } else {
        let to_fit = |opt: &Option<crate::engineer::strategy::TyreFit>| {
            opt.as_ref().map(|fit| Fit {
                compound: fit.compound.name.clone(),
                used: fit.used_tread_pct.is_some(),
                tread_pct: fit.used_tread_pct,
            })
        };
        (
            None,
            Some(CornerMap {
                fl: to_fit(&service.tyres[0]),
                fr: to_fit(&service.tyres[1]),
                rl: to_fit(&service.tyres[2]),
                rr: to_fit(&service.tyres[3]),
            }),
        )
    };
    PitSetup {
        fuel_mode,
        fuel_leave_l,
        energy_leave_pct,
        tyres,
        tyres_by_corner,
        // Never hardcode locale-specific repair text; leave LMU's own repair selection intact.
        repair: None,
        for_this_lap,
    }
}

/// Walks the top ranked `BoxNow` plans (`#1..=#3`) and picks the highest-ranked one whose tyres
/// and fuel fit `menu` cleanly (`unavailable.is_empty()`), or returns the failed fields from the
/// top `BoxNow` plan when none fit.
#[cfg(test)]
pub fn select_compatible_box_plan<'a>(
    plans: &'a [crate::engineer::strategy::search::PlanSummary],
    menu: &PitMenu,
    to_finish: &ToFinish,
    edited: Edited,
    new_tyres_left: Option<u32>,
    for_this_lap: bool,
) -> Result<(&'a crate::engineer::strategy::search::PlanSummary, PitSetup), Vec<&'static str>> {
    use crate::engineer::strategy::Move;
    let mut first_failed: Option<Vec<&'static str>> = None;
    for candidate in plans
        .iter()
        .filter(|p| matches!(p.r#move, Move::BoxNow(_)))
        .take(3)
    {
        let Move::BoxNow(service) = &candidate.r#move else {
            continue;
        };
        let setup = setup_from_service(
            service,
            for_this_lap,
            to_finish.energy_pct.map(|l| l.per_lap),
            to_finish.fuel_l.map(|l| l.per_lap),
            None,
            None,
            None,
        );
        let checked = plan(&setup, menu, to_finish, edited, false, new_tyres_left);
        if checked.unavailable.is_empty() {
            return Ok((candidate, setup));
        }
        if first_failed.is_none() {
            first_failed = Some(checked.unavailable);
        }
    }
    Err(first_failed.unwrap_or_default())
}

/// What a prepare came to
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    pub outcome: Outcome,
    /// What it asked for that the menu doesn't offer or didn't take, after the retries
    pub failed: Vec<String>,
    /// A stop for this lap left unrequested because the menu didn't take all of it (`failed`)
    pub held_back: bool,
    /// Bono pressed Pit Request
    pub pressed: bool,
}

/// Sets `setup` in the menu (only its fuel when `fuel_only`, for the lap's sync), unless the car
/// is in the pits or the race isn't `racing`, and around the fields the pilot changed. What the
/// menu didn't take is tried again, up to `PREPARE_RETRIES` times. With no setup it only looks at
/// the menu, to tell the pilot's changes from Bono's. A setup for this lap then has the stop
/// requested, where the game and the pilot's setting take requests: once the menu has all of it,
/// or as it is when `press_anyway`. Its tyres take no more new dry ones than `new_tyres_left`.
#[allow(clippy::too_many_arguments)]
pub async fn prepare(
    tool: &PitTool,
    seen: &SeenStore,
    pit_stops: u32,
    damage: Damage,
    racing: bool,
    setup: Option<PitSetup>,
    fuel_only: bool,
    to_finish: ToFinish,
    press_anyway: bool,
    new_tyres_left: Option<u32>,
) -> Prepared {
    let mut seen = seen.lock().await;
    let request = racing
        && !fuel_only
        && setup.as_ref().is_some_and(|setup| setup.for_this_lap)
        && tool.takes_stop_requests();
    let mut attempt = 0;
    let (mut outcome, failed, position) = loop {
        let (outcome, failed, position) = write_once(
            tool, &mut seen, pit_stops, damage, racing, &setup, fuel_only, &to_finish,
            new_tyres_left,
        )
        .await;
        // What the menu didn't take is tried again, not a menu that can't be read
        if failed.is_empty() || attempt == PREPARE_RETRIES {
            break (outcome, failed, position);
        }
        attempt += 1;
        log::info!(
            "Trying the pit menu again ({attempt} of {PREPARE_RETRIES}): {}",
            failed.join(", ")
        );
        tokio::time::sleep(RETRY_DELAY).await;
    };
    let held_back = request
        && matches!(position, Some(Position::OnTrack | Position::StopRequested))
        && !failed.is_empty()
        && !press_anyway;
    let mut pressed = false;
    // Only from plainly on track: the game's key toggles the request
    if request
        && position == Some(Position::OnTrack)
        && (outcome != Outcome::Incomplete || press_anyway)
    {
        match tool.request_stop(true).await {
            Ok(StopOutcome::Requested) => {
                log::info!("Pressed Pit Request for the prepared stop ({outcome:?})");
                pressed = true;
                if outcome == Outcome::Unchanged {
                    outcome = Outcome::Set;
                }
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("Couldn't request the prepared stop: {e:#}");
                outcome = Outcome::Incomplete;
            }
        }
    }
    Prepared {
        outcome,
        failed,
        held_back,
        pressed,
    }
}

/// Cancels the stop Bono requested with `tool`, which the pilot won't be told of: left alone if
/// they asked for it or cancelled it since, or are in the pits already
pub async fn cancel_request(tool: PitTool) {
    match tool.request_stop(false).await {
        Ok(outcome) => log::info!("The pilot wasn't told of the stop requested: {outcome:?}"),
        Err(e) => log::warn!("Couldn't cancel the stop the pilot wasn't told of: {e:#}"),
    }
}

/// One try at writing `setup` in the menu, as `prepare` does: what it came to, what it asked for
/// that the menu doesn't offer or didn't take, and where the car is (`None` if the menu couldn't
/// be read or written)
#[allow(clippy::too_many_arguments)]
async fn write_once(
    tool: &PitTool,
    seen: &mut Option<Seen>,
    pit_stops: u32,
    damage: Damage,
    racing: bool,
    setup: &Option<PitSetup>,
    fuel_only: bool,
    to_finish: &ToFinish,
    new_tyres_left: Option<u32>,
) -> (Outcome, Vec<String>, Option<Position>) {
    let last = seen.clone();
    let (setup, to_finish) = (setup.clone(), to_finish.clone());
    let result = tool
        .change_with(move |menu| {
            let now = Seen::observe(last.as_ref(), pit_stops, damage, menu);
            let plan = match setup.filter(|_| racing && may_change(menu)) {
                Some(setup) => plan(
                    &setup,
                    menu,
                    &to_finish,
                    now.edited,
                    fuel_only,
                    new_tyres_left,
                ),
                None => Plan::default(),
            };
            // Before the write, so one that can't be confirmed is logged too
            if let Some(Ok(change)) = plan.change.as_ref().map(|change| check(menu, change)) {
                let what = if fuel_only { "fuel only" } else { "prepared stop" };
                log::info!("Setting the pit menu ({what}): {}", change_text(menu, &change));
            }
            ((now, plan.unavailable, plan.kept, menu.position), plan.change)
        })
        .await;
    let ((mut now, unavailable, kept, mut position), applied) = match result {
        Ok(result) => result,
        Err(e) => {
            log::warn!("Couldn't prepare the stop in the pit menu: {e:#}");
            return (Outcome::Incomplete, Vec::new(), None);
        }
    };
    if !unavailable.is_empty() {
        log::info!(
            "Couldn't prepare in the pit menu: {}",
            unavailable.join(", ")
        );
    }
    if kept {
        log::info!("Left what the pilot set in the pit menu, though the stop asked for another");
    }
    let mut failed: Vec<String> = unavailable.iter().map(|field| field.to_string()).collect();
    let done = match applied {
        None => Outcome::Unchanged,
        Some(applied) => {
            now.set_by_us(&applied.menu);
            position = applied.menu.position;
            if !applied.missing.is_empty() {
                log::warn!(
                    "The prepared stop didn't take: {}",
                    applied.missing.join(", ")
                );
            }
            failed.extend(applied.missing);
            Outcome::Set
        }
    };
    let outcome = match (failed.is_empty(), kept) {
        (false, _) => Outcome::Incomplete,
        (true, true) => Outcome::Kept,
        (true, false) => done,
    };
    *seen = Some(now);
    (outcome, failed, Some(position))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engineer::strategy::{Move, search::PlanSummary};
    use crate::{
        engineer::tool::LeaveLevel,
        sim::pit::{
            PitService, Resolved,
            tests::{iracing_menu, menu},
        },
    };
    use futures::FutureExt;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    };

    pub(crate) fn setup(fuel_mode: PitFuelMode) -> PitSetup {
        PitSetup {
            fuel_mode,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: None,
            repair: None,
            for_this_lap: true,
            tyres_by_corner: None,
        }
    }

    /// The energy (%) to the flag: `leave`, at `per_lap` a lap
    pub(crate) fn to_finish(leave: f64, per_lap: f64) -> ToFinish {
        ToFinish {
            fuel_l: None,
            energy_pct: Some(LeaveLevel { leave, per_lap }),
        }
    }

    /// The test menu (100% energy, 0-100 in whole steps) with its energy at `pct`
    pub(crate) fn menu_at(pct: f64) -> PitMenu {
        let mut menu = menu();
        menu.energy_leave_pct.as_mut().unwrap().value = pct;
        menu
    }

    #[test]
    fn fuel_resolves_each_mode() {
        let finish = to_finish(62.4, 8.0);
        let target = |setup: &PitSetup| fuel_target(setup, &menu_at(40.0), &finish);
        // Set from half a menu step under to half a lap's use over
        let to = target(&setup(PitFuelMode::ToFinish)).unwrap().unwrap();
        assert_eq!((to.0, to.1), (Level::Energy, 62.4));
        assert_eq!(to.2, 62.4 - (0.5 + 1e-6)..=66.4);
        let full = target(&setup(PitFuelMode::Full)).unwrap().unwrap();
        assert_eq!((full.0, full.1), (Level::Energy, 100.0));
        let exact = PitSetup {
            energy_leave_pct: Some(55.0),
            ..setup(PitFuelMode::Exact)
        };
        assert_eq!(target(&exact).unwrap().unwrap().1, 55.0);
        assert_eq!(target(&setup(PitFuelMode::Keep)), Ok(None));
        // An exact amount for the other field, or no use known yet, can't be set
        let litres = PitSetup {
            fuel_leave_l: Some(40.0),
            ..setup(PitFuelMode::Exact)
        };
        assert_eq!(target(&litres), Err(()));
        let unknown = fuel_target(
            &setup(PitFuelMode::ToFinish),
            &menu_at(40.0),
            &ToFinish::default(),
        );
        assert_eq!(unknown, Err(()));
        // More than the menu takes is capped at it
        let over = fuel_target(
            &setup(PitFuelMode::ToFinish),
            &menu_at(40.0),
            &to_finish(130.0, 8.0),
        );
        assert_eq!(over.unwrap().unwrap().1, 100.0);

        // A car without virtual energy sets litres, a full tank at the menu's most
        let mut fuel = menu();
        fuel.energy_leave_pct = None;
        fuel.fuel_leave_l = Some(Number {
            value: 20.0,
            min: Some(0.0),
            max: Some(90.0),
            step: Some(1.0),
            options: Vec::new(),
        });
        let litres_to_finish = ToFinish {
            fuel_l: Some(LeaveLevel {
                leave: 48.0,
                per_lap: 3.0,
            }),
            energy_pct: None,
        };
        let to = fuel_target(&setup(PitFuelMode::ToFinish), &fuel, &litres_to_finish);
        let to = to.unwrap().unwrap();
        assert_eq!((to.0, to.1), (Level::Fuel, 48.0));
        assert_eq!(to.2, 48.0 - (0.5 + 1e-6)..=49.5);
        let full = fuel_target(&setup(PitFuelMode::Full), &fuel, &litres_to_finish);
        assert_eq!(full.unwrap().unwrap().1, 90.0);
    }

    #[test]
    fn to_finish_never_stays_under_and_comes_down_only_past_half_a_lap() {
        let to_finish_setup = setup(PitFuelMode::ToFinish);
        let plan_at = |menu_pct: f64| {
            plan(
                &to_finish_setup,
                &menu_at(menu_pct),
                &to_finish(60.0, 8.0),
                Edited::default(),
                true,
                None,
            )
        };
        // Within half a menu step (0.5%) under, or half a lap's use (4%) over: left as set
        for within in [59.5, 60.0, 64.0] {
            assert_eq!(plan_at(within), Plan::default(), "{within}");
        }
        // Past either, or not a number: set to what's needed
        for past in [0.0, 56.0, 59.0, 64.1, 100.0, f64::NAN] {
            let change = plan_at(past).change.unwrap();
            assert_eq!(change.energy_leave_pct, Some(60.0), "{past}");
        }
    }

    #[test]
    fn plan_sets_tyres_and_repair_but_not_what_the_pilot_changed() {
        let wets = PitSetup {
            tyres: Some("wet".into()),
            repair: Some("Reparar carrocería".into()),
            ..setup(PitFuelMode::ToFinish)
        };
        let menu = menu_at(30.0);
        let change = plan(
            &wets,
            &menu,
            &to_finish(60.0, 8.0),
            Edited::default(),
            false,
            None,
        )
        .change
        .unwrap();
        assert_eq!(change.energy_leave_pct, Some(60.0));
        // As the game names it
        let wet = Some(TyreRequest::Fit(Fit {
            compound: "Wet".into(),
            used: false,
            tread_pct: None,
        }));
        assert_eq!(change.tyres.fl, wet);
        assert_eq!(change.tyres.rr, wet);
        assert_eq!(change.repair.as_deref(), Some("Reparar carrocería"));
        // The change is one the menu takes
        crate::sim::pit::check(&menu, &change).unwrap();

        let edited = Edited {
            fuel: true,
            tyres: true,
            repair: true,
        };
        assert_eq!(
            plan(&wets, &menu, &to_finish(60.0, 8.0), edited, false, None),
            Plan {
                kept: true,
                ..Plan::default()
            }
        );
        // The lap's sync touches the fuel only
        let synced = plan(
            &wets,
            &menu,
            &to_finish(60.0, 8.0),
            Edited::default(),
            true,
            None,
        );
        let synced = synced.change.unwrap();
        assert_eq!(synced.energy_leave_pct, Some(60.0));
        assert_eq!((synced.tyres.fl, synced.repair), (None, None));

        // A compound not offered new on every corner can't be fitted
        let slicks = PitSetup {
            tyres: Some("Soft".into()),
            ..setup(PitFuelMode::Keep)
        };
        let missing = plan(
            &slicks,
            &menu,
            &ToFinish::default(),
            Edited::default(),
            false,
            None,
        );
        assert_eq!(
            missing,
            Plan {
                change: None,
                unavailable: vec!["tyres"],
                kept: false,
            }
        );
    }

    fn medium(used: bool, tread_pct: Option<f64>) -> Fit {
        Fit {
            compound: "Medium".into(),
            used,
            tread_pct,
        }
    }

    /// A stop that fits `corners` (FL FR RL RR, `None` keeps one), naming Wets for all four too
    fn by_corner([fl, fr, rl, rr]: [Option<Fit>; 4]) -> PitSetup {
        PitSetup {
            tyres: Some("Wet".into()),
            tyres_by_corner: Some(CornerMap { fl, fr, rl, rr }),
            ..setup(PitFuelMode::Keep)
        }
    }

    #[test]
    fn tyres_by_corner_fits_each_corner_and_keeps_the_nulls() {
        let menu = menu();
        let new = Some(medium(false, None));
        let setup = by_corner([new.clone(), new, None, Some(medium(true, Some(99.0)))]);
        let planned = plan(
            &setup,
            &menu,
            &ToFinish::default(),
            Edited::default(),
            false,
            None,
        );
        assert!(planned.unavailable.is_empty(), "{planned:?}");
        let change = planned.change.unwrap();
        assert_eq!(change.tyres.fl, Some(TyreRequest::Fit(medium(false, None))));
        assert_eq!(
            change.tyres.rl,
            Some(TyreRequest::NoChange(NoChangeTag::NoChange))
        );
        assert_eq!(
            change.tyres.rr,
            Some(TyreRequest::Fit(medium(true, Some(99.0))))
        );
        crate::sim::pit::check(&menu, &change).unwrap();
    }

    #[test]
    fn more_new_dry_tyres_than_left_are_unavailable() {
        let new = Some(medium(false, None));
        let setup = by_corner([new.clone(), new, None, None]);
        let edited = Edited::default();
        let planned = plan(
            &setup,
            &menu(),
            &ToFinish::default(),
            edited,
            false,
            Some(1),
        );
        assert_eq!((planned.change, planned.unavailable), (None, vec!["tyres"]));
        // Two left take them
        let planned = plan(
            &setup,
            &menu(),
            &ToFinish::default(),
            edited,
            false,
            Some(2),
        );
        assert!(planned.change.is_some() && planned.unavailable.is_empty());
    }

    #[test]
    fn no_change_unticks_the_tyres_staged_before() {
        let keep = PitSetup {
            tyres: Some("No_Change".into()),
            ..setup(PitFuelMode::Keep)
        };
        let planned = |menu: &PitMenu, edited: Edited, fuel_only: bool| {
            plan(&keep, menu, &ToFinish::default(), edited, fuel_only, None)
        };
        let untick = Some(TyreRequest::NoChange(NoChangeTag::NoChange));
        for mut menu in [menu(), iracing_menu()] {
            // Nothing staged: already no change
            assert_eq!(planned(&menu, Edited::default(), false), Plan::default());
            // One corner staged is enough to untick all four
            menu.corners.as_mut().unwrap()[2].fitted = Some(1);
            let change = planned(&menu, Edited::default(), false).change.unwrap();
            let CornerMap { fl, fr, rl, rr } = &change.tyres;
            assert_eq!([fl, fr, rl, rr], [&untick; 4]);
            let resolved = crate::sim::pit::check(&menu, &change).unwrap();
            assert_eq!(resolved.tyres, [Some(None); 4]);
            // The pilot's tyres, and the fuel sync, are left alone
            let edited = Edited {
                tyres: true,
                ..Edited::default()
            };
            let left = planned(&menu, edited, false);
            assert_eq!((left.change, left.kept), (None, true));
            assert_eq!(planned(&menu, Edited::default(), true), Plan::default());
        }
        let mut without = menu();
        without.corners = None;
        let missing = planned(&without, Edited::default(), false);
        assert_eq!(missing.unavailable, vec!["tyres"]);
    }

    #[test]
    fn a_repair_not_offered_leaves_the_rest_of_the_stop() {
        let stop = PitSetup {
            tyres: Some("Wet".into()),
            repair: Some("Repair".into()),
            ..setup(PitFuelMode::Full)
        };
        let mut no_row = menu_at(30.0);
        no_row.repair = None;
        for menu in [menu_at(30.0), no_row] {
            let planned = plan(
                &stop,
                &menu,
                &ToFinish::default(),
                Edited::default(),
                false,
                None,
            );
            assert_eq!(planned.unavailable, vec!["repair"]);
            let change = planned.change.unwrap();
            assert_eq!(change.energy_leave_pct, Some(100.0));
            assert!(change.tyres.fl.is_some());
            assert_eq!(change.repair, None);
        }
        // The pilot's own repair choice, and the fuel sync, don't look at it
        let edited = Edited {
            repair: true,
            ..Edited::default()
        };
        for (edited, fuel_only) in [(edited, false), (Edited::default(), true)] {
            let planned = plan(
                &stop,
                &menu_at(30.0),
                &ToFinish::default(),
                edited,
                fuel_only,
                None,
            );
            assert!(planned.unavailable.is_empty());
            assert_eq!(planned.change.unwrap().repair, None);
        }
    }

    #[test]
    fn edits_are_told_from_what_bono_saw_until_the_next_stop() {
        let menu = menu_at(80.0);
        let first = Seen::observe(None, 1, Damage::default(), &menu);
        assert_eq!(first.edited, Edited::default());
        // The same menu: nothing edited
        assert_eq!(
            Seen::observe(Some(&first), 1, Damage::default(), &menu).edited,
            Edited::default()
        );
        // The pilot changed the energy on the MFD
        let edited = Seen::observe(Some(&first), 1, Damage::default(), &menu_at(70.0));
        assert!(edited.edited.fuel && !edited.edited.tyres);
        // It stays the pilot's, even set back
        assert!(Seen::observe(Some(&edited), 1, Damage::default(), &menu).edited.fuel);
        // Until our next stop
        assert_eq!(
            Seen::observe(Some(&edited), 2, Damage::default(), &menu).edited,
            Edited::default()
        );
        // What Bono set isn't the pilot's
        let mut ours = first.clone();
        ours.set_by_us(&menu_at(60.0));
        assert_eq!(
            Seen::observe(Some(&ours), 1, Damage::default(), &menu_at(60.0)).edited,
            Edited::default()
        );
    }

    /// A game whose menu takes what's written to it (energy, tyres and repair), counting writes
    pub(crate) struct Game {
        pub menu: Mutex<PitMenu>,
        writes: Mutex<u32>,
        /// Whether it takes stop requests (off, as in a game without them)
        pub takes_requests: AtomicBool,
        requests: Mutex<Vec<bool>>,
        /// The next writes whose rear tyres the game doesn't take (as LMU with too few sets left)
        pub refuse_rears: AtomicU32,
    }

    impl Game {
        pub(crate) fn new(menu: PitMenu) -> Arc<Self> {
            Arc::new(Self {
                menu: Mutex::new(menu),
                writes: Mutex::new(0),
                takes_requests: AtomicBool::new(false),
                requests: Mutex::default(),
                refuse_rears: AtomicU32::new(0),
            })
        }

        /// The stop requests and cancels made
        pub(crate) fn requests(&self) -> Vec<bool> {
            self.requests.lock().unwrap().clone()
        }

        pub(crate) fn writes(&self) -> u32 {
            *self.writes.lock().unwrap()
        }

        pub(crate) fn energy(&self) -> f64 {
            self.menu
                .lock()
                .unwrap()
                .energy_leave_pct
                .as_ref()
                .unwrap()
                .value
        }

        /// The pilot sets the energy on the MFD
        pub(crate) fn pilot_sets(&self, pct: f64) {
            self.menu
                .lock()
                .unwrap()
                .energy_leave_pct
                .as_mut()
                .unwrap()
                .value = pct;
        }
    }

    impl PitService for Game {
        fn read(&self) -> anyhow::Result<PitMenu> {
            Ok(self.menu.lock().unwrap().clone())
        }

        fn write(&self, _: &PitMenu, change: &Resolved) -> anyhow::Result<()> {
            *self.writes.lock().unwrap() += 1;
            let mut menu = self.menu.lock().unwrap();
            if let Some(energy) = change.energy_leave_pct {
                menu.energy_leave_pct.as_mut().unwrap().value = energy;
            }
            let refused = self.refuse_rears.load(Relaxed) > 0;
            if refused {
                self.refuse_rears.fetch_sub(1, Relaxed);
            }
            for at in (0..4).filter(|at| !refused || *at < 2) {
                if let Some(fit) = change.tyres[at] {
                    menu.corners.as_mut().unwrap()[at].fitted = fit;
                }
            }
            if let Some(repair) = change.repair {
                menu.repair.as_mut().unwrap().current = repair;
            }
            Ok(())
        }

        fn takes_stop_requests(&self) -> bool {
            self.takes_requests.load(Relaxed)
        }

        fn request_stop(&self, request: bool) -> anyhow::Result<StopOutcome> {
            let mut menu = self.menu.lock().unwrap();
            let requested = menu.position == Position::StopRequested;
            match (request, requested) {
                (true, true) => return Ok(StopOutcome::AlreadyRequested),
                (false, false) => return Ok(StopOutcome::NotRequested),
                _ => {}
            }
            self.requests.lock().unwrap().push(request);
            Ok(match request {
                true => {
                    menu.position = Position::StopRequested;
                    StopOutcome::Requested
                }
                false => {
                    menu.position = Position::OnTrack;
                    StopOutcome::Cancelled
                }
            })
        }
    }

    #[test]
    fn the_pit_menu_words_come_in_every_language() {
        for outcome in [Outcome::Set, Outcome::Incomplete] {
            let english = outcome.words("en").unwrap();
            for lang in crate::language::SUPPORTED.map(|lang| lang.code) {
                let words = outcome.words(lang).unwrap();
                // Not the English fallback
                assert_eq!(words == english, lang == "en", "{lang}: {words}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn never_writes_in_the_pits_or_off_green() {
        for (position, racing) in [
            (Position::Entering, true),
            (Position::Stopped, true),
            (Position::Exiting, true),
            (Position::Unknown, true),
            (Position::OnTrack, false),
        ] {
            let mut menu = menu_at(30.0);
            menu.position = position;
            let game = Game::new(menu);
            let tool = PitTool::new(game.clone());
            let seen = SeenStore::default();
            let setup = Some(setup(PitFuelMode::Full));
            let to_finish = ToFinish::default();
            let prepared = prepare(
                &tool, &seen, 0, Damage::default(), racing, setup, false, to_finish, false, None,
            )
            .await;
            let outcome = prepared.outcome;
            assert_eq!(outcome, Outcome::Unchanged, "{position:?} {racing}");
            assert_eq!(game.writes(), 0, "{position:?} {racing}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sync_follows_the_use_until_the_pilot_changes_it_and_clears_at_the_stop() {
        let game = Game::new(menu_at(100.0));
        let tool = PitTool::new(game.clone());
        let seen = SeenStore::default();
        let to_finish_setup = Some(setup(PitFuelMode::ToFinish));
        let sync = |leave: f64, stops: u32| {
            prepare(
                &tool,
                &seen,
                stops,
                Damage::default(),
                true,
                to_finish_setup.clone(),
                true,
                to_finish(leave, 8.0),
                false,
                None,
            )
            .map(|prepared| prepared.outcome)
        };
        // Prepared: set to what reaching the flag takes
        assert_eq!(sync(60.0, 0).await, Outcome::Set);
        assert_eq!(game.energy(), 60.0);
        // The use drifts down within half a lap: left alone, silently
        assert_eq!(sync(57.0, 0).await, Outcome::Unchanged);
        assert_eq!(game.writes(), 1);
        // Up by any more than the menu's step: set again
        assert_eq!(sync(62.0, 0).await, Outcome::Set);
        assert_eq!(game.energy(), 62.0);
        // The pilot sets it on the MFD: theirs until the stop
        game.pilot_sets(90.0);
        assert_eq!(sync(50.0, 0).await, Outcome::Kept);
        assert_eq!(game.energy(), 90.0);
        // After our stop, it's prepared again
        assert_eq!(sync(50.0, 1).await, Outcome::Set);
        assert_eq!(game.energy(), 50.0);
    }

    /// A game with `menu` that takes stop requests
    fn requesting(menu: PitMenu) -> (Arc<Game>, PitTool) {
        let game = Game::new(menu);
        game.takes_requests.store(true, Relaxed);
        (game.clone(), PitTool::new(game))
    }

    async fn prepare_in(tool: &PitTool, setup: PitSetup, racing: bool, fuel_only: bool) -> Outcome {
        let seen = SeenStore::default();
        let to_finish = ToFinish::default();
        let setup = Some(setup);
        (prepare(
            tool, &seen, 0, Damage::default(), racing, setup, fuel_only, to_finish, false, None,
        )
        .await)
            .outcome
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_for_this_lap_is_requested_once() {
        // With the menu as wanted already, and with it written first
        for (pct, writes) in [(100.0, 0), (30.0, 1)] {
            let (game, tool) = requesting(menu_at(pct));
            let full = setup(PitFuelMode::Full);
            let outcome = prepare_in(&tool, full.clone(), true, false).await;
            assert_eq!(outcome, Outcome::Set, "{pct}");
            assert_eq!((game.writes(), game.requests()), (writes, vec![true]));
            // Requested already: the key isn't pressed again
            let outcome = prepare_in(&tool, full, true, false).await;
            assert_eq!(outcome, Outcome::Unchanged, "{pct}");
            assert_eq!(game.requests(), vec![true]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_stop_is_requested_unless_it_is_for_this_lap_and_may_be() {
        let now = setup(PitFuelMode::Full);
        let staged = PitSetup {
            for_this_lap: false,
            ..now.clone()
        };
        let on_track = Position::OnTrack;
        for (what, setup, position, takes, racing, fuel_only) in [
            ("pre-staged", staged, on_track, true, true, false),
            ("requests off", now.clone(), on_track, false, true, false),
            ("fuel sync", now.clone(), on_track, true, true, true),
            ("not racing", now.clone(), on_track, true, false, false),
            ("in the pits", now.clone(), Position::Entering, true, true, false),
            ("unknown", now, Position::Unknown, true, true, false),
        ] {
            let mut menu = menu_at(30.0);
            menu.position = position;
            let (game, tool) = requesting(menu);
            game.takes_requests.store(takes, Relaxed);
            prepare_in(&tool, setup, racing, fuel_only).await;
            assert!(game.requests().is_empty(), "{what}");
        }
    }

    /// A stop for this lap on new Wets, in a game that takes stop requests and refuses the rear
    /// tyres of its next `refused` writes
    fn wets_refused(refused: u32) -> (Arc<Game>, PitTool, PitSetup) {
        let (game, tool) = requesting(menu_at(30.0));
        game.refuse_rears.store(refused, Relaxed);
        let wets = PitSetup {
            tyres: Some("Wet".into()),
            ..setup(PitFuelMode::Full)
        };
        (game, tool, wets)
    }

    async fn prepare_stop(tool: &PitTool, setup: PitSetup, press_anyway: bool) -> Prepared {
        let (seen, to_finish) = (SeenStore::default(), ToFinish::default());
        let setup = Some(setup);
        prepare(
            tool,
            &seen,
            0,
            Damage::default(),
            true,
            setup,
            false,
            to_finish,
            press_anyway,
            None,
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_menu_that_takes_the_stop_on_a_retry_has_it_requested() {
        let (game, tool, wets) = wets_refused(1);
        let prepared = prepare_stop(&tool, wets, false).await;
        let expected = Prepared {
            outcome: Outcome::Set,
            failed: Vec::new(),
            held_back: false,
            pressed: true,
        };
        assert_eq!(prepared, expected);
        assert_eq!((game.writes(), game.requests()), (2, vec![true]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_menu_that_never_takes_the_stop_holds_back_the_request() {
        let (game, tool, wets) = wets_refused(u32::MAX);
        let prepared = prepare_stop(&tool, wets, false).await;
        assert_eq!(prepared.outcome, Outcome::Incomplete);
        assert_eq!(prepared.failed, ["RL tyre", "RR tyre"]);
        assert!(prepared.held_back && !prepared.pressed);
        // Tried, then tried again `PREPARE_RETRIES` times, and the key left alone
        assert_eq!(game.writes(), 1 + PREPARE_RETRIES);
        assert!(game.requests().is_empty());
        // The energy it did take stays
        assert_eq!(game.energy(), 100.0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_fallback_requests_the_stop_with_the_menu_as_it_is() {
        let (game, tool, wets) = wets_refused(u32::MAX);
        let prepared = prepare_stop(&tool, wets, true).await;
        assert_eq!(prepared.outcome, Outcome::Incomplete);
        assert!(!prepared.held_back && prepared.pressed);
        assert_eq!(game.requests(), vec![true]);
    }

    /// A flat tyre, with the suspension damaged
    const FLAT: Damage = Damage {
        max: 0.3,
        body: 0,
        parts_detached: false,
        tire_flat_or_detached: true,
    };

    /// `menu` with a new Medium staged on the rear left, and a repair: as LMU sets it on a flat
    fn staged_rear_left(mut menu: PitMenu) -> PitMenu {
        menu.corners.as_mut().unwrap()[2].fitted = Some(0);
        menu.repair.as_mut().unwrap().current = 1;
        menu
    }

    #[test]
    fn what_the_game_changes_on_damage_is_not_the_pilots() {
        let (clean, staged) = (menu(), staged_rear_left(menu()));
        let first = Seen::observe(None, 0, Damage::default(), &clean);
        let dented = Damage {
            max: 0.1,
            ..Damage::default()
        };
        let bodywork = Damage {
            body: 2,
            ..Damage::default()
        };
        let lost_parts = Damage {
            parts_detached: true,
            ..Damage::default()
        };
        for damage in [FLAT, dented, bodywork, lost_parts] {
            let hit = Seen::observe(Some(&first), 0, damage, &staged);
            assert_eq!(hit.edited, Edited::default(), "{damage:?}");
            // No new damage since: what changes next is the pilot's
            let after = Seen::observe(Some(&hit), 0, damage, &clean);
            assert!(after.edited.tyres && after.edited.repair, "{damage:?}");
        }
        // The same change on a car that wasn't damaged is the pilot's, and stays so when it is
        let pilots = Seen::observe(Some(&first), 0, Damage::default(), &staged);
        assert!(pilots.edited.tyres && pilots.edited.repair);
        let hit = Seen::observe(Some(&pilots), 0, FLAT, &clean);
        assert!(hit.edited.tyres && hit.edited.repair);
        // The energy isn't the game's to change
        let refuelled = Seen::observe(Some(&first), 0, FLAT, &menu_at(70.0));
        assert!(refuelled.edited.fuel);
    }

    /// New Mediums on the rear axle only and the bodywork repaired, this lap
    fn rears_and_repair(fuel_mode: PitFuelMode) -> PitSetup {
        let new = Some(medium(false, None));
        PitSetup {
            fuel_mode,
            repair: Some("Reparar carrocería".into()),
            ..by_corner([None, None, new.clone(), new])
        }
    }

    /// Looks at the menu, changes it to the game's on a flat, then prepares `setup` with the car's
    /// `damage`
    async fn prepare_after_change(
        game: &Game,
        tool: &PitTool,
        setup: PitSetup,
        damage: Damage,
    ) -> Prepared {
        let seen = SeenStore::default();
        let to_finish = to_finish(60.0, 8.0);
        prepare(
            tool,
            &seen,
            0,
            Damage::default(),
            true,
            None,
            true,
            to_finish,
            false,
            None,
        )
        .await;
        let staged = staged_rear_left(game.menu.lock().unwrap().clone());
        *game.menu.lock().unwrap() = staged;
        prepare(
            tool,
            &seen,
            0,
            damage,
            true,
            Some(setup),
            false,
            to_finish,
            false,
            None,
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_menu_left_as_the_pilot_set_it_is_not_said_to_be_set() {
        // Nothing written, and the energy written around the pilot's tyres
        for (fuel_mode, writes) in [(PitFuelMode::Keep, 0), (PitFuelMode::ToFinish, 1)] {
            let (game, tool) = requesting(menu_at(100.0));
            let setup = rears_and_repair(fuel_mode);
            let prepared = prepare_after_change(&game, &tool, setup, Damage::default()).await;
            // The stop is still requested
            assert_eq!((prepared.outcome, prepared.pressed), (Outcome::Kept, true));
            assert_eq!(game.writes(), writes, "{fuel_mode:?}");
        }
        // The pilot set what the stop asks for: the menu is as wanted
        let (game, tool) = requesting(menu_at(100.0));
        let setup = PitSetup {
            repair: Some("Reparar carrocería".into()),
            ..by_corner([None, None, Some(medium(false, None)), None])
        };
        let prepared = prepare_after_change(&game, &tool, setup, Damage::default()).await;
        assert_eq!((prepared.outcome, game.writes()), (Outcome::Set, 0));
    }

    #[test]
    fn select_compatible_box_plan_falls_back_to_second_plan_when_first_compound_unavailable() {
        use crate::engineer::strategy::search::Expected;
        let plan_of = |rank, compound: &str| PlanSummary {
            r#move: Move::BoxNow(PitServiceChoice::new_set(
                Compound::from_name(compound),
                FuelTarget::ToFlag,
            )),
            rank,
            expected: Expected {
                races: 64,
                pos_mean: 1.0,
                pos_p10: 1.0,
                pos_p90: 1.0,
                time_s_mean: 0.0,
                time_s_p10: 0.0,
                time_s_p90: 0.0,
                laps_mean: 10.0,
                stops_mean: 1.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: None,
            lead_over_distinct_call: None,
            leaves_on_wets: Some(compound.eq_ignore_ascii_case("Wet")),
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        let plans = vec![plan_of(1, "Soft"), plan_of(2, "Medium")];
        // `menu_at` offers Medium and Wet, not Soft
        let menu = menu_at(100.0);
        let to_finish = to_finish(60.0, 8.0);
        let (picked, setup) = select_compatible_box_plan(
            &plans,
            &menu,
            &to_finish,
            Edited::default(),
            None,
            true,
        )
        .expect("should fall back to #2 Medium");
        assert_eq!(picked.rank, 2);
        assert_eq!(setup.tyres.as_deref(), Some("Medium"));
        assert!(setup.for_this_lap);

        // When no plan's compound is in the menu, return Err with the failed fields
        let impossible = vec![plan_of(1, "Soft"), plan_of(2, "Hard")];
        let err = select_compatible_box_plan(
            &impossible,
            &menu,
            &to_finish,
            Edited::default(),
            None,
            true,
        )
        .unwrap_err();
        assert_eq!(err, vec!["tyres"]);
    }

    #[test]
    fn matched_new_dry_set_respects_new_tyres_left() {
        let menu = menu_at(100.0);
        let to_finish = to_finish(60.0, 8.0);
        let setup = PitSetup {
            fuel_mode: PitFuelMode::ToFinish,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: Some("Medium".into()),
            tyres_by_corner: None,
            repair: None,
            for_this_lap: true,
        };
        let planned = plan(&setup, &menu, &to_finish, Edited::default(), false, Some(2));
        assert!(
            planned.unavailable.contains(&"tyres"),
            "4 new drys must be marked unavailable when only 2 new drys remain: {planned:?}"
        );
    }

    #[test]
    fn short_fill_laps_adds_fuel_margin_and_guards_nan() {
        let short = PitServiceChoice::keep(FuelTarget::ShortFillLaps(10.0));
        let setup = setup_from_service(&short, true, Some(3.0), None, Some(10.0), None, Some(0.5));
        // Must include fuel_margin_laps (0.5 -> 10.5 * 3.0 = 31.5%)
        assert_eq!(setup.fuel_mode, PitFuelMode::Exact);
        assert!(
            setup.energy_leave_pct.is_some_and(|e| (e - 31.5).abs() < 1e-6),
            "ShortFillLaps should include fuel margin: {setup:?}"
        );

        let nan_short = PitServiceChoice::keep(FuelTarget::ShortFillLaps(f64::NAN));
        let setup_nan =
            setup_from_service(&nan_short, true, Some(3.0), None, Some(10.0), None, None);
        assert_eq!(
            setup_nan.fuel_mode,
            PitFuelMode::Full,
            "NaN ShortFillLaps must fall back to Full rather than Exact(NaN): {setup_nan:?}"
        );
    }
}
