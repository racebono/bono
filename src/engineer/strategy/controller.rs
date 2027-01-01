//! Deterministic single-authority strategy controller: replaces the background LLM race analyst
//! with pure-Rust triggers driven by `SearchSession` + `DriverStrategyOrders`, executing `autopit`
//! with `#2`/`#3` fallback and rendering spoken calls via `AnswerMode::Motivation` + 25-language
//! `i18n/intl.json` fallbacks.

use super::{
    Move, PitServiceChoice, SaveGoal,
    autopit::{
        self, Damage, Outcome, PitFuelMode, PitSetup, Prepared, SeenStore, setup_from_service,
    },
    fuel_tracker::{
        FuelSaveCue, FuelSaveDropKind, FuelSaveEvent, FuelSaveState, FuelSaveTracker,
        FuelTrackerTick, LapFeedback, PhaseCueHint,
    },
    orders::DriverStrategyOrders,
    search::{PlanSummary, StopForecast, StopTyreAction, StrategySnapshot},
};
use crate::{
    config::{AutoFuelSaving, EngineerStyle},
    engineer::{
        answer::{
            client::{AnswerMode, AnswerRequest, ReplyLanguage},
            prompt::{build_prompts, build_tools},
            transcript::TranscriptEntry,
        },
        commentary::worker::{
            CommentaryClient, MotivationKind, RemarkRequest, may_speak_for, spoken_strategy,
            strategy_question,
        },
        pit::PitTool,
        proactive::{
            CallCheckState, CallDeadline, CallPriority, FlipKind, InvalidateTag,
            ProactiveCallCandidate, ProactiveThresholds, QueuedCall, StrategyFlipTracker,
        },
        tool::{
            RaceNow, SituationHeader, ToFinish, call_text,
            derived::fuel_save::{
                CarFuelCapabilities, FuelSaveProfile, ShortShiftProfile, ZoneCue,
            },
        },
    },
    language,
    provider::bono_cloud::GameSession,
};
use bono_i18n::t;
use futures::future::BoxFuture;
use std::time::Duration;

