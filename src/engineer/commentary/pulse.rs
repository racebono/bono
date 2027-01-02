//! What's worth a remark: watches the session about once a second and raises a moment when
//! something happens the pilot would want to hear about, or should. No I/O and no clock of its own.

use std::collections::{BTreeSet, HashMap, VecDeque};

use super::{
    CommentaryOutcome,
    mood::{MoodNow, MoodState},
};
use crate::engineer::tool::{fmt_lap, unbracket};

/// Laps kept to judge the pace by
const RECENT_LAPS: usize = 8;
/// The most things one remark is about: it's two sentences at most
const MAX_KINDS: usize = 3;
const CLASS_BEST: &str = "fastest lap in class";
const PERSONAL_BEST: &str = "personal best";

// ------------------------------------------------------------------------------------ the sample

/// The session now, as the data thread reads it. What a simulator doesn't report is none, and
/// nothing is said about it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PulseSample {
    pub epoch: i64,
    /// `lmu`, `iracing` or `rrre`
    pub sim: Option<String>,
    pub session_type: Option<String>,
    pub phase: Option<String>,
    pub session_time_s: f64,
    pub time_left_s: Option<f64>,
    /// Until the leader's flag, in a race of laps
    pub laps_left: Option<i64>,
    /// How long the session is
    pub total_session_s: Option<f64>,
    /// None in a timed race
    pub max_laps: Option<i64>,
    pub under_fcy: bool,
    pub in_pit_lane: bool,
    pub in_garage: bool,
    pub in_quali_hot_lap: bool,
    pub lap: i64,
    pub laps_completed: i64,
    /// The player's current stint
    pub stint: Option<i64>,
    /// Where they started the race in their class
    pub grid_position: Option<i64>,
    pub class_position: Option<i64>,
    pub position_estimated: bool,
    pub player_finished: bool,
    pub last_lap: Option<LapPulse>,
    /// The player's best lap, as the standings have it: only the simulator knows which laps count
    pub best_lap_s: Option<f64>,
    /// The best lap of the other cars in the class
    pub class_best_lap_s: Option<f64>,
    /// The cars next to the player in their class, in race order
    pub rival_ahead: Option<Rival>,
    pub rival_behind: Option<Rival>,
    /// Class leader (P1) when the player is running P3 or lower in class
    pub class_leader: Option<Rival>,
    /// Whether the player is on the class leader's lead lap (`None` when unknown / assumed true)
    pub on_lead_lap: Option<bool>,
    /// Non-adjacent same-class rivals within ~15 s race gap of the player (excluding player,
    /// `rival_ahead`, `rival_behind`, and `class_leader`)
    pub nearby_class_rivals: Vec<NearbyRival>,
    pub track_limit_points_left: Option<i64>,
    pub incident_points: Option<f64>,
    pub max_incident_points: Option<f64>,
    pub penalties: i64,
    pub penalty_reason: Option<String>,
    /// Since when the player has been off the circuit, until what it cost is known
    pub off_track_since_s: Option<f64>,
    /// What the last time off the circuit cost
    pub off_track_loss: Option<OffTrackLoss>,
    /// An impact during this lap
    pub contact: bool,
    pub last_impact_ago_s: Option<f64>,
    /// The nearest other car on track, whatever its place
    pub nearest_car_track_gap_s: Option<f64>,
    /// The most damaged mechanical part (0-1)
    pub mech_damage_max: Option<f64>,
    /// Bodywork damage summed over the car's zones (0 for none or unknown)
    pub body_damage: u32,
    /// Any tyre currently flat or wheel detached
    pub tire_flat_or_detached: bool,
    pub live_tyres: Option<LiveTyrePulse>,
    /// Laps of fuel or energy left over at the flag
    pub fuel_margin_laps: Option<f64>,
    pub worst_repeated_corner: Option<CornerLoss>,
}

impl PulseSample {
    fn is_race(&self) -> bool {
        self.session_type.as_deref() == Some("race")
    }

    /// The leader has taken the flag
    fn is_over(&self) -> bool {
        self.phase.as_deref() == Some("over")
    }

    /// Enough of the race is left for a tip about a corner to be acted on: always outside races
    fn race_left_for_tip(&self, t: &CommentaryThresholds) -> bool {
        !self.is_race()
            || (!self.is_over()
                && self
                    .laps_left
                    .is_none_or(|laps| laps >= t.corner_tip_min_laps_left)
                && self
                    .time_left_s
                    .is_none_or(|left| left > t.corner_tip_min_left_s))
    }

    /// How much of the race is done (0-1), by laps or by time, whichever is further
    fn race_done(&self) -> Option<f64> {
        let laps = (self.max_laps)
            .filter(|max| *max > 0)
            .map(|max| self.laps_completed as f64 / max as f64);
        let time = (self.total_session_s.filter(|total| *total > 0.0))
            .zip(self.time_left_s)
            .map(|(total, left)| 1.0 - left / total);
        laps.into_iter().chain(time).reduce(f64::max)
    }

    /// A rival this close for the place, ahead or behind
    fn battle_within(&self, seconds: f64) -> bool {
        (self.rival_ahead.iter().chain(&self.rival_behind))
            .filter_map(|rival| rival.gap_s)
            .any(|gap| gap <= seconds)
    }
}

