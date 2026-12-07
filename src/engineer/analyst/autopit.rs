//! Prepared pit stops: the race analyst's `pit_setup` set in the game's pit menu, and a stop to the
//! flag kept topped up lap by lap without the model (`AnalystOutput::pit_setup`).
//!
//! Bono never touches the menu with the car in the pit lane or stopped in its box, outside green
//! or full course yellow running, or in a field the pilot changed since our last stop (on the
//! radio or the MFD): a field that no longer reads as Bono last saw or set it is the pilot's
//! until the stop. What reads or writes the game runs on the runtime, through a [`PitTool`] that
//! takes turns with the conversation's.

use super::brief::{PitFuelMode, PitSetup};
use crate::{
    engineer::{pit::PitTool, tool::ToFinish},
    sim::pit::{CornerMap, Fit, Number, PitChange, PitMenu, Position, Tyre, TyreRequest},
};
use std::sync::Arc;

/// What Bono last saw set in the menu, or set itself, since our last stop
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    /// Our car's completed stops when it was seen
    pit_stops: u32,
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
    /// The menu now, after it was `last` seen, with our car's stops at `pit_stops`: a field that
    /// reads otherwise was changed by the pilot. Another stop count starts over.
    pub fn observe(last: Option<&Seen>, pit_stops: u32, menu: &PitMenu) -> Seen {
        let mut now = Seen {
            pit_stops,
            fuel: fuel_now(menu),
            tyres: tyres_now(menu),
            repair: repair_now(menu),
            edited: Edited::default(),
        };
        if let Some(last) = last.filter(|last| last.pit_stops == pit_stops) {
            let differs = |a: Option<f64>, b: Option<f64>| {
                a.zip(b).is_some_and(|(a, b)| (a - b).abs() > 1e-6)
            };
            now.edited = Edited {
                fuel: last.edited.fuel || differs(last.fuel, now.fuel),
                tyres: last.edited.tyres
                    || (last.tyres.as_ref())
                        .zip(now.tyres.as_ref())
                        .is_some_and(|(a, b)| a != b),
                repair: last.edited.repair
                    || last.repair.zip(now.repair).is_some_and(|(a, b)| a != b),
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

/// The level `setup` asks for in the menu's field, and how far the menu may be from it and still
/// count as set: `None` to leave it as set, `Err` if it can't be worked out here
pub fn fuel_target(
    setup: &PitSetup,
    menu: &PitMenu,
    to_finish: &ToFinish,
) -> Result<Option<(Level, f64, f64)>, ()> {
    if setup.fuel_mode == PitFuelMode::Keep {
        return Ok(None);
    }
    let (field, number) = level(menu).ok_or(())?;
    // Within half a step it's as close as the menu goes
    let step = number.step.unwrap_or(0.0) / 2.0 + 1e-6;
    let (target, band) = match setup.fuel_mode {
        PitFuelMode::Keep => return Ok(None),
        // Within half a lap's use is close enough: a lap's use drifts more than that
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
    Ok(Some((field, target, band)))
}

/// The tyres to fit for `compound`: new ones of it on all four corners, `None` if they're already
/// fitted, `Err` if a corner doesn't offer it new
fn tyre_change(compound: &str, menu: &PitMenu) -> Result<Option<CornerMap<TyreRequest>>, ()> {
    let corners = menu.corners.as_ref().ok_or(())?;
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
    let fitted = |c: &crate::sim::pit::CornerMenu| {
        (c.fitted.and_then(|at| c.tyres.get(at))).is_some_and(|t| t.compound == name)
    };
    if corners.iter().all(fitted) {
        return Ok(None);
    }
    let fit = || {
        Some(TyreRequest::Fit(Fit {
            compound: name.clone(),
            used: false,
            tread_pct: None,
        }))
    };
    Ok(Some(CornerMap {
        fl: fit(),
        fr: fit(),
        rl: fit(),
        rr: fit(),
    }))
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
}

/// What `setup` changes in `menu`, around the fields the pilot `edited`; only its fuel when
/// `fuel_only`
pub fn plan(
    setup: &PitSetup,
    menu: &PitMenu,
    to_finish: &ToFinish,
    edited: Edited,
    fuel_only: bool,
) -> Plan {
    let mut change = PitChange::default();
    let mut unavailable = Vec::new();
    if !edited.fuel {
        match fuel_target(setup, menu, to_finish) {
            Ok(Some((field, target, band))) => {
                let now = fuel_now(menu).unwrap_or(f64::NAN);
                if !((target - now).abs() <= band) {
                    match field {
                        Level::Energy => change.energy_leave_pct = Some(target),
                        Level::Fuel => change.fuel_leave_l = Some(target),
                    }
                }
            }
            Ok(None) => {}
            Err(()) => unavailable.push("fuel"),
        }
    }
    if !fuel_only {
        if let Some(compound) = setup.tyres.as_deref().filter(|_| !edited.tyres) {
            match tyre_change(compound, menu) {
                Ok(tyres) => change.tyres = tyres.unwrap_or_default(),
                Err(()) => unavailable.push("tyres"),
            }
        }
        if let Some(option) = setup.repair.as_deref().filter(|_| !edited.repair) {
            match repair_change(option, menu) {
                Ok(repair) => change.repair = repair,
                Err(()) => unavailable.push("repair"),
            }
        }
    }
    Plan {
        change: (change != PitChange::default()).then_some(change),
        unavailable,
    }
}

/// What a prepare did, for the call it goes with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing written: the menu had it already, it's the pilot's, or the car can't be prepared
    /// where it is
    Unchanged,
    /// Written, and the menu shows all of it
    Set,
    /// Something asked for isn't in the menu: not offered, not taken, or the change failed
    Incomplete,
}

impl Outcome {
    /// A few words to add to the call, in the pilot's language `lang`: none when nothing changed,
    /// or in a language without them
    pub fn words(self, lang: &str) -> Option<&'static str> {
        Some(match (self, lang) {
            (Self::Unchanged, _) => return None,
            (Self::Set, "en") => "Pit menu is set.",
            (Self::Set, "es") => "Menú de boxes preparado.",
            (Self::Set, "fr") => "Menu des stands prêt.",
            (Self::Set, "de") => "Boxenmenü ist eingestellt.",
            (Self::Set, "it") => "Menu box pronto.",
            (Self::Set, "pt") => "Menu dos boxes pronto.",
            (Self::Incomplete, "en") => "Check the pit menu, not everything took.",
            (Self::Incomplete, "es") => "Revisa el menú de boxes, no todo se aplicó.",
            (Self::Incomplete, "fr") => "Vérifie le menu des stands, tout n'a pas été pris.",
            (Self::Incomplete, "de") => "Prüf das Boxenmenü, nicht alles wurde übernommen.",
            (Self::Incomplete, "it") => "Controlla il menu box, non tutto è stato applicato.",
            (Self::Incomplete, "pt") => "Confere o menu dos boxes, nem tudo foi aplicado.",
            _ => return None,
        })
    }
}

/// The menu as seen by the prepares and syncs of one race session, one at a time
pub type SeenStore = Arc<tokio::sync::Mutex<Option<Seen>>>;

/// Sets `setup` in the menu (only its fuel when `fuel_only`, for the lap's sync), unless the car
/// is in the pits or the race isn't `racing`, and around the fields the pilot changed. With no
/// setup it only looks at the menu, to tell the pilot's changes from Bono's.
pub async fn prepare(
    tool: &PitTool,
    seen: &SeenStore,
    pit_stops: u32,
    racing: bool,
    setup: Option<PitSetup>,
    fuel_only: bool,
    to_finish: ToFinish,
) -> Outcome {
    let mut seen = seen.lock().await;
    let last = seen.clone();
    let result = tool
        .change_with(move |menu| {
            let now = Seen::observe(last.as_ref(), pit_stops, menu);
            let plan = match setup.filter(|_| racing && may_change(menu)) {
                Some(setup) => plan(&setup, menu, &to_finish, now.edited, fuel_only),
                None => Plan::default(),
            };
            ((now, plan.unavailable), plan.change)
        })
        .await;
    match result {
        Ok(((mut now, unavailable), applied)) => {
            let complete = unavailable.is_empty();
            if !complete {
                log::info!(
                    "Couldn't prepare in the pit menu: {}",
                    unavailable.join(", ")
                );
            }
            let outcome = match applied {
                None if complete => Outcome::Unchanged,
                None => Outcome::Incomplete,
                Some(applied) => {
                    now.set_by_us(&applied.menu);
                    if !applied.missing.is_empty() {
                        log::warn!(
                            "The prepared stop didn't take: {}",
                            applied.missing.join(", ")
                        );
                    }
                    match complete && applied.missing.is_empty() {
                        true => Outcome::Set,
                        false => Outcome::Incomplete,
                    }
                }
            };
            *seen = Some(now);
            outcome
        }
        Err(e) => {
            log::warn!("Couldn't prepare the stop in the pit menu: {e:#}");
            Outcome::Incomplete
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        engineer::tool::LeaveLevel,
        sim::pit::{
            Choice, PitService, Resolved,
            tests::{iracing_menu, menu},
        },
    };
    use std::sync::Mutex;

    pub(crate) fn setup(fuel_mode: PitFuelMode) -> PitSetup {
        PitSetup {
            fuel_mode,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: None,
            repair: None,
            for_this_lap: true,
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
        assert_eq!(
            target(&setup(PitFuelMode::ToFinish)),
            Ok(Some((Level::Energy, 62.4, 4.0)))
        );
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
        assert_eq!(to, Ok(Some((Level::Fuel, 48.0, 1.5))));
        let full = fuel_target(&setup(PitFuelMode::Full), &fuel, &litres_to_finish);
        assert_eq!(full.unwrap().unwrap().1, 90.0);
    }

    #[test]
    fn to_finish_changes_only_past_half_a_lap() {
        let to_finish_setup = setup(PitFuelMode::ToFinish);
        let plan_at = |menu_pct: f64| {
            plan(
                &to_finish_setup,
                &menu_at(menu_pct),
                &to_finish(60.0, 8.0),
                Edited::default(),
                true,
            )
        };
        // Within half a lap's use (4%): left as set
        for within in [60.0, 56.0, 64.0] {
            assert_eq!(plan_at(within), Plan::default(), "{within}");
        }
        // Past it: set to what's needed
        for past in [55.0, 65.0, 100.0] {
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
            plan(&wets, &menu, &to_finish(60.0, 8.0), edited, false),
            Plan::default()
        );
        // The lap's sync touches the fuel only
        let synced = plan(&wets, &menu, &to_finish(60.0, 8.0), Edited::default(), true);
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
        );
        assert_eq!(
            missing,
            Plan {
                change: None,
                unavailable: vec!["tyres"]
            }
        );
    }

    #[test]
    fn repair_takes_an_option_the_menu_offers() {
        let mut lmu = menu();
        lmu.repair = Some(Choice {
            current: 1,
            options: ["No reparar", "Reparar carrocería", "Reparar todo"]
                .map(Into::into)
                .into(),
        });
        let to = |option: &str| Ok(Some(option.to_string()));
        for option in ["No reparar", "Reparar todo"] {
            assert_eq!(repair_change(option, &lmu), to(option));
        }
        // Another case: written as the menu names it
        assert_eq!(repair_change("no REPARAR", &lmu), to("No reparar"));
        // Already selected: nothing to write
        assert_eq!(repair_change("Reparar carrocería", &lmu), Ok(None));
        assert_eq!(repair_change("Repair", &lmu), Err(()));

        let mut iracing = iracing_menu();
        assert_eq!(repair_change("on", &iracing), to("on"));
        assert_eq!(repair_change("off", &iracing), Ok(None));
        iracing.repair.as_mut().unwrap().current = 1;
        assert_eq!(repair_change("off", &iracing), to("off"));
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
            let planned = plan(&stop, &menu, &ToFinish::default(), Edited::default(), false);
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
            );
            assert!(planned.unavailable.is_empty());
            assert_eq!(planned.change.unwrap().repair, None);
        }
    }

    #[test]
    fn edits_are_told_from_what_bono_saw_until_the_next_stop() {
        let menu = menu_at(80.0);
        let first = Seen::observe(None, 1, &menu);
        assert_eq!(first.edited, Edited::default());
        // The same menu: nothing edited
        assert_eq!(
            Seen::observe(Some(&first), 1, &menu).edited,
            Edited::default()
        );
        // The pilot changed the energy on the MFD
        let edited = Seen::observe(Some(&first), 1, &menu_at(70.0));
        assert!(edited.edited.fuel && !edited.edited.tyres);
        // It stays the pilot's, even set back
        assert!(Seen::observe(Some(&edited), 1, &menu).edited.fuel);
        // Until our next stop
        assert_eq!(
            Seen::observe(Some(&edited), 2, &menu).edited,
            Edited::default()
        );
        // What Bono set isn't the pilot's
        let mut ours = first.clone();
        ours.set_by_us(&menu_at(60.0));
        assert_eq!(
            Seen::observe(Some(&ours), 1, &menu_at(60.0)).edited,
            Edited::default()
        );
    }

    #[test]
    fn words_say_what_happened_in_the_pilots_language() {
        assert_eq!(Outcome::Unchanged.words("en"), None);
        assert_eq!(Outcome::Set.words("en"), Some("Pit menu is set."));
        assert!(Outcome::Incomplete.words("es").unwrap().contains("no todo"));
        assert_eq!(Outcome::Set.words("ja"), None);
        // Spoken words only (`ProactiveCallCandidate::validate`)
        for lang in ["en", "es", "fr", "de", "it", "pt"] {
            for outcome in [Outcome::Set, Outcome::Incomplete] {
                let words = outcome.words(lang).unwrap();
                assert!(!words.contains(['/', '*', '#', '-']), "{words}");
            }
        }
    }

    /// A game whose menu takes what's written to it (energy, tyres and repair), counting writes
    pub(crate) struct Game {
        pub menu: Mutex<PitMenu>,
        writes: Mutex<u32>,
    }

    impl Game {
        pub(crate) fn new(menu: PitMenu) -> Arc<Self> {
            Arc::new(Self {
                menu: Mutex::new(menu),
                writes: Mutex::new(0),
            })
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
            for at in 0..4 {
                if let Some(fit) = change.tyres[at] {
                    menu.corners.as_mut().unwrap()[at].fitted = fit;
                }
            }
            if let Some(repair) = change.repair {
                menu.repair.as_mut().unwrap().current = repair;
            }
            Ok(())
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
            let outcome = prepare(&tool, &seen, 0, racing, setup, false, ToFinish::default()).await;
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
                true,
                to_finish_setup.clone(),
                true,
                to_finish(leave, 8.0),
            )
        };
        // Prepared: set to what reaching the flag takes
        assert_eq!(sync(60.0, 0).await, Outcome::Set);
        assert_eq!(game.energy(), 60.0);
        // The use drifts within half a lap: left alone, silently
        assert_eq!(sync(63.0, 0).await, Outcome::Unchanged);
        assert_eq!(game.writes(), 1);
        // Past it: set again
        assert_eq!(sync(66.0, 0).await, Outcome::Set);
        assert_eq!(game.energy(), 66.0);
        // The pilot sets it on the MFD: theirs until the stop
        game.pilot_sets(90.0);
        assert_eq!(sync(50.0, 0).await, Outcome::Unchanged);
        assert_eq!(game.energy(), 90.0);
        // After our stop, it's prepared again
        assert_eq!(sync(50.0, 1).await, Outcome::Set);
        assert_eq!(game.energy(), 50.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_the_game_refuses_is_said_not_to_have_taken() {
        let game = Game::new(menu_at(30.0));
        let tool = PitTool::new(game.clone());
        let seen = SeenStore::default();
        let slicks = PitSetup {
            tyres: Some("Soft".into()),
            ..setup(PitFuelMode::Full)
        };
        let outcome = prepare(
            &tool,
            &seen,
            0,
            true,
            Some(slicks),
            false,
            ToFinish::default(),
        )
        .await;
        // The energy was set, the tyres aren't offered
        assert_eq!(outcome, Outcome::Incomplete);
        assert_eq!(game.energy(), 100.0);
    }
}