/// Under this many seconds before pit entry, urgent pit calls skip Motivation and speak the
/// localized 25-language `i18n/intl.json` fallback immediately.
pub const URGENT_PIT_DEADLINE_S: f64 = 18.0;
/// Maximum time an urgent strategy Motivation call may wait before falling back locally.
pub const URGENT_MOTIVATION_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum time a normal strategy Motivation call may wait before falling back locally.
pub const NORMAL_MOTIVATION_TIMEOUT: Duration = Duration::from_secs(10);
/// Worst-wheel suspension damage fraction at or above which we auto-box even without a flat.
pub const CATASTROPHIC_SUSPENSION_DAMAGE: f64 = 0.80;
/// Minimum suspension damage fraction reported via radio when staying out.
pub const MODERATE_SUSPENSION_DAMAGE: f64 = 0.05;
/// Heavy bodywork damage severity threshold (sum across zones; 2 = heavy damage in a zone).
pub const HEAVY_BODY_DAMAGE_THRESHOLD: u32 = 2;
/// Aero damage fraction at or above which we report damage via radio when staying out.
pub const HEAVY_AERO_DAMAGE_THRESHOLD: f64 = 0.03;
/// Hold duration (s) when heavy bodywork dents arrive with `aero_damage == 0.0`, giving the LMU
/// REST aero-damage poll time to arrive before declaring zero aero damage.
pub const AERO_DAMAGE_WAIT_S: f64 = 2.0;
/// Maximum time (s) to hold `PitExitBrief` after pit exit waiting for the post-stop strategy
/// snapshot (`worker.rs` clears published state on pit completion).
pub const PIT_EXIT_BRIEF_WAIT_S: f64 = 15.0;
/// Maximum times a dropped one-shot strategy call may be re-armed in the same stint/epoch.
pub const MAX_ONE_SHOT_REARMS: u8 = 2;
/// Maximum gap (s) for mentioning an adjacent class rival in the pit-exit brief.
const PIT_EXIT_CLOSE_RIVAL_S: f64 = 5.0;
/// Lap window during which the opening race-plan brief may fire (once per race).
const RACE_PLAN_BRIEF_MIN_LAP: u32 = 3;
const RACE_PLAN_BRIEF_MAX_LAP: u32 = 6;
/// Approaching-stop staging window in laps ahead of `follows.lap_median`.
const APPROACHING_WINDOW_MAX_LAPS: u32 = 3;
/// Time-to-pit-entry threshold (s) below which the lap-0 staged-stop fallback fires if the lap-N
/// strategy search has not settled yet, giving a normal lap's search plenty of time to settle first.
const LAP0_FALLBACK_PIT_ENTRY_S: f64 = 35.0;
/// Lap-fraction threshold used for the lap-0 staged-stop fallback when pit-entry distance is unknown.
const LAP0_FALLBACK_MIN_LAP_FRACTION: f64 = 0.45;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxReason {
    Strategy,
    MustBox,
    Flat,
    DetachedParts,
    CatastrophicSuspension,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OneShotCallTag {
    RacePlanBrief,
    PitExitBrief { stint: u32 },
    FuelProposed { stint: u32 },
    FuelTargetBanked { stint: u32 },
    FuelAborted { stint: u32 },
    WeakSaveOrder { stint: u32 },
    FuelPhaseTransition { stint: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PitExitFuelAction {
    Push { explicit_order: bool },
    SavePct { pct: f64, explicit_order: bool },
    TargetBurn(f64),
    ManageFuel,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CloseRival {
    pub name: String,
    pub gap_s: f64,
    pub ahead: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FuelSaveSpeechKind {
    Initiate(FuelSaveCue),
    Propose(FuelSaveCue),
    OnTarget(FuelSaveCue),
    OverSavingEaseOff(FuelSaveCue),
    OverSavingDropZone(FuelSaveCue),
    UnderSavingTrying(FuelSaveCue),
    SilentIgnoreNudge(FuelSaveCue),
    SilentIgnoreBackoff,
    TargetBanked,
    Aborted,
    OrderConflict(FuelSaveCue),
    ProgressUpdate {
        cue: FuelSaveCue,
        actual_save_pct: f64,
        margin_laps: Option<f64>,
        push_from_lap: Option<u32>,
    },
    WeakSaveOrder {
        active_save_pct: f64,
        order_stops_mean: f64,
        offered_stops_mean: f64,
    },
    PhaseTransition {
        lap: u32,
        next_cue: Option<FuelSaveCue>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum StrategySpeechKind {
    RacePlanBrief {
        stops: u32,
        first_stop_lap: Option<u32>,
        save_option_pct: Option<f64>,
    },
    BoxNow {
        compound: Option<String>,
        reason: BoxReason,
    },
    StayOut,
    ApproachingStop {
        laps_until: u32,
        /// `None` when the projected stop is fuel-only (`Keep` tyres).
        compound: Option<String>,
        staged: bool,
    },
    StopShifted {
        lap_median: u32,
        /// `None` when the projected stop is fuel-only (`Keep` tyres).
        compound: Option<String>,
    },
    SuspensionDamage {
        pct: u32,
    },
    BodyworkDamage {
        body_damage: u32,
        aero_pct: u32,
        /// True when LMU's aero-damage poll stayed at 0% through `AERO_DAMAGE_WAIT_S`.
        aero_confirmed_zero: bool,
    },
    MixedCompounds {
        front: String,
        rear: String,
    },
    PitExitBrief {
        stint: u32,
        action: PitExitFuelAction,
        margin_laps: Option<f64>,
        close_rival: Option<CloseRival>,
    },
    PitPrepFailed {
        fields: Vec<String>,
    },
    FuelSave(FuelSaveSpeechKind),
}

impl StrategySpeechKind {
    /// Localized fallback phrase in any of Bono's 25 spoken languages (`i18n/intl.json`).
    pub fn fallback_text(&self, lang: &str) -> String {
        match self {
            Self::RacePlanBrief {
                stops,
                first_stop_lap,
                save_option_pct,
            } => {
                let mut out = match (*stops, first_stop_lap) {
                    (1, Some(lap)) => t!("radio.strategy_race_plan_one_stop": lang, lap = lap),
                    (n, Some(lap)) => {
                        t!("radio.strategy_race_plan": lang, stops = n, lap = lap)
                    }
                    (n, None) => t!("radio.strategy_race_plan_no_lap": lang, stops = n),
                };
                if let Some(pct) = save_option_pct {
                    let pct_str = fmt_pct_for_tts(*pct, lang);
                    out.push(' ');
                    out.push_str(&t!("radio.strategy_race_plan_save_suffix": lang, pct = pct_str));
                }
                out
            }
            Self::BoxNow {
                reason: BoxReason::Flat,
                ..
            } => t!("radio.strategy_box_flat": lang).to_owned(),
            Self::BoxNow {
                reason: BoxReason::DetachedParts | BoxReason::CatastrophicSuspension,
                ..
            } => t!("radio.strategy_box_damage": lang).to_owned(),
            Self::BoxNow {
                compound: Some(compound),
                ..
            } => {
                let compound = localize_compound_for_tts(compound, lang);
                t!("radio.strategy_box_compound": lang, compound = compound)
            }
            Self::BoxNow { compound: None, .. } => t!("radio.box_this_lap": lang).to_owned(),
            Self::StayOut => t!("radio.stay_out": lang).to_owned(),
            Self::ApproachingStop {
                laps_until,
                compound: Some(compound),
                staged,
            } => {
                let compound = localize_compound_for_tts(compound, lang);
                if *staged {
                    t!(
                        "radio.strategy_approaching_stop": lang,
                        laps = laps_until,
                        compound = compound
                    )
                } else {
                    t!(
                        "radio.strategy_approaching_stop_unstaged": lang,
                        laps = laps_until,
                        compound = compound
                    )
                }
            }
            Self::ApproachingStop {
                laps_until,
                compound: None,
                staged,
            } => {
                if *staged {
                    t!("radio.strategy_approaching_stop_fuel_only": lang, laps = laps_until)
                } else {
                    t!(
                        "radio.strategy_approaching_stop_fuel_only_unstaged": lang,
                        laps = laps_until
                    )
                }
            }
            Self::StopShifted {
                lap_median,
                compound: Some(compound),
            } => {
                let compound = localize_compound_for_tts(compound, lang);
                t!(
                    "radio.strategy_stop_shifted": lang,
                    lap = lap_median,
                    compound = compound
                )
            }
            Self::StopShifted {
                lap_median,
                compound: None,
            } => t!("radio.strategy_stop_shifted_fuel_only": lang, lap = lap_median),
            Self::SuspensionDamage { pct } => {
                t!("radio.strategy_suspension_damage": lang, pct = pct)
            }
            Self::BodyworkDamage {
                aero_pct,
                aero_confirmed_zero,
                ..
            } => {
                if *aero_pct > 0 {
                    t!("radio.strategy_bodywork_damage": lang, pct = aero_pct)
                } else if *aero_confirmed_zero {
                    t!("radio.strategy_bodywork_no_aero": lang).to_owned()
                } else {
                    t!("radio.strategy_bodywork_damage_no_aero": lang).to_owned()
                }
            }
            Self::MixedCompounds { front, rear } => {
                let front = localize_compound_for_tts(front, lang);
                let rear = localize_compound_for_tts(rear, lang);
                t!("radio.strategy_mixed_compounds": lang, front = front, rear = rear)
            }
            Self::PitExitBrief {
                action,
                margin_laps,
                close_rival,
                ..
            } => {
                let mut out = match action {
                    PitExitFuelAction::Push { explicit_order: true } => {
                        t!("radio.strategy_post_stop_fuel_push": lang).to_owned()
                    }
                    PitExitFuelAction::Push { explicit_order: false } => {
                        if let Some(m) = margin_laps.filter(|m| m.is_finite() && *m >= 0.05) {
                            let margin = fmt_decimal_1_for_tts(m, lang);
                            t!("radio.strategy_pit_exit_push_margin": lang, margin = margin)
                        } else {
                            t!("radio.strategy_pit_exit_push": lang).to_owned()
                        }
                    }
                    PitExitFuelAction::SavePct { pct, .. } => {
                        let pct = fmt_pct_for_tts(*pct, lang);
                        t!("radio.strategy_post_stop_fuel_save_pct": lang, pct = pct)
                    }
                    PitExitFuelAction::TargetBurn(burn) => {
                        let burn = fmt_decimal_2_for_tts(*burn, lang);
                        t!("radio.strategy_post_stop_fuel_target_burn": lang, burn = burn)
                    }
                    PitExitFuelAction::ManageFuel => {
                        t!("radio.strategy_pit_exit_manage": lang).to_owned()
                    }
                };
                if let Some(rival) = close_rival {
                    let gap = fmt_decimal_1_for_tts(rival.gap_s, lang);
                    let clause = if rival.ahead {
                        t!(
                            "radio.strategy_pit_exit_rival_ahead": lang,
                            rival = rival.name,
                            gap = gap
                        )
                    } else {
                        t!(
                            "radio.strategy_pit_exit_rival_behind": lang,
                            rival = rival.name,
                            gap = gap
                        )
                    };
                    out.push(' ');
                    out.push_str(&clause);
                }
                out
            }
            Self::PitPrepFailed { fields } => {
                if fields.is_empty() {
                    t!("radio.pit_menu_incomplete": lang).to_owned()
                } else if let Some(joined) = localize_pit_fields_for_tts(fields, lang) {
                    t!("radio.strategy_pit_failed_fields": lang, fields = joined)
                } else {
                    t!("radio.pit_menu_incomplete": lang).to_owned()
                }
            }
            Self::FuelSave(kind) => fuel_save_fallback_text(kind, lang),
        }
    }

    /// Concise English `Moment:` summary passed to `AnswerMode::Motivation`.
    pub fn moment_text(&self) -> String {
        match self {
            Self::RacePlanBrief {
                stops,
                first_stop_lap,
                save_option_pct,
            } => {
                let stop_str = if *stops == 1 {
                    "one stop".to_owned()
                } else {
                    format!("{stops} stops")
                };
                let lap_clause = first_stop_lap
                    .map(|l| format!(", first stop around lap {l}"))
                    .unwrap_or_default();
                let save_clause = save_option_pct
                    .map(|p| {
                        format!(
                            " Saving around {p:.1}% could cut a stop; tell the pilot you will confirm once burn settles."
                        )
                    })
                    .unwrap_or_default();
                format!("Opening race plan brief: {stop_str} at push{lap_clause}.{save_clause}")
            }
            Self::BoxNow {
                compound,
                reason: BoxReason::Flat,
            } => match compound {
                Some(c) => format!("Urgent pit call: tyre failure, box this lap for {c} tyres."),
                None => "Urgent pit call: tyre failure, box this lap.".into(),
            },
            Self::BoxNow {
                compound,
                reason: BoxReason::DetachedParts,
            } => match compound {
                Some(c) => format!(
                    "Urgent pit call: parts detached, box this lap for damage repair and {c} tyres."
                ),
                None => "Urgent pit call: parts detached, box this lap for damage repair.".into(),
            },
            Self::BoxNow {
                compound,
                reason: BoxReason::CatastrophicSuspension,
            } => match compound {
                Some(c) => format!(
                    "Urgent pit call: severe suspension damage, box this lap for repair and {c} tyres."
                ),
                None => {
                    "Urgent pit call: severe suspension damage, box this lap for repair.".into()
                }
            },
            Self::BoxNow {
                compound,
                reason: BoxReason::MustBox,
            } => match compound {
                Some(c) => format!("Urgent pit call: must box this lap for fuel and {c} tyres."),
                None => "Urgent pit call: must box this lap for fuel.".into(),
            },
            Self::BoxNow {
                compound,
                reason: BoxReason::Strategy,
            } => match compound {
                Some(c) => format!("Strategy call: box this lap for {c} tyres."),
                None => "Strategy call: box this lap.".into(),
            },
            Self::StayOut => "Strategy call: stay out, do not box this lap.".into(),
            Self::ApproachingStop {
                laps_until,
                compound: Some(compound),
                staged: true,
            } => format!(
                "Approaching pit stop in about {laps_until} laps for {compound} tyres, pit menu staged."
            ),
            Self::ApproachingStop {
                laps_until,
                compound: Some(compound),
                staged: false,
            } => format!(
                "Approaching pit stop in about {laps_until} laps for {compound} tyres."
            ),
            Self::ApproachingStop {
                laps_until,
                compound: None,
                staged: true,
            } => format!(
                "Approaching pit stop in about {laps_until} laps, fuel only (keep tyres), pit menu staged."
            ),
            Self::ApproachingStop {
                laps_until,
                compound: None,
                staged: false,
            } => format!(
                "Approaching pit stop in about {laps_until} laps, fuel only (keep tyres)."
            ),
            Self::StopShifted {
                lap_median,
                compound: Some(compound),
            } => format!(
                "Strategy update: projected next stop shifted to lap {lap_median} for {compound} tyres."
            ),
            Self::StopShifted {
                lap_median,
                compound: None,
            } => format!(
                "Strategy update: projected next stop shifted to lap {lap_median}, fuel only (keep tyres)."
            ),
            Self::SuspensionDamage { pct } => format!(
                "Suspension damage reported at {pct} percent. Advise staying out if the car tracks straight and asking to box if it needs repair."
            ),
            Self::BodyworkDamage {
                body_damage,
                aero_pct,
                aero_confirmed_zero,
            } => {
                if *aero_pct > 0 {
                    format!(
                        "Heavy bodywork and aero damage reported (body severity {body_damage}, about {aero_pct} percent aero loss). Ask how the car balance feels."
                    )
                } else if *aero_confirmed_zero {
                    "Bodywork contact reported, but aero damage reads zero percent. Briefly reassure the pilot there is no aero loss.".into()
                } else {
                    format!(
                        "Heavy bodywork damage reported (severity {body_damage}). Ask how the car balance feels."
                    )
                }
            }
            Self::MixedCompounds { front, rear } => format!(
                "Warning: car exited pits on mixed compounds, {front} front and {rear} rear."
            ),
            Self::PitExitBrief {
                stint,
                action,
                margin_laps,
                close_rival,
            } => {
                let action_text = match action {
                    PitExitFuelAction::Push { explicit_order: true } => {
                        "active fuel order is flat out push".to_owned()
                    }
                    PitExitFuelAction::Push { explicit_order: false } => {
                        if let Some(m) = margin_laps.filter(|m| m.is_finite() && *m >= 0.05) {
                            format!("free to push, {m:.1} laps spare")
                        } else {
                            "free to push".to_owned()
                        }
                    }
                    PitExitFuelAction::SavePct { pct, .. } => {
                        format!("fuel target is save {pct:.1} percent")
                    }
                    PitExitFuelAction::TargetBurn(burn) => {
                        format!("fuel target is {burn:.2} per lap")
                    }
                    PitExitFuelAction::ManageFuel => {
                        "fuel is tight, manage pace until the target settles".to_owned()
                    }
                };
                let rival_clause = close_rival
                    .as_ref()
                    .map(|r| {
                        let side = if r.ahead { "ahead" } else { "behind" };
                        format!(" {} is {:.1} seconds {side}.", r.name, r.gap_s)
                    })
                    .unwrap_or_default();
                format!("Pit exit brief for stint {stint}: {action_text}.{rival_clause}")
            }
            Self::PitPrepFailed { fields } => {
                if fields.is_empty() {
                    "Warning: pit menu preparation incomplete, ask pilot to verify the MFD.".into()
                } else {
                    format!(
                        "Warning: pit menu could not set {}, ask pilot to check the MFD.",
                        fields.join(", ")
                    )
                }
            }
            Self::FuelSave(kind) => fuel_save_moment_text(kind),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StrategySpeech {
    pub kind: StrategySpeechKind,
    pub priority: CallPriority,
    pub deadline: CallDeadline,
    pub invalidate_when: Vec<InvalidateTag>,
    pub strategy_move_id: Option<String>,
    pub baseline: CallCheckState,
    pub baseline_session_time_s: f64,
    pub epoch: i64,
    pub lang: String,
    pub time_to_pit_entry_s: Option<f64>,
    /// Set on one-shot calls that should be re-armed (up to `MAX_ONE_SHOT_REARMS`) if dropped
    /// before playing while still in the same stint and epoch.
    pub one_shot_tag: Option<OneShotCallTag>,
}

impl StrategySpeech {
    fn with_one_shot(mut self, tag: OneShotCallTag) -> Self {
        self.one_shot_tag = Some(tag);
        self
    }

    /// Converts this speech event + rendered text into a scheduler [`QueuedCall`].
    pub fn to_queued_call(&self, id: u64, text: String) -> QueuedCall {
        QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text,
                lang: self.lang.clone(),
                priority: self.priority,
                deadline: self.deadline,
                invalidate_when: self.invalidate_when.clone(),
            },
            baseline: self.baseline,
            baseline_session_time_s: self.baseline_session_time_s,
            strategy_move_id: self.strategy_move_id.clone(),
            epoch: self.epoch,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ControllerEvent {
    /// Prepare the pit menu (for this lap or approaching) using `setup` (plus optional `#1..=#3`
    /// fallback plans), and optionally speak `speech` once prepared.
    PrepareAndSpeak {
        setup: PitSetup,
        fallback_plans: Vec<PlanSummary>,
        fuel_only: bool,
        press_anyway: bool,
        forbid_no_change: bool,
        speech: Option<StrategySpeech>,
    },
    /// Cancel a pending pit stop request (flipped back to StayOut, or DNF/retired) and
    /// optionally speak.
    CancelStop { speech: Option<StrategySpeech> },
    /// Emit a radio call without touching the pit menu (e.g. moderate suspension report,
    /// mixed-compound out-lap warning, shifted projected stop, fuel-saving coaching).
    Speak(StrategySpeech),
    /// Syncs whether engine-initiated (`Auto`) fuel saving is adopted into `SearchSession`'s
    /// active `plans[0]`.
    SetAutoSaveAdopted(bool),
    /// Bono called off the running save: clears auto-save adoption and the pilot's acceptance, so
    /// every plan goes back to pushing.
    CallOffSave,
    /// Auto-backs off an unheeded engine-initiated (`Auto`) save stint to `StintFuelTarget::Push`
    /// and clears auto-save adoption.
    BackoffStintToPush { stint: u32 },
}

#[derive(Clone, Debug, Default)]
pub struct ControllerTick {
    pub epoch: i64,
    pub race: RaceNow,
    pub wetness_step: u8,
    pub rain_level: u8,
    pub strategy: Option<StrategySnapshot>,
    pub auto_prepare: bool,
    pub strategy_calls: bool,
    pub auto_fuel_saving: AutoFuelSaving,
    pub orders: DriverStrategyOrders,
    pub fuel_profile: Option<FuelSaveProfile>,
    pub fuel_capabilities: Option<CarFuelCapabilities>,
    pub short_shift: Option<ShortShiftProfile>,
    pub base_push_burn: Option<f64>,
    pub uses_energy: bool,
    pub push_margin_laps_to_target: Option<f64>,
    /// Live push-burn margin in laps to the chequered flag from `FuelPlan`, used for pit-exit briefs.
    pub live_margin_laps: Option<f64>,
    /// Live fuel (L) or virtual energy (% VE) left, passed to `FuelSaveTracker` for push-lap math.
    pub live_fuel_left: Option<f64>,
    /// Nominal laps remaining to the flag, passed to `FuelSaveTracker` for push-lap math.
    pub laps_to_flag: Option<f64>,
    /// Nearest class rival ahead `(surname, gap_s)` for pit-exit briefs.
    pub close_rival_ahead: Option<(String, f64)>,
    /// Nearest class rival behind `(surname, gap_s)` for pit-exit briefs.
    pub close_rival_behind: Option<(String, f64)>,
    pub last_lap_feedback: Option<LapFeedback>,
    /// Most recent completed lap number even while its validity verdict is still pending.
    pub last_completed_lap: Option<u32>,
    pub rival_behind_s: Option<f64>,
    /// Estimated seconds until pit entry on this lap (`None` if unknown).
    pub time_to_pit_entry_s: Option<f64>,
    pub past_pit_entry: bool,
    /// True while an earlier strategy speech call is still in flight or parked unstarted in the
    /// scheduler/line, so `FuelSaveTracker` defers rather than racing or dropping it.
    pub speech_pending: bool,
    pub lang: String,
}

/// Pure-Rust deterministic strategy controller driven from live telemetry + `StrategySnapshot`.
pub struct StrategyController {
    thresholds: ProactiveThresholds,
    flip_tracker: StrategyFlipTracker,
    fuel_tracker: FuelSaveTracker,
    epoch: Option<i64>,
    last_lap: Option<u32>,
    last_pit_stops: u32,
    clean_green_laps_completed: u32,
    last_counted_feedback_lap: Option<u32>,
    in_pit_lane_stops: Option<u32>,
    last_in_pit_s: Option<f64>,
    staged_setup: Option<PitSetup>,
    staged_stop_lap: Option<u32>,
    stop_requested: bool,
    reissue_box: Option<(u32, u32)>,
    urgent_box_lap: Option<(u32, u32)>,
    terminal_box_lap: Option<(u32, u32)>,
    cancelled_stop_lap: Option<(u32, u32)>,
    reported_suspension_pct: Option<u32>,
    reported_body_damage: Option<(u32, u32)>,
    pending_aero_rebaseline: bool,
    pending_body_damage_at_s: Option<f64>,
    warned_mixed_pit_stops: Option<u32>,
    prev_stint_had_fuel_order: bool,
    announced_post_stop_stint: Option<u32>,
    pending_post_stop_stint: Option<(u32, bool)>,
    pending_post_stop_at_s: Option<f64>,
    announced_race_plan: bool,
    one_shot_rearms: std::collections::HashMap<OneShotCallTag, u8>,
}

impl StrategyController {
    pub fn new(thresholds: ProactiveThresholds) -> Self {
        let mut flip_tracker = StrategyFlipTracker::new(thresholds.clone());
        // Physical baseline at race start is staying out on track, so an initial settled `BoxNow`
        // (e.g. starting on slicks in rain) fires once held rather than being silently committed.
        flip_tracker.commit(Some("stay out".into()), None, None);
        Self {
            flip_tracker,
            fuel_tracker: FuelSaveTracker::new(),
            thresholds,
            epoch: None,
            last_lap: None,
            last_pit_stops: 0,
            clean_green_laps_completed: 0,
            last_counted_feedback_lap: None,
            in_pit_lane_stops: None,
            last_in_pit_s: None,
            staged_setup: None,
            staged_stop_lap: None,
            stop_requested: false,
            reissue_box: None,
            urgent_box_lap: None,
            terminal_box_lap: None,
            cancelled_stop_lap: None,
            reported_suspension_pct: None,
            reported_body_damage: None,
            pending_aero_rebaseline: false,
            pending_body_damage_at_s: None,
            warned_mixed_pit_stops: None,
            prev_stint_had_fuel_order: false,
            announced_post_stop_stint: None,
            pending_post_stop_stint: None,
            pending_post_stop_at_s: None,
            announced_race_plan: false,
            one_shot_rearms: std::collections::HashMap::new(),
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.thresholds.clone());
    }

    /// True while `FuelSaveTracker` owns fuel radio, suppressing `MomentKind::FuelMarginTight`.
    pub fn fuel_save_active(&self) -> bool {
        self.fuel_tracker.is_active()
    }

    /// The `(lap, pit_stops)` of the currently committed urgent box call, if any.
    pub fn urgent_box_lap(&self) -> Option<(u32, u32)> {
        self.urgent_box_lap
    }

    /// Resets a same-lap box commitment when the waiting box call was dropped by the scheduler
    /// because the strategy briefly flipped back to staying out (so returning to `BoxNow` on this
    /// lap can re-issue cleanly without looping on synthesis/no-voice failures). When a box call
    /// has already played in this stint (`already_played == true`), preserves `stop_requested`
    /// and the `flip_tracker` box commitment so a settled `StayOut` still emits `CancelStop`,
    /// while marking `reissue_box` so a returning `BoxNow` can still re-issue via
    /// `observe_reissue_box` or `must_box`.
    pub fn on_box_call_flipped_back(&mut self, lap: u32, pit_stops: u32, already_played: bool) {
        if self.urgent_box_lap == Some((lap, pit_stops)) {
            self.urgent_box_lap = None;
            if already_played {
                self.reissue_box = Some((lap, pit_stops));
            } else {
                self.stop_requested = false;
                self.reissue_box = None;
                self.staged_setup = None;
                self.staged_stop_lap = None;
                self.flip_tracker.commit(Some("stay out".into()), None, None);
            }
        }
    }

    /// Re-arms a dropped one-shot strategy call if the race is still active in the same epoch and
    /// stint, up to [`MAX_ONE_SHOT_REARMS`] retries per tag so repeated synthesis/voice failures
    /// can never loop indefinitely. Returns `true` when re-armed.
    pub fn on_one_shot_dropped(
        &mut self,
        tag: OneShotCallTag,
        call_epoch: i64,
        current_stint: u32,
        race_over: bool,
    ) -> bool {
        if race_over || self.epoch != Some(call_epoch) {
            return false;
        }
        let stint_matches = match tag {
            OneShotCallTag::RacePlanBrief => current_stint == 1 && self.last_pit_stops == 0,
            OneShotCallTag::PitExitBrief { stint }
            | OneShotCallTag::FuelProposed { stint }
            | OneShotCallTag::FuelTargetBanked { stint }
            | OneShotCallTag::FuelAborted { stint }
            | OneShotCallTag::WeakSaveOrder { stint }
            | OneShotCallTag::FuelPhaseTransition { stint } => stint == current_stint,
        };
        if !stint_matches {
            return false;
        }
        let count = self.one_shot_rearms.entry(tag).or_insert(0);
        if *count >= MAX_ONE_SHOT_REARMS {
            return false;
        }
        *count += 1;
        match tag {
            OneShotCallTag::RacePlanBrief => {
                self.announced_race_plan = false;
            }
            OneShotCallTag::PitExitBrief { stint } => {
                self.announced_post_stop_stint = None;
                self.pending_post_stop_stint = Some((stint, true));
                self.pending_post_stop_at_s = None;
            }
            OneShotCallTag::FuelProposed { .. } => {
                self.fuel_tracker.rearm_dropped(FuelSaveDropKind::Proposed);
            }
            OneShotCallTag::FuelTargetBanked { .. } => {
                self.fuel_tracker
                    .rearm_dropped(FuelSaveDropKind::TargetBanked);
            }
            OneShotCallTag::FuelAborted { .. } => {
                self.fuel_tracker.rearm_dropped(FuelSaveDropKind::Aborted);
            }
            OneShotCallTag::WeakSaveOrder { .. } => {
                self.fuel_tracker
                    .rearm_dropped(FuelSaveDropKind::WeakSaveOrder);
            }
            OneShotCallTag::FuelPhaseTransition { .. } => {
                self.fuel_tracker
                    .rearm_dropped(FuelSaveDropKind::PhaseTransition);
            }
        }
        true
    }

    /// Evaluates one live race tick and returns deterministic pit-prep / speech actions.
    pub fn tick(&mut self, tick: &ControllerTick) -> Vec<ControllerEvent> {
        let mut events = Vec::new();
        if self.epoch != Some(tick.epoch) {
            let was_auto = self.fuel_tracker.state() == FuelSaveState::ActiveAuto;
            self.reset();
            if was_auto {
                events.push(ControllerEvent::SetAutoSaveAdopted(false));
            }
            self.epoch = Some(tick.epoch);
            self.last_pit_stops = tick.race.pit_stops;
            self.last_lap = Some(tick.race.lap);
        }

        // 1. DNF / retired / finished guard: cancel any pending stop and suppress all calls.
        if tick.race.finished_or_retired {
            if self.stop_requested {
                self.stop_requested = false;
                self.reissue_box = None;
                self.staged_setup = None;
                self.staged_stop_lap = None;
                events.push(ControllerEvent::CancelStop { speech: None });
            }
            self.run_fuel_tracker(tick, None, &mut events);
            return events;
        }

        if let Some(fb) = tick.last_lap_feedback
            && self.last_counted_feedback_lap != Some(fb.lap)
        {
            self.last_counted_feedback_lap = Some(fb.lap);
            if fb.clean_green {
                self.clean_green_laps_completed = self.clean_green_laps_completed.saturating_add(1);
            }
        }

        let lap_ended = self
            .last_lap
            .is_some_and(|prev| tick.race.lap > prev || tick.race.pit_stops > self.last_pit_stops);
        let entered_pit_stops = (!tick.race.in_pit_lane)
            .then(|| self.in_pit_lane_stops.take())
            .flatten();
        let was_in_pit_lane = entered_pit_stops.is_some();
        let completed_stop = !tick.race.in_pit_lane
            && (tick.race.pit_stops > self.last_pit_stops
                || entered_pit_stops.is_some_and(|before| tick.race.pit_stops > before));
        let exited_pits = if tick.race.in_pit_lane {
            self.in_pit_lane_stops.get_or_insert(tick.race.pit_stops);
            self.last_in_pit_s = Some(
                self.last_in_pit_s
                    .map_or(tick.race.session_time_s, |prev| prev.max(tick.race.session_time_s)),
            );
            false
        } else {
            was_in_pit_lane || completed_stop
        };

        if exited_pits {
            self.staged_setup = None;
            self.staged_stop_lap = None;
            self.stop_requested = false;
            self.reissue_box = None;
            self.urgent_box_lap = None;
            self.terminal_box_lap = None;
            self.cancelled_stop_lap = None;
            self.flip_tracker.reset();
            self.flip_tracker.commit(Some("stay out".into()), None, None);

            // 2. Unplanned mixed-compound check on pit exit.
            if let (Some(front), Some(rear)) = (
                tick.race.front_compound.as_deref(),
                tick.race.rear_compound.as_deref(),
            ) && !front.eq_ignore_ascii_case(rear)
                && self.warned_mixed_pit_stops != Some(tick.race.pit_stops)
            {
                self.warned_mixed_pit_stops = Some(tick.race.pit_stops);
                if tick.strategy_calls {
                    events.push(ControllerEvent::Speak(self.speech(
                        tick,
                        StrategySpeechKind::MixedCompounds {
                            front: front.to_owned(),
                            rear: rear.to_owned(),
                        },
                        CallPriority::Urgent,
                        CallDeadline::AfterLaps(1),
                        vec![InvalidateTag::OurPitStop],
                        None,
                    )));
                }
            }
        }

        if completed_stop {
            // Re-baseline reported damage to post-pit live levels so repaired damage clears while
            // unrepaired dents/aero/suspension do not emit duplicate contact calls on pit exit.
            // Suspension damage is always re-baselined (non-LMU sims never populate aero_damage).
            // If LMU's REST aero poll is stale (`!aero_damage_known`), preserve prior aero in
            // `reported_body_damage` so a temporary NULL reading doesn't re-announce unchanged aero.
            let exit_susp_pct = (tick.race.suspension_damage * 100.0).round() as u32;
            self.reported_suspension_pct = (tick.race.suspension_damage
                >= MODERATE_SUSPENSION_DAMAGE)
                .then_some(exit_susp_pct);
            if tick.race.aero_damage_known {
                let exit_aero_pct = (tick.race.aero_damage * 100.0).round() as u32;
                self.reported_body_damage = (tick.race.body_damage >= HEAVY_BODY_DAMAGE_THRESHOLD
                    || tick.race.aero_damage >= HEAVY_AERO_DAMAGE_THRESHOLD)
                    .then_some((tick.race.body_damage, exit_aero_pct));
                self.pending_aero_rebaseline = false;
            } else if let Some((prev_body, prev_aero)) = self.reported_body_damage {
                let kept_body = prev_body.min(tick.race.body_damage);
                self.reported_body_damage =
                    (kept_body >= HEAVY_BODY_DAMAGE_THRESHOLD || prev_aero >= 3)
                        .then_some((kept_body, prev_aero));
                self.pending_aero_rebaseline = self.reported_body_damage.is_some();
            } else {
                self.pending_aero_rebaseline = false;
            }
            self.pending_body_damage_at_s = None;
            let new_stint = tick.race.pit_stops.saturating_add(1);
            let had_prev_order = std::mem::replace(&mut self.prev_stint_had_fuel_order, false);
            if self.announced_post_stop_stint != Some(new_stint) {
                self.pending_post_stop_stint = Some((new_stint, had_prev_order));
                self.pending_post_stop_at_s = Some(tick.race.session_time_s);
            }
        }

        if !tick.race.in_pit_lane {
            let current_stint = tick.race.pit_stops.saturating_add(1);
            if tick.orders.stint_fuel.contains_key(&current_stint)
                || tick.orders.resolve_stint_target(current_stint, false)
                    != super::orders::StintFuelTarget::default()
            {
                self.prev_stint_had_fuel_order = true;
            }
        }

        self.last_lap = Some(tick.race.lap);
        self.last_pit_stops = tick.race.pit_stops;

        // Do not stage menus or issue new strategy box calls while already inside pit lane.
        if tick.race.in_pit_lane {
            self.pending_body_damage_at_s = None;
            return events;
        }

        // Complete deferred pit-exit aero re-baselining on the first known REST aero frame so
        // repaired damage does not stay pinned at the stale pre-pit level for the new stint.
        if self.pending_aero_rebaseline && tick.race.aero_damage_known {
            self.pending_aero_rebaseline = false;
            if let Some((prev_body, prev_aero)) = self.reported_body_damage {
                let live_aero_pct = (tick.race.aero_damage * 100.0).round() as u32;
                let kept_body = prev_body.min(tick.race.body_damage);
                let kept_aero = prev_aero.min(live_aero_pct);
                self.reported_body_damage = (kept_body >= HEAVY_BODY_DAMAGE_THRESHOLD
                    || kept_aero >= 3)
                    .then_some((kept_body, kept_aero));
            }
        }

        let racing = matches!(
            tick.race.phase.as_deref(),
            None | Some("green" | "full_course_yellow")
        );
        if !racing {
            return events;
        }

        let mut prepared_this_tick = false;
        let fresh_strategy = tick.strategy.as_ref().filter(|snap| {
            snap.root_pit_stops == tick.race.pit_stops
                && (!snap.root_in_pit_lane
                    || snap.wake_event == super::WakeEvent::OurStopFinished)
                && (snap.wake_event == super::WakeEvent::OurStopFinished
                    || self.last_in_pit_s.is_none_or(|t| snap.at_s > t))
        });

        // Clear any staged approaching stop once its projected lap has passed without pitting.
        if self
            .staged_stop_lap
            .is_some_and(|staged_lap| tick.race.lap > staged_lap)
        {
            self.staged_stop_lap = None;
            self.staged_setup = None;
        }

        // 3. Immediate safety / terminal failure (flat, detached parts, catastrophic suspension).
        let terminal_reason = if tick.race.tire_flat_or_detached {
            Some(BoxReason::Flat)
        } else if tick.race.parts_detached {
            Some(BoxReason::DetachedParts)
        } else if tick.race.suspension_damage >= CATASTROPHIC_SUSPENSION_DAMAGE {
            Some(BoxReason::CatastrophicSuspension)
        } else {
            None
        };

        if let Some(reason) = terminal_reason {
            if !tick.past_pit_entry
                && self.terminal_box_lap != Some((tick.race.lap, tick.race.pit_stops))
            {
                let fallback_plans = fresh_strategy.map(box_now_plans).unwrap_or_default();
                let (mut setup, mut compound, move_id, leaves_on_wets) =
                    if let Some(top_box) = fallback_plans.first()
                        && let Move::BoxNow(service) = &top_box.r#move
                    {
                        (
                            setup_from_service(service, true, None, None, None, None, None),
                            service_compound_name(service),
                            Some(call_text(&top_box.r#move)),
                            top_box.leaves_on_wets,
                        )
                    } else {
                        (
                            PitSetup {
                                fuel_mode: PitFuelMode::Keep,
                                fuel_leave_l: None,
                                energy_leave_pct: None,
                                tyres: None,
                                tyres_by_corner: None,
                                repair: None,
                                for_this_lap: true,
                            },
                            None,
                            None,
                            None,
                        )
                    };
                // On a puncture, never overwrite LMU's automatic flat-tyre replacement with
                // `no_change` (whole-set or partial `tyres_by_corner` with `None` corners).
                if reason == BoxReason::Flat {
                    strip_no_change_for_flat(&mut setup, &mut compound);
                }
                self.terminal_box_lap = Some((tick.race.lap, tick.race.pit_stops));
                self.urgent_box_lap = Some((tick.race.lap, tick.race.pit_stops));
                self.stop_requested = true;
                self.reissue_box = None;
                self.staged_setup = Some(setup.clone());
                self.flip_tracker.commit(move_id, leaves_on_wets, None);
                let speech = tick.strategy_calls.then(|| {
                    self.speech(
                        tick,
                        StrategySpeechKind::BoxNow { compound, reason },
                        CallPriority::Urgent,
                        CallDeadline::PitEntryThisLap,
                        vec![InvalidateTag::OurPitStop],
                        // Hardware safety calls must never bind `strategy_move_id` against a
                        // pre-damage `StayOut` top move, or the scheduler would drop them as stale.
                        None,
                    )
                });
                if tick.auto_prepare {
                    events.push(ControllerEvent::PrepareAndSpeak {
                        setup,
                        fallback_plans,
                        fuel_only: false,
                        press_anyway: true,
                        forbid_no_change: reason == BoxReason::Flat,
                        speech,
                    });
                } else if let Some(speech) = speech {
                    events.push(ControllerEvent::Speak(speech));
                }
            }
            // While a terminal safety failure is active, skip Section 5 so a pre-damage StayOut
            // snapshot cannot emit CancelStop/StayOut or oscillate with the safety stop.
            return events;
        }

        // 4. StrategySnapshot evaluation: forced must-box, StrategyFlipTracker, approaching staging.
        if let Some(snap) = fresh_strategy
            && let Some(top) = snap.plans.first()
        {
            let must_box = matches!(top.r#move, Move::BoxNow(_))
                && (top.lead_over_stay_out.is_none() || top.stay_out_over_dry_cap);
            let box_now_for_this_lap = snap.root_lap == tick.race.lap;
            let box_now_suppressed = matches!(top.r#move, Move::BoxNow(_))
                && (tick.past_pit_entry || !box_now_for_this_lap);
            // If an earlier lap's box call was missed/dropped, or a follow-up/re-issue box call
            // was dropped by `flipped_back` after an earlier stop already played (`reissue_box`),
            // evaluate a fresh `BoxNow` against `"stay out"` without discarding the existing box
            // commitment unless it holds and clears lead thresholds (preserving `CancelStop`).
            let box_reissue = matches!(top.r#move, Move::BoxNow(_))
                && box_now_for_this_lap
                && !tick.past_pit_entry
                && (self.reissue_box.is_some()
                    || matches!(
                        self.urgent_box_lap,
                        Some((prev_lap, prev_stops))
                            if prev_stops == tick.race.pit_stops && prev_lap < tick.race.lap
                    ));
            // Once we have already committed a box call on this lap (e.g. via the lap-0 fallback),
            // a retained `StayOut` snapshot from an earlier lap (`root_lap < race.lap`) must not
            // feed `flip_tracker.observe()` and self-cancel the stop before the current lap's root
            // settles.
            let stale_stay_out_for_boxed_lap = self.urgent_box_lap
                == Some((tick.race.lap, tick.race.pit_stops))
                && top.r#move.stays_out()
                && snap.root_lap < tick.race.lap;

            if must_box
                && !box_now_suppressed
                && self.urgent_box_lap != Some((tick.race.lap, tick.race.pit_stops))
                && let Move::BoxNow(service) = &top.r#move
            {
                let setup = setup_from_service(service, true, None, None, None, None, None);
                let fallback_plans = box_now_plans(snap);
                let move_id = call_text(&top.r#move);
                self.urgent_box_lap = Some((tick.race.lap, tick.race.pit_stops));
                self.stop_requested = true;
                self.reissue_box = None;
                self.staged_setup = Some(setup.clone());
                self.flip_tracker
                    .commit(Some(move_id.clone()), top.leaves_on_wets, None);
                let speech = tick.strategy_calls.then(|| {
                    self.speech(
                        tick,
                        StrategySpeechKind::BoxNow {
                            compound: service_compound_name(service),
                            reason: BoxReason::MustBox,
                        },
                        CallPriority::Urgent,
                        CallDeadline::PitEntryThisLap,
                        vec![InvalidateTag::OurPitStop],
                        Some(move_id),
                    )
                });
                if tick.auto_prepare {
                    events.push(ControllerEvent::PrepareAndSpeak {
                        setup,
                        fallback_plans,
                        fuel_only: false,
                        press_anyway: true,
                        forbid_no_change: false,
                        speech,
                    });
                    prepared_this_tick = true;
                } else if let Some(speech) = speech {
                    events.push(ControllerEvent::Speak(speech));
                }
            } else if !box_now_suppressed && !stale_stay_out_for_boxed_lap {
                if top.r#move.stays_out() {
                    self.flip_tracker.seed_follows_if_unset(top.follows.as_ref());
                }
                let flip = if box_reissue {
                    self.flip_tracker.observe_reissue_box(tick.race.lap, snap)
                } else {
                    self.flip_tracker.observe(tick.race.lap, snap)
                };
                if let Some(flip) = flip {
                    let move_id = call_text(&top.r#move);
                    self.flip_tracker.commit(
                        Some(move_id.clone()),
                        top.leaves_on_wets,
                        top.follows.as_ref(),
                    );
                    match flip {
                        FlipKind::ImmediateMove(_) => match &top.r#move {
                            Move::BoxNow(service) if box_now_for_this_lap && !tick.past_pit_entry => {
                                let new_compound = service_compound_name(service);
                                let already_boxed_same_compound = self.urgent_box_lap
                                    == Some((tick.race.lap, tick.race.pit_stops))
                                    && new_compound
                                        == self.staged_setup.as_ref().and_then(setup_compound_name);
                                if !already_boxed_same_compound {
                                    let setup = setup_from_service(
                                        service, true, None, None, None, None, None,
                                    );
                                    let fallback_plans = box_now_plans(snap);
                                    self.urgent_box_lap =
                                        Some((tick.race.lap, tick.race.pit_stops));
                                    self.stop_requested = true;
                                    self.reissue_box = None;
                                    self.staged_setup = Some(setup.clone());
                                    let reason = if must_box {
                                        BoxReason::MustBox
                                    } else {
                                        BoxReason::Strategy
                                    };
                                    let speech = tick.strategy_calls.then(|| {
                                        self.speech(
                                            tick,
                                            StrategySpeechKind::BoxNow {
                                                compound: new_compound,
                                                reason,
                                            },
                                            CallPriority::Urgent,
                                            CallDeadline::PitEntryThisLap,
                                            vec![InvalidateTag::OurPitStop],
                                            Some(move_id),
                                        )
                                    });
                                    if tick.auto_prepare {
                                        events.push(ControllerEvent::PrepareAndSpeak {
                                            setup,
                                            fallback_plans,
                                            fuel_only: false,
                                            press_anyway: must_box,
                                            forbid_no_change: false,
                                            speech,
                                        });
                                        prepared_this_tick = true;
                                    } else if let Some(speech) = speech {
                                        events.push(ControllerEvent::Speak(speech));
                                    }
                                }
                            }
                            Move::StayOut => {
                                if self.stop_requested {
                                    self.urgent_box_lap = None;
                                    self.staged_setup = None;
                                    self.staged_stop_lap = None;
                                    self.cancelled_stop_lap =
                                        Some((tick.race.lap, tick.race.pit_stops));
                                    self.stop_requested = false;
                                    self.reissue_box = None;
                                    prepared_this_tick = true;
                                    let speech = tick.strategy_calls.then(|| {
                                        self.speech(
                                            tick,
                                            StrategySpeechKind::StayOut,
                                            CallPriority::Urgent,
                                            CallDeadline::PitEntryThisLap,
                                            vec![InvalidateTag::OurPitStop],
                                            Some(move_id),
                                        )
                                    });
                                    events.push(ControllerEvent::CancelStop { speech });
                                }
                            }
                            Move::StayOutSave { .. } => {
                                if self.stop_requested {
                                    self.urgent_box_lap = None;
                                    self.staged_setup = None;
                                    self.staged_stop_lap = None;
                                    self.cancelled_stop_lap =
                                        Some((tick.race.lap, tick.race.pit_stops));
                                    self.stop_requested = false;
                                    self.reissue_box = None;
                                    prepared_this_tick = true;
                                    let speech = tick.strategy_calls.then(|| {
                                        self.speech(
                                            tick,
                                            StrategySpeechKind::StayOut,
                                            CallPriority::Urgent,
                                            CallDeadline::PitEntryThisLap,
                                            vec![InvalidateTag::OurPitStop],
                                            Some(move_id),
                                        )
                                    });
                                    events.push(ControllerEvent::CancelStop { speech });
                                }
                            }
                            _ => {}
                        },
                        FlipKind::FollowsShift {
                            lap_median,
                            compound,
                        } => {
                            let valid_follows = top
                                .r#move
                                .stays_out()
                                .then_some(top.follows.as_ref())
                                .flatten()
                                .filter(|follows| {
                                    follows.share >= self.thresholds.follows_min_share
                                });
                            let approaching_in_window = valid_follows.filter(|follows| {
                                follows
                                    .lap_median
                                    .checked_sub(tick.race.lap)
                                    .is_some_and(|laps_until| {
                                        (1..=APPROACHING_WINDOW_MAX_LAPS).contains(&laps_until)
                                    })
                            });
                            // When a stop is already staged and a confirmed 3-restart shift lands
                            // on `tick.race.lap` (e.g. restart 3 from late lap N-1 publishing just
                            // after crossing S/F into lap N), refresh the staged pit menu and keep
                            // `staged_stop_lap` armed for Section 4b's lap-0 fallback instead of
                            // wiping staging.
                            let restage_in_window = approaching_in_window.or_else(|| {
                                (!tick.past_pit_entry)
                                    .then_some(valid_follows)
                                    .flatten()
                                    .filter(|follows| follows.lap_median == tick.race.lap)
                            });
                            if self.staged_stop_lap.is_some() {
                                if let Some(follows) = restage_in_window {
                                    // Refresh the staged pit menu to match the shifted stop/tyre action.
                                    let setup = approaching_setup(follows);
                                    self.staged_setup = Some(setup.clone());
                                    self.staged_stop_lap = Some(follows.lap_median);
                                    let speech = tick.strategy_calls.then(|| {
                                        self.speech(
                                            tick,
                                            StrategySpeechKind::StopShifted {
                                                lap_median,
                                                compound: follows_speech_compound(follows),
                                            },
                                            CallPriority::Normal,
                                            CallDeadline::AfterLaps(2),
                                            vec![InvalidateTag::OurPitStop],
                                            Some(move_id),
                                        )
                                    });
                                    if tick.auto_prepare {
                                        events.push(ControllerEvent::PrepareAndSpeak {
                                            setup,
                                            fallback_plans: Vec::new(),
                                            fuel_only: false,
                                            press_anyway: false,
                                            forbid_no_change: false,
                                            speech,
                                        });
                                        prepared_this_tick = true;
                                    } else if let Some(speech) = speech {
                                        events.push(ControllerEvent::Speak(speech));
                                    }
                                } else {
                                    // Stop moved out of the approaching window: clear stale staging.
                                    self.staged_stop_lap = None;
                                    self.staged_setup = None;
                                    if tick.strategy_calls {
                                        let display_compound = top.follows.as_ref().map_or_else(
                                            || (!compound.eq_ignore_ascii_case("keep")).then_some(compound),
                                            follows_speech_compound,
                                        );
                                        events.push(ControllerEvent::Speak(self.speech(
                                            tick,
                                            StrategySpeechKind::StopShifted {
                                                lap_median,
                                                compound: display_compound,
                                            },
                                            CallPriority::Normal,
                                            CallDeadline::AfterLaps(2),
                                            vec![InvalidateTag::OurPitStop],
                                            Some(move_id),
                                        )));
                                    }
                                }
                            } else if tick.strategy_calls && approaching_in_window.is_none() {
                                let display_compound = top.follows.as_ref().map_or_else(
                                    || (!compound.eq_ignore_ascii_case("keep")).then_some(compound),
                                    follows_speech_compound,
                                );
                                events.push(ControllerEvent::Speak(self.speech(
                                    tick,
                                    StrategySpeechKind::StopShifted {
                                        lap_median,
                                        compound: display_compound,
                                    },
                                    CallPriority::Normal,
                                    CallDeadline::AfterLaps(2),
                                    vec![InvalidateTag::OurPitStop],
                                    Some(move_id),
                                )));
                            }
                        }
                    }
                }
            }

            // Approaching-stop staging while staying out (1..=3 laps out, high share).
            // Skip while a stop is already armed (`stop_requested`) so an unsettled `StayOut`
            // snapshot cannot emit "Pit in N laps", overwrite the live pit menu, or clobber
            // `flip_tracker`'s box commitment before settled `StayOut` can emit `CancelStop`.
            // Also skip on the same lap a `BoxNow` was just cancelled to `StayOut` so a `Normal`
            // approaching call neither races `CancelStop` on `pit_lock` nor supersedes `"Stay out"`.
            if !prepared_this_tick
                && !self.stop_requested
                && self.cancelled_stop_lap != Some((tick.race.lap, tick.race.pit_stops))
                && top.r#move.stays_out()
                && let Some(follows) = &top.follows
            {
                let laps_until = follows.lap_median.saturating_sub(tick.race.lap);
                let in_window = (1..=APPROACHING_WINDOW_MAX_LAPS).contains(&laps_until)
                    && follows.share >= self.thresholds.follows_min_share;
                if in_window && self.staged_stop_lap.is_none() {
                    let setup = approaching_setup(follows);
                    self.staged_setup = Some(setup.clone());
                    self.staged_stop_lap = Some(follows.lap_median);
                    self.flip_tracker.commit(
                        Some(call_text(&top.r#move)),
                        top.leaves_on_wets,
                        Some(follows),
                    );
                    let speech = tick.strategy_calls.then(|| {
                        self.speech(
                            tick,
                            StrategySpeechKind::ApproachingStop {
                                laps_until,
                                compound: follows_speech_compound(follows),
                                staged: tick.auto_prepare,
                            },
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            Some(call_text(&top.r#move)),
                        )
                    });
                    if tick.auto_prepare {
                        events.push(ControllerEvent::PrepareAndSpeak {
                            setup,
                            fallback_plans: Vec::new(),
                            fuel_only: false,
                            press_anyway: false,
                            forbid_no_change: false,
                            speech,
                        });
                        prepared_this_tick = true;
                    } else if let Some(speech) = speech {
                        events.push(ControllerEvent::Speak(speech));
                    }
                }
            }
        }

        // 4b. Deterministic lap-0 staged-stop fallback:
        // First, if the latest valid stay-out snapshot (`>= flip_min_races`, even from lap N-1)
        // eliminated the projected stop or moved it past this lap (e.g., 1–2 lap drift below
        // `follows_min_lap_shift`), clear or advance `staged_stop_lap` silently instead of boxing
        // early — leaving `staged_setup` intact so unconfirmed single-root compound blips cannot
        // diverge from `flip_tracker.committed_follows` or the live pit menu (`FollowsShift` owns
        // confirmed compound/tyre updates).
        // Otherwise, hold until pit entry is approaching so a normal lap-N root has time to settle
        // before falling back to "box this lap".
        if self.staged_stop_lap == Some(tick.race.lap)
            && self.urgent_box_lap != Some((tick.race.lap, tick.race.pit_stops))
            && let Some(snap) = fresh_strategy
            && snap.races_simulated >= self.thresholds.flip_min_races
            && let Some(top) = snap.plans.first()
            && top.r#move.stays_out()
        {
            if let Some(follows) = &top.follows
                && follows.share >= self.thresholds.follows_min_share
            {
                if follows.lap_median > tick.race.lap {
                    self.staged_stop_lap = Some(follows.lap_median);
                }
            } else {
                self.staged_stop_lap = None;
                self.staged_setup = None;
            }
        }

        let fresh_stay_out_this_lap = fresh_strategy.is_some_and(|snap| {
            snap.root_lap == tick.race.lap
                && snap.plans.first().is_some_and(|p| p.r#move.stays_out())
        });
        let near_pit_entry = match tick.time_to_pit_entry_s {
            Some(secs) => secs <= LAP0_FALLBACK_PIT_ENTRY_S,
            None => tick
                .race
                .lap_fraction
                .is_none_or(|f| f >= LAP0_FALLBACK_MIN_LAP_FRACTION),
        };
        if !prepared_this_tick
            && !fresh_stay_out_this_lap
            && self.reissue_box != Some((tick.race.lap, tick.race.pit_stops))
            && near_pit_entry
            && !tick.past_pit_entry
            && self.staged_stop_lap == Some(tick.race.lap)
            && self.urgent_box_lap != Some((tick.race.lap, tick.race.pit_stops))
            && self.cancelled_stop_lap != Some((tick.race.lap, tick.race.pit_stops))
            && let Some(mut setup) = self.staged_setup.clone()
        {
            setup.for_this_lap = true;
            let compound = setup_compound_name(&setup);
            let committed_call = match compound.as_deref() {
                Some(c) => format!("box now: new {}", c.to_ascii_lowercase()),
                None => "box now: keep the tyres".into(),
            };
            let leaves_on_wets = compound
                .as_deref()
                .map(|c| super::Compound::from_name(c).wet);
            self.urgent_box_lap = Some((tick.race.lap, tick.race.pit_stops));
            self.stop_requested = true;
            self.reissue_box = None;
            self.staged_setup = Some(setup.clone());
            self.flip_tracker
                .commit(Some(committed_call), leaves_on_wets, None);
            let speech = tick.strategy_calls.then(|| {
                self.speech(
                    tick,
                    StrategySpeechKind::BoxNow {
                        compound,
                        reason: BoxReason::Strategy,
                    },
                    CallPriority::Urgent,
                    CallDeadline::PitEntryThisLap,
                    vec![InvalidateTag::OurPitStop],
                    None,
                )
            });
            if tick.auto_prepare {
                events.push(ControllerEvent::PrepareAndSpeak {
                    setup,
                    fallback_plans: Vec::new(),
                    fuel_only: false,
                    press_anyway: true,
                    forbid_no_change: false,
                    speech,
                });
                prepared_this_tick = true;
            } else if let Some(speech) = speech {
                events.push(ControllerEvent::Speak(speech));
            }
        }

        // 5. Post-stop fuel target & non-terminal damage calls run AFTER strategy snapshot calls
        // so same-tick `ApproachingStop` / `StopShifted` / `BoxNow` never overwrite them (they
        // defer cleanly until radio is free).
        let events_have_speech = |ev: &[ControllerEvent]| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    ControllerEvent::Speak(_)
                        | ControllerEvent::PrepareAndSpeak {
                            speech: Some(_),
                            ..
                        }
                        | ControllerEvent::CancelStop { speech: Some(_) }
                )
            })
        };

        // 5a. Pit-exit brief after a completed pit stop once radio is free (replacing cryptic
        // "automatic" jargon with actionable push/save verdict, margin, and nearest rival <= 5 s).
        // Hold briefly until `fresh_strategy` arrives (worker clears published state on pit
        // completion) with enough races for `FuelSaveTracker` to act on, so non-final stints never
        // misread a flag-relative margin as "fuel is tight" and the brief and tracker agree. The
        // timeout only covers having no snapshot: one that exists soon gets its races.
        if let Some((new_stint, had_prev_order)) = self.pending_post_stop_stint {
            let has_speech_now = tick.speech_pending || events_have_speech(&events);
            let started_at = *self
                .pending_post_stop_at_s
                .get_or_insert(tick.race.session_time_s);
            let waited_s = (tick.race.session_time_s - started_at).max(0.0);
            let timed_out = waited_s >= PIT_EXIT_BRIEF_WAIT_S;
            let needs_final_stint_snap =
                tick.orders.final_stint_fuel.is_some() && fresh_strategy.is_none();
            let waiting_for_strategy = fresh_strategy.map_or(!timed_out, |s| {
                s.races_simulated < super::fuel_tracker::MIN_ROOT_RACES
            });
            if !has_speech_now && !needs_final_stint_snap && !waiting_for_strategy {
                let plain_stay = fresh_strategy
                    .and_then(|s| s.plans.iter().find(|p| matches!(p.r#move, Move::StayOut)));
                let is_final_stint =
                    super::fuel_tracker::active_stay_plan(&tick.orders, fresh_strategy)
                        .is_some_and(super::fuel_tracker::plan_reaches_flag);
                let new_target = tick.orders.resolve_stint_target(new_stint, is_final_stint);
                let max_save_pct = match new_target {
                    super::orders::StintFuelTarget::Auto { max_save_pct } => max_save_pct,
                    _ => None,
                };
                // Only a save `FuelSaveTracker` would offer may change the brief.
                let winning_advisory = (tick.auto_fuel_saving
                    != crate::config::AutoFuelSaving::Off
                    && !self
                        .fuel_tracker
                        .stays_quiet_in(new_stint, tick.orders.accept_save_plan))
                    .then(|| fresh_strategy.and_then(|s| s.advisory_save.as_ref()))
                    .flatten()
                    .filter(|p| {
                        p.held_for > 0
                            && p.expected.p_dry <= super::fuel_tracker::MAX_P_DRY_GATE
                            && super::fuel_tracker::offer_gain_clears(p.lead_over_next)
                            && matches!(
                                &p.r#move,
                                Move::StayOutSave { goal, plan }
                                    if !super::fuel_tracker::goal_blocked_by_push(
                                        &tick.orders,
                                        new_stint,
                                        tick.race.lap.max(1),
                                        tick.race
                                            .lap
                                            .saturating_sub(tick.race.stint_start_lap.max(1))
                                            .saturating_add(1),
                                        *goal,
                                    ) && super::fuel_tracker::usable_save_pct(
                                        plan,
                                        new_stint,
                                        max_save_pct,
                                        tick.fuel_profile.as_ref(),
                                    )
                                    .is_some()
                            )
                    });
                let advisory_skips_splash = winning_advisory.is_some_and(|p| {
                    matches!(
                        p.r#move,
                        Move::StayOutSave {
                            goal: SaveGoal::SkipFinalSplash,
                            ..
                        }
                    )
                });
                let advisory_non_final_save = winning_advisory.is_some() && !advisory_skips_splash;
                // Flag-relative `live_margin_laps` is only meaningful on the final stint (or when
                // a winning feasible `SkipFinalSplash` advisory can stretch this stint to the
                // flag); on non-final stints of a multi-stop race it is a huge negative deficit.
                let margin_laps = if is_final_stint || advisory_skips_splash {
                    tick.live_margin_laps.or(tick.push_margin_laps_to_target)
                } else if fresh_strategy.is_none() {
                    tick.live_margin_laps
                        .or(tick.push_margin_laps_to_target)
                        .filter(|m| m.is_finite() && *m >= -2.0)
                } else {
                    None
                };
                let active_save_pct = fresh_strategy.and_then(|s| {
                    let from_plan = |p: &PlanSummary| match &p.r#move {
                        Move::StayOutSave { plan, .. } => {
                            let pct = plan.save_pct_for(new_stint);
                            (pct.is_finite() && pct > 0.1).then_some(pct)
                        }
                        _ => None,
                    };
                    if tick.orders.accept_save_plan {
                        if let Some(pct) =
                            super::fuel_tracker::find_accepted_save_plan(s).and_then(from_plan)
                        {
                            return Some(pct);
                        }
                        return s
                            .advisory_save
                            .as_ref()
                            .filter(|p| {
                                p.expected.p_dry <= super::fuel_tracker::MAX_P_DRY_GATE
                                    && match p.r#move {
                                        Move::StayOutSave { goal, .. }
                                            if super::fuel_tracker::goal_blocked_by_push(
                                                &tick.orders,
                                                new_stint,
                                                tick.race.lap.max(1),
                                                tick.race
                                                    .lap
                                                    .saturating_sub(
                                                        tick.race.stint_start_lap.max(1),
                                                    )
                                                    .saturating_add(1),
                                                goal,
                                            ) =>
                                        {
                                            false
                                        }
                                        Move::StayOutSave {
                                            goal:
                                                SaveGoal::CutStopAcrossRace
                                                | SaveGoal::SkipFinalSplash,
                                            ..
                                        } => plain_stay.is_none_or(|st| {
                                            st.expected.stops_mean - p.expected.stops_mean
                                                >= super::fuel_tracker::ACCEPT_SAVE_MIN_STOPS_CUT
                                        }),
                                        Move::StayOutSave {
                                            goal: SaveGoal::BridgeToEvent,
                                            ..
                                        } => p.held_for > 0,
                                        _ => false,
                                    }
                            })
                            .and_then(from_plan);
                    }
                    s.plans.first().and_then(from_plan)
                });
                let close_rival = pick_close_rival(
                    tick.close_rival_ahead.as_ref(),
                    tick.close_rival_behind.as_ref(),
                );
                // When a winning non-final save advisory (`CutStopAcrossRace`/`BridgeToEvent`) is
                // about to be spoken by `FuelSaveTracker` under an `Auto` target without an
                // already-adopted save, suppress a contradictory `"free to push"` pit-exit brief.
                let defer_push_to_advisory = advisory_non_final_save
                    && self.clean_green_laps_completed
                        >= super::fuel_tracker::MIN_GREEN_LAPS_INITIATE
                    && matches!(new_target, super::orders::StintFuelTarget::Auto { .. })
                    && active_save_pct.is_none();
                let would_have_brief_content = had_prev_order
                    || new_target != super::orders::StintFuelTarget::default()
                    || margin_laps.is_some()
                    || advisory_skips_splash
                    || close_rival.is_some()
                    || active_save_pct.is_some();
                let has_brief_content = !defer_push_to_advisory && would_have_brief_content;
                // One root isn't enough for `FuelSaveTracker` to offer the save, so keep a
                // non-empty brief until the next root confirms the save or releases the brief.
                let awaiting_confirmation = defer_push_to_advisory
                    && would_have_brief_content
                    && winning_advisory
                        .is_some_and(|p| p.held_for < super::fuel_tracker::MIN_RESTARTS_INITIATE);
                // Otherwise always consume the pending pit-exit brief once hold conditions pass
                // (with or without brief content) so an empty non-final exit cannot fire a stale
                // "Pit exit:" call many laps later when a rival eventually closes within 5 s.
                if !awaiting_confirmation {
                    self.pending_post_stop_stint = None;
                    self.pending_post_stop_at_s = None;
                }
                if !has_brief_content {
                    if !awaiting_confirmation {
                        self.announced_post_stop_stint = Some(new_stint);
                    }
                } else {
                    if self.announced_post_stop_stint != Some(new_stint) {
                        self.announced_post_stop_stint = Some(new_stint);
                        let action = match new_target {
                            super::orders::StintFuelTarget::Push => {
                                PitExitFuelAction::Push { explicit_order: true }
                            }
                            super::orders::StintFuelTarget::SavePct(pct) => {
                                PitExitFuelAction::SavePct {
                                    pct,
                                    explicit_order: true,
                                }
                            }
                            super::orders::StintFuelTarget::TargetBurn(burn) => {
                                PitExitFuelAction::TargetBurn(burn)
                            }
                            super::orders::StintFuelTarget::Auto { .. } => {
                                if let Some(pct) = active_save_pct {
                                    PitExitFuelAction::SavePct {
                                        pct,
                                        explicit_order: false,
                                    }
                                } else if advisory_skips_splash
                                    || margin_laps.is_some_and(|m| m.is_finite() && m < 0.0)
                                {
                                    PitExitFuelAction::ManageFuel
                                } else {
                                    PitExitFuelAction::Push {
                                        explicit_order: false,
                                    }
                                }
                            }
                        };
                        if tick.strategy_calls {
                            events.push(ControllerEvent::Speak(
                                self.speech(
                                    tick,
                                    StrategySpeechKind::PitExitBrief {
                                        stint: new_stint,
                                        action,
                                        margin_laps,
                                        close_rival,
                                    },
                                    CallPriority::Normal,
                                    CallDeadline::AfterLaps(2),
                                    vec![InvalidateTag::OurPitStop],
                                    None,
                                )
                                .with_one_shot(OneShotCallTag::PitExitBrief { stint: new_stint }),
                            ));
                        }
                    }
                }
            }
        }

        let has_speech_before_damage = tick.speech_pending || events_have_speech(&events);
        let mut emitted_suspension_this_tick = false;

        // 5b. Moderate suspension damage (staying out): report without forcing a pit stop.
        if !has_speech_before_damage
            && tick.race.suspension_damage >= MODERATE_SUSPENSION_DAMAGE
            && tick.race.suspension_damage < CATASTROPHIC_SUSPENSION_DAMAGE
        {
            let pct = (tick.race.suspension_damage * 100.0).round() as u32;
            if self
                .reported_suspension_pct
                .is_none_or(|prev| pct >= prev.saturating_add(5))
            {
                self.reported_suspension_pct = Some(pct);
                emitted_suspension_this_tick = true;
                if tick.strategy_calls {
                    events.push(ControllerEvent::Speak(self.speech(
                        tick,
                        StrategySpeechKind::SuspensionDamage { pct },
                        CallPriority::Normal,
                        CallDeadline::AfterLaps(1),
                        vec![InvalidateTag::OurPitStop],
                        None,
                    )));
                }
            }
        }

        // 5c. Heavy bodywork or aero damage (staying out): report once per worsening step.
        // When `body_damage >= 2` arrives with `aero_damage < 3%`, wait `AERO_DAMAGE_WAIT_S` (2 s)
        // for LMU's REST aero-damage poll: speak immediately if aero jumps >= 3%, or report
        // "contact, no aero damage" once the wait elapses with 0% aero.
        if tick.race.body_damage >= HEAVY_BODY_DAMAGE_THRESHOLD
            || tick.race.aero_damage >= HEAVY_AERO_DAMAGE_THRESHOLD
        {
            let aero_pct = (tick.race.aero_damage * 100.0).round() as u32;
            let kept_aero = if tick.race.aero_damage_known {
                aero_pct
            } else {
                self.reported_body_damage
                    .map_or(aero_pct, |(_, prev_aero)| prev_aero.max(aero_pct))
            };
            let worse = self.reported_body_damage.is_none_or(|(prev_body, prev_aero)| {
                tick.race.body_damage > prev_body || aero_pct >= prev_aero.saturating_add(3)
            });
            let aero_worsened = tick.race.aero_damage >= HEAVY_AERO_DAMAGE_THRESHOLD
                && self
                    .reported_body_damage
                    .is_none_or(|(_, prev_aero)| aero_pct >= prev_aero.saturating_add(3));
            if worse {
                if emitted_suspension_this_tick {
                    self.reported_body_damage = Some((tick.race.body_damage, kept_aero));
                    self.pending_body_damage_at_s = None;
                } else if aero_worsened {
                    if !has_speech_before_damage {
                        self.reported_body_damage = Some((tick.race.body_damage, aero_pct));
                        self.pending_body_damage_at_s = None;
                        if tick.strategy_calls {
                            events.push(ControllerEvent::Speak(self.speech(
                                tick,
                                StrategySpeechKind::BodyworkDamage {
                                    body_damage: tick.race.body_damage,
                                    aero_pct,
                                    aero_confirmed_zero: false,
                                },
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(1),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )));
                        }
                    }
                } else {
                    let now_s = tick.race.session_time_s;
                    let started_s = match self.pending_body_damage_at_s {
                        Some(t) if now_s >= t => t,
                        _ => {
                            self.pending_body_damage_at_s = Some(now_s);
                            now_s
                        }
                    };
                    if now_s - started_s >= AERO_DAMAGE_WAIT_S && !has_speech_before_damage {
                        self.reported_body_damage = Some((tick.race.body_damage, kept_aero));
                        self.pending_body_damage_at_s = None;
                        if tick.strategy_calls {
                            events.push(ControllerEvent::Speak(self.speech(
                                tick,
                                StrategySpeechKind::BodyworkDamage {
                                    body_damage: tick.race.body_damage,
                                    aero_pct,
                                    aero_confirmed_zero: aero_pct == 0 && tick.race.aero_damage_known,
                                },
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(1),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )));
                        }
                    }
                }
            } else {
                self.pending_body_damage_at_s = None;
            }
        } else {
            self.pending_body_damage_at_s = None;
        }

        // 6. Lap-end ToFinish fuel top-up while a stop is staged (no duplicate speech).
        if !prepared_this_tick
            && lap_ended
            && tick.auto_prepare
            && let Some(staged) = self.staged_setup.clone()
            && staged.fuel_mode == PitFuelMode::ToFinish
        {
            let mut topup = staged;
            topup.for_this_lap = false;
            events.push(ControllerEvent::PrepareAndSpeak {
                setup: topup,
                fallback_plans: Vec::new(),
                fuel_only: true,
                press_anyway: false,
                forbid_no_change: false,
                speech: None,
            });
        }

        // 7. Closed-loop fuel/VE saving tracker (runs alongside PulseTracker; suppresses
        // FuelMarginTight while active). When any strategy speech call (`Urgent` or `Normal`,
        // such as `BoxNow`, `CancelStop`, `ApproachingStop`, `StopShifted`, or `SuspensionDamage`)
        // was emitted on this tick or is still in flight / waiting unstarted (`tick.speech_pending`):
        // defer the tracker so neither the existing strategy speech call nor a one-shot fuel-saving
        // transition (`AutoInitiate`, `Proposed`, `TargetBanked`, `Aborted`) is raced, dropped, or
        // swallowed.
        let has_strategy_speech = events.iter().any(|e| {
            matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(_),
                    ..
                } | ControllerEvent::CancelStop { speech: Some(_) }
                    | ControllerEvent::Speak(_)
            )
        });
        let speech_busy = has_strategy_speech || tick.speech_pending;
        let box_now_leads = fresh_strategy
            .and_then(|s| s.plans.first())
            .is_some_and(|p| matches!(p.r#move, Move::BoxNow(_)));
        if !speech_busy {
            self.run_fuel_tracker(tick, fresh_strategy, &mut events);
        }

        // 5d. Opening race-plan brief (once per race around lap 3..=6, pit-stop races only):
        // runs after `FuelSaveTracker` so it never blocks an immediate `AutoInitiate` on lap 4+
        // and never contradicts an already-active saving stint.
        let has_speech_after_fuel = tick.speech_pending || events_have_speech(&events);
        if !has_speech_after_fuel
            && !self.announced_race_plan
            && !self.fuel_tracker.is_active()
            && !self.stop_requested
            && !box_now_leads
            && tick.race.pit_stops == 0
            && (RACE_PLAN_BRIEF_MIN_LAP..=RACE_PLAN_BRIEF_MAX_LAP).contains(&tick.race.lap)
            && let Some(snap) = fresh_strategy
            && snap.races_simulated >= self.thresholds.flip_min_races
            && let Some(stay) = snap
                .plans
                .iter()
                .find(|p| matches!(p.r#move, Move::StayOut))
                .or_else(|| snap.plans.iter().find(|p| p.r#move.stays_out()))
            && stay.expected.stops_mean >= 0.5
        {
            self.announced_race_plan = true;
            let stops = stay.expected.stops_mean.round().max(1.0) as u32;
            let first_stop_lap = stay
                .follows
                .as_ref()
                .filter(|f| f.share >= 0.5)
                .map(|f| f.lap_median);
            let save_option = snap.advisory_save.as_ref().and_then(|adv| {
                let Move::StayOutSave { goal, plan } = &adv.r#move else {
                    return None;
                };
                if tick.auto_fuel_saving == AutoFuelSaving::Off
                    || self
                        .fuel_tracker
                        .stays_quiet_in(1, tick.orders.accept_save_plan)
                    || super::fuel_tracker::goal_blocked_by_push(
                        &tick.orders,
                        1,
                        tick.race.lap.max(1),
                        tick.race.lap.max(1),
                        *goal,
                    )
                    || !matches!(
                        goal,
                        SaveGoal::CutStopAcrossRace | SaveGoal::SkipFinalSplash
                    )
                    || adv.expected.p_dry > super::fuel_tracker::MAX_P_DRY_GATE
                    || stay.expected.stops_mean - adv.expected.stops_mean < 0.5
                    || (adv.held_for == 0
                        && !adv
                            .lead_over_next
                            .is_some_and(|l| l.time_s_mean >= 0.0 || l.pos_mean >= 0.0))
                {
                    return None;
                }
                let pct = plan.save_pct_for(1);
                (pct.is_finite() && pct > 0.1).then_some((pct, adv.expected.stops_mean))
            });
            if let Some((pct, adv_stops)) = save_option {
                self.fuel_tracker.note_offered_save_plan(adv_stops, pct);
            }
            if tick.strategy_calls {
                events.push(ControllerEvent::Speak(
                    self.speech(
                        tick,
                        StrategySpeechKind::RacePlanBrief {
                            stops,
                            first_stop_lap,
                            save_option_pct: save_option.map(|(pct, _)| pct),
                        },
                        CallPriority::Normal,
                        CallDeadline::AfterLaps(2),
                        vec![InvalidateTag::OurPitStop],
                        None,
                    )
                    .with_one_shot(OneShotCallTag::RacePlanBrief),
                ));
            }
        }

        events
    }

    fn run_fuel_tracker(
        &mut self,
        tick: &ControllerTick,
        fresh_strategy: Option<&StrategySnapshot>,
        events: &mut Vec<ControllerEvent>,
    ) {
        let mode = if tick.strategy_calls {
            tick.auto_fuel_saving
        } else {
            AutoFuelSaving::Off
        };
        let speak_fuel = tick.strategy_calls;
        let ft_tick = FuelTrackerTick {
            epoch: tick.epoch,
            lap: tick.race.lap,
            stint_start_lap: tick.race.stint_start_lap.max(1),
            pit_stops: tick.race.pit_stops,
            in_pit_lane: tick.race.in_pit_lane,
            finished_or_retired: tick.race.finished_or_retired,
            clean_green_laps_completed: self.clean_green_laps_completed,
            mode,
            strategy: fresh_strategy,
            orders: &tick.orders,
            profile: tick.fuel_profile.as_ref(),
            capabilities: tick.fuel_capabilities.as_ref(),
            short_shift: tick.short_shift.as_ref(),
            base_push_burn: tick.base_push_burn,
            uses_energy: tick.uses_energy,
            push_margin_laps_to_target: tick.push_margin_laps_to_target,
            fuel_left: tick.live_fuel_left,
            lap_fraction: tick.race.lap_fraction,
            laps_to_flag: tick.laps_to_flag,
            last_lap: tick.last_lap_feedback,
            last_completed_lap: tick.last_completed_lap,
            rival_behind_s: tick.rival_behind_s,
        };
        for event in self.fuel_tracker.tick(&ft_tick) {
            match event {
                FuelSaveEvent::AutoInitiate { cue } => {
                    events.push(ControllerEvent::SetAutoSaveAdopted(true));
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(cue)),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::Proposed { cue } => {
                    if speak_fuel {
                        let stint = cue.stint;
                        events.push(ControllerEvent::Speak(
                            self.speech(
                                tick,
                                StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Propose(cue)),
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(2),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )
                            .with_one_shot(OneShotCallTag::FuelProposed { stint }),
                        ));
                    }
                }
                FuelSaveEvent::OnTarget { cue } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OnTarget(cue)),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(1),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::OverSavingEaseOff { cue } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OverSavingEaseOff(
                                cue,
                            )),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::OverSavingDropZone { cue } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OverSavingDropZone(
                                cue,
                            )),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::UnderSavingTrying { cue } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::UnderSavingTrying(
                                cue,
                            )),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::SilentIgnoreNudge { cue } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::SilentIgnoreNudge(
                                cue,
                            )),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::AutoBackoff { stint } => {
                    events.push(ControllerEvent::BackoffStintToPush { stint });
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::SilentIgnoreBackoff),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::TargetBanked {
                    stint,
                    clear_adoption,
                } => {
                    if clear_adoption {
                        events.push(ControllerEvent::SetAutoSaveAdopted(false));
                    }
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(
                            self.speech(
                                tick,
                                StrategySpeechKind::FuelSave(FuelSaveSpeechKind::TargetBanked),
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(2),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )
                            .with_one_shot(OneShotCallTag::FuelTargetBanked { stint }),
                        ));
                    }
                }
                FuelSaveEvent::Aborted {
                    stint,
                    clear_adoption,
                } => {
                    if clear_adoption {
                        events.push(ControllerEvent::CallOffSave);
                    }
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(
                            self.speech(
                                tick,
                                StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Aborted),
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(2),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )
                            .with_one_shot(OneShotCallTag::FuelAborted { stint }),
                        ));
                    }
                }
                FuelSaveEvent::OrderConflict { cue, .. } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OrderConflict(cue)),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(2),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::ProgressUpdate {
                    cue,
                    actual_save_pct,
                    margin_laps,
                    push_from_lap,
                } => {
                    if speak_fuel {
                        events.push(ControllerEvent::Speak(self.speech(
                            tick,
                            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::ProgressUpdate {
                                cue,
                                actual_save_pct,
                                margin_laps,
                                push_from_lap,
                            }),
                            CallPriority::Normal,
                            CallDeadline::AfterLaps(1),
                            vec![InvalidateTag::OurPitStop],
                            None,
                        )));
                    }
                }
                FuelSaveEvent::WeakSaveOrder {
                    active_save_pct,
                    order_stops_mean,
                    offered_stops_mean,
                } => {
                    if speak_fuel {
                        let stint = tick.race.pit_stops.saturating_add(1);
                        events.push(ControllerEvent::Speak(
                            self.speech(
                                tick,
                                StrategySpeechKind::FuelSave(FuelSaveSpeechKind::WeakSaveOrder {
                                    active_save_pct,
                                    order_stops_mean,
                                    offered_stops_mean,
                                }),
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(2),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )
                            .with_one_shot(OneShotCallTag::WeakSaveOrder { stint }),
                        ));
                    }
                }
                FuelSaveEvent::PhaseTransition { lap, next_cue } => {
                    if speak_fuel {
                        let stint = tick.race.pit_stops.saturating_add(1);
                        events.push(ControllerEvent::Speak(
                            self.speech(
                                tick,
                                StrategySpeechKind::FuelSave(FuelSaveSpeechKind::PhaseTransition {
                                    lap,
                                    next_cue,
                                }),
                                CallPriority::Normal,
                                CallDeadline::AfterLaps(2),
                                vec![InvalidateTag::OurPitStop],
                                None,
                            )
                            .with_one_shot(OneShotCallTag::FuelPhaseTransition { stint }),
                        ));
                    }
                }
                FuelSaveEvent::SyncAdoption(adopted) => {
                    events.push(ControllerEvent::SetAutoSaveAdopted(adopted));
                }
            }
        }
    }

    fn speech(
        &self,
        tick: &ControllerTick,
        kind: StrategySpeechKind,
        priority: CallPriority,
        deadline: CallDeadline,
        invalidate_when: Vec<InvalidateTag>,
        strategy_move_id: Option<String>,
    ) -> StrategySpeech {
        StrategySpeech {
            kind,
            priority,
            deadline,
            invalidate_when,
            strategy_move_id,
            baseline: CallCheckState {
                lap: tick.race.lap,
                under_fcy: tick.race.under_fcy,
                pit_stops: tick.race.pit_stops,
                wetness_step: tick.wetness_step,
                rain_level: tick.rain_level,
            },
            baseline_session_time_s: tick.race.session_time_s,
            epoch: tick.epoch,
            lang: tick.lang.clone(),
            time_to_pit_entry_s: tick.time_to_pit_entry_s,
            one_shot_tag: None,
        }
    }
}

fn pick_close_rival(
    ahead: Option<&(String, f64)>,
    behind: Option<&(String, f64)>,
) -> Option<CloseRival> {
    let valid = |entry: Option<&(String, f64)>, is_ahead: bool| {
        entry.and_then(|(name, gap)| {
            (!name.trim().is_empty()
                && gap.is_finite()
                && *gap >= 0.0
                && *gap <= PIT_EXIT_CLOSE_RIVAL_S)
                .then(|| CloseRival {
                    name: name.clone(),
                    gap_s: *gap,
                    ahead: is_ahead,
                })
        })
    };
    match (valid(ahead, true), valid(behind, false)) {
        (Some(a), Some(b)) => {
            if b.gap_s <= a.gap_s {
                Some(b)
            } else {
                Some(a)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn is_japanese(lang: &str) -> bool {
    lang.eq_ignore_ascii_case("ja") || lang.to_ascii_lowercase().starts_with("ja-")
}

/// True for the 21 Bono locales that use a comma decimal separator (all supported languages except
/// `en`, `ja`, `ko`, and `zh`).
fn uses_comma_decimal(lang: &str) -> bool {
    let primary = lang.split(['-', '_']).next().unwrap_or(lang);
    !matches!(
        primary.to_ascii_lowercase().as_str(),
        "en" | "ja" | "ko" | "zh"
    )
}

fn format_decimal_for_tts(raw: String, lang: &str) -> String {
    if uses_comma_decimal(lang) {
        raw.replace('.', ",")
    } else {
        raw
    }
}

/// Maps standard tyre compound names to localized spoken words across all 25 languages via
/// `i18n/intl.json` (preventing English compound names in Spanish/French/Japanese TTS fallbacks).
fn localize_compound_for_tts(compound: &str, lang: &str) -> String {
    let lower = compound.trim().to_ascii_lowercase();
    match lower.as_str() {
        "soft" | "softs" => t!("radio.compound_soft": lang).to_owned(),
        "medium" | "mediums" => t!("radio.compound_medium": lang).to_owned(),
        "hard" | "hards" => t!("radio.compound_hard": lang).to_owned(),
        "wet" | "wets" | "rain" => t!("radio.compound_wet": lang).to_owned(),
        "inter" | "intermediate" | "intermediates" => t!("radio.compound_inter": lang).to_owned(),
        _ if !is_japanese(lang) => compound.to_owned(),
        _ if !compound.contains(|c: char| c.is_ascii_alphabetic()) => compound.to_owned(),
        _ => "新しい".into(),
    }
}

/// Formats failed pit-menu field names for TTS; in Japanese maps known ASCII field tokens to
/// Japanese (or returns `None` so caller falls back to `radio.pit_menu_incomplete` rather than
/// spelling out Latin letters).
fn localize_pit_fields_for_tts(fields: &[String], lang: &str) -> Option<String> {
    if !is_japanese(lang) {
        return Some(fields.join(", "));
    }
    let mut mapped = Vec::with_capacity(fields.len());
    for field in fields {
        let lower = field.trim().to_ascii_lowercase();
        let ja = match lower.as_str() {
            "fuel" => "燃料",
            "virtual_energy" | "virtual energy" | "energy" => "バーチャルエネルギー",
            "tyres" | "tires" => "タイヤ",
            "front_tyres" | "front tyres" | "front_tires" | "front tires" => "フロントタイヤ",
            "rear_tyres" | "rear tyres" | "rear_tires" | "rear tires" => "リアタイヤ",
            "repair" | "damage" => "修復",
            "driver" => "ドライバー",
            _ if !field.contains(|c: char| c.is_ascii_alphabetic()) => field.as_str(),
            _ => return None,
        };
        mapped.push(ja);
    }
    Some(mapped.join("、"))
}

fn fmt_pct_for_tts(pct: f64, lang: &str) -> String {
    let rounded = (pct * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("{:.0}", rounded.round())
    } else {
        format_decimal_for_tts(format!("{rounded:.1}"), lang)
    }
}

fn fmt_decimal_1_for_tts(v: f64, lang: &str) -> String {
    format_decimal_for_tts(format!("{v:.1}"), lang)
}

fn fmt_decimal_2_for_tts(v: f64, lang: &str) -> String {
    format_decimal_for_tts(format!("{v:.2}"), lang)
}

/// Unmapped telemetry braking-zone indices (`"braking zone N"`) skip flat-out corners and do not
/// correspond to official circuit turn numbers — never relabel them as `"Turn N"`.
fn is_unnamed_braking_zone(z: &ZoneCue) -> bool {
    let trimmed = z.name.trim();
    trimmed.is_empty() || trimmed.to_ascii_lowercase().starts_with("braking zone ")
}

fn parse_leading_turn_prefix(name: &str) -> Option<(u32, &str)> {
    let trimmed = name.trim();
    let rest = if let Some(after) = trimmed
        .strip_prefix('T')
        .or_else(|| trimmed.strip_prefix('t'))
    {
        if after.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            after
        } else {
            let lower = trimmed.to_ascii_lowercase();
            let tail_len = lower.strip_prefix("turn ")?.len();
            &trimmed[trimmed.len() - tail_len..]
        }
    } else {
        return None;
    };
    let rest = rest.trim_start();
    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    let tail = &rest[digit_len..];
    if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
        return None;
    }
    let num: u32 = rest[..digit_len].parse().ok()?;
    Some((num, tail.trim()))
}

fn localize_zone_name(z: &ZoneCue, lang: &str) -> Option<String> {
    if is_unnamed_braking_zone(z) {
        return None;
    }
    if is_japanese(lang) {
        if !z.name.contains(|c: char| c.is_ascii_alphabetic()) {
            return Some(z.name.clone());
        }
        return Some(t!("radio.fuel_save_turn": lang, n = z.turn_index));
    }
    if let Some((num, tail)) = parse_leading_turn_prefix(&z.name) {
        let turn = t!("radio.fuel_save_turn": lang, n = num);
        return Some(if tail.is_empty() {
            turn
        } else {
            format!("{turn} {tail}")
        });
    }
    Some(z.name.trim().to_owned())
}

fn localize_zones_for_tts(zones: &[ZoneCue], lang: &str) -> Option<String> {
    let parts: Vec<String> = zones
        .iter()
        .filter_map(|z| {
            let label = localize_zone_name(z, lang)?;
            let meters = format!("{:.0}", z.lift_m);
            Some(t!("radio.fuel_save_zone_lift": lang, zone = label, meters = meters))
        })
        .take(3)
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(if is_japanese(lang) {
        parts.join("、")
    } else {
        parts.join(", ")
    })
}

fn append_fuel_cue_suffixes(base: String, cue: &FuelSaveCue, lang: &str) -> String {
    let mut out = base;
    if cue.motor_map_step_up {
        out.push(' ');
        out.push_str(t!("radio.fuel_save_motor_map_suffix": lang));
    }
    if let Some(rpm) = cue.short_shift_rpm {
        out.push(' ');
        out.push_str(&t!("radio.fuel_save_short_shift_suffix": lang, rpm = rpm));
    }
    out
}

fn fuel_save_fallback_text(kind: &FuelSaveSpeechKind, lang: &str) -> String {
    match kind {
        FuelSaveSpeechKind::Initiate(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            if matches!(cue.phase_hint, Some(PhaseCueHint::PushForNow)) {
                return t!("radio.fuel_save_push_then_save": lang, pct = pct);
            }
            let mut base = match localize_zones_for_tts(&cue.zones, lang) {
                Some(zones) => t!("radio.fuel_save_initiate": lang, pct = pct, zones = zones),
                None => t!("radio.fuel_save_initiate_no_zones": lang, pct = pct),
            };
            if let Some(PhaseCueHint::UntilLap(lap)) = cue.phase_hint {
                base.push(' ');
                base.push_str(&t!("radio.fuel_save_until_lap_suffix": lang, lap = lap));
            }
            append_fuel_cue_suffixes(base, cue, lang)
        }
        FuelSaveSpeechKind::Propose(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            let mut base = t!("radio.fuel_save_propose": lang, pct = pct);
            match cue.phase_hint {
                Some(PhaseCueHint::PushForNow) => {
                    base.push(' ');
                    base.push_str(&t!("radio.fuel_save_push_then_save": lang, pct = pct));
                }
                Some(PhaseCueHint::UntilLap(lap)) => {
                    base.push(' ');
                    base.push_str(&t!("radio.fuel_save_until_lap_suffix": lang, lap = lap));
                }
                None => {}
            }
            base
        }
        FuelSaveSpeechKind::PhaseTransition { lap, next_cue } => match next_cue {
            None => t!("radio.fuel_save_phase_push": lang, lap = lap),
            Some(cue) => {
                let pct = fmt_pct_for_tts(cue.save_pct, lang);
                let mut base = match localize_zones_for_tts(&cue.zones, lang) {
                    Some(zones) => {
                        t!("radio.fuel_save_phase_save": lang, lap = lap, pct = pct, zones = zones)
                    }
                    None => t!("radio.fuel_save_phase_save_no_zones": lang, lap = lap, pct = pct),
                };
                if let Some(PhaseCueHint::UntilLap(until)) = cue.phase_hint {
                    base.push(' ');
                    base.push_str(&t!("radio.fuel_save_until_lap_suffix": lang, lap = until));
                }
                append_fuel_cue_suffixes(base, cue, lang)
            }
        },
        FuelSaveSpeechKind::OnTarget(_) => t!("radio.fuel_save_on_target": lang).to_owned(),
        FuelSaveSpeechKind::OverSavingEaseOff(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            t!("radio.fuel_save_over_saving": lang, pct = pct)
        }
        FuelSaveSpeechKind::OverSavingDropZone(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            match localize_zones_for_tts(&cue.zones, lang) {
                Some(zones) => t!("radio.fuel_save_drop_zone": lang, pct = pct, zones = zones),
                None => t!("radio.fuel_save_drop_zone_no_zones": lang, pct = pct),
            }
        }
        FuelSaveSpeechKind::UnderSavingTrying(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            let base = match localize_zones_for_tts(&cue.zones, lang) {
                Some(zones) => t!("radio.fuel_save_under_saving": lang, pct = pct, zones = zones),
                None => t!("radio.fuel_save_under_saving_no_zones": lang, pct = pct),
            };
            append_fuel_cue_suffixes(base, cue, lang)
        }
        FuelSaveSpeechKind::SilentIgnoreNudge(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            t!("radio.fuel_save_silent_nudge": lang, pct = pct)
        }
        FuelSaveSpeechKind::SilentIgnoreBackoff => {
            t!("radio.fuel_save_silent_backoff": lang).to_owned()
        }
        FuelSaveSpeechKind::TargetBanked => t!("radio.fuel_save_target_banked": lang).to_owned(),
        FuelSaveSpeechKind::Aborted => t!("radio.fuel_save_aborted": lang).to_owned(),
        FuelSaveSpeechKind::OrderConflict(cue) => {
            let pct = fmt_pct_for_tts(cue.save_pct, lang);
            t!("radio.fuel_save_order_conflict": lang, pct = pct)
        }
        FuelSaveSpeechKind::ProgressUpdate {
            cue,
            actual_save_pct,
            margin_laps,
            push_from_lap,
        } => {
            let actual = fmt_pct_for_tts(*actual_save_pct, lang);
            let target = fmt_pct_for_tts(cue.save_pct, lang);
            let mut out = if let Some(m) = margin_laps.filter(|m| m.is_finite() && *m >= 0.05) {
                let margin = fmt_decimal_1_for_tts(m, lang);
                t!(
                    "radio.fuel_save_progress_margin": lang,
                    actual = actual,
                    target = target,
                    margin = margin
                )
            } else {
                t!(
                    "radio.fuel_save_progress": lang,
                    actual = actual,
                    target = target
                )
            };
            if let Some(lap) = push_from_lap {
                out.push(' ');
                out.push_str(&t!("radio.fuel_save_push_from_lap": lang, lap = lap));
            }
            out
        }
        FuelSaveSpeechKind::WeakSaveOrder {
            active_save_pct, ..
        } => {
            let pct = fmt_pct_for_tts(*active_save_pct, lang);
            t!("radio.fuel_save_weak_order": lang, pct = pct)
        }
    }
}

fn fuel_save_moment_text(kind: &FuelSaveSpeechKind) -> String {
    let fmt_zones = |zones: &[ZoneCue]| {
        zones
            .iter()
            .filter(|z| !is_unnamed_braking_zone(z))
            .take(3)
            .map(|z| format!("{} ({:.0} m early)", z.name, z.lift_m))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let extras = |cue: &FuelSaveCue| {
        let mut s = String::new();
        if cue.motor_map_step_up {
            s.push_str(" Also raise VM_ELECTRIC_MOTOR_MAP by one click.");
        }
        if let Some(rpm) = cue.short_shift_rpm {
            s.push_str(&format!(" Also short-shift around {rpm} RPM."));
        }
        s
    };
    match kind {
        FuelSaveSpeechKind::Initiate(cue) => {
            let unit = if cue.uses_energy { "% VE/lap" } else { "L/lap" };
            let goal = match cue.goal {
                SaveGoal::SkipFinalSplash => "skip the final splash stop",
                SaveGoal::CutStopAcrossRace => "cut a pit stop",
                SaveGoal::BridgeToEvent => "bridge to the target stop",
                SaveGoal::DriverOrder => "hit the driver fuel target",
            };
            if matches!(cue.phase_hint, Some(PhaseCueHint::PushForNow)) {
                return format!(
                    "Fuel saving initiated for stint {} to {goal}: push flat out for now, then save {:.1}% (target {:.2} {unit}) later in the stint. Do NOT ask the pilot to lift yet.",
                    cue.stint, cue.save_pct, cue.target_burn,
                );
            }
            let zones = fmt_zones(&cue.zones);
            let zone_clause = if zones.is_empty() {
                String::new()
            } else {
                format!(" Lift at {zones}.")
            };
            let until_clause = match cue.phase_hint {
                Some(PhaseCueHint::UntilLap(lap)) => {
                    format!(" Save until lap {lap}, then free to push.")
                }
                _ => String::new(),
            };
            format!(
                "Fuel saving initiated for stint {} to {goal}: save {:.1}% (target {:.2} {unit}).{until_clause}{zone_clause}{}",
                cue.stint,
                cue.save_pct,
                cue.target_burn,
                extras(cue),
            )
        }
        FuelSaveSpeechKind::Propose(cue) => {
            let gain = cue
                .gain_s
                .map(|g| format!(" (~{g:.0} s gain)"))
                .unwrap_or_default();
            let phase_clause = match cue.phase_hint {
                Some(PhaseCueHint::PushForNow) => {
                    " Plan is to push flat out for now, then save later in the stint."
                }
                Some(PhaseCueHint::UntilLap(lap)) => {
                    return format!(
                        "Fuel-saving offer for stint {}: saving {:.1}% until lap {lap} then pushing cuts a stop{gain}. Ask if the pilot wants to save fuel; push plan stays active until confirmed.",
                        cue.stint, cue.save_pct
                    );
                }
                None => "",
            };
            format!(
                "Fuel-saving offer for stint {}: saving {:.1}% cuts a stop{gain}.{phase_clause} Ask if the pilot wants to save fuel; push plan stays active until confirmed.",
                cue.stint, cue.save_pct
            )
        }
        FuelSaveSpeechKind::OnTarget(cue) => format!(
            "Fuel saving confirmation: pilot is right on the {:.1}% target for stint {}. Keep that lift.",
            cue.save_pct, cue.stint
        ),
        FuelSaveSpeechKind::OverSavingEaseOff(cue) => format!(
            "Pilot is over-lifting and losing pace: ease off slightly to hit {:.1}% saving.",
            cue.save_pct
        ),
        FuelSaveSpeechKind::OverSavingDropZone(cue) => {
            let zones = fmt_zones(&cue.zones);
            if zones.is_empty() {
                format!(
                    "Fuel margin improved: ease back to {:.1}% saving.",
                    cue.save_pct
                )
            } else {
                format!(
                    "Fuel margin improved: only need {:.1}% saving now, drop extra lifts and keep {zones}.",
                    cue.save_pct
                )
            }
        }
        FuelSaveSpeechKind::UnderSavingTrying(cue) => {
            let zones = fmt_zones(&cue.zones);
            let zone_clause = if zones.is_empty() {
                String::new()
            } else {
                format!(" Lift earlier at {zones}.")
            };
            format!(
                "Pilot is coasting but still short of the {:.1}% saving target.{zone_clause}{}",
                cue.save_pct,
                extras(cue)
            )
        }
        FuelSaveSpeechKind::SilentIgnoreNudge(cue) => {
            let zones = fmt_zones(&cue.zones);
            let zone_clause = if zones.is_empty() {
                String::new()
            } else {
                format!(" at {zones}")
            };
            format!(
                "Still on push burn: lift{zone_clause} to save {:.1}%, or we will plan the extra stop.",
                cue.save_pct
            )
        }
        FuelSaveSpeechKind::SilentIgnoreBackoff => {
            "Fuel saving backed off: staying on push pace this stint and planning the regular stops."
                .into()
        }
        FuelSaveSpeechKind::TargetBanked => {
            "Fuel target banked: pilot is free to push flat out.".into()
        }
        FuelSaveSpeechKind::Aborted => {
            "Fuel saving aborted due to strategy shift: back to normal push pace.".into()
        }
        FuelSaveSpeechKind::OrderConflict(cue) => format!(
            "Active push order conflict on stint {}: staying flat out forces an extra stop, while saving {:.1}% avoids it. Warn the pilot once and ask if they want to save fuel instead.",
            cue.stint, cue.save_pct
        ),
        FuelSaveSpeechKind::ProgressUpdate {
            cue,
            actual_save_pct,
            margin_laps,
            push_from_lap,
        } => {
            let margin_clause = margin_laps
                .filter(|m| m.is_finite() && *m >= 0.05)
                .map(|m| format!(", {m:.1} laps in hand"))
                .unwrap_or_default();
            let push_clause = push_from_lap
                .map(|lap| format!(" At this rate, free to push from lap {lap}."))
                .unwrap_or_default();
            format!(
                "Fuel saving update: saving {actual_save_pct:.1}% against {:.1}% target{margin_clause}.{push_clause}",
                cue.save_pct
            )
        }
        FuelSaveSpeechKind::WeakSaveOrder {
            active_save_pct,
            order_stops_mean,
            offered_stops_mean,
        } => format!(
            "Active saving order ({active_save_pct:.1}%) still averages {order_stops_mean:.1} stops versus {offered_stops_mean:.1} stops on the offered saving plan. Warn the pilot once that the current saving target is too small to cut the extra stop."
        ),
        FuelSaveSpeechKind::PhaseTransition { lap, next_cue } => match next_cue {
            None => format!("Lap {lap} phase transition: fuel-saving phase complete, pilot is free to push."),
            Some(cue) => {
                let zones = fmt_zones(&cue.zones);
                let zone_clause = if zones.is_empty() {
                    String::new()
                } else {
                    format!(" Lift at {zones}.")
                };
                let until_clause = match cue.phase_hint {
                    Some(PhaseCueHint::UntilLap(until)) => {
                        format!(" Save until lap {until}, then free to push.")
                    }
                    _ => String::new(),
                };
                format!(
                    "Lap {lap} phase transition: switch to saving {:.1}%.{until_clause}{zone_clause}{}",
                    cue.save_pct,
                    extras(cue)
                )
            }
        },
    }
}

fn box_now_plans(snap: &StrategySnapshot) -> Vec<PlanSummary> {
    snap.plans
        .iter()
        .filter(|p| matches!(p.r#move, Move::BoxNow(_)))
        .take(3)
        .cloned()
        .collect()
}

fn service_compound_name(service: &PitServiceChoice) -> Option<String> {
    service
        .tyres
        .iter()
        .flatten()
        .next()
        .map(|fit| fit.compound.name.clone())
}

/// Builds the approaching-stop `PitSetup` from `follows`:
/// - `Keep`: sets `tyres: Some("no_change")` so stale tyre selections (e.g. from an earlier flat)
///   are cleared and we never request 4 new tyres on a fuel-only stop.
/// - `FullSet`: stages all four tyres on `follows.compound`.
/// - `Partial`: leaves `tyres: None` (staging fuel only until the pit lap's exact per-corner
///   `BoxNow` plan) so limited weekend allocation (`new_tyres_left < 4`) does not trigger a false
///   4-tyre prep failure 3 laps early.
fn approaching_setup(follows: &StopForecast) -> PitSetup {
    let tyres = match follows.tyre_action {
        StopTyreAction::Keep => Some("no_change".to_owned()),
        StopTyreAction::FullSet => Some(follows.compound.name.clone()),
        StopTyreAction::Partial => None,
    };
    PitSetup {
        fuel_mode: PitFuelMode::ToFinish,
        fuel_leave_l: None,
        energy_leave_pct: None,
        tyres,
        tyres_by_corner: None,
        repair: None,
        for_this_lap: false,
    }
}

fn follows_speech_compound(follows: &StopForecast) -> Option<String> {
    match follows.tyre_action {
        StopTyreAction::Keep => None,
        StopTyreAction::FullSet | StopTyreAction::Partial => Some(follows.compound.name.clone()),
    }
}

/// Returns the compound name staged by `setup` (checking `tyres` first, then `tyres_by_corner`
/// for scrubbed/used or partial sets), or `None` for `KeepTyres` / `no_change`.
fn setup_compound_name(setup: &PitSetup) -> Option<String> {
    if let Some(tyres) = setup.tyres.as_deref() {
        return (!tyres.eq_ignore_ascii_case("no_change")).then(|| tyres.to_owned());
    }
    setup.tyres_by_corner.as_ref().and_then(|corners| {
        corners
            .by_corner()
            .into_iter()
            .flatten()
            .next()
            .map(|fit| fit.compound.clone())
    })
}

/// On a puncture (`BoxReason::Flat` / `forbid_no_change`), clears whole-set `no_change` and any
/// partial `tyres_by_corner` containing `None` corners (which `autopit::corner_change` sends as
/// `TyreRequest::NoChange`) so LMU's automatic flat-tyre replacement is never overwritten.
fn strip_no_change_for_flat(setup: &mut PitSetup, compound: &mut Option<String>) {
    let whole_no_change = setup
        .tyres
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("no_change"));
    let partial_no_change = setup
        .tyres_by_corner
        .as_ref()
        .is_some_and(|corners| corners.by_corner().iter().any(Option::is_none));
    if whole_no_change {
        setup.tyres = None;
        *compound = None;
    }
    if partial_no_change {
        setup.tyres_by_corner = None;
        *compound = None;
    }
}

/// Async pit preparation abstraction for [`execute_prepare_with_fallback`] so unit tests can mock
/// `autopit::prepare` cleanly without a running game.
pub trait PitPreparer: Send + Sync {
    fn prepare(
        &self,
        setup: PitSetup,
        fuel_only: bool,
        press_anyway: bool,
    ) -> BoxFuture<'_, Prepared>;
}

/// Real [`PitPreparer`] backed by [`PitTool`] + [`autopit::prepare`].
pub struct LivePitPreparer {
    pub pit: PitTool,
    pub seen: SeenStore,
    pub pit_stops: u32,
    pub damage: Damage,
    pub racing: bool,
    pub to_finish: ToFinish,
    pub new_tyres_left: Option<u32>,
}

impl PitPreparer for LivePitPreparer {
    fn prepare(
        &self,
        setup: PitSetup,
        fuel_only: bool,
        press_anyway: bool,
    ) -> BoxFuture<'_, Prepared> {
        let pit = self.pit.clone();
        let seen = self.seen.clone();
        let pit_stops = self.pit_stops;
        let damage = self.damage;
        let racing = self.racing;
        let to_finish = self.to_finish.clone();
        let new_tyres_left = self.new_tyres_left;
        Box::pin(async move {
            autopit::prepare(
                &pit,
                &seen,
                pit_stops,
                damage,
                racing,
                Some(setup),
                fuel_only,
                to_finish,
                press_anyway,
                new_tyres_left,
            )
            .await
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrepareResult {
    pub prepared: Prepared,
    /// `Some(compound)` when preparation succeeded (`Some(Some(name))` fitted a compound,
    /// `Some(None)` kept tyres / left tyres untouched); `None` when preparation stayed incomplete.
    pub applied_compound: Option<Option<String>>,
    /// Failed field names when preparation remained incomplete across all candidates.
    pub failed_fields: Vec<String>,
}

/// Resolves `FuelTarget::ShortFillLaps` on `setup` when `service` requested a short fill,
/// using `to_finish`'s live burn-per-lap and active `fuel_margin_laps`, while preserving `tyres`.
fn resolve_short_fill_setup(
    mut setup: PitSetup,
    service: &PitServiceChoice,
    to_finish: &ToFinish,
    fuel_margin_laps: Option<f64>,
) -> PitSetup {
    if matches!(service.fuel, super::FuelTarget::ShortFillLaps(_)) {
        let resolved = setup_from_service(
            service,
            setup.for_this_lap,
            to_finish.energy_pct.map(|l| l.per_lap),
            to_finish.fuel_l.map(|l| l.per_lap),
            None,
            None,
            fuel_margin_laps,
        );
        setup.fuel_mode = resolved.fuel_mode;
        setup.fuel_leave_l = resolved.fuel_leave_l;
        setup.energy_leave_pct = resolved.energy_leave_pct;
    }
    setup
}

/// Executes `primary` preparation, and on `Outcome::Incomplete` with non-empty failed menu
/// fields walks the remaining `#2`/`#3` `BoxNow` plans in `fallback_plans` once each until one
/// succeeds. If `primary` failed only on `request_stop` / HTTP with `failed` empty, skips
/// `#2`/`#3` so a valid `#1` menu is not overwritten; if all candidates fail, returns `primary`'s
/// failed field names so the pilot can be warned on radio. When `forbid_no_change` is true (e.g.
/// a flat tyre), `#2`/`#3` fallback plans never overwrite LMU's automatic flat replacement with
/// `no_change` (whole-set or partial `tyres_by_corner` with `None` corners).
#[allow(clippy::too_many_arguments)]
pub async fn execute_prepare_with_fallback(
    preparer: &dyn PitPreparer,
    mut primary: PitSetup,
    fallback_plans: &[PlanSummary],
    to_finish: &ToFinish,
    fuel_margin_laps: Option<f64>,
    fuel_only: bool,
    press_anyway: bool,
    forbid_no_change: bool,
) -> PrepareResult {
    if let Some(first_plan) = fallback_plans.first()
        && let Move::BoxNow(service) = &first_plan.r#move
    {
        primary = resolve_short_fill_setup(primary, service, to_finish, fuel_margin_laps);
    }
    let primary_compound = setup_compound_name(&primary);
    let for_this_lap = primary.for_this_lap;
    let first = preparer.prepare(primary, fuel_only, press_anyway).await;
    if first.outcome != Outcome::Incomplete || fuel_only || first.failed.is_empty() {
        let ok = first.outcome != Outcome::Incomplete;
        return PrepareResult {
            prepared: first,
            applied_compound: ok.then_some(primary_compound),
            failed_fields: Vec::new(),
        };
    }

    let primary_failed = first.failed.clone();
    let mut any_pressed = first.pressed;
    // Skip #1 (already attempted as `primary`) and try #2, #3 BoxNow plans.
    for candidate in fallback_plans
        .iter()
        .filter(|p| matches!(p.r#move, Move::BoxNow(_)))
        .skip(1)
        .take(2)
    {
        let Move::BoxNow(service) = &candidate.r#move else {
            continue;
        };
        let mut alt_setup = setup_from_service(
            service,
            for_this_lap,
            to_finish.energy_pct.map(|l| l.per_lap),
            to_finish.fuel_l.map(|l| l.per_lap),
            None,
            None,
            fuel_margin_laps,
        );
        let mut alt_compound = service_compound_name(service);
        if forbid_no_change {
            strip_no_change_for_flat(&mut alt_setup, &mut alt_compound);
        }
        let mut attempt = preparer.prepare(alt_setup, false, press_anyway).await;
        any_pressed |= attempt.pressed;
        if attempt.outcome != Outcome::Incomplete {
            attempt.pressed = any_pressed;
            return PrepareResult {
                prepared: attempt,
                applied_compound: Some(alt_compound),
                failed_fields: Vec::new(),
            };
        }
    }

    let mut prepared = first;
    prepared.pressed = any_pressed;
    PrepareResult {
        prepared,
        applied_compound: None,
        failed_fields: primary_failed,
    }
}

/// Formats the follow-up radio line when an urgent `< 18 s` `BoxNow` call was already queued
/// ahead of pit preparation and pit preparation then finished `Outcome::Incomplete`. Includes the
/// original box instruction alongside the MFD warning so replacing an unstarted waiting call can
/// never silence "Box this lap".
pub fn format_urgent_prep_failed_followup(
    box_text: &str,
    failed_fields: &[String],
    lang: &str,
) -> String {
    let failed_text = StrategySpeechKind::PitPrepFailed {
        fields: failed_fields.to_vec(),
    }
    .fallback_text(lang);
    format!("{box_text} {failed_text}")
}

/// Formats a corrected localized box call when an urgent `< 18 s` `BoxNow` call was queued ahead
/// of pit preparation and `#2`/`#3` fallback succeeded with a different spoken compound. Returns
/// `None` when preparation failed or the spoken fallback text is unchanged (e.g. same compound,
/// or `Flat`/`Damage` calls whose localized phrase omits compound).
pub fn format_urgent_compound_correction(
    sent: &StrategySpeech,
    result: &PrepareResult,
) -> Option<String> {
    if result.prepared.outcome == Outcome::Incomplete {
        return None;
    }
    let mut updated = sent.clone();
    let _ = apply_prepare_outcome(&mut updated, result);
    if updated.kind == sent.kind {
        return None;
    }
    let prev = sent.kind.fallback_text(&sent.lang);
    let next = updated.kind.fallback_text(&updated.lang);
    (next != prev).then_some(next)
}

/// Applies the pit-preparation outcome to `speech`, returning an optional spoken warning suffix.
/// - On `Outcome::Incomplete` (even when `failed_fields` is empty, e.g. HTTP/request failure):
///   - `ApproachingStop` switches to `PitPrepFailed` so we never falsely announce "menu staged".
///   - `BoxNow` preserves the box call (even when `held_back == true`) and returns a localized
///     incomplete/failed-fields suffix so the pilot still hears "Box this lap" AND checks the MFD.
/// - On success with an applied compound (including `#2`/`#3` fallback or `KeepTyres`), updates
///   the spoken compound to match what was actually staged.
pub fn apply_prepare_outcome(speech: &mut StrategySpeech, result: &PrepareResult) -> Option<String> {
    if result.prepared.outcome == Outcome::Incomplete {
        if matches!(speech.kind, StrategySpeechKind::ApproachingStop { .. }) {
            speech.kind = StrategySpeechKind::PitPrepFailed {
                fields: result.failed_fields.clone(),
            };
            return None;
        }
        return Some(
            StrategySpeechKind::PitPrepFailed {
                fields: result.failed_fields.clone(),
            }
            .fallback_text(&speech.lang),
        );
    }
    if let Some(applied) = &result.applied_compound {
        match &mut speech.kind {
            StrategySpeechKind::BoxNow { compound, .. } => {
                *compound = applied.clone();
            }
            StrategySpeechKind::ApproachingStop { compound, .. } => {
                if let Some(name) = applied {
                    *compound = Some(name.clone());
                }
            }
            _ => {}
        }
    }
    None
}

/// Context needed to render a strategy speech event via `AnswerMode::Motivation`.
pub struct SpeechContext<'a> {
    pub sim: Option<&'a str>,
    pub game: Option<GameSession>,
    pub style: EngineerStyle,
    pub has_pit: bool,
    pub has_strategy_engine: bool,
    pub corner_names: bool,
    pub pilot_asked: bool,
    pub snapshot: String,
    pub situation: SituationHeader,
    pub transcript: Vec<TranscriptEntry>,
}

/// Renders spoken text for `speech`:
/// - Urgent calls with `< 18 s` to pit entry skip the LLM and return the localized 25-language
///   `i18n/intl.json` fallback immediately.
/// - Otherwise tries `AnswerMode::Motivation` (respecting Trial lap-1 access via
///   [`MotivationKind::Strategy`]) within `urgent_timeout` (`3 s`) / `normal_timeout` (`10 s`).
/// - On missing client, denied access, error, timeout, or invalid/empty/`[SILENCE]` reply,
///   returns the localized 25-language `i18n/intl.json` fallback and never blocks or drops the call.
pub async fn render_strategy_speech(
    client: Option<&dyn CommentaryClient>,
    speech: &StrategySpeech,
    ctx: SpeechContext<'_>,
    urgent_timeout: Duration,
    normal_timeout: Duration,
) -> String {
    let fallback = speech.kind.fallback_text(&speech.lang);
    let urgent = speech.priority == CallPriority::Urgent;
    if urgent && speech.time_to_pit_entry_s.is_some_and(|s| s < URGENT_PIT_DEADLINE_S) {
        return fallback;
    }
    let Some(client) = client else {
        return fallback;
    };
    let timeout = if urgent {
        urgent_timeout
    } else {
        normal_timeout
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let work = async {
        let access = client.access().await.ok()?;
        if !may_speak_for(MotivationKind::Strategy, access, ctx.pilot_asked) {
            return None;
        }
        let lang_name = language::SUPPORTED
            .iter()
            .find(|entry| entry.code == speech.lang)
            .map(|entry| entry.english.to_owned())
            .unwrap_or_else(|| speech.lang.clone());
        let remark = RemarkRequest {
            game: ctx.game,
            style: ctx.style,
            has_pit: ctx.has_pit,
            prompts: build_prompts(ctx.sim, ctx.has_pit, ctx.corner_names, ctx.style),
            tools: build_tools(ctx.has_pit, ctx.has_strategy_engine),
            request: AnswerRequest {
                turn_id: format!("turn-{:032x}", rand::random::<u128>()),
                mode: AnswerMode::Motivation,
                reply_language: ReplyLanguage {
                    code: speech.lang.clone(),
                    name: lang_name,
                    explicit: true,
                },
                situation: ctx.situation,
                transcript: ctx.transcript,
                question: strategy_question(&speech.kind.moment_text(), urgent),
                snapshot: ctx.snapshot,
            },
        };
        let raw = client.write(remark).await.ok()?;
        spoken_strategy(&raw, urgent).ok()
    };
    match tokio::time::timeout_at(deadline, work).await {
        Ok(Some(clean)) => clean,
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::strategy::Compound;
    use crate::{
        engineer::{
            answer::client::MotivationError,
            strategy::{
                FuelTarget, LeadDelta, WakeEvent,
                search::{Expected, StopForecast},
            },
        },
        provider::bono_cloud::CommentaryAccess,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn medium() -> Compound {
        Compound::from_name("Medium")
    }

    fn wet() -> Compound {
        Compound::from_name("Wet")
    }

    fn hard() -> Compound {
        Compound::from_name("Hard")
    }

    fn expected() -> Expected {
        Expected {
            races: 512,
            pos_mean: 3.0,
            pos_p10: 2.0,
            pos_p90: 4.0,
            laps_mean: 30.0,
            stops_mean: 0.0,
            time_s_mean: 3000.0,
            time_s_p10: 2990.0,
            time_s_p90: 3010.0,
            p_dry: 0.0,
            p_out_of_tyres: 0.0,
        }
    }

    fn box_plan(rank: usize, compound: Compound, must_box: bool) -> PlanSummary {
        PlanSummary {
            r#move: Move::BoxNow(PitServiceChoice::new_set(compound.clone(), FuelTarget::ToFlag)),
            rank,
            expected: expected(),
            lead_over_next: None,
            lead_over_distinct_call: (!must_box).then_some(LeadDelta {
                pos_mean: 0.5,
                pos_se: 0.1,
                time_s_mean: 8.0,
                time_s_se: 1.0,
            }),
            leaves_on_wets: Some(compound.wet),
            lead_over_stay_out: (!must_box).then_some(LeadDelta {
                pos_mean: 0.5,
                pos_se: 0.1,
                time_s_mean: 8.0,
                time_s_se: 1.0,
            }),
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        }
    }

    fn stay_plan(follows: Option<StopForecast>) -> PlanSummary {
        PlanSummary {
            r#move: Move::StayOut,
            rank: 1,
            expected: expected(),
            lead_over_next: None,
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows,
            outlap_traffic: None,
        }
    }

    fn base_tick(lap: u32) -> ControllerTick {
        ControllerTick {
            epoch: 1,
            race: RaceNow {
                session_time_s: f64::from(lap) * 100.0,
                lap,
                phase: Some("green".into()),
                front_compound: Some("Medium".into()),
                rear_compound: Some("Medium".into()),
                ..RaceNow::default()
            },
            wetness_step: 0,
            rain_level: 0,
            strategy: None,
            auto_prepare: true,
            strategy_calls: true,
            auto_fuel_saving: AutoFuelSaving::Auto,
            orders: DriverStrategyOrders::default(),
            fuel_profile: None,
            fuel_capabilities: None,
            short_shift: None,
            base_push_burn: None,
            uses_energy: false,
            push_margin_laps_to_target: None,
            live_margin_laps: None,
            live_fuel_left: None,
            laps_to_flag: None,
            close_rival_ahead: None,
            close_rival_behind: None,
            last_lap_feedback: None,
            last_completed_lap: None,
            rival_behind_s: None,
            time_to_pit_entry_s: Some(45.0),
            past_pit_entry: false,
            speech_pending: false,
            lang: "en".into(),
        }
    }

    #[test]
    fn urgent_flat_or_must_box_prepares_and_speaks_immediately() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut tick = base_tick(11);
        tick.race.tire_flat_or_detached = true;
        tick.strategy = Some(StrategySnapshot {
            at_s: 1100.0,
            root_lap: 11,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::Damage,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let events = ctrl.tick(&tick);
        assert_eq!(events.len(), 1, "{events:?}");
        match &events[0] {
            ControllerEvent::PrepareAndSpeak {
                setup,
                fuel_only,
                speech,
                ..
            } => {
                assert!(setup.for_this_lap);
                assert!(!fuel_only);
                assert_eq!(setup.repair, None);
                let speech = speech.as_ref().expect("urgent call expected");
                assert_eq!(speech.priority, CallPriority::Urgent);
                assert_eq!(speech.deadline, CallDeadline::PitEntryThisLap);
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }
    }

    #[test]
    fn approaching_stop_stages_menu_without_requesting_stop() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut tick = base_tick(28);
        tick.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 28,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.9,
                lap_p10: 30,
                lap_median: 31,
                lap_p90: 31,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let events = ctrl.tick(&tick);
        assert_eq!(events.len(), 1, "{events:?}");
        match &events[0] {
            ControllerEvent::PrepareAndSpeak {
                setup,
                fuel_only,
                speech,
                ..
            } => {
                assert!(!setup.for_this_lap);
                assert_eq!(setup.fuel_mode, PitFuelMode::ToFinish);
                assert_eq!(setup.tyres.as_deref(), Some("Medium"));
                assert!(!fuel_only);
                let speech = speech.as_ref().expect("approaching heads-up expected");
                assert_eq!(speech.priority, CallPriority::Normal);
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }

        // Next lap (L29): tops up ToFinish fuel only with no duplicate speech
        tick.race.lap = 29;
        tick.race.session_time_s = 2900.0;
        let next = ctrl.tick(&tick);
        assert!(
            next.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    fuel_only: true,
                    speech: None,
                    ..
                } if !setup.for_this_lap && setup.fuel_mode == PitFuelMode::ToFinish
            )),
            "expected ToFinish top-up on L29, got {next:?}"
        );
    }

    #[test]
    fn moderate_suspension_reports_without_forcing_box_and_catastrophic_boxes() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        // Moderate suspension damage (25%): normal report, no pit prepare/request
        let mut moderate = base_tick(12);
        moderate.race.suspension_damage = 0.25;
        let events = ctrl.tick(&moderate);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            &events[0],
            ControllerEvent::Speak(s)
                if s.priority == CallPriority::Normal
                    && matches!(s.kind, StrategySpeechKind::SuspensionDamage { pct: 25 })
        ));

        // Catastrophic suspension damage (85%): forces urgent box, leaving repair = None
        let mut catastrophic = base_tick(13);
        catastrophic.race.suspension_damage = 0.85;
        let events = ctrl.tick(&catastrophic);
        assert_eq!(events.len(), 1, "{events:?}");
        match &events[0] {
            ControllerEvent::PrepareAndSpeak { setup, speech, .. } => {
                assert!(setup.for_this_lap);
                assert_eq!(setup.repair, None);
                let speech = speech.as_ref().unwrap();
                assert_eq!(speech.priority, CallPriority::Urgent);
                assert!(matches!(
                    speech.kind,
                    StrategySpeechKind::BoxNow {
                        reason: BoxReason::CatastrophicSuspension,
                        ..
                    }
                ));
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }

        // Already boxing with flat + 41% suspension damage: repair remains None
        let mut ctrl2 = StrategyController::new(ProactiveThresholds::default());
        let mut flat_susp = base_tick(11);
        flat_susp.race.tire_flat_or_detached = true;
        flat_susp.race.suspension_damage = 0.41;
        flat_susp.strategy = Some(StrategySnapshot {
            at_s: 1100.0,
            root_lap: 11,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::Damage,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let events = ctrl2.tick(&flat_susp);
        match &events[0] {
            ControllerEvent::PrepareAndSpeak { setup, .. } => {
                assert!(setup.for_this_lap);
                assert_eq!(setup.repair, None);
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }
    }

    #[test]
    fn mixed_compound_exit_emits_mismatch_warning() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut in_pits = base_tick(20);
        in_pits.race.in_pit_lane = true;
        assert!(ctrl.tick(&in_pits).is_empty());

        let mut exit = base_tick(21);
        exit.race.in_pit_lane = false;
        exit.race.pit_stops = 1;
        exit.race.front_compound = Some("Wet".into());
        exit.race.rear_compound = Some("Medium".into());
        let events = ctrl.tick(&exit);
        assert!(
            events.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s)
                    if matches!(
                        &s.kind,
                        StrategySpeechKind::MixedCompounds { front, rear }
                            if front == "Wet" && rear == "Medium"
                    )
            )),
            "expected mixed-compound warning, got {events:?}"
        );
    }

    struct MockPreparer {
        outcomes: std::sync::Mutex<std::collections::VecDeque<Prepared>>,
    }

    impl PitPreparer for MockPreparer {
        fn prepare(
            &self,
            _setup: PitSetup,
            _fuel_only: bool,
            _press_anyway: bool,
        ) -> BoxFuture<'_, Prepared> {
            let next = self.outcomes.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { next })
        }
    }

    #[tokio::test]
    async fn pit_prep_failed_falls_back_to_second_plan_or_warns() {
        let fallback_plans = vec![box_plan(1, wet(), false), box_plan(2, hard(), false)];
        let primary = PitSetup {
            fuel_mode: PitFuelMode::ToFinish,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: Some("Wet".into()),
            tyres_by_corner: None,
            repair: None,
            for_this_lap: true,
        };
        // #1 incomplete on tyres, #2 succeeds -> reports Hard
        let ok_preparer = MockPreparer {
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into()],
                    held_back: true,
                    pressed: false,
                },
                Prepared {
                    outcome: Outcome::Set,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: true,
                },
            ])),
        };
        let res = execute_prepare_with_fallback(
            &ok_preparer,
            primary.clone(),
            &fallback_plans,
            &ToFinish::default(),
            None,
            false,
            false,
            false,
        )
        .await;
        assert_eq!(res.prepared.outcome, Outcome::Set);
        assert_eq!(
            res.applied_compound.as_ref().and_then(|c| c.as_deref()),
            Some("Hard")
        );
        assert!(res.failed_fields.is_empty());

        // All fail -> surfaces failed field names for warning
        let fail_preparer = MockPreparer {
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into(), "fuel".into()],
                    held_back: true,
                    pressed: false,
                },
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into()],
                    held_back: true,
                    pressed: false,
                },
            ])),
        };
        let res = execute_prepare_with_fallback(
            &fail_preparer,
            primary,
            &fallback_plans,
            &ToFinish::default(),
            None,
            false,
            false,
            false,
        )
        .await;
        assert_eq!(res.prepared.outcome, Outcome::Incomplete);
        assert_eq!(res.failed_fields, vec!["tyres", "fuel"]);
    }

    struct DelayedClient {
        access: CommentaryAccess,
        delay: Duration,
        reply: Result<String, ()>,
        calls: Arc<AtomicUsize>,
    }

    impl CommentaryClient for DelayedClient {
        fn access(&self) -> BoxFuture<'_, anyhow::Result<CommentaryAccess>> {
            let access = self.access;
            Box::pin(async move { Ok(access) })
        }

        fn write(&self, _remark: RemarkRequest) -> BoxFuture<'_, Result<String, MotivationError>> {
            let delay = self.delay;
            let reply = self.reply.clone();
            let calls = self.calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                reply.map_err(|()| MotivationError::Other(anyhow::anyhow!("boom")))
            })
        }
    }

    fn speech_ctx(pilot_asked: bool) -> SpeechContext<'static> {
        SpeechContext {
            sim: Some("lmu"),
            game: None,
            style: EngineerStyle::Neutral,
            has_pit: true,
            has_strategy_engine: true,
            corner_names: false,
            pilot_asked,
            snapshot: "QUICK".into(),
            situation: SituationHeader::unknown(),
            transcript: Vec::new(),
        }
    }

    fn urgent_speech(lang: &str, time_to_pit_entry_s: Option<f64>) -> StrategySpeech {
        StrategySpeech {
            kind: StrategySpeechKind::BoxNow {
                compound: Some("Wet".into()),
                reason: BoxReason::Strategy,
            },
            priority: CallPriority::Urgent,
            deadline: CallDeadline::PitEntryThisLap,
            invalidate_when: vec![InvalidateTag::OurPitStop],
            strategy_move_id: Some("box now: new wet".into()),
            baseline: CallCheckState {
                lap: 20,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 2,
                rain_level: 1,
            },
            baseline_session_time_s: 2000.0,
            epoch: 1,
            lang: lang.into(),
            time_to_pit_entry_s,
            one_shot_tag: None,
        }
    }

    #[tokio::test]
    async fn urgent_under_18s_or_motivation_timeout_uses_25_lang_intl_fallback() {
        // < 18 s to pit entry skips Motivation completely and returns localized phrase immediately
        let calls = Arc::new(AtomicUsize::new(0));
        let slow = DelayedClient {
            access: CommentaryAccess::Subscriber,
            delay: Duration::from_secs(5),
            reply: Ok("Box now for wets.".into()),
            calls: calls.clone(),
        };
        for (lang, expected_sub, expected_compound) in [
            ("es", "boxes", "lluvia"),
            ("it", "box", "bagnate"),
            ("ja", "ピット", "ウェット"),
        ] {
            let text = render_strategy_speech(
                Some(&slow),
                &urgent_speech(lang, Some(12.0)),
                speech_ctx(true),
                Duration::from_millis(50),
                Duration::from_millis(100),
            )
            .await;
            assert!(
                text.contains(expected_sub) && text.contains(expected_compound),
                "{lang}: {text}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // > urgent timeout falls back to localized phrase instead of dropping or hanging
        let timed_out = render_strategy_speech(
            Some(&slow),
            &urgent_speech("es", Some(45.0)),
            speech_ctx(true),
            Duration::from_millis(40),
            Duration::from_millis(100),
        )
        .await;
        assert!(
            timed_out.contains("boxes") && timed_out.contains("lluvia"),
            "{timed_out}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Normal timeout (> normal_timeout) also falls back cleanly
        let normal_speech = StrategySpeech {
            kind: StrategySpeechKind::SuspensionDamage { pct: 20 },
            priority: CallPriority::Normal,
            deadline: CallDeadline::AfterLaps(1),
            ..urgent_speech("it", Some(50.0))
        };
        let normal_out = render_strategy_speech(
            Some(&slow),
            &normal_speech,
            speech_ctx(true),
            Duration::from_millis(40),
            Duration::from_millis(50),
        )
        .await;
        assert!(normal_out.contains("20"), "{normal_out}");
    }

    #[tokio::test]
    async fn trial_account_allows_strategy_motivation_before_pilot_asked() {
        assert!(!may_speak_for(
            MotivationKind::Flavor,
            CommentaryAccess::Trial,
            false
        ));
        assert!(may_speak_for(
            MotivationKind::Strategy,
            CommentaryAccess::Trial,
            false
        ));

        let calls = Arc::new(AtomicUsize::new(0));
        let trial = DelayedClient {
            access: CommentaryAccess::Trial,
            delay: Duration::ZERO,
            reply: Ok("Box this lap for wet tyres, track is soaking.".into()),
            calls: calls.clone(),
        };
        let text = render_strategy_speech(
            Some(&trial),
            &urgent_speech("en", Some(45.0)),
            speech_ctx(false),
            Duration::from_secs(3),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(text, "Box this lap for wet tyres, track is soaking.");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn all_25_languages_have_strategy_fallback_templates() {
        const LANGS: [&str; 25] = [
            "en", "bg", "cs", "da", "de", "el", "es", "et", "fi", "fr", "hu", "it", "ja", "ko",
            "lv", "nl", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "uk", "zh",
        ];
        let kinds = [
            StrategySpeechKind::BoxNow {
                compound: Some("Wet".into()),
                reason: BoxReason::Strategy,
            },
            StrategySpeechKind::BoxNow {
                compound: None,
                reason: BoxReason::Flat,
            },
            StrategySpeechKind::BoxNow {
                compound: None,
                reason: BoxReason::CatastrophicSuspension,
            },
            StrategySpeechKind::StayOut,
            StrategySpeechKind::ApproachingStop {
                laps_until: 2,
                compound: Some("Medium".into()),
                staged: true,
            },
            StrategySpeechKind::ApproachingStop {
                laps_until: 2,
                compound: Some("Medium".into()),
                staged: false,
            },
            StrategySpeechKind::ApproachingStop {
                laps_until: 2,
                compound: None,
                staged: true,
            },
            StrategySpeechKind::ApproachingStop {
                laps_until: 2,
                compound: None,
                staged: false,
            },
            StrategySpeechKind::StopShifted {
                lap_median: 31,
                compound: Some("Hard".into()),
            },
            StrategySpeechKind::StopShifted {
                lap_median: 31,
                compound: None,
            },
            StrategySpeechKind::SuspensionDamage { pct: 18 },
            StrategySpeechKind::RacePlanBrief {
                stops: 2,
                first_stop_lap: Some(28),
                save_option_pct: Some(3.9),
            },
            StrategySpeechKind::BodyworkDamage {
                body_damage: 2,
                aero_pct: 5,
                aero_confirmed_zero: false,
            },
            StrategySpeechKind::BodyworkDamage {
                body_damage: 2,
                aero_pct: 0,
                aero_confirmed_zero: true,
            },
            StrategySpeechKind::MixedCompounds {
                front: "Wet".into(),
                rear: "Medium".into(),
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::Push {
                    explicit_order: false,
                },
                margin_laps: Some(0.4),
                close_rival: Some(CloseRival {
                    name: "Rabin".into(),
                    gap_s: 0.2,
                    ahead: false,
                }),
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::Push {
                    explicit_order: true,
                },
                margin_laps: None,
                close_rival: None,
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::SavePct {
                    pct: 5.0,
                    explicit_order: true,
                },
                margin_laps: None,
                close_rival: None,
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::TargetBurn(2.45),
                margin_laps: None,
                close_rival: None,
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::ManageFuel,
                margin_laps: Some(-0.2),
                close_rival: None,
            },
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::ProgressUpdate {
                cue: FuelSaveCue {
                    goal: SaveGoal::CutStopAcrossRace,
                    stint: 1,
                    save_pct: 4.7,
                    target_burn: 2.51,
                    uses_energy: false,
                    zones: Vec::new(),
                    motor_map_step_up: false,
                    short_shift_rpm: None,
                    gain_s: None,
                    phase_hint: None,
                },
                actual_save_pct: 5.0,
                margin_laps: Some(0.3),
                push_from_lap: Some(22),
            }),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::WeakSaveOrder {
                active_save_pct: 3.9,
                order_stops_mean: 1.95,
                offered_stops_mean: 1.05,
            }),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OrderConflict(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 2,
                save_pct: 5.0,
                target_burn: 2.47,
                uses_energy: false,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: Some(24.0),
                phase_hint: None,
            })),
            StrategySpeechKind::PitPrepFailed {
                fields: vec!["tyres".into()],
            },
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: vec![ZoneCue {
                    turn_index: 1,
                    name: "Turn 1".into(),
                    lift_m: 150.0,
                    save_pct: 3.0,
                }],
                motor_map_step_up: true,
                short_shift_rpm: Some(6800),
                gain_s: Some(15.0),
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: Some(15.0),
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Propose(FuelSaveCue {
                goal: SaveGoal::CutStopAcrossRace,
                stint: 1,
                save_pct: 3.5,
                target_burn: 3.38,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: Some(14.0),
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OnTarget(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OverSavingEaseOff(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OverSavingDropZone(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 2.0,
                target_burn: 3.43,
                uses_energy: true,
                zones: vec![ZoneCue {
                    turn_index: 4,
                    name: "Roggia".into(),
                    lift_m: 100.0,
                    save_pct: 2.0,
                }],
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::UnderSavingTrying(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 5.0,
                target_burn: 3.32,
                uses_energy: true,
                zones: vec![ZoneCue {
                    turn_index: 1,
                    name: "Turn 1".into(),
                    lift_m: 150.0,
                    save_pct: 3.0,
                }],
                motor_map_step_up: false,
                short_shift_rpm: Some(6800),
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::SilentIgnoreNudge(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::SilentIgnoreBackoff),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::TargetBanked),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Aborted),
        ];
        for lang in LANGS {
            for kind in &kinds {
                let text = kind.fallback_text(lang);
                assert!(!text.trim().is_empty(), "{lang} {kind:?} empty");
                assert!(
                    !text.contains('{') && !text.contains('}'),
                    "{lang} {kind:?} unresolved placeholder: {text}"
                );
            }
        }
    }

    #[test]
    fn stale_pre_pit_snapshot_on_outlap_never_triggers_box_now() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let inlap_snap = StrategySnapshot {
            at_s: 3100.0,
            root_lap: 31,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // L31 in-lap: MustBox fires once.
        let mut t1 = base_tick(31);
        t1.race.session_time_s = 3100.0;
        t1.strategy = Some(inlap_snap.clone());
        let ev1 = ctrl.tick(&t1);
        assert_eq!(ev1.len(), 1);

        // Car enters pit lane on L31, then exits on L32 with pit_stops = 1 while the worker
        // has not yet published a post-stop snapshot (still carrying `inlap_snap` at 3100.0).
        let mut pit_tick = base_tick(31);
        pit_tick.race.session_time_s = 3120.0;
        pit_tick.race.in_pit_lane = true;
        pit_tick.strategy = Some(inlap_snap.clone());
        assert!(ctrl.tick(&pit_tick).is_empty());

        let mut outlap_stale = base_tick(32);
        outlap_stale.race.session_time_s = 3155.0;
        outlap_stale.race.pit_stops = 1;
        outlap_stale.strategy = Some(inlap_snap);
        let ev_outlap = ctrl.tick(&outlap_stale);
        assert!(
            ev_outlap.is_empty(),
            "stale pre-pit snapshot on out-lap must not emit box_now: {ev_outlap:?}"
        );

        // Once a fresh post-stop snapshot arrives (`at_s > 3155.0`), evaluation resumes normally.
        let mut outlap_fresh = base_tick(32);
        outlap_fresh.race.session_time_s = 3165.0;
        outlap_fresh.race.pit_stops = 1;
        outlap_fresh.strategy = Some(StrategySnapshot {
            at_s: 3160.0,
            root_lap: 32,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.9,
                lap_p10: 59,
                lap_median: 60,
                lap_p90: 61,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(ctrl.tick(&outlap_fresh).is_empty());
    }

    #[test]
    fn follows_shift_inside_approaching_window_emits_single_staging_call() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let make_stay = |at_s: f64, stop_lap: u32| StrategySnapshot {
            at_s,
            root_lap: ((at_s / 100.0).floor() as u32).max(1),
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.9,
                lap_p10: stop_lap - 1,
                lap_median: stop_lap,
                lap_p90: stop_lap + 1,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // Baseline committed at L25 with projected stop at L34.
        let mut t0 = base_tick(25);
        t0.strategy = Some(make_stay(2500.0, 34));
        assert!(ctrl.tick(&t0).is_empty());

        // Projected stop shifts 3 laps earlier to L31 across 3 roots (L26, L27, L28).
        // On L28 (3 laps out, inside approaching window), FollowsShift AND approaching-stop
        // staging both trigger: must emit ONE single PrepareAndSpeak(ApproachingStop), never a
        // duplicate Speak(StopShifted) on the same tick.
        for (lap, at_s) in [(26, 2600.0), (27, 2700.0)] {
            let mut t = base_tick(lap);
            t.strategy = Some(make_stay(at_s, 31));
            assert!(ctrl.tick(&t).is_empty());
        }
        let mut t28 = base_tick(28);
        t28.strategy = Some(make_stay(2800.0, 31));
        let ev28 = ctrl.tick(&t28);
        assert_eq!(
            ev28.len(),
            1,
            "must not emit duplicate StopShifted + ApproachingStop on same tick: {ev28:?}"
        );
        assert!(matches!(
            &ev28[0],
            ControllerEvent::PrepareAndSpeak {
                speech: Some(StrategySpeech {
                    kind: StrategySpeechKind::ApproachingStop {
                        laps_until: 3,
                        ..
                    },
                    ..
                }),
                ..
            }
        ));

        // On the very next lap (L29), projected stop is STILL L31 Medium (unchanged from what
        // L28 staged & announced): must NOT emit a redundant StopShifted for L31 Medium.
        let mut t29 = base_tick(29);
        t29.strategy = Some(make_stay(2900.0, 31));
        let ev29 = ctrl.tick(&t29);
        assert!(
            !ev29.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::StopShifted { .. },
                    ..
                })
            )),
            "must not repeat StopShifted for the same stop already staged on L28: {ev29:?}"
        );
    }

    #[test]
    fn approaching_stop_staging_commits_follows_so_next_lap_does_not_repeat_stop_shifted() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let make_stay = |at_s: f64, stop_lap: u32| StrategySnapshot {
            at_s,
            root_lap: ((at_s / 100.0).floor() as u32).max(1),
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.9,
                lap_p10: stop_lap - 1,
                lap_median: stop_lap,
                lap_p90: stop_lap + 1,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // Baseline at L26 projects L35; L27 & L28 shift to L31 (only 2 restarts by L28, so
        // L28 stages ApproachingStop without FollowsShift having fired yet).
        let mut t26 = base_tick(26);
        t26.strategy = Some(make_stay(2600.0, 35));
        assert!(ctrl.tick(&t26).is_empty());

        let mut t27 = base_tick(27);
        t27.strategy = Some(make_stay(2700.0, 31));
        assert!(ctrl.tick(&t27).is_empty());

        let mut t28 = base_tick(28);
        t28.strategy = Some(make_stay(2800.0, 31));
        let ev28 = ctrl.tick(&t28);
        assert!(ev28.iter().any(|e| matches!(
            e,
            ControllerEvent::PrepareAndSpeak {
                speech: Some(StrategySpeech {
                    kind: StrategySpeechKind::ApproachingStop {
                        laps_until: 3,
                        ..
                    },
                    ..
                }),
                ..
            }
        )));

        // L29 is the 3rd root at L31 Medium: because L28 already staged & announced L31 Medium,
        // L29 must NOT emit a redundant StopShifted { lap_median: 31, compound: "Medium" }.
        let mut t29 = base_tick(29);
        t29.strategy = Some(make_stay(2900.0, 31));
        let ev29 = ctrl.tick(&t29);
        assert!(
            !ev29.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::StopShifted { .. },
                    ..
                })
            )),
            "L29 must not emit redundant StopShifted for already-staged L31 Medium: {ev29:?}"
        );
    }

    #[test]
    fn japanese_strategy_fallbacks_have_no_ascii_letters() {
        let cases = [
            StrategySpeechKind::BoxNow {
                compound: Some("Medium".into()),
                reason: BoxReason::Strategy,
            },
            StrategySpeechKind::BoxNow {
                compound: Some("Wet".into()),
                reason: BoxReason::MustBox,
            },
            StrategySpeechKind::BoxNow {
                compound: None,
                reason: BoxReason::Flat,
            },
            StrategySpeechKind::BoxNow {
                compound: Some("Hard".into()),
                reason: BoxReason::DetachedParts,
            },
            StrategySpeechKind::StayOut,
            StrategySpeechKind::ApproachingStop {
                laps_until: 3,
                compound: Some("Soft".into()),
                staged: true,
            },
            StrategySpeechKind::ApproachingStop {
                laps_until: 3,
                compound: Some("Soft".into()),
                staged: false,
            },
            StrategySpeechKind::ApproachingStop {
                laps_until: 3,
                compound: None,
                staged: true,
            },
            StrategySpeechKind::ApproachingStop {
                laps_until: 3,
                compound: None,
                staged: false,
            },
            StrategySpeechKind::StopShifted {
                lap_median: 28,
                compound: Some("Intermediate".into()),
            },
            StrategySpeechKind::StopShifted {
                lap_median: 28,
                compound: None,
            },
            StrategySpeechKind::SuspensionDamage { pct: 18 },
            StrategySpeechKind::RacePlanBrief {
                stops: 2,
                first_stop_lap: Some(28),
                save_option_pct: Some(3.9),
            },
            StrategySpeechKind::BodyworkDamage {
                body_damage: 2,
                aero_pct: 5,
                aero_confirmed_zero: false,
            },
            StrategySpeechKind::BodyworkDamage {
                body_damage: 2,
                aero_pct: 0,
                aero_confirmed_zero: true,
            },
            StrategySpeechKind::MixedCompounds {
                front: "Wet".into(),
                rear: "Medium".into(),
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::Push {
                    explicit_order: false,
                },
                margin_laps: Some(0.4),
                close_rival: Some(CloseRival {
                    name: "ラビン".into(),
                    gap_s: 0.2,
                    ahead: false,
                }),
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::Push {
                    explicit_order: true,
                },
                margin_laps: None,
                close_rival: None,
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::SavePct {
                    pct: 5.0,
                    explicit_order: true,
                },
                margin_laps: None,
                close_rival: None,
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::TargetBurn(2.45),
                margin_laps: None,
                close_rival: None,
            },
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::ManageFuel,
                margin_laps: Some(-0.2),
                close_rival: None,
            },
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::ProgressUpdate {
                cue: FuelSaveCue {
                    goal: SaveGoal::CutStopAcrossRace,
                    stint: 1,
                    save_pct: 4.7,
                    target_burn: 2.51,
                    uses_energy: false,
                    zones: Vec::new(),
                    motor_map_step_up: false,
                    short_shift_rpm: None,
                    gain_s: None,
                    phase_hint: None,
                },
                actual_save_pct: 5.0,
                margin_laps: Some(0.3),
                push_from_lap: Some(22),
            }),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::WeakSaveOrder {
                active_save_pct: 3.9,
                order_stops_mean: 1.95,
                offered_stops_mean: 1.05,
            }),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OrderConflict(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 2,
                save_pct: 5.0,
                target_burn: 2.47,
                uses_energy: false,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: Some(24.0),
                phase_hint: None,
            })),
            StrategySpeechKind::PitPrepFailed {
                fields: vec!["fuel".into(), "tyres".into()],
            },
            StrategySpeechKind::PitPrepFailed {
                fields: vec!["unknown_custom_field".into()],
            },
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: vec![
                    ZoneCue {
                        turn_index: 1,
                        name: "Turn 1".into(),
                        lift_m: 150.0,
                        save_pct: 3.0,
                    },
                    ZoneCue {
                        turn_index: 4,
                        name: "Roggia".into(),
                        lift_m: 75.0,
                        save_pct: 1.5,
                    },
                ],
                motor_map_step_up: true,
                short_shift_rpm: Some(6800),
                gain_s: Some(15.0),
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Propose(FuelSaveCue {
                goal: SaveGoal::CutStopAcrossRace,
                stint: 1,
                save_pct: 3.5,
                target_burn: 3.38,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: Some(12.0),
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OnTarget(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OverSavingEaseOff(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::OverSavingDropZone(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 2.0,
                target_burn: 3.43,
                uses_energy: true,
                zones: vec![ZoneCue {
                    turn_index: 1,
                    name: "Turn 1".into(),
                    lift_m: 100.0,
                    save_pct: 2.0,
                }],
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::UnderSavingTrying(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 5.0,
                target_burn: 3.32,
                uses_energy: true,
                zones: vec![ZoneCue {
                    turn_index: 8,
                    name: "Ascari".into(),
                    lift_m: 100.0,
                    save_pct: 2.5,
                }],
                motor_map_step_up: false,
                short_shift_rpm: Some(6800),
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::SilentIgnoreNudge(FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 1,
                save_pct: 4.0,
                target_burn: 3.36,
                uses_energy: true,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            })),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::SilentIgnoreBackoff),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::TargetBanked),
            StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Aborted),
        ];
        for kind in &cases {
            let text = kind.fallback_text("ja");
            assert!(
                !text.contains(|c: char| c.is_ascii_alphabetic()),
                "Japanese TTS fallback must not contain ASCII letters: {kind:?} -> {text}"
            );
        }
    }

    #[test]
    fn box_now_flip_past_pit_entry_fires_next_lap_and_same_lap_updates_fire() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // 1. Initial settled BoxNow right after race start (slicks in rain, !must_box) must fire
        // instead of being silently auto-committed as baseline.
        let mut t1 = base_tick(2);
        t1.strategy = Some(StrategySnapshot {
            at_s: 200.0,
            root_lap: 2,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, wet(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev1 = ctrl.tick(&t1);
        assert!(
            ev1.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                }
            )),
            "initial settled BoxNow after race start must fire: {ev1:?}"
        );

        // 2. Flip to BoxNow AFTER pit entry on lap 10 must NOT permanently commit and swallow
        // the BoxNow call on lap 11 before pit entry.
        let mut ctrl2 = StrategyController::new(ProactiveThresholds::default());
        let mut stay10 = base_tick(10);
        stay10.strategy = Some(StrategySnapshot {
            at_s: 1000.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![stay_plan(None)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(ctrl2.tick(&stay10).is_empty());

        let mut past10 = base_tick(10);
        past10.past_pit_entry = true;
        past10.strategy = Some(StrategySnapshot {
            at_s: 1050.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, wet(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(
            ctrl2.tick(&past10).is_empty(),
            "past pit entry must not fire BoxNow on lap 10"
        );

        let mut lap11 = base_tick(11);
        lap11.past_pit_entry = false;
        lap11.strategy = Some(StrategySnapshot {
            at_s: 1100.0,
            root_lap: 11,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, wet(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev11 = ctrl2.tick(&lap11);
        assert!(
            ev11.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if c == "Wet"
            )),
            "BoxNow deferred past pit entry on L10 must fire cleanly on L11: {ev11:?}"
        );

        // 3. Same-lap compound switch (BoxNow(Medium) -> BoxNow(Wet)) before pit entry must fire
        let mut ctrl3 = StrategyController::new(ProactiveThresholds::default());
        let mut med12 = base_tick(12);
        med12.strategy = Some(StrategySnapshot {
            at_s: 1200.0,
            root_lap: 12,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl3.tick(&med12).is_empty());

        let mut wet12 = base_tick(12);
        let mut wet_plan = box_plan(1, wet(), false);
        wet_plan.lead_over_other_kind = wet_plan.lead_over_stay_out;
        wet12.strategy = Some(StrategySnapshot {
            at_s: 1230.0,
            root_lap: 12,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![wet_plan],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_wet12 = ctrl3.tick(&wet12);
        assert!(
            ev_wet12.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if setup.tyres.as_deref() == Some("Wet") && c == "Wet"
            )),
            "same-lap BoxNow(Medium -> Wet) switch before pit entry must update menu & speak: {ev_wet12:?}"
        );
    }

    #[test]
    fn flat_tyre_never_overwrites_lmu_tyres_with_no_change_from_stale_or_keep_snapshot() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let keep_plan = PlanSummary {
            r#move: Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
            ..box_plan(1, medium(), true)
        };
        let mut tick = base_tick(14);
        tick.race.tire_flat_or_detached = true;
        tick.strategy = Some(StrategySnapshot {
            at_s: 1400.0,
            root_lap: 14,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![keep_plan],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&tick);
        assert_eq!(ev.len(), 1);
        match &ev[0] {
            ControllerEvent::PrepareAndSpeak { setup, .. } => {
                assert_ne!(
                    setup.tyres.as_deref(),
                    Some("no_change"),
                    "flat tyre must never overwrite LMU's flat-tyre change with no_change: {setup:?}"
                );
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn motivation_timeout_enforces_single_combined_budget_across_access_and_write() {
        struct SplitDelayClient;
        impl CommentaryClient for SplitDelayClient {
            fn access(
                &self,
            ) -> BoxFuture<'_, anyhow::Result<CommentaryAccess>> {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    Ok(CommentaryAccess::Subscriber)
                })
            }
            fn write(&self, _req: RemarkRequest) -> BoxFuture<'_, Result<String, MotivationError>> {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    Ok("LLM text that exceeded combined budget.".into())
                })
            }
        }

        // Combined budget is 65 ms; access (45ms) + write (45ms) = 90ms > 65ms -> MUST fall back!
        let text = render_strategy_speech(
            Some(&SplitDelayClient),
            &urgent_speech("es", Some(45.0)),
            speech_ctx(true),
            Duration::from_millis(65),
            Duration::from_millis(200),
        )
        .await;
        assert!(
            text.contains("boxes") && !text.contains("exceeded combined budget"),
            "combined timeout must cap access + write together, got: {text}"
        );
    }

    #[tokio::test]
    async fn short_fill_laps_box_now_resolves_exact_fuel_and_apply_prepare_outcome_handles_incomplete() {
        use crate::engineer::tool::LeaveLevel;

        struct RecordingPreparer {
            seen: std::sync::Mutex<Vec<PitSetup>>,
        }
        impl PitPreparer for RecordingPreparer {
            fn prepare(
                &self,
                setup: PitSetup,
                _fuel_only: bool,
                _press_anyway: bool,
            ) -> BoxFuture<'_, Prepared> {
                self.seen.lock().unwrap().push(setup);
                Box::pin(async {
                    Prepared {
                        outcome: Outcome::Set,
                        failed: Vec::new(),
                        held_back: false,
                        pressed: true,
                    }
                })
            }
        }

        let short_plan = PlanSummary {
            r#move: Move::BoxNow(PitServiceChoice::new_set(
                medium(),
                FuelTarget::ShortFillLaps(10.0),
            )),
            ..box_plan(1, medium(), false)
        };
        let primary = setup_from_service(
            &PitServiceChoice::new_set(medium(), FuelTarget::ShortFillLaps(10.0)),
            true,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(primary.fuel_mode, PitFuelMode::Full);

        let to_finish = ToFinish {
            fuel_l: None,
            energy_pct: Some(LeaveLevel {
                leave: 60.0,
                per_lap: 3.0,
            }),
        };
        let recorder = RecordingPreparer {
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let res = execute_prepare_with_fallback(
            &recorder,
            primary,
            &[short_plan],
            &to_finish,
            Some(0.5),
            false,
            false,
            false,
        )
        .await;
        assert_eq!(res.prepared.outcome, Outcome::Set);
        let staged = &recorder.seen.lock().unwrap()[0];
        assert_eq!(staged.fuel_mode, PitFuelMode::Exact);
        assert!(
            staged
                .energy_leave_pct
                .is_some_and(|e| (e - 31.5).abs() < 1e-6),
            "ShortFillLaps should stage exact energy with margin: {staged:?}"
        );

        // apply_prepare_outcome: Outcome::Incomplete with empty failed_fields on ApproachingStop
        // must switch to PitPrepFailed (never falsely announce "menu staged").
        let mut approach = urgent_speech("en", Some(45.0));
        approach.kind = StrategySpeechKind::ApproachingStop {
            laps_until: 2,
            compound: Some("Medium".into()),
            staged: true,
        };
        let empty_fail = PrepareResult {
            prepared: Prepared {
                outcome: Outcome::Incomplete,
                failed: Vec::new(),
                held_back: false,
                pressed: false,
            },
            applied_compound: None,
            failed_fields: Vec::new(),
        };
        let suffix = apply_prepare_outcome(&mut approach, &empty_fail);
        assert!(suffix.is_none());
        assert!(
            matches!(approach.kind, StrategySpeechKind::PitPrepFailed { ref fields } if fields.is_empty()),
            "ApproachingStop must not claim menu staged on empty-field Incomplete: {:?}",
            approach.kind
        );

        // apply_prepare_outcome: Outcome::Incomplete with held_back == true on BoxNow must
        // preserve BoxNow and return a failed-fields warning suffix.
        let mut box_speech = urgent_speech("en", Some(45.0));
        let held_fail = PrepareResult {
            prepared: Prepared {
                outcome: Outcome::Incomplete,
                failed: vec!["tyres".into()],
                held_back: true,
                pressed: false,
            },
            applied_compound: None,
            failed_fields: vec!["tyres".into()],
        };
        let suffix = apply_prepare_outcome(&mut box_speech, &held_fail);
        assert!(
            matches!(box_speech.kind, StrategySpeechKind::BoxNow { .. }),
            "held_back BoxNow must preserve the box call: {:?}",
            box_speech.kind
        );
        assert!(
            suffix.as_deref().is_some_and(|s| s.contains("tyres")),
            "held_back BoxNow must warn about failed fields: {suffix:?}"
        );
    }

    #[test]
    fn terminal_safety_box_has_no_strategy_move_id_does_not_oscillate_and_overrides_strategy_box() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let stay_then_box = StrategySnapshot {
            at_s: 1000.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(None), box_plan(2, medium(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // Tick 1: car gets a flat while pre-damage snapshot still ranks StayOut #1
        let mut t1 = base_tick(10);
        t1.race.tire_flat_or_detached = true;
        t1.strategy = Some(stay_then_box.clone());
        let ev1 = ctrl.tick(&t1);
        assert_eq!(ev1.len(), 1);
        match &ev1[0] {
            ControllerEvent::PrepareAndSpeak {
                speech: Some(speech),
                ..
            } => {
                assert_eq!(
                    speech.strategy_move_id, None,
                    "hardware safety BoxNow must not bind strategy_move_id against StayOut plans[0]"
                );
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }

        // Tick 2: same lap, flat still active, strategy still shows StayOut #1 -> must NOT
        // emit CancelStop / StayOut or oscillate!
        let mut t2 = t1.clone();
        t2.race.session_time_s = 1002.0;
        let ev2 = ctrl.tick(&t2);
        assert!(
            ev2.is_empty(),
            "terminal safety stop must not oscillate with CancelStop/StayOut: {ev2:?}"
        );

        // Separate controller: strategy BoxNow fires earlier on lap 12, then car gets a flat on
        // the SAME lap 12 -> terminal safety BoxNow must still fire!
        let mut ctrl2 = StrategyController::new(ProactiveThresholds::default());
        let mut strat_box = base_tick(12);
        strat_box.strategy = Some(StrategySnapshot {
            at_s: 1200.0,
            root_lap: 12,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl2.tick(&strat_box).is_empty());

        let mut flat_same_lap = strat_box.clone();
        flat_same_lap.race.session_time_s = 1210.0;
        flat_same_lap.race.tire_flat_or_detached = true;
        let ev_flat = ctrl2.tick(&flat_same_lap);
        assert!(
            ev_flat.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            reason: BoxReason::Flat,
                            ..
                        },
                        ..
                    }),
                    ..
                }
            )),
            "mid-lap flat after earlier strategy BoxNow on same lap must still fire: {ev_flat:?}"
        );
    }

    #[test]
    fn unchanged_projected_stop_does_not_fire_spurious_stop_shifted_before_approaching_window() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let make_stay = |at_s: f64, lap_median: u32| StrategySnapshot {
            at_s,
            root_lap: ((at_s / 100.0).floor() as u32).max(1),
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.95,
                lap_p10: lap_median - 1,
                lap_median,
                lap_p90: lap_median + 1,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // Stop has ALWAYS been projected at lap 34; 4-5 laps out (laps 29-30) across 4 re-roots
        // must NOT fire a bogus StopShifted when the stop never moved.
        for (i, lap) in [29u32, 29, 30, 30].into_iter().enumerate() {
            let mut t = base_tick(lap);
            t.strategy = Some(make_stay(2900.0 + i as f64 * 10.0, 34));
            let ev = ctrl.tick(&t);
            assert!(
                ev.is_empty(),
                "unchanged projected stop L34 must not emit spurious StopShifted at tick {i}: {ev:?}"
            );
        }
    }

    #[test]
    fn our_stop_finished_snapshot_at_exact_exit_time_is_accepted_on_outlap() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Car inside pit lane at t = 1000.0
        let mut in_pit = base_tick(15);
        in_pit.race.session_time_s = 1000.0;
        in_pit.race.in_pit_lane = true;
        assert!(ctrl.tick(&in_pit).is_empty());

        // Car exits pit lane at t = 1020.0, and the worker publishes OurStopFinished at at_s == 1020.0
        // with urgent BoxNow(Wet) (e.g. exited on slicks into sudden rain).
        let mut exit_tick = base_tick(16);
        exit_tick.race.session_time_s = 1020.0;
        exit_tick.race.pit_stops = 1;
        exit_tick.strategy = Some(StrategySnapshot {
            at_s: 1020.0,
            root_lap: 16,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, wet(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&exit_tick);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                }
            )),
            "OurStopFinished snapshot at exact pit-exit timestamp must not be filtered out: {ev:?}"
        );
    }

    #[test]
    fn follows_shift_restages_pit_menu_and_clears_expired_staged_stop_lap() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let make_stay = |at_s: f64, lap_median: u32, compound: Compound| StrategySnapshot {
            at_s,
            root_lap: ((at_s / 100.0).floor() as u32).max(1),
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.95,
                lap_p10: lap_median - 1,
                lap_median,
                lap_p90: lap_median + 1,
                compound,
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // L28: stages Medium for L31
        let mut t28 = base_tick(28);
        t28.strategy = Some(make_stay(2800.0, 31, medium()));
        let ev28 = ctrl.tick(&t28);
        assert!(ev28.iter().any(|e| matches!(
            e,
            ControllerEvent::PrepareAndSpeak { setup, .. }
                if setup.tyres.as_deref() == Some("Medium")
        )));

        // Rain arrives on L29: projected stop shifts to Wet at L30 across 3 re-roots -> must
        // re-prepare pit menu for Wet (not leave Medium staged!)
        let mut wet_restaged = false;
        for i in 0..3 {
            let mut t29 = base_tick(29);
            t29.strategy = Some(make_stay(2900.0 + i as f64 * 10.0, 30, wet()));
            let ev = ctrl.tick(&t29);
            if ev.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. }
                    if setup.tyres.as_deref() == Some("Wet")
            )) {
                wet_restaged = true;
            }
        }
        assert!(
            wet_restaged,
            "FollowsShift from staged Medium to Wet inside window must re-prepare pit menu for Wet"
        );

        // If the staged stop lap (L30) passes without pitting, staged_stop_lap clears so a later
        // approaching stop (L34) stages fresh!
        let mut t31 = base_tick(31);
        t31.strategy = Some(make_stay(3100.0, 34, hard()));
        let ev31 = ctrl.tick(&t31);
        assert!(
            ev31.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. }
                    if setup.tyres.as_deref() == Some("Hard")
            )),
            "passing staged_stop_lap must clear expired staging so next approaching stop stages: {ev31:?}"
        );
    }

    #[tokio::test]
    async fn execute_prepare_skips_fallback_on_empty_failed_fields_and_clears_compound_on_keep() {
        // 1. If #1 returns Incomplete with empty `failed` (e.g. request_stop keybind failed after
        // menu fields were set cleanly), do NOT overwrite #1 with #2!
        let calls = Arc::new(AtomicUsize::new(0));
        struct CountingPreparer {
            calls: Arc<AtomicUsize>,
            outcomes: std::sync::Mutex<std::collections::VecDeque<Prepared>>,
        }
        impl PitPreparer for CountingPreparer {
            fn prepare(
                &self,
                _setup: PitSetup,
                _fuel_only: bool,
                _press_anyway: bool,
            ) -> BoxFuture<'_, Prepared> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let next = self.outcomes.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }
        let fallback_plans = vec![
            box_plan(1, wet(), false),
            PlanSummary {
                r#move: Move::BoxNow(PitServiceChoice::keep(FuelTarget::ToFlag)),
                ..box_plan(2, medium(), false)
            },
        ];
        let primary = PitSetup {
            fuel_mode: PitFuelMode::ToFinish,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: Some("Wet".into()),
            tyres_by_corner: None,
            repair: None,
            for_this_lap: true,
        };
        let req_fail = CountingPreparer {
            calls: calls.clone(),
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: false,
                },
                Prepared {
                    outcome: Outcome::Set,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: true,
                },
            ])),
        };
        let _ = execute_prepare_with_fallback(
            &req_fail,
            primary.clone(),
            &fallback_plans,
            &ToFinish::default(),
            None,
            false,
            false,
            false,
        )
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "empty failed_fields must not overwrite valid #1 menu with #2 fallback"
        );

        // 2. When #1 fails on tyres and #2 KeepTyres succeeds, apply_prepare_outcome must clear
        // spoken compound to None (not announce #1's failed Wet compound!).
        let keep_fallback = CountingPreparer {
            calls: Arc::new(AtomicUsize::new(0)),
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into()],
                    held_back: true,
                    pressed: false,
                },
                Prepared {
                    outcome: Outcome::Set,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: true,
                },
            ])),
        };
        let res = execute_prepare_with_fallback(
            &keep_fallback,
            primary.clone(),
            &fallback_plans,
            &ToFinish::default(),
            None,
            false,
            false,
            false,
        )
        .await;
        let mut speech = urgent_speech("en", Some(45.0));
        let suffix = apply_prepare_outcome(&mut speech, &res);
        assert!(suffix.is_none());
        assert_eq!(
            speech.kind,
            StrategySpeechKind::BoxNow {
                compound: None,
                reason: BoxReason::Strategy,
            },
            "KeepTyres fallback must clear spoken compound instead of announcing #1's failed compound"
        );

        // 3. When forbid_no_change == true (flat tyre), #2 KeepTyres fallback must strip
        // `no_change` -> `None` so LMU's automatic flat replacement is never overwritten.
        struct CapturePreparer {
            seen: std::sync::Mutex<Vec<PitSetup>>,
            outcomes: std::sync::Mutex<std::collections::VecDeque<Prepared>>,
        }
        impl PitPreparer for CapturePreparer {
            fn prepare(
                &self,
                setup: PitSetup,
                _fuel_only: bool,
                _press_anyway: bool,
            ) -> BoxFuture<'_, Prepared> {
                self.seen.lock().unwrap().push(setup);
                let next = self.outcomes.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }
        let flat_fallback = CapturePreparer {
            seen: std::sync::Mutex::new(Vec::new()),
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into()],
                    held_back: true,
                    pressed: false,
                },
                Prepared {
                    outcome: Outcome::Set,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: true,
                },
            ])),
        };
        let _ = execute_prepare_with_fallback(
            &flat_fallback,
            primary,
            &fallback_plans,
            &ToFinish::default(),
            None,
            false,
            true,
            true,
        )
        .await;
        let setups = flat_fallback.seen.lock().unwrap();
        assert_eq!(setups.len(), 2);
        assert_eq!(
            setups[1].tyres, None,
            "flat-tyre #2 KeepTyres fallback must strip no_change to None: {:?}",
            setups[1]
        );

        // 4. Urgent <18s PitPrepFailed follow-up retains the BoxNow instruction alongside the MFD warning.
        let box_text = StrategySpeechKind::BoxNow {
            compound: Some("Wet".into()),
            reason: BoxReason::Flat,
        }
        .fallback_text("en");
        let combined = format_urgent_prep_failed_followup(&box_text, &["tyres".into()], "en");
        assert!(
            combined.contains(&box_text) && combined.contains("tyres"),
            "urgent prep-failed follow-up must preserve box instruction + failed fields: {combined}"
        );
    }

    #[test]
    fn approaching_stop_without_auto_prepare_does_not_claim_menu_staged() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut tick = base_tick(28);
        tick.auto_prepare = false;
        tick.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 28,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.95,
                lap_p10: 30,
                lap_median: 31,
                lap_p90: 32,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&tick);
        assert_eq!(ev.len(), 1);
        match &ev[0] {
            ControllerEvent::Speak(speech) => {
                assert!(
                    !speech.kind.fallback_text("en").to_lowercase().contains("staged"),
                    "auto_prepare=false must not claim menu staged: {}",
                    speech.kind.fallback_text("en")
                );
                assert!(
                    !speech.kind.moment_text().to_lowercase().contains("staged"),
                    "auto_prepare=false moment must not claim menu staged: {}",
                    speech.kind.moment_text()
                );
            }
            other => panic!("expected Speak, got {other:?}"),
        }
    }

    #[test]
    fn stay_out_flip_clears_staging_and_does_not_race_same_tick_approaching_stop() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // L10: BoxNow(Wet) fires and requests stop
        let mut t10_box = base_tick(10);
        t10_box.strategy = Some(StrategySnapshot {
            at_s: 1000.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, wet(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert_eq!(ctrl.tick(&t10_box).len(), 1);

        // Later on L10: flips back to StayOut with approaching stop L12 Medium (2 laps out).
        // Must emit ONLY CancelStop(StayOut) on this tick (no same-tick ApproachingStop racing
        // pit_lock or superseding urgent StayOut!), and must clear stale Wet staged_setup.
        let mut t10_stay = base_tick(10);
        t10_stay.race.session_time_s = 1015.0;
        t10_stay.strategy = Some(StrategySnapshot {
            at_s: 1015.0,
            root_lap: 10,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.95,
                lap_p10: 11,
                lap_median: 12,
                lap_p90: 13,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_stay = ctrl.tick(&t10_stay);
        assert_eq!(
            ev_stay.len(),
            1,
            "StayOut flip must not race same-tick ApproachingStop: {ev_stay:?}"
        );
        assert!(matches!(
            &ev_stay[0],
            ControllerEvent::CancelStop {
                speech: Some(StrategySpeech {
                    kind: StrategySpeechKind::StayOut,
                    ..
                })
            }
        ));

        // On L11 with no approaching stop (follows shifted far away), Section 6 must NOT send a
        // stale fuel_only top-up for the cancelled Wet BoxNow!
        let mut t11 = base_tick(11);
        t11.strategy = Some(StrategySnapshot {
            at_s: 1100.0,
            root_lap: 11,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                share: 0.95,
                lap_p10: 19,
                lap_median: 20,
                lap_p90: 21,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev11 = ctrl.tick(&t11);
        assert!(
            !ev11.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    fuel_only: true,
                    ..
                }
            )),
            "cancelled BoxNow must clear staged_setup so lap-end top-up does not run: {ev11:?}"
        );
    }

    #[test]
    fn stay_out_save_returning_to_stay_out_on_target_banked_never_speaks_urgent_stay_out() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let save_move = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: super::super::StintFuelPlan::single_stint(1, 3.5),
        };
        let mut adv = PlanSummary {
            r#move: save_move.clone(),
            rank: 1,
            expected: Expected {
                races: 512,
                pos_mean: 2.0,
                pos_p10: 1.0,
                pos_p90: 3.0,
                laps_mean: 30.0,
                stops_mean: 0.0,
                time_s_mean: 2985.0,
                time_s_p10: 2980.0,
                time_s_p90: 2990.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: Some(LeadDelta {
                pos_mean: 0.5,
                pos_se: 0.1,
                time_s_mean: 15.0,
                time_s_se: 1.0,
            }),
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        // Feed 3 clean green laps so certainty gate passes.
        for lap in 1..=3_u32 {
            let mut t = base_tick(lap + 1);
            t.last_lap_feedback = Some(LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: Default::default(),
            });
            t.strategy = Some(StrategySnapshot {
                at_s: f64::from(lap) * 100.0,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 3,
                plans: vec![stay_plan(None)],
                advisory_save: Some(adv.clone()),
                rivals: Vec::new(),
            });
            let ev = ctrl.tick(&t);
            if lap == 3 {
                assert!(
                    ev.iter()
                        .any(|e| matches!(e, ControllerEvent::SetAutoSaveAdopted(true))),
                    "expected AutoInitiate on 3rd clean green lap: {ev:?}"
                );
            }
        }
        assert!(ctrl.fuel_save_active());

        // Worker adopts StayOutSave into plans[0], committing it in flip_tracker.
        adv.held_for = 3;
        let mut t5 = base_tick(5);
        t5.push_margin_laps_to_target = Some(-0.4);
        t5.strategy = Some(StrategySnapshot {
            at_s: 500.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![adv.clone(), stay_plan(None)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(ctrl.tick(&t5).is_empty());

        // Target banked across 2 snapshots while plans[0] returns to StayOut: must emit
        // SetAutoSaveAdopted(false) + TargetBanked and NEVER an urgent StrategySpeechKind::StayOut.
        for (lap, at_s) in [(6_u32, 600.0), (7, 700.0)] {
            let mut t = base_tick(lap);
            t.push_margin_laps_to_target = Some(0.4);
            t.strategy = Some(StrategySnapshot {
                at_s,
                root_lap: ((at_s / 100.0).floor() as u32).max(1),
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 3,
                plans: vec![stay_plan(None)],
                advisory_save: None,
                rivals: Vec::new(),
            });
            let ev = ctrl.tick(&t);
            assert!(
                !ev.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(StrategySpeech {
                        kind: StrategySpeechKind::StayOut,
                        ..
                    }) | ControllerEvent::CancelStop { .. }
                )),
                "returning from StayOutSave to StayOut must never speak urgent StayOut: {ev:?}"
            );
            if lap == 7 {
                assert!(ev.iter().any(|e| matches!(
                    e,
                    ControllerEvent::SetAutoSaveAdopted(false)
                )));
                assert!(ev.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(StrategySpeech {
                        kind: StrategySpeechKind::FuelSave(FuelSaveSpeechKind::TargetBanked),
                        ..
                    })
                )));
            }
        }
        assert!(!ctrl.fuel_save_active());
    }

    #[tokio::test]
    async fn used_tyre_primary_preserves_spoken_compound_and_flat_clears_partial_tyres_by_corner() {
        use super::super::TyreFit;

        struct CapturePreparer {
            seen: std::sync::Mutex<Vec<PitSetup>>,
            outcomes: std::sync::Mutex<std::collections::VecDeque<Prepared>>,
        }
        impl PitPreparer for CapturePreparer {
            fn prepare(
                &self,
                setup: PitSetup,
                _fuel_only: bool,
                _press_anyway: bool,
            ) -> BoxFuture<'_, Prepared> {
                self.seen.lock().unwrap().push(setup);
                let next = self.outcomes.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }

        // Part A: scrubbed/used #1 set populates `tyres_by_corner` (tyres == None). Succeeding on
        // #1 must preserve `Some("Wet")` on `BoxNow.compound` instead of wiping it to `None`.
        let used_wet = TyreFit {
            compound: wet(),
            used_tread_pct: Some(82.0),
        };
        let used_service = PitServiceChoice {
            tyres: [
                Some(used_wet.clone()),
                Some(used_wet.clone()),
                Some(used_wet.clone()),
                Some(used_wet),
            ],
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
            post_stop_plan: None,
        };
        let used_primary = setup_from_service(&used_service, true, None, None, None, None, None);
        assert!(used_primary.tyres.is_none());
        assert!(used_primary.tyres_by_corner.is_some());
        let ok_prep = CapturePreparer {
            seen: std::sync::Mutex::new(Vec::new()),
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([Prepared {
                outcome: Outcome::Set,
                failed: Vec::new(),
                held_back: false,
                pressed: true,
            }])),
        };
        let res = execute_prepare_with_fallback(
            &ok_prep,
            used_primary,
            &[],
            &ToFinish::default(),
            None,
            false,
            false,
            false,
        )
        .await;
        let mut speech = urgent_speech("en", Some(45.0));
        let suffix = apply_prepare_outcome(&mut speech, &res);
        assert!(suffix.is_none());
        assert_eq!(
            speech.kind,
            StrategySpeechKind::BoxNow {
                compound: Some("Wet".into()),
                reason: BoxReason::Strategy,
            },
            "used-tyre #1 set must preserve spoken compound name: {res:?}"
        );

        // Part B: BoxReason::Flat with a partial fronts-only BoxNow must clear `tyres_by_corner`
        // so `corner_change` never sends `NoChange` to a punctured rear corner (both #1 and #2).
        let partial_service = PitServiceChoice {
            tyres: [
                Some(TyreFit {
                    compound: medium(),
                    used_tread_pct: None,
                }),
                Some(TyreFit {
                    compound: medium(),
                    used_tread_pct: None,
                }),
                None,
                None,
            ],
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
            post_stop_plan: None,
        };
        let partial_plan = PlanSummary {
            r#move: Move::BoxNow(partial_service.clone()),
            ..box_plan(1, medium(), false)
        };
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut flat_tick = base_tick(14);
        flat_tick.race.tire_flat_or_detached = true;
        flat_tick.strategy = Some(StrategySnapshot {
            at_s: 1400.0,
            root_lap: 14,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::Damage,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![partial_plan.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_flat = ctrl.tick(&flat_tick);
        match &ev_flat[0] {
            ControllerEvent::PrepareAndSpeak { setup, .. } => {
                assert!(
                    setup.tyres_by_corner.is_none() && setup.tyres.is_none(),
                    "flat tyre must clear partial tyres_by_corner containing None corners: {setup:?}"
                );
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }

        // Also check #2 fallback with forbid_no_change == true strips partial tyres_by_corner.
        let flat_prep = CapturePreparer {
            seen: std::sync::Mutex::new(Vec::new()),
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into()],
                    held_back: true,
                    pressed: false,
                },
                Prepared {
                    outcome: Outcome::Set,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: true,
                },
            ])),
        };
        let _ = execute_prepare_with_fallback(
            &flat_prep,
            PitSetup {
                fuel_mode: PitFuelMode::ToFinish,
                fuel_leave_l: None,
                energy_leave_pct: None,
                tyres: Some("Wet".into()),
                tyres_by_corner: None,
                repair: None,
                for_this_lap: true,
            },
            &[box_plan(1, wet(), true), partial_plan],
            &ToFinish::default(),
            None,
            false,
            true,
            true,
        )
        .await;
        let seen = flat_prep.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[1].tyres_by_corner.is_none() && seen[1].tyres.is_none(),
            "flat-tyre #2 fallback must clear partial tyres_by_corner: {:?}",
            seen[1]
        );

        // Part C: Urgent <18s compound correction emits updated phrase only when #2/#3 changed
        // the spoken compound (and stays silent when compound matched or on Flat where text is
        // identical).
        let sent_wet = urgent_speech("en", Some(10.0));
        let same_ok = PrepareResult {
            prepared: Prepared {
                outcome: Outcome::Set,
                failed: Vec::new(),
                held_back: false,
                pressed: true,
            },
            applied_compound: Some(Some("Wet".into())),
            failed_fields: Vec::new(),
        };
        assert_eq!(format_urgent_compound_correction(&sent_wet, &same_ok), None);

        let fallback_hard = PrepareResult {
            applied_compound: Some(Some("Hard".into())),
            ..same_ok.clone()
        };
        let corrected = format_urgent_compound_correction(&sent_wet, &fallback_hard);
        assert!(
            corrected.as_deref().is_some_and(|s| s.contains("Hard")),
            "expected Hard compound correction follow-up, got: {corrected:?}"
        );

        let mut sent_flat = sent_wet;
        sent_flat.kind = StrategySpeechKind::BoxNow {
            compound: Some("Wet".into()),
            reason: BoxReason::Flat,
        };
        assert_eq!(
            format_urgent_compound_correction(&sent_flat, &fallback_hard),
            None,
            "Flat fallback text omits compound and must not emit duplicate speech"
        );
    }

    #[test]
    fn approaching_stop_respects_keep_and_partial_tyre_actions() {
        let make_tick = |lap: u32, action: StopTyreAction| {
            let mut t = base_tick(lap);
            t.strategy = Some(StrategySnapshot {
                at_s: f64::from(lap) * 100.0,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 2,
                plans: vec![stay_plan(Some(StopForecast {
                    share: 0.95,
                    lap_p10: lap + 2,
                    lap_median: lap + 3,
                    lap_p90: lap + 4,
                    compound: medium(),
                    compound_share: 1.0,
                    tyre_action: action,
                }))],
                advisory_save: None,
            rivals: Vec::new(),
            });
            t
        };

        // Keep -> stages `no_change` and speaks fuel-only
        let mut ctrl_keep = StrategyController::new(ProactiveThresholds::default());
        let ev_keep = ctrl_keep.tick(&make_tick(28, StopTyreAction::Keep));
        match &ev_keep[0] {
            ControllerEvent::PrepareAndSpeak {
                setup,
                speech: Some(speech),
                ..
            } => {
                assert_eq!(setup.tyres.as_deref(), Some("no_change"));
                assert_eq!(
                    speech.kind,
                    StrategySpeechKind::ApproachingStop {
                        laps_until: 3,
                        compound: None,
                        staged: true,
                    }
                );
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }

        // Partial -> leaves `tyres: None` (fuel-only stage, no 4-tyre failure under low stock)
        let mut ctrl_partial = StrategyController::new(ProactiveThresholds::default());
        let ev_partial = ctrl_partial.tick(&make_tick(28, StopTyreAction::Partial));
        match &ev_partial[0] {
            ControllerEvent::PrepareAndSpeak {
                setup,
                speech: Some(speech),
                ..
            } => {
                assert_eq!(setup.tyres, None);
                assert_eq!(
                    speech.kind,
                    StrategySpeechKind::ApproachingStop {
                        laps_until: 3,
                        compound: Some("Medium".into()),
                        staged: true,
                    }
                );
            }
            other => panic!("expected PrepareAndSpeak, got {other:?}"),
        }
    }

    #[test]
    fn epoch_restart_or_abort_while_active_auto_clears_adoption() {
        use super::super::{Move, SaveGoal, StintFuelPlan};
        use crate::config::AutoFuelSaving;
        use crate::engineer::tool::derived::fuel_save::{CurvePoint, FuelSaveProfile};

        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 6.0,
                    dt_ideal_s: 0.2,
                    dt_fixed_s: 0.5,
                },
            ],
            s_max: 6.0,
            ranked_zones: Vec::new(),
            uses_energy: false,
            lap_burn: 3.5,
            wot_burn_rate: 0.05,
        };
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut ctrl_abort = StrategyController::new(ProactiveThresholds::default());
        for lap in 1..=3_u32 {
            let mut t = base_tick(lap);
            t.auto_fuel_saving = AutoFuelSaving::Auto;
            t.fuel_profile = Some(profile.clone());
            t.base_push_burn = Some(3.5);
            t.last_lap_feedback = Some(super::super::fuel_tracker::LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: Default::default(),
            });
            let _ = ctrl.tick(&t);
            let _ = ctrl_abort.tick(&t);
        }
        // Advisory save leads for 2 restarts with +14 s gain -> adopts ActiveAuto.
        let mut t4 = base_tick(4);
        t4.auto_fuel_saving = AutoFuelSaving::Auto;
        t4.fuel_profile = Some(profile.clone());
        t4.base_push_burn = Some(3.5);
        t4.strategy = Some(StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![stay_plan(None)],
            advisory_save: Some(PlanSummary {
                r#move: Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: StintFuelPlan::single_stint(1, 3.5),
                },
                rank: 1,
                expected: expected(),
                lead_over_next: Some(LeadDelta {
                    time_s_mean: 14.0,
                    time_s_se: 0.5,
                    pos_mean: 1.0,
                    pos_se: 0.1,
                }),
                lead_over_distinct_call: None,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }),
            rivals: Vec::new(),
        });
        let ev4 = ctrl.tick(&t4);
        assert!(
            ev4.contains(&ControllerEvent::SetAutoSaveAdopted(true)),
            "expected ActiveAuto adoption, got {ev4:?}"
        );
        assert!(ctrl.fuel_save_active());

        // The car can't save that much after all: the save is called off.
        let _ = ctrl_abort.tick(&t4);
        let mut t5 = t4.clone();
        t5.race.lap = 5;
        t5.fuel_profile.as_mut().unwrap().s_max = 1.0;
        let snap = t5.strategy.as_mut().unwrap();
        snap.at_s = 500.0;
        let save = snap.advisory_save.take().unwrap();
        snap.plans.insert(0, save);
        let ev5 = ctrl_abort.tick(&t5);
        assert!(ev5.contains(&ControllerEvent::CallOffSave), "{ev5:?}");
        assert!(!ctrl_abort.fuel_save_active());

        // Race restarts with a new ClockRollback epoch (same SessionId): controller must emit
        // SetAutoSaveAdopted(false) so strategy::worker does not stay adopted in the new race!
        let mut t_restart = base_tick(1);
        t_restart.epoch = 2;
        t_restart.auto_fuel_saving = AutoFuelSaving::Auto;
        let ev_restart = ctrl.tick(&t_restart);
        assert!(
            ev_restart.contains(&ControllerEvent::SetAutoSaveAdopted(false)),
            "epoch change while ActiveAuto must emit SetAutoSaveAdopted(false), got {ev_restart:?}"
        );
        assert!(!ctrl.fuel_save_active());

        // Until the worker starts afresh, the old race's acceptance is still there: clearing it
        // isn't the pilot cancelling.
        let adopted = ControllerEvent::SetAutoSaveAdopted(true);
        let mut t_stale = t_restart.clone();
        t_stale.race.session_time_s += 1.0;
        t_stale.orders.accept_save_plan = true;
        let _ = ctrl.tick(&t_stale);
        for lap in 1..=3_u32 {
            let mut t = base_tick(lap + 1);
            t.epoch = 2;
            t.last_lap_feedback = Some(super::super::fuel_tracker::LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: Default::default(),
            });
            let _ = ctrl.tick(&t);
        }
        let mut t_new = t4.clone();
        t_new.epoch = 2;
        let ev_new = ctrl.tick(&t_new);
        assert!(ev_new.contains(&adopted), "{ev_new:?}");
    }

    #[test]
    fn unnamed_braking_zone_omits_fake_turn_number_and_uses_no_zones_fallback() {
        use super::super::SaveGoal;
        use crate::engineer::strategy::fuel_tracker::FuelSaveCue;
        use crate::engineer::tool::derived::fuel_save::ZoneCue;

        let unnamed = vec![ZoneCue {
            turn_index: 2,
            name: "braking zone 2".into(),
            lift_m: 50.0,
            save_pct: 2.0,
        }];
        for lang in ["en", "de", "es", "ja"] {
            assert_eq!(
                localize_zones_for_tts(&unnamed, lang),
                None,
                "unmapped braking zone must not invent fake Turn N in {lang}"
            );
            let cue = FuelSaveCue {
                goal: SaveGoal::SkipFinalSplash,
                stint: 2,
                save_pct: 3.8,
                target_burn: 4.23,
                uses_energy: true,
                zones: unnamed.clone(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            };
            let fb = fuel_save_fallback_text(&FuelSaveSpeechKind::Initiate(cue.clone()), lang);
            assert!(
                !fb.to_ascii_lowercase().contains("braking zone")
                    && !fb.contains("Turn 2")
                    && !fb.contains("Kurve 2")
                    && !fb.contains("curva 2"),
                "unmapped fallback in {lang} must use no_zones phrasing without fake Turn 2: {fb}"
            );
            let moment = fuel_save_moment_text(&FuelSaveSpeechKind::Initiate(cue));
            assert!(
                !moment.to_ascii_lowercase().contains("braking zone"),
                "Motivation prompt must omit unmapped braking zone indices: {moment}"
            );
        }

        // Mapped track corners keep real names in Latin scripts and localize to real turn numbers in Japanese.
        let mapped = vec![ZoneCue {
            turn_index: 2,
            name: "Variante della Roggia".into(),
            lift_m: 100.0,
            save_pct: 2.0,
        }];
        assert_eq!(
            localize_zones_for_tts(&mapped, "en").as_deref(),
            Some("Variante della Roggia 100 meters")
        );
        let ja = localize_zones_for_tts(&mapped, "ja").expect("ja mapped turn");
        assert!(
            !ja.chars().any(|c| c.is_ascii_alphabetic()),
            "Japanese mapped fallback must have no ASCII letters: {ja}"
        );
        assert!(ja.contains('2'), "Japanese mapped fallback keeps real turn index: {ja}");
    }

    #[test]
    fn cancel_stop_urgent_tick_defers_fuel_tracker_instead_of_swallowing_initiate() {
        use super::super::{FuelTarget, Move, PitServiceChoice, SaveGoal, StintFuelPlan};
        use crate::config::AutoFuelSaving;
        use crate::engineer::tool::derived::fuel_save::{CurvePoint, FuelSaveProfile};

        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 6.0,
                    dt_ideal_s: 0.2,
                    dt_fixed_s: 0.5,
                },
            ],
            s_max: 6.0,
            ranked_zones: Vec::new(),
            uses_energy: false,
            lap_burn: 3.5,
            wot_burn_rate: 0.05,
        };
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        for lap in 1..=3_u32 {
            let mut t = base_tick(lap);
            t.auto_fuel_saving = AutoFuelSaving::Auto;
            t.fuel_profile = Some(profile.clone());
            t.base_push_burn = Some(3.5);
            t.last_lap_feedback = Some(super::super::fuel_tracker::LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: Default::default(),
            });
            let _ = ctrl.tick(&t);
        }

        // Lap 4: MustBox triggers `stop_requested = true`.
        let mut t_box = base_tick(4);
        t_box.auto_fuel_saving = AutoFuelSaving::Auto;
        t_box.fuel_profile = Some(profile.clone());
        t_box.base_push_burn = Some(3.5);
        t_box.strategy = Some(StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![PlanSummary {
                r#move: Move::BoxNow(PitServiceChoice::new_set(medium(), FuelTarget::ToFlag)),
                rank: 1,
                expected: expected(),
                lead_over_next: None,
                lead_over_distinct_call: Some(LeadDelta {
                    time_s_mean: 12.0,
                    time_s_se: 0.5,
                    pos_mean: 1.0,
                    pos_se: 0.1,
                }),
                leaves_on_wets: Some(false),
                lead_over_stay_out: None,
                stay_out_over_dry_cap: true,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let _ = ctrl.tick(&t_box);

        // Lap 4 (later): Strategy flips back to `StayOut` (`CancelStop` Urgent) on the SAME tick
        // `advisory_save` clears initiation gates! Must defer `run_fuel_tracker` so `AutoInitiate`
        // is NOT silently adopted with swallowed speech; the next tick must emit BOTH
        // `SetAutoSaveAdopted(true)` and `Speak(FuelSave(Initiate))`!
        let snap_cancel_and_adv = StrategySnapshot {
            at_s: 420.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![PlanSummary {
                lead_over_distinct_call: Some(LeadDelta {
                    time_s_mean: 12.0,
                    time_s_se: 0.5,
                    pos_mean: 1.0,
                    pos_se: 0.1,
                }),
                ..stay_plan(None)
            }],
            advisory_save: Some(PlanSummary {
                r#move: Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: StintFuelPlan::single_stint(1, 3.5),
                },
                rank: 1,
                expected: expected(),
                lead_over_next: Some(LeadDelta {
                    time_s_mean: 14.0,
                    time_s_se: 0.5,
                    pos_mean: 1.0,
                    pos_se: 0.1,
                }),
                lead_over_distinct_call: None,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }),
            rivals: Vec::new(),
        };
        let mut t_cancel = base_tick(4);
        t_cancel.race.session_time_s = 425.0;
        t_cancel.auto_fuel_saving = AutoFuelSaving::Auto;
        t_cancel.fuel_profile = Some(profile.clone());
        t_cancel.base_push_burn = Some(3.5);
        t_cancel.strategy = Some(snap_cancel_and_adv.clone());
        let ev_cancel = ctrl.tick(&t_cancel);
        assert!(
            ev_cancel
                .iter()
                .any(|e| matches!(e, ControllerEvent::CancelStop { speech: Some(_) })),
            "expected urgent CancelStop on flip back to StayOut: {ev_cancel:?}"
        );
        assert!(
            !ev_cancel.contains(&ControllerEvent::SetAutoSaveAdopted(true))
                && !ctrl.fuel_save_active(),
            "CancelStop urgent tick must defer FuelSaveTracker instead of adopting with swallowed speech: {ev_cancel:?}"
        );

        // Next tick (~1 s later): no urgent event -> FuelSaveTracker runs and emits BOTH adoption
        // and the Initiate radio call!
        let mut t_next = base_tick(4);
        t_next.race.session_time_s = 426.0;
        t_next.auto_fuel_saving = AutoFuelSaving::Auto;
        t_next.fuel_profile = Some(profile);
        t_next.base_push_burn = Some(3.5);
        t_next.strategy = Some(snap_cancel_and_adv);
        let ev_next = ctrl.tick(&t_next);
        assert!(
            ev_next.contains(&ControllerEvent::SetAutoSaveAdopted(true)),
            "deferred tick must adopt saving: {ev_next:?}"
        );
        assert!(
            ev_next.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s)
                    if matches!(s.kind, StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(_)))
            )),
            "deferred tick must speak FuelSave(Initiate) without losing the call: {ev_next:?}"
        );
    }

    #[test]
    fn urgent_box_now_tick_does_not_silently_adopt_idle_fuel_tracker() {
        use super::super::{FuelTarget, Move, PitServiceChoice, SaveGoal, StintFuelPlan};
        use crate::config::AutoFuelSaving;
        use crate::engineer::tool::derived::fuel_save::{CurvePoint, FuelSaveProfile};

        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 6.0,
                    dt_ideal_s: 0.2,
                    dt_fixed_s: 0.5,
                },
            ],
            s_max: 6.0,
            ranked_zones: Vec::new(),
            uses_energy: false,
            lap_burn: 3.5,
            wot_burn_rate: 0.05,
        };
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        for lap in 1..=3_u32 {
            let mut t = base_tick(lap);
            t.auto_fuel_saving = AutoFuelSaving::Auto;
            t.fuel_profile = Some(profile.clone());
            t.base_push_burn = Some(3.5);
            t.last_lap_feedback = Some(super::super::fuel_tracker::LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: Default::default(),
            });
            let _ = ctrl.tick(&t);
        }

        // Urgent BoxNow at plans[0] alongside qualifying StayOutSave in advisory_save while
        // tracker is Idle -> must NOT silently adopt saving with swallowed Initiate speech!
        let mut t4 = base_tick(4);
        t4.auto_fuel_saving = AutoFuelSaving::Auto;
        t4.fuel_profile = Some(profile);
        t4.base_push_burn = Some(3.5);
        t4.strategy = Some(StrategySnapshot {
            at_s: 400.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![PlanSummary {
                r#move: Move::BoxNow(PitServiceChoice::new_set(medium(), FuelTarget::ToFlag)),
                rank: 1,
                expected: expected(),
                lead_over_next: None,
                lead_over_distinct_call: Some(LeadDelta {
                    time_s_mean: 12.0,
                    time_s_se: 0.5,
                    pos_mean: 1.0,
                    pos_se: 0.1,
                }),
                leaves_on_wets: Some(false),
                lead_over_stay_out: None,
                stay_out_over_dry_cap: true,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }],
            advisory_save: Some(PlanSummary {
                r#move: Move::StayOutSave {
                    goal: SaveGoal::SkipFinalSplash,
                    plan: StintFuelPlan::single_stint(1, 3.5),
                },
                rank: 1,
                expected: expected(),
                lead_over_next: Some(LeadDelta {
                    time_s_mean: 14.0,
                    time_s_se: 0.5,
                    pos_mean: 1.0,
                    pos_se: 0.1,
                }),
                lead_over_distinct_call: None,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }),
            rivals: Vec::new(),
        });
        let ev4 = ctrl.tick(&t4);
        assert!(
            !ev4.contains(&ControllerEvent::SetAutoSaveAdopted(true)) && !ctrl.fuel_save_active(),
            "urgent BoxNow tick while tracker is Idle must NOT silently adopt saving without speaking Initiate: {ev4:?}"
        );

        // Next tick: even after switching to StayOut, while `speech_pending` is true (strategy
        // speech still in flight / waiting unstarted), tracker must still defer; once
        // `speech_pending` clears, it adopts AND speaks Initiate!
        let mut t5 = base_tick(4);
        t5.race.session_time_s = 405.0;
        t5.auto_fuel_saving = AutoFuelSaving::Auto;
        t5.fuel_profile = t4.fuel_profile.clone();
        t5.base_push_burn = Some(3.5);
        t5.speech_pending = true;
        t5.strategy = Some(StrategySnapshot {
            at_s: 404.0,
            root_lap: 5,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![stay_plan(None)],
            advisory_save: t4.strategy.as_ref().and_then(|s| s.advisory_save.clone()),
            rivals: Vec::new(),
        });
        let ev5 = ctrl.tick(&t5);
        assert!(
            !ev5.contains(&ControllerEvent::SetAutoSaveAdopted(true)) && !ctrl.fuel_save_active(),
            "speech_pending must keep deferring Idle fuel tracker: {ev5:?}"
        );

        t5.race.session_time_s = 408.0;
        t5.speech_pending = false;
        let ev6 = ctrl.tick(&t5);
        assert!(
            ev6.contains(&ControllerEvent::SetAutoSaveAdopted(true))
                && ev6.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(s)
                        if matches!(s.kind, StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(_)))
                )),
            "once speech_pending clears, tracker must adopt and speak Initiate: {ev6:?}"
        );
    }

    #[test]
    fn normal_approaching_stop_defers_fuel_tracker_until_speech_pending_clears() {
        use crate::engineer::strategy::{
            SaveGoal, StintFuelPlan,
            search::{StopForecast, StopTyreAction},
        };
        use crate::engineer::strategy::fuel_tracker::LapFeedback;
        use crate::engineer::tool::derived::fuel_save::{
            CurvePoint, FuelSaveProfile, LapSavingObs,
        };

        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let profile = FuelSaveProfile {
            curve: vec![
                CurvePoint {
                    save_pct: 0.0,
                    dt_ideal_s: 0.0,
                    dt_fixed_s: 0.0,
                },
                CurvePoint {
                    save_pct: 6.0,
                    dt_ideal_s: 0.2,
                    dt_fixed_s: 0.5,
                },
            ],
            uses_energy: false,
            lap_burn: 3.5,
            wot_burn_rate: 0.05,
            s_max: 6.0,
            ranked_zones: Vec::new(),
        };
        let stop_med_20 = || StopForecast {
            lap_median: 20,
            lap_p10: 19,
            lap_p90: 21,
            share: 0.9,
            compound: medium(),
            compound_share: 0.9,
            tyre_action: StopTyreAction::FullSet,
        };
        // Warm up 3 clean green laps (far from stop so ApproachingStop doesn't fire yet).
        for lap in 1..=3 {
            let mut t = base_tick(lap);
            t.auto_fuel_saving = AutoFuelSaving::Auto;
            t.fuel_profile = Some(profile.clone());
            t.base_push_burn = Some(3.5);
            t.last_lap_feedback = Some(LapFeedback {
                lap,
                clean_green: true,
                actual_burn: Some(3.5),
                obs: LapSavingObs::default(),
            });
            t.strategy = Some(StrategySnapshot {
                at_s: lap as f64 * 100.0,
                root_lap: lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 2,
                plans: vec![stay_plan(Some(stop_med_20()))],
                advisory_save: None,
                rivals: Vec::new(),
            });
            let _ = ctrl.tick(&t);
        }

        // Lap 18: StayOut enters the approaching-stop window (lap 20 -> 2 laps away) AND a
        // qualifying StayOutSave advisory appears on the same tick. ApproachingStop (Normal) must
        // be emitted alone and FuelSaveTracker must defer (not emit a competing FuelSave call!).
        let adv = PlanSummary {
            r#move: Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 3.5),
            },
            rank: 1,
            expected: expected(),
            lead_over_next: Some(LeadDelta {
                time_s_mean: 14.0,
                time_s_se: 0.5,
                pos_mean: 1.0,
                pos_se: 0.1,
            }),
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        let mut t18 = base_tick(18);
        t18.auto_fuel_saving = AutoFuelSaving::Auto;
        t18.fuel_profile = Some(profile);
        t18.base_push_burn = Some(3.5);
        t18.strategy = Some(StrategySnapshot {
            at_s: 1800.0,
            root_lap: 18,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![stay_plan(Some(stop_med_20()))],
            advisory_save: Some(adv),
            rivals: Vec::new(),
        });
        let ev18 = ctrl.tick(&t18);
        assert!(
            ev18.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(s),
                    ..
                } if matches!(s.kind, StrategySpeechKind::ApproachingStop { .. })
            )),
            "ApproachingStop must fire on lap 18: {ev18:?}"
        );
        assert!(
            !ev18.contains(&ControllerEvent::SetAutoSaveAdopted(true))
                && !ev18.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(s)
                        if matches!(s.kind, StrategySpeechKind::FuelSave(_))
                )),
            "Normal ApproachingStop tick must defer FuelSaveTracker so FuelSave cannot drop ApproachingStop: {ev18:?}"
        );

        // Next tick while ApproachingStop is still in flight / unstarted (`speech_pending = true`):
        // tracker must keep deferring.
        t18.race.session_time_s = 1802.0;
        t18.speech_pending = true;
        let ev18_pending = ctrl.tick(&t18);
        assert!(
            !ev18_pending.contains(&ControllerEvent::SetAutoSaveAdopted(true))
                && !ctrl.fuel_save_active(),
            "speech_pending from Normal ApproachingStop must keep deferring FuelSaveTracker: {ev18_pending:?}"
        );

        // Once ApproachingStop starts playing (`speech_pending = false`), FuelSaveTracker adopts
        // and speaks Initiate cleanly.
        t18.race.session_time_s = 1806.0;
        t18.speech_pending = false;
        let ev18_clear = ctrl.tick(&t18);
        assert!(
            ev18_clear.contains(&ControllerEvent::SetAutoSaveAdopted(true))
                && ev18_clear.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(s)
                        if matches!(s.kind, StrategySpeechKind::FuelSave(FuelSaveSpeechKind::Initiate(_)))
                )),
            "once speech_pending clears, FuelSaveTracker must adopt and speak Initiate: {ev18_clear:?}"
        );
    }

    #[test]
    fn stay_out_save_to_stay_out_follows_shift_refreshes_staged_compound() {
        use crate::engineer::strategy::{
            SaveGoal, StintFuelPlan,
            search::{StopForecast, StopTyreAction},
        };

        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let wet = || Compound {
            name: "Wet".into(),
            wet: true,
        };
        let save_plan = PlanSummary {
            r#move: Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: StintFuelPlan::single_stint(1, 3.5),
            },
            rank: 1,
            expected: expected(),
            lead_over_next: None,
            lead_over_distinct_call: Some(LeadDelta {
                time_s_mean: 10.0,
                time_s_se: 0.5,
                pos_mean: 0.5,
                pos_se: 0.1,
            }),
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 2,
            hinges_on: Vec::new(),
            follows: Some(StopForecast {
                lap_median: 20,
                lap_p10: 19,
                lap_p90: 21,
                share: 0.9,
                compound: medium(),
                compound_share: 0.9,
                tyre_action: StopTyreAction::FullSet,
            }),
            outlap_traffic: None,
        };

        // Stage lap 20 Medium while StayOutSave leads.
        let mut t18 = base_tick(18);
        t18.strategy = Some(StrategySnapshot {
            at_s: 1800.0,
            root_lap: 18,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 2,
            plans: vec![save_plan],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev18 = ctrl.tick(&t18);
        assert!(
            ev18.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(s),
                    ..
                } if matches!(s.kind, StrategySpeechKind::ApproachingStop { .. })
            )),
            "expected ApproachingStop staging on lap 18: {ev18:?}"
        );

        // Rain starts: plans[0] switches to plain StayOut with follows = (Wet, lap 19) across
        // 3 re-roots -> must refresh staged pit menu to Wet and emit StopShifted!
        let mut shifted_to_wet = false;
        for n in 0..3 {
            let mut t = base_tick(18);
            t.race.session_time_s = 1810.0 + 10.0 * n as f64;
            let mut p = stay_plan(Some(StopForecast {
                lap_median: 19,
                lap_p10: 18,
                lap_p90: 20,
                share: 0.9,
                compound: wet(),
                compound_share: 0.9,
                tyre_action: StopTyreAction::FullSet,
            }));
            p.lead_over_distinct_call = Some(LeadDelta {
                time_s_mean: 12.0,
                time_s_se: 0.5,
                pos_mean: 0.8,
                pos_se: 0.1,
            });
            t.strategy = Some(StrategySnapshot {
                at_s: 1810.0 + 10.0 * n as f64,
                root_lap: 18,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 2,
                plans: vec![p],
                advisory_save: None,
                rivals: Vec::new(),
            });
            let ev = ctrl.tick(&t);
            if ev.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(s),
                    ..
                } if matches!(
                    &s.kind,
                    StrategySpeechKind::StopShifted {
                        lap_median: 19,
                        compound: Some(c),
                    } if c == "Wet"
                )
            )) {
                shifted_to_wet = true;
            }
        }
        assert!(
            shifted_to_wet,
            "StayOutSave -> StayOut switching follows from Medium L20 to Wet L19 must refresh staged menu and emit StopShifted"
        );
    }

    #[test]
    fn stale_lap_or_pit_stops_box_now_snapshot_is_rejected() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Case 1: in-lane lap-30/0-stop BoxNow snapshot arrives after pit exit (lap 31, 1 stop).
        let mut exit_tick = base_tick(31);
        exit_tick.race.pit_stops = 1;
        exit_tick.race.in_pit_lane = false;
        exit_tick.race.session_time_s = 3180.0;
        exit_tick.strategy = Some(StrategySnapshot {
            at_s: 3116.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: true,
            wake_event: WakeEvent::RivalPitStateChanged {
                vehicle_id: 42,
                pit: super::super::RivalPit::Entered,
            },
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev1 = ctrl.tick(&exit_tick);
        assert!(
            ev1.is_empty(),
            "stale lap-30/0-stop in-lane BoxNow must be rejected after pit exit: {ev1:?}"
        );

        // Case 2: 80 ms LMU pit-exit window where `in_pit_lane` cleared before `pit_stops` rose:
        // an in-lane non-OurStopFinished root (lap 31, 0 stops, in_pit_lane = true) must still be
        // rejected even though `root_lap` and `root_pit_stops` temporarily match.
        let mut ctrl2 = StrategyController::new(ProactiveThresholds::default());
        let mut gap_tick = base_tick(31);
        gap_tick.race.pit_stops = 0;
        gap_tick.race.in_pit_lane = false;
        gap_tick.race.session_time_s = 3173.55;
        gap_tick.strategy = Some(StrategySnapshot {
            at_s: 3116.0,
            root_lap: 31,
            root_pit_stops: 0,
            root_in_pit_lane: true,
            wake_event: WakeEvent::RivalPitStateChanged {
                vehicle_id: 42,
                pit: super::super::RivalPit::Entered,
            },
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev2 = ctrl2.tick(&gap_tick);
        assert!(
            ev2.is_empty(),
            "in-pit-lane non-OurStopFinished root must be rejected in the pit-exit gap: {ev2:?}"
        );
    }

    #[test]
    fn in_pit_lane_our_stop_finished_snapshot_is_still_accepted() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut in_pit = base_tick(15);
        in_pit.race.session_time_s = 1000.0;
        in_pit.race.in_pit_lane = true;
        assert!(ctrl.tick(&in_pit).is_empty());

        // In 24/62 LMU stops, `in_pit_lane` still read 1 on the tick `pit_stops` rose, so the
        // `OurStopFinished` root has `root_in_pit_lane = true` and `root_pit_stops = 1`.
        let mut exit_tick = base_tick(16);
        exit_tick.race.session_time_s = 1020.0;
        exit_tick.race.pit_stops = 1;
        exit_tick.race.in_pit_lane = false;
        exit_tick.strategy = Some(StrategySnapshot {
            at_s: 1019.98,
            root_lap: 16,
            root_pit_stops: 1,
            root_in_pit_lane: true,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, wet(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&exit_tick);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                }
            )),
            "OurStopFinished root stamped while in_pit_lane=true must still be accepted: {ev:?}"
        );
    }

    #[test]
    fn mid_stint_previous_lap_box_now_is_rejected_while_stay_out_is_accepted() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // On lap 20, a stale lap-19 BoxNow must not trigger a pit stop.
        let mut t20 = base_tick(20);
        t20.race.pit_stops = 0;
        t20.strategy = Some(StrategySnapshot {
            at_s: 1850.0,
            root_lap: 19,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), true)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(
            ctrl.tick(&t20).is_empty(),
            "previous-lap BoxNow snapshot must be rejected on lap 20"
        );

        // On lap 20, a lap-19 StayOut snapshot with approaching stop on lap 22 is still valid.
        t20.strategy = Some(StrategySnapshot {
            at_s: 1850.0,
            root_lap: 19,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 22,
                lap_p10: 21,
                lap_p90: 23,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&t20);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::ApproachingStop { laps_until: 2, .. },
                        ..
                    }),
                    ..
                }
            )),
            "same-stint previous-lap StayOut snapshot must still be accepted: {ev:?}"
        );
    }

    #[test]
    fn pit_exit_announces_active_fuel_target_after_non_default_order() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stint 1 had an explicit 6% save order; default_fuel is Auto.
        let mut s1 = base_tick(30);
        s1.orders
            .stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::SavePct(6.0).into());
        let _ = ctrl.tick(&s1);

        // Pit stop completes into Stint 2 (stint 1 cleared by orders.on_pit_stop_finished(2)).
        let mut in_pit = base_tick(30);
        in_pit.race.in_pit_lane = true;
        let _ = ctrl.tick(&in_pit);

        let mut exit = base_tick(31);
        exit.race.pit_stops = 1;
        exit.race.in_pit_lane = false;
        exit.strategy = Some(StrategySnapshot {
            at_s: 3100.0,
            root_lap: 31,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay_plan(None)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&exit);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::PitExitBrief {
                        stint: 2,
                        action: PitExitFuelAction::Push {
                            explicit_order: false,
                        },
                        ..
                    },
                    ..
                })
            )),
            "pit exit after a stint with explicit fuel orders must emit PitExitBrief: {ev:?}"
        );

        // Also announce when `default_fuel = Push` remains active on exit into Stint 3.
        let mut in_pit2 = base_tick(45);
        in_pit2.race.pit_stops = 1;
        in_pit2.race.in_pit_lane = true;
        in_pit2.orders.default_fuel = super::super::orders::StintFuelTarget::Push.into();
        let _ = ctrl.tick(&in_pit2);

        let mut exit2 = base_tick(46);
        exit2.race.pit_stops = 2;
        exit2.race.in_pit_lane = false;
        exit2.race.session_time_s = 4600.0;
        exit2.orders.default_fuel = super::super::orders::StintFuelTarget::Push.into();
        // Exercise the PIT_EXIT_BRIEF_WAIT_S fallback when no post-stop strategy snapshot arrives.
        assert!(ctrl.tick(&exit2).is_empty());
        exit2.race.session_time_s = 4600.0 + PIT_EXIT_BRIEF_WAIT_S;
        let ev2 = ctrl.tick(&exit2);
        assert!(
            ev2.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::PitExitBrief {
                        stint: 3,
                        action: PitExitFuelAction::Push {
                            explicit_order: true,
                        },
                        ..
                    },
                    ..
                })
            )),
            "pit exit with active race-wide Push order must state Push on stint 3: {ev2:?}"
        );
    }

    #[test]
    fn staged_stop_fires_box_this_lap_on_stop_lap_without_fresh_root() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stage a lap-30 stop on lap 27 via ApproachingStop.
        let mut t27 = base_tick(27);
        t27.strategy = Some(StrategySnapshot {
            at_s: 2500.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev27 = ctrl.tick(&t27);
        assert!(
            ev27.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::ApproachingStop { laps_until: 3, .. },
                        ..
                    }),
                    ..
                }
            )),
            "expected ApproachingStop on lap 27: {ev27:?}"
        );

        // Advance to lap 30 approaching pit entry with no fresh lap-30 snapshot (`None`, simulating a slow search).
        let mut t30 = base_tick(30);
        t30.strategy = None;
        t30.time_to_pit_entry_s = Some(30.0);
        let ev30 = ctrl.tick(&t30);
        assert!(
            ev30.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    press_anyway: true,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        strategy_move_id: None,
                        ..
                    }),
                    ..
                } if setup.for_this_lap
            )),
            "staged stop must fire BoxNow on lap 30 even without a fresh root: {ev30:?}"
        );

        // Subsequent tick on lap 30 must not fire a duplicate BoxNow.
        let ev30_again = ctrl.tick(&t30);
        assert!(
            !ev30_again.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                } | ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::BoxNow { .. },
                    ..
                })
            )),
            "staged lap-0 BoxNow must only fire once per (lap, pit_stops): {ev30_again:?}"
        );
    }

    #[test]
    fn fresh_stay_out_on_stop_lap_suppresses_staged_lap0_call() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stage a lap-30 stop on lap 27.
        let mut t27 = base_tick(27);
        t27.strategy = Some(StrategySnapshot {
            at_s: 2500.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let _ = ctrl.tick(&t27);

        // On lap 30, a fresh lap-30 StayOut snapshot says the stop shifted to lap 32.
        let mut t30 = base_tick(30);
        t30.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 32,
                lap_p10: 31,
                lap_p90: 33,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev30 = ctrl.tick(&t30);
        assert!(
            !ev30.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                } if setup.for_this_lap
            )),
            "fresh lap-30 StayOut snapshot must suppress staged lap-0 BoxNow: {ev30:?}"
        );
    }

    #[test]
    fn fallback_zone_tts_localizes_turn_prefix_and_metres_in_spanish() {
        let zones = vec![
            ZoneCue {
                turn_index: 5,
                name: "T5 Outer Loop".into(),
                lift_m: 150.0,
                save_pct: 3.0,
            },
            ZoneCue {
                turn_index: 11,
                name: "T11".into(),
                lift_m: 75.0,
                save_pct: 1.5,
            },
        ];
        let text = localize_zones_for_tts(&zones, "es").expect("localized zones");
        assert!(!text.contains("T5"), "raw abbreviation leaked: {text}");
        assert!(!text.contains("T11"), "raw abbreviation leaked: {text}");
        assert!(
            !text.contains(" m,") && !text.ends_with(" m"),
            "bare metric unit leaked: {text}"
        );
        assert!(
            text.contains("curva 5") && text.contains("curva 11") && text.contains("metros"),
            "expected localized Spanish turn and metre words: {text}"
        );
    }

    #[test]
    fn heavy_bodywork_or_aero_damage_emits_one_time_spoken_callout() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let t0 = base_tick(10);
        assert!(ctrl.tick(&t0).is_empty());

        // Heavy impact: body_damage 0 -> 2, aero_damage 0.0 -> 0.049.
        let mut damaged = base_tick(54);
        damaged.race.body_damage = 2;
        damaged.race.aero_damage = 0.049;
        let ev = ctrl.tick(&damaged);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::BodyworkDamage {
                        body_damage: 2,
                        aero_pct: 5,
                        aero_confirmed_zero: false,
                    },
                    ..
                })
            )),
            "heavy bodywork/aero damage must emit BodyworkDamage callout: {ev:?}"
        );

        // Same damage level on the next tick does not repeat.
        let ev_repeat = ctrl.tick(&damaged);
        assert!(
            !ev_repeat.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::BodyworkDamage { .. },
                    ..
                })
            )),
            "same bodywork damage level must not repeat: {ev_repeat:?}"
        );

        // Worsening damage emits again.
        let mut worse = base_tick(55);
        worse.race.body_damage = 4;
        worse.race.aero_damage = 0.09;
        let ev_worse = ctrl.tick(&worse);
        assert!(
            ev_worse.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::BodyworkDamage {
                        body_damage: 4,
                        aero_pct: 9,
                        aero_confirmed_zero: false,
                    },
                    ..
                })
            )),
            "worsening bodywork/aero damage must emit updated callout: {ev_worse:?}"
        );
    }

    #[tokio::test]
    async fn fallback_prepare_preserves_pressed_flag_from_first_attempt() {
        let fallback_plans = vec![box_plan(1, wet(), false), box_plan(2, hard(), false)];
        let primary = PitSetup {
            fuel_mode: PitFuelMode::ToFinish,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: Some("Wet".into()),
            tyres_by_corner: None,
            repair: None,
            for_this_lap: true,
        };
        // #1 fails tyres but presses Pit Request (press_anyway = true); #2 succeeds from
        // StopRequested so attempt.pressed == false. Result must preserve pressed == true!
        let preparer = MockPreparer {
            outcomes: std::sync::Mutex::new(std::collections::VecDeque::from([
                Prepared {
                    outcome: Outcome::Incomplete,
                    failed: vec!["tyres".into()],
                    held_back: false,
                    pressed: true,
                },
                Prepared {
                    outcome: Outcome::Set,
                    failed: Vec::new(),
                    held_back: false,
                    pressed: false,
                },
            ])),
        };
        let res = execute_prepare_with_fallback(
            &preparer,
            primary,
            &fallback_plans,
            &ToFinish::default(),
            None,
            false,
            true,
            false,
        )
        .await;
        assert_eq!(res.prepared.outcome, Outcome::Set);
        assert!(
            res.prepared.pressed,
            "pressed=true from #1 must be preserved when #2 succeeds on StopRequested"
        );
    }

    #[test]
    fn lap0_staged_stop_restages_on_drifted_snapshot_and_waits_for_pit_entry_approach() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stage a lap-30 stop on lap 27.
        let mut t27 = base_tick(27);
        t27.strategy = Some(StrategySnapshot {
            at_s: 2500.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let _ = ctrl.tick(&t27);

        // (a) Early on lap 30 (70 s to pit entry), with no lap-30 root yet, wait for search!
        let mut t30_early = base_tick(30);
        t30_early.strategy = None;
        t30_early.time_to_pit_entry_s = Some(70.0);
        let ev_early = ctrl.tick(&t30_early);
        assert!(
            !ev_early.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                }
            )),
            "lap-0 fallback must wait early in lap 30 to let lap-30 search settle: {ev_early:?}"
        );

        // (b) If a still-valid lap-29 StayOut snapshot drifted the stop to lap 31 (1-lap drift,
        // below follows_min_lap_shift), do NOT fire BoxNow on lap 30 even near pit entry!
        let mut t30_drifted = base_tick(30);
        t30_drifted.time_to_pit_entry_s = Some(25.0);
        t30_drifted.strategy = Some(StrategySnapshot {
            at_s: 2700.0,
            root_lap: 29,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 31,
                lap_p10: 30,
                lap_p90: 32,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_drifted = ctrl.tick(&t30_drifted);
        assert!(
            !ev_drifted.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                }
            )),
            "valid lap-29 snapshot showing stop moved to lap 31 must re-stage instead of boxing on lap 30: {ev_drifted:?}"
        );
    }

    #[test]
    fn lap0_staged_stop_followed_by_agreeing_box_now_does_not_double_call() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stage lap 30 Medium on lap 27.
        let mut t27 = base_tick(27);
        t27.strategy = Some(StrategySnapshot {
            at_s: 2500.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let _ = ctrl.tick(&t27);

        // Lap 30 approaching pit entry with no fresh root -> lap-0 fallback fires once.
        let mut t30_fb = base_tick(30);
        t30_fb.strategy = None;
        t30_fb.time_to_pit_entry_s = Some(30.0);
        let ev_fb = ctrl.tick(&t30_fb);
        assert!(
            ev_fb.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                }
            )),
            "expected lap-0 fallback near pit entry: {ev_fb:?}"
        );

        // Moments later, lap-30 search settles agreeing on BoxNow(Medium). Must NOT double-call!
        let mut t30_settled = base_tick(30);
        t30_settled.time_to_pit_entry_s = Some(25.0);
        t30_settled.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_settled = ctrl.tick(&t30_settled);
        assert!(
            !ev_settled.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                } | ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::BoxNow { .. },
                    ..
                })
            )),
            "agreeing lap-30 BoxNow(Medium) after lap-0 fallback must not double-call: {ev_settled:?}"
        );
    }

    #[test]
    fn pit_exit_gap_rejects_pre_pit_on_track_box_now_and_defers_post_stop_for_final_stint_fuel() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stint 1 has an explicit save order and heavy bodywork damage.
        let mut s1 = base_tick(30);
        s1.race.session_time_s = 3050.0;
        s1.race.body_damage = 2;
        s1.orders
            .stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::SavePct(6.0).into());
        s1.orders.final_stint_fuel = Some(super::super::orders::StintFuelTarget::Push.into());
        let _ = ctrl.tick(&s1);

        // Enter pit lane at t = 3080.
        let mut in_pit = base_tick(30);
        in_pit.race.session_time_s = 3080.0;
        in_pit.race.in_pit_lane = true;
        in_pit.race.body_damage = 2;
        in_pit.orders = s1.orders.clone();
        let _ = ctrl.tick(&in_pit);

        // (a) Drive-through / 80 ms pit-exit gap before pit_stops rises (still lap 30, pit_stops=0)
        // with a pre-pit on-track BoxNow snapshot (at_s=3050, !root_in_pit_lane, root_lap=30):
        // must NOT fire phantom BoxNow, must NOT fire PostStopFuelTarget, and must NOT re-report
        // existing bodywork damage!
        let mut gap_tick = base_tick(30);
        gap_tick.race.session_time_s = 3120.0;
        gap_tick.race.in_pit_lane = false;
        gap_tick.race.pit_stops = 0;
        gap_tick.race.body_damage = 2;
        gap_tick.orders = s1.orders.clone();
        gap_tick.strategy = Some(StrategySnapshot {
            at_s: 3050.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_plan(1, medium(), false)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_gap = ctrl.tick(&gap_tick);
        assert!(
            ev_gap.is_empty(),
            "80ms pit-exit gap / drive-through must emit neither BoxNow, PostStopFuelTarget, nor duplicate damage: {ev_gap:?}"
        );

        // (b) 80 ms later pit_stops increments 0 -> 1, entering final stint with final_stint_fuel=Push.
        // Without a post-stop snapshot yet, defer PostStopFuelTarget rather than announcing Auto.
        let mut exit_no_snap = base_tick(31);
        exit_no_snap.race.session_time_s = 3121.0;
        exit_no_snap.race.pit_stops = 1;
        exit_no_snap.race.in_pit_lane = false;
        exit_no_snap.orders.final_stint_fuel = Some(super::super::orders::StintFuelTarget::Push.into());
        let ev_no_snap = ctrl.tick(&exit_no_snap);
        assert!(
            !ev_no_snap.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::PitExitBrief { .. },
                    ..
                })
            )),
            "with final_stint_fuel set and no post-stop snapshot yet, defer announcement: {ev_no_snap:?}"
        );

        // Post-stop StayOut snapshot (reaches flag -> is_final_stint = true) arrives -> announces Push!
        let mut exit_with_snap = exit_no_snap.clone();
        exit_with_snap.race.session_time_s = 3125.0;
        exit_with_snap.strategy = Some(StrategySnapshot {
            at_s: 3125.0,
            root_lap: 31,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(None)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_post = ctrl.tick(&exit_with_snap);
        assert!(
            ev_post.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::PitExitBrief {
                        stint: 2,
                        action: PitExitFuelAction::Push {
                            explicit_order: true,
                        },
                        ..
                    },
                    ..
                })
            )),
            "entering final stint with final_stint_fuel=Push must announce Push: {ev_post:?}"
        );
    }

    #[test]
    fn simultaneous_suspension_and_bodywork_damage_does_not_overwrite_suspension_call() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut hit = base_tick(25);
        hit.race.suspension_damage = 0.20;
        hit.race.body_damage = 2;
        hit.race.aero_damage = 0.05;
        let ev = ctrl.tick(&hit);
        let speaks: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, ControllerEvent::Speak(_)))
            .collect();
        assert_eq!(
            speaks.len(),
            1,
            "single impact must not emit two competing Normal calls in the same tick: {ev:?}"
        );
        assert!(
            matches!(
                speaks[0],
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::SuspensionDamage { pct: 20 },
                    ..
                })
            ),
            "suspension damage must win over bodywork on same impact: {ev:?}"
        );
        // Same damage next tick must not emit a trailing BodyworkDamage call for the same crash.
        assert!(ctrl.tick(&hit).is_empty());
    }

    #[test]
    fn pit_stop_incrementing_in_pit_lane_announces_post_stop_target_and_resets_damage() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stint 1: explicit saving order + moderate suspension & heavy bodywork damage reported.
        let mut s1 = base_tick(29);
        s1.race.session_time_s = 2900.0;
        s1.race.suspension_damage = 0.20;
        s1.race.body_damage = 2;
        s1.orders
            .stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::SavePct(6.0).into());
        let ev1 = ctrl.tick(&s1);
        assert!(ev1.iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(StrategySpeech {
                kind: StrategySpeechKind::SuspensionDamage { pct: 20 },
                ..
            })
        )));

        // Enter pit lane with pit_stops still 0.
        let mut enter = base_tick(30);
        enter.race.session_time_s = 3000.0;
        enter.race.in_pit_lane = true;
        enter.race.pit_stops = 0;
        assert!(ctrl.tick(&enter).is_empty());

        // Standard LMU/rF2 ordering: pit_stops increments 0 -> 1 WHILE STILL IN PIT LANE.
        let mut service_done_in_lane = enter.clone();
        service_done_in_lane.race.session_time_s = 3040.0;
        service_done_in_lane.race.pit_stops = 1;
        service_done_in_lane.race.in_pit_lane = true;
        service_done_in_lane.orders.on_pit_stop_finished(2);
        assert!(ctrl.tick(&service_done_in_lane).is_empty());

        // Exit pit lane onto track (in_pit_lane = false, pit_stops = 1): must announce
        // PostStopFuelTarget for stint 2 (Auto) and reset reported damage thresholds!
        let mut exit = base_tick(31);
        exit.race.session_time_s = 3055.0;
        exit.race.pit_stops = 1;
        exit.race.in_pit_lane = false;
        exit.strategy = Some(StrategySnapshot {
            at_s: 3055.0,
            root_lap: 31,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay_plan(None)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_exit = ctrl.tick(&exit);
        assert!(
            ev_exit.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::PitExitBrief {
                        stint: 2,
                        action: PitExitFuelAction::Push {
                            explicit_order: false,
                        },
                        ..
                    },
                    ..
                })
            )),
            "in-lane pit_stops increment must still announce PitExitBrief on exit: {ev_exit:?}"
        );

        // Fresh lower suspension damage (12% < old 20%) on stint 2 must now be reported!
        let mut s2_hit = exit.clone();
        s2_hit.race.session_time_s = 3100.0;
        s2_hit.race.suspension_damage = 0.12;
        let ev_hit = ctrl.tick(&s2_hit);
        assert!(
            ev_hit.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::SuspensionDamage { pct: 12 },
                    ..
                })
            )),
            "damage thresholds must reset after in-lane pit_stops increment: {ev_hit:?}"
        );
    }

    #[test]
    fn lap0_staged_stop_clears_when_valid_stay_out_drops_follows_and_matches_keep_tyres_text() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Stage stop for lap 30 on lap 27.
        let mut t27 = base_tick(27);
        t27.race.session_time_s = 2700.0;
        t27.strategy = Some(StrategySnapshot {
            at_s: 2700.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.90,
                compound: medium(),
                compound_share: 0.90,
                tyre_action: StopTyreAction::Keep,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t27).is_empty());

        // On lap 29, settled StayOut drops `follows` (fuel saving / FCY eliminated the splash stop).
        let mut t29 = base_tick(29);
        t29.race.session_time_s = 2900.0;
        t29.strategy = Some(StrategySnapshot {
            at_s: 2900.0,
            root_lap: 29,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(None)],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let _ = ctrl.tick(&t29);

        // On lap 30 approaching pit entry without a lap-30 root yet, must NOT fire BoxNow!
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2980.0;
        t30.time_to_pit_entry_s = Some(20.0);
        t30.strategy = t29.strategy.clone();
        let ev30 = ctrl.tick(&t30);
        assert!(
            !ev30.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )),
            "eliminated follows on valid StayOut must clear staged stop before lap-0 fallback: {ev30:?}"
        );

        // Also check keep-tyres lap-0 fallback commit matches `call_text(&Move::BoxNow(keep))`.
        let keep_move = Move::BoxNow(PitServiceChoice {
            tyres: [None, None, None, None],
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
            post_stop_plan: None,
        });
        assert_eq!(call_text(&keep_move), "box now: keep the tyres");
    }

    #[test]
    fn same_tick_approaching_stop_does_not_swallow_damage_call() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Same tick triggers BOTH ApproachingStop (Section 5) and SuspensionDamage (Section 4).
        let mut t = base_tick(27);
        t.race.session_time_s = 2700.0;
        t.race.suspension_damage = 0.20;
        t.strategy = Some(StrategySnapshot {
            at_s: 2700.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.90,
                compound: medium(),
                compound_share: 0.90,
                tyre_action: StopTyreAction::Keep,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev1 = ctrl.tick(&t);
        let speech_count = ev1
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ControllerEvent::Speak(_)
                        | ControllerEvent::PrepareAndSpeak {
                            speech: Some(_),
                            ..
                        }
                )
            })
            .count();
        assert_eq!(
            speech_count, 1,
            "same tick must emit only one Normal speech call so ApproachingStop does not overwrite damage: {ev1:?}"
        );
        assert!(
            ev1.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::ApproachingStop { .. },
                        ..
                    }),
                    ..
                }
            )),
            "ApproachingStop should emit on tick 1: {ev1:?}"
        );

        // Next tick (once radio is free): SuspensionDamage must still fire (not swallowed)!
        let mut t2 = t.clone();
        t2.race.session_time_s = 2705.0;
        let ev2 = ctrl.tick(&t2);
        assert!(
            ev2.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::SuspensionDamage { pct: 20 },
                    ..
                })
            )),
            "deferred SuspensionDamage must emit on the next free tick: {ev2:?}"
        );
    }

    #[test]
    fn lap0_staged_stop_not_cancelled_by_retained_prev_lap_stay_out_snapshot() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Clear-lead StayOut snapshot staging a lap-30 stop (both lap 27 and retained lap 29).
        let make_stay_30 = |root_lap: u32, at_s: f64| {
            let mut p = stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }));
            p.lead_over_next = Some(LeadDelta {
                pos_mean: 1.5,
                pos_se: 0.1,
                time_s_mean: 12.0,
                time_s_se: 0.5,
            });
            p.lead_over_distinct_call = p.lead_over_next;
            p.held_for = 3;
            StrategySnapshot {
                at_s,
                root_lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 4,
                plans: vec![p],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Stage stop on lap 27.
        let mut t27 = base_tick(27);
        t27.race.session_time_s = 2500.0;
        t27.strategy = Some(make_stay_30(27, 2500.0));
        assert!(!ctrl.tick(&t27).is_empty());

        // Lap 29 settles with StayOut still projecting lap 30.
        let lap29_snap = make_stay_30(29, 2700.0);
        let mut t29 = base_tick(29);
        t29.race.session_time_s = 2700.0;
        t29.strategy = Some(lap29_snap.clone());
        let _ = ctrl.tick(&t29);

        // Lap 30 tick 1 near pit entry with retained lap-29 snapshot: lap-0 fallback fires BoxNow.
        let mut t30_1 = base_tick(30);
        t30_1.race.session_time_s = 2770.0;
        t30_1.time_to_pit_entry_s = Some(25.0);
        t30_1.strategy = Some(lap29_snap.clone());
        let ev1 = ctrl.tick(&t30_1);
        assert!(
            ev1.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow { .. },
                        ..
                    }),
                    ..
                } if setup.for_this_lap
            )),
            "lap-0 fallback must fire BoxNow when lap-29 StayOut is retained: {ev1:?}"
        );

        // Lap 30 tick 2 (1 s later, STILL seeing retained lap-29 StayOut): must NOT self-cancel!
        let mut t30_2 = t30_1.clone();
        t30_2.race.session_time_s = 2771.0;
        t30_2.time_to_pit_entry_s = Some(24.0);
        let ev2 = ctrl.tick(&t30_2);
        assert!(
            !ev2.iter().any(|e| matches!(e, ControllerEvent::CancelStop { .. })),
            "retained lap-29 StayOut snapshot must NEVER cancel the lap-30 fallback stop: {ev2:?}"
        );

        // Once a fresh lap-30 StayOut snapshot genuinely arrives with clear lead, CancelStop works.
        let mut t30_3 = t30_2.clone();
        t30_3.race.session_time_s = 2773.0;
        t30_3.time_to_pit_entry_s = Some(22.0);
        t30_3.strategy = Some(make_stay_30(30, 2773.0));
        let ev3 = ctrl.tick(&t30_3);
        assert!(
            ev3.iter().any(|e| matches!(e, ControllerEvent::CancelStop { .. })),
            "a genuine fresh lap-30 StayOut snapshot must still cancel the staged stop: {ev3:?}"
        );
    }

    #[test]
    fn dropped_box_now_reissues_on_next_lap_and_after_same_lap_flipped_back() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        let make_box = |root_lap: u32, at_s: f64| {
            let mut p = box_plan(1, medium(), false);
            p.lead_over_next = Some(LeadDelta {
                pos_mean: 1.5,
                pos_se: 0.1,
                time_s_mean: 10.0,
                time_s_se: 0.5,
            });
            p.lead_over_distinct_call = p.lead_over_next;
            p.lead_over_stay_out = p.lead_over_next;
            p.stay_out_over_dry_cap = false;
            p.held_for = 3;
            StrategySnapshot {
                at_s,
                root_lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 4,
                plans: vec![p],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Non-must_box BoxNow(Medium) fires on lap 30.
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(make_box(30, 2800.0));
        let ev30 = ctrl.tick(&t30);
        assert!(
            ev30.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )),
            "lap 30 non-must_box BoxNow must fire: {ev30:?}"
        );

        // Call dropped unsaid / pit entry missed -> on lap 31 identical non-must_box BoxNow
        // (root_lap = 31) leads again and MUST re-issue PrepareAndSpeak!
        let mut t31 = base_tick(31);
        t31.race.session_time_s = 2900.0;
        t31.strategy = Some(make_box(31, 2900.0));
        let ev31 = ctrl.tick(&t31);
        assert!(
            ev31.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )),
            "identical non-must_box BoxNow on lap 31 after missed/dropped lap 30 stop must re-issue: {ev31:?}"
        );

        // Same-lap flipped_back drop (when nothing has played yet) resets urgent_box_lap/commit so
        // returning to BoxNow on lap 31 re-issues cleanly too.
        ctrl.on_box_call_flipped_back(31, 0, false);
        let mut t31_again = t31.clone();
        t31_again.race.session_time_s = 2910.0;
        t31_again.strategy = Some(make_box(31, 2910.0));
        let ev31_again = ctrl.tick(&t31_again);
        assert!(
            ev31_again.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )),
            "same-lap flipped_back recovery must re-issue BoxNow when strategy returns to it: {ev31_again:?}"
        );
    }

    #[test]
    fn unsettled_next_lap_box_now_does_not_silence_subsequent_stay_out_cancel_stop() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Lap 30: non-must_box BoxNow(Medium) fires (stop_requested = true, Pit Request armed).
        let mut box30 = box_plan(1, medium(), false);
        box30.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        box30.lead_over_distinct_call = box30.lead_over_next;
        box30.lead_over_stay_out = box30.lead_over_next;
        box30.stay_out_over_dry_cap = false;
        box30.held_for = 3;
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box30],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev30 = ctrl.tick(&t30);
        assert!(ev30.iter().any(|e| matches!(
            e,
            ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
        )));

        // Pilot misses pit entry -> Lap 31 Tick 1: early UNSETTLED lap-31 BoxNow (64 races,
        // held_for = 1, marginal lead). Must NOT re-issue AND must NOT clobber flip_tracker!
        let mut unsettled_box31 = box_plan(1, medium(), false);
        unsettled_box31.lead_over_next = Some(LeadDelta {
            pos_mean: 0.1,
            pos_se: 0.5,
            time_s_mean: 0.5,
            time_s_se: 2.0,
        });
        unsettled_box31.lead_over_distinct_call = unsettled_box31.lead_over_next;
        unsettled_box31.lead_over_stay_out = unsettled_box31.lead_over_next;
        unsettled_box31.stay_out_over_dry_cap = false;
        unsettled_box31.held_for = 1;
        let mut t31_unsettled = base_tick(31);
        t31_unsettled.race.session_time_s = 2890.0;
        t31_unsettled.strategy = Some(StrategySnapshot {
            at_s: 2890.0,
            root_lap: 31,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 4,
            plans: vec![unsettled_box31],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev31_unsettled = ctrl.tick(&t31_unsettled);
        assert!(
            !ev31_unsettled.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )),
            "unsettled lap-31 BoxNow must not fire: {ev31_unsettled:?}"
        );

        // Lap 31 Tick 2: search settles on StayOut with clear lead -> MUST emit CancelStop!
        let mut stay31 = stay_plan(None);
        stay31.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        stay31.lead_over_distinct_call = stay31.lead_over_next;
        stay31.held_for = 3;
        let mut t31_stay = base_tick(31);
        t31_stay.race.session_time_s = 2895.0;
        t31_stay.strategy = Some(StrategySnapshot {
            at_s: 2895.0,
            root_lap: 31,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay31],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev31_stay = ctrl.tick(&t31_stay);
        assert!(
            ev31_stay
                .iter()
                .any(|e| matches!(e, ControllerEvent::CancelStop { .. })),
            "settled lap-31 StayOut after unsettled lap-31 BoxNow must emit CancelStop for lap-30 armed stop: {ev31_stay:?}"
        );
    }

    #[test]
    fn already_played_box_call_flipped_back_preserves_cancel_stop_and_allows_reissue() {
        let make_box = |root_lap: u32, at_s: f64, must_box: bool| {
            let mut p = box_plan(1, medium(), false);
            p.lead_over_next = Some(LeadDelta {
                pos_mean: 1.5,
                pos_se: 0.1,
                time_s_mean: 10.0,
                time_s_se: 0.5,
            });
            p.lead_over_distinct_call = p.lead_over_next;
            p.lead_over_stay_out = (!must_box).then_some(p.lead_over_next.unwrap());
            p.stay_out_over_dry_cap = must_box;
            p.held_for = 3;
            StrategySnapshot {
                at_s,
                root_lap,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 4,
                plans: vec![p],
                advisory_save: None,
                rivals: Vec::new(),
            }
        };

        // Branch 1: Lap 30 BoxNow plays (already_played = true), pilot misses pit entry,
        // Lap 31 BoxNow re-issues as B, B is dropped by flipped_back -> returning BoxNow
        // (both non-must_box and must_box) MUST re-issue PrepareAndSpeak!
        for must_box in [false, true] {
            let mut ctrl = StrategyController::new(ProactiveThresholds::default());
            let mut t30 = base_tick(30);
            t30.race.session_time_s = 2800.0;
            t30.strategy = Some(make_box(30, 2800.0, false));
            assert!(!ctrl.tick(&t30).is_empty());

            let mut t31 = base_tick(31);
            t31.race.session_time_s = 2900.0;
            t31.strategy = Some(make_box(31, 2900.0, false));
            assert!(ctrl.tick(&t31).iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )));

            ctrl.on_box_call_flipped_back(31, 0, true);

            let mut t31_back = base_tick(31);
            t31_back.race.session_time_s = 2905.0;
            t31_back.strategy = Some(make_box(31, 2905.0, must_box));
            let ev_back = ctrl.tick(&t31_back);
            assert!(
                ev_back.iter().any(|e| matches!(
                    e,
                    ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
                )),
                "returning BoxNow (must_box={must_box}) after already-played flipped_back drop must re-issue: {ev_back:?}"
            );
        }

        // Branch 2: Same setup (A played on L30, B re-issued on L31 and dropped by flipped_back),
        // then settled StayOut arrives -> MUST emit CancelStop for A's still-armed stop!
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(make_box(30, 2800.0, false));
        assert!(!ctrl.tick(&t30).is_empty());

        let mut t31 = base_tick(31);
        t31.race.session_time_s = 2900.0;
        t31.strategy = Some(make_box(31, 2900.0, false));
        assert!(!ctrl.tick(&t31).is_empty());

        ctrl.on_box_call_flipped_back(31, 0, true);

        let mut stay31 = stay_plan(None);
        stay31.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        stay31.lead_over_distinct_call = stay31.lead_over_next;
        stay31.held_for = 3;
        let mut t31_stay = base_tick(31);
        t31_stay.race.session_time_s = 2906.0;
        t31_stay.strategy = Some(StrategySnapshot {
            at_s: 2906.0,
            root_lap: 31,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay31],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_stay = ctrl.tick(&t31_stay);
        assert!(
            ev_stay
                .iter()
                .any(|e| matches!(e, ControllerEvent::CancelStop { .. })),
            "settled StayOut after already-played flipped_back drop must still emit CancelStop: {ev_stay:?}"
        );
    }

    #[test]
    fn reissue_box_is_lap_scoped_so_later_lap0_fallback_still_fires() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Lap 27 stages stop for lap 30.
        let mut t27 = base_tick(27);
        t27.race.session_time_s = 2500.0;
        t27.strategy = Some(StrategySnapshot {
            at_s: 2500.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t27).is_empty());

        // Lap 30 BoxNow fires and plays, then a same-lap follow-up/compound call drops via flip.
        let mut box30 = box_plan(1, medium(), false);
        box30.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        box30.lead_over_distinct_call = box30.lead_over_next;
        box30.lead_over_stay_out = box30.lead_over_next;
        box30.stay_out_over_dry_cap = false;
        box30.held_for = 3;
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box30],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t30).is_empty());
        ctrl.on_box_call_flipped_back(30, 0, true);

        // Unsettled lap-30 StayOut (`held_for = 1`, 1 snapshot at `races = 256` — below
        // `SETTLE_RACES` and `flip_min_snapshots = 2`) advances `staged_stop_lap` from lap 30 ->
        // lap 31 in section 4b without emitting CancelStop (so `reissue_box = Some((30, 0))` stays).
        let mut drift_stay = stay_plan(Some(StopForecast {
            lap_median: 31,
            lap_p10: 31,
            lap_p90: 32,
            share: 0.90,
            compound: medium(),
            compound_share: 0.90,
            tyre_action: StopTyreAction::FullSet,
        }));
        drift_stay.held_for = 1;
        let mut t30_drift = base_tick(30);
        t30_drift.race.session_time_s = 2810.0;
        t30_drift.strategy = Some(StrategySnapshot {
            at_s: 2810.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 4,
            plans: vec![drift_stay],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(
            ctrl.tick(&t30_drift).is_empty(),
            "unsettled lap-30 StayOut must neither CancelStop nor re-stage loudly"
        );

        // Lap 31 approaching pit entry with no fresh root yet: lap-0 fallback MUST NOT be blocked
        // by lap 30's `reissue_box`!
        let mut t31 = base_tick(31);
        t31.race.session_time_s = 2900.0;
        t31.time_to_pit_entry_s = Some(25.0);
        t31.strategy = None;
        let ev31 = ctrl.tick(&t31);
        assert!(
            ev31.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
            )),
            "lap 30 reissue_box must not block lap 31 staged lap-0 fallback: {ev31:?}"
        );
    }

    #[test]
    fn unsettled_stay_out_with_near_follows_does_not_overwrite_armed_box_commitment() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Lap 30: BoxNow fires directly (no prior staged_stop_lap), arming Pit Request.
        let mut box30 = box_plan(1, medium(), false);
        box30.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        box30.lead_over_distinct_call = box30.lead_over_next;
        box30.lead_over_stay_out = box30.lead_over_next;
        box30.stay_out_over_dry_cap = false;
        box30.held_for = 3;
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box30],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t30).is_empty());

        // Early unsettled 64-race StayOut (`held_for = 1`) with `follows` 2 laps out arrives:
        // must NOT stage ApproachingStop or clobber flip_tracker's box commitment!
        let near_follows = Some(StopForecast {
            lap_median: 32,
            lap_p10: 31,
            lap_p90: 33,
            share: 0.90,
            compound: medium(),
            compound_share: 0.90,
            tyre_action: StopTyreAction::FullSet,
        });
        let mut unsettled_stay = stay_plan(near_follows.clone());
        unsettled_stay.held_for = 1;
        let mut t30_unsettled = base_tick(30);
        t30_unsettled.race.session_time_s = 2810.0;
        t30_unsettled.strategy = Some(StrategySnapshot {
            at_s: 2810.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 4,
            plans: vec![unsettled_stay],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_unsettled = ctrl.tick(&t30_unsettled);
        assert!(
            ev_unsettled.is_empty(),
            "unsettled StayOut with near follows while stop_requested must not stage or speak: {ev_unsettled:?}"
        );

        // Same root settles at 512 races with clear lead -> MUST emit CancelStop!
        let mut settled_stay = stay_plan(near_follows);
        settled_stay.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        settled_stay.lead_over_distinct_call = settled_stay.lead_over_next;
        settled_stay.held_for = 3;
        let mut t30_settled = base_tick(30);
        t30_settled.race.session_time_s = 2815.0;
        t30_settled.strategy = Some(StrategySnapshot {
            at_s: 2815.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![settled_stay],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_settled = ctrl.tick(&t30_settled);
        assert!(
            ev_settled
                .iter()
                .any(|e| matches!(e, ControllerEvent::CancelStop { .. })),
            "settled StayOut after unsettled near-follows StayOut must emit CancelStop: {ev_settled:?}"
        );
    }

    #[test]
    fn unsettled_stay_out_does_not_clobber_armed_box_staged_setup_before_compound_switch() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Lap 27 stages lap 30 Medium.
        let mut t27 = base_tick(27);
        t27.race.session_time_s = 2500.0;
        t27.strategy = Some(StrategySnapshot {
            at_s: 2500.0,
            root_lap: 27,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t27).is_empty());

        // Lap 30 BoxNow(Medium) fires (`urgent_box_lap = Some((30, 0))`, `staged_setup = Medium`).
        let mut box_med = box_plan(1, medium(), false);
        box_med.lead_over_next = Some(LeadDelta {
            pos_mean: 1.5,
            pos_se: 0.1,
            time_s_mean: 10.0,
            time_s_se: 0.5,
        });
        box_med.lead_over_distinct_call = box_med.lead_over_next;
        box_med.lead_over_stay_out = box_med.lead_over_next;
        box_med.stay_out_over_dry_cap = false;
        box_med.held_for = 3;
        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_med],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t30).is_empty());

        // Rain arrives: unsettled 64-race StayOut with `follows = L31 Wet` ticks on lap 30.
        // Section 4b must NOT overwrite `staged_setup` to Wet while lap 30 BoxNow(Medium) is armed!
        let mut unsettled_stay_wet = stay_plan(Some(StopForecast {
            lap_median: 31,
            lap_p10: 31,
            lap_p90: 32,
            share: 0.90,
            compound: wet(),
            compound_share: 0.90,
            tyre_action: StopTyreAction::FullSet,
        }));
        unsettled_stay_wet.held_for = 1;
        let mut t30_mid = base_tick(30);
        t30_mid.race.session_time_s = 2810.0;
        t30_mid.strategy = Some(StrategySnapshot {
            at_s: 2810.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 4,
            plans: vec![unsettled_stay_wet],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(ctrl.tick(&t30_mid).is_empty());

        // Still on lap 30, search settles on BoxNow(Wet) -> MUST emit compound switch!
        let mut box_wet = box_plan(1, wet(), true);
        box_wet.lead_over_next = Some(LeadDelta {
            pos_mean: 2.0,
            pos_se: 0.1,
            time_s_mean: 15.0,
            time_s_se: 0.5,
        });
        box_wet.lead_over_distinct_call = box_wet.lead_over_next;
        box_wet.lead_over_stay_out = box_wet.lead_over_next;
        box_wet.lead_over_other_kind = box_wet.lead_over_next;
        box_wet.stay_out_over_dry_cap = false;
        box_wet.held_for = 3;
        let mut t30_wet = base_tick(30);
        t30_wet.race.session_time_s = 2815.0;
        t30_wet.strategy = Some(StrategySnapshot {
            at_s: 2815.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_wet],
            advisory_save: None,
            rivals: Vec::new(),
        });
        let ev_wet = ctrl.tick(&t30_wet);
        assert!(
            ev_wet.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if setup.for_this_lap && c.eq_ignore_ascii_case("Wet")
            )),
            "same-lap compound switch Medium -> Wet must not be swallowed by unsettled StayOut overwriting staged_setup: {ev_wet:?}"
        );
    }

    #[test]
    fn unsettled_stay_out_does_not_restage_or_poison_staged_setup_for_next_lap_fallback() {
        let stage_lap30_medium = |ctrl: &mut StrategyController| {
            let mut t27 = base_tick(27);
            t27.race.session_time_s = 2500.0;
            t27.strategy = Some(StrategySnapshot {
                at_s: 2500.0,
                root_lap: 27,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 4,
                plans: vec![stay_plan(Some(StopForecast {
                    lap_median: 30,
                    lap_p10: 29,
                    lap_p90: 31,
                    share: 0.95,
                    compound: medium(),
                    compound_share: 0.95,
                    tyre_action: StopTyreAction::FullSet,
                }))],
                advisory_save: None,
                rivals: Vec::new(),
            });
            assert!(!ctrl.tick(&t27).is_empty());
        };

        let has_speech_or_box = |ev: &[ControllerEvent]| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    ControllerEvent::PrepareAndSpeak {
                        speech: Some(_),
                        ..
                    } | ControllerEvent::Speak(_)
                        | ControllerEvent::CancelStop { .. }
                ) || matches!(
                    e,
                    ControllerEvent::PrepareAndSpeak { setup, .. } if setup.for_this_lap
                )
            })
        };

        // Part 1: an early 64-race (< flip_min_races) StayOut snapshot must not advance
        // `staged_stop_lap` past lap 30.
        let mut ctrl1 = StrategyController::new(ProactiveThresholds::default());
        stage_lap30_medium(&mut ctrl1);
        let mut early_drift = stay_plan(Some(StopForecast {
            lap_median: 31,
            lap_p10: 31,
            lap_p90: 32,
            share: 0.90,
            compound: wet(),
            compound_share: 0.90,
            tyre_action: StopTyreAction::FullSet,
        }));
        early_drift.held_for = 1;
        let mut t30_early = base_tick(30);
        t30_early.race.session_time_s = 2800.0;
        t30_early.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 4,
            plans: vec![early_drift],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!has_speech_or_box(&ctrl1.tick(&t30_early)));

        let mut t30_fb = base_tick(30);
        t30_fb.race.session_time_s = 2850.0;
        t30_fb.time_to_pit_entry_s = Some(25.0);
        t30_fb.strategy = None;
        let ev30 = ctrl1.tick(&t30_fb);
        assert!(
            ev30.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if setup.for_this_lap && c.eq_ignore_ascii_case("Medium")
            )),
            "64-race StayOut must not silently shift staged_stop_lap away from lap 30: {ev30:?}"
        );

        // Part 2: a single-root settled StayOut (`>= flip_min_races`, < follows_min_restarts) with
        // an unconfirmed compound blip (Wet) advancing the stop from lap 30 -> lap 31 must NOT
        // overwrite `staged_setup`; when the search settles back to L31 Medium, lap 31's lap-0
        // fallback must still box for Medium.
        let mut ctrl2 = StrategyController::new(ProactiveThresholds::default());
        stage_lap30_medium(&mut ctrl2);
        let mut t30_wet_blip = base_tick(30);
        t30_wet_blip.race.session_time_s = 2800.0;
        t30_wet_blip.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 31,
                lap_p10: 31,
                lap_p90: 32,
                share: 0.90,
                compound: wet(),
                compound_share: 0.90,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!has_speech_or_box(&ctrl2.tick(&t30_wet_blip)));

        let settled_l31_med = StrategySnapshot {
            at_s: 2810.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 31,
                lap_p10: 31,
                lap_p90: 32,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut t30_med = base_tick(30);
        t30_med.race.session_time_s = 2810.0;
        t30_med.strategy = Some(settled_l31_med.clone());
        assert!(!has_speech_or_box(&ctrl2.tick(&t30_med)));

        // Lap 31 near pit entry with retained lap-30 snapshot: lap-0 fallback MUST box Medium.
        let mut t31_fb = base_tick(31);
        t31_fb.race.session_time_s = 2900.0;
        t31_fb.time_to_pit_entry_s = Some(25.0);
        t31_fb.strategy = Some(settled_l31_med);
        let ev31 = ctrl2.tick(&t31_fb);
        assert!(
            ev31.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if setup.for_this_lap && c.eq_ignore_ascii_case("Medium")
            )),
            "unconfirmed single-root Wet blip in Section 4b must not poison staged_setup for lap 31 fallback: {ev31:?}"
        );
    }

    #[test]
    fn unplayed_flipped_back_box_now_clears_staging_so_stay_out_restages_cleanly() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Lap 28 stages lap 30 Medium.
        let mut t28 = base_tick(28);
        t28.race.session_time_s = 2600.0;
        t28.strategy = Some(StrategySnapshot {
            at_s: 2600.0,
            root_lap: 28,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 30,
                lap_p10: 29,
                lap_p90: 31,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t28).is_empty());

        // Lap 30 rain re-root settles on BoxNow(Wet), overwriting staged_setup to Wet.
        let mut box_wet = box_plan(1, wet(), true);
        box_wet.lead_over_next = Some(LeadDelta {
            pos_mean: 2.0,
            pos_se: 0.1,
            time_s_mean: 15.0,
            time_s_se: 0.5,
        });
        box_wet.lead_over_distinct_call = box_wet.lead_over_next;
        box_wet.lead_over_stay_out = box_wet.lead_over_next;
        box_wet.lead_over_other_kind = box_wet.lead_over_next;
        box_wet.stay_out_over_dry_cap = false;
        box_wet.held_for = 3;
        let mut t30_wet = base_tick(30);
        t30_wet.race.session_time_s = 2800.0;
        t30_wet.strategy = Some(StrategySnapshot {
            at_s: 2800.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![box_wet],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t30_wet).is_empty());

        // Call is dropped unstarted by flipped_back before playing (`already_played == false`).
        ctrl.on_box_call_flipped_back(30, 0, false);

        // Next settled StayOut forecasts lap 31 Medium -> must re-stage Medium (rewriting pit menu).
        let stay_l31_med = StrategySnapshot {
            at_s: 2820.0,
            root_lap: 30,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 31,
                lap_p10: 30,
                lap_p90: 32,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut t30_stay = base_tick(30);
        t30_stay.race.session_time_s = 2820.0;
        t30_stay.strategy = Some(stay_l31_med.clone());
        let ev_restage = ctrl.tick(&t30_stay);
        assert!(
            ev_restage.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak { setup, .. }
                    if !setup.for_this_lap
                        && setup
                            .tyres
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case("Medium"))
            )),
            "StayOut after unplayed flipped-back BoxNow(Wet) must re-stage Medium to rewrite pit menu: {ev_restage:?}"
        );

        // Lap 31 near pit entry with retained lap-30 snapshot: lap-0 fallback MUST box Medium.
        let mut t31 = base_tick(31);
        t31.race.session_time_s = 2900.0;
        t31.time_to_pit_entry_s = Some(25.0);
        t31.strategy = Some(stay_l31_med);
        let ev31 = ctrl.tick(&t31);
        assert!(
            ev31.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if setup.for_this_lap && c.eq_ignore_ascii_case("Medium")
            )),
            "lap 31 fallback must box Medium, not dropped BoxNow's Wet: {ev31:?}"
        );
    }

    #[test]
    fn follows_shift_landing_on_current_lap_refreshes_staging_and_preserves_lap0_fallback() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());

        // Lap 28 stages lap 31 Medium.
        let mut t28 = base_tick(28);
        t28.race.session_time_s = 2600.0;
        t28.strategy = Some(StrategySnapshot {
            at_s: 2600.0,
            root_lap: 28,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 31,
                lap_p10: 30,
                lap_p90: 32,
                share: 0.95,
                compound: medium(),
                compound_share: 0.95,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        });
        assert!(!ctrl.tick(&t28).is_empty());

        let wet_l31 = |at_s: f64, root_lap: u32| StrategySnapshot {
            at_s,
            root_lap,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::WeatherChanged,
            races_simulated: 512,
            moves_evaluated: 4,
            plans: vec![stay_plan(Some(StopForecast {
                lap_median: 31,
                lap_p10: 30,
                lap_p90: 32,
                share: 0.90,
                compound: wet(),
                compound_share: 0.90,
                tyre_action: StopTyreAction::FullSet,
            }))],
            advisory_save: None,
            rivals: Vec::new(),
        };

        // Restarts 1 and 2 on laps 29 and 30 shift forecast to L31 Wet (< follows_min_restarts = 3).
        let mut t29 = base_tick(29);
        t29.race.session_time_s = 2700.0;
        t29.strategy = Some(wet_l31(2700.0, 29));
        let _ = ctrl.tick(&t29);

        let mut t30 = base_tick(30);
        t30.race.session_time_s = 2800.0;
        t30.strategy = Some(wet_l31(2800.0, 30));
        let _ = ctrl.tick(&t30);

        // Restart 3 from late lap 30 (`root_lap = 30`) publishes just after crossing into lap 31.
        // FollowsShift fires with `lap_median = 31 == tick.race.lap` (`laps_until == 0`).
        let late_l30 = wet_l31(2895.0, 30);
        let mut t31_shift = base_tick(31);
        t31_shift.race.session_time_s = 2905.0;
        t31_shift.time_to_pit_entry_s = Some(70.0);
        t31_shift.strategy = Some(late_l30.clone());
        let ev_shift = ctrl.tick(&t31_shift);
        assert!(
            ev_shift.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::StopShifted {
                            lap_median: 31,
                            compound: Some(c),
                        },
                        ..
                    }),
                    ..
                } if !setup.for_this_lap
                    && setup.tyres.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("Wet"))
                    && c.eq_ignore_ascii_case("Wet")
            )),
            "FollowsShift landing on current lap must refresh pit menu to Wet instead of clearing staging: {ev_shift:?}"
        );

        // Later on lap 31 near pit entry with no fresh lap-31 root: lap-0 fallback MUST fire BoxNow(Wet).
        let mut t31_fb = base_tick(31);
        t31_fb.race.session_time_s = 2950.0;
        t31_fb.time_to_pit_entry_s = Some(25.0);
        t31_fb.strategy = Some(late_l30);
        let ev_fb = ctrl.tick(&t31_fb);
        assert!(
            ev_fb.iter().any(|e| matches!(
                e,
                ControllerEvent::PrepareAndSpeak {
                    setup,
                    speech: Some(StrategySpeech {
                        kind: StrategySpeechKind::BoxNow {
                            compound: Some(c),
                            ..
                        },
                        ..
                    }),
                    ..
                } if setup.for_this_lap && c.eq_ignore_ascii_case("Wet")
            )),
            "lap-0 fallback after current-lap FollowsShift must remain armed and box for Wet: {ev_fb:?}"
        );
    }

    #[test]
    fn race_plan_brief_fires_around_lap_3_with_stop_count_and_possible_save() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut stay = stay_plan(Some(StopForecast {
            share: 0.95,
            lap_p10: 27,
            lap_median: 28,
            lap_p90: 29,
            compound: medium(),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        }));
        stay.expected.stops_mean = 1.9;
        let mut adv = PlanSummary {
            r#move: Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: super::super::StintFuelPlan::single_stint(1, 3.9),
            },
            rank: 1,
            expected: expected(),
            lead_over_next: Some(LeadDelta {
                pos_mean: 0.22,
                pos_se: 0.1,
                time_s_mean: 2.3,
                time_s_se: 0.5,
            }),
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 1,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        adv.expected.stops_mean = 1.05;

        let mut t3 = base_tick(3);
        t3.strategy = Some(StrategySnapshot {
            at_s: 300.0,
            root_lap: 3,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 512,
            moves_evaluated: 3,
            plans: vec![stay],
            advisory_save: Some(adv),
            rivals: Vec::new(),
        });

        let ev = ctrl.tick(&t3);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::RacePlanBrief {
                        stops: 2,
                        first_stop_lap: Some(28),
                        save_option_pct: Some(pct),
                    },
                    one_shot_tag: Some(OneShotCallTag::RacePlanBrief),
                    ..
                }) if (*pct - 3.9).abs() < 1e-6
            )),
            "expected RacePlanBrief at lap 3, got {ev:?}"
        );

        // Once the pilot accepted and cancelled a save, the brief no longer suggests one.
        let mut ctrl_cancelled = StrategyController::new(ProactiveThresholds::default());
        let mut accepted = base_tick(1);
        accepted.orders.accept_save_plan = true;
        accepted.strategy = t3.strategy.clone();
        let _ = ctrl_cancelled.tick(&accepted);
        let _ = ctrl_cancelled.tick(&base_tick(2));
        let ev = ctrl_cancelled.tick(&t3);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::RacePlanBrief {
                        stops: 2,
                        save_option_pct: None,
                        ..
                    },
                    ..
                })
            )),
            "{ev:?}"
        );

        // Does not repeat on lap 4.
        let mut t4 = t3.clone();
        t4.race.lap = 4;
        t4.race.session_time_s = 400.0;
        assert!(
            !ctrl.tick(&t4).iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::RacePlanBrief { .. },
                    ..
                })
            )),
            "RacePlanBrief must fire only once"
        );
    }

    #[test]
    fn pit_exit_brief_replaces_auto_jargon_with_margin_and_close_rival() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut s1 = base_tick(28);
        s1.orders
            .stint_fuel
            .insert(1, super::super::orders::StintFuelTarget::SavePct(3.9).into());
        let _ = ctrl.tick(&s1);

        let mut in_pit = base_tick(29);
        in_pit.race.in_pit_lane = true;
        let _ = ctrl.tick(&in_pit);

        let mut exit = base_tick(30);
        exit.race.pit_stops = 1;
        exit.race.in_pit_lane = false;
        exit.strategy = Some(StrategySnapshot {
            at_s: 3000.0,
            root_lap: 30,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![PlanSummary {
                r#move: Move::StayOut,
                rank: 1,
                expected: expected(),
                lead_over_next: None,
                lead_over_distinct_call: None,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 1,
                hinges_on: Vec::new(),
                follows: None,
                outlap_traffic: None,
            }],
            advisory_save: None,
            rivals: Vec::new(),
        });
        exit.live_margin_laps = Some(0.4);
        exit.close_rival_behind = Some(("Rabin".into(), 0.2));
        let ev = ctrl.tick(&exit);
        let speech = ev
            .iter()
            .find_map(|e| match e {
                ControllerEvent::Speak(s)
                    if matches!(s.kind, StrategySpeechKind::PitExitBrief { .. }) =>
                {
                    Some(s)
                }
                _ => None,
            })
            .expect("expected PitExitBrief on pit exit");
        assert_eq!(
            speech.kind,
            StrategySpeechKind::PitExitBrief {
                stint: 2,
                action: PitExitFuelAction::Push {
                    explicit_order: false,
                },
                margin_laps: Some(0.4),
                close_rival: Some(CloseRival {
                    name: "Rabin".into(),
                    gap_s: 0.2,
                    ahead: false,
                }),
            }
        );
        assert_eq!(
            speech.one_shot_tag,
            Some(OneShotCallTag::PitExitBrief { stint: 2 })
        );
        let moment = speech.kind.moment_text();
        assert!(!moment.to_ascii_lowercase().contains("automatic"), "{moment}");
        assert!(moment.contains("Rabin"), "{moment}");
        let es_fallback = speech.kind.fallback_text("es");
        assert!(es_fallback.contains("0,4"), "{es_fallback}");
        assert!(es_fallback.contains("Rabin"), "{es_fallback}");
        assert!(es_fallback.contains("0,2"), "{es_fallback}");
    }

    #[test]
    fn bodywork_damage_waits_2s_for_lmu_aero_poll() {
        // Subcase A: aero_damage arrives at t = 101.2 (< 2s) -> immediate aero damage call.
        let mut ctrl_a = StrategyController::new(ProactiveThresholds::default());
        let mut t0 = base_tick(20);
        t0.race.session_time_s = 100.0;
        t0.race.body_damage = 2;
        t0.race.aero_damage = 0.0;
        t0.race.aero_damage_known = true;
        assert!(
            ctrl_a.tick(&t0).is_empty(),
            "body_damage >= 2 with aero == 0.0 must hold for 2s wait"
        );

        let mut t1 = t0.clone();
        t1.race.session_time_s = 101.2;
        t1.race.aero_damage = 0.08;
        let ev_a = ctrl_a.tick(&t1);
        assert!(
            ev_a.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::BodyworkDamage {
                        body_damage: 2,
                        aero_pct: 8,
                        aero_confirmed_zero: false,
                    },
                    ..
                })
            )),
            "aero jumping >= 3% before 2s must speak immediately: {ev_a:?}"
        );
        assert!(ctrl_a.tick(&t1).is_empty(), "must not repeat on same damage");

        // Subcase B: aero_damage stays 0.0 past t = 102.1 -> aero_confirmed_zero = true ("no aero damage").
        let mut ctrl_b = StrategyController::new(ProactiveThresholds::default());
        assert!(ctrl_b.tick(&t0).is_empty());
        let mut t_mid = t0.clone();
        t_mid.race.session_time_s = 101.5;
        assert!(ctrl_b.tick(&t_mid).is_empty(), "must still hold at 1.5s");

        let mut t_after = t0.clone();
        t_after.race.session_time_s = 102.1;
        let ev_b = ctrl_b.tick(&t_after);
        let speech = ev_b
            .iter()
            .find_map(|e| match e {
                ControllerEvent::Speak(s)
                    if matches!(
                        s.kind,
                        StrategySpeechKind::BodyworkDamage {
                            body_damage: 2,
                            aero_pct: 0,
                            aero_confirmed_zero: true,
                        }
                    ) =>
                {
                    Some(s)
                }
                _ => None,
            })
            .expect("after 2s with 0% aero must emit aero_confirmed_zero=true BodyworkDamage");
        assert!(
            speech.kind.fallback_text("en").to_ascii_lowercase().contains("no aero"),
            "{}",
            speech.kind.fallback_text("en")
        );
        assert!(
            ctrl_b.tick(&t_after).is_empty(),
            "must not duplicate after emitting no-aero contact call"
        );
    }

    #[test]
    fn fmt_pct_and_compound_localize_for_spanish_and_english() {
        assert_eq!(fmt_pct_for_tts(3.9, "es"), "3,9");
        assert_eq!(fmt_pct_for_tts(3.9, "es-ES"), "3,9");
        assert_eq!(fmt_pct_for_tts(3.9, "de"), "3,9");
        assert_eq!(fmt_pct_for_tts(3.9, "en"), "3.9");
        assert_eq!(fmt_pct_for_tts(3.9, "ja"), "3.9");
        assert_eq!(fmt_pct_for_tts(4.0, "es"), "4");
        assert_eq!(localize_compound_for_tts("Medium", "es"), "medios");
        assert_eq!(localize_compound_for_tts("Soft", "es"), "blandos");
        assert_eq!(localize_compound_for_tts("Hard", "es"), "duros");
        assert_eq!(localize_compound_for_tts("Wet", "es"), "lluvia");
        assert_eq!(localize_compound_for_tts("Medium", "ja"), "ミディアム");
        assert_eq!(localize_compound_for_tts("Medium", "en"), "Medium");
    }

    #[test]
    fn pit_exit_brief_on_non_final_stint_waits_for_fresh_strategy_and_never_reports_manage_fuel_on_full_tank() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut in_pit = base_tick(28);
        in_pit.race.in_pit_lane = true;
        in_pit.race.session_time_s = 2700.0;
        let _ = ctrl.tick(&in_pit);

        // First pit-exit tick before worker publishes fresh_strategy: flag-relative live_margin_laps
        // is -32.0 (stint 2 of 3, full tank). Must WAIT for fresh_strategy rather than falsely
        // announcing ManageFuel ("fuel is tight") on a full tank!
        let mut exit_no_snap = base_tick(29);
        exit_no_snap.race.pit_stops = 1;
        exit_no_snap.race.session_time_s = 2720.0;
        exit_no_snap.live_margin_laps = Some(-32.0);
        exit_no_snap.close_rival_behind = Some(("Rabin".into(), 1.2));
        let ev_wait = ctrl.tick(&exit_no_snap);
        assert!(
            ev_wait.is_empty(),
            "must hold PitExitBrief until fresh_strategy arrives (not fire ManageFuel on -32 flag margin): {ev_wait:?}"
        );

        // Next tick: fresh_strategy arrives showing another stop ahead (stint 2 of 3, not final).
        // Even with live_margin_laps = -32.0, must emit Push (NOT ManageFuel) and margin_laps: None.
        let mut stay = PlanSummary {
            r#move: Move::StayOut,
            rank: 1,
            expected: expected(),
            lead_over_next: None,
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 1,
            hinges_on: Vec::new(),
            follows: Some(StopForecast {
                lap_p10: 55,
                lap_median: 57,
                lap_p90: 58,
                share: 0.98,
                compound: super::super::Compound::from_name("Medium"),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            }),
            outlap_traffic: None,
        };
        stay.expected.stops_mean = 1.0;
        let snap = StrategySnapshot {
            at_s: 2722.0,
            root_lap: 29,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut exit_ready = base_tick(29);
        exit_ready.race.pit_stops = 1;
        exit_ready.race.session_time_s = 2722.0;
        exit_ready.strategy = Some(snap);
        exit_ready.live_margin_laps = Some(-32.0);
        exit_ready.close_rival_behind = Some(("Rabin".into(), 1.2));
        let ev_ready = ctrl.tick(&exit_ready);
        assert!(
            ev_ready.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    &s.kind,
                    StrategySpeechKind::PitExitBrief {
                        stint: 2,
                        action: PitExitFuelAction::Push { explicit_order: false },
                        margin_laps: None,
                        close_rival: Some(CloseRival { name, .. }),
                    } if name == "Rabin"
                )
            )),
            "non-final stint PitExitBrief must emit Push with margin_laps: None, got {ev_ready:?}"
        );
    }

    #[test]
    fn race_plan_brief_ignores_non_stop_cutting_advisory_save_and_skips_when_saving_active() {
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut stay = PlanSummary {
            r#move: Move::StayOut,
            rank: 1,
            expected: expected(),
            lead_over_next: None,
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 1,
            hinges_on: Vec::new(),
            follows: Some(StopForecast {
                lap_p10: 27,
                lap_median: 28,
                lap_p90: 29,
                share: 0.95,
                compound: super::super::Compound::from_name("Medium"),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            }),
            outlap_traffic: None,
        };
        stay.expected.stops_mean = 1.0;
        // Advisory save has the SAME stops_mean (1.0, e.g. laps_left + 1 move): cuts 0 stops!
        let mut adv = PlanSummary {
            r#move: Move::StayOutSave {
                goal: SaveGoal::CutStopAcrossRace,
                plan: super::super::StintFuelPlan::single_stint(1, 3.2),
            },
            rank: 1,
            expected: expected(),
            lead_over_next: None,
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            lead_over_stay_out: None,
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 0,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        adv.expected.stops_mean = 1.0;
        let snap = StrategySnapshot {
            at_s: 300.0,
            root_lap: 3,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 3,
            plans: vec![stay],
            advisory_save: Some(adv),
            rivals: Vec::new(),
        };
        let mut t3 = base_tick(3);
        t3.strategy = Some(snap);
        let ev = ctrl.tick(&t3);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::RacePlanBrief {
                        stops: 1,
                        save_option_pct: None,
                        ..
                    }
                )
            )),
            "non-stop-cutting advisory save must NOT populate save_option_pct: {ev:?}"
        );
    }

    #[test]
    fn bodywork_damage_unknown_aero_unrepaired_pit_exit_and_worsening_rest_delay() {
        // 1. Unknown aero (LMU REST API timed out / RaceNow::default() without known aero) must
        //    NOT set aero_confirmed_zero = true.
        let mut ctrl_unknown = StrategyController::new(ProactiveThresholds::default());
        let mut u0 = base_tick(10);
        u0.race.session_time_s = 100.0;
        u0.race.body_damage = 2;
        u0.race.aero_damage = 0.0;
        assert!(ctrl_unknown.tick(&u0).is_empty());
        let mut u1 = u0.clone();
        u1.race.session_time_s = 102.2;
        let ev_u = ctrl_unknown.tick(&u1);
        assert!(
            ev_u.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::BodyworkDamage {
                        body_damage: 2,
                        aero_pct: 0,
                        aero_confirmed_zero: false,
                    }
                )
            )),
            "unknown aero damage must NOT claim aero_confirmed_zero=true: {ev_u:?}"
        );

        // 2. Unrepaired dents on pit exit must NOT emit a duplicate BodyworkDamage call.
        let mut in_pit = u1.clone();
        in_pit.race.in_pit_lane = true;
        in_pit.race.session_time_s = 200.0;
        let _ = ctrl_unknown.tick(&in_pit);
        let mut out_pit = u1.clone();
        out_pit.race.pit_stops = 1;
        out_pit.race.in_pit_lane = false;
        out_pit.race.session_time_s = 220.0;
        let _ = ctrl_unknown.tick(&out_pit);
        let mut out_after = out_pit.clone();
        out_after.race.session_time_s = 223.0;
        let ev_dup = ctrl_unknown.tick(&out_after);
        assert!(
            !ev_dup.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { .. })
            )),
            "unrepaired dents on pit exit must not re-announce BodyworkDamage: {ev_dup:?}"
        );

        // 3. Worsening body_damage (2 -> 3) while aero_damage is still stale 8% from prior hit
        //    must wait up to 2 s for LMU REST aero poll instead of speaking twice (at 8% then 15%).
        let mut ctrl_w = StrategyController::new(ProactiveThresholds::default());
        let mut w0 = base_tick(10);
        w0.race.session_time_s = 300.0;
        w0.race.body_damage = 2;
        w0.race.aero_damage = 0.08;
        let ev_w0 = ctrl_w.tick(&w0);
        assert!(ev_w0.iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { aero_pct: 8, .. })
        )));
        let mut w1 = w0.clone();
        w1.race.session_time_s = 350.0;
        w1.race.body_damage = 3;
        w1.race.aero_damage = 0.08; // stale aero before REST poll updates
        assert!(
            ctrl_w.tick(&w1).is_empty(),
            "worsening body_damage with stale unchanged aero must hold up to 2s"
        );
        let mut w2 = w1.clone();
        w2.race.session_time_s = 351.0;
        w2.race.aero_damage = 0.15; // REST poll delivers new aero within 1 s
        let ev_w2 = ctrl_w.tick(&w2);
        assert!(
            ev_w2.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::BodyworkDamage {
                        body_damage: 3,
                        aero_pct: 15,
                        aero_confirmed_zero: false,
                    }
                )
            )),
            "new aero 15% arriving during wait must emit single updated call: {ev_w2:?}"
        );

        // 4. Mid-stint stale NULL aero (`aero_damage_known = false`, reading 0.0) during a
        //    worsening bodywork contact (body 2 -> 3) must preserve prior reported aero (12%) so
        //    REST recovery at the same 12% does NOT re-announce aero damage.
        let mut ctrl_mid = StrategyController::new(ProactiveThresholds::default());
        let mut m0 = base_tick(10);
        m0.race.session_time_s = 400.0;
        m0.race.body_damage = 2;
        m0.race.aero_damage = 0.12;
        m0.race.aero_damage_known = true;
        assert!(ctrl_mid.tick(&m0).iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { aero_pct: 12, .. })
        )));
        let mut m1 = m0.clone();
        m1.race.session_time_s = 500.0;
        m1.race.body_damage = 3;
        m1.race.aero_damage = 0.0;
        m1.race.aero_damage_known = false;
        assert!(ctrl_mid.tick(&m1).is_empty());
        let mut m2 = m1.clone();
        m2.race.session_time_s = 500.0 + AERO_DAMAGE_WAIT_S;
        assert!(ctrl_mid.tick(&m2).iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(s) if matches!(
                s.kind,
                StrategySpeechKind::BodyworkDamage {
                    body_damage: 3,
                    aero_pct: 0,
                    aero_confirmed_zero: false,
                }
            )
        )));
        let mut m3 = m2.clone();
        m3.race.session_time_s = 505.0;
        m3.race.aero_damage = 0.12;
        m3.race.aero_damage_known = true;
        let ev_m3 = ctrl_mid.tick(&m3);
        assert!(
            !ev_m3.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { .. })
            )),
            "REST recovery to unchanged 12% aero after mid-stint NULL contact must not duplicate: {ev_m3:?}"
        );
    }

    #[test]
    fn pit_exit_brief_expires_when_empty_race_plan_skips_box_now_and_null_aero_keeps_baseline() {
        // 1. Non-final stint pit exit with no orders, no saving, and no close rival: once
        //    fresh_strategy evaluates with no brief content, pending_post_stop_stint must clear
        //    so a rival closing to 4.9 s 10 laps later does NOT trigger a stale "Pit exit:" brief!
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut in_pit = base_tick(20);
        in_pit.race.in_pit_lane = true;
        in_pit.race.session_time_s = 2000.0;
        let _ = ctrl.tick(&in_pit);

        let mut stay = stay_plan(Some(StopForecast {
            lap_p10: 45,
            lap_median: 46,
            lap_p90: 47,
            share: 0.98,
            compound: medium(),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        }));
        stay.expected.stops_mean = 1.0;
        let snap = StrategySnapshot {
            at_s: 2025.0,
            root_lap: 21,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay.clone()],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut exit = base_tick(21);
        exit.race.pit_stops = 1;
        exit.race.session_time_s = 2025.0;
        exit.strategy = Some(snap);
        assert!(ctrl.tick(&exit).is_empty(), "empty non-final exit stays silent");

        // 10 laps later, rival closes to 4.5 s: must NOT fire a stale PitExitBrief!
        let mut later = base_tick(31);
        later.race.pit_stops = 1;
        later.race.session_time_s = 3025.0;
        later.close_rival_ahead = Some(("Rabin".into(), 4.5));
        let ev_later = ctrl.tick(&later);
        assert!(
            !ev_later.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::PitExitBrief { .. })
            )),
            "expired PitExitBrief must not fire 10 laps into stint: {ev_later:?}"
        );

        // 2. RacePlanBrief must NOT fire on laps 3..=6 while BoxNow leads plans[0].
        let mut ctrl_box = StrategyController::new(ProactiveThresholds::default());
        let box_p = PlanSummary {
            r#move: Move::BoxNow(PitServiceChoice::keep(FuelTarget::Full)),
            ..stay_plan(None)
        };
        let snap_box = StrategySnapshot {
            at_s: 300.0,
            root_lap: 4,
            root_pit_stops: 0,
            root_in_pit_lane: false,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![box_p, stay],
            advisory_save: None,
            rivals: Vec::new(),
        };
        let mut t4 = base_tick(4);
        t4.strategy = Some(snap_box);
        let ev_box = ctrl_box.tick(&t4);
        assert!(
            !ev_box.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::RacePlanBrief { .. })
            )),
            "RacePlanBrief must not fire while BoxNow leads: {ev_box:?}"
        );

        // 3. Stale NULL aero/suspension reading (`aero_damage_known == false`) right on pit exit
        //    must preserve previously reported aero damage so returning 8% does NOT re-announce!
        let mut ctrl_dmg = StrategyController::new(ProactiveThresholds::default());
        let mut hit = base_tick(10);
        hit.race.session_time_s = 1000.0;
        hit.race.body_damage = 2;
        hit.race.aero_damage = 0.08;
        hit.race.aero_damage_known = true;
        let ev_hit = ctrl_dmg.tick(&hit);
        assert!(ev_hit.iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { aero_pct: 8, .. })
        )));
        let mut pit_in = hit.clone();
        pit_in.race.in_pit_lane = true;
        pit_in.race.session_time_s = 1500.0;
        let _ = ctrl_dmg.tick(&pit_in);
        // Pit exit while LMU REST poll is stale (`aero_damage_known = false`, reading defaults 0.0)
        let mut pit_out_null = base_tick(15);
        pit_out_null.race.pit_stops = 1;
        pit_out_null.race.session_time_s = 1530.0;
        pit_out_null.race.body_damage = 2;
        pit_out_null.race.aero_damage = 0.0;
        pit_out_null.race.aero_damage_known = false;
        let _ = ctrl_dmg.tick(&pit_out_null);
        // 1 s later REST poll recovers showing the same unrepaired 8% aero: must NOT duplicate!
        let mut pit_out_rec = pit_out_null.clone();
        pit_out_rec.race.session_time_s = 1531.0;
        pit_out_rec.race.aero_damage = 0.08;
        pit_out_rec.race.aero_damage_known = true;
        let ev_dup = ctrl_dmg.tick(&pit_out_rec);
        assert!(
            !ev_dup.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { .. })
            )),
            "stale NULL aero reading at pit exit must not re-announce unchanged 8% aero: {ev_dup:?}"
        );
    }

    #[test]
    fn pit_exit_brief_ignores_push_blocked_advisory_and_rebaselines_repaired_aero_after_null() {
        // 1. PitExitBrief under accept_save_plan + final_stint_fuel=Push must ignore a push-blocked
        //    SkipFinalSplash in advisory_save!
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut orders = DriverStrategyOrders {
            accept_save_plan: true,
            final_stint_fuel: Some(super::super::orders::StintFuelTarget::Push.into()),
            ..DriverStrategyOrders::default()
        };
        let mut pit_in = base_tick(28);
        pit_in.race.in_pit_lane = true;
        pit_in.race.session_time_s = 2500.0;
        pit_in.orders = orders.clone();
        let _ = ctrl.tick(&pit_in);

        let mut stay_splash = stay_plan(Some(StopForecast {
            lap_p10: 54,
            lap_median: 55,
            lap_p90: 56,
            share: 1.0,
            compound: medium(),
            compound_share: 1.0,
            tyre_action: StopTyreAction::Keep,
        }));
        stay_splash.expected.stops_mean = 1.0;
        let mut adv_splash = stay_plan(None);
        adv_splash.r#move = Move::StayOutSave {
            goal: SaveGoal::SkipFinalSplash,
            plan: super::super::StintFuelPlan::single_stint(2, 5.0),
        };
        adv_splash.expected.stops_mean = 0.0;
        let snap = StrategySnapshot {
            at_s: 2540.0,
            root_lap: 29,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![stay_splash],
            advisory_save: Some(adv_splash),
            rivals: Vec::new(),
        };
        let mut exit = base_tick(29);
        exit.race.pit_stops = 1;
        exit.race.session_time_s = 2540.0;
        exit.orders = orders.clone();
        exit.close_rival_behind = Some(("Rabin".into(), 1.2));
        exit.strategy = Some(snap);
        let ev_exit = ctrl.tick(&exit);
        let brief = ev_exit.iter().find_map(|e| match e {
            ControllerEvent::Speak(s) => match &s.kind {
                StrategySpeechKind::PitExitBrief { action, .. } => Some(action.clone()),
                _ => None,
            },
            _ => None,
        });
        assert!(
            !matches!(brief, Some(PitExitFuelAction::SavePct { .. })),
            "PitExitBrief must not announce push-blocked SkipFinalSplash advisory: {brief:?}"
        );

        // 2. Repaired damage whose pit-exit tick had aero_damage_known=false must re-baseline down
        //    once REST confirms aero_damage=0.0, so new 12% aero damage in Stint 2 IS announced!
        let mut ctrl_dmg = StrategyController::new(ProactiveThresholds::default());
        orders.accept_save_plan = false;
        let mut hit1 = base_tick(10);
        hit1.race.session_time_s = 1000.0;
        hit1.race.body_damage = 2;
        hit1.race.aero_damage = 0.15;
        hit1.race.aero_damage_known = true;
        let _ = ctrl_dmg.tick(&hit1);

        let mut pit_in2 = hit1.clone();
        pit_in2.race.in_pit_lane = true;
        pit_in2.race.session_time_s = 1500.0;
        let _ = ctrl_dmg.tick(&pit_in2);

        // Pit exit: repaired (body=0), but REST aero poll is stale NULL (aero_damage_known=false).
        let mut out_null = base_tick(15);
        out_null.race.pit_stops = 1;
        out_null.race.session_time_s = 1530.0;
        out_null.race.body_damage = 0;
        out_null.race.aero_damage = 0.0;
        out_null.race.aero_damage_known = false;
        let _ = ctrl_dmg.tick(&out_null);

        // 1 s later: REST poll confirms full repair (aero_damage_known=true, aero_damage=0.0).
        let mut out_repaired = out_null.clone();
        out_repaired.race.session_time_s = 1531.0;
        out_repaired.race.aero_damage_known = true;
        let _ = ctrl_dmg.tick(&out_repaired);

        // Later in Stint 2: pilot suffers new 12% aero damage (below old Stint 1 15%!).
        let mut hit2 = out_repaired.clone();
        hit2.race.lap = 18;
        hit2.race.session_time_s = 1800.0;
        hit2.race.aero_damage = 0.12;
        let ev_hit2 = ctrl_dmg.tick(&hit2);
        assert!(
            ev_hit2.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::BodyworkDamage { aero_pct: 12, .. })
            )),
            "repaired aero confirmed after NULL pit-exit frame must re-baseline so new 12% aero fires: {ev_hit2:?}"
        );
    }

    #[test]
    fn pit_exit_brief_reports_manage_fuel_for_unadopted_skip_final_splash() {
        let make_splash_stay = || {
            let mut s = stay_plan(Some(StopForecast {
                lap_p10: 54,
                lap_median: 55,
                lap_p90: 56,
                share: 0.99,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            }));
            s.expected.stops_mean = 1.0;
            s
        };
        let lead = |time_s_mean: f64| crate::engineer::strategy::LeadDelta {
            pos_mean: 0.0,
            pos_se: 0.1,
            time_s_mean,
            time_s_se: 0.5,
        };
        let make_adv = |goal: SaveGoal, pct: f64, p_dry: f64| {
            let mut p = stay_plan(None);
            p.r#move = Move::StayOutSave {
                goal,
                plan: super::super::StintFuelPlan::single_stint(2, pct),
            };
            p.expected.stops_mean = 0.0;
            p.expected.p_dry = p_dry;
            p.lead_over_next = Some(lead(12.0));
            p
        };

        // 1. Autonomous mode (accept_save_plan = false) exiting into a splash-prone final stint
        //    with a feasible unadopted SkipFinalSplash advisory and negative flag margin (-1.4):
        //    must emit ManageFuel rather than contradicting the upcoming save with Push.
        let mut ctrl = StrategyController::new(ProactiveThresholds::default());
        let mut pit_in = base_tick(30);
        pit_in.race.in_pit_lane = true;
        pit_in.race.session_time_s = 2800.0;
        let _ = ctrl.tick(&pit_in);

        let mut exit = base_tick(31);
        exit.race.pit_stops = 1;
        exit.race.session_time_s = 2845.0;
        exit.live_margin_laps = Some(-1.4);
        exit.close_rival_ahead = Some(("Rabin".into(), 2.8));
        exit.strategy = Some(StrategySnapshot {
            at_s: 2845.0,
            root_lap: 31,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![make_splash_stay()],
            advisory_save: Some(make_adv(SaveGoal::SkipFinalSplash, 4.1, 0.0)),
            rivals: Vec::new(),
        });
        let ev = ctrl.tick(&exit);
        assert!(
            ev.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        stint: 2,
                        action: PitExitFuelAction::ManageFuel,
                        margin_laps: Some(m),
                        ..
                    } if (m + 1.4).abs() < 1e-6
                )
            )),
            "unadopted feasible SkipFinalSplash with negative margin must emit ManageFuel: {ev:?}"
        );

        // 2. Infeasible SkipFinalSplash (p_dry > MAX_P_DRY_GATE) must NOT trigger ManageFuel.
        let mut ctrl_infeas = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_infeas.tick(&pit_in);
        let mut exit_infeas = exit.clone();
        exit_infeas.close_rival_ahead = None;
        exit_infeas.strategy.as_mut().unwrap().advisory_save =
            Some(make_adv(SaveGoal::SkipFinalSplash, 11.0, 0.20));
        let ev_infeas = ctrl_infeas.tick(&exit_infeas);
        assert!(
            !ev_infeas.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "infeasible SkipFinalSplash must not emit ManageFuel: {ev_infeas:?}"
        );

        // 3. Non-final CutStopAcrossRace advisory (large negative flag deficit) must NOT emit ManageFuel.
        let mut ctrl_multi = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_multi.tick(&pit_in);
        let mut exit_multi = exit.clone();
        exit_multi.live_margin_laps = Some(-25.0);
        exit_multi.close_rival_ahead = None;
        exit_multi.strategy.as_mut().unwrap().advisory_save =
            Some(make_adv(SaveGoal::CutStopAcrossRace, 5.0, 0.0));
        let ev_multi = ctrl_multi.tick(&exit_multi);
        assert!(
            !ev_multi.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "non-final CutStopAcrossRace advisory must not emit ManageFuel: {ev_multi:?}"
        );

        // 4. Push-blocked SkipFinalSplash (final_stint_fuel = Push) must NOT emit ManageFuel.
        let mut ctrl_push = StrategyController::new(ProactiveThresholds::default());
        let push_orders = DriverStrategyOrders {
            final_stint_fuel: Some(super::super::orders::StintFuelTarget::Push.into()),
            ..DriverStrategyOrders::default()
        };
        let mut pit_in_push = pit_in.clone();
        pit_in_push.orders = push_orders.clone();
        let _ = ctrl_push.tick(&pit_in_push);
        let mut exit_push = exit.clone();
        exit_push.orders = push_orders;
        let ev_push = ctrl_push.tick(&exit_push);
        assert!(
            !ev_push.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "push-blocked SkipFinalSplash must not emit ManageFuel: {ev_push:?}"
        );

        // 5. Losing SkipFinalSplash advisory (`held_for = 0`) must NOT emit ManageFuel.
        let mut ctrl_losing = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_losing.tick(&pit_in);
        let mut exit_losing = exit.clone();
        exit_losing.close_rival_ahead = None;
        let mut losing_adv = make_adv(SaveGoal::SkipFinalSplash, 4.1, 0.0);
        losing_adv.held_for = 0;
        exit_losing.strategy.as_mut().unwrap().advisory_save = Some(losing_adv);
        let ev_losing = ctrl_losing.tick(&exit_losing);
        assert!(
            !ev_losing.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "losing SkipFinalSplash (held_for = 0) must not emit ManageFuel: {ev_losing:?}"
        );

        // 6. AutoFuelSaving::Off must NOT emit ManageFuel even with a winning SkipFinalSplash.
        let mut ctrl_off = StrategyController::new(ProactiveThresholds::default());
        let mut pit_in_off = pit_in.clone();
        pit_in_off.auto_fuel_saving = crate::config::AutoFuelSaving::Off;
        let _ = ctrl_off.tick(&pit_in_off);
        let mut exit_off = exit.clone();
        exit_off.auto_fuel_saving = crate::config::AutoFuelSaving::Off;
        exit_off.close_rival_ahead = None;
        let ev_off = ctrl_off.tick(&exit_off);
        assert!(
            !ev_off.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "AutoFuelSaving::Off must not emit ManageFuel: {ev_off:?}"
        );

        // 7. A SkipFinalSplash too weak for the tracker to offer (1.5 s) must NOT emit ManageFuel,
        //    while one it will offer must, even if it cuts only 0.20 stops on average.
        let mut ctrl_nocut = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_nocut.tick(&pit_in);
        let mut exit_nocut = exit.clone();
        exit_nocut.close_rival_ahead = None;
        let mut nocut_adv = make_adv(SaveGoal::SkipFinalSplash, 4.1, 0.0);
        nocut_adv.lead_over_next = Some(lead(1.5));
        exit_nocut.strategy.as_mut().unwrap().advisory_save = Some(nocut_adv);
        let ev_nocut = ctrl_nocut.tick(&exit_nocut);
        assert!(
            !ev_nocut.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "SkipFinalSplash the tracker won't offer must not emit ManageFuel: {ev_nocut:?}"
        );
        let mut ctrl_small = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_small.tick(&pit_in);
        let mut exit_small = exit.clone();
        exit_small.live_margin_laps = Some(0.4);
        let snap = exit_small.strategy.as_mut().unwrap();
        snap.plans[0].expected.stops_mean = 0.20;
        snap.plans[0].follows.as_mut().unwrap().share = 0.20;
        let ev_small = ctrl_small.tick(&exit_small);
        assert!(
            ev_small.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::ManageFuel,
                        ..
                    }
                )
            )),
            "a 0.20-stop save the tracker will offer must emit ManageFuel: {ev_small:?}"
        );
        // With a plan accepted in an earlier stint, that same save is already adopted and leading:
        // brief its target.
        let mut ctrl_adopted = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_adopted.tick(&pit_in);
        let mut exit_adopted = exit_small.clone();
        exit_adopted.orders.accept_save_plan = true;
        let snap = exit_adopted.strategy.as_mut().unwrap();
        let mut save = snap.advisory_save.take().unwrap();
        save.lead_over_stay_out = save.lead_over_next;
        snap.plans.insert(0, save);
        let ev_adopted = ctrl_adopted.tick(&exit_adopted);
        assert!(
            ev_adopted.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::SavePct { pct, .. },
                        ..
                    } if (pct - 4.1).abs() < 1e-6
                )
            )),
            "{ev_adopted:?}"
        );

        // The new root's first 64 races overrate a save that gains only 1.5 s: wait for it to
        // refine, then brief push.
        let mut ctrl_early = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_early.tick(&pit_in);
        let mut exit_refined = exit_nocut.clone();
        exit_refined.close_rival_ahead = exit.close_rival_ahead.clone();
        let mut exit_early = exit_refined.clone();
        let snap = exit_early.strategy.as_mut().unwrap();
        snap.races_simulated = 64;
        snap.advisory_save.as_mut().unwrap().lead_over_next = Some(lead(12.0));
        let ev_early = ctrl_early.tick(&exit_early);
        assert!(ev_early.is_empty(), "{ev_early:?}");
        let ev_refined = ctrl_early.tick(&exit_refined);
        assert!(
            ev_refined.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(
                    s.kind,
                    StrategySpeechKind::PitExitBrief {
                        action: PitExitFuelAction::Push { .. },
                        ..
                    }
                )
            )),
            "{ev_refined:?}"
        );

        // 8. Splash-prone final stint with winning stop-cutting SkipFinalSplash and positive
        //    median margin (+0.20, e.g. under 0.5-lap custom margin or borderline +1 lap) OR
        //    missing margin (None) must emit ManageFuel rather than Push!
        for margin_opt in [Some(0.20), None] {
            let mut ctrl_pos = StrategyController::new(ProactiveThresholds::default());
            let _ = ctrl_pos.tick(&pit_in);
            let mut exit_pos = exit.clone();
            exit_pos.live_margin_laps = margin_opt;
            exit_pos.push_margin_laps_to_target = None;
            exit_pos.close_rival_ahead = None;
            let ev_pos = ctrl_pos.tick(&exit_pos);
            assert!(
                ev_pos.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(s) if matches!(
                        s.kind,
                        StrategySpeechKind::PitExitBrief {
                            stint: 2,
                            action: PitExitFuelAction::ManageFuel,
                            ..
                        }
                    )
                )),
                "winning stop-cutting SkipFinalSplash with margin {margin_opt:?} must emit ManageFuel, not Push: {ev_pos:?}"
            );
        }

        // 9. Borderline 25-49% splash-risk final stint (`follows.share = 0.35`, `stops_mean = 0.35`,
        //    so `is_final_stint` is true via `plan_reaches_flag`) with a winning stop-cutting
        //    SkipFinalSplash (`stops_mean = 0.0`) and positive (+0.7) or missing (None) margin
        //    must STILL emit ManageFuel rather than Push!
        for margin_opt in [Some(0.7), None] {
            let mut ctrl_band = StrategyController::new(ProactiveThresholds::default());
            let _ = ctrl_band.tick(&pit_in);
            let mut exit_band = exit.clone();
            exit_band.live_margin_laps = margin_opt;
            exit_band.push_margin_laps_to_target = None;
            exit_band.close_rival_ahead = None;
            let mut stay_35 = stay_plan(Some(StopForecast {
                lap_p10: 54,
                lap_median: 55,
                lap_p90: 56,
                share: 0.35,
                compound: medium(),
                compound_share: 1.0,
                tyre_action: StopTyreAction::Keep,
            }));
            stay_35.expected.stops_mean = 0.35;
            exit_band.strategy.as_mut().unwrap().plans = vec![stay_35];
            let ev_band = ctrl_band.tick(&exit_band);
            assert!(
                ev_band.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(s) if matches!(
                        s.kind,
                        StrategySpeechKind::PitExitBrief {
                            stint: 2,
                            action: PitExitFuelAction::ManageFuel,
                            ..
                        }
                    )
                )),
                "35%-splash final stint with winning SkipFinalSplash and margin {margin_opt:?} must emit ManageFuel: {ev_band:?}"
            );
        }

        // 10. Non-final stint with a winning stop-cutting CutStopAcrossRace or BridgeToEvent
        //     advisory (`held_for > 0`, `p_dry <= 0.015`, `Auto`/`Propose`) AND a close rival
        //     must NOT emit a contradictory `PitExitBrief { Push }` before `FuelSaveTracker`
        //     speaks the save call!
        for adv_goal in [SaveGoal::CutStopAcrossRace, SaveGoal::BridgeToEvent] {
            let mut ctrl_nf = StrategyController::new(ProactiveThresholds::default());
            let _ = ctrl_nf.tick(&pit_in);
            ctrl_nf.clean_green_laps_completed = 20;
            let mut exit_nf = exit.clone();
            exit_nf.live_margin_laps = Some(-25.0);
            exit_nf.close_rival_ahead = None;
            exit_nf.close_rival_behind = Some(("Rabin".into(), 1.2));
            let mut stay2 = make_splash_stay();
            stay2.expected.stops_mean = 2.0;
            let mut adv = make_adv(adv_goal, 5.0, 0.0);
            adv.held_for = 1;
            adv.expected.stops_mean = if adv_goal == SaveGoal::CutStopAcrossRace {
                1.0
            } else {
                2.0
            };
            exit_nf.strategy.as_mut().unwrap().plans = vec![stay2];
            exit_nf.strategy.as_mut().unwrap().advisory_save = Some(adv);
            let ev_nf = ctrl_nf.tick(&exit_nf);
            assert!(
                !ev_nf.iter().any(|e| matches!(
                    e,
                    ControllerEvent::Speak(s) if matches!(
                        s.kind,
                        StrategySpeechKind::PitExitBrief {
                            action: PitExitFuelAction::Push { .. },
                            ..
                        }
                    )
                )),
                "winning non-final {adv_goal:?} advisory with close rival must not emit contradictory Push brief: {ev_nf:?}"
            );
        }

        // 11. The brief may only give way to a save that `FuelSaveTracker` will actually offer.
        let brief_action = |ev: &[ControllerEvent]| {
            ev.iter().find_map(|e| match e {
                ControllerEvent::Speak(s) => match &s.kind {
                    StrategySpeechKind::PitExitBrief { action, .. } => Some(action.clone()),
                    _ => None,
                },
                _ => None,
            })
        };
        let push = Some(PitExitFuelAction::Push {
            explicit_order: false,
        });
        let non_final_exit = |gain_s: f64, held_for: u32, pct: f64| {
            let mut t = exit.clone();
            t.live_margin_laps = Some(-25.0);
            let mut stay2 = make_splash_stay();
            stay2.expected.stops_mean = 2.0;
            let mut adv = make_adv(SaveGoal::CutStopAcrossRace, pct, 0.0);
            adv.held_for = held_for;
            adv.expected.stops_mean = 1.0;
            adv.lead_over_next = Some(lead(gain_s));
            let snap = t.strategy.as_mut().unwrap();
            snap.plans = vec![stay2];
            snap.advisory_save = Some(adv);
            t
        };

        // 11a. A 1.5 s gain is below `PROPOSE_MIN_GAIN_S`: brief Push at once.
        let mut ctrl_weak = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_weak.tick(&pit_in);
        let ev_weak = ctrl_weak.tick(&non_final_exit(1.5, 1, 5.0));
        assert_eq!(brief_action(&ev_weak), push, "{ev_weak:?}");

        // 11b. A save above the pilot's `Auto` cap is never offered either.
        let mut ctrl_cap = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_cap.tick(&pit_in);
        let mut exit_cap = non_final_exit(12.0, 1, 5.0);
        exit_cap.orders.default_fuel = super::super::orders::StintFuelTarget::Auto {
            max_save_pct: Some(3.0),
        }
        .into();
        let ev_cap = ctrl_cap.tick(&exit_cap);
        assert_eq!(brief_action(&ev_cap), push, "{ev_cap:?}");

        // 11c. A clear save seen on one root only holds the brief. If the next root drops it, the
        //      Push brief still plays.
        let mut ctrl_noise = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_noise.tick(&pit_in);
        ctrl_noise.clean_green_laps_completed = 20;
        let ev_hold = ctrl_noise.tick(&non_final_exit(12.0, 1, 5.0));
        assert_eq!(brief_action(&ev_hold), None, "{ev_hold:?}");
        let mut gone = non_final_exit(12.0, 1, 5.0);
        gone.race.lap = 32;
        gone.race.session_time_s = 2950.0;
        let snap = gone.strategy.as_mut().unwrap();
        snap.at_s = 2950.0;
        snap.root_lap = 32;
        snap.advisory_save = None;
        let ev_gone = ctrl_noise.tick(&gone);
        assert_eq!(brief_action(&ev_gone), push, "{ev_gone:?}");

        // 11d. If the next root confirms it, the tracker speaks the save and the brief stays silent.
        let mut ctrl_conf = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_conf.tick(&pit_in);
        ctrl_conf.clean_green_laps_completed = 20;
        let _ = ctrl_conf.tick(&non_final_exit(12.0, 1, 5.0));
        let mut confirmed = non_final_exit(12.0, 2, 5.0);
        confirmed.auto_fuel_saving = crate::config::AutoFuelSaving::Auto;
        confirmed.race.lap = 32;
        confirmed.race.session_time_s = 2950.0;
        let snap = confirmed.strategy.as_mut().unwrap();
        snap.at_s = 2950.0;
        snap.root_lap = 32;
        let ev_conf = ctrl_conf.tick(&confirmed);
        assert_eq!(brief_action(&ev_conf), None, "{ev_conf:?}");
        assert!(
            ev_conf.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::FuelSave(_))
            )),
            "the confirmed save must be spoken: {ev_conf:?}"
        );

        // 11e. That next root arrives long after the pit exit. Its first few races must not decide
        //      the brief: they can drop a save that is still good, or keep one that isn't.
        for (early_p_dry, gain_s, brief) in [(1.0 / 64.0, 12.0, None), (0.0, 1.5, push.clone())] {
            let mut ctrl_next = StrategyController::new(ProactiveThresholds::default());
            let _ = ctrl_next.tick(&pit_in);
            ctrl_next.clean_green_laps_completed = 20;
            let _ = ctrl_next.tick(&non_final_exit(12.0, 1, 5.0));
            let next_root = |races: usize, gain_s: f64, p_dry: f64| {
                let mut t = non_final_exit(gain_s, 2, 5.0);
                t.auto_fuel_saving = crate::config::AutoFuelSaving::Auto;
                t.race.lap = 32;
                t.race.session_time_s = 2950.0;
                let snap = t.strategy.as_mut().unwrap();
                snap.at_s = 2950.0;
                snap.root_lap = 32;
                snap.races_simulated = races;
                snap.advisory_save.as_mut().unwrap().expected.p_dry = p_dry;
                t
            };
            let ev_first = ctrl_next.tick(&next_root(64, 12.0, early_p_dry));
            assert!(ev_first.is_empty(), "{ev_first:?}");
            let ev_next = ctrl_next.tick(&next_root(512, gain_s, 0.0));
            assert_eq!(brief_action(&ev_next), brief, "{ev_next:?}");
            let saves = ev_next.iter().any(|e| {
                matches!(
                    e,
                    ControllerEvent::Speak(s) if matches!(s.kind, StrategySpeechKind::FuelSave(_))
                )
            });
            assert_eq!(saves, brief.is_none(), "{ev_next:?}");
        }

        // 12. The pilot cancels the accepted plan in the pit lane, so the tracker won't speak a save
        //     in the new stint, whether or not it has ticked since: brief Push instead of waiting
        //     for it, and don't promise a target on a splash-prone final stint.
        let mut splash_exit = exit.clone();
        splash_exit.strategy.as_mut().unwrap().advisory_save =
            Some(make_adv(SaveGoal::SkipFinalSplash, 4.1, 0.0));
        let mut before_stop = exit.strategy.clone().unwrap();
        before_stop.at_s = 2800.0;
        before_stop.root_pit_stops = 0;
        for (with_save, tracker_ticks_first) in [
            (non_final_exit(12.0, 2, 5.0), true),
            (non_final_exit(12.0, 2, 5.0), false),
            (splash_exit.clone(), true),
            (splash_exit, false),
        ] {
            let mut ctrl_cancel = StrategyController::new(ProactiveThresholds::default());
            let mut racing = base_tick(29);
            racing.orders.accept_save_plan = true;
            racing.strategy = Some(before_stop.clone());
            let _ = ctrl_cancel.tick(&racing);
            ctrl_cancel.clean_green_laps_completed = 20;
            let _ = ctrl_cancel.tick(&pit_in);
            let mut waiting = with_save.clone();
            waiting.strategy = None;
            waiting.speech_pending = !tracker_ticks_first;
            let _ = ctrl_cancel.tick(&waiting);
            let ev_cancel = ctrl_cancel.tick(&with_save);
            assert_eq!(brief_action(&ev_cancel), push, "{ev_cancel:?}");
        }

        // 13. Backing off in stint 1 says nothing about stint 2, even if another call kept the
        //     tracker from ticking since the stop: the brief still waits for the save.
        let mut ctrl_stale = StrategyController::new(ProactiveThresholds::default());
        let mut racing = base_tick(28);
        racing.orders.accept_save_plan = true;
        racing.strategy = Some(before_stop);
        let _ = ctrl_stale.tick(&racing);
        ctrl_stale.clean_green_laps_completed = 20;
        let _ = ctrl_stale.tick(&base_tick(29));
        assert_eq!(
            ctrl_stale.fuel_tracker.state(),
            super::super::fuel_tracker::FuelSaveState::BackedOff
        );
        let _ = ctrl_stale.tick(&pit_in);
        let mut busy = non_final_exit(12.0, 1, 5.0);
        busy.strategy = None;
        busy.speech_pending = true;
        let _ = ctrl_stale.tick(&busy);
        let ev_stale = ctrl_stale.tick(&non_final_exit(12.0, 1, 5.0));
        assert_eq!(brief_action(&ev_stale), None, "{ev_stale:?}");

        // 14. After an early stop the tracker still waits for its green laps, so it won't speak the
        //     save soon: brief Push now rather than dropping the brief.
        let mut ctrl_early = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_early.tick(&pit_in);
        ctrl_early.clean_green_laps_completed = 1;
        let ev_early = ctrl_early.tick(&non_final_exit(12.0, 1, 5.0));
        assert_eq!(brief_action(&ev_early), push, "{ev_early:?}");

        // 15. An empty non-final pit-exit brief (no previous order, Auto, no margin, no rival)
        //     must be consumed right away even if a held_for == 1 save advisory is present, so a
        //     rival closing within 5 s a lap later cannot trigger a stale "Pit exit: free to push".
        let mut ctrl_empty = StrategyController::new(ProactiveThresholds::default());
        let _ = ctrl_empty.tick(&pit_in);
        ctrl_empty.clean_green_laps_completed = 20;
        let mut empty_exit = non_final_exit(12.0, 1, 5.0);
        empty_exit.close_rival_ahead = None;
        empty_exit.close_rival_behind = None;
        let ev_empty = ctrl_empty.tick(&empty_exit);
        assert_eq!(brief_action(&ev_empty), None, "{ev_empty:?}");
        let mut next_lap = non_final_exit(0.0, 0, 5.0);
        next_lap.race.lap = 31;
        next_lap.race.session_time_s = 3220.0;
        next_lap.strategy.as_mut().unwrap().at_s = 3220.0;
        next_lap.strategy.as_mut().unwrap().advisory_save = None;
        next_lap.close_rival_ahead = Some(("Rival".into(), 2.5));
        let ev_later = ctrl_empty.tick(&next_lap);
        assert_eq!(
            brief_action(&ev_later),
            None,
            "stale empty pit-exit brief must not fire a lap later when a rival closes: {ev_later:?}"
        );
    }

    #[test]
    fn controller_renders_and_localizes_phase_transition_and_multiphase_initiate_cues() {
        use super::super::fuel_tracker::{FuelSaveCue, PhaseCueHint};
        use super::super::SaveGoal;

        let push_text = fuel_save_fallback_text(
            &FuelSaveSpeechKind::PhaseTransition {
                lap: 20,
                next_cue: None,
            },
            "en",
        );
        assert!(
            push_text.contains("20") && push_text.to_lowercase().contains("push"),
            "push transition fallback text: {push_text}"
        );

        let save_cue = FuelSaveCue {
            goal: SaveGoal::DriverOrder,
            stint: 1,
            save_pct: 6.0,
            target_burn: 2.45,
            uses_energy: false,
            zones: Vec::new(),
            motor_map_step_up: false,
            short_shift_rpm: None,
            gain_s: None,
            phase_hint: None,
        };
        let save_text = fuel_save_fallback_text(
            &FuelSaveSpeechKind::PhaseTransition {
                lap: 8,
                next_cue: Some(save_cue.clone()),
            },
            "en",
        );
        assert!(
            save_text.contains("8") && save_text.contains("6"),
            "save transition fallback text: {save_text}"
        );

        let until_cue = FuelSaveCue {
            phase_hint: Some(PhaseCueHint::UntilLap(20)),
            ..save_cue.clone()
        };
        let init_until = fuel_save_fallback_text(&FuelSaveSpeechKind::Initiate(until_cue), "en");
        assert!(
            init_until.contains("20") && init_until.to_lowercase().contains("push"),
            "UntilLap initiate text: {init_until}"
        );

        let push_now_cue = FuelSaveCue {
            phase_hint: Some(PhaseCueHint::PushForNow),
            ..save_cue
        };
        let init_push_now =
            fuel_save_fallback_text(&FuelSaveSpeechKind::Initiate(push_now_cue.clone()), "en");
        assert!(
            init_push_now.to_lowercase().contains("push") && init_push_now.contains("6"),
            "PushForNow initiate text: {init_push_now}"
        );

        // LLM moment_text must honor PushForNow (no "Lift at" zones!) and UntilLap(20), and
        // Propose fallback must also honor PushForNow.
        let mut zoned_push_now = push_now_cue;
        zoned_push_now.zones = vec![ZoneCue {
            turn_index: 1,
            name: "Turn 1".into(),
            lift_m: 80.0,
            save_pct: 6.0,
        }];
        let moment_push_now =
            fuel_save_moment_text(&FuelSaveSpeechKind::Initiate(zoned_push_now.clone()));
        assert!(
            moment_push_now.to_lowercase().contains("push")
                && !moment_push_now.contains("Lift at"),
            "PushForNow Initiate moment_text must not tell pilot to lift now: {moment_push_now}"
        );
        let propose_push_now_fb =
            fuel_save_fallback_text(&FuelSaveSpeechKind::Propose(zoned_push_now.clone()), "en");
        assert!(
            propose_push_now_fb.to_lowercase().contains("push"),
            "PushForNow Propose fallback must mention pushing for now: {propose_push_now_fb}"
        );
        let propose_push_now_moment =
            fuel_save_moment_text(&FuelSaveSpeechKind::Propose(zoned_push_now));
        assert!(
            propose_push_now_moment.to_lowercase().contains("push flat out for now"),
            "PushForNow Propose moment_text must mention pushing for now: {propose_push_now_moment}"
        );
        let until_cue2 = FuelSaveCue {
            phase_hint: Some(PhaseCueHint::UntilLap(20)),
            ..FuelSaveCue {
                goal: SaveGoal::DriverOrder,
                stint: 1,
                save_pct: 6.0,
                target_burn: 2.45,
                uses_energy: false,
                zones: Vec::new(),
                motor_map_step_up: false,
                short_shift_rpm: None,
                gain_s: None,
                phase_hint: None,
            }
        };
        let moment_init_until =
            fuel_save_moment_text(&FuelSaveSpeechKind::Initiate(until_cue2.clone()));
        assert!(
            moment_init_until.contains("lap 20"),
            "UntilLap Initiate moment_text must mention lap 20: {moment_init_until}"
        );
        let moment_prop_until =
            fuel_save_moment_text(&FuelSaveSpeechKind::Propose(until_cue2.clone()));
        assert!(
            moment_prop_until.contains("lap 20"),
            "UntilLap Propose moment_text must mention lap 20: {moment_prop_until}"
        );
        let moment_trans_until = fuel_save_moment_text(&FuelSaveSpeechKind::PhaseTransition {
            lap: 8,
            next_cue: Some(until_cue2),
        });
        assert!(
            moment_trans_until.contains("lap 20"),
            "UntilLap PhaseTransition moment_text must mention lap 20: {moment_trans_until}"
        );
    }
}