/// The player's last complete lap
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LapPulse {
    pub lap: i64,
    pub time_s: Option<f64>,
    /// None while the line may yet cancel it
    pub invalid: Option<bool>,
    /// Driven whole, without a stop or a full course yellow
    pub green: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rival {
    pub vehicle: i64,
    /// The driver's surname or the car's number
    pub name: String,
    /// Seconds between them and the player, whichever is ahead
    pub gap_s: Option<f64>,
    pub in_pit_lane: bool,
    pub pit_stops: i64,
    pub compound: Option<String>,
}

/// A non-adjacent same-class rival near the player in race gap (for pack pit-stop calls)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NearbyRival {
    pub rival: Rival,
    pub class_position: i64,
    /// `true` when ahead of the player in class standings (`class_position < player_pos`)
    pub ahead: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OffTrackLoss {
    /// When the player went off: its `off_track_since_s`
    pub at_s: f64,
    /// 0 when it can't be told
    pub loss_s: f64,
    pub corner: String,
}

/// The tyres and brakes over the player's last complete lap
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveTyrePulse {
    pub lap: i64,
    /// The tyre and the brake furthest over their optimum, if any was
    pub hot_tyre: Option<HotSpot>,
    pub hot_brake: Option<HotSpot>,
    /// The fastest wearing tyre's wear over the lap, and its average over the stint's laps before
    pub wear_pct: Option<f64>,
    pub stint_wear_pct: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HotSpot {
    /// e.g. `front left tyre`
    pub part: String,
    pub over_c: f64,
}

/// A corner slower than the player's own usual pass on each of their last two clean laps
#[derive(Clone, Debug, PartialEq)]
pub struct CornerLoss {
    pub turn: i64,
    pub name: String,
    /// On the better of the two laps
    pub loss_s: f64,
}

// ----------------------------------------------------------------------------------- the moments

/// What's known of the radio, from outside: session times, in seconds
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuietState {
    /// The race analyst is looking after the strategy
    pub analyst_running: bool,
    /// One of its calls waits to be played, or plays
    pub analyst_call_active: bool,
    /// A pilot or scheduled answer turn is currently in flight: hold new moments in `waiting`
    /// until it finishes (without adding the post-Q&A breathing tail for scheduled turns).
    pub turn_active: bool,
    pub last_analyst_played_s: Option<f64>,
    pub last_qa_finished_s: Option<f64>,
    /// The analyst last looked at a rival's stop
    pub recent_analyst_rival_stop_s: Option<f64>,
    /// `FuelSaveTracker` currently owns fuel radio, suppressing `MomentKind::FuelMarginTight`.
    pub fuel_save_active: bool,
}

/// The starting values, to be tuned on recordings
#[derive(Clone, Debug)]
pub struct CommentaryThresholds {
    pub closing_s_per_lap: f64,
    pub closing_min_gap_s: f64,
    pub closing_max_gap_s: f64,
    /// Closer than this, a battle is worth another word
    pub close_gap_s: f64,
    pub position_hold_s: f64,
    pub rival_stop_quiet_s: f64,
    /// Max race gap (s) for announcing non-adjacent battle-pack rival pit entries
    pub pack_pit_gap_s: f64,
    /// Max race gap (s) for announcing the class leader (P1) pitting when running P3+
    pub leader_pit_gap_s: f64,
    pub best_lap_improvement_s: f64,
    pub laps_between_bests: i64,
    pub steady_laps: usize,
    pub steady_spread_s: f64,
    pub steady_off_best_s: f64,
    pub mistake_loss_s: f64,
    /// No blame within this long of an impact or of traffic
    pub blame_clear_s: f64,
    /// No blame with another car this close on track
    pub blame_car_gap_s: f64,
    pub blame_damage: f64,
    pub corner_loss_s: f64,
    /// In a race, a corner tip needs this much of it left (s), or this many laps, to be of use
    pub corner_tip_min_left_s: f64,
    pub corner_tip_min_laps_left: i64,
    /// A race is calm with no rival this close
    pub calm_gap_s: f64,
    pub incident_share: f64,
    pub incident_step: f64,
    /// Over the optimum, by the hotter of the surface and the carcass: LMU's surfaces cool on the
    /// straights, so there it's the carcass that tells
    pub tyre_hot_c: f64,
    /// RaceRoom's alone: LMU gives no optimum for the brakes
    pub brake_hot_c: f64,
    pub hot_laps: u32,
    pub ignored_after_laps: i64,
    pub wear_spike: f64,
    /// A wear spike is also this many points of tyre life more than usual: a lap's wobble isn't
    pub wear_spike_min_delta_pct: f64,
    /// One lap can't wear half a tyre on track: above this is a puncture or a tyre change
    pub wear_spike_max_pct: f64,
    /// A wear spike this many points over usual, on a lap without an impact, is the pilot's lockup
    pub heavy_wear_spike_delta_pct: f64,
    pub margin_safe_laps: f64,
    pub margin_tight_laps: f64,
    pub settle_places: i64,
    pub settle_gap_s: f64,
    pub closing_laps: i64,
    pub closing_time_s: f64,
    /// Moments raised this close together are one remark
    pub batch_s: f64,
    pub cooldown_s: f64,
    /// After a remark nobody heard
    pub retry_s: f64,
    pub breathing_s: f64,
    /// How long a moment waits for the radio to be free
    pub keep_s: f64,
    pub keep_warning_s: f64,
    pub keep_qualifying_s: f64,
    /// A remark whose outcome never came doesn't hold the next one longer than this
    pub outcome_within_s: f64,
}

impl Default for CommentaryThresholds {
    fn default() -> Self {
        Self {
            closing_s_per_lap: 0.3,
            closing_min_gap_s: 0.8,
            closing_max_gap_s: 8.0,
            close_gap_s: 1.5,
            position_hold_s: 12.0,
            rival_stop_quiet_s: 30.0,
            pack_pit_gap_s: 10.0,
            leader_pit_gap_s: 60.0,
            best_lap_improvement_s: 0.15,
            laps_between_bests: 2,
            steady_laps: 4,
            steady_spread_s: 0.50,
            steady_off_best_s: 0.5,
            mistake_loss_s: 1.5,
            blame_clear_s: 5.0,
            blame_car_gap_s: 2.0,
            blame_damage: 0.01,
            corner_loss_s: 0.30,
            corner_tip_min_left_s: 90.0,
            corner_tip_min_laps_left: 2,
            calm_gap_s: 2.0,
            incident_share: 0.75,
            incident_step: 2.0,
            tyre_hot_c: 12.0,
            brake_hot_c: 150.0,
            hot_laps: 2,
            ignored_after_laps: 2,
            wear_spike: 1.35,
            wear_spike_min_delta_pct: 1.0,
            wear_spike_max_pct: 50.0,
            heavy_wear_spike_delta_pct: 1.5,
            margin_safe_laps: 0.5,
            margin_tight_laps: 0.1,
            settle_places: 2,
            settle_gap_s: 1.5,
            closing_laps: 5,
            closing_time_s: 600.0,
            batch_s: 1.5,
            cooldown_s: 90.0,
            retry_s: 20.0,
            breathing_s: 45.0,
            keep_s: 30.0,
            keep_warning_s: 120.0,
            keep_qualifying_s: 240.0,
            outcome_within_s: 90.0,
        }
    }
}

/// What a moment is about, the most worth saying first
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MomentKind {
    ChequeredFlag,
    TrackLimitWarning,
    TyreIgnoredWarning,
    SelfInflictedMistake,
    PositionChange,
    FinalLapBattle,
    FuelMarginTight,
    TyreOrBrakeDrift,
    RivalClosing,
    CatchingAhead,
    RivalPitted,
    ClassBest,
    PersonalBest,
    ClosingLaps,
    Halfway,
    EarlySettle,
    RepeatedCornerLoss,
    ConsistentStint,
}

impl MomentKind {
    /// Still worth saying a while later
    fn keeps(self) -> bool {
        matches!(
            self,
            Self::ChequeredFlag
                | Self::TrackLimitWarning
                | Self::TyreIgnoredWarning
                | Self::TyreOrBrakeDrift
                | Self::FuelMarginTight
                | Self::EarlySettle
                | Self::Halfway
                | Self::ClosingLaps
        )
    }

    /// Something for the pilot to act on, as true a lap later: the closing laps too, with the
    /// fuel tight
    fn warns(self, s: &PulseSample, t: &CommentaryThresholds) -> bool {
        match self {
            Self::TrackLimitWarning
            | Self::TyreIgnoredWarning
            | Self::TyreOrBrakeDrift
            | Self::FuelMarginTight => true,
            Self::ClosingLaps => fuel_tight(s, t),
            _ => false,
        }
    }

    /// Takes the place of a remark being written
    fn supersedes(self) -> bool {
        matches!(self, Self::ChequeredFlag | Self::TrackLimitWarning)
    }
}

/// Something to remark on, with the figures it rests on
#[derive(Clone, Debug, PartialEq)]
pub struct CommentaryMoment {
    pub id: u64,
    pub epoch: i64,
    pub session_time_s: f64,
    pub kinds: Vec<MomentKind>,
    /// The facts, in English
    pub summary: String,
    /// Not held back by the pause between remarks
    pub bypasses_cooldown: bool,
    /// Still worth hearing once the player has finished
    pub allow_after_finish: bool,
    /// A warning ([`MomentKind::warns`]), which comes with nothing else
    pub warning: bool,
    /// The player's place in class, for a moment about a pass or a battle: untrue once that has
    /// changed
    pub place: Option<i64>,
    /// Takes the place of a remark being written
    pub priority_supersede: bool,
}

/// Role of a rival whose pit-lane entry is being reported
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PitRole {
    Ahead,
    Behind,
    ClassLeader,
    Pack { class_position: i64, ahead: bool },
}

impl PitRole {
    fn is_priority_one(self) -> bool {
        matches!(self, Self::Ahead | Self::Behind | Self::ClassLeader)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PittedCar {
    vehicle: i64,
    name: String,
    role: PitRole,
}

/// A moment waiting to be handed over
#[derive(Clone, Debug)]
struct Raised {
    kind: MomentKind,
    at_s: f64,
    /// What to say, for [`told`] to complete
    text: String,
    /// The player's place, or the rival it's about: untrue once that has changed
    about: Option<i64>,
    bypasses_cooldown: bool,
    bypasses_batch: bool,
    /// Coalesced rivals for `MomentKind::RivalPitted`
    pitted: Vec<PittedCar>,
}

/// How the gap to a rival goes from one green lap to the next
#[derive(Clone, Debug, Default)]
struct Trend {
    vehicle: Option<i64>,
    pit_stops: i64,
    gaps: Vec<f64>,
    /// The gap when it was last remarked on
    called: Option<f64>,
    close_called: bool,
}

impl Trend {
    /// Takes the gap at the end of a lap, and tells how fast it shrinks, in seconds a lap, when
    /// that's news
    fn follow(
        &mut self,
        rival: Option<&Rival>,
        green: bool,
        t: &CommentaryThresholds,
    ) -> Option<f64> {
        let Some((rival, gap)) = rival.and_then(|rival| Some((rival, rival.gap_s?))) else {
            *self = Self::default();
            return None;
        };
        if self.vehicle != Some(rival.vehicle) {
            *self = Self {
                vehicle: Some(rival.vehicle),
                ..Self::default()
            };
        }
        if !green || rival.in_pit_lane || rival.pit_stops != self.pit_stops {
            self.gaps.clear();
        }
        self.pit_stops = rival.pit_stops;
        if self.gaps.last().is_some_and(|last| gap >= *last) {
            self.called = None;
            self.close_called = false;
        }
        self.gaps.push(gap);
        if self.gaps.len() > 3 {
            self.gaps.remove(0);
        }
        let close = gap < t.close_gap_s;
        let news =
            self.called.is_none_or(|called| gap <= called / 2.0) || (close && !self.close_called);
        let [a, b, c] = self.gaps[..] else {
            return None;
        };
        let closing = a - b >= t.closing_s_per_lap && b - c >= t.closing_s_per_lap;
        if !news || !closing || gap <= t.closing_min_gap_s || gap > t.closing_max_gap_s {
            return None;
        }
        self.called = Some(gap);
        self.close_called |= close;
        Some((a - c) / 2.0)
    }
}

/// A change of place, until it has held long enough to be one
#[derive(Clone, Debug)]
struct PlaceChange {
    since_s: f64,
    rival: String,
    /// Every step of it was a pass on track
    on_track: bool,
    clean: bool,
}

/// The player off the circuit, until the corner's cost is known
#[derive(Clone, Copy, Debug)]
struct Excursion {
    at_s: f64,
    lap: i64,
    /// Nobody else may have had a hand in it
    alone: bool,
}

#[derive(Clone, Debug)]
struct SeenLap {
    lap: i64,
    time_s: Option<f64>,
    clean: bool,
    invalid: bool,
    place: Option<i64>,
    /// The car ahead in class at its end, and the gap
    ahead: Option<(i64, f64)>,
}

/// What's been said and seen in the current stint
#[derive(Clone, Debug, Default)]
struct StintState {
    stint: Option<i64>,
    steady_called: bool,
    corners: BTreeSet<i64>,
    best_margin: Option<f64>,
    margin_called: bool,
    hot_laps: u32,
    heat_called: bool,
    /// The lap the pilot heard of it on
    heat_warned_lap: Option<i64>,
    heat_ignored: bool,
    wear_called: bool,
}

/// Everything followed within one session: started over with each
#[derive(Clone, Debug, Default)]
struct Session {
    previous: PulseSample,
    mood: MoodState,
    last_lap: Option<i64>,
    laps: VecDeque<SeenLap>,
    best_s: Option<f64>,
    last_best_lap: Option<i64>,
    ahead: Trend,
    behind: Trend,
    place: Option<i64>,
    place_change: Option<PlaceChange>,
    last_pit_lap: Option<i64>,
    /// The player's lap when a watched rival was last seen in the pit lane
    rival_pit_laps: HashMap<i64, i64>,
    /// Last seen `in_pit_lane` state per watched rival vehicle_id (survives position shuffles)
    rival_in_pit: HashMap<i64, bool>,
    rival_pit_called: HashMap<i64, f64>,
    last_unsafe_s: Option<f64>,
    /// The last two laps with an impact or damage in them (so a late-lap impact still within
    /// `blame_clear_s` across start/finish doesn't overwrite the lap it happened on)
    last_hit_lap: Option<i64>,
    prev_hit_lap: Option<i64>,
    last_off_track_lap: Option<i64>,
    prev_off_track_lap: Option<i64>,
    excursion: Option<Excursion>,
    last_mistake_lap: Option<i64>,
    incidents_called: Option<f64>,
    solo_incident_laps: VecDeque<i64>,
    invalid_laps_called: bool,
    stint: StintState,
    settle_called: bool,
    closing_called: bool,
    final_lap_battle_called: bool,
    /// Player `laps_completed` threshold from which we are on our own final lap in a lap race.
    final_lap_from: Option<i64>,
    /// Previous clean green lap's same-class rival ahead `(vehicle, pit_stops, gap_s)` for
    /// detecting sudden single-lap rival gap collapses.
    prev_ahead_clean: Option<(i64, i64, f64)>,
    waiting: Vec<Raised>,
    /// The remark handed over, until its outcome: its id, when, and whether it warned of heat
    handed_over: Option<(u64, f64, bool)>,
    /// No routine remark before this
    quiet_until_s: f64,
}

/// Follows the session and raises the moments worth a remark, with the mood they leave
#[derive(Debug)]
pub struct PulseTracker {
    thresholds: CommentaryThresholds,
    next_id: u64,
    session: Option<Session>,
}

impl PulseTracker {
    pub fn new(thresholds: CommentaryThresholds) -> Self {
        Self {
            thresholds,
            next_id: 0,
            session: None,
        }
    }

    /// The mood, once a session is followed
    pub fn mood(&self) -> Option<MoodNow> {
        self.session.as_ref().map(|session| session.mood.snapshot())
    }

    /// The spotter told of a car alongside: what happens around then may not be the pilot's doing
    pub fn record_spotter_traffic(&mut self, session_time_s: f64) {
        let clear_s = self.thresholds.blame_clear_s;
        if let Some(session) = &mut self.session {
            session.last_unsafe_s = Some(session_time_s);
            if let Some(excursion) = &mut session.excursion
                && (session_time_s - excursion.at_s).abs() <= clear_s
            {
                excursion.alone = false;
            }
        }
    }

    /// What became of a moment `tick` gave
    pub fn on_outcome(&mut self, id: u64, outcome: CommentaryOutcome, session_time_s: f64) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some((_, _, heat)) = session.handed_over.take_if(|(handed, _, _)| *handed == id) else {
            return;
        };
        let pause = match outcome {
            CommentaryOutcome::Played => {
                if heat {
                    session.stint.heat_warned_lap = Some(session.previous.lap);
                }
                self.thresholds.cooldown_s
            }
            CommentaryOutcome::Dropped | CommentaryOutcome::Silenced => self.thresholds.retry_s,
        };
        session.quiet_until_s = session.quiet_until_s.max(session_time_s + pause);
    }

    /// Takes the session as it is now, and gives the moment to remark on, if there's one
    pub fn tick(&mut self, sample: &PulseSample, quiet: QuietState) -> Option<CommentaryMoment> {
        let t = &self.thresholds;
        let Some(session) =
            (self.session.as_mut()).filter(|session| session.previous.epoch == sample.epoch)
        else {
            self.session = Some(Session::start(sample, t));
            return None;
        };
        session.follow(sample, quiet, t);
        session.previous = sample.clone();
        let raised = session.ready(sample, quiet, t)?;

        let id = self.next_id;
        self.next_id += 1;
        let kinds = raised.iter().map(|raised| raised.kind).collect::<Vec<_>>();
        let heat = kinds.contains(&MomentKind::TyreOrBrakeDrift) && session.stint.heat_called;
        session.handed_over = Some((id, sample.session_time_s, heat));
        let texts = raised.iter().map(|raised| raised.text.as_str());
        let placed = raised.iter().any(|raised| raised.about.is_some());
        Some(CommentaryMoment {
            id,
            epoch: sample.epoch,
            session_time_s: sample.session_time_s,
            summary: unbracket(&texts.collect::<Vec<_>>().join("; ")),
            bypasses_cooldown: raised.iter().any(|raised| raised.bypasses_cooldown),
            allow_after_finish: kinds.contains(&MomentKind::ChequeredFlag),
            warning: kinds.iter().any(|kind| kind.warns(sample, t)),
            place: sample.class_position.filter(|_| placed),
            priority_supersede: kinds.iter().any(|kind| kind.supersedes()),
            kinds,
        })
    }
}

impl Session {
    /// Follows the session from `sample` on: what it already shows isn't news
    fn start(sample: &PulseSample, t: &CommentaryThresholds) -> Self {
        let mut session = Self {
            previous: sample.clone(),
            last_lap: (sample.last_lap)
                .filter(|lap| lap.invalid.is_some())
                .map(|lap| lap.lap),
            best_s: sample.best_lap_s,
            place: sample.class_position,
            incidents_called: near_incident_limit(sample, t),
            last_pit_lap: sample.in_pit_lane.then_some(sample.lap),
            ..Self::default()
        };
        session.mood.reset(sample.epoch);
        session.stint.stint = sample.stint;
        session.record_watched_pit_states(sample);
        session
    }

    fn record_watched_pit_states(&mut self, s: &PulseSample) {
        let mut current = HashMap::new();
        for r in s
            .rival_ahead
            .iter()
            .chain(&s.rival_behind)
            .chain(&s.class_leader)
            .chain(s.nearby_class_rivals.iter().map(|n| &n.rival))
        {
            current.insert(r.vehicle, r.in_pit_lane);
            if r.in_pit_lane {
                self.rival_pit_laps.insert(r.vehicle, s.lap);
            }
        }
        self.rival_in_pit = current;
    }

    fn raise(&mut self, kind: MomentKind, s: &PulseSample, text: String) {
        let vehicle = |rival: &Option<Rival>| rival.as_ref().map(|rival| rival.vehicle);
        let bypasses = matches!(kind, MomentKind::ChequeredFlag | MomentKind::FinalLapBattle);
        self.waiting.push(Raised {
            kind,
            at_s: s.session_time_s,
            text,
            about: match kind {
                MomentKind::PositionChange => s.class_position,
                MomentKind::CatchingAhead => vehicle(&s.rival_ahead),
                MomentKind::RivalClosing => vehicle(&s.rival_behind),
                _ => None,
            },
            bypasses_cooldown: bypasses,
            bypasses_batch: bypasses,
            pitted: Vec::new(),
        });
    }

    fn follow(&mut self, s: &PulseSample, quiet: QuietState, t: &CommentaryThresholds) {
        if self.previous.player_finished {
            return;
        }
        if s.stint != self.stint.stint {
            self.stint = StintState {
                stint: s.stint,
                ..StintState::default()
            };
        }
        if s.in_pit_lane {
            self.last_pit_lap = Some(s.lap);
        }
        for rival in s
            .rival_ahead
            .iter()
            .chain(&s.rival_behind)
            .chain(&s.class_leader)
            .chain(s.nearby_class_rivals.iter().map(|n| &n.rival))
        {
            if rival.in_pit_lane {
                self.rival_pit_laps.insert(rival.vehicle, s.lap);
            }
        }

        self.follow_safety(s, t);
        self.follow_excursion(s, t);
        self.follow_limits(s, t);
        if s.is_race() {
            self.follow_rival_stops(s, quiet, t);
            self.follow_place(s, t);
            self.follow_race_arc(s, t);
        }
        if let Some(lap) = s.last_lap
            && let Some(invalid) = lap.invalid
            && self.last_lap != Some(lap.lap)
        {
            self.last_lap = Some(lap.lap);
            self.finish_lap(s, lap, invalid, quiet, t);
        }
        // The standings may have it before or after the lap
        self.follow_best(s, t);
        if s.player_finished && s.is_race() {
            let place = s.class_position.map_or(String::new(), |place| {
                let from = (s.grid_position)
                    .map_or(String::new(), |grid| format!(", from P{grid} on the grid"));
                format!(", P{place} in class{from}")
            });
            let text = format!("Chequered flag: the pilot has finished the race{place}");
            self.raise(MomentKind::ChequeredFlag, s, text);
        }
    }

    /// Notes when somebody else may have had a hand in what happens
    fn follow_safety(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let damaged = (self.previous.mech_damage_max.zip(s.mech_damage_max))
            .is_some_and(|(before, now)| now - before > t.blame_damage)
            || s.body_damage > self.previous.body_damage;
        let hit = damaged
            || s.tire_flat_or_detached
            || s.contact
            || s.last_impact_ago_s
                .is_some_and(|ago| ago <= t.blame_clear_s);
        let car_near = (s.nearest_car_track_gap_s).is_some_and(|gap| gap <= t.blame_car_gap_s);
        if hit || car_near {
            self.last_unsafe_s = Some(s.session_time_s);
        }
        if hit && self.last_hit_lap != Some(s.lap) {
            self.prev_hit_lap = self.last_hit_lap;
            self.last_hit_lap = Some(s.lap);
        }
        // A car coming past afterwards had no part in it, but an impact may be the reason
        if hit && let Some(excursion) = &mut self.excursion {
            excursion.alone = false;
        }
    }

    /// Whether what happened just now was the player's doing alone, as far as can be told
    fn alone(&self, now: f64, t: &CommentaryThresholds) -> bool {
        self.last_unsafe_s
            .is_none_or(|at| now - at > t.blame_clear_s)
    }

    fn follow_excursion(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let now = s.session_time_s;
        if s.off_track_since_s.is_some() && self.last_off_track_lap != Some(s.lap) {
            self.prev_off_track_lap = self.last_off_track_lap;
            self.last_off_track_lap = Some(s.lap);
        }
        if let Some(at_s) = s.off_track_since_s
            && self.excursion.is_none_or(|known| known.at_s != at_s)
        {
            self.excursion = Some(Excursion {
                at_s,
                lap: s.lap,
                alone: self.alone(now, t),
            });
        }
        let Some(excursion) = self.excursion else {
            return;
        };
        let Some(loss) = (s.off_track_loss.as_ref()).filter(|loss| loss.at_s == excursion.at_s)
        else {
            return;
        };
        self.excursion = None;
        let lap = excursion.lap;
        if excursion.alone && loss.loss_s >= t.mistake_loss_s && self.last_mistake_lap != Some(lap)
        {
            self.last_mistake_lap = Some(lap);
            self.mood
                .apply_delta(-1.0, Some(format!("off at {} L{lap}", loss.corner)));
            let text = format!(
                "The pilot went off on their own at {}, losing {:.1} s",
                loss.corner, loss.loss_s
            );
            self.raise(MomentKind::SelfInflictedMistake, s, text);
        }
    }

    fn follow_limits(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let now = s.session_time_s;
        let warned_one_left = s.track_limit_points_left == Some(1)
            && (self.previous.track_limit_points_left).is_some_and(|left| left > 1);
        if warned_one_left {
            self.solo_incident_laps.clear();
            self.mood
                .apply_delta(-1.0, Some(format!("one track limit point left L{}", s.lap)));
            self.waiting.push(Raised {
                kind: MomentKind::TrackLimitWarning,
                at_s: now,
                text: "One track limit point left before a penalty".into(),
                about: None,
                bypasses_cooldown: true,
                bypasses_batch: true,
                pitted: Vec::new(),
            });
        }

        match near_incident_limit(s, t) {
            Some(points)
                if (self.incidents_called).is_none_or(|said| points >= said + t.incident_step) =>
            {
                self.incidents_called = Some(points);
                let limit = s.max_incident_points.unwrap_or(0.0);
                let text = format!(
                    "{points:.0} incident points of the {limit:.0} that mean disqualification \
                     (they may not all be the pilot's fault)"
                );
                self.raise(MomentKind::TrackLimitWarning, s, text);
            }
            Some(_) => {}
            None => self.incidents_called = None,
        }
        // iRacing gives one point for running wide: the only sign of it there
        let one_more = (self.previous.incident_points.zip(s.incident_points))
            .is_some_and(|(before, now)| now - before == 1.0);
        if s.sim.as_deref() == Some("iracing") && one_more && self.alone(now, t) {
            self.solo_incident_laps.push_back(s.lap);
            self.solo_incident_laps.retain(|lap| s.lap - lap < 3);
            if self.solo_incident_laps.len() >= 2 {
                self.solo_incident_laps.clear();
                self.mood
                    .apply_delta(-1.0, Some(format!("keeps running wide L{}", s.lap)));
            }
        }

        // LMU counts a quarter point for each track limit step: the pilot's own, when alone
        let cut = (self.previous.incident_points.zip(s.incident_points))
            .is_some_and(|(before, now)| now > before);
        if s.sim.as_deref() == Some("lmu") && cut && self.alone(now, t) {
            if (self.previous.track_limit_points_left).is_some_and(|left| left <= 1) {
                // Told, and one more would cost a penalty
                self.mood.apply_delta(
                    -1.5,
                    Some(format!(
                        "another track limit cut with one point left L{}",
                        s.lap
                    )),
                );
            } else if !warned_one_left {
                self.solo_incident_laps.push_back(s.lap);
                self.solo_incident_laps.retain(|lap| s.lap - lap < 3);
                if self.solo_incident_laps.len() >= 2 {
                    self.mood
                        .apply_delta(-1.0, Some(format!("repeated track limit cuts L{}", s.lap)));
                }
            }
        }

        let avoidable = match s.penalty_reason.as_deref() {
            Some("cut_track" | "cut_track_first" | "cut_track_multiple") => Some("track limits"),
            Some("pit_speeding") => Some("pit speeding"),
            // Perhaps not their fault
            _ => None,
        };
        if s.penalties > self.previous.penalties
            && let Some(why) = avoidable
        {
            self.mood
                .apply_delta(-1.0, Some(format!("{why} penalty L{}", s.lap)));
        }
    }

    fn follow_rival_stops(&mut self, s: &PulseSample, quiet: QuietState, t: &CommentaryThresholds) {
        // After the leader's flag, a car in the pits is a car that finished
        if s.is_over() || s.lap <= 1 {
            self.record_watched_pit_states(s);
            return;
        }
        let now = s.session_time_s;
        let told = quiet.analyst_running
            && within(quiet.recent_analyst_rival_stop_s, now, t.rival_stop_quiet_s);

        let mut candidates: Vec<(&Rival, PitRole)> = Vec::new();
        if let Some(r) = &s.rival_ahead {
            candidates.push((r, PitRole::Ahead));
        }
        if let Some(r) = &s.rival_behind {
            candidates.push((r, PitRole::Behind));
        }
        if s.class_position.is_some_and(|p| p >= 3)
            && s.on_lead_lap != Some(false)
            && let Some(r) = &s.class_leader
            && r.gap_s
                .is_some_and(|g| g.is_finite() && g <= t.leader_pit_gap_s)
        {
            candidates.push((r, PitRole::ClassLeader));
        }
        for n in &s.nearby_class_rivals {
            if n.rival
                .gap_s
                .is_some_and(|g| g.is_finite() && g <= t.pack_pit_gap_s)
            {
                candidates.push((
                    &n.rival,
                    PitRole::Pack {
                        class_position: n.class_position,
                        ahead: n.ahead,
                    },
                ));
            }
        }

        let mut newly_pitted: Vec<PittedCar> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (rival, role) in candidates {
            if !seen.insert(rival.vehicle) {
                continue;
            }
            let was_out = self.rival_in_pit.get(&rival.vehicle) == Some(&false);
            if !(was_out && rival.in_pit_lane) {
                continue;
            }
            let again = self
                .rival_pit_called
                .get(&rival.vehicle)
                .is_some_and(|&at| now - at < t.cooldown_s);
            if again || told {
                continue;
            }
            self.rival_pit_called.insert(rival.vehicle, now);
            newly_pitted.push(PittedCar {
                vehicle: rival.vehicle,
                name: rival.name.clone(),
                role,
            });
        }

        self.record_watched_pit_states(s);

        if newly_pitted.is_empty() {
            return;
        }
        let any_p1 = newly_pitted.iter().any(|c| c.role.is_priority_one());
        if let Some(existing) = self
            .waiting
            .iter_mut()
            .find(|r| r.kind == MomentKind::RivalPitted)
        {
            if now - existing.at_s <= t.batch_s {
                for car in newly_pitted {
                    if !existing.pitted.iter().any(|c| c.vehicle == car.vehicle) {
                        existing.pitted.push(car);
                    }
                }
                if any_p1 && !existing.bypasses_cooldown {
                    existing.bypasses_cooldown = true;
                    existing.at_s = now;
                }
                existing.text = format_pitted(&existing.pitted);
            } else if !existing.bypasses_cooldown {
                // Stale cooldown-held Priority 2 pack entry: replace rather than piggybacking a
                // long-past pack stop or inheriting its expired timestamp.
                existing.at_s = now;
                existing.bypasses_cooldown = any_p1;
                existing.text = format_pitted(&newly_pitted);
                existing.pitted = newly_pitted;
            } else if any_p1 {
                // Another Priority 1 car pitted while an earlier P1 call waited on `breathing`.
                for car in newly_pitted {
                    if !existing.pitted.iter().any(|c| c.vehicle == car.vehicle) {
                        existing.pitted.push(car);
                    }
                }
                existing.at_s = now;
                existing.text = format_pitted(&existing.pitted);
            }
        } else {
            let text = format_pitted(&newly_pitted);
            self.waiting.push(Raised {
                kind: MomentKind::RivalPitted,
                at_s: now,
                text,
                about: None,
                bypasses_cooldown: any_p1,
                bypasses_batch: false,
                pitted: newly_pitted,
            });
        }
    }

    fn follow_place(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let now = s.session_time_s;
        let Some(place) = s.class_position else {
            return;
        };
        if s.lap <= 1 || self.place.is_none() {
            self.place = Some(place);
            self.place_change = None;
            return;
        }
        if let Some(before) = self.previous.class_position
            && place != before
        {
            // On track, the car passed is the neighbour that was on the other side
            let (was, is) = match place < before {
                true => (&self.previous.rival_ahead, &s.rival_behind),
                false => (&self.previous.rival_behind, &s.rival_ahead),
            };
            let passed = (was.as_ref().zip(is.as_ref()))
                .filter(|(was, is)| was.vehicle == is.vehicle)
                .map(|(_, is)| is);
            let pitted = |lap: Option<i64>| lap.is_some_and(|lap| s.lap - lap <= 1);
            let on_track = passed
                .is_some_and(|rival| !pitted(self.rival_pit_laps.get(&rival.vehicle).copied()))
                && !pitted(self.last_pit_lap)
                && !s.position_estimated;
            let earlier = self.place_change.take();
            self.place_change = Some(PlaceChange {
                since_s: now,
                rival: passed.map_or(String::new(), |rival| rival.name.clone()),
                on_track: on_track && earlier.is_none_or(|change| change.on_track),
                clean: !s.contact,
            });
        }
        if self.place == Some(place) {
            self.place_change = None;
            return;
        }
        let held = (self.place_change).take_if(|change| now - change.since_s >= t.position_hold_s);
        let Some(change) = held else {
            return;
        };
        let gained = self.place.is_some_and(|before| place < before);
        self.place = Some(place);
        if !change.on_track {
            return;
        }
        let rival = &change.rival;
        let text = match gained {
            true => format!("The pilot passed {rival} on track, now P{place} in class"),
            false => format!("{rival} got past on track, the pilot is now P{place} in class"),
        };
        if gained && change.clean {
            self.mood
                .apply_delta(1.0, Some(format!("clean pass on {rival} L{}", s.lap)));
        }
        self.raise(MomentKind::PositionChange, s, text);
    }

    fn follow_race_arc(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let (before, done) = (self.previous.race_done(), s.race_done());
        if before.is_some_and(|before| before < 0.5) && done.is_some_and(|done| done >= 0.5) {
            self.raise(MomentKind::Halfway, s, "Halfway through the race".into());
        }

        // A short race isn't in its closing laps from the start
        let late = done.map_or(s.laps_completed >= 3, |done| done >= 0.5);
        if !self.closing_called && s.lap > 1 && to_go(s, t).is_some() && late {
            self.closing_called = true;
            self.raise(MomentKind::ClosingLaps, s, String::new());
        }

        // Entering the final lap with a same-class rival within 1.5 s on track: crisp one-shot
        // battle call. In a lap race, latch on `laps_completed` (same standings source as
        // `laps_left`) so we stay latched across the whole final lap even if telemetry `lap`
        // ticked a sample earlier or the rival closes mid-lap. In a timed race, wait until the
        // clock hits `0.0`.
        const FINAL_LAP_BATTLE_GAP_S: f64 = 1.5;
        let on_final_lap_by_laps = if let Some(laps_left) = s.laps_left {
            if laps_left == 1 {
                let from = *self.final_lap_from.get_or_insert_with(|| {
                    if self.previous.lap == 0 || s.laps_completed > self.previous.laps_completed {
                        s.laps_completed
                    } else {
                        s.laps_completed + 1
                    }
                });
                s.laps_completed >= from
            } else {
                self.final_lap_from = None;
                false
            }
        } else {
            false
        };
        let on_time_expired = late
            && (s.laps_left.is_none() || s.total_session_s.is_some_and(|total| total > 0.0))
            && s.time_left_s.is_some_and(|left| left <= 0.0);
        let on_final_lap = on_final_lap_by_laps || on_time_expired;
        if !self.final_lap_battle_called
            && !s.is_over()
            && !s.in_pit_lane
            && s.lap > 1
            && on_final_lap
        {
            let closest = [
                (s.rival_ahead.as_ref(), "ahead"),
                (s.rival_behind.as_ref(), "behind"),
            ]
            .into_iter()
            .filter_map(|(rival, side)| {
                let rival = rival.filter(|r| !r.in_pit_lane)?;
                let gap = rival
                    .gap_s
                    .filter(|g| g.is_finite() && *g <= FINAL_LAP_BATTLE_GAP_S)?;
                Some((rival, gap, side))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((rival, _gap, _side)) = closest {
                self.final_lap_battle_called = true;
                self.waiting.push(Raised {
                    kind: MomentKind::FinalLapBattle,
                    at_s: s.session_time_s,
                    text: String::new(),
                    about: Some(rival.vehicle),
                    bypasses_cooldown: true,
                    bypasses_batch: true,
                    pitted: Vec::new(),
                });
            }
        }
    }

    fn finish_lap(
        &mut self,
        s: &PulseSample,
        lap: LapPulse,
        invalid: bool,
        quiet: QuietState,
        t: &CommentaryThresholds,
    ) {
        let clean = lap.green && !invalid;
        let ahead = (s.rival_ahead.as_ref()).and_then(|rival| Some((rival.vehicle, rival.gap_s?)));
        self.laps.push_back(SeenLap {
            lap: lap.lap,
            time_s: lap.time_s,
            clean,
            invalid,
            place: s.class_position,
            ahead,
        });
        if self.laps.len() > RECENT_LAPS {
            self.laps.pop_front();
        }

        // Before what this lap adds
        let hot = hot_spot(s, lap.lap, t).is_some();
        if clean && !hot {
            self.mood.on_clean_lap();
        }
        self.follow_tyres(s, lap.lap, lap.green, t);
        self.follow_invalid_laps(s, lap.lap);
        if clean {
            self.follow_steady(s, t);
            self.follow_corners(s, t);
        }
        if s.is_race() {
            let hit_on_lap = self.last_hit_lap == Some(lap.lap) || self.prev_hit_lap == Some(lap.lap);
            let off_track_on_lap = self.last_off_track_lap == Some(lap.lap)
                || self.prev_off_track_lap == Some(lap.lap)
                || self.last_mistake_lap == Some(lap.lap);
            self.follow_gaps(s, lap.green && !hit_on_lap && !off_track_on_lap, t);
            if clean && !quiet.analyst_running && !quiet.fuel_save_active {
                self.follow_margin(s, t);
            }
            if lap.lap == 2 && !self.settle_called {
                self.settle_called = true;
                let moved = (s.grid_position.zip(s.class_position))
                    .filter(|(grid, place)| (grid - place).abs() >= t.settle_places);
                if moved.is_some() || s.battle_within(t.settle_gap_s) {
                    let from = moved.map_or(String::new(), |(grid, _)| {
                        format!(", from P{grid} on the grid")
                    });
                    let text = format!("Two laps in, the race is settling{from}");
                    self.raise(MomentKind::EarlySettle, s, text);
                }
            }
        }
    }

    /// The tyres and brakes over the last lap, `green` if it was driven whole: a lap with a stop in
    /// it (a puncture, then the pit) says nothing of how the tyres wear
    fn follow_tyres(&mut self, s: &PulseSample, lap: i64, green: bool, t: &CommentaryThresholds) {
        let Some(tyres) = s.live_tyres.as_ref().filter(|tyres| tyres.lap == lap) else {
            return;
        };
        // An impact on the lap could be somebody else's, however much it cost, and the wear it
        // took (a spin, a flat spot) says nothing of how the stint wears: no call, so a later
        // spike of the stint's own is still called
        let hit_on_lap = self.last_hit_lap == Some(lap) || self.prev_hit_lap == Some(lap);
        if green
            && !s.in_pit_lane
            && !hit_on_lap
            && let Some((wear, usual)) = tyres.wear_pct.zip(tyres.stint_wear_pct)
            && usual > 0.0
            && wear < t.wear_spike_max_pct
            && wear >= usual * t.wear_spike
            && wear - usual >= t.wear_spike_min_delta_pct
        {
            if wear - usual >= t.heavy_wear_spike_delta_pct {
                self.mood
                    .apply_delta(-1.0, Some(format!("heavy tyre wear spike L{lap}")));
            }
            if !self.stint.wear_called {
                self.stint.wear_called = true;
                let text = format!(
                    "Tyre wear jumped to {wear:.1} percent last lap, from {usual:.1} a lap this \
                     stint"
                );
                self.raise(MomentKind::TyreOrBrakeDrift, s, text);
            }
        }

        let Some(hot) = hot_spot(s, lap, t) else {
            self.stint.hot_laps = 0;
            self.stint.heat_called = false;
            if self.stint.heat_warned_lap.take().is_some() {
                self.mood
                    .apply_delta(0.5, Some(format!("temperatures back under control L{lap}")));
            }
            return;
        };
        self.stint.hot_laps += 1;
        let (part, over) = (&hot.part, hot.over_c);
        let ignored =
            (self.stint.heat_warned_lap).is_some_and(|warned| lap >= warned + t.ignored_after_laps);
        if ignored && !self.stint.heat_ignored {
            self.stint.heat_ignored = true;
            self.mood
                .apply_delta(-1.0, Some(format!("{part} still hot after warning L{lap}")));
            let text = format!(
                "The pilot was told of the heat and the {part} is still {over:.0} degrees over \
                 its optimum"
            );
            self.raise(MomentKind::TyreIgnoredWarning, s, text);
        } else if self.stint.hot_laps >= t.hot_laps && !self.stint.heat_called {
            self.stint.heat_called = true;
            let text = format!(
                "The {part} has run {over:.0} degrees over its optimum for {} laps",
                self.stint.hot_laps
            );
            self.raise(MomentKind::TyreOrBrakeDrift, s, text);
        }
    }

    fn follow_invalid_laps(&mut self, s: &PulseSample, lap: i64) {
        let deleted = (self.laps.iter())
            .filter(|seen| seen.invalid && lap - seen.lap < 3)
            .count();
        if deleted < 2 {
            self.invalid_laps_called = false;
        } else if !self.invalid_laps_called {
            self.invalid_laps_called = true;
            self.mood.apply_delta(
                -1.0,
                Some(format!("{deleted} deleted laps in last 3 L{lap}")),
            );
            let text = format!("{deleted} of the last 3 laps were deleted for track limits");
            self.raise(MomentKind::TrackLimitWarning, s, text);
        }
    }

    fn follow_best(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let Some(time) = s.best_lap_s else {
            return;
        };
        let before = self.best_s;
        if before.is_some_and(|best| time >= best) {
            return;
        }
        self.best_s = Some(time);
        let lap = s.lap - 1;
        let Some(before) = before.filter(|_| lap >= 3) else {
            return;
        };
        // One nobody has heard of yet gives way to this one
        let waiting = self.waiting.len();
        (self.waiting).retain(|raised| {
            !matches!(
                raised.kind,
                MomentKind::ClassBest | MomentKind::PersonalBest
            )
        });
        let unheard = self.waiting.len() < waiting;
        let took_class_best =
            (s.class_best_lap_s).is_some_and(|others| time <= others && before > others);
        let (kind, name) = match took_class_best {
            true => (MomentKind::ClassBest, CLASS_BEST),
            false if unheard || before - time >= t.best_lap_improvement_s => {
                (MomentKind::PersonalBest, PERSONAL_BEST)
            }
            false => return,
        };
        self.mood.apply_delta(1.0, Some(format!("{name} L{lap}")));
        let soon = (self.last_best_lap).is_some_and(|last| lap - last <= t.laps_between_bests);
        if kind == MomentKind::PersonalBest && soon && !unheard {
            return;
        }
        self.last_best_lap = Some(lap);
        let text = format!(
            "{}, {:.2} s better than their best before",
            fmt_lap(Some(time)),
            before - time
        );
        self.raise(kind, s, text);
    }

    fn follow_steady(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let practice = s.session_type.as_deref() == Some("practice");
        if self.stint.steady_called || !(practice || s.is_race()) {
            return;
        }
        let run = (self.laps.iter().rev())
            .take(t.steady_laps)
            .collect::<Vec<_>>();
        let times = (run.iter())
            .filter(|lap| lap.clean)
            .filter_map(|lap| lap.time_s)
            .collect::<Vec<_>>();
        if times.len() < t.steady_laps {
            return;
        }
        let best = times.iter().copied().fold(f64::INFINITY, f64::min);
        let worst = times.iter().copied().fold(0.0, f64::max);
        let (now, then) = (run[0], run[run.len() - 1]);
        let pace = match s.is_race() {
            // Nobody ahead, not losing to the same car, or another one for a place gained
            true => match (then.ahead, now.ahead) {
                (_, None) => true,
                (Some((was, before)), Some((is, gap))) if was == is => {
                    gap <= before + t.steady_spread_s
                }
                _ => (now.place.zip(then.place)).is_some_and(|(now, then)| now < then),
            },
            false => (s.best_lap_s).is_some_and(|pb| worst - pb <= t.steady_off_best_s),
        };
        if worst - best > t.steady_spread_s || !pace {
            return;
        }
        self.stint.steady_called = true;
        let (laps, last) = (times.len(), run[0].lap);
        self.mood
            .apply_delta(0.5, Some(format!("{laps} steady laps L{last}")));
        let text = format!(
            "{laps} laps in a row within {:.2} s, the best {}",
            worst - best,
            fmt_lap(Some(best)),
        );
        self.raise(MomentKind::ConsistentStint, s, text);
    }

    fn follow_corners(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let calm = match s.session_type.as_deref() {
            Some("practice") => true,
            Some("race") => !s.battle_within(t.calm_gap_s),
            _ => false,
        };
        if let Some(corner) = s.worst_repeated_corner.as_ref()
            && calm
            && s.race_left_for_tip(t)
            && corner.loss_s >= t.corner_loss_s
            && self.stint.corners.insert(corner.turn)
        {
            let text = format!(
                "Losing {:.1} s at {} on each of the last two laps against the pilot's own \
                 usual pass",
                corner.loss_s, corner.name
            );
            self.raise(MomentKind::RepeatedCornerLoss, s, text);
        }
    }

    fn follow_gaps(&mut self, s: &PulseSample, clean_green: bool, t: &CommentaryThresholds) {
        let ahead = self.ahead.follow(s.rival_ahead.as_ref(), clean_green, t);
        if let (Some(rate), Some(rival)) = (ahead, &s.rival_ahead) {
            let text = format!(
                "Catching {} ahead in class by {rate:.1} s a lap",
                rival.name
            );
            self.raise(MomentKind::CatchingAhead, s, text);
        }
        // Single-lap sudden gap collapse to the same-class rival ahead (>= 6.0 s lost without pitting).
        const SUDDEN_GAP_DROP_S: f64 = 6.0;
        const SUDDEN_GAP_MIN_PREV_S: f64 = 7.0;
        if clean_green
            && !s.is_over()
            && let Some(rival) = &s.rival_ahead
            && !rival.in_pit_lane
            && let Some(gap) = rival.gap_s
        {
            let rival_pitted_recently = self
                .rival_pit_laps
                .get(&rival.vehicle)
                .is_some_and(|&pl| s.lap - pl <= 1);
            if ahead.is_none()
                && !rival_pitted_recently
                && let Some((prev_v, prev_stops, prev_gap)) = self.prev_ahead_clean
                && prev_v == rival.vehicle
                && prev_stops == rival.pit_stops
                && prev_gap >= SUDDEN_GAP_MIN_PREV_S
                && prev_gap - gap >= SUDDEN_GAP_DROP_S
            {
                let text = format!(
                    "{} ahead in class just lost {:.1} s",
                    rival.name,
                    prev_gap - gap
                );
                self.raise(MomentKind::CatchingAhead, s, text);
            }
            self.prev_ahead_clean = Some((rival.vehicle, rival.pit_stops, gap));
        } else {
            self.prev_ahead_clean = None;
        }
        let behind = self.behind.follow(s.rival_behind.as_ref(), clean_green, t);
        if let (Some(rate), Some(rival)) = (behind, &s.rival_behind) {
            let text = format!(
                "{} behind in class is closing by {rate:.1} s a lap",
                rival.name
            );
            self.raise(MomentKind::RivalClosing, s, text);
        }
    }

    fn follow_margin(&mut self, s: &PulseSample, t: &CommentaryThresholds) {
        let Some(margin) = s.fuel_margin_laps else {
            return;
        };
        let best = (self.stint.best_margin).map_or(margin, |best| best.max(margin));
        self.stint.best_margin = Some(best);
        if !self.stint.margin_called && best >= t.margin_safe_laps && margin <= t.margin_tight_laps
        {
            self.stint.margin_called = true;
            let text = format!(
                "Fuel to the flag has gone from {best:.1} laps in hand to {margin:.1} this stint"
            );
            self.raise(MomentKind::FuelMarginTight, s, text);
        }
    }

    /// The moments to remark on now: none while the radio should stay quiet
    fn ready(
        &mut self,
        s: &PulseSample,
        quiet: QuietState,
        t: &CommentaryThresholds,
    ) -> Option<Vec<Raised>> {
        let now = s.session_time_s;
        let qualifying = s.session_type.as_deref() == Some("qualifying");
        self.waiting.retain(|raised| {
            let keep = match raised.kind.keeps() {
                _ if qualifying => t.keep_qualifying_s,
                true => t.keep_warning_s,
                false => t.keep_s,
            };
            let finished = s.player_finished && raised.kind != MomentKind::ChequeredFlag;
            let suppressed_fuel =
                quiet.fuel_save_active && raised.kind == MomentKind::FuelMarginTight;
            now - raised.at_s <= keep && !finished && !suppressed_fuel && told(raised, s, t).is_some()
        });
        let in_cooldown = now < self.quiet_until_s;
        let first = self
            .waiting
            .iter()
            .filter(|r| !in_cooldown || r.bypasses_cooldown)
            .map(|r| r.at_s)
            .reduce(f64::min)?;
        let bypasses_batch = self
            .waiting
            .iter()
            .filter(|r| !in_cooldown || r.bypasses_cooldown)
            .any(|raised| raised.bypasses_batch);
        let supersedes = self
            .waiting
            .iter()
            .filter(|r| !in_cooldown || r.bypasses_cooldown)
            .any(|raised| raised.kind.supersedes());
        let pit_batch_wait = !bypasses_batch
            && self
                .waiting
                .iter()
                .filter(|r| !in_cooldown || r.bypasses_cooldown)
                .any(|r| r.kind == MomentKind::RivalPitted && now - r.at_s < t.batch_s);

        let opening_lap = s.is_race() && s.lap <= 1;
        let stopped = s.under_fcy || s.phase.as_deref() == Some("stopped");
        let busy = opening_lap || stopped || s.in_garage || s.in_quali_hot_lap;
        let breathing = quiet.analyst_call_active
            || quiet.turn_active
            || within(quiet.last_analyst_played_s, now, t.breathing_s)
            || within(quiet.last_qa_finished_s, now, t.breathing_s);
        let handed_over =
            (self.handed_over).is_some_and(|(_, at, _)| within(Some(at), now, t.outcome_within_s));
        let wait_batch = (now - first < t.batch_s && !bypasses_batch) || pit_batch_wait;
        if busy || breathing || (handed_over && !supersedes) || wait_batch {
            return None;
        }
        let mut raised = if in_cooldown {
            let (bypassing, deferred) = std::mem::take(&mut self.waiting)
                .into_iter()
                .partition(|r| r.bypasses_cooldown);
            self.waiting = deferred;
            bypassing
        } else {
            std::mem::take(&mut self.waiting)
        };
        // A warning goes alone: short, and nothing in it out of date while it waits for a straight.
        // The rest waits its turn.
        if raised.iter().any(|raised| raised.kind.warns(s, t)) {
            let (warns, rest): (Vec<_>, Vec<_>) =
                raised.into_iter().partition(|raised| raised.kind.warns(s, t));
            raised = warns;
            self.waiting.extend(rest);
        }
        raised.sort_by_key(|raised| raised.kind);
        raised.truncate(MAX_KINDS);
        for raised in &mut raised {
            raised.text = told(raised, s, t)?;
        }
        Some(raised)
    }
}

/// Formats one or more coalesced rival pit-lane entries cleanly for radio commentary.
fn format_pitted(cars: &[PittedCar]) -> String {
    if let [only] = cars {
        return match only.role {
            PitRole::Ahead => format!("{}, next car ahead in class, has just pitted", only.name),
            PitRole::Behind => format!("{}, next car behind in class, has just pitted", only.name),
            PitRole::ClassLeader => {
                format!("{}, the class leader, has just pitted", only.name)
            }
            PitRole::Pack {
                class_position,
                ahead,
            } => {
                let side = if ahead { "ahead" } else { "behind" };
                format!(
                    "{}, P{class_position} {side} in your pack, has just pitted",
                    only.name
                )
            }
        };
    }
    let p1: Vec<&PittedCar> = cars.iter().filter(|c| c.role.is_priority_one()).collect();
    let p2_count = cars.len() - p1.len();
    if p1.is_empty() {
        return format!("{p2_count} cars in your pack have just pitted");
    }
    let mut parts: Vec<String> = p1
        .iter()
        .map(|c| match c.role {
            PitRole::Ahead => format!("{} ahead", c.name),
            PitRole::Behind => format!("{} behind", c.name),
            PitRole::ClassLeader => format!("{}, the class leader", c.name),
            PitRole::Pack { .. } => unreachable!(),
        })
        .collect();
    if p2_count > 0 {
        let word = if p2_count == 1 { "car" } else { "cars" };
        parts.push(format!("{p2_count} {word} in your pack"));
    }
    format!("{} have just pitted", parts.join(" and "))
}

/// What ran too hot over the last lap
fn hot_spot<'a>(s: &'a PulseSample, lap: i64, t: &CommentaryThresholds) -> Option<&'a HotSpot> {
    let tyres = s.live_tyres.as_ref().filter(|tyres| tyres.lap == lap)?;
    let over =
        |part: &'a Option<HotSpot>, limit_c| part.as_ref().filter(|hot| hot.over_c >= limit_c);
    over(&tyres.hot_tyre, t.tyre_hot_c).or(over(&tyres.hot_brake, t.brake_hot_c))
}

/// The incident points, once they're near the ones that disqualify. LMU has none: its points count
/// track limit steps and their limit is a penalty, which `track_limit_points_left` warns of.
fn near_incident_limit(s: &PulseSample, t: &CommentaryThresholds) -> Option<f64> {
    if s.sim.as_deref() == Some("lmu") {
        return None;
    }
    let (points, limit) = s.incident_points.zip(s.max_incident_points)?;
    (limit > 0.0 && points >= limit * t.incident_share).then_some(points)
}

/// Whether `at` was less than `seconds` ago
fn within(at: Option<f64>, now: f64, seconds: f64) -> bool {
    at.is_some_and(|at| (0.0..seconds).contains(&(now - at)))
}

/// What to say of a moment that may have waited, with how things are now: none once it's no longer
/// true
fn told(raised: &Raised, s: &PulseSample, t: &CommentaryThresholds) -> Option<String> {
    let text = &raised.text;
    let gap = |rival: &Option<Rival>| {
        let rival = (rival.as_ref()).filter(|rival| raised.about == Some(rival.vehicle))?;
        let on_tyres = (rival.compound.as_ref())
            .map_or(String::new(), |compound| format!(", on {compound} tyres"));
        Some(format!("{text}, gap now {:.1} s{on_tyres}", rival.gap_s?))
    };
    match raised.kind {
        MomentKind::PositionChange => (s.class_position == raised.about).then(|| text.clone()),
        MomentKind::FinalLapBattle => {
            if s.is_over() || s.in_pit_lane {
                return None;
            }
            let vehicle = raised.about?;
            let (rival, side) = [
                (s.rival_ahead.as_ref(), "ahead"),
                (s.rival_behind.as_ref(), "behind"),
            ]
            .into_iter()
            .find_map(|(r, side)| r.filter(|r| r.vehicle == vehicle && !r.in_pit_lane).map(|r| (r, side)))?;
            let gap = rival.gap_s.filter(|g| g.is_finite() && *g <= 1.5)?;
            let battle_pos = s
                .class_position
                .map(|p| if side == "ahead" && p > 1 { p - 1 } else { p });
            let place = battle_pos.map_or(String::new(), |p| format!(" for P{p} in class"));
            let prefix = if s.laps_left == Some(1) {
                "Final lap"
            } else {
                "Time's up"
            };
            Some(format!("{prefix}: {} is {gap:.1} s {side}{place}", rival.name))
        }
        MomentKind::CatchingAhead => gap(&s.rival_ahead),
        MomentKind::RivalClosing => gap(&s.rival_behind),
        // Nothing to act on once the leader has taken the flag
        MomentKind::RivalPitted | MomentKind::RepeatedCornerLoss if s.is_over() => None,
        MomentKind::ClassBest | MomentKind::PersonalBest => {
            let fastest =
                (s.best_lap_s.zip(s.class_best_lap_s)).is_some_and(|(mine, others)| mine <= others);
            let name = if fastest { CLASS_BEST } else { PERSONAL_BEST };
            let place = (s.class_position.filter(|_| !s.is_race()))
                .map_or(String::new(), |place| format!(", P{place} in class"));
            Some(format!("The pilot's {name}: {text}{place}"))
        }
        MomentKind::ClosingLaps => {
            let to_go = to_go(s, t)?;
            Some(match fuel_tight(s, t) {
                // No figures: it may wait a lap to be said
                true => "Fuel is tight to the flag, in the closing laps".into(),
                false => format!("{to_go}{}", standing(s)),
            })
        }
        MomentKind::ConsistentStint if !s.is_race() => Some(text.clone()),
        MomentKind::EarlySettle | MomentKind::Halfway | MomentKind::ConsistentStint => {
            Some(format!("{text}{}", standing(s)))
        }
        _ => Some(text.clone()),
    }
}

/// What's left of the race, once that's little
fn to_go(s: &PulseSample, t: &CommentaryThresholds) -> Option<String> {
    let laps = s.laps_left.filter(|left| *left <= t.closing_laps);
    let time = (s.time_left_s).filter(|left| *left > 0.0 && *left <= t.closing_time_s);
    match (laps, time) {
        (Some(laps), _) => Some(format!("{laps} laps to go")),
        (None, Some(time)) => Some(format!("{:.0} minutes to go", (time / 60.0).ceil())),
        (None, None) => None,
    }
}

fn fuel_tight(s: &PulseSample, t: &CommentaryThresholds) -> bool {
    (s.fuel_margin_laps).is_some_and(|margin| margin <= t.margin_tight_laps)
}

/// e.g. `, P4 in class, Moreau 2.1 s ahead, Fischer 4.0 s behind`
fn standing(s: &PulseSample) -> String {
    let mut text = (s.class_position).map_or(String::new(), |p| format!(", P{p} in class"));
    for (rival, side) in [(&s.rival_ahead, "ahead"), (&s.rival_behind, "behind")] {
        if let Some(rival) = rival
            && let Some(gap) = rival.gap_s
        {
            text.push_str(&format!(", {} {gap:.1} s {side}", rival.name));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::commentary::mood::MoodLevel;

    const LAP_S: f64 = 100.0;

    /// A session driven a lap at a time
    struct Run {
        tracker: PulseTracker,
        s: PulseSample,
        quiet: QuietState,
    }

    fn rival(vehicle: i64, name: &str, gap_s: f64) -> Option<Rival> {
        Some(Rival {
            vehicle,
            name: name.into(),
            gap_s: Some(gap_s),
            ..Rival::default()
        })
    }

    impl Run {
        fn new(sim: &str, session_type: &str) -> Self {
            let mut run = Self {
                tracker: PulseTracker::new(CommentaryThresholds::default()),
                s: PulseSample {
                    epoch: 1,
                    sim: Some(sim.into()),
                    session_type: Some(session_type.into()),
                    phase: Some("green".into()),
                    session_time_s: 1000.0,
                    lap: 5,
                    laps_completed: 4,
                    stint: Some(1),
                    class_position: Some(5),
                    grid_position: Some(5),
                    ..PulseSample::default()
                },
                quiet: QuietState::default(),
            };
            assert_eq!(run.tick(), None, "what's there at the start isn't news");
            run
        }

        fn tick(&mut self) -> Option<CommentaryMoment> {
            self.tracker.tick(&self.s, self.quiet)
        }

        /// A second at a time, until a moment
        fn wait(&mut self, seconds: u32) -> Option<CommentaryMoment> {
            (0..seconds).find_map(|_| {
                self.s.session_time_s += 1.0;
                self.tick()
            })
        }

        /// The lap ends, in `time_s`, and the simulator counts it unless it's invalid
        fn end_lap(&mut self, time_s: f64, invalid: bool) -> Option<CommentaryMoment> {
            if !invalid {
                let best = self.s.best_lap_s.map_or(time_s, |best| best.min(time_s));
                self.s.best_lap_s = Some(best);
            }
            self.cross_line(time_s, invalid)
        }

        fn cross_line(&mut self, time_s: f64, invalid: bool) -> Option<CommentaryMoment> {
            self.s.session_time_s += LAP_S;
            self.s.last_lap = Some(LapPulse {
                lap: self.s.lap,
                time_s: Some(time_s),
                invalid: Some(invalid),
                green: true,
            });
            self.s.lap += 1;
            self.s.laps_completed += 1;
            self.tick()
        }

        /// The moment is heard
        fn played(&mut self, moment: &CommentaryMoment) {
            let now = self.s.session_time_s;
            self.tracker
                .on_outcome(moment.id, CommentaryOutcome::Played, now);
        }

        fn score(&self) -> f32 {
            self.tracker.mood().unwrap().score
        }
    }

    #[test]
    fn rival_closing_requires_two_green_laps_and_rearms_only_on_halving_or_reversal() {
        let mut run = Run::new("lmu", "race");
        run.s.rival_ahead = None;
        // Laps of no note of their own
        let lap = |run: &mut Run, gap: f64, time: f64| {
            run.s.rival_behind = rival(7, "Moreau", gap);
            let moment = run.end_lap(time, false).or_else(|| run.wait(3));
            if let Some(moment) = &moment {
                run.played(moment);
            }
            moment.filter(|moment| moment.kinds.contains(&MomentKind::RivalClosing))
        };
        assert_eq!(lap(&mut run, 6.0, 110.0), None);
        assert_eq!(
            lap(&mut run, 5.5, 112.0),
            None,
            "one lap of it isn't a trend"
        );
        let moment = lap(&mut run, 5.0, 114.0).expect("two laps");
        assert!(
            moment
                .summary
                .contains("Moreau behind in class is closing by 0.5 s a lap, gap now 5.0 s"),
            "{}",
            moment.summary
        );
        assert_eq!(lap(&mut run, 4.5, 116.0), None, "told already");
        assert_eq!(lap(&mut run, 3.5, 118.0), None);
        assert!(lap(&mut run, 2.4, 120.0).is_some(), "the gap halved");
        assert_eq!(lap(&mut run, 2.0, 122.0), None);
        assert!(lap(&mut run, 1.4, 124.0).is_some(), "it's a battle now");
        // Reversed, then closing again
        assert_eq!(lap(&mut run, 3.0, 126.0), None);
        assert_eq!(lap(&mut run, 2.6, 128.0), None);
        assert!(lap(&mut run, 2.2, 130.0).is_some());

        // Too slow a trend, too far away, and not green
        let mut run = Run::new("lmu", "race");
        for gap in [6.0, 5.8, 5.6, 5.4] {
            assert_eq!(lap(&mut run, gap, 110.0 + gap), None);
        }
        let mut run = Run::new("lmu", "race");
        for gap in [12.0, 11.0, 10.0, 9.0] {
            assert_eq!(lap(&mut run, gap, 110.0 + gap), None);
        }
    }

    #[test]
    fn position_change_ignores_lap_1_pit_swaps_and_holds_12s() {
        let start = || {
            let mut run = Run::new("rrre", "race");
            run.s.rival_ahead = rival(7, "Moreau", 0.4);
            run.s.rival_behind = rival(8, "Fischer", 3.0);
            assert_eq!(run.wait(2), None);
            run
        };
        let pass = |run: &mut Run| {
            run.s.class_position = Some(4);
            run.s.rival_ahead = rival(6, "Costa", 5.0);
            run.s.rival_behind = rival(7, "Moreau", 0.4);
        };
        let mut run = start();
        pass(&mut run);
        assert_eq!(run.wait(12), None, "it has to hold");
        let moment = run.wait(4).expect("a pass");
        assert_eq!(moment.kinds, [MomentKind::PositionChange]);
        assert_eq!(
            moment.summary,
            "The pilot passed Moreau on track, now P4 in class"
        );
        assert_eq!(run.score(), 1.0);

        // Given back before it held
        let mut run = start();
        pass(&mut run);
        run.wait(5);
        run.s.class_position = Some(5);
        run.s.rival_ahead = rival(7, "Moreau", 0.4);
        run.s.rival_behind = rival(8, "Fischer", 3.0);
        assert_eq!(run.wait(40), None);

        // They pitted, we pitted, or it's an estimate
        for case in 0..3 {
            let mut run = start();
            if case == 0 {
                run.s.rival_ahead.as_mut().unwrap().in_pit_lane = true;
                run.tick();
            }
            run.s.in_pit_lane = case == 1;
            run.tick();
            pass(&mut run);
            run.s.position_estimated = case == 2;
            let moment = run.wait(40);
            assert!(
                moment.is_none_or(|moment| moment.kinds == [MomentKind::RivalPitted]),
                "case {case}"
            );
            assert_eq!(run.score(), 0.0);
        }

        // The opening lap shuffles everybody
        let mut run = start();
        run.s.epoch = 2;
        run.s.lap = 1;
        run.tick();
        pass(&mut run);
        assert_eq!(run.wait(40), None);
        run.s.lap = 2;
        assert_eq!(run.wait(40), None);
    }

    #[test]
    fn rival_pitted_is_told_once_and_left_to_the_analyst_when_it_looked() {
        let mut run = Run::new("iracing", "race");
        run.s.rival_ahead = rival(7, "Moreau", 2.0);
        run.tick();
        run.s.rival_ahead.as_mut().unwrap().in_pit_lane = true;
        let moment = run.wait(4).expect("a stop");
        assert_eq!(moment.kinds, [MomentKind::RivalPitted]);
        assert!(
            moment
                .summary
                .starts_with("Moreau, next car ahead in class")
        );

        let mut run = Run::new("lmu", "race");
        run.s.rival_ahead = rival(7, "Moreau", 2.0);
        run.tick();
        run.quiet.analyst_running = true;
        run.quiet.recent_analyst_rival_stop_s = Some(run.s.session_time_s);
        run.s.rival_ahead.as_mut().unwrap().in_pit_lane = true;
        assert_eq!(run.wait(10), None);
    }

    #[test]
    fn pb_class_best_and_same_lap_batching_coalesce_within_1_5s() {
        let mut run = Run::new("lmu", "race");
        run.s.class_best_lap_s = Some(99.0);
        run.s.rival_ahead = rival(7, "Moreau", 6.0);
        assert_eq!(run.end_lap(101.0, false), None, "the first time is no best");
        run.s.rival_ahead = rival(7, "Moreau", 5.5);
        run.end_lap(102.0, false);
        assert_eq!(run.wait(5), None);
        run.s.rival_ahead = rival(7, "Moreau", 5.0);
        assert_eq!(run.end_lap(100.8, false), None, "collected first");
        let moment = run.wait(3).expect("both in one");
        assert_eq!(
            moment.kinds,
            [MomentKind::CatchingAhead, MomentKind::PersonalBest]
        );
        assert!(
            moment
                .summary
                .contains("personal best: 1:40.800, 0.20 s better"),
            "{}",
            moment.summary
        );
        assert_eq!(run.score(), 1.0);
        run.played(&moment);

        // Barely better isn't worth a word
        assert_eq!(run.end_lap(100.7, false).or_else(|| run.wait(20)), None);
        // Nor a deleted lap
        assert_eq!(run.end_lap(98.0, true).or_else(|| run.wait(20)), None);
        // The class's fastest is, by however little
        run.s.class_best_lap_s = Some(100.69);
        let moment = run.end_lap(100.65, false).or_else(|| run.wait(3));
        assert_eq!(moment.unwrap().kinds, [MomentKind::ClassBest]);
    }

    #[test]
    fn best_is_the_one_the_simulator_counts() {
        let mut run = Run::new("iracing", "practice");
        run.end_lap(101.0, false);
        // Off track on it: iRacing doesn't count it, and doesn't say why
        assert_eq!(run.cross_line(99.0, false).or_else(|| run.wait(5)), None);
        assert_eq!(run.score(), 0.0);
        // The standings may have it a little later than the lap
        assert_eq!(run.cross_line(100.5, false).or_else(|| run.wait(2)), None);
        run.s.best_lap_s = Some(100.5);
        let moment = run.wait(4).expect("a best");
        assert_eq!(moment.kinds, [MomentKind::PersonalBest]);
        assert!(moment.summary.contains("1:40.500, 0.50 s better"));
    }

    #[test]
    fn moment_kept_waiting_tells_how_things_are_by_then() {
        // Passed, and passed back before the radio was free
        let mut run = Run::new("rrre", "race");
        run.s.rival_ahead = rival(7, "Moreau", 0.4);
        run.s.rival_behind = rival(8, "Fischer", 3.0);
        run.tick();
        run.quiet.analyst_call_active = true;
        run.s.class_position = Some(4);
        run.s.rival_ahead = rival(6, "Costa", 5.0);
        run.s.rival_behind = rival(7, "Moreau", 0.4);
        assert_eq!(run.wait(14), None);
        run.s.class_position = Some(5);
        run.s.rival_ahead = rival(7, "Moreau", 0.4);
        run.s.rival_behind = rival(8, "Fischer", 3.0);
        run.quiet.analyst_call_active = false;
        assert_eq!(run.wait(5), None);

        // The car that was closing has gone, or is closer by now
        for gone in [true, false] {
            let mut run = Run::new("lmu", "race");
            run.quiet.analyst_call_active = true;
            for gap in [6.0, 5.5, 5.0] {
                run.s.rival_behind = rival(8, "Fischer", gap);
                run.end_lap(110.0 - gap, false);
            }
            run.s.rival_behind = match gone {
                true => rival(9, "Costa", 20.0),
                false => rival(8, "Fischer", 4.6),
            };
            run.quiet.analyst_call_active = false;
            let moment = run.wait(4);
            match gone {
                true => assert_eq!(moment, None),
                false => assert_eq!(
                    moment.unwrap().summary,
                    "Fischer behind in class is closing by 0.5 s a lap, gap now 4.6 s"
                ),
            }
        }

        // A best in qualifying, heard once the flying lap after it is over
        let mut run = Run::new("lmu", "qualifying");
        run.s.class_best_lap_s = Some(100.0);
        run.end_lap(101.0, false);
        run.s.in_quali_hot_lap = true;
        run.end_lap(99.0, false);
        run.s.class_best_lap_s = Some(98.9);
        run.s.class_position = Some(2);
        run.s.in_quali_hot_lap = false;
        let moment = run.wait(4).expect("still a personal best");
        assert_eq!(
            moment.summary,
            "The pilot's personal best: 1:39.000, 2.00 s better than their best before, \
             P2 in class"
        );

        // Two in a row: only the last is told
        let mut run = Run::new("lmu", "qualifying");
        run.end_lap(101.0, false);
        run.s.in_quali_hot_lap = true;
        run.end_lap(100.0, false);
        run.end_lap(99.0, false);
        run.s.in_quali_hot_lap = false;
        let moment = run.wait(4).expect("the last one");
        assert!(moment.summary.contains("1:39.000"), "{}", moment.summary);
        assert!(!moment.summary.contains("1:40.000"), "{}", moment.summary);

        // The race's landmarks, with the standings and the laps left as they are
        let mut run = Run::new("rrre", "race");
        run.s.max_laps = Some(20);
        run.s.laps_left = Some(6);
        run.s.rival_ahead = rival(7, "Moreau", 4.0);
        run.s.laps_completed = 13;
        run.tick();
        run.quiet.analyst_call_active = true;
        run.s.laps_left = Some(5);
        run.end_lap(110.0, false);
        run.s.laps_left = Some(4);
        run.s.rival_ahead = rival(7, "Moreau", 2.5);
        run.quiet.analyst_call_active = false;
        assert_eq!(
            run.wait(4).expect("the closing laps").summary,
            "4 laps to go, P5 in class, Moreau 2.5 s ahead"
        );
    }

    #[test]
    fn lap_still_to_be_judged_waits_for_its_verdict() {
        let mut run = Run::new("lmu", "practice");
        run.end_lap(101.0, false);
        run.end_lap(99.0, false);
        run.s.last_lap.as_mut().unwrap().invalid = None;
        run.s.last_lap.as_mut().unwrap().lap += 1;
        run.s.last_lap.as_mut().unwrap().time_s = Some(90.0);
        let first = run.wait(5).expect("the lap before");
        assert!(first.summary.contains("1:39.000"), "{}", first.summary);
        run.s.last_lap.as_mut().unwrap().invalid = Some(true);
        assert_eq!(run.wait(5), None);
    }

    #[test]
    fn steady_run_in_a_race_survives_a_pass_but_not_a_fade() {
        // Each lap's time, with the place and the car ahead at its end
        let steady = |laps: [(f64, i64, Option<Rival>); 4]| {
            let mut run = Run::new("lmu", "race");
            run.s.best_lap_s = Some(99.0);
            let mut kinds = Vec::new();
            for (time, place, ahead) in laps {
                run.s.class_position = Some(place);
                run.s.rival_ahead = ahead;
                let moment = run.end_lap(time, false).or_else(|| run.wait(3));
                kinds.extend(moment.into_iter().flat_map(|moment| moment.kinds));
            }
            kinds.contains(&MomentKind::ConsistentStint)
        };
        let moreau = |gap| rival(7, "Moreau", gap);
        let costa = |gap| rival(6, "Costa", gap);
        let on_pace = [100.0, 100.42, 99.94, 100.40];
        let with = |times: [f64; 4], ahead: [(i64, Option<Rival>); 4]| {
            let mut ahead = ahead.into_iter();
            steady(times.map(|time| {
                let (place, rival) = ahead.next().unwrap();
                (time, place, rival)
            }))
        };
        let behind_moreau = |gaps: [f64; 4]| gaps.map(|gap| (5, moreau(gap)));

        assert!(with(on_pace, behind_moreau([9.0; 4])));
        let passed = || {
            [
                (5, moreau(0.5)),
                (5, moreau(0.3)),
                (4, costa(9.0)),
                (4, costa(9.1)),
            ]
        };
        assert!(with(on_pace, passed()), "a place gained");
        let leading = [(2, moreau(0.5)), (2, moreau(0.3)), (1, None), (1, None)];
        assert!(with(on_pace, leading), "nobody left ahead");

        let lost = [
            (4, costa(9.0)),
            (4, costa(9.1)),
            (5, moreau(0.3)),
            (5, moreau(0.5)),
        ];
        assert!(!with(on_pace, lost), "a place lost");
        let dropped = behind_moreau([9.0, 9.3, 9.6, 9.9]);
        assert!(!with(on_pace, dropped), "losing to the car ahead");
        let fading = [100.0, 100.2, 100.4, 100.6];
        assert!(!with(fading, passed()), "fading");
        let sloppy = [100.0, 100.9, 100.1, 100.7];
        assert!(!with(sloppy, behind_moreau([9.0; 4])), "sloppy");
    }

    /// Off with `during` true of that second, the loss known a few seconds later
    fn go_off(run: &mut Run, during: impl Fn(&mut PulseSample)) -> Option<CommentaryMoment> {
        run.s.session_time_s += 1.0;
        let at_s = run.s.session_time_s;
        run.s.off_track_since_s = Some(at_s);
        let alone = run.s.clone();
        during(&mut run.s);
        assert_eq!(run.tick(), None);
        run.s = PulseSample {
            mech_damage_max: run.s.mech_damage_max,
            ..alone
        };
        assert_eq!(run.wait(6), None);
        run.s.off_track_since_s = None;
        run.s.off_track_loss = Some(OffTrackLoss {
            at_s,
            loss_s: 2.5,
            corner: "Copse".into(),
        });
        run.tick().or_else(|| run.wait(4))
    }

    #[test]
    fn rrre_off_track_with_nearby_car_or_damage_never_blames_even_without_spotter() {
        // RaceRoom reports no impacts
        let start = || {
            let mut run = Run::new("rrre", "qualifying");
            run.s.mech_damage_max = Some(0.0);
            run.s.nearest_car_track_gap_s = Some(9.0);
            run.tick();
            run
        };
        let mut run = start();
        let moment = go_off(&mut run, |_| {}).expect("alone, it's on the pilot");
        assert_eq!(moment.kinds, [MomentKind::SelfInflictedMistake]);
        assert_eq!(
            moment.summary,
            "The pilot went off on their own at Copse, losing 2.5 s"
        );
        assert_eq!(run.score(), -1.0);

        let mut run = start();
        assert_eq!(
            go_off(&mut run, |s| s.nearest_car_track_gap_s = Some(1.2)),
            None
        );
        assert_eq!(run.score(), 0.0);
        let mut run = start();
        assert_eq!(go_off(&mut run, |s| s.mech_damage_max = Some(0.2)), None);
        assert_eq!(run.score(), 0.0);
        // The other sims' signs of somebody else
        let mut run = start();
        assert_eq!(go_off(&mut run, |s| s.last_impact_ago_s = Some(0.5)), None);
        let mut run = start();
        assert_eq!(go_off(&mut run, |s| s.contact = true), None);
        let mut run = start();
        let now = run.s.session_time_s;
        run.tracker.record_spotter_traffic(now);
        assert_eq!(go_off(&mut run, |_| {}), None);
        assert_eq!(run.score(), 0.0);
    }

    #[test]
    fn iracing_skips_non_live_tyres_keeps_75pct_incidents_mood_neutral_and_drops_mood_only_on_solo_1x()
     {
        let start = |points: f64| {
            let mut run = Run::new("iracing", "race");
            run.s.epoch = 2;
            run.s.max_incident_points = Some(16.0);
            run.s.incident_points = Some(points);
            run.s.live_tyres = None;
            run.s.nearest_car_track_gap_s = Some(20.0);
            run.tick();
            run
        };
        let mut run = start(8.0);
        run.s.incident_points = Some(12.0);
        let moment = run.wait(4).expect("near the limit");
        assert_eq!(moment.kinds, [MomentKind::TrackLimitWarning]);
        assert!(moment.summary.contains("12 incident points of the 16"));
        assert!(!moment.bypasses_cooldown);
        assert_eq!(run.score(), 0.0, "four at once can be anybody's fault");
        run.played(&moment);
        assert_eq!(run.wait(100), None, "once at that count");
        run.s.incident_points = Some(14.0);
        assert!(run.wait(4).is_some(), "two more");

        // One at a time and alone is running wide
        let mut run = start(0.0);
        run.s.incident_points = Some(1.0);
        run.tick();
        assert_eq!(run.score(), 0.0, "once is nothing");
        run.s.lap += 1;
        run.s.session_time_s += 100.0;
        run.s.incident_points = Some(2.0);
        run.tick();
        assert_eq!(run.score(), -1.0);

        // With a car next to it, it may have been pushed
        let mut run = start(0.0);
        run.s.nearest_car_track_gap_s = Some(0.5);
        for points in 1..4 {
            run.s.session_time_s += 30.0;
            run.s.incident_points = Some(f64::from(points));
            run.tick();
        }
        assert_eq!(run.score(), 0.0);
    }

    #[test]
    fn lmu_track_limit_counter_never_warns_of_disqualification_but_other_sims_do() {
        // LMU's points are track limit steps / 4 and 3 points is a penalty, not a disqualification
        let mut run = Run::new("lmu", "race");
        run.s.epoch = 2;
        run.s.max_incident_points = Some(3.0);
        run.s.incident_points = Some(0.0);
        run.s.track_limit_points_left = Some(2);
        run.tick();
        run.s.incident_points = Some(2.25);
        run.s.track_limit_points_left = Some(1);
        let moment = run.wait(4).expect("the track limit warning");
        assert_eq!(moment.kinds, [MomentKind::TrackLimitWarning]);
        assert!(moment.summary.contains("track limit point left"));
        assert!(!moment.summary.contains("disqualification"));
        run.played(&moment);
        assert_eq!(run.wait(100), None, "no second warning off the same counter");

        for sim in ["iracing", "rrre"] {
            let mut run = Run::new(sim, "race");
            run.s.epoch = 2;
            run.s.max_incident_points = Some(3.0);
            run.s.incident_points = Some(0.0);
            run.tick();
            run.s.incident_points = Some(2.25);
            let moment = run.wait(4).unwrap_or_else(|| panic!("{sim} warns near the limit"));
            assert!(moment.summary.contains("disqualification"), "{sim}");
        }
    }

    #[test]
    fn tyre_overheat_nudges_once_then_escalates_mood_if_ignored_two_laps_later() {
        let tyres = |lap: i64, over_c: f64| {
            Some(LiveTyrePulse {
                lap,
                hot_tyre: Some(HotSpot {
                    part: "front left tyre".into(),
                    over_c,
                }),
                ..LiveTyrePulse::default()
            })
        };
        let lap = |run: &mut Run, over_c: f64| {
            run.s.live_tyres = tyres(run.s.lap, over_c);
            // Slower and slower: no best, no steady run
            let time = 100.0 + run.s.lap as f64;
            run.end_lap(time, false).or_else(|| run.wait(3))
        };
        for heard in [true, false] {
            let mut run = Run::new("lmu", "race");
            assert_eq!(lap(&mut run, 18.0), None, "one lap isn't a drift");
            let moment = lap(&mut run, 18.0).expect("two are");
            assert_eq!(moment.kinds, [MomentKind::TyreOrBrakeDrift]);
            assert_eq!(run.score(), 0.0, "the first word is only a word");
            let outcome = match heard {
                true => CommentaryOutcome::Played,
                false => CommentaryOutcome::Silenced,
            };
            let now = run.s.session_time_s;
            run.tracker.on_outcome(moment.id, outcome, now);

            assert_eq!(lap(&mut run, 18.0), None);
            let second = lap(&mut run, 18.0);
            let third = second.or_else(|| lap(&mut run, 18.0));
            match heard {
                true => {
                    let moment = third.expect("ignored");
                    assert_eq!(moment.kinds, [MomentKind::TyreIgnoredWarning]);
                    assert_eq!(run.score(), -1.0);
                    run.played(&moment);
                    // Back where they belong
                    lap(&mut run, 2.0);
                    assert!(run.score() > -0.6 && run.score() < 0.0, "{}", run.score());
                }
                // Nobody told them
                false => {
                    assert_eq!(third, None);
                    assert_eq!(run.score(), 0.0);
                }
            }
        }
    }

    #[test]
    fn global_cooldown_applies_only_after_played_while_chequered_and_last_track_limit_bypass() {
        let pack = |vehicle: i64, name: &str, pos: i64| NearbyRival {
            rival: Rival {
                vehicle,
                name: name.into(),
                gap_s: Some(4.0),
                ..Rival::default()
            },
            class_position: pos,
            ahead: pos < 5,
        };
        let start = || {
            let mut run = Run::new("lmu", "race");
            run.s.track_limit_points_left = Some(3);
            run.s.nearby_class_rivals = vec![pack(7, "Moreau", 3), pack(8, "Fischer", 7)];
            run.tick();
            run.s.nearby_class_rivals[0].rival.in_pit_lane = true;
            let moment = run.wait(3).unwrap();
            (run, moment)
        };
        let next = |run: &mut Run| {
            run.s.nearby_class_rivals[1].rival.in_pit_lane = true;
        };

        let (mut run, moment) = start();
        run.played(&moment);
        next(&mut run);
        assert_eq!(run.wait(60), None, "a minute is too soon for Priority 2 pack call");

        let (mut run, moment) = start();
        let now = run.s.session_time_s;
        run.tracker
            .on_outcome(moment.id, CommentaryOutcome::Silenced, now);
        next(&mut run);
        assert_eq!(run.wait(15), None);
        assert!(run.wait(10).is_some(), "nothing was said");

        let (mut run, moment) = start();
        next(&mut run);
        assert_eq!(run.wait(25), None, "one at a time");
        run.played(&moment);
        run.s.track_limit_points_left = Some(1);
        let warning = run.wait(2).expect("no waiting with this");
        assert!(warning.bypasses_cooldown && warning.priority_supersede);
        assert!(warning.kinds.contains(&MomentKind::TrackLimitWarning));
        assert_eq!(run.score(), -1.0);
        run.played(&warning);
        run.s.player_finished = true;
        let flag = run.wait(2).expect("nor with the flag");
        assert_eq!(flag.kinds, [MomentKind::ChequeredFlag]);
        assert!(flag.bypasses_cooldown && flag.allow_after_finish && flag.priority_supersede);
    }

    #[test]
    fn class_leader_pit_called_from_p3_within_60s_and_suppressed_when_far_or_lapped() {
        // P3 on lead lap, P1 Rabin 20 s ahead -> called
        let mut run = Run::new("lmu", "race");
        run.s.class_position = Some(3);
        run.s.on_lead_lap = Some(true);
        run.s.class_leader = rival(10, "Rabin", 20.0);
        run.tick();
        run.s.class_leader.as_mut().unwrap().in_pit_lane = true;
        let moment = run.wait(3).expect("P1 within 60 s on lead lap must be called");
        assert_eq!(moment.kinds, [MomentKind::RivalPitted]);
        assert!(moment.bypasses_cooldown);
        assert!(
            moment.summary.contains("Rabin, the class leader, has just pitted"),
            "{}",
            moment.summary
        );

        // P1 > 60 s ahead -> suppressed
        let mut far = Run::new("lmu", "race");
        far.s.class_position = Some(3);
        far.s.on_lead_lap = Some(true);
        far.s.class_leader = rival(10, "Rabin", 75.0);
        far.tick();
        far.s.class_leader.as_mut().unwrap().in_pit_lane = true;
        assert_eq!(far.wait(5), None, "P1 > 60 s ahead must be suppressed");

        // Lapped player -> suppressed even if gap < 60 s
        let mut lapped = Run::new("lmu", "race");
        lapped.s.class_position = Some(3);
        lapped.s.on_lead_lap = Some(false);
        lapped.s.class_leader = rival(10, "Rabin", 20.0);
        lapped.tick();
        lapped.s.class_leader.as_mut().unwrap().in_pit_lane = true;
        assert_eq!(lapped.wait(5), None, "lapped player must not get P1 pit call");
    }

    #[test]
    fn pack_rival_within_10s_called_and_outside_10s_ignored_without_position_shuffle_loss() {
        let mut run = Run::new("lmu", "race");
        run.s.class_position = Some(5);
        run.s.nearby_class_rivals = vec![
            NearbyRival {
                rival: Rival {
                    vehicle: 20,
                    name: "Moreau".into(),
                    gap_s: Some(6.0),
                    ..Rival::default()
                },
                class_position: 3,
                ahead: true,
            },
            NearbyRival {
                rival: Rival {
                    vehicle: 21,
                    name: "Distant".into(),
                    gap_s: Some(13.0),
                    ..Rival::default()
                },
                class_position: 7,
                ahead: false,
            },
        ];
        run.tick();
        // Position shuffles at pit entry (Moreau drops from P3 to P7 while entering pit lane)
        run.s.nearby_class_rivals[0].class_position = 7;
        run.s.nearby_class_rivals[0].ahead = false;
        run.s.nearby_class_rivals[0].rival.in_pit_lane = true;
        run.s.nearby_class_rivals[1].rival.in_pit_lane = true;
        let moment = run.wait(3).expect("pack rival within 10 s must be called");
        assert_eq!(moment.kinds, [MomentKind::RivalPitted]);
        assert!(!moment.bypasses_cooldown, "pack-only call is Priority 2");
        assert!(moment.summary.contains("Moreau"), "{}", moment.summary);
        assert!(!moment.summary.contains("Distant"), "{}", moment.summary);
    }

    #[test]
    fn priority1_rival_pitted_bypasses_global_cooldown_but_waits_batch_s_to_coalesce() {
        let mut run = Run::new("lmu", "race");
        run.s.class_position = Some(4);
        run.s.on_lead_lap = Some(true);
        run.s.class_leader = rival(10, "Rabin", 18.0);
        run.s.nearby_class_rivals = vec![
            NearbyRival {
                rival: Rival {
                    vehicle: 20,
                    name: "PackA".into(),
                    gap_s: Some(5.0),
                    ..Rival::default()
                },
                class_position: 2,
                ahead: true,
            },
            NearbyRival {
                rival: Rival {
                    vehicle: 21,
                    name: "PackB".into(),
                    gap_s: Some(6.0),
                    ..Rival::default()
                },
                class_position: 6,
                ahead: false,
            },
        ];
        run.tick();

        // PackA pits -> fires Priority 2 -> Played sets 90 s quiet_until_s
        run.s.nearby_class_rivals[0].rival.in_pit_lane = true;
        let m1 = run.wait(3).expect("PackA fires");
        run.played(&m1);

        // 5 s later (well inside 90 s cooldown), P1 Rabin pits: must NOT fire immediately at t+0.5 s
        // because Priority 1 still waits batch_s = 1.5 s to coalesce simultaneous pitters!
        run.s.session_time_s += 5.0;
        run.s.class_leader.as_mut().unwrap().in_pit_lane = true;
        assert_eq!(run.tick(), None, "Priority 1 RivalPitted must wait batch_s");

        // 0.5 s later, PackB also pits -> coalesces into the same pending RivalPitted moment
        run.s.session_time_s += 0.5;
        run.s.nearby_class_rivals[1].rival.in_pit_lane = true;
        assert_eq!(run.tick(), None, "still within 1.5 s batch_s");

        // After batch_s (1.5 s from Rabin's entry), fires despite 90 s quiet_until_s
        run.s.session_time_s += 1.2;
        let m2 = run
            .tick()
            .expect("Priority 1 must bypass 90 s global cooldown once batch_s elapses");
        assert!(m2.bypasses_cooldown);
        assert!(
            m2.summary
                .contains("Rabin, the class leader and 1 car in your pack have just pitted"),
            "got: {}",
            m2.summary
        );
    }

    #[test]
    fn analyst_hush_blocks_only_when_analyst_call_parked_playing_or_recent_45s() {
        let start = || {
            let mut run = Run::new("lmu", "race");
            run.quiet.analyst_running = true;
            run.s.rival_ahead = rival(7, "Moreau", 30.0);
            run.tick();
            run.s.rival_ahead.as_mut().unwrap().in_pit_lane = true;
            run
        };
        assert!(start().wait(4).is_some(), "it only being there is fine");

        let mut run = start();
        run.quiet.analyst_call_active = true;
        assert_eq!(run.wait(10), None);
        run.quiet.analyst_call_active = false;
        assert!(run.wait(1).is_some());

        for analyst in [true, false] {
            let mut run = start();
            let ago = Some(run.s.session_time_s - 30.0);
            match analyst {
                true => run.quiet.last_analyst_played_s = ago,
                false => run.quiet.last_qa_finished_s = ago,
            }
            assert_eq!(run.wait(14), None);
            assert!(run.wait(3).is_some());
        }
    }

    #[test]
    fn closing_laps_with_the_fuel_tight_are_a_warning_said_alone() {
        for (margin, passed) in [(0.05, false), (0.05, true), (2.0, false), (2.0, true)] {
            let mut run = Run::new("lmu", "race");
            run.quiet.analyst_running = true;
            run.s.total_session_s = Some(3600.0);
            run.s.time_left_s = Some(700.0);
            run.s.rival_ahead = rival(7, "Moreau", 0.4);
            run.s.rival_behind = rival(8, "Fischer", 3.0);
            run.tick();
            run.s.fuel_margin_laps = Some(margin);
            if passed {
                run.s.class_position = Some(4);
                run.s.rival_ahead = rival(6, "Costa", 5.0);
                run.s.rival_behind = rival(7, "Moreau", 0.4);
                assert_eq!(run.wait(11), None);
            }
            run.s.time_left_s = Some(590.0);
            let moment = run.wait(4).expect("ten minutes to go");
            let tight = margin < 1.0;
            assert_eq!(moment.warning, tight);
            if tight {
                assert_eq!(moment.kinds, [MomentKind::ClosingLaps]);
                assert_eq!(moment.summary, "Fuel is tight to the flag, in the closing laps");
                // A pass lost again before it's said doesn't take the warning with it
                assert_eq!(moment.place, None);
                // Nor is the pass lost: it waits its turn
                let waiting = &run.tracker.session.as_ref().unwrap().waiting;
                let waiting = waiting.iter().map(|raised| raised.kind).collect::<Vec<_>>();
                let pass: &[MomentKind] = if passed { &[MomentKind::PositionChange] } else { &[] };
                assert_eq!(waiting, pass);
            } else {
                assert!(moment.summary.contains("10 minutes to go, P"), "{}", moment.summary);
                assert_eq!(moment.kinds.contains(&MomentKind::PositionChange), passed);
                assert_eq!(moment.place, passed.then_some(4));
            }
        }
    }

    #[test]
    fn repeated_corner_loss_is_for_calm_laps_once_a_corner() {
        let start = |session: &str| {
            let mut run = Run::new("lmu", session);
            run.s.worst_repeated_corner = Some(CornerLoss {
                turn: 3,
                name: "Tertre Rouge".into(),
                loss_s: 0.4,
            });
            run
        };
        let mut run = start("practice");
        let moment = run.end_lap(101.0, false).or_else(|| run.wait(3)).unwrap();
        assert_eq!(moment.kinds, [MomentKind::RepeatedCornerLoss]);
        assert!(moment.summary.starts_with("Losing 0.4 s at Tertre Rouge"));
        run.played(&moment);
        assert_eq!(run.end_lap(103.0, false).or_else(|| run.wait(3)), None);

        let mut run = start("race");
        run.s.rival_behind = rival(7, "Moreau", 1.0);
        assert_eq!(run.end_lap(101.0, false).or_else(|| run.wait(3)), None);
        assert_eq!(start("qualifying").end_lap(101.0, false), None);
    }

    #[test]
    fn wear_spike_ignores_laps_with_a_stop_in_them_such_as_a_puncture_and_pit() {
        let start = || {
            let mut run = Run::new("lmu", "race");
            // The tyre lost 96.7 % over the lap, against 0.3 % a lap before
            let lap = run.s.lap;
            run.s.live_tyres = Some(LiveTyrePulse {
                lap,
                wear_pct: Some(96.7),
                stint_wear_pct: Some(0.3),
                ..LiveTyrePulse::default()
            });
            run
        };
        // The puncture lap ends in the pit lane: not a green lap, the car on new tyres
        let mut run = start();
        run.s.session_time_s += LAP_S;
        run.s.last_lap = Some(LapPulse {
            lap: run.s.lap,
            time_s: Some(180.0),
            invalid: Some(false),
            green: false,
        });
        run.s.in_pit_lane = true;
        run.s.lap += 1;
        run.s.laps_completed += 1;
        assert_eq!(run.tick().or_else(|| run.wait(5)), None);
        // Even on the next lap, still in the pit lane
        run.s.last_lap.as_mut().unwrap().green = true;
        run.s.last_lap.as_mut().unwrap().lap += 1;
        run.s.live_tyres.as_mut().unwrap().lap += 1;
        run.s.lap += 1;
        run.s.laps_completed += 1;
        assert_eq!(run.tick().or_else(|| run.wait(5)), None);

        // Even on a green lap on track, losing half a tyre in one lap is a puncture or change
        let mut run = start();
        assert_eq!(run.end_lap(100.0, false).or_else(|| run.wait(3)), None);
        assert!(!run.tracker.session.as_ref().unwrap().stint.wear_called);

        // Whereas a plausible green-lap wear spike on track still says it
        let mut run = Run::new("lmu", "race");
        wear(&mut run, 4.5, 0.3);
        let moment = run.end_lap(100.0, false).or_else(|| run.wait(3)).unwrap();
        assert_eq!(moment.kinds, [MomentKind::TyreOrBrakeDrift]);
        assert!(moment.summary.starts_with("Tyre wear jumped to 4.5 percent"));
    }

    fn wear(run: &mut Run, wear_pct: f64, stint_wear_pct: f64) {
        run.s.live_tyres = Some(LiveTyrePulse {
            lap: run.s.lap,
            wear_pct: Some(wear_pct),
            stint_wear_pct: Some(stint_wear_pct),
            ..LiveTyrePulse::default()
        });
    }

    #[test]
    fn heavy_solo_wear_spike_annoys_the_engineer_but_a_lap_with_contact_does_not() {
        // 4.2 % against 1.4 % a lap, on its own
        let mut run = Run::new("lmu", "race");
        wear(&mut run, 4.2, 1.4);
        let moment = run.end_lap(100.0, false).or_else(|| run.wait(3)).unwrap();
        assert_eq!(moment.kinds, [MomentKind::TyreOrBrakeDrift]);
        assert_eq!(run.score(), -1.0);
        let reasons = run.tracker.mood().unwrap().reasons;
        assert_eq!(reasons, ["heavy tyre wear spike L5"]);

        // The same jump on a lap with an impact in it, noticed mid-lap, is nobody's blame
        let mut run = Run::new("lmu", "race");
        run.s.contact = true;
        run.wait(10);
        run.s.contact = false;
        wear(&mut run, 4.2, 1.4);
        run.end_lap(100.0, false);
        assert_eq!(run.score(), 0.0);

        // And so is one with damage taken
        let mut run = Run::new("lmu", "race");
        run.s.mech_damage_max = Some(0.0);
        run.tick();
        run.s.mech_damage_max = Some(0.2);
        run.wait(10);
        wear(&mut run, 4.2, 1.4);
        run.end_lap(100.0, false);
        assert_eq!(run.score(), 0.0);

        // A final-corner impact still within `blame_clear_s` across start/finish keeps blaming nobody
        let mut run = Run::new("lmu", "race");
        run.s.last_impact_ago_s = Some(0.5);
        run.tick();
        run.s.last_impact_ago_s = Some(2.5);
        wear(&mut run, 4.2, 1.4);
        run.end_lap(100.0, false);
        assert_eq!(run.score(), 0.0);

        // An impact on the next lap's first second doesn't spare this one's lockup
        let mut run = Run::new("lmu", "race");
        wear(&mut run, 4.2, 1.4);
        run.s.contact = true;
        run.end_lap(100.0, false);
        assert_eq!(run.score(), -1.0);

        // A jump that is big in ratio but small in points is not heavy
        let mut run = Run::new("lmu", "race");
        wear(&mut run, 2.2, 1.0);
        run.end_lap(100.0, false);
        assert_eq!(run.score(), 0.0);
    }

    #[test]
    fn lmu_repeated_solo_track_limit_cuts_reach_annoyed_but_one_cut_or_traffic_do_not() {
        let start = || {
            let mut run = Run::new("lmu", "race");
            run.s.epoch = 2;
            run.s.max_incident_points = Some(3.0);
            run.s.incident_points = Some(0.0);
            run.s.track_limit_points_left = Some(3);
            run.s.nearest_car_track_gap_s = Some(20.0);
            run.tick();
            run
        };
        // A cut is another step of the counter, a quarter point, and the lap goes on
        let cut = |run: &mut Run, points: f64| {
            run.s.session_time_s += 30.0;
            run.s.incident_points = Some(points);
            run.tick();
        };
        let lap = |run: &mut Run| {
            let time = 100.0 + run.s.lap as f64;
            run.end_lap(time, false);
        };

        let mut run = start();
        cut(&mut run, 0.25);
        assert_eq!(run.score(), 0.0, "one cut is nothing");
        lap(&mut run);
        cut(&mut run, 0.5);
        assert_eq!(run.score(), -1.0, "a second within 3 laps");
        assert_eq!(
            run.tracker.mood().unwrap().reasons,
            ["repeated track limit cuts L6"]
        );
        lap(&mut run);
        cut(&mut run, 0.75);
        assert_eq!(run.tracker.mood().unwrap().level, MoodLevel::Annoyed);

        // Spread over many laps, they're only a few cuts
        let mut run = start();
        cut(&mut run, 0.25);
        for _ in 0..4 {
            lap(&mut run);
        }
        cut(&mut run, 0.5);
        assert_eq!(run.score(), 0.0);

        // The cut that brings the warning is the warning's, not a double-counted repeat even after a prior cut
        let mut run = start();
        run.s.track_limit_points_left = Some(2);
        cut(&mut run, 1.75);
        assert_eq!(run.score(), 0.0);
        run.s.track_limit_points_left = Some(1);
        cut(&mut run, 2.25);
        assert_eq!(run.score(), -1.0);
        // Another with one point left, however many clean laps later, is ignoring it
        for _ in 0..6 {
            lap(&mut run);
        }
        assert_eq!(run.score(), 0.0);
        cut(&mut run, 2.5);
        assert_eq!(run.tracker.mood().unwrap().level, MoodLevel::Annoyed);
        assert_eq!(
            run.tracker.mood().unwrap().reasons[0],
            "another track limit cut with one point left L11"
        );

        // Traffic about may have pushed them wide, and so may an impact
        for blamed_elsewhere in [
            (|s: &mut PulseSample| s.nearest_car_track_gap_s = Some(0.5)) as fn(&mut PulseSample),
            |s| s.contact = true,
            |s| s.last_impact_ago_s = Some(1.0),
        ] {
            let mut run = start();
            blamed_elsewhere(&mut run.s);
            for points in [0.25, 0.5, 0.75] {
                cut(&mut run, points);
                lap(&mut run);
            }
            assert_eq!(run.score(), 0.0);
        }
    }

    #[test]
    fn milestones_fire_once_each_and_chequered_flag_sets_allow_after_finish() {
        let mut run = Run::new("rrre", "race");
        run.s.epoch = 2;
        (run.s.lap, run.s.laps_completed) = (1, 0);
        run.s.max_laps = Some(20);
        run.s.laps_left = Some(20);
        run.s.grid_position = Some(9);
        run.s.rival_ahead = rival(7, "Moreau", 4.0);
        run.tick();
        let mut heard = Vec::new();
        for lap in 1..=20 {
            run.s.laps_left = Some(20 - lap);
            // The same gap, slower laps: only the race's own landmarks
            if let Some(moment) = (run.end_lap(100.0 + lap as f64, false)).or_else(|| run.wait(3)) {
                run.played(&moment);
                assert!(!moment.allow_after_finish);
                heard.push((lap, moment));
            }
        }
        let kinds = (heard.iter())
            .map(|(lap, moment)| (*lap, moment.kinds.as_slice()))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                (2, &[MomentKind::EarlySettle][..]),
                (10, &[MomentKind::Halfway][..]),
                (15, &[MomentKind::ClosingLaps][..]),
            ]
        );
        assert_eq!(
            heard[0].1.summary,
            "Two laps in, the race is settling, from P9 on the grid, P5 in class, \
             Moreau 4.0 s ahead"
        );
        run.s.player_finished = true;
        let moment = run.tick().expect("the flag");
        assert!(moment.allow_after_finish);
        assert_eq!(
            moment.summary,
            "Chequered flag: the pilot has finished the race, P5 in class, from P9 on the grid"
        );
        run.played(&moment);
        assert_eq!(run.wait(200), None);
    }

    #[test]
    fn fuel_margin_tight_suppressed_while_fuel_save_tracker_active() {
        let mut run = Run::new("lmu", "race");
        run.s.fuel_margin_laps = Some(0.8);
        let _ = run.end_lap(100.0, false);

        // While FuelSaveTracker owns fuel radio, dropping margin below tight threshold must NOT
        // raise MomentKind::FuelMarginTight.
        run.quiet.fuel_save_active = true;
        run.s.fuel_margin_laps = Some(0.05);
        assert_eq!(run.end_lap(101.0, false), None);
        assert_eq!(
            run.wait(5),
            None,
            "FuelMarginTight must stay suppressed while fuel_save_active is true"
        );

        // Once FuelSaveTracker is no longer active, tight margin resumes normally.
        run.quiet.fuel_save_active = false;
        let moment = run
            .end_lap(101.5, false)
            .or_else(|| run.wait(5))
            .expect("FuelMarginTight must fire once fuel_save_active becomes false");
        assert!(
            moment.kinds.contains(&MomentKind::FuelMarginTight),
            "expected FuelMarginTight, got {:?}",
            moment.kinds
        );
    }

    #[test]
    fn rival_closing_ignores_contact_and_off_track_laps() {
        // Case A: Contact lap cutting gap behind from 11.4 s -> 0.9 s must clear Trend.gaps and
        // NOT emit a bogus 6.7 s/lap RivalClosing rate.
        let mut run = Run::new("lmu", "race");
        run.s.rival_behind = rival(8, "Radnic", 12.0);
        assert_eq!(run.end_lap(100.0, false).or_else(|| run.wait(3)), None);

        run.s.rival_behind = rival(8, "Radnic", 11.4);
        assert_eq!(run.end_lap(100.5, false).or_else(|| run.wait(3)), None);

        // Contact happens during this lap, losing ~13 s so gap drops to 0.9 s.
        run.s.contact = true;
        run.tick();
        run.s.contact = false;
        run.s.rival_behind = rival(8, "Radnic", 0.9);
        let ev = run.end_lap(113.5, false).or_else(|| run.wait(3));
        assert!(
            !ev.as_ref()
                .is_some_and(|m| m.kinds.contains(&MomentKind::RivalClosing)),
            "contact lap must not produce inflated RivalClosing rate: {ev:?}"
        );

        // Case B: Off-track lap must also clear Trend.gaps.
        let mut run2 = Run::new("lmu", "race");
        run2.s.rival_behind = rival(8, "Radnic", 7.0);
        assert_eq!(run2.end_lap(100.0, false).or_else(|| run2.wait(3)), None);
        run2.s.rival_behind = rival(8, "Radnic", 6.5);
        assert_eq!(run2.end_lap(100.5, false).or_else(|| run2.wait(3)), None);
        run2.s.off_track_since_s = Some(run2.s.session_time_s + 20.0);
        run2.tick();
        run2.s.off_track_since_s = None;
        run2.s.rival_behind = rival(8, "Radnic", 2.0);
        let ev2 = run2.end_lap(105.0, false).or_else(|| run2.wait(3));
        assert!(
            !ev2.as_ref()
                .is_some_and(|m| m.kinds.contains(&MomentKind::RivalClosing)),
            "off-track lap must not produce inflated RivalClosing rate: {ev2:?}"
        );
    }

    #[test]
    fn closing_laps_fires_without_close_battle_or_tight_fuel() {
        let mut run = Run::new("lmu", "race");
        run.s.total_session_s = Some(5400.0);
        run.s.time_left_s = Some(700.0);
        run.s.class_position = Some(2);
        run.s.rival_ahead = rival(7, "Rabin", 19.0);
        run.s.rival_behind = rival(8, "Radnic", 11.0);
        run.s.fuel_margin_laps = Some(1.5);
        run.tick();

        run.s.time_left_s = Some(590.0);
        let moment = run
            .wait(4)
            .expect("ClosingLaps must fire at 10 minutes to go even without a <=5s battle");
        assert!(
            moment.kinds.contains(&MomentKind::ClosingLaps),
            "expected ClosingLaps, got {:?}",
            moment.kinds
        );
    }

    #[test]
    fn final_lap_close_battle_fires_once_within_1_5s() {
        let mut run = Run::new("lmu", "race");
        run.s.max_laps = Some(20);
        run.s.laps_completed = 15;
        run.s.lap = 16;
        run.s.laps_left = Some(5);
        run.s.class_position = Some(2);
        run.s.rival_behind = rival(8, "Radnic", 2.5);
        let m_close = run.wait(4).expect("ClosingLaps at 5 to go");
        assert!(m_close.kinds.contains(&MomentKind::ClosingLaps));
        run.played(&m_close);

        // Entering final lap with Radnic 0.6 s behind (even inside normal cooldown) -> FinalLapBattle!
        run.s.lap = 20;
        run.s.laps_completed = 19;
        run.s.laps_left = Some(1);
        run.s.rival_behind = rival(8, "Radnic", 0.6);
        let m_final = run
            .wait(4)
            .expect("final lap close battle (0.6 s) must fire");
        assert!(
            m_final.kinds.contains(&MomentKind::FinalLapBattle),
            "expected FinalLapBattle, got {:?}",
            m_final.kinds
        );
        assert!(m_final.summary.contains("Radnic"), "{}", m_final.summary);
        run.played(&m_final);

        // Fires only once.
        assert_eq!(run.wait(10), None);
    }

    #[test]
    fn sudden_rival_ahead_gap_collapse_fires_on_single_green_lap() {
        let mut run = Run::new("lmu", "race");
        run.s.rival_ahead = rival(9, "Radnic", 15.4);
        assert_eq!(run.end_lap(100.0, false).or_else(|| run.wait(3)), None);

        // Single clean green lap: Radnic loses 12.9 s (15.4 -> 2.5) without pitting.
        run.s.rival_ahead = rival(9, "Radnic", 2.5);
        let moment = run
            .end_lap(100.2, false)
            .or_else(|| run.wait(3))
            .expect("1-lap rival ahead gap collapse >= 6.0 s must fire");
        assert!(
            moment.kinds.contains(&MomentKind::CatchingAhead),
            "expected CatchingAhead, got {:?}",
            moment.kinds
        );
        assert!(
            moment.summary.contains("Radnic") && moment.summary.contains("2.5"),
            "{}",
            moment.summary
        );
        run.played(&moment);

        // Must NOT fire when the rival pitted!
        let mut run_pit = Run::new("lmu", "race");
        run_pit.s.rival_ahead = rival(9, "Radnic", 15.4);
        let _ = run_pit.end_lap(100.0, false);
        run_pit.s.rival_ahead = Some(Rival {
            vehicle: 9,
            name: "Radnic".into(),
            gap_s: Some(2.5),
            in_pit_lane: false,
            pit_stops: 1,
            compound: None,
        });
        assert_eq!(
            run_pit.end_lap(100.2, false).or_else(|| run_pit.wait(3)),
            None,
            "rival pit stop must not trigger sudden gap-collapse remark"
        );

        // Must NOT fire on cooldown laps after race is over!
        let mut run_over = Run::new("lmu", "race");
        run_over.s.rival_ahead = rival(9, "Radnic", 15.4);
        let _ = run_over.end_lap(100.0, false);
        run_over.s.phase = Some("over".into());
        run_over.s.rival_ahead = rival(9, "Radnic", 2.5);
        assert_eq!(
            run_over.end_lap(100.2, false).or_else(|| run_over.wait(3)),
            None,
            "cooldown lap after s.is_over() must not fire sudden gap-collapse remark"
        );
    }

    #[test]
    fn final_lap_battle_waits_for_clock_expiry_skips_pit_rivals_and_refreshes_held_text() {
        // 1. Timed race: must NOT fire early at 80 s left (even after a slow 150 s pit/FCY lap),
        //    must ignore rivals in pit lane, and MUST fire once time_left_s hits 0.0 on track.
        let mut run = Run::new("lmu", "race");
        run.s.max_laps = None;
        run.s.laps_left = None;
        run.s.total_session_s = Some(5400.0);
        run.s.session_time_s = 5320.0;
        run.s.time_left_s = Some(80.0);
        run.s.lap = 55;
        run.s.laps_completed = 54;
        run.s.rival_behind = rival(8, "Radnic", 0.7);
        // Simulate a slow prior lap (150 s) so naive est_lap_s would be inflated.
        let _ = run.end_lap(150.0, false);
        // At 80 s left, not yet on final lap -> must NOT emit FinalLapBattle!
        if let Some(m) = run.wait(4) {
            assert!(
                !m.kinds.contains(&MomentKind::FinalLapBattle),
                "timed race must not fire FinalLapBattle early at 80s left: {m:?}"
            );
            run.played(&m);
        }

        // Clock expires (0.0 s left): rival is in pit lane -> must NOT fire!
        run.s.time_left_s = Some(0.0);
        run.s.rival_behind = Some(Rival {
            vehicle: 8,
            name: "Radnic".into(),
            gap_s: Some(0.7),
            in_pit_lane: true,
            pit_stops: 1,
            compound: None,
        });
        if let Some(m) = run.wait(4) {
            assert!(
                !m.kinds.contains(&MomentKind::FinalLapBattle),
                "rival in pit lane must not trigger FinalLapBattle: {m:?}"
            );
            run.played(&m);
        }

        // Rival is on track within 1.5 s at time_left_s == 0.0 -> MUST fire FinalLapBattle,
        // phrased as "Time's up:" (never falsely claiming "Final lap:" when leader progress is unknown).
        run.s.rival_behind = rival(8, "Radnic", 0.6);
        let m_final = run
            .wait(4)
            .expect("FinalLapBattle must fire after timed-race clock hits 0.0");
        assert!(
            m_final.kinds.contains(&MomentKind::FinalLapBattle),
            "{m_final:?}"
        );
        assert!(
            m_final.summary.starts_with("Time's up:"),
            "timed-race expiry battle must say 'Time's up:', not 'Final lap:', got: {}",
            m_final.summary
        );
        run.played(&m_final);

        // 2. Held FinalLapBattle waiting while radio is busy must refresh/drop if race ends or
        //    positions change before speaking.
        let mut run_held = Run::new("lmu", "race");
        run_held.s.max_laps = Some(20);
        run_held.s.lap = 19;
        run_held.s.laps_completed = 18;
        run_held.s.laps_left = Some(2);
        run_held.s.class_position = Some(3);
        let _ = run_held.tick();
        run_held.s.lap = 20;
        run_held.s.laps_completed = 19;
        run_held.s.laps_left = Some(1);
        run_held.s.rival_ahead = rival(8, "Radnic", 0.5);
        // Raise while busy (turn_active = true) so it queues in waiting.
        run_held.s.session_time_s += 1.0;
        run_held.quiet.turn_active = true;
        assert!(run_held.tick().is_none());
        run_held.quiet.turn_active = false;
        // Before radio clears, player passes Radnic cleanly (now > 2.0 s behind, P2)!
        run_held.s.class_position = Some(2);
        run_held.s.rival_ahead = None;
        run_held.s.rival_behind = rival(8, "Radnic", 2.5);
        let maybe_after = run_held.wait(4);
        assert!(
            !maybe_after
                .as_ref()
                .is_some_and(|m| m.kinds.contains(&MomentKind::FinalLapBattle)),
            "held FinalLapBattle must drop when rival is no longer within 1.5s: {maybe_after:?}"
        );
    }

    #[test]
    fn final_lap_battle_latches_across_mid_lap_closing_telemetry_order_and_uses_p_minus_1_ahead() {
        // Case 1: Telemetry `lap` increments one tick BEFORE standings updates `laps_left` &
        // `laps_completed`, and rival closes from 1.9 s to 0.8 s several ticks later mid-lap!
        let mut run = Run::new("lmu", "race");
        run.s.max_laps = Some(20);
        run.s.lap = 19;
        run.s.laps_completed = 18;
        run.s.laps_left = Some(2);
        run.s.class_position = Some(4);
        run.s.rival_ahead = rival(7, "Moreau", 1.9);
        if let Some(m) = run.wait(4) {
            run.played(&m); // consume ClosingLaps
        }
        // Tick A: telemetry bumps `lap` 19 -> 20 first, standings still shows laps_left=2, laps_completed=18.
        run.s.lap = 20;
        let _ = run.wait(1);
        // Tick B: standings catches up: laps_left=1, laps_completed=19. Rival is still 1.9 s (> 1.5 s).
        run.s.laps_completed = 19;
        run.s.laps_left = Some(1);
        assert_eq!(run.wait(2), None, "rival still > 1.5 s away");
        // Tick C: several seconds later on the SAME final lap, rival closes to 0.5 s ahead!
        run.s.rival_ahead = rival(7, "Moreau", 0.5);
        let m = run
            .wait(3)
            .expect("FinalLapBattle must remain latched mid-lap when rival closes <= 1.5 s");
        assert!(m.kinds.contains(&MomentKind::FinalLapBattle), "{m:?}");
        // Fighting Moreau ahead while in P4 is a battle for P3, NOT P4, and lap races say "Final lap:".
        assert!(
            m.summary.starts_with("Final lap:") && m.summary.contains("for P3 in class"),
            "chasing rival ahead from P4 on final lap must say 'Final lap: ... for P3 in class', got: {}",
            m.summary
        );
    }

    #[test]
    fn final_lap_battle_fires_on_clock_expiry_in_combined_lap_cap_and_timed_race() {
        // Race with both max_laps (40) and a 60-minute time limit where the clock runs out with 6
        // laps still left on the cap -> must fire FinalLapBattle with "Time's up:" prefix!
        let mut run = Run::new("lmu", "race");
        run.s.max_laps = Some(40);
        run.s.lap = 35;
        run.s.laps_completed = 34;
        run.s.laps_left = Some(6);
        run.s.total_session_s = Some(3600.0);
        run.s.session_time_s = 3590.0;
        run.s.time_left_s = Some(10.0);
        run.s.rival_behind = rival(8, "Radnic", 0.6);
        if let Some(m) = run.wait(4) {
            assert!(!m.kinds.contains(&MomentKind::FinalLapBattle));
            run.played(&m);
        }
        run.s.session_time_s = 3600.0;
        run.s.time_left_s = Some(0.0);
        let m = run
            .wait(4)
            .expect("combined lap+time race must fire FinalLapBattle when clock hits 0.0");
        assert!(m.kinds.contains(&MomentKind::FinalLapBattle), "{m:?}");
        assert!(
            m.summary.starts_with("Time's up:"),
            "clock expiry before lap cap must say 'Time's up:', not 'Final lap:', got: {}",
            m.summary
        );

        // Pure lap-only race (total_session_s = None) with a zero clock must NOT fire early at laps_left=6!
        let mut run_lap_only = Run::new("lmu", "race");
        run_lap_only.s.max_laps = Some(40);
        run_lap_only.s.lap = 35;
        run_lap_only.s.laps_completed = 34;
        run_lap_only.s.laps_left = Some(6);
        run_lap_only.s.total_session_s = None;
        run_lap_only.s.session_time_s = 3000.0;
        run_lap_only.s.time_left_s = Some(0.0);
        run_lap_only.s.rival_behind = rival(8, "Radnic", 0.6);
        if let Some(m) = run_lap_only.wait(4) {
            assert!(
                !m.kinds.contains(&MomentKind::FinalLapBattle),
                "lap-only race must not fire FinalLapBattle early on zero clock: {m:?}"
            );
        }
    }

    #[test]
    fn rival_leaving_watch_window_and_reentering_in_pits_does_not_fire_stale_call() {
        let mut run = Run::new("lmu", "race");
        run.s.lap = 10;
        run.s.class_position = Some(5);
        run.s.nearby_class_rivals = vec![NearbyRival {
            rival: rival(42, "Drifter", 8.0).unwrap(),
            class_position: 3,
            ahead: true,
        }];
        assert!(run.tick().is_none());

        // Rival drifts outside watch window (absent from sample)
        run.s.nearby_class_rivals.clear();
        assert!(run.tick().is_none());

        // Rival re-enters watch window ALREADY inside the pit lane -> must NOT fire "just pitted"
        let mut pitted_drifter = rival(42, "Drifter", 6.0).unwrap();
        pitted_drifter.in_pit_lane = true;
        run.s.nearby_class_rivals = vec![NearbyRival {
            rival: pitted_drifter,
            class_position: 3,
            ahead: true,
        }];
        assert!(
            run.wait(4).is_none(),
            "car re-entering watch window already in pits must not fire stale RivalPitted"
        );
    }

    #[test]
    fn stale_cooldown_pack_stop_does_not_piggyback_or_expire_priority_one_stop() {
        let mut run = Run::new("lmu", "race");
        run.s.lap = 12;
        run.s.class_position = Some(4);
        run.s.rival_ahead = rival(10, "AheadCar", 1.2);
        run.s.nearby_class_rivals = vec![NearbyRival {
            rival: rival(20, "PackCar", 7.0).unwrap(),
            class_position: 2,
            ahead: true,
        }];
        // Put radio into 90 s cooldown by playing a moment first
        run.s.session_time_s = 100.0;
        assert!(run.tick().is_none());
        // Trigger a quick PB or simulate quiet_until_s via an earlier RivalPitted played at t=100
        run.s.rival_behind = rival(30, "BehindCar", 1.0);
        assert!(run.tick().is_none());
        run.s.rival_behind.as_mut().unwrap().in_pit_lane = true;
        let first = run.wait(4).expect("initial P1 pit call");
        run.played(&first);

        // Now inside 90 s cooldown: at +5 s, PackCar (P2) pits -> held under cooldown
        run.s.session_time_s += 5.0;
        run.s.nearby_class_rivals[0].rival.in_pit_lane = true;
        assert!(run.tick().is_none());

        // 20 s later (still inside cooldown, well past batch_s = 1.5 s): AheadCar (P1) pits.
        // Must NOT fire immediately on same tick (needs batch_s = 1.5 s) and must NOT piggyback
        // the 20-second-old PackCar stop!
        run.s.session_time_s += 20.0;
        run.s.rival_ahead.as_mut().unwrap().in_pit_lane = true;
        assert!(
            run.tick().is_none(),
            "P1 pit must wait batch_s = 1.5 s even after stale cooldown-held P2 entry"
        );
        let m = run.wait(3).expect("P1 pit must fire after batch_s");
        assert!(
            m.summary.contains("AheadCar") && !m.summary.contains("PackCar") && !m.summary.contains("pack"),
            "P1 pit call must not piggyback stale 20 s old pack stop: {}",
            m.summary
        );
    }

    #[test]
    fn priority_one_stop_during_cooldown_does_not_flush_unrelated_chatter() {
        let mut run = Run::new("lmu", "race");
        run.s.lap = 12;
        run.s.class_position = Some(3);
        run.s.rival_ahead = rival(10, "AheadCar", 1.2);
        run.s.rival_behind = rival(30, "BehindCar", 1.0);
        assert!(run.tick().is_none());
        // Enter 90 s cooldown via BehindCar pit
        run.s.rival_behind.as_mut().unwrap().in_pit_lane = true;
        let first = run.wait(4).expect("initial P1 call");
        run.played(&first);

        // Queue a non-bypassing PersonalBest during cooldown
        run.s.session_time_s += 5.0;
        run.s.best_lap_s = Some(90.0);
        run.s.lap = 13;
        run.s.last_lap = Some(LapPulse {
            lap: 12,
            time_s: Some(90.0),
            invalid: Some(false),
            green: true,
        });
        assert!(run.tick().is_none());

        // 5 s later, AheadCar (P1) pits during cooldown: must NOT flush PersonalBest and must
        // wait batch_s from AheadCar's own pit timestamp.
        run.s.session_time_s += 5.0;
        run.s.rival_ahead.as_mut().unwrap().in_pit_lane = true;
        assert!(
            run.tick().is_none(),
            "P1 pit must wait its own batch_s despite older queued PB"
        );
        let m = run.wait(3).expect("P1 pit must fire");
        assert_eq!(
            m.kinds,
            vec![MomentKind::RivalPitted],
            "cooldown-bypassing P1 pit must not flush unrelated queued chatter: {m:?}"
        );
    }
}
