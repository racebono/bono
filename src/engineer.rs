//! The race engineer: what the pilot says on the radio (transcribed) goes to the language model,
//! which answers from the running simulator's telemetry with the `engineer` tool, and the answer
//! is spoken back over the radio as the model writes it.

use crate::{
    account::{Account, Status},
    arrstr,
    config::{ArrayStr, Config, EngineerStyle, ModelConfig, ModelProvider},
    language::{self, LanguageDetector},
    provider::{
        Reply, Steer, StopReason, Tools,
        bono_cloud::{self, CommentaryAccess, GameSession, HeldLease, Lease},
    },
    sim::{
        Sim,
        pit::{PitMenu, PitService},
    },
    sqlite::pool::Pool,
    synthesizer::{Drain, Drained, Speech, SpeechInput, SpeechOutput, Synthesizer, plays_on},
    task::Task,
};
use bono_i18n::t;
use schedule::{
    Batch, Change, Fired, NO_REQUESTS, RequestId, SILENCE, Schedule, tool::ScheduleTool,
};
use sdl3::audio::{AudioDevice, AudioStreamOwner};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{self, AtomicBool, AtomicU32},
    },
    task::Poll,
    time::{Duration, Instant, SystemTime},
};
use acknowledgement::Acknowledgement;
use answer::{
    byok::{ByokAnswers, SimpleScheduleTool},
    client::{
        AnswerClient, AnswerEvent, AnswerMode, AnswerRequest, Answers, ReplyLanguage, Route,
    },
    prompt::{AnswerTools, build_prompts, build_tools},
    transcript::{ANSWER_EXCHANGES, SpokenTranscript, TranscriptEntry},
};
use commentary::{
    CommentaryOutcome, QueuedCommentary,
    pulse::QuietState,
    session::{CommentaryBackend, CommentaryInput, CommentarySession},
    worker::{BonoCloudCommentaryClient, ByokCommentaryClient, CommentaryClient},
};
use futures::future::join_all;
use proactive::{CallOutcome, CallPriority, CallStatus, ProactiveThresholds, QueuedCall};
use scheduler::{
    CommentaryCheck, Release, SchedulerContext, SpeechScheduler, TrackNow, asked_since,
    is_commentary_stale, is_proactive_stale,
};
use strategy::{
    autopit::{self, Damage, Outcome, SeenStore},
    controller::{
        ControllerEvent, ControllerTick, LivePitPreparer, NORMAL_MOTIVATION_TIMEOUT,
        SpeechContext, StrategyController, StrategySpeech,
        URGENT_MOTIVATION_TIMEOUT, URGENT_PIT_DEADLINE_S, apply_prepare_outcome,
        execute_prepare_with_fallback, format_urgent_compound_correction,
        format_urgent_prep_failed_followup, render_strategy_speech,
    },
};
use timeline::Timeline;
use tokio::{
    runtime::Handle,
    sync::{Mutex, mpsc},
};
use pit::PitTool;
use tool::{
    AdjustStrategyTool, ConditionId, Engineer as EngineerTool, Progress, ScorePlanTool,
    live_session, row,
};
use weather::learning::Learning;

pub(crate) mod acknowledgement;
pub(crate) mod answer;
pub(crate) mod commentary;
mod pit;
pub(crate) mod proactive;
pub(crate) mod scheduler;
mod schedule;
pub(crate) mod strategy;
mod timeline;
mod tool;
pub(crate) mod weather;

/// One line of the conversation, as the chat shows it.
pub struct ChatEntry {
    pub speaker: Speaker,
    pub text: String,
    /// Small print under it (e.g. the tokens an answer took)
    pub detail: Option<String>,
}

/// What the pilot said on the radio, as it was heard.
pub enum Heard {
    /// A question in the pilot's language, answered with the selected or an available voice.
    /// `released`: when the pilot stopped talking.
    Question {
        text: String,
        /// `None` if the engine didn't say: it's told by the text
        lang: Option<ArrayStr<2>>,
        released: Instant,
    },
    /// Something said in a language without a voice
    Unvoiced { text: String, lang: ArrayStr<2> },
    /// Nothing understood: noise, silence, or a language too unclear
    Nothing,
    /// There's no voice to answer with
    NoVoice,
    /// The speech to text model in use can't hear the language expected
    UnsupportedLanguage(ArrayStr<2>),
    /// The pilot stopped too soon to have said anything: likely pressed by accident
    TooShort,
    /// The talk button was pressed, but nothing can listen
    NotListening(NotListening),
    /// Recording or transcribing failed
    Failed(anyhow::Error),
}

/// Why nothing can listen to the radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotListening {
    NoMicrophone,
    /// No speech to text model is on disk, or it couldn't be loaded
    NoModel,
    /// The speech to text model is still loading
    Loading,
}

/// How long after checking Bono Cloud entitlement for proactive leasing failed it's asked again.
const CLOUD_ACCESS_RETRY: Duration = Duration::from_secs(60);

/// How many times in a row nothing can be understood before the pilot is told what to check.
const MISHEARD_HINT: u32 = 3;

/// The longest a released talk button holds scheduled turns back while what was said is heard:
/// a transcription that never comes doesn't keep them from running.
const HEARING_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    Pilot,
    Engineer,
    /// The app: sessions starting, errors, cancelled questions
    Notice,
}

pub struct Engineer {
    client: reqwest::Client,
    /// Who Bono Cloud is used as
    account: Option<Account>,
    /// Everything said, for the chat
    chat: Vec<ChatEntry>,
    /// The language the pilot last asked in, if they have: questions whose language is unclear are
    /// answered in it
    last_lang: Option<ArrayStr<2>>,
    /// Which language typed questions are in (the model answers in the pilot's language)
    languages: LanguageDetector,
    /// The tool for the recording the running simulator has, from the moment it has one: its
    /// tables are kept up to date in the background, so the first question finds them ready
    tool: Option<EngineerTool>,
    /// The conversation for the database the tool reads. `None` until the first question, and
    /// again once the simulator stops, letting go of its database
    session: Option<Session>,
    /// A new session was asked for: the next question starts one
    new_session: bool,
    /// The question being answered
    turn: Option<Turn>,
    /// The turns aborted in this conversation. Each one's future holds the conversation until
    /// the runtime drops it, so [`Self::drop_session`] waits for them first.
    aborted: Vec<Box<dyn AbortedTurn>>,
    /// Answers waiting for their first piece of speech, in the order they were
    /// [queued](Self::queue): each joins the back of `line` once it has one, so an answer still
    /// being thought about never holds up one that's ready
    incoming: Vec<Playback>,
    /// The line of answers, in the order they're played: the front one plays, the others wait
    /// with their speech buffered. Only [`Self::fill_gap`] moves one ahead. A scheduled answer
    /// leaves it through [`Self::left`], which resolves its requests
    line: VecDeque<Playback>,
    /// The spotter is speaking: the front answer waits, and carries on from there after
    spotter_held: bool,
    /// The pilot is talking: the front answer waits, as for the spotter
    talking: bool,
    /// The talk button's beep is playing: the front answer waits, as for the spotter
    beeping: bool,
    /// When the pilot stopped talking, while what was said hasn't been heard: a question may be
    /// on its way, which would drop a scheduled turn started now. Waited for no longer than
    /// [`HEARING_WAIT`]
    hearing: Option<Instant>,
    /// Times in a row nothing was understood on the radio
    misheard: u32,
    /// The pilot's requests for later. They outlive conversations: only a new weekend, the
    /// new-session button, the simulator stopping, the recording going away or being switched for
    /// another, and quitting clear them
    schedule: Schedule,
    /// The newest progress the followed tool published: what the schedule last stepped through,
    /// and what a turn's changes are applied at. Kept while the tool has none (its tables
    /// catching up): applied at an older one, the schedule would see the weekend change back
    progress: Option<Progress>,
    /// The conditions registered with the followed tool, as last pushed to it
    registered: Vec<(ConditionId, String)>,
    /// Notes for the model's next message, about what it doesn't know happened (e.g. a change it
    /// confirmed that didn't apply). They go when the conversation ends, and each is told only
    /// to the conversation it's about
    unheard: Vec<Note>,
    /// The scheduled turn running, answering requests that fired: at most one, and never while a
    /// pilot turn runs
    scheduled: Option<ScheduledTurn>,
    /// A scheduled turn failed, and none has finished since: the pilot was told, once for the
    /// outage rather than for every retry
    scheduled_failing: bool,
    /// The model the pilot was told the conversation changes to, while it hasn't started
    announced_model: Option<ModelConfig>,
    /// Where the weather model learns from LMU's finished sessions; none: it doesn't
    learning: Option<Learning>,
    /// The deterministic local strategy controller and its async pit-prep/speech runner (LMU races)
    strategy: StrategyRunner,
    /// The unasked remarks about the session, and its mood
    commentary: CommentarySession,
    /// What the commentary is told of the radio: its times are the current session's
    quiet: QuietState,
    /// The pilot asked Bono Cloud something in the current session
    pilot_asked: bool,
    /// Taken by every change to the game's pit menu, the conversation's and `autopit`'s prepared
    /// stops: one at a time
    pit_lock: pit::PitLock,
    /// The engineer's unprompted speech, synthesized in one piece and waiting for the radio: the
    /// strategy controller's proactive call, the scheduled turns' answers (each with whether it was
    /// cut off), and the commentary. Let go once the spotter and the pilot are quiet and, but for an
    /// urgent call, once it fits before the next braking zone
    scheduler: SpeechScheduler<(ScheduledAnswer, bool), Speech>,
    /// Their speech being synthesized
    synthesizing: Vec<(Parked, SpeechOutput)>,
    /// Counts the scheduled answers parked
    next_parked: u64,
    /// The recording crossed into another epoch since the scheduler last stepped
    epoch_crossed: bool,
    /// Last seen `(tire_flat_or_detached, parts_detached, engine_overheating)` flags, and the
    /// session time when any of them last rose from `false` to `true`
    last_car_trouble: (bool, bool, bool),
    car_trouble_since_s: Option<f64>,
    /// Session time of the pilot's latest question in this session's race: a normal proactive
    /// call written before it goes unsaid (see [`asked_since`])
    pilot_asked_s: Option<f64>,
    /// Proactive calls that played before the pilot's first question opened a session,
    /// drained into the first [`SpokenTranscript`] so follow-ups like "Why box now?" see them
    played_before_session: VecDeque<String>,
    /// Conversation transcript carried across a same-simulator weekend rotation when
    /// `auto_session` is off (the old `Session` is dropped to release its database pool).
    carried_transcript: Option<CarriedTranscript>,
    /// Bono Cloud's session lease for the signed-in account (its user id), which the
    /// conversation, the race analyst, and commentary share: ended here, once the game's over,
    /// neither uses it, the account changes, or the app quits
    cloud_lease: Option<(String, Lease)>,
    /// Proactively warms [`Self::cloud_lease`] and keeps the connection warm while Bono Cloud is
    /// the active provider and a live simulator session is detected, before the pilot's first call
    proactive_lease: Option<ProactiveLease>,
    /// Cached Bono Cloud entitlement for the signed-in account, gating proactive lease creation
    /// so unentitled accounts aren't hit on every session and trials never start passively
    cloud_access: Option<CloudAccess>,
    /// The schedule's clock, when a test sets it: it stands still, and the test moves it on
    #[cfg(test)]
    clock: Option<Instant>,
    /// How long after a question is sent the app pushes its acknowledgement to speech (see
    /// [`acknowledgement`]): `None` turns it off in tests whose turns may run on past
    /// [`ACKNOWLEDGE_AFTER`] without being about that, and a zero delay lets non-timing tests fire
    /// without waiting
    #[cfg(test)]
    acknowledge_after: Option<Duration>,
    /// Scheduled answers given to the synthesizer, when a test stands in for it: their speech
    /// comes when the test sends it
    #[cfg(test)]
    synthesis: Option<Vec<Synthesis>>,
    /// Makes the answer clients started, when a test stands in for the model's provider
    #[cfg(test)]
    answers_factory: Option<AnswersFactory>,
    /// What became of the proactive calls, for a test to look at
    #[cfg(test)]
    outcomes: Vec<CallOutcome>,
    /// The same, of the commentary's remarks
    #[cfg(test)]
    remark_outcomes: Vec<(u64, CommentaryOutcome)>,
    /// The track now, when a test sets it in place of the tool's
    #[cfg(test)]
    track: Option<TrackNow>,
    /// Strategy top move override for tests exercising spotter-hold staleness checks
    #[cfg(test)]
    strategy_top_move_override: Option<String>,
}

/// What speech being synthesized for the scheduler is for
enum Parked {
    /// The proactive call with this id
    Call(u64),
    /// The scheduled answer parked as this
    Answer(u64),
    /// The commentary's remark: one waits at a time
    Remark,
}

/// Makes an [`Answers`] client standing in for the model's provider in a test.
#[cfg(test)]
type AnswersFactory = Box<dyn Fn() -> Box<dyn Answers> + Send>;

/// A scheduled answer given to the stand-in for the synthesizer, in a test.
#[cfg(test)]
struct Synthesis {
    lang: ArrayStr<2>,
    text: String,
    /// Its speech, sent by the test: it ends once this is dropped
    speech: Option<mpsc::UnboundedSender<anyhow::Result<Speech>>>,
}

/// The [unheard](Engineer::unheard) notes a turn's message carries: told again with the next
/// message if the conversation doesn't keep the exchange.
#[derive(Default)]
struct Told {
    notes: Vec<Note>,
    /// Its conversation started over (`auto_session`) before its message was sent: the notes,
    /// about the conversation that's over, were left out and aren't told again
    started_over: Arc<AtomicBool>,
}

impl Told {
    /// The notes to tell with the next message, its exchange forgotten.
    fn untold(&mut self) -> Vec<Note> {
        match self.started_over.load(atomic::Ordering::Relaxed) {
            true => Vec::new(),
            false => std::mem::take(&mut self.notes),
        }
    }
}

/// What a turn's message carries besides the question and its telemetry snapshot, taken from the
/// engineer as the turn starts (see [`SessionState::brief`]).
struct Briefing {
    auto_session: bool,
    /// The pending requests and the next id, which the `schedule` tool stages the turn's changes
    /// against
    pending: Vec<RequestId>,
    next_id: RequestId,
    pending_text: String,
    /// The weekend the pending requests are from
    pending_weekend: Option<i64>,
    /// The [`Told`] notes: the message has those about its conversation as it is once the turn
    /// has the lock on it (see [`Note::conversation`])
    notes: Vec<Note>,
    /// The conversation the turn runs on
    state: Weak<Mutex<SessionState>>,
    /// Which language to reply in, and whether it's told (see [`Engineer::ask`]): carried in
    /// [`AnswerRequest::reply_language`] (`explicit` if told)
    lang: ArrayStr<2>,
    told_lang: bool,
    /// The [`Told`] flag, set if the conversation starts over first
    started_over: Arc<AtomicBool>,
}

/// The engineer's own turn, answering requests that fired. It's never the pilot's: a question
/// asked while it runs drops it rather than steering it, and its text is only had once it's done.
struct ScheduledTurn {
    /// The reply, with the changes to the requests the turn staged
    task: Task<anyhow::Result<(Reply, Vec<Change>)>>,
    /// The requests it answers
    batch: Batch,
    /// The language it's answered in
    lang: ArrayStr<2>,
    told: Told,
}

/// A note for the model's next message (see [`Engineer::unheard`]).
#[derive(Clone)]
struct Note {
    text: String,
    /// The conversation it's about, the only one told it: checked by the turn telling it, once
    /// it has the lock on the conversation, so one started over in that very turn isn't told.
    /// `None`: no conversation has it
    conversation: Option<Conversation>,
}

/// What a scheduled turn's answer in the line answers (see [`Playback::scheduled`]).
struct ScheduledAnswer {
    /// What it says, for the note telling the model if the pilot doesn't hear it
    text: String,
    /// Where its requests fired: it's out of date once one of them is (see
    /// [`Schedule::is_stale`]), and they're resolved once it's played or dropped
    fired: Vec<Fired>,
    /// The conversation that gave it, the only one told if the pilot doesn't hear it
    conversation: Option<Conversation>,
    /// Its chat entry, which says so if it isn't said
    entry: Option<usize>,
}

/// Why a scheduled answer wasn't said: dropped at the front of the line, before it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unsaid {
    /// Out of date by the time the radio was free
    Stale,
    /// One of its requests is gone: cancelled, or dropped as its condition kept failing
    Gone,
}

/// A conversation, as it was when it said something: another one, or the same one started over
/// (`auto_session`), doesn't have what it said.
#[derive(Clone)]
struct Conversation {
    state: Weak<Mutex<SessionState>>,
    starts: u32,
}

impl Conversation {
    /// The conversation `session` has now.
    fn of(session: &Session) -> Self {
        Self {
            state: Arc::downgrade(&session.state),
            starts: session.starts.load(atomic::Ordering::Relaxed),
        }
    }

    /// Whether it's the conversation `session` has now.
    fn is(&self, session: &Session) -> bool {
        // The weak reference keeps the allocation, so another conversation is never taken for it
        Weak::ptr_eq(&self.state, &Arc::downgrade(&session.state))
            && self.starts == session.starts.load(atomic::Ordering::Relaxed)
    }
}

/// An aborted turn's task, a pilot's or a scheduled one, whatever its result: what
/// [`Engineer::drop_session`] waits for.
trait AbortedTurn: Send {
    fn is_finished(&self) -> bool;
    fn ended(self: Box<Self>) -> futures::future::BoxFuture<'static, ()>;
}

impl<T: Send + 'static> AbortedTurn for Task<T> {
    fn is_finished(&self) -> bool {
        Task::is_finished(self)
    }

    fn ended(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(Task::ended(*self))
    }
}

/// Guard ensuring an aborted background strategy task never drops the last `EngineerTool`
/// (which joins worker threads and SQLite pools) directly on a Tokio async worker thread.
struct StrategyToolGuard(Option<EngineerTool>);

impl StrategyToolGuard {
    fn new(tool: EngineerTool) -> Self {
        Self(Some(tool))
    }

    fn get(&self) -> &EngineerTool {
        self.0.as_ref().expect("tool only taken on drop")
    }
}

impl Drop for StrategyToolGuard {
    fn drop(&mut self) {
        if let Some(tool) = self.0.take() {
            match Handle::try_current() {
                Ok(rt) => drop(rt.spawn_blocking(move || drop(tool))),
                Err(_) => drop(tool),
            }
        }
    }
}

/// Builds closed-loop [`LapFeedback`] from the latest completed lap in [`Progress`], waiting until
/// the sim's lap-validity verdict settles (`invalid: Some(_)`), matching `PulseTracker`.
fn last_lap_feedback_from_progress(
    progress: &Progress,
    uses_energy: bool,
) -> Option<crate::engineer::strategy::fuel_tracker::LapFeedback> {
    let ll = progress.last_lap?;
    let invalid = ll.invalid?;
    let lap = u32::try_from(ll.lap).ok()?;
    let clean_green = ll.green && !invalid;
    let actual_burn = if uses_energy {
        ll.energy_used_pct
    } else {
        ll.fuel_used_l
    };
    let obs = progress
        .last_lap_saving_obs
        .filter(|&(vid, l, _)| vid == ll.vehicle && l == ll.lap)
        .map(|(_, _, obs)| obs)
        .unwrap_or_default();
    Some(crate::engineer::strategy::fuel_tracker::LapFeedback {
        lap,
        clean_green,
        actual_burn,
        obs,
    })
}

/// Latest car pit/lap state shared with in-flight async `PrepareAndSpeak` tasks so a stalled
/// `to_finish().await` can re-validate immediately before mutating the sim pit menu or pressing
/// Pit Request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LivePitState {
    lap: u32,
    pit_stops: u32,
    in_pit_lane: bool,
}

/// Tracks a `for_this_lap` prepared pit stop tied to a spoken `call_id` so dropping the call
/// unsaid (whether before or after pressing Pit Request, or after replacement handoff) cancels
/// Bono's own stop request cleanly without leaking or cancelling a live replacement call.
enum PitCallState {
    Active {
        pit: PitTool,
        pressed: bool,
        dropped: bool,
        expected_lap: u32,
        expected_pit_stops: u32,
    },
    /// Superseded by a newer `for_this_lap` box call (`by > id`). Prep that has not started yet
    /// aborts; an in-flight press forwards to the active owner (or cancels immediately if that
    /// owner already dropped or rolled over onto a new lap/stint).
    Superseded {
        pit: PitTool,
        by: u64,
    },
    Played {
        expected_lap: u32,
        expected_pit_stops: u32,
    },
    Dropped,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UrgentBoxState {
    #[default]
    None,
    Active,
    Played,
    Dropped,
}

fn resolve_pit_owner(map: &HashMap<u64, PitCallState>, mut id: u64) -> u64 {
    for _ in 0..map.len() {
        match map.get(&id) {
            Some(PitCallState::Superseded { by, .. }) if *by != id => id = *by,
            _ => break,
        }
    }
    id
}

fn playback_blocks_fuel_tracker(playback: &Playback) -> bool {
    (!playback.started && playback.proactive.is_some()) || playback.scheduled.is_some()
}

fn resolve_prepare_to_finish(
    fuel_plan: Option<&crate::engineer::strategy::fuel_plan::FuelPlan>,
    current_lap: u32,
    current_pit_stops: u32,
    session_time_s: f64,
) -> Option<tool::ToFinish> {
    let plan = fuel_plan.filter(|p| p.matches_live(current_pit_stops, current_lap, session_time_s))?;
    Some(plan.live_to_finish(current_lap))
}

fn should_prepare_pit_shared(
    live: &std::sync::Mutex<LivePitState>,
    pending: &std::sync::Mutex<HashMap<u64, PitCallState>>,
    call_id: Option<u64>,
    expected_lap: Option<u32>,
    expected_pit_stops: u32,
) -> bool {
    let state = *lock(live);
    let stale_lap = expected_lap.is_some_and(|lap| state.lap != lap);
    if stale_lap || state.pit_stops != expected_pit_stops || state.in_pit_lane {
        if let Some(id) = call_id {
            let mut map = lock(pending);
            if matches!(
                map.get(&id),
                Some(PitCallState::Active { pressed: false, .. })
            ) {
                map.insert(id, PitCallState::Dropped);
            }
        }
        return false;
    }
    if let Some(id) = call_id {
        let mut map = lock(pending);
        match map.get(&id) {
            Some(PitCallState::Active { dropped: true, .. }) => {
                map.insert(id, PitCallState::Dropped);
                return false;
            }
            Some(PitCallState::Superseded { .. } | PitCallState::Dropped) => return false,
            // `Played` must still proceed: on `< 18 s` urgent calls `call_id` is queued before
            // prep and may start playing before `to_finish().await` / menu setup begins.
            Some(PitCallState::Active { dropped: false, .. } | PitCallState::Played { .. })
            | None => {}
        }
    }
    true
}

fn note_pit_pressed_shared(
    live: &std::sync::Mutex<LivePitState>,
    pending: &std::sync::Mutex<HashMap<u64, PitCallState>>,
    call_id: Option<u64>,
    pit: &PitTool,
    expected_lap: u32,
    expected_pit_stops: u32,
    pressed: bool,
) -> Option<PitTool> {
    let id = call_id?;
    let state = *lock(live);
    let mut map = lock(pending);
    if !pressed {
        let rolled_over = !state.in_pit_lane
            && (state.lap != expected_lap || state.pit_stops != expected_pit_stops);
        if rolled_over {
            match map.get(&id) {
                Some(PitCallState::Active { pressed: true, .. }) => {
                    map.insert(id, PitCallState::Dropped);
                    return Some(pit.clone());
                }
                Some(PitCallState::Active { pressed: false, .. }) => {
                    map.insert(id, PitCallState::Dropped);
                }
                _ => {}
            }
            return None;
        }
        if let Some(PitCallState::Active {
            pressed: false,
            dropped: true,
            ..
        }) = map.get(&id)
        {
            map.insert(id, PitCallState::Dropped);
        }
        return None;
    }
    let owner_id = resolve_pit_owner(&map, id);
    let owner_rolled_over = match map.get(&owner_id) {
        Some(
            PitCallState::Active {
                expected_lap: ol,
                expected_pit_stops: os,
                ..
            }
            | PitCallState::Played {
                expected_lap: ol,
                expected_pit_stops: os,
            },
        ) => !state.in_pit_lane && (state.lap != *ol || state.pit_stops != *os),
        _ => false,
    };
    // If the owning call itself (including a same-lap `Played` replacement) has already crossed
    // onto a new lap/stint outside pit lane during preparation, cancel the stale Pit Request now.
    if owner_rolled_over {
        map.insert(owner_id, PitCallState::Dropped);
        return Some(pit.clone());
    }
    match map.get_mut(&owner_id) {
        Some(entry @ PitCallState::Active { dropped: true, .. }) => {
            *entry = PitCallState::Dropped;
            Some(pit.clone())
        }
        Some(PitCallState::Active {
            pressed: owner_pressed,
            dropped: false,
            ..
        }) => {
            *owner_pressed = true;
            None
        }
        Some(PitCallState::Dropped) => Some(pit.clone()),
        Some(PitCallState::Played { .. } | PitCallState::Superseded { .. }) | None => None,
    }
}

/// Whether the call is still valid to emit its `< 18 s` follow-up or deferred speech after pit
/// preparation finishes. Staging calls (`expected_lap == None`, e.g. `ApproachingStop` /
/// `StopShifted` with `AfterLaps(2)`) survive crossing start/finish on the same stint.
fn should_emit_pit_followup_shared(
    live: &std::sync::Mutex<LivePitState>,
    pending: &std::sync::Mutex<HashMap<u64, PitCallState>>,
    call_id: Option<u64>,
    expected_lap: Option<u32>,
    expected_pit_stops: u32,
) -> bool {
    let state = *lock(live);
    let stale_lap = expected_lap.is_some_and(|lap| state.lap != lap);
    if stale_lap || state.pit_stops != expected_pit_stops || state.in_pit_lane {
        return false;
    }
    if let Some(id) = call_id {
        let map = lock(pending);
        return matches!(
            map.get(&id),
            Some(PitCallState::Active { dropped: false, .. } | PitCallState::Played { .. })
        );
    }
    true
}

/// Runs the deterministic local [`StrategyController`] on each LMU race progress snapshot while
/// keeping pit-menu I/O and optional Motivation rendering off the UI thread.
struct StrategyRunner {
    controller: StrategyController,
    seen: SeenStore,
    last_seq: Option<u64>,
    next_call_id: u64,
    last_enqueued_id: u64,
    last_urgent_id: u64,
    last_urgent_box: UrgentBoxState,
    /// `(lap, pit_stops)` of the last box call that `Played` to the pilot (cleared on
    /// `CancelStop`, pit entry, stint change, epoch crossing, and `reset`). Used both to prevent
    /// cancelling a same-lap stop already announced to the pilot and to tell
    /// `on_box_call_flipped_back` whether a stop is still armed in this stint.
    played_box_lap: Option<(u32, u32)>,
    box_call_ids: std::collections::HashSet<u64>,
    one_shot_calls: HashMap<u64, (strategy::controller::OneShotCallTag, i64)>,
    race_over: bool,
    cached_byok_client: Option<(ModelConfig, Arc<dyn CommentaryClient>)>,
    ready_tx: mpsc::UnboundedSender<QueuedCall>,
    ready_rx: mpsc::UnboundedReceiver<QueuedCall>,
    /// In-flight strategy tasks paired with whether the task carries spoken output (`Some(speech)`
    /// / `Speak`). Pruned only in [`Self::drain_ready`] so a task that pushes a call into
    /// `ready_rx` and exits before the next `drain_ready` keeps `speech_pending` true.
    tasks: Vec<(tokio::task::JoinHandle<()>, bool)>,
    live_pit_state: Arc<std::sync::Mutex<LivePitState>>,
    pending_pit_calls: Arc<std::sync::Mutex<HashMap<u64, PitCallState>>>,
    pending_cancels: Vec<PitTool>,
}

impl StrategyRunner {
    fn new() -> Self {
        let (ready_tx, ready_rx) = mpsc::unbounded_channel();
        Self {
            controller: StrategyController::new(ProactiveThresholds::default()),
            seen: SeenStore::default(),
            last_seq: None,
            next_call_id: 1,
            last_enqueued_id: 0,
            last_urgent_id: 0,
            last_urgent_box: UrgentBoxState::None,
            played_box_lap: None,
            box_call_ids: std::collections::HashSet::new(),
            one_shot_calls: HashMap::new(),
            race_over: false,
            cached_byok_client: None,
            ready_tx,
            ready_rx,
            tasks: Vec::new(),
            live_pit_state: Arc::default(),
            pending_pit_calls: Arc::default(),
            pending_cancels: Vec::new(),
        }
    }

    fn update_live_pit(&mut self, lap: u32, pit_stops: u32, in_pit_lane: bool) {
        *lock(&self.live_pit_state) = LivePitState {
            lap,
            pit_stops,
            in_pit_lane,
        };
        if in_pit_lane {
            // Making the stop: nothing left to cancel.
            lock(&self.pending_pit_calls).clear();
            self.played_box_lap = None;
        } else if self.played_box_lap.is_some_and(|(_, s)| s != pit_stops) {
            self.played_box_lap = None;
        }
    }

    fn track_box_event(
        &mut self,
        event: &ControllerEvent,
        call_id: u64,
        followup_id: u64,
        pit_tool: Option<&PitTool>,
        lap: u32,
        pit_stops: u32,
    ) -> Option<u64> {
        match event {
            ControllerEvent::PrepareAndSpeak {
                setup,
                speech: Some(_),
                ..
            } if setup.for_this_lap => {
                self.mark_box_call(call_id);
                self.mark_box_call(followup_id);
                if let Some(pit) = pit_tool.cloned() {
                    self.register_pit_call(call_id, pit, lap, pit_stops);
                    Some(call_id)
                } else {
                    None
                }
            }
            ControllerEvent::Speak(speech)
                if matches!(
                    speech.kind,
                    strategy::controller::StrategySpeechKind::BoxNow { .. }
                ) =>
            {
                self.mark_box_call(call_id);
                None
            }
            _ => None,
        }
    }

    fn track_one_shot_event(&mut self, event: &ControllerEvent, call_id: u64) {
        let speech = match event {
            ControllerEvent::Speak(s) => Some(s),
            ControllerEvent::PrepareAndSpeak { speech, .. }
            | ControllerEvent::CancelStop { speech } => speech.as_ref(),
            _ => None,
        };
        if let Some(speech) = speech
            && let Some(tag) = speech.one_shot_tag
        {
            self.one_shot_calls.insert(call_id, (tag, speech.epoch));
        }
    }

    fn played_box_in_stint(&self, pit_stops: u32) -> bool {
        self.played_box_lap.is_some_and(|(_, s)| s == pit_stops)
    }

    fn register_pit_call(
        &mut self,
        call_id: u64,
        pit: PitTool,
        expected_lap: u32,
        expected_pit_stops: u32,
    ) {
        self.box_call_ids.insert(call_id);
        lock(&self.pending_pit_calls).insert(
            call_id,
            PitCallState::Active {
                pit,
                pressed: false,
                dropped: false,
                expected_lap,
                expected_pit_stops,
            },
        );
    }

    fn mark_box_call(&mut self, call_id: u64) {
        self.box_call_ids.insert(call_id);
    }

    fn is_box_call(&self, call_id: u64) -> bool {
        self.box_call_ids.contains(&call_id)
    }

    /// Hands any pending pit-request ownership from older box calls (`id < new_call_id`) over to
    /// `new_call_id` when a newer `for_this_lap` box call or `< 18 s` follow-up replaces it.
    /// Older active entries stay recorded as `Superseded { by: new_call_id }` so unstarted stale
    /// prep aborts and late in-flight presses forward cleanly to `new_call_id`.
    fn handoff_pit_call(&mut self, new_call_id: u64) {
        let mut map = lock(&self.pending_pit_calls);
        let older_active: Vec<u64> = map
            .iter()
            .filter_map(|(&id, state)| {
                (id < new_call_id && matches!(state, PitCallState::Active { .. })).then_some(id)
            })
            .collect();
        let mut any_pressed = false;
        let mut transferred: Option<(PitTool, u32, u32)> = None;
        for old_id in older_active {
            if let Some(PitCallState::Active {
                pit,
                pressed,
                expected_lap,
                expected_pit_stops,
                ..
            }) = map.remove(&old_id)
            {
                any_pressed |= pressed;
                transferred = Some((pit.clone(), expected_lap, expected_pit_stops));
                map.insert(
                    old_id,
                    PitCallState::Superseded {
                        pit,
                        by: new_call_id,
                    },
                );
            }
        }
        let Some((pit, inherited_lap, inherited_stops)) = transferred else {
            return;
        };
        let owner_id = resolve_pit_owner(&map, new_call_id);
        match map.get_mut(&owner_id) {
            Some(entry @ PitCallState::Active { .. }) => {
                if let PitCallState::Active {
                    pit: owner_pit,
                    pressed,
                    dropped,
                    ..
                } = entry
                {
                    *pressed |= any_pressed;
                    if *pressed && *dropped {
                        let cancel = owner_pit.clone();
                        *entry = PitCallState::Dropped;
                        self.pending_cancels.push(cancel);
                    }
                }
            }
            Some(PitCallState::Dropped) => {
                if any_pressed {
                    self.pending_cancels.push(pit);
                }
            }
            Some(PitCallState::Played { .. } | PitCallState::Superseded { .. }) => {}
            None => {
                map.insert(
                    new_call_id,
                    PitCallState::Active {
                        pit,
                        pressed: any_pressed,
                        dropped: false,
                        expected_lap: inherited_lap,
                        expected_pit_stops: inherited_stops,
                    },
                );
            }
        }
    }

    /// Revokes all tracked pending pit calls when `CancelStop` ("Stay out") is issued so
    /// unstarted prep aborts, any in-flight press (even from an already-`Played` `< 18 s` call)
    /// cancels immediately, and any earlier rendering box call (`id < CancelStop.call_id`) is
    /// discarded by `drain_ready` before it can speak after the pit request was cancelled.
    fn revoke_pending_pit_calls(&mut self) {
        self.last_urgent_box = UrgentBoxState::None;
        self.played_box_lap = None;
        self.last_urgent_id = self.last_urgent_id.max(self.next_call_id);
        let mut map = lock(&self.pending_pit_calls);
        for state in map.values_mut() {
            *state = PitCallState::Dropped;
        }
    }

    #[cfg(test)]
    fn should_prepare_pit(
        &self,
        call_id: Option<u64>,
        expected_lap: Option<u32>,
        expected_pit_stops: u32,
    ) -> bool {
        should_prepare_pit_shared(
            &self.live_pit_state,
            &self.pending_pit_calls,
            call_id,
            expected_lap,
            expected_pit_stops,
        )
    }

    #[cfg(test)]
    fn note_pit_pressed(&self, call_id: Option<u64>, pressed: bool) -> Option<PitTool> {
        let state = *lock(&self.live_pit_state);
        let pit = call_id.and_then(|id| {
            let map = lock(&self.pending_pit_calls);
            match map.get(&id) {
                Some(PitCallState::Active { pit, .. } | PitCallState::Superseded { pit, .. }) => {
                    Some(pit.clone())
                }
                _ => None,
            }
        })?;
        note_pit_pressed_shared(
            &self.live_pit_state,
            &self.pending_pit_calls,
            call_id,
            &pit,
            state.lap,
            state.pit_stops,
            pressed,
        )
    }

    #[cfg(test)]
    fn note_pit_pressed_for(
        &self,
        call_id: Option<u64>,
        pit: &PitTool,
        expected_lap: u32,
        expected_pit_stops: u32,
        pressed: bool,
    ) -> Option<PitTool> {
        note_pit_pressed_shared(
            &self.live_pit_state,
            &self.pending_pit_calls,
            call_id,
            pit,
            expected_lap,
            expected_pit_stops,
            pressed,
        )
    }

    #[cfg(test)]
    fn should_emit_pit_followup(
        &self,
        call_id: Option<u64>,
        expected_lap: Option<u32>,
        expected_pit_stops: u32,
    ) -> bool {
        should_emit_pit_followup_shared(
            &self.live_pit_state,
            &self.pending_pit_calls,
            call_id,
            expected_lap,
            expected_pit_stops,
        )
    }

    fn on_call_outcome(&mut self, outcome: CallOutcome) {
        let is_box = self.box_call_ids.remove(&outcome.id);
        let one_shot = self.one_shot_calls.remove(&outcome.id);
        if outcome.id == self.last_urgent_id && self.last_urgent_box == UrgentBoxState::Active {
            self.last_urgent_box = match outcome.status {
                CallStatus::Played => UrgentBoxState::Played,
                CallStatus::Dropped => UrgentBoxState::Dropped,
            };
        }
        if outcome.status == CallStatus::Dropped
            && let Some((tag, call_epoch)) = one_shot
        {
            let current_stint = lock(&self.live_pit_state).pit_stops.saturating_add(1);
            self.controller
                .on_one_shot_dropped(tag, call_epoch, current_stint, self.race_over);
        }
        let mut map = lock(&self.pending_pit_calls);
        match outcome.status {
            CallStatus::Played => {
                let mut played_lap = None;
                if let Some(entry @ PitCallState::Active { .. }) = map.get_mut(&outcome.id)
                    && let PitCallState::Active {
                        expected_lap,
                        expected_pit_stops,
                        ..
                    } = *entry
                {
                    played_lap = Some((expected_lap, expected_pit_stops));
                    *entry = PitCallState::Played {
                        expected_lap,
                        expected_pit_stops,
                    };
                }
                if is_box {
                    self.played_box_lap = Some(played_lap.unwrap_or_else(|| {
                        let live = *lock(&self.live_pit_state);
                        (live.lap, live.pit_stops)
                    }));
                }
            }
            CallStatus::Dropped => {
                if let Some(entry @ PitCallState::Active { .. }) = map.get_mut(&outcome.id) {
                    if let PitCallState::Active {
                        pit,
                        pressed,
                        dropped,
                        expected_lap,
                        expected_pit_stops,
                    } = entry
                    {
                        *dropped = true;
                        let same_lap_already_played =
                            self.played_box_lap == Some((*expected_lap, *expected_pit_stops));
                        if *pressed {
                            let cancel = pit.clone();
                            *entry = PitCallState::Dropped;
                            if !same_lap_already_played {
                                self.pending_cancels.push(cancel);
                            }
                        }
                    }
                }
            }
        }
    }

    fn drain_pending_cancels(&mut self, rt: &Handle) {
        for pit in self.pending_cancels.drain(..) {
            rt.spawn(autopit::cancel_request(pit));
        }
    }

    /// Aborts all in-flight strategy tasks and returns their handles so callers (`drop_tool` /
    /// `quit`) can await completion off the UI thread before releasing the recording.
    fn reset(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        let tasks: Vec<_> = self.tasks.drain(..).map(|(task, _)| task).collect();
        for task in &tasks {
            task.abort();
        }
        // Replace the channel so any in-flight aborted task holding an old sender is immediately
        // disconnected and can never deliver stale calls into a new weekend/session.
        let (ready_tx, ready_rx) = mpsc::unbounded_channel();
        self.ready_tx = ready_tx;
        self.ready_rx = ready_rx;
        self.controller.reset();
        self.seen = SeenStore::default();
        self.last_seq = None;
        self.last_enqueued_id = 0;
        self.last_urgent_id = 0;
        self.last_urgent_box = UrgentBoxState::None;
        self.played_box_lap = None;
        self.box_call_ids.clear();
        self.one_shot_calls.clear();
        self.race_over = false;
        self.cached_byok_client = None;
        *lock(&self.live_pit_state) = LivePitState::default();
        for (_, entry) in lock(&self.pending_pit_calls).drain() {
            if let PitCallState::Active {
                pit,
                pressed: true,
                ..
            } = entry
            {
                self.pending_cancels.push(pit);
            }
        }
        tasks
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_call_id;
        self.next_call_id += 1;
        id
    }

    /// Whether any tracked strategy speech task has not yet been pruned by [`Self::drain_ready`].
    /// Intentionally read-only: pruning happens solely in `drain_ready()` before draining
    /// `ready_rx`, closing the window where a finished task's call is still unread in `ready_rx`.
    fn has_speech_task(&self) -> bool {
        self.tasks.iter().any(|(_, has_speech)| *has_speech)
    }

    /// Drains completed strategy calls, discarding any older call that arrived out of order
    /// behind a newer call while never allowing a `Normal` call to drop a slower `Urgent` call.
    /// Discarded calls report `CallStatus::Dropped` (or hand off pit-request ownership if the
    /// newer urgent call is still an active `for_this_lap` box call) so late pit requests never
    /// leak.
    fn drain_ready(&mut self) -> Vec<QueuedCall> {
        self.tasks.retain(|(task, _)| !task.is_finished());
        let mut ready = Vec::new();
        while let Ok(call) = self.ready_rx.try_recv() {
            if self.is_box_call(call.id)
                && matches!(
                    lock(&self.pending_pit_calls).get(&call.id),
                    Some(PitCallState::Dropped)
                )
            {
                self.on_call_outcome(CallOutcome {
                    id: call.id,
                    status: CallStatus::Dropped,
                });
                continue;
            }
            if call.candidate.priority == CallPriority::Urgent {
                if call.id < self.last_urgent_id {
                    if self.is_box_call(call.id) {
                        match self.last_urgent_box {
                            UrgentBoxState::Active => {
                                self.handoff_pit_call(self.last_urgent_id);
                            }
                            UrgentBoxState::Played => {
                                // The pilot was already told to box by `last_urgent_id`: mark
                                // this late superseded box call Played without cancelling or
                                // re-inserting a zombie entry under `last_urgent_id`.
                                let mut map = lock(&self.pending_pit_calls);
                                if let Some(entry @ PitCallState::Active { .. }) =
                                    map.get_mut(&call.id)
                                    && let PitCallState::Active {
                                        expected_lap,
                                        expected_pit_stops,
                                        ..
                                    } = *entry
                                {
                                    *entry = PitCallState::Played {
                                        expected_lap,
                                        expected_pit_stops,
                                    };
                                }
                            }
                            UrgentBoxState::Dropped | UrgentBoxState::None => {}
                        }
                    }
                    self.on_call_outcome(CallOutcome {
                        id: call.id,
                        status: CallStatus::Dropped,
                    });
                    continue;
                }
                self.last_urgent_id = call.id;
                self.last_urgent_box = if self.is_box_call(call.id) {
                    UrgentBoxState::Active
                } else {
                    UrgentBoxState::None
                };
                self.last_enqueued_id = self.last_enqueued_id.max(call.id);
            } else {
                if call.id < self.last_enqueued_id || call.id < self.last_urgent_id {
                    self.on_call_outcome(CallOutcome {
                        id: call.id,
                        status: CallStatus::Dropped,
                    });
                    continue;
                }
                self.last_enqueued_id = call.id;
            }
            ready.push(call);
        }
        ready
    }
}

/// A question being answered.
struct Turn {
    /// The reply, with the changes to the requests the turn staged, and what was said of it
    task: Task<anyhow::Result<(Reply, Vec<Change>, Acknowledgement)>>,
    /// The language it's answered in
    lang: ArrayStr<2>,
    /// The answer as the model writes it, for the chat
    text: mpsc::UnboundedReceiver<String>,
    /// The chat entry it's written into, once it says something
    entry: Option<usize>,
    /// The pilot's questions asked while it runs, for it to take at its next tool hand-back.
    /// What it leaves there is asked next
    steer: Steer,
    /// The latest of those questions' language and the first one's release, as given to
    /// [`Engineer::ask`]: what it leaves is asked with them. `None` until one is asked
    steered: Option<(Option<ArrayStr<2>>, Option<Instant>)>,
    /// The notes its question carries
    told: Told,
    /// The low tone already sounded for it, as its speech failed, with this many questions asked
    /// since: it only ends with another for those it took (see [`Self::ends_with_tone`])
    toned: Option<usize>,
    /// Its answer was cut off partway (see [`Engineer::cut_front`]): it ends with the low tone
    cut: bool,
}

impl Turn {
    /// Whether it ends with the low tone, going by whether that leaves it `unanswered`. Once its
    /// speech failed, nothing it writes is heard: the tone that sounded then is all that's heard
    /// for the questions asked before it, and a question asked since gets its own.
    fn ends_with_tone(&self, unanswered: bool) -> bool {
        match self.toned {
            Some(asked_since) => asked_since > 0,
            None => unanswered || self.cut,
        }
    }

    /// Writes the answer so far into its entry in `chat`.
    fn write_into(&mut self, chat: &mut Vec<ChatEntry>) {
        while let Ok(text) = self.text.try_recv() {
            match self.entry {
                Some(entry) => chat[entry].text.push_str(&text),
                None => {
                    self.entry = Some(chat.len());
                    chat.push(ChatEntry {
                        speaker: Speaker::Engineer,
                        text,
                        detail: None,
                    });
                }
            }
        }
    }
}

/// An answer in the engineer's line: speech played as it's synthesized.
pub struct Playback {
    speech: SpeechOutput,
    /// Opened with the first piece of speech. Dropping it stops playback
    stream: Option<AudioStreamOwner>,
    /// All the speech is on the stream
    done: bool,
    /// Whether SDL played all of it, once it's all on the stream
    drain: Drain,
    /// The question it answers, if it's an answer
    timeline: Option<Arc<Timeline>>,
    /// Play the incomplete-answer tone once this speech has drained.
    tone_after_drain: bool,
    sentences: SentenceQueue,
    /// Made in one piece (a tone, "say again"): it may play in the gap of an answer
    /// [waiting on its turn](Self::waiting_on_its_turn)
    complete: bool,
    /// Its pilot turn is still running: more of it may come
    writing: bool,
    /// Paused: whether [`Self::set_held`]`(true)` is in effect
    held: bool,
    /// Its stream was flushed since its last piece went on, so all of it plays out: a stream
    /// that resamples holds some of its input back until then
    flushed: bool,
    /// Since when it's been [waiting on its turn](Self::waiting_on_its_turn), with nothing
    /// submitted since: [`Engineer::fill_gap`] waits [`GAP_AFTER`]
    waiting_since: Option<Instant>,
    /// What it answers, if it's a scheduled answer: checked for staleness once it's at the front,
    /// about to start, and resolved once it leaves the line
    scheduled: Option<ScheduledAnswer>,
    /// Some of it went on a stream: from then on it's never dropped as stale
    started: bool,
    /// The proactive call it says, if it's one, and when it reached the scheduler: reported
    /// played once it starts, and dropped if it leaves the line before
    proactive: Option<(QueuedCall, Instant)>,
    /// The commentary's remark it says, if it's one, and when it reached the scheduler
    remark: Option<(QueuedCommentary, Instant)>,
}

/// How long the answer at the front waits on its turn, with nothing to play, before another
/// plays in its gap. The speaker may still be playing what SDL has taken from the stream (its
/// queued bytes count only what SDL hasn't), and a short pause sounds natural on the radio.
const GAP_AFTER: Duration = Duration::from_millis(300);

/// How long after a question is sent the app says a short acknowledgement, if the model hasn't
/// written anything yet (see [`acknowledgement`])
pub const ACKNOWLEDGE_AFTER: Duration = Duration::from_millis(2500);

/// How much earlier than that the acknowledgement is pushed to speech: about how long it takes
/// to synthesize, so the pilot hears it at about [`ACKNOWLEDGE_AFTER`]
const ACKNOWLEDGE_LEAD: Duration = Duration::from_millis(80);

/// How far behind where it was interrupted an answer resumes, in seconds.
const RESUME_BEHIND: f32 = 0.4;

/// How much later than that it may resume, in seconds, to start at a zero crossing: starting
/// halfway through a wave would click.
const RESUME_SNAP: f32 = 0.005;

/// Where to resume `speech`, a sentence, when it was interrupted at the sample `interrupted`: the
/// sentence's start if it began less than [`RESUME_BEHIND`] before that. A later start may still
/// fall in the silence before the sentence's voice, which then replays whole too.
fn resume_point(speech: &Speech, interrupted: usize) -> usize {
    let rate = speech.sample_rate as f32;
    let start = interrupted.saturating_sub((RESUME_BEHIND * rate).round() as usize);
    if start == 0 {
        return 0;
    }
    let snap = (RESUME_SNAP * rate).ceil() as usize;
    let crossing = speech.samples[start..]
        .windows(2)
        .take(snap)
        .position(|pair| (pair[0] < 0.0) != (pair[1] < 0.0));
    return start + crossing.map_or(0, |i| i + 1);
}

/// Input is always mono f32 at a fixed rate. SDL's queued bytes describe input
/// consumption, not the physical speaker position (which includes device buffering).
///
/// Each piece is a sentence, except the end of the transmission (the roger beep and the squelch
/// closing).
#[derive(Default)]
struct SentenceQueue {
    pieces: VecDeque<Speech>,
    submitted: usize,
    /// How many samples of the submitted pieces went on the stream
    samples: usize,
    /// Where the front piece resumes from: its samples before that aren't submitted
    resume: usize,
}

impl SentenceQueue {
    /// How many of the submitted samples were played, given what's `queued` on the stream.
    fn played(&self, queued: Option<i32>) -> Option<usize> {
        let queued = queued.and_then(|n| usize::try_from(n).ok())?;
        Some(
            self.samples
                .saturating_sub(queued.div_ceil(size_of::<f32>())),
        )
    }

    fn consumed(&mut self, queued: Option<i32>) {
        let Some(mut consumed) = self.played(queued) else {
            return; // Unknown position: replay conservatively from the oldest retained sentence.
        };
        while self.submitted > 0 {
            let len = self.pieces.front().unwrap().samples.len() - self.resume;
            if len > consumed {
                break;
            }
            consumed -= len;
            self.samples -= len;
            self.submitted -= 1;
            self.pieces.pop_front();
            self.resume = 0;
        }
    }

    /// The stream is about to be cleared, with `queued` left on it: everything unplayed will be
    /// submitted again, from where to resume.
    fn rewind(&mut self, queued: Option<i32>) {
        self.consumed(queued);
        self.resume = match (self.played(queued), self.pieces.front()) {
            // Nothing was played since the last resume: it's still where to resume from
            (Some(0), _) => self.resume,
            (Some(played), Some(front)) => resume_point(front, self.resume + played),
            _ => 0,
        };
        self.submitted = 0;
        self.samples = 0;
    }

    fn pending(&self) -> Option<&Speech> {
        self.pieces.get(self.submitted)
    }

    /// How many samples of the [pending](Self::pending) piece to skip.
    fn skip(&self) -> usize {
        match self.submitted {
            0 => self.resume,
            _ => 0,
        }
    }

    fn submitted(&mut self) {
        self.samples += self.pending().unwrap().samples.len() - self.skip();
        self.submitted += 1;
    }
}

impl Playback {
    /// `speech`, to play once it's at the front of the line. `complete`: it's made in one piece.
    pub fn new(speech: SpeechOutput, complete: bool) -> Self {
        Self {
            speech,
            stream: None,
            done: false,
            drain: Drain::new(Instant::now()),
            timeline: None,
            tone_after_drain: false,
            sentences: SentenceQueue::default(),
            complete,
            writing: false,
            held: false,
            flushed: false,
            waiting_since: None,
            scheduled: None,
            started: false,
            proactive: None,
            remark: None,
        }
    }

    /// The radio's low tone, as loud as the engineer: a request couldn't be answered.
    pub fn tone() -> Self {
        Self::new(SpeechOutput::ready(Speech::no_beep(1.0)), true)
    }

    /// Takes the next piece of speech, if it's ready, at `gain`: it's pending, to play. At the
    /// end (`Ready(None)`, or an error), it's [`done`](Self::done), and SDL plays what's left.
    fn pull(&mut self, gain: f32) -> Poll<Option<anyhow::Result<()>>> {
        match self.speech.try_next() {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(mut speech))) => {
                speech.amplify(gain);
                self.sentences.pieces.push_back(speech);
                Poll::Ready(Some(Ok(())))
            }
            Poll::Ready(end) => {
                self.done = true;
                if let Some(stream) = &self.stream
                    && let Err(e) = stream.flush()
                {
                    log::warn!("Error flushing the answer's audio: {e}");
                }
                Poll::Ready(end.map(|speech| speech.map(drop)))
            }
        }
    }

    /// It's caught up with what its pilot turn has written so far: what's on its stream plays out
    /// in full, once for each such stretch, so it can be seen to have played it all. Flushing
    /// after every piece instead could leave gaps between them.
    fn caught_up(&mut self) {
        if let Some(stream) = &self.stream
            && !std::mem::replace(&mut self.flushed, true)
            && let Err(e) = stream.flush()
        {
            log::warn!("Error flushing the answer's audio: {e}");
        }
    }

    /// Whether it's played all it has so far and waits on its pilot turn for more (e.g. "Copy,
    /// checking." said, the lookups still running): nothing is playing meanwhile, and its next
    /// piece isn't synthesized yet.
    fn waiting_on_its_turn(&self) -> bool {
        self.writing
            && self.sentences.pending().is_none()
            && self.speech.is_empty()
            && (self.stream.as_ref()).is_none_or(|stream| matches!(stream.queued_bytes(), Ok(0)))
    }

    /// Lets go of its stream: what it hasn't played goes out again, on whichever speaker is
    /// picked once it's next at the front. An answer [waiting on its
    /// turn](Self::waiting_on_its_turn) needs none, and holds none behind another.
    fn close_stream(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.sentences.rewind(stream.queued_bytes().ok());
        }
        self.flushed = false;
        self.waiting_since = None;
        self.drain = Drain::new(Instant::now());
    }

    /// Pauses it, ready to resume [`RESUME_BEHIND`] before where it stopped, or resumes it.
    /// Recorded even without a stream to pause, and nothing is done if it's already so.
    fn set_held(&mut self, held: bool) -> Result<(), sdl3::Error> {
        if std::mem::replace(&mut self.held, held) == held {
            return Ok(());
        }
        let Some(stream) = &self.stream else {
            return Ok(());
        };
        if held {
            stream.pause()?;
            self.sentences.rewind(stream.queued_bytes().ok());
            stream.clear()?;
        } else {
            stream.resume()?;
        }
        self.drain = Drain::new(Instant::now());
        Ok(())
    }
}

struct CarriedTranscript {
    sim: &'static str,
    model: ModelConfig,
    has_pit: bool,
    corner_names: bool,
    style: EngineerStyle,
    user: Option<String>,
    transcript: SpokenTranscript,
}

struct Session {
    /// The database the tool reads
    db: PathBuf,
    /// The model settings it was started with: changing them starts over
    model: ModelConfig,
    /// The simulator the system prompt was assembled for: changing it starts over
    sim: &'static str,
    /// Whether the `pit` tool (and its prompt instructions) was enabled: changing it starts over
    has_pit: bool,
    /// Whether corners are called by their names: Bono Cloud's Hard prompt says how, so changing
    /// it starts over on Bono Cloud
    corner_names: bool,
    /// How the engineer sounds: Easy/Hard prompts say how, so changing it starts over too
    style: EngineerStyle,
    /// The account's user id, when the conversation is the account's (Bono Cloud's): it ends
    /// once that account signs out
    user: Option<String>,
    state: Arc<Mutex<SessionState>>,
    /// [`SessionState::starts`], read without waiting for the conversation
    starts: Arc<AtomicU32>,
    /// What was said on the radio, pushed to without waiting for the conversation
    transcript: Arc<std::sync::Mutex<SpokenTranscript>>,
}

/// `mutex`, locked: one a panic poisoned is taken as it is.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the signed-in account may proactively open a Bono Cloud lease before the first call.
struct CloudAccess {
    user: String,
    asked: Instant,
    check: Option<Task<anyhow::Result<CommentaryAccess>>>,
    access: Option<CommentaryAccess>,
}

struct ProactiveLease {
    /// The recording this proactive warm follows
    db: PathBuf,
    /// The account's user id this proactive warm belongs to
    user: String,
    /// Holds the `keep_warm` task on the shared [`Lease`]
    held: HeldLease,
    /// The weekend last seen in progress, to clear the lease when a new weekend empties the DB
    weekend: Option<i64>,
    /// The `(weekend, game.key)` last warmed, so the same session isn't re-warmed every frame
    last_game: Option<(Option<i64>, String)>,
}

struct SessionState {
    answers: Box<dyn Answers>,
    /// What tool calls run on: Bono Cloud registers `engineer`, full `schedule`, optional `pit`,
    /// and optional `score_custom_plan`; BYOK registers simple `schedule` and optional `pit`
    tools: Tools,
    /// Bono Cloud's shared session lease. `None` for BYOK or tests
    lease: Option<Lease>,
    /// What was said on the radio, sent with each turn: locked only to read or push, never
    /// across a wait
    transcript: Arc<std::sync::Mutex<SpokenTranscript>>,
    pool: Pool,
    /// The simulator writing the database, e.g. `lmu`
    sim: &'static str,
    tool: EngineerTool,
    /// Stages the turn's changes to the requests, for the engineer to apply once it finishes
    schedule_tool: ScheduleTool,
    /// Reads and changes the game's pit menu, in games the engineer can change it in
    pit_tool: Option<PitTool>,
    /// The weekend the conversation is about, for `auto_session`: the recording's oldest epoch,
    /// which only a clear (a new weekend) replaces
    weekend: Option<i64>,
    /// How many times `auto_session` started the conversation over: what it said before
    /// doesn't count
    starts: Arc<AtomicU32>,
}

impl Engineer {
    pub fn new(client: reqwest::Client, account: Option<Account>) -> Self {
        Self {
            strategy: StrategyRunner::new(),
            commentary: CommentarySession::new(client.clone()),
            quiet: QuietState::default(),
            pilot_asked: false,
            pit_lock: pit::PitLock::default(),
            scheduler: SpeechScheduler::new(),
            synthesizing: Vec::new(),
            next_parked: 0,
            epoch_crossed: false,
            last_car_trouble: (false, false, false),
            car_trouble_since_s: None,
            pilot_asked_s: None,
            played_before_session: VecDeque::new(),
            carried_transcript: None,
            cloud_lease: None,
            proactive_lease: None,
            cloud_access: None,
            client,
            account,
            chat: Vec::new(),
            last_lang: None,
            languages: LanguageDetector::new(),
            tool: None,
            session: None,
            new_session: false,
            turn: None,
            aborted: Vec::new(),
            incoming: Vec::new(),
            line: VecDeque::new(),
            spotter_held: false,
            talking: false,
            beeping: false,
            hearing: None,
            misheard: 0,
            schedule: Schedule::new(),
            progress: None,
            registered: Vec::new(),
            unheard: Vec::new(),
            scheduled: None,
            scheduled_failing: false,
            announced_model: None,
            learning: None,
            #[cfg(test)]
            clock: None,
            #[cfg(test)]
            acknowledge_after: Some(ACKNOWLEDGE_AFTER.saturating_sub(ACKNOWLEDGE_LEAD)),
            #[cfg(test)]
            synthesis: None,
            #[cfg(test)]
            answers_factory: None,
            #[cfg(test)]
            outcomes: Vec::new(),
            #[cfg(test)]
            remark_outcomes: Vec::new(),
            #[cfg(test)]
            track: None,
            #[cfg(test)]
            strategy_top_move_override: None,
        }
    }

    /// Has the weather model learn from LMU's finished sessions, keeping its history and numbers
    /// in `dir`. Starts the learning job's thread, which waits for sessions.
    pub fn with_weather_dir(mut self, dir: PathBuf) -> Self {
        self.learning = Some(Learning::start(dir));
        self
    }

    /// How long after a question is sent the app pushes its acknowledgement to speech:
    /// [`ACKNOWLEDGE_AFTER`] minus [`ACKNOWLEDGE_LEAD`], unless a test overrides or disables it.
    fn acknowledge_delay(&self) -> Option<Duration> {
        #[cfg(test)]
        return self.acknowledge_after;
        #[cfg(not(test))]
        Some(ACKNOWLEDGE_AFTER.saturating_sub(ACKNOWLEDGE_LEAD))
    }

    /// The wall clock the schedule goes by.
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = self.clock {
            return clock;
        }
        Instant::now()
    }

    /// Notes `text` for the model's next message, about the conversation as it is now.
    fn note(&mut self, text: String) {
        let conversation = self.session.as_ref().map(Conversation::of);
        self.unheard.push(Note { text, conversation });
    }

    /// A proactive call or commentary remark the pilot heard on the radio (only one actually
    /// played, never one that expired unplayed): next turns are told it as said. Never waits for
    /// a turn running.
    pub fn record_proactive_call_played(&mut self, text: String) {
        if let Some(session) = &self.session {
            lock(&session.transcript).push_proactive_call(text);
            return;
        }
        self.played_before_session.push_back(text);
        while self.played_before_session.len() > ANSWER_EXCHANGES {
            self.played_before_session.pop_front();
        }
    }

    /// The pilot's requests for later.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn schedule(&self) -> &Schedule {
        &self.schedule
    }

    /// Everything said so far, oldest first.
    #[inline]
    pub fn chat(&self) -> &[ChatEntry] {
        &self.chat
    }

    /// Whether a question is being answered.
    #[inline]
    pub fn is_thinking(&self) -> bool {
        self.turn.is_some()
    }

    /// Whether the engineer has an active turn, pending synthesis/playback, parked speech, or beep
    /// that needs low-latency main-loop polling even when the window is minimized or idle.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.turn.is_some()
            || self.scheduled.is_some()
            || self.hearing.is_some()
            || !self.synthesizing.is_empty()
            || self.scheduler.has_pending()
            || !self.incoming.is_empty()
            || !self.line.is_empty()
            || self.beeping
    }

    /// Whether an answer is being spoken, or is about to be: anything in the line, or waiting
    /// to join it. A scheduled answer or a commentary remark counts only once it's started: one
    /// waiting, which may yet be dropped as out of date, doesn't hold up the spotter's calls.
    #[inline]
    pub fn is_speaking(&self) -> bool {
        (self.incoming.iter().chain(&self.line)).any(|playback| {
            (playback.scheduled.is_none() && playback.remark.is_none()) || playback.started
        })
    }

    /// Adds `playback` to the line: how any answer joins it, a pilot turn's or one made
    /// elsewhere (e.g. scheduled). It waits in `incoming` until its first piece of speech is
    /// ready, then joins the back of the line (see [`Self::admit`]).
    pub fn queue(&mut self, playback: Playback) {
        self.incoming.push(playback);
    }

    /// Speaks a scheduled turn's `answer`, written in `lang` (the pilot's reply language when the
    /// turn started, which it was told to answer in): synthesized in one piece, it waits in the
    /// scheduler for the radio and a straight, then joins the line. Not streamed: the synthesizer
    /// streams one answer at a time per language, so it would wait behind a pilot answer still
    /// being written. Without any voice, its requests are resolved at once: the chat has it, and
    /// that's all.
    fn speak_scheduled(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        answer: ScheduledAnswer,
        lang: ArrayStr<2>,
        incomplete: bool,
    ) {
        let Some(lang) = self.voice(config, lang) else {
            self.schedule.resolved(&answer.fired);
            self.sync_conditions();
            return;
        };
        let speech = self.synthesize_once(rt, config, synth, lang, answer.text.clone());
        let id = self.next_parked;
        self.next_parked += 1;
        self.scheduler.enqueue_scheduled(id, (answer, incomplete));
        self.synthesizing.push((Parked::Answer(id), speech));
    }

    /// `text` in `lang`, synthesized in one piece on the synthesizer's worker (nothing here waits
    /// for it), or by the test standing in for it
    fn synthesize_once(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        lang: ArrayStr<2>,
        text: String,
    ) -> SpeechOutput {
        #[cfg(test)]
        if let Some(synthesis) = &mut self.synthesis {
            let (send, speech) = SpeechOutput::channel();
            synthesis.push(Synthesis {
                lang,
                text,
                speech: Some(send),
            });
            return speech;
        }
        let effects = config.get().synth_effects();
        synth.synthesize_output(rt, lang, text, effects)
    }

    /// Adds a scheduled answer, its `speech` made in one piece, to the line. `incomplete`: it was
    /// cut off, and the incomplete tone follows it, as for a pilot answer.
    fn queue_scheduled(&mut self, speech: SpeechOutput, answer: ScheduledAnswer, incomplete: bool) {
        let mut playback = Playback::new(speech, true);
        playback.tone_after_drain = incomplete;
        playback.scheduled = Some(answer);
        self.queue(playback);
    }

    /// `playback` left the line (or never joined it), played or not: a scheduled answer's
    /// requests are resolved. Every way out goes through here.
    ///
    /// Once some of a scheduled answer was played (an unstarted one may be dropped, never a
    /// started one), next turns are told it as the engineer's own call, if its conversation is
    /// still the one that gave it.
    fn left(&mut self, playback: Playback) {
        if let Some(answer) = playback.scheduled {
            if playback.started
                && let Some(session) = &self.session
                && (answer.conversation.as_ref()).is_some_and(|c| c.is(session))
            {
                lock(&session.transcript).push_proactive_call(answer.text.clone());
            }
            self.answer_left(&answer);
        }
        // Never heard: nothing of it played
        if let Some((call, _)) = playback.proactive
            && !playback.started
        {
            self.report(CallOutcome {
                id: call.id,
                status: CallStatus::Dropped,
            });
        }
        if let Some((remark, _)) = playback.remark
            && !playback.started
        {
            self.remark_outcome(remark.id, CommentaryOutcome::Dropped);
        }
    }

    /// A scheduled `answer` was said or dropped: its requests are resolved
    fn answer_left(&mut self, answer: &ScheduledAnswer) {
        self.schedule.resolved(&answer.fired);
        self.sync_conditions();
    }

    /// The answer at the front of the line [leaves](Self::left) it.
    fn drop_front(&mut self) {
        if let Some(playback) = self.line.pop_front() {
            self.left(playback);
        }
    }

    /// The answer at the front of the line [leaves](Self::left) it partway, as the speaker can't
    /// play it: the rest of what its pilot turn writes isn't heard either. The tone that was to
    /// follow it still does.
    fn cut_front(&mut self) {
        let Some(playback) = self.line.front() else {
            return;
        };
        // No tone for a scheduled answer: the pilot didn't ask
        let tone = playback.tone_after_drain && playback.scheduled.is_none();
        if playback.writing
            && let Some(turn) = &mut self.turn
        {
            turn.cut = true;
        }
        self.drop_front();
        if tone {
            self.line.push_front(Playback::tone());
        }
    }

    /// Every answer [leaves](Self::left) the line, and those waiting to join it.
    fn clear_line(&mut self) {
        let dropped: Vec<_> = (self.incoming.drain(..))
            .chain(self.line.drain(..))
            .collect();
        for playback in dropped {
            self.left(playback);
        }
    }

    /// The answers `which` picks [leave](Self::left) the line, and those waiting to join it;
    /// the others keep their places.
    fn drop_answers(&mut self, which: impl Fn(&Playback) -> bool) {
        let (dropped, kept): (Vec<_>, Vec<_>) = self.incoming.drain(..).partition(&which);
        self.incoming = kept;
        let (in_line, line): (VecDeque<_>, VecDeque<_>) = self.line.drain(..).partition(&which);
        self.line = line;
        for playback in dropped.into_iter().chain(in_line) {
            self.left(playback);
        }
    }

    /// The scheduled answers that haven't started leave the line, and those waiting to join it:
    /// their requests are being cleared. One that has started plays out.
    fn drop_waiting_answers(&mut self) {
        self.drop_answers(|playback| playback.scheduled.is_some() && !playback.started);
        for (answer, _) in self.scheduler.drop_scheduled_where(|_| true) {
            self.answer_left(&answer);
        }
        (self.synthesizing).retain(|(parked, _)| !matches!(parked, Parked::Answer(_)));
    }

    /// Drops the scheduled answer at the front of the line if it's out of date, before it starts
    /// (once started, it's never dropped as stale), and those after it that are too. Each
    /// dropped is resolved, and the model told the pilot didn't hear it, if its conversation is
    /// still the one it gave the answer in. The schedule steps through the newest progress first:
    /// staleness counts the epoch boundaries it's seen.
    fn drop_stale_front(&mut self) {
        loop {
            let unstarted = (self.line.front())
                .is_some_and(|playback| playback.scheduled.is_some() && !playback.started);
            if !unstarted {
                return;
            }
            // Nothing here waits for the data thread (see `follow_progress`); a new weekend may
            // drop the answer
            self.follow_progress();
            let Some(playback) = self.line.front() else {
                return;
            };
            let Some(answer) = &playback.scheduled else {
                return;
            };
            // Without progress, nothing moves on: it isn't out of date
            let stale = (self.progress.as_ref())
                .is_some_and(|progress| self.schedule.is_stale(&answer.fired, progress));
            if !stale {
                return;
            }
            let mut playback = self.line.pop_front().expect("just looked");
            let answer = playback.scheduled.take().expect("just looked");
            self.unsaid(answer);
            self.left(playback);
        }
    }

    /// A scheduled `answer` out of date is dropped before it started: resolved, and the model
    /// told the pilot didn't hear it, if its conversation is still the one it gave the answer in
    fn unsaid(&mut self, answer: ScheduledAnswer) {
        let why = match self.schedule.is_gone(&answer.fired) {
            true => Unsaid::Gone,
            false => Unsaid::Stale,
        };
        // Told by its conversation's next turn (see `Note::conversation`); not even noted once
        // that's over
        let current = (answer.conversation.as_ref())
            .zip(self.session.as_ref())
            .is_some_and(|(conversation, session)| conversation.is(session));
        if current {
            self.unheard.push(Note {
                text: unheard_note(&answer.text, why),
                conversation: answer.conversation.clone(),
            });
        }
        if let Some(entry) = answer.entry.and_then(|entry| self.chat.get_mut(entry)) {
            let not_said = match why {
                Unsaid::Stale => t!("engineer.detail_not_said_stale"),
                Unsaid::Gone => t!("engineer.detail_not_said_gone"),
            };
            entry.detail = Some(match &entry.detail {
                Some(detail) => format!("{detail} | {not_said}"),
                None => not_said.to_owned(),
            });
        }
        log::info!("Dropped a scheduled answer ({why:?}): {}", answer.text);
        self.answer_left(&answer);
    }

    /// The configured input language, or the language the pilot last asked in.
    #[inline]
    pub fn language(&self, config: &Config) -> ArrayStr<2> {
        config
            .get()
            .heard_language()
            .unwrap_or_else(|| self.last_lang(config))
    }

    /// The installed voice language the engineer will currently speak in, if any.
    #[inline]
    pub fn active_voice(&self, config: &Config) -> Option<ArrayStr<2>> {
        let lang = config
            .get()
            .engineer_reply_language()
            .unwrap_or_else(|| self.language(config));
        self.voice(config, lang)
    }

    /// The language the pilot last asked in. Until they have: the app's, if it has a voice, or else
    /// any voice's.
    fn last_lang(&self, config: &Config) -> ArrayStr<2> {
        let app = || ArrayStr::from_str(config.get().locale().split('-').next()?);
        (self.last_lang.or_else(app))
            .and_then(|lang| self.voice(config, lang))
            .unwrap_or(arrstr!("en"))
    }

    /// The language `question` is in, when it isn't known from how it was asked: `None` if nothing
    /// tells languages apart, so the model goes by the question.
    fn question_language(&self, config: &Config, question: &str) -> Option<ArrayStr<2>> {
        match self.languages.detect(question) {
            Some(lang) => Some(lang),
            // Too short or ambiguous for any language in particular ("Positions."): the one the
            // pilot was speaking
            None => (self.languages.is_ready()).then(|| self.last_lang(config)),
        }
    }

    /// Pauses the answer at the front of the line (and holds one about to start) while the
    /// spotter speaks; releasing it resumes `RESUME_BEHIND` before where it stopped, or from the
    /// sentence's start if that sentence began since then.
    pub fn hold(&mut self, held: bool) {
        // Back from the spotter: a proactive call or commentary remark it cut into carries on
        // only if it still holds
        if self.spotter_held && !held {
            self.drop_stale_proactive_front();
            self.drop_stale_commentary_front();
        }
        self.spotter_held = held;
        self.hold_front();
    }

    /// Notifies `StrategyController` when an unstarted waiting box call was dropped because the
    /// strategy briefly flipped back to staying out (shared by `release_parked` and
    /// `drop_stale_proactive_front` so spotter-release drops recover identically).
    fn notify_box_call_flipped_back(
        &mut self,
        active_box_before: Option<(u32, u32)>,
        top: Option<&str>,
        epoch_crossed: bool,
        race_over: bool,
    ) {
        let top_stays_out =
            top.is_some_and(|t| t == "stay out" || t.starts_with("stay out save:"));
        if top_stays_out
            && !epoch_crossed
            && !race_over
            && let Some((lap, pit_stops)) = active_box_before
            && self.strategy.last_urgent_box == UrgentBoxState::Dropped
        {
            let already_played = self.strategy.played_box_in_stint(pit_stops);
            self.strategy
                .controller
                .on_box_call_flipped_back(lap, pit_stops, already_played);
        }
    }

    /// Drops the proactive call at the front of the line if it's no longer worth saying (see
    /// [`is_proactive_stale`]), the rest of it unsaid
    fn drop_stale_proactive_front(&mut self) {
        let Some((call, enqueued)) = self.line.front().and_then(|p| p.proactive.as_ref()) else {
            return;
        };
        let track = self.track_now();
        let top = (call.strategy_move_id.is_some())
            .then(|| self.strategy_top_move())
            .flatten();
        let now = self.now();
        if is_proactive_stale(call, *enqueued, track.as_ref(), top.as_deref(), now, false, false) {
            let active_box_before = (self.strategy.last_urgent_box == UrgentBoxState::Active)
                .then(|| self.strategy.controller.urgent_box_lap())
                .flatten();
            let race_over = (self.progress.as_ref())
                .and_then(|progress| progress.race.as_ref())
                .is_some_and(|race| {
                    race.phase.as_deref() == Some("over") || race.finished_or_retired
                });
            log::info!("Dropped proactive call {} as stale after the spotter", call.id);
            self.drop_front();
            self.notify_box_call_flipped_back(
                active_box_before,
                top.as_deref(),
                self.epoch_crossed,
                race_over,
            );
        }
    }

    /// What [`is_commentary_stale`] checks a commentary remark against
    fn commentary_check<'a>(
        &self,
        track: Option<&'a TrackNow>,
        now_wall: Instant,
        epoch_crossed: bool,
    ) -> CommentaryCheck<'a> {
        let pulse = self.progress.as_ref().and_then(|progress| progress.pulse.as_ref());
        CommentaryCheck {
            now_wall,
            track,
            epoch_crossed,
            car_trouble_since_s: self.car_trouble_since_s,
            last_impact_s: pulse.and_then(|pulse| Some(pulse.session_time_s - pulse.last_impact_ago_s?)),
            player_finished: pulse.is_some_and(|pulse| pulse.player_finished),
            class_position: pulse.and_then(|pulse| pulse.class_position),
        }
    }

    /// Drops the commentary remark at the front of the line if it's no longer worth saying (see
    /// [`is_commentary_stale`]), the rest of it unsaid
    fn drop_stale_commentary_front(&mut self) {
        let Some((remark, enqueued)) = self.line.front().and_then(|p| p.remark.as_ref()) else {
            return;
        };
        let track = self.track_now();
        let check = self.commentary_check(track.as_ref(), self.now(), self.epoch_crossed);
        if is_commentary_stale(remark, *enqueued, &check) {
            log::info!(
                "Dropped commentary remark {} as stale after the spotter",
                remark.id
            );
            self.drop_front();
        }
    }

    /// Pauses the answer at the front of the line (and holds one about to start) while the
    /// pilot talks, as [`Self::hold`] does for the spotter, so it doesn't play over them. It stays
    /// paused until nothing else holds it.
    ///
    /// Once they stop, scheduled turns are held back until what was said is [heard](Self::hear), so
    /// one doesn't start just to be dropped by the question.
    pub fn talk(&mut self, talking: bool) {
        if self.talking && !talking {
            self.hearing = Some(self.now());
        }
        self.talking = talking;
        self.hold_front();
    }

    /// What the pilot said was thrown away before being heard (the microphone was unplugged or left
    /// open, or the talk button changed): nothing is on its way, so scheduled turns don't wait.
    pub fn recording_discarded(&mut self) {
        self.hearing = None;
    }

    /// Holds the answer at the front of the line while the talk button's beep plays, as
    /// [`Self::hold`] does for the spotter. Only the spotter's urgent calls play over it.
    pub fn beep(&mut self, beeping: bool) {
        self.beeping = beeping;
        self.hold_front();
    }

    /// Whether the talk button's beep is playing.
    pub fn is_beeping(&self) -> bool {
        self.beeping
    }

    /// Whether the front of the line waits: the spotter is speaking, the pilot is talking or the
    /// talk button's beep is playing.
    fn held(&self) -> bool {
        self.spotter_held || self.talking || self.beeping
    }

    /// Holds the front of the line as [`Self::held`] says, whichever answer is there. Nothing
    /// is done when it's already so (see [`Playback::set_held`]). A commentary remark gives way
    /// when the pilot talks (or the talk button beeps), dropping the rest; the spotter pauses it,
    /// and it resumes after if it still holds.
    fn hold_front(&mut self) {
        let held = self.held();
        if (self.talking || self.beeping)
            && self.line.front().is_some_and(|playback| playback.remark.is_some())
        {
            self.drop_front();
        }
        let Some(playback) = self.line.front_mut() else {
            return;
        };
        if let Err(e) = playback.set_held(held) {
            log::warn!("Error holding the answer: {e}");
            self.cut_front();
        }
    }

    pub fn microphone_removed(&mut self) {
        self.notice(t!("engineer.microphone_removed"));
    }

    /// The speaker `which` is gone (unplugged): the answer being spoken on it stops. Only the
    /// front of the line holds a stream (see [`Self::fill_gap`]), and one only waiting on its
    /// turn there keeps its place: the rest of it plays on whichever speaker is picked, as the
    /// others do. `picked`: whether it's the speaker picked, which the pilot is told about
    /// either way.
    pub fn speaker_removed(&mut self, which: u32, picked: bool) {
        let on_it = (self.line.front())
            .and_then(|playback| playback.stream.as_ref())
            .is_some_and(|stream| plays_on(stream, which));
        if on_it {
            if self.line[0].waiting_on_its_turn() {
                self.line[0].close_stream();
            } else {
                self.cut_front();
            }
        }
        if on_it || picked {
            self.notice(t!("engineer.speaker_removed"));
        }
    }

    /// Starts a new conversation with the next question: the engineer forgets what was said,
    /// and what it was asked to do later. (A full context window starts one too, keeping the
    /// requests.)
    pub fn new_session(&mut self) {
        self.stop();
        self.new_session = true;
        self.played_before_session.clear();
        self.carried_transcript = None;
        self.clear_requests();
        // About the conversation that's over
        self.unheard.clear();
        self.notice(t!("engineer.new_session"));
    }

    /// Drops every request, telling the pilot if there were any, with the scheduled turn
    /// answering some and the answers waiting to be spoken.
    fn clear_requests(&mut self) {
        if self.schedule.len() > 0 {
            self.notice(t!("engineer.requests_cleared"));
        }
        self.drop_scheduled();
        self.drop_waiting_answers();
        self.schedule.clear();
        self.sync_conditions();
    }

    /// Drops the scheduled turn running, if any, unnoticed: the pilot never asked for it. Its
    /// requests stay due, for the next one; what it was to be told is told next.
    fn drop_scheduled(&mut self) {
        if let Some(mut scheduled) = self.scheduled.take() {
            self.unheard.splice(0..0, scheduled.told.untold());
            self.schedule.batch_dropped();
            self.abort(scheduled.task);
        }
    }

    /// Aborts a turn's `task`, waited for until the conversation it holds is dropped (see
    /// [`Self::drop_session`]). Those whose futures are gone already are let go.
    fn abort<T: Send + 'static>(&mut self, task: Task<T>) {
        task.abort();
        self.aborted.retain(|task| !task.is_finished());
        self.aborted.push(Box::new(task));
    }

    /// Registers the schedule's conditions with the followed tool, if they changed: a swap of
    /// the list, not a wait for its data thread.
    fn sync_conditions(&mut self) {
        let conditions = self.schedule.conditions();
        if conditions == self.registered {
            return;
        }
        if let Some(tool) = &self.tool {
            tool.set_conditions(conditions.clone());
        }
        self.registered = conditions;
    }

    /// Steps the schedule through the followed tool's newest progress, once per snapshot. Only
    /// copies a new snapshot: nothing here waits for the data thread.
    fn follow_progress(&mut self) {
        let Some(tool) = &self.tool else {
            return;
        };
        // None while catching up with the recording, or after a failed tick: the last snapshot is
        // kept
        let Some(seq) = tool.progress_seq() else {
            return;
        };
        if (self.progress.as_ref()).is_some_and(|last| last.seq == seq) {
            return;
        }
        // Read only once it's new: reading it is what tells the tool its epochs were seen
        let Some(progress) = tool.progress() else {
            return;
        };
        let advance = self.schedule.advance(&progress, self.now());
        // A session's proactive call isn't said in another
        if !progress.new_epochs.is_empty() {
            self.epoch_crossed = true;
            self.strategy.played_box_lap = None;
            self.played_before_session.clear();
            (self.quiet, self.pilot_asked) = (QuietState::default(), false);
        }
        self.progress = Some(progress);
        if advance.skipped_stale > 0 {
            log::debug!(
                "Skipped {} scheduled requests that went out of date before they were answered",
                advance.skipped_stale
            );
        }
        if advance.cleared {
            // A new weekend: what was being answered or said is about the last one. A scheduled
            // turn that already finished was kept by the conversation: it's taken in as usual
            // (its answer is about cleared requests, so it isn't said)
            if !self.scheduled.as_ref().is_some_and(|s| s.task.is_finished()) {
                self.drop_scheduled();
            }
            self.drop_waiting_answers();
            self.notice(t!("engineer.requests_cleared"));
        }
        for (id, instruction) in advance.dropped {
            self.notice(t!(
                "engineer.condition_dropped",
                id = id,
                instruction = instruction
            ));
        }
        self.sync_conditions();
    }

    /// Builds an optional Motivation client for strategy speech rendering. Returns `None` when
    /// signed out on Bono Cloud (so strategy calls fall back immediately to localized `intl.json`
    /// phrases without creating a lease or blocking).
    fn strategy_motivation_client(
        &mut self,
        rt: &Handle,
        config: &Config,
    ) -> Option<Arc<dyn CommentaryClient>> {
        let model = config.get().model.clone();
        match model.provider() {
            ModelProvider::BonoCloud => {
                let account = self
                    .account
                    .as_ref()
                    .filter(|acc| matches!(acc.status(), Status::SignedIn(_)))?
                    .clone();
                let lease = self.cloud_lease(rt)?;
                Some(Arc::new(BonoCloudCommentaryClient {
                    account,
                    client: self.client.clone(),
                    lease,
                }))
            }
            _ => {
                if let Some((cached_model, cached_client)) = &self.strategy.cached_byok_client
                    && *cached_model == model
                {
                    return Some(cached_client.clone());
                }
                let built: Arc<dyn CommentaryClient> = Arc::new(ByokCommentaryClient::new(
                    model.clone(),
                    self.client.clone(),
                ));
                self.strategy.cached_byok_client = Some((model, built.clone()));
                Some(built)
            }
        }
    }

    /// Spoken radio transcript snapshot shared by background strategy Motivation calls and
    /// commentary remarks.
    fn background_transcript(
        &self,
        auto_session: bool,
        sim_id: Option<&'static str>,
    ) -> Vec<TranscriptEntry> {
        match &self.session {
            Some(session) => lock(&session.transcript).for_commentary(),
            None => {
                let mut transcript = (!auto_session)
                    .then(|| self.carried_transcript.as_ref())
                    .flatten()
                    .filter(|c| sim_id == Some(c.sim))
                    .map_or_else(
                        || SpokenTranscript::new(ANSWER_EXCHANGES),
                        |c| c.transcript.clone(),
                    );
                for text in &self.played_before_session {
                    transcript.push_proactive_call(text.clone());
                }
                transcript.for_commentary()
            }
        }
    }

    /// Runs the deterministic strategy controller on each new LMU race progress snapshot.
    /// Everything on the UI thread is pure CPU (< 0.1 ms); pit preparation (`autopit`) and
    /// optional Motivation phrasing run asynchronously on `rt`.
    fn follow_race(
        &mut self,
        rt: &Handle,
        sim: Option<&Sim>,
        config: &Config,
        synth: &mut Synthesizer,
    ) {
        let strategy_calls_on = *config.get().strategy_calls();
        let finished_or_retired = self
            .progress
            .as_ref()
            .and_then(|progress| progress.race.as_ref())
            .is_some_and(|race| race.finished_or_retired);
        for call in self.strategy.drain_ready() {
            if strategy_calls_on && !finished_or_retired {
                self.enqueue_strategy_call(rt, config, synth, call);
            } else {
                self.report(CallOutcome {
                    id: call.id,
                    status: CallStatus::Dropped,
                });
            }
        }

        self.strategy.drain_pending_cancels(rt);
        let Some(tool) = self
            .tool
            .as_ref()
            .filter(|tool| tool.has_strategy_engine())
            .cloned()
        else {
            return;
        };
        let Some(progress) = self.progress.as_ref() else {
            return;
        };
        if self.strategy.last_seq == Some(progress.seq) {
            return;
        }
        self.strategy.last_seq = Some(progress.seq);
        let Some(mut race) = progress.race.clone() else {
            return;
        };
        self.strategy
            .update_live_pit(race.lap, race.pit_stops, race.in_pit_lane);

        let track = self.track_now();
        let past_pit_entry = track.as_ref().is_some_and(TrackNow::past_pit_entry);
        // Conservative high-speed (70 m/s ~= 252 km/h) estimate of time left until pit entry so
        // urgent calls approaching pit entry switch immediately to local 25-language fallbacks.
        let time_to_pit_entry_s = track.as_ref().and_then(|t| {
            if t.past_pit_entry() {
                Some(0.0)
            } else {
                t.pit_entry_m
                    .map(|entry| (entry - t.lap_distance_m).max(0.0) / 70.0)
            }
        });
        let weather = tool.weather();
        let (wetness_step, rain_level) = weather
            .as_ref()
            .map_or((0, 0), |w| (w.state.step, w.state.level));
        // Neither may be from before a restart, which the strategy worker may not have seen yet.
        let strategy_snap = tool
            .strategy()
            .filter(|s| s.at_s <= race.session_time_s + 1.0);
        let fuel_plan = tool
            .fuel_plan()
            .filter(|p| p.matches_live(race.pit_stops, race.lap, race.session_time_s));
        let cal_snap = tool.calibration();
        let (orders, worker_stint, worker_stint_start_lap) = tool.orders_with_stint_start();
        if worker_stint == race.pit_stops.saturating_add(1) {
            race.stint_start_lap = worker_stint_start_lap.max(1);
        }
        let uses_energy = fuel_plan
            .as_ref()
            .map(|p| p.uses_energy)
            .or_else(|| progress.fuel_profile.as_ref().map(|p| p.uses_energy))
            .or_else(|| cal_snap.as_ref().map(|c| c.uses_energy))
            .unwrap_or(false);
        let base_push_burn = fuel_plan
            .as_ref()
            .map(|p| p.push_burn)
            .or_else(|| cal_snap.as_ref().map(|c| c.use_per_lap.mean))
            .filter(|b| b.is_finite() && *b > 0.0)
            .or_else(|| progress.fuel_profile.as_ref().map(|p| p.lap_burn));
        let last_completed_lap = progress
            .last_lap
            .and_then(|ll| u32::try_from(ll.lap).ok());
        let last_lap_feedback = last_lap_feedback_from_progress(progress, uses_energy);
        let fuel_left = if uses_energy {
            race.energy_left_pct
        } else {
            race.fuel_left_l
        };
        let laps_to_flag = fuel_plan
            .as_ref()
            .map(|p| p.live_nominal_laps_remaining(race.lap, race.lap_fraction.unwrap_or(0.0)))
            .or(race.laps_needed);
        let push_margin_laps_to_target =
            crate::engineer::strategy::fuel_tracker::compute_push_margin_laps_to_target(
                fuel_left,
                base_push_burn,
                race.lap,
                race.lap_fraction,
                laps_to_flag,
                &orders,
                strategy_snap.as_ref(),
            );
        let live_margin_laps = fuel_plan.as_ref().zip(fuel_left).map(|(plan, level)| {
            plan.live_margin_laps(level, race.lap, race.lap_fraction.unwrap_or(0.0))
        });
        let close_rival_ahead = progress
            .pulse
            .as_ref()
            .and_then(|pulse| pulse.rival_ahead.as_ref())
            .and_then(|rival| Some((rival.name.clone(), rival.gap_s?)));
        let close_rival_behind = progress
            .pulse
            .as_ref()
            .and_then(|pulse| pulse.rival_behind.as_ref())
            .and_then(|rival| Some((rival.name.clone(), rival.gap_s?)));
        let rival_behind_s = close_rival_behind.as_ref().map(|(_, gap)| *gap);
        self.strategy.race_over =
            race.phase.as_deref() == Some("over") || race.finished_or_retired;
        let pit_service = sim.and_then(|s| s.pit());
        let (
            auto_prepare,
            strategy_calls,
            auto_fuel_saving,
            style,
            corner_names,
            auto_session,
            lang_code,
        ) = {
            let config_now = config.get();
            let strategy_calls = *config_now.strategy_calls();
            let auto_prepare =
                strategy_calls && *config_now.auto_prepare_pit_stops() && pit_service.is_some();
            let lang = config_now
                .engineer_reply_language()
                .unwrap_or_else(|| self.language(config));
            let lang = self.voice(config, lang).unwrap_or(lang);
            (
                auto_prepare,
                strategy_calls,
                *config_now.auto_fuel_saving(),
                *config_now.engineer_style(),
                *config_now.corner_names(),
                *config_now.auto_session(),
                lang.to_string(),
            )
        };

        let speech_pending = self.strategy.has_speech_task()
            || self.scheduler.has_proactive()
            || self
                .incoming
                .iter()
                .chain(&self.line)
                .any(playback_blocks_fuel_tracker);

        let tick = ControllerTick {
            epoch: progress.epoch.unwrap_or(0),
            race: race.clone(),
            wetness_step,
            rain_level,
            strategy: strategy_snap,
            auto_prepare,
            strategy_calls,
            auto_fuel_saving,
            orders,
            fuel_profile: progress.fuel_profile.clone(),
            fuel_capabilities: progress.fuel_capabilities.clone(),
            short_shift: progress.short_shift.clone(),
            base_push_burn,
            uses_energy,
            push_margin_laps_to_target,
            live_margin_laps,
            live_fuel_left: fuel_left,
            laps_to_flag,
            close_rival_ahead,
            close_rival_behind,
            last_lap_feedback,
            last_completed_lap,
            rival_behind_s,
            time_to_pit_entry_s,
            past_pit_entry,
            speech_pending,
            lang: lang_code,
        };
        let events = self.strategy.controller.tick(&tick);
        if events.is_empty() {
            return;
        }

        let sim_id = tool.sim().or_else(|| sim.map(Sim::id));
        let game = sim_id.and_then(|s| progress.game_session(s));
        let client = self.strategy_motivation_client(rt, config);
        let pit_tool = pit_service.map(|pit| PitTool::with_lock(pit, self.pit_lock.clone()));
        let seen = self.strategy.seen.clone();
        let damage = Damage::of_race(&race);
        let racing = matches!(
            race.phase.as_deref(),
            None | Some("green" | "full_course_yellow")
        );
        let new_tyres_left = cal_snap.and_then(|cal| cal.new_tyres_left);
        let fuel_margin_laps = tool.strategy_orders_margin_laps();
        let transcript = self.background_transcript(auto_session, sim_id);
        let pilot_asked = self.pilot_asked;
        let has_pit = pit_tool.is_some();

        for event in events {
            match &event {
                ControllerEvent::SetAutoSaveAdopted(adopted) => {
                    tool.set_auto_save_adopted(*adopted);
                    continue;
                }
                ControllerEvent::CallOffSave => {
                    tool.call_off_save();
                    continue;
                }
                ControllerEvent::BackoffStintToPush { stint } => {
                    tool.backoff_stint_to_push(*stint);
                    continue;
                }
                ControllerEvent::CancelStop { .. } => {
                    self.strategy.revoke_pending_pit_calls();
                    self.synthesizing
                        .retain(|(parked, _)| !matches!(parked, Parked::Call(_)));
                    if let Some(outcome) = self.scheduler.drop_proactive() {
                        self.report(outcome);
                    }
                    self.drop_waiting_calls(|_, _| true);
                }
                _ => {}
            }
            let has_speech = matches!(
                &event,
                ControllerEvent::PrepareAndSpeak {
                    speech: Some(_),
                    ..
                } | ControllerEvent::CancelStop { speech: Some(_) }
                    | ControllerEvent::Speak(_)
            );
            let call_id = self.strategy.next_id();
            let followup_id = self.strategy.next_id();
            let track_pit_call_id = self.strategy.track_box_event(
                &event,
                call_id,
                followup_id,
                pit_tool.as_ref(),
                race.lap,
                race.pit_stops,
            );
            self.strategy.track_one_shot_event(&event, call_id);
            let live_pit_state = self.strategy.live_pit_state.clone();
            let pending_pit_calls = self.strategy.pending_pit_calls.clone();
            let expected_lap = race.lap;
            let expected_pit_stops = race.pit_stops;
            let expected_session_time_s = race.session_time_s;
            let fuel_plan_for_prep = fuel_plan.clone();
            let tx = self.strategy.ready_tx.clone();
            let tool = Arc::new(StrategyToolGuard::new(tool.clone()));
            let client = client.clone();
            let pit_tool = pit_tool.clone();
            let seen = seen.clone();
            let game = game.clone();
            let transcript = transcript.clone();
            let handle = rt.spawn(async move {
                let render = |speech: StrategySpeech, suffix: Option<String>, id: u64| {
                    let tool = tool.clone();
                    let client = client.clone();
                    let game = game.clone();
                    let transcript = transcript.clone();
                    let tx = tx.clone();
                    async move {
                        let urgent = speech.priority == CallPriority::Urgent;
                        let skip_llm = client.is_none()
                            || (urgent
                                && speech
                                    .time_to_pit_entry_s
                                    .is_some_and(|s| s < URGENT_PIT_DEADLINE_S));
                        let total_budget = if urgent {
                            URGENT_MOTIVATION_TIMEOUT
                        } else {
                            NORMAL_MOTIVATION_TIMEOUT
                        };
                        let deadline = tokio::time::Instant::now() + total_budget;
                        let mut text = if skip_llm {
                            speech.kind.fallback_text(&speech.lang)
                        } else {
                            match tokio::time::timeout_at(
                                deadline,
                                tool.get().strategy_motivation_snapshot(),
                            )
                            .await
                            {
                                Ok((snapshot, situation)) => {
                                    let remaining = deadline
                                        .saturating_duration_since(tokio::time::Instant::now());
                                    if remaining.is_zero() {
                                        speech.kind.fallback_text(&speech.lang)
                                    } else {
                                        render_strategy_speech(
                                            client.as_deref(),
                                            &speech,
                                            SpeechContext {
                                                sim: sim_id,
                                                game,
                                                style,
                                                has_pit,
                                                has_strategy_engine: true,
                                                corner_names,
                                                pilot_asked,
                                                snapshot,
                                                situation,
                                                transcript,
                                            },
                                            remaining,
                                            remaining,
                                        )
                                        .await
                                    }
                                }
                                Err(_) => speech.kind.fallback_text(&speech.lang),
                            }
                        };
                        if let Some(extra) = suffix
                            && !extra.is_empty()
                        {
                            text = format!("{text} {extra}");
                        }
                        let _ = tx.send(speech.to_queued_call(id, text));
                    }
                };

                match event {
                    ControllerEvent::PrepareAndSpeak {
                        setup,
                        fallback_plans,
                        fuel_only,
                        press_anyway,
                        forbid_no_change,
                        speech,
                    } => {
                        let mut speech = speech;
                        // Urgent pit-entry safety path (< 18 s to pit entry): queue localized
                        // fallback immediately BEFORE pit-menu retries / `#2`/`#3` fallback so
                        // slow menu writes can never delay or drop "Box this lap".
                        let urgent_immediate = speech.as_ref().is_some_and(|s| {
                            s.priority == CallPriority::Urgent
                                && s.time_to_pit_entry_s
                                    .is_some_and(|secs| secs < URGENT_PIT_DEADLINE_S)
                        });
                        let immediate_speech = if urgent_immediate {
                            let s = speech.take().unwrap();
                            let box_text = s.kind.fallback_text(&s.lang);
                            let _ = tx.send(s.to_queued_call(call_id, box_text.clone()));
                            Some((s, box_text))
                        } else {
                            None
                        };

                        let mut suffix = None;
                        let mut prep_aborted = false;
                        let prep_expected_lap = setup.for_this_lap.then_some(expected_lap);
                        if let Some(pit) = pit_tool {
                            let prep_started = tokio::time::Instant::now();
                            let to_finish = match resolve_prepare_to_finish(
                                fuel_plan_for_prep.as_ref(),
                                expected_lap,
                                expected_pit_stops,
                                expected_session_time_s,
                            ) {
                                Some(tf) => tf,
                                None => tool.get().to_finish().await.unwrap_or_default(),
                            };
                            if !should_prepare_pit_shared(
                                &live_pit_state,
                                &pending_pit_calls,
                                track_pit_call_id,
                                prep_expected_lap,
                                expected_pit_stops,
                            ) {
                                log::info!(
                                    "Skipped stale pit menu preparation (expected lap {expected_lap}, stops {expected_pit_stops})"
                                );
                                prep_aborted = true;
                            } else {
                                let preparer = LivePitPreparer {
                                    pit: pit.clone(),
                                    seen,
                                    pit_stops: race.pit_stops,
                                    damage,
                                    racing,
                                    to_finish: to_finish.clone(),
                                    new_tyres_left,
                                };
                                let result = execute_prepare_with_fallback(
                                    &preparer,
                                    setup,
                                    &fallback_plans,
                                    &to_finish,
                                    fuel_margin_laps,
                                    fuel_only,
                                    press_anyway,
                                    forbid_no_change,
                                )
                                .await;
                                if let Some(cancel_pit) = note_pit_pressed_shared(
                                    &live_pit_state,
                                    &pending_pit_calls,
                                    track_pit_call_id,
                                    &pit,
                                    expected_lap,
                                    expected_pit_stops,
                                    result.prepared.pressed,
                                ) {
                                    autopit::cancel_request(cancel_pit).await;
                                    prep_aborted = true;
                                } else if !should_emit_pit_followup_shared(
                                    &live_pit_state,
                                    &pending_pit_calls,
                                    track_pit_call_id,
                                    prep_expected_lap,
                                    expected_pit_stops,
                                ) {
                                    prep_aborted = true;
                                }
                                let prep_elapsed_s = prep_started.elapsed().as_secs_f64();
                                if result.prepared.outcome == Outcome::Incomplete {
                                    tool.get().pit_menu_changed();
                                }
                                if !prep_aborted {
                                    if let Some((sent, box_text)) = immediate_speech {
                                        if result.prepared.outcome == Outcome::Incomplete {
                                            // Keep the original box instruction in the follow-up so
                                            // replacing an unstarted waiting call never silences
                                            // "Box this lap".
                                            let combined = format_urgent_prep_failed_followup(
                                                &box_text,
                                                &result.failed_fields,
                                                &sent.lang,
                                            );
                                            let _ = tx
                                                .send(sent.to_queued_call(followup_id, combined));
                                        } else if let Some(corrected) =
                                            format_urgent_compound_correction(&sent, &result)
                                        {
                                            let _ = tx
                                                .send(sent.to_queued_call(followup_id, corrected));
                                        }
                                    } else if let Some(s) = &mut speech {
                                        if let Some(secs) = &mut s.time_to_pit_entry_s {
                                            *secs = (*secs - prep_elapsed_s).max(0.0);
                                        }
                                        suffix = apply_prepare_outcome(s, &result);
                                    }
                                }
                            }
                        }
                        if !prep_aborted
                            && let Some(speech) = speech
                        {
                            render(speech, suffix, call_id).await;
                        }
                    }
                    ControllerEvent::CancelStop { speech } => {
                        if let Some(pit) = pit_tool {
                            autopit::cancel_request(pit).await;
                        }
                        if let Some(speech) = speech {
                            render(speech, None, call_id).await;
                        }
                    }
                    ControllerEvent::Speak(speech) => {
                        render(speech, None, call_id).await;
                    }
                    ControllerEvent::SetAutoSaveAdopted(_)
                    | ControllerEvent::CallOffSave
                    | ControllerEvent::BackoffStintToPush { .. } => {}
                }
            });
            self.strategy.tasks.push((handle, has_speech));
        }
    }

    /// Has the commentary follow the session: it starts and stops its worker, and tells it about
    /// the session and the radio at each new progress snapshot. Nothing here waits, as for
    /// [`Self::follow_race`]. A remark ready goes to be synthesized and waits in the scheduler.
    fn follow_commentary(
        &mut self,
        rt: &Handle,
        sim: Option<&Sim>,
        config: &Config,
        synth: &mut Synthesizer,
    ) {
        let now_s = (self.progress.as_ref())
            .and_then(|progress| progress.pulse.as_ref())
            .map(|pulse| pulse.session_time_s);
        let on_air = |which: fn(&Playback) -> bool| {
            self.incoming.iter().chain(&self.line).any(which)
        };
        let calling = self.scheduler.has_proactive() || on_air(|p| p.proactive.is_some());
        // The pilot's answers: the radio breathes from the last moment of them. A scheduled
        // answer (a reminder the pilot set) isn't a conversation, and the line being busy already
        // keeps the commentary from talking over it.
        if self.turn.is_some()
            || on_air(|p| p.proactive.is_none() && p.remark.is_none() && p.scheduled.is_none())
        {
            self.quiet.last_qa_finished_s = now_s;
        }
        let hearing = (self.hearing)
            .is_some_and(|released| self.now().saturating_duration_since(released) < HEARING_WAIT);
        let strategy_calls = *config.get().strategy_calls();
        let strategy_running = self
            .tool
            .as_ref()
            .is_some_and(EngineerTool::has_strategy_engine)
            && self.progress.as_ref().is_some_and(|p| p.race.is_some())
            && strategy_calls;
        let quiet = QuietState {
            analyst_running: strategy_running,
            analyst_call_active: calling,
            turn_active: self.turn.is_some() || self.scheduled.is_some() || self.talking || hearing,
            recent_analyst_rival_stop_s: None,
            fuel_save_active: strategy_calls && self.strategy.controller.fuel_save_active(),
            ..self.quiet
        };
        let lease = self.cloud_lease(rt);
        let config_now = config.get();
        let lang = (config_now.engineer_reply_language())
            .unwrap_or_else(|| self.language(config));
        let voice = self.voice(config, lang);
        // Without any voice, nothing could be said
        let enabled = *config_now.proactive_commentary() && voice.is_some();
        let backend = match config_now.model.provider() {
            ModelProvider::BonoCloud => CommentaryBackend::BonoCloud {
                account: self.account.as_ref(),
                lease: lease.as_ref(),
            },
            _ => CommentaryBackend::Byok(&config_now.model),
        };
        let input = CommentaryInput {
            enabled,
            backend,
            style: *config_now.engineer_style(),
            corner_names: *config_now.corner_names(),
            has_pit: sim.is_some_and(|sim| sim.pit().is_some()),
            tool: self.tool.as_ref(),
            progress: self.progress.as_ref(),
            lang: voice.unwrap_or(lang),
            pilot_asked: self.pilot_asked,
            quiet,
        };
        let auto_session = *config_now.auto_session();
        let sim_id = sim.map(Sim::id);
        let (session, carried, before) = (
            &self.session,
            &self.carried_transcript,
            &self.played_before_session,
        );
        let said = || match session {
            Some(session) => lock(&session.transcript).for_commentary(),
            None => {
                let mut transcript = (!auto_session)
                    .then(|| carried.as_ref())
                    .flatten()
                    .filter(|c| sim_id == Some(c.sim))
                    .map_or_else(
                        || SpokenTranscript::new(ANSWER_EXCHANGES),
                        |c| c.transcript.clone(),
                    );
                for text in before {
                    transcript.push_proactive_call(text.clone());
                }
                transcript.for_commentary()
            }
        };
        let remarks = self.commentary.update(rt, input, said);
        if !enabled || !self.commentary.is_running() {
            self.drop_waiting_remark();
            return;
        }
        for remark in remarks {
            self.say_remark(rt, config, synth, remark);
        }
    }

    /// Has the commentary's `remark` synthesized, to wait in the scheduler in place of any other
    fn say_remark(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        remark: QueuedCommentary,
    ) {
        self.drop_waiting_remark();
        let speech = self.synthesize_once(rt, config, synth, remark.lang, remark.text.clone());
        self.scheduler.enqueue_commentary(remark, self.now());
        self.synthesizing.push((Parked::Remark, speech));
    }

    /// The commentary's remark that hasn't started, if any, isn't said
    fn drop_waiting_remark(&mut self) {
        self.synthesizing.retain(|(parked, _)| !matches!(parked, Parked::Remark));
        if let Some(id) = self.scheduler.drop_commentary() {
            self.remark_outcome(id, CommentaryOutcome::Dropped);
        }
        self.drop_answers(|playback| playback.remark.is_some() && !playback.started);
    }

    /// What became of a commentary remark, for the commentary
    fn remark_outcome(&mut self, id: u64, outcome: CommentaryOutcome) {
        log::info!("Commentary remark {id}: {outcome:?}");
        #[cfg(test)]
        self.remark_outcomes.push((id, outcome));
        self.commentary.report_outcome(id, outcome);
    }

    /// A commentary remark started playing: the transcript and the chat have it
    fn remark_played(&mut self, remark: QueuedCommentary) {
        self.remark_outcome(remark.id, CommentaryOutcome::Played);
        self.record_proactive_call_played(remark.text.clone());
        self.reply(remark.text, Some(t!("engineer.detail_commentary").into()));
    }

    /// Enqueues a proactive strategy call to be synthesized and parked in the scheduler,
    /// replacing any waiting call (older out-of-order calls are filtered beforehand by
    /// `StrategyRunner::drain_ready`).
    fn enqueue_strategy_call(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        call: QueuedCall,
    ) {
        // Never let a Normal strategy call drop or replace an unstarted Urgent call (e.g.,
        // "Box this lap" or "Stay out") waiting in the scheduler or synthesis queue.
        let has_waiting_urgent = self.scheduler.has_urgent_proactive()
            || self.incoming.iter().chain(&self.line).any(|playback| {
                !playback.started
                    && playback
                        .proactive
                        .as_ref()
                        .is_some_and(|(queued, _)| queued.candidate.priority == CallPriority::Urgent)
            });
        if call.candidate.priority != CallPriority::Urgent && has_waiting_urgent {
            self.report(CallOutcome {
                id: call.id,
                status: CallStatus::Dropped,
            });
            return;
        }
        // When a newer `for_this_lap` box call or `< 18 s` follow-up replaces an unstarted box
        // call, hand over pit-request ownership before dropping the old call so cancel-on-drop
        // does not cancel Bono's own live Pit Request.
        if self.strategy.is_box_call(call.id) {
            self.strategy.handoff_pit_call(call.id);
        }
        // One call waits at a time: the newer one replaces any not yet started
        self.drop_waiting_calls(|_, _| true);
        // The commentary makes way for it, at once for an urgent one
        self.drop_waiting_remark();
        if call.candidate.priority == CallPriority::Urgent {
            self.drop_answers(|playback| playback.remark.is_some());
        }
        let asked = (ArrayStr::from_str(&call.candidate.lang))
            .unwrap_or_else(|| self.language(config));
        // It can't be said aloud
        let Some(lang) = self.voice(config, asked) else {
            self.report(CallOutcome {
                id: call.id,
                status: CallStatus::Dropped,
            });
            return;
        };
        let speech = self.synthesize_once(rt, config, synth, lang, call.candidate.text.clone());
        let id = call.id;
        if let Some(outcome) = self.scheduler.enqueue_proactive(call, self.now()) {
            self.report(outcome);
        }
        self.synthesizing.push((Parked::Call(id), speech));
    }

    /// The proactive calls in the line, or on their way to it, that haven't started and `which`
    /// picks (given each one's call and when it reached the scheduler) leave it: each is reported
    /// dropped (see `left`)
    fn drop_waiting_calls(&mut self, which: impl Fn(&QueuedCall, Instant) -> bool) {
        self.drop_answers(|playback| {
            let call = playback.proactive.as_ref();
            !playback.started && call.is_some_and(|(call, enqueued)| which(call, *enqueued))
        });
    }

    /// Records what became of a proactive strategy call
    fn report(&mut self, outcome: CallOutcome) {
        log::info!("Proactive call {}: {}", outcome.id, outcome.status.as_str());
        self.strategy.race_over = (self.progress.as_ref())
            .and_then(|progress| progress.race.as_ref())
            .is_some_and(|race| race.phase.as_deref() == Some("over") || race.finished_or_retired);
        self.strategy.on_call_outcome(outcome.clone());
        #[cfg(test)]
        self.outcomes.push(outcome);
    }

    /// A proactive call started playing: the analyst hears it was, and the transcript and chat
    /// have it
    fn proactive_played(&mut self, id: u64, text: String) {
        self.report(CallOutcome {
            id,
            status: CallStatus::Played,
        });
        self.quiet.last_analyst_played_s = (self.progress.as_ref())
            .and_then(|progress| progress.pulse.as_ref())
            .map(|pulse| pulse.session_time_s);
        self.record_proactive_call_played(text.clone());
        self.reply(text, None);
    }

    /// The track now, as the data thread last published it
    fn track_now(&self) -> Option<TrackNow> {
        #[cfg(test)]
        if self.track.is_some() {
            return self.track.clone();
        }
        self.tool.as_ref()?.track_now()
    }

    /// The strategy engine's leading call (see `call_text`), if it has plans
    fn strategy_top_move(&self) -> Option<String> {
        #[cfg(test)]
        if self.strategy_top_move_override.is_some() {
            return self.strategy_top_move_override.clone();
        }
        let strategy = self.tool.as_ref()?.strategy()?;
        Some(tool::call_text(&strategy.plans.first()?.r#move))
    }

    /// Takes in the scheduler's speech that's done synthesizing: ready to wait for the radio, or
    /// dropped if it failed
    fn collect_synthesis(&mut self) {
        let mut i = 0;
        while i < self.synthesizing.len() {
            let result = match self.synthesizing[i].1.try_next() {
                Poll::Pending => {
                    i += 1;
                    continue;
                }
                Poll::Ready(result) => result,
            };
            let (parked, _) = self.synthesizing.remove(i);
            let ready = |speech: Speech| scheduler::ReadyAudio {
                duration_s: speech.samples.len() as f64 / f64::from(speech.sample_rate.max(1)),
                payload: speech,
            };
            match (parked, result) {
                (Parked::Call(id), Some(Ok(speech))) => {
                    self.scheduler.set_proactive_ready(id, ready(speech));
                }
                (Parked::Call(id), _) => {
                    if let Some(outcome) = self.scheduler.fail_proactive(id) {
                        self.report(outcome);
                    }
                }
                (Parked::Remark, Some(Ok(speech))) => {
                    self.scheduler.set_commentary_ready(ready(speech));
                }
                (Parked::Remark, _) => self.drop_waiting_remark(),
                (Parked::Answer(id), Some(Ok(speech))) => {
                    self.scheduler.set_scheduled_ready(id, ready(speech));
                }
                (Parked::Answer(id), failed) => {
                    if let Some((answer, _)) = self.scheduler.fail_scheduled(id) {
                        self.answer_left(&answer);
                    }
                    if let Some(Err(e)) = failed {
                        self.notice(t!("engineer.error_synthesizing", error = format!("{e:#}")));
                    }
                }
            }
        }
    }

    /// Steps the scheduler: what's no longer worth saying is dropped, and what can be said now
    /// joins the line. `spotter_busy`: the spotter is saying a call or has one waiting.
    fn release_parked(&mut self, spotter_busy: bool) {
        let track = self.track_now();
        let follows = |playback: &Playback| {
            (playback.proactive.as_ref()).is_some_and(|(call, _)| call.strategy_move_id.is_some())
        };
        let top = (self.scheduler.follows_strategy()
            || self.line.iter().chain(&self.incoming).any(follows))
        .then(|| self.strategy_top_move())
        .flatten();
        let race_over = (self.progress.as_ref())
            .and_then(|progress| progress.race.as_ref())
            .is_some_and(|race| {
                race.phase.as_deref() == Some("over") || race.finished_or_retired
            });
        let epoch_crossed = std::mem::take(&mut self.epoch_crossed);
        if epoch_crossed {
            self.strategy.played_box_lap = None;
            self.last_car_trouble = (false, false, false);
            self.car_trouble_since_s = None;
            self.pilot_asked_s = None;
        }
        let trouble = (self.progress.as_ref())
            .and_then(|progress| progress.race.as_ref())
            .map(|race| (race.tire_flat_or_detached, race.parts_detached, race.engine_overheating))
            .unwrap_or((false, false, false));
        let new_trouble = (trouble.0 && !self.last_car_trouble.0)
            || (trouble.1 && !self.last_car_trouble.1)
            || (trouble.2 && !self.last_car_trouble.2);
        self.last_car_trouble = trouble;
        if new_trouble {
            self.car_trouble_since_s = track
                .as_ref()
                .map(|t| t.session_time_s)
                .or_else(|| {
                    (self.progress.as_ref())
                        .and_then(|progress| progress.pulse.as_ref())
                        .map(|pulse| pulse.session_time_s)
                });
        } else if trouble == (false, false, false) {
            self.car_trouble_since_s = None;
        }
        let (now, pilot_asked_s) = (self.now(), self.pilot_asked_s);
        let commentary_check = self.commentary_check(track.as_ref(), now, epoch_crossed);
        let active_box_before_step = (self.strategy.last_urgent_box == UrgentBoxState::Active)
            .then(|| self.strategy.controller.urgent_box_lap())
            .flatten();
        // A call already let go is checked until it starts, as one parked is
        self.drop_waiting_calls(|call, enqueued| {
            let track = track.as_ref();
            is_proactive_stale(call, enqueued, track, top.as_deref(), now, epoch_crossed, race_over)
                || asked_since(call, pilot_asked_s)
        });
        // Same for a commentary remark, and an epoch crossing drops one paused by the spotter too
        // (even off track, where `track` is None when the spotter finishes)
        let spotter_held = self.spotter_held;
        self.drop_answers(|playback| {
            let Some((remark, enqueued)) = playback.remark.as_ref() else {
                return false;
            };
            (!playback.started || (epoch_crossed && spotter_held))
                && is_commentary_stale(remark, *enqueued, &commentary_check)
        });
        // A gap once the answer at the front has waited long enough for `fill_gap` to move what
        // joins the line ahead of it, not a pause between its sentences (on `fill_gap`'s clock)
        let gap = |front: &Playback| {
            front.waiting_on_its_turn()
                && (front.waiting_since).is_some_and(|since| since.elapsed() >= GAP_AFTER)
        };
        let ctx = SchedulerContext {
            now_wall: now,
            track: track.as_ref(),
            strategy_top_move: top.as_deref(),
            spotter_busy,
            held: self.held(),
            line_busy: !self.line.is_empty() || !self.incoming.is_empty(),
            can_fill_gap: self.line.front().is_some_and(gap),
            turn_active: self.turn.is_some(),
            epoch_crossed,
            race_over,
            car_trouble_since_s: commentary_check.car_trouble_since_s,
            last_impact_s: commentary_check.last_impact_s,
            player_finished: commentary_check.player_finished,
            class_position: commentary_check.class_position,
            pilot_asked_s,
        };
        let (schedule, progress) = (&self.schedule, &self.progress);
        let out = self.scheduler.step(&ctx, |(answer, _)| {
            // Without progress, nothing moves on: it isn't out of date
            progress.as_ref().is_some_and(|progress| schedule.is_stale(&answer.fired, progress))
        });
        for outcome in out.proactive_dropped {
            self.report(outcome);
        }
        self.notify_box_call_flipped_back(
            active_box_before_step,
            top.as_deref(),
            epoch_crossed,
            race_over,
        );
        for (answer, _) in out.scheduled_dropped {
            self.unsaid(answer);
        }
        if let Some(id) = out.commentary_dropped {
            self.remark_outcome(id, CommentaryOutcome::Dropped);
        }
        match out.release {
            Some(Release::Proactive {
                call,
                enqueued,
                audio,
                urgent_gap,
            }) => {
                let gap = if urgent_gap { " in a pilot turn's gap" } else { "" };
                log::info!("Saying proactive call {}{gap}: {}", call.id, call.candidate.text);
                let mut playback = Playback::new(SpeechOutput::ready(audio), true);
                playback.proactive = Some((call, enqueued));
                self.queue(playback);
            }
            Some(Release::Scheduled {
                answer: (answer, incomplete),
                audio,
            }) => self.queue_scheduled(SpeechOutput::ready(audio), answer, incomplete),
            Some(Release::Commentary {
                remark,
                enqueued,
                audio,
            }) => {
                log::info!("Saying commentary remark {}: {}", remark.id, remark.text);
                let mut playback = Playback::new(SpeechOutput::ready(audio), true);
                playback.remark = Some((remark, enqueued));
                self.queue(playback);
            }
            None => {}
        }
    }

    /// Bono Cloud's lease for the signed-in account, made the first time it's asked for. Another
    /// account's is closed: a turn of its still under way can't start another.
    fn cloud_lease(&mut self, rt: &Handle) -> Option<Lease> {
        let user = self
            .account
            .as_ref()
            .and_then(|account| match account.status() {
                Status::SignedIn(user) => Some(user.id),
                Status::SignedOut => None,
            });
        if self.cloud_lease.as_ref().map(|(id, _)| id) != user.as_ref() {
            self.proactive_lease = None;
            self.cloud_access = None;
            if let Some((_, lease)) = self.cloud_lease.take() {
                lease.close_on(rt);
            }
        }
        let (user, account) = (user?, self.account.as_ref()?);
        let (_, lease) = self
            .cloud_lease
            .get_or_insert_with(|| (user, Lease::new(account.clone(), self.client.clone())));
        Some(lease.clone())
    }

    /// Asks `/v1/entitlement` once per signed-in account (retrying after [`CLOUD_ACCESS_RETRY`]
    /// on transient errors) so proactive leasing only runs for active/grace subscribers, or for
    /// trial accounts after the pilot has already used Bono Cloud in this session.
    fn follow_cloud_access(
        &mut self,
        rt: &Handle,
        account: &Account,
        user: &str,
    ) -> Option<CommentaryAccess> {
        let ask = self.cloud_access.as_ref().is_none_or(|state| {
            state.user != user
                || (state.check.is_none()
                    && state.access.is_none()
                    && state.asked.elapsed() >= CLOUD_ACCESS_RETRY)
        });
        if ask {
            let (account, client) = (account.clone(), self.client.clone());
            let _entered = rt.enter();
            self.cloud_access = Some(CloudAccess {
                user: user.to_owned(),
                asked: Instant::now(),
                check: Some(Task::spawn(async move {
                    bono_cloud::commentary_access(&account, &client).await
                })),
                access: None,
            });
        }
        let state = self.cloud_access.as_mut()?;
        if let Some(check) = &mut state.check
            && let Some(result) = check.update(rt)
        {
            state.check = None;
            match result {
                Ok(access) => state.access = Some(access),
                Err(e) => log::debug!("Couldn't check Bono Cloud access for proactive lease: {e:#}"),
            }
        }
        state.access
    }

    /// Keeps Bono Cloud's shared session lease and `keep_warm` task in sync with the running
    /// simulator's live session so the first radio call doesn't pay cold-start latency. Releases
    /// the proactive hold immediately when Bono Cloud isn't selected, the account signs out, or
    /// the simulator stops.
    fn follow_cloud_lease(&mut self, rt: &Handle, sim_running: bool, config: &Config) {
        let bono_cloud = matches!(config.get().model.provider(), ModelProvider::BonoCloud);
        // Always reconcile `cloud_lease` with the signed-in account so sign-out or account switch
        // closes the old lease right away.
        let lease = self.cloud_lease(rt);
        let user = self.cloud_lease.as_ref().map(|(id, _)| id.clone());
        let recording = sim_running
            .then(|| {
                self.tool
                    .as_ref()
                    .and_then(|tool| Some((tool.sim()?, tool.path().to_owned())))
            })
            .flatten();

        let (Some(lease), Some(user), Some((sim, db))) =
            (lease.filter(|_| bono_cloud), user, recording)
        else {
            self.proactive_lease = None;
            return;
        };

        if self
            .proactive_lease
            .as_ref()
            .is_some_and(|p| p.user != user || p.db != db)
        {
            self.proactive_lease = None;
        }

        let Some(account) = self.account.clone() else {
            self.proactive_lease = None;
            return;
        };
        let access = self.follow_cloud_access(rt, &account, &user);
        let can_proactively_warm = match access {
            Some(CommentaryAccess::Subscriber) => true,
            // Never start a trial passively: only warm proactively once the pilot has asked in
            // this recording (on Call #1 `start()` already attaches `HeldLease` for `keep_warm`).
            Some(CommentaryAccess::Trial) => self.pilot_asked,
            Some(CommentaryAccess::None) | None => false,
        };
        if !can_proactively_warm {
            // If a Trial account crossed into a new session without asking yet, release the
            // previous session's proactive hold and lease without opening the next one. While
            // `/v1/entitlement` is still pending (`None`), preserve a `HeldLease` created by
            // `start()` for a live Cloud conversation.
            let trial_not_asked =
                matches!(access, Some(CommentaryAccess::Trial)) && !self.pilot_asked;
            let live_cloud_conversation = self.session.as_ref().is_some_and(|s| {
                matches!(s.model.provider(), ModelProvider::BonoCloud) && s.db == db
            });
            if trial_not_asked {
                if self.proactive_lease.take().is_some() {
                    lease.clear_game_on(rt);
                }
            } else if !(access.is_none() && live_cloud_conversation) {
                self.proactive_lease = None;
            }
            return;
        }

        let Some(progress) = &self.progress else {
            return;
        };

        let Some(live) = &progress.session else {
            // In-place weekend clear with no new session yet: end the old weekend's lease now.
            // When `progress.session` is already populated, `warm()` below handles the transition
            // atomically (ending the old lease inside `starting` before starting the next).
            if let Some(proactive) = &mut self.proactive_lease
                && let Some(weekend) = progress.weekend
                && proactive.weekend != Some(weekend)
            {
                proactive.held.clear_if_different_weekend(weekend);
                proactive.weekend = Some(weekend);
                proactive.last_game = None;
            }
            return;
        };

        // Steady-state fast path: attempt proactive warming at most once per `(weekend, key)` so
        // transient failures don't spam retries every frame; the first pilot turn retries after
        // `LEASE_RETRY`.
        if self.proactive_lease.as_ref().is_some_and(|p| {
            p.last_game
                .as_ref()
                .is_some_and(|(w, k)| *w == progress.weekend && k == &live.key)
        }) {
            return;
        }

        let Some(game) = progress.game_session(sim) else {
            return;
        };

        let proactive = self
            .proactive_lease
            .get_or_insert_with(|| ProactiveLease {
                db,
                user,
                held: HeldLease::new(lease, rt),
                weekend: progress.weekend,
                last_game: None,
            });

        proactive.weekend = progress.weekend;
        proactive.last_game = Some((game.weekend, game.key.clone()));
        proactive.held.warm(game);
    }

    /// The spotter just said `text` (in English), about a car alongside if `traffic`: the
    /// commentary doesn't repeat it
    pub fn notify_spotter_call(&self, text: String, traffic: bool) {
        self.commentary.spotter_called(text, traffic);
    }

    /// Applies a finished turn's changes to the requests, at the newest progress. Those that
    /// couldn't apply (their request had ended meanwhile, or a new weekend started) are told to
    /// the pilot, and to the model with the next message. `answered`: what the turn answered, if
    /// it's a scheduled one (see [`Schedule::apply_answering`]).
    fn apply(&mut self, changes: Vec<Change>, answered: &[Fired]) {
        if changes.is_empty() {
            return;
        }
        // Not stepped through yet (published and used within a frame): the newest the turn used
        let made = changes
            .iter()
            .filter_map(|change| match change {
                Change::Add(_, new) | Change::Replace(_, new) => Some(&new.made),
                Change::Cancel(_) => None,
            })
            .max_by_key(|made| made.seq);
        // The newer of the two: one the turn used may be newer than any stepped through (published
        // and taken away unread while the tables caught up), and applying at an older one could
        // take its weekend for the one before
        let newest = match (self.progress.as_ref(), made) {
            (Some(stepped), Some(made)) if made.seq > stepped.seq => Some(made),
            (stepped, made) => stepped.or(made),
        };
        let Some(progress) = newest.cloned() else {
            log::warn!("No progress to apply the turn's changes to the requests at");
            return;
        };
        let applied = self.schedule.apply_answering(changes, &progress, answered);
        for id in applied.missing {
            self.notice(t!("engineer.request_missing", id = id));
            self.note(missing_note(id));
        }
        // The pilot heard them confirmed
        for id in applied.dropped {
            self.notice(t!("engineer.request_dropped", id = id));
            self.note(dropped_note(id));
        }
        self.sync_conditions();
    }

    /// What the pilot said on the radio: a question is asked, and anything else is answered
    /// with why it can't be, after whatever is being said: nothing heard stops the engineer.
    pub fn hear(
        &mut self,
        rt: &Handle,
        sim: Option<&mut Sim>,
        config: &Config,
        synth: &mut Synthesizer,
        heard: Heard,
    ) {
        // Whatever it was: nothing else is on its way
        self.hearing = None;
        match heard {
            Heard::Question {
                text,
                lang,
                released,
            } => {
                self.misheard = 0;
                let lang = lang.or_else(|| self.question_language(config, &text));
                self.ask(rt, sim, config, synth, text, lang, Some(released));
            }
            Heard::TooShort => {}
            Heard::Unvoiced { text, lang } => {
                let language = language::ui_name(lang);
                self.notice(t!(
                    "engineer.no_voice_for",
                    language = language,
                    text = text
                ));
                self.say_again(rt, config, synth);
            }
            Heard::Nothing => {
                self.misheard += 1;
                match self.misheard >= MISHEARD_HINT {
                    true => {
                        self.misheard = 0;
                        self.notice(t!("engineer.still_not_understood"));
                    }
                    false => self.notice(t!("engineer.not_understood")),
                }
                self.say_again(rt, config, synth);
            }
            Heard::Failed(e) => {
                self.notice(t!("engineer.error_hearing", error = format!("{e:#}")));
                self.say_again(rt, config, synth);
            }
            // The voice may not be there either: the tone says it
            Heard::NotListening(why) => {
                self.notice(match why {
                    NotListening::NoMicrophone => t!("engineer.no_microphone"),
                    NotListening::NoModel => t!("engineer.no_stt_model"),
                    NotListening::Loading => t!("engineer.stt_loading"),
                });
                self.no_beep();
            }
            Heard::NoVoice => {
                self.notice(t!("engineer.no_voices"));
                self.no_beep();
            }
            Heard::UnsupportedLanguage(lang) => {
                self.notice(t!(
                    "engineer.stt_unsupported_language",
                    language = language::ui_name(lang)
                ));
                self.no_beep();
            }
        }
    }

    /// Asks the pilot to say it again in the selected reply language, or their last language.
    /// Without any voice, the radio's low tone says it can't answer.
    fn say_again(&mut self, rt: &Handle, config: &Config, synth: &mut Synthesizer) {
        let spoken = config.get().engineer_reply_language();
        let lang = spoken.unwrap_or_else(|| self.language(config));
        match self.voice(config, lang) {
            Some(lang) => {
                let text = t!("radio.say_again": &lang);
                self.say(rt, config, synth, text, lang, None);
            }
            None => self.no_beep(),
        }
    }

    /// The radio's low tone, as loud as the engineer, at the back of the line: the request
    /// couldn't be answered.
    fn no_beep(&mut self) {
        self.queue(Playback::tone());
    }

    /// Preserve the answer still being synthesized or played before sounding its failure tone:
    /// it follows the answer of the pilot turn still running, if it has one.
    fn incomplete_beep(&mut self) {
        let writing = (self.incoming.iter_mut().chain(&mut self.line)).find(|p| p.writing);
        match writing {
            Some(playback) => playback.tone_after_drain = true,
            None => self.no_beep(),
        }
    }

    /// Whether an interruption now, clearing the line and the pilot turn running (if any), calls
    /// for the low tone: not if the one for the turn's failed speech was already heard, and is all
    /// it [owes](Turn::ends_with_tone).
    fn interruption_owes_tone(&self) -> bool {
        // A tone (or "say again") still to be played is cleared with the line, even if the turn it's
        // for has ended
        let unheard = (self.incoming.iter().chain(&self.line)).any(|playback| {
            let waiting = playback.complete && !playback.started;
            let asked = playback.scheduled.is_none() && playback.remark.is_none();
            asked && (waiting || playback.tone_after_drain)
        });
        unheard || (self.turn.as_ref()).is_some_and(|turn| turn.ends_with_tone(true))
    }

    /// Follows the running simulator's recording, as soon as it has one and however far into a
    /// session that is. Called every frame: asking the simulator for its recording doesn't block,
    /// and starting or dropping the tool does its work on other threads.
    pub fn follow_recording(&mut self, rt: &Handle, sim: Option<&mut Sim>, auto_session: bool) {
        let recording = sim.and_then(|sim| {
            let (id, pit) = (sim.id(), sim.pit());
            sim.database().map(|pool| (id, pool, pit))
        });
        // Another simulator may still be running, or this recording may disappear and return
        // at the same path. Release its conversation now rather than at the next question.
        if self.session.as_ref().is_some_and(|session| {
            recording
                .as_ref()
                .is_none_or(|(_, pool, _)| session.db != pool.database().path())
        }) {
            let carried = (!auto_session && !self.new_session)
                .then(|| {
                    let (new_sim, _, _) = recording.as_ref()?;
                    let session = self.session.as_ref()?;
                    (session.sim == *new_sim).then(|| CarriedTranscript {
                        sim: session.sim,
                        model: session.model.clone(),
                        has_pit: session.has_pit,
                        corner_names: session.corner_names,
                        style: session.style,
                        user: session.user.clone(),
                        transcript: lock(&session.transcript).clone(),
                    })
                })
                .flatten();
            let tone = self.interruption_owes_tone();
            self.stop();
            self.drop_session(rt);
            self.carried_transcript = carried;
            // Live weekend rotation switches to a new file while the simulator is still running:
            // only announce that the simulator stopped when no recording is active.
            if recording.is_none() {
                self.notice(t!("engineer.sim_stopped"));
            }
            if tone {
                self.no_beep();
            }
        } else if recording.as_ref().is_none_or(|(sim_id, _, _)| {
            self.carried_transcript
                .as_ref()
                .is_some_and(|c| c.sim != *sim_id)
        }) {
            self.carried_transcript = None;
        }
        match recording {
            Some((sim_id, pool, pit)) => {
                self.tool_for(rt, sim_id, pool, pit);
            }
            None => self.drop_tool(rt),
        }
    }

    /// The tool for `pool`'s recording, started if it isn't the one being followed. `pit`: the
    /// game's pit menu, which an LMU tool's strategy engine reads off the UI thread.
    fn tool_for(
        &mut self,
        rt: &Handle,
        sim: &'static str,
        pool: &Pool,
        pit: Option<Arc<dyn PitService>>,
    ) -> EngineerTool {
        if let Some(tool) = &self.tool
            && tool.path() == pool.database().path()
            && tool.sim() == Some(sim)
        {
            return tool.clone();
        }
        self.drop_tool(rt);
        // The weather model and the strategy engine are LMU's: another simulator's rain and
        // wetness say nothing to them
        let tool = match sim {
            "lmu" => EngineerTool::with_strategy(pool.clone(), self.learning.clone(), pit),
            _ => EngineerTool::new(pool.clone()),
        };
        self.tool.insert(tool.with_sim(sim)).clone()
    }

    /// Lets go of the recording. Closing the last of its pool's connections joins their threads:
    /// not on the UI thread. Its requests go with it: the recording is deleted with the weekend.
    fn drop_tool(&mut self, rt: &Handle) {
        if let Some(tool) = self.tool.take() {
            // Drop any parked or unstarted proactive calls and commentary remarks from the old
            // recording before stopping the workers, so stale speech cannot release into a rotated
            // weekend and outcomes are reported cleanly.
            self.synthesizing
                .retain(|(parked, _)| !matches!(parked, Parked::Call(_)));
            if let Some(outcome) = self.scheduler.drop_proactive() {
                self.report(outcome);
            }
            self.drop_waiting_calls(|_, _| true);
            self.drop_waiting_remark();
            // The game's over (or rotated to a new weekend): reset the strategy runner and stop
            // commentary before clearing the lease, awaiting aborted strategy tasks before
            // dropping the recording on a blocking thread.
            let strategy_tasks = self.strategy.reset();
            rt.spawn(async move {
                for task in strategy_tasks {
                    let _ = task.await;
                }
                let _ = tokio::task::spawn_blocking(move || drop(tool)).await;
            });
            self.commentary.stop();
            self.proactive_lease = None;
            self.cloud_access = None;
            if let Some((_, lease)) = &self.cloud_lease {
                lease.clear_game_on(rt);
            }
            // Registered with the tool that's gone, and per-recording clock/quiet state must not
            // carry across a weekend rotation.
            self.registered.clear();
            self.progress = None;
            self.played_before_session.clear();
            (self.quiet, self.pilot_asked) = (QuietState::default(), false);
            self.last_car_trouble = (false, false, false);
            self.car_trouble_since_s = None;
            self.pilot_asked_s = None;
            self.epoch_crossed = false;
            self.clear_requests();
        }
    }

    /// Ends the conversation: every path that ends one (a new one started over it, the simulator
    /// stopping, a sign-out, the recording switched) goes through here. A conversation may hold the
    /// last pool reference once its recording stops being followed.
    fn drop_session(&mut self, rt: &Handle) {
        self.played_before_session.clear();
        self.carried_transcript = None;
        // Its turn goes with it: it runs again on the next conversation
        self.drop_scheduled();
        let aborted = std::mem::take(&mut self.aborted);
        if let Some(session) = self.session.take() {
            // An aborted turn's future, dropped by a runtime worker, mustn't hold the last
            // reference: the session is dropped once they're gone, on a blocking thread
            rt.spawn(async move {
                for task in aborted {
                    task.ended().await;
                }
                let _ = tokio::task::spawn_blocking(move || drop(session)).await;
            });
            // About the conversation that's over
            self.unheard.clear();
        }
    }

    /// A question typed in the chat, answered like one asked on the radio: spoken in the
    /// question's language, or the last one the pilot used if that's unclear.
    pub fn ask_text(
        &mut self,
        rt: &Handle,
        sim: Option<&mut Sim>,
        config: &Config,
        synth: &mut Synthesizer,
        question: String,
    ) {
        let heard = *config.get().heard_language();
        let lang = heard.or_else(|| self.question_language(config, &question));
        self.ask(rt, sim, config, synth, question, lang, None);
    }

    /// The pilot asked something on the radio: it's sent to the model, with the running
    /// simulator's telemetry, and the answer is spoken as the model writes it. Asked while a
    /// question is being answered, it steers that turn instead (see [`Turn::steer`]); what's
    /// being said carries on.
    ///
    /// `lang`: the language it was asked in; `None` if it isn't known. Unless a reply language
    /// is selected, the model is told to answer in this language, or goes by the question if
    /// unknown, spoken in the last language the pilot used.
    ///
    /// `released`: when the talk button was let go, if it was asked on the radio.
    #[allow(clippy::too_many_arguments)]
    pub fn ask(
        &mut self,
        rt: &Handle,
        sim: Option<&mut Sim>,
        config: &Config,
        synth: &mut Synthesizer,
        question: String,
        lang: Option<ArrayStr<2>>,
        released: Option<Instant>,
    ) {
        // A scheduled turn gives way, unnoticed: its requests stay due, for the next one once
        // this question is answered. One that finished meanwhile counts: the conversation kept it.
        // One finishing between this check and the drop below can't be told from one dropped
        // before it finished: the conversation keeps that exchange, but its answer and changes are
        // lost with the task. The window is the instant between the reply coming in and the task
        // ending, against a turn that takes seconds, and it costs little: the requests stay due
        // and the next scheduled turn answers them again (every message lists what's pending, so
        // the model sees which changes didn't apply), and the pilot never hears that one answer.
        // Closing it would take waiting on this thread for the aborted task to end.
        if let Some(scheduled) = &mut self.scheduled
            && let Some(result) = scheduled.task.update(rt)
            && let Some(scheduled) = self.scheduled.take()
        {
            self.finish_scheduled(rt, config, synth, scheduled, result);
        }
        self.drop_scheduled();
        if let Some(lang) = lang {
            self.last_lang = Some(lang);
        }
        self.chat.push(ChatEntry {
            speaker: Speaker::Pilot,
            text: question.clone(),
            detail: None,
        });
        // The turn hears it at its next tool hand-back, or answers it next
        if let Some(turn) = &mut self.turn {
            turn.steer.push(question);
            // A tone that already sounded doesn't answer a question asked after it
            if let Some(asked_since) = &mut turn.toned {
                *asked_since += 1;
            }
            let first = turn.steered.map_or(released, |(_, first)| first);
            turn.steered = Some((lang, first));
            return;
        }
        self.send_question(rt, sim, config, synth, question, lang, released);
    }

    /// Sends `question` to the model on the running simulator's recording, starting the
    /// conversation over first if it must be (a new session was asked for, the model settings
    /// changed, another recording), or answers why it can't be. `lang` and `released`: as given
    /// to [`Self::ask`], which has taken in `lang`.
    #[allow(clippy::too_many_arguments)]
    fn send_question(
        &mut self,
        rt: &Handle,
        sim: Option<&mut Sim>,
        config: &Config,
        synth: &mut Synthesizer,
        question: String,
        lang: Option<ArrayStr<2>>,
        released: Option<Instant>,
    ) {
        let spoken = config.get().engineer_reply_language();
        let known = lang.is_some() || spoken.is_some();
        let lang = spoken.or(lang).unwrap_or_else(|| self.last_lang(config));
        let timeline = Arc::new(Timeline::new(released, Instant::now()));
        let mut sim = sim;
        let database = sim
            .as_deref_mut()
            .and_then(|sim| Some((sim.id(), sim.database()?.clone(), sim.pit())));
        // After `database`, which takes in the latest look at the plugin
        let outdated = sim.as_deref().is_some_and(|sim| sim.plugin_outdated());
        let Some((sim, pool, pit)) = database else {
            // Said in the pilot's language, when there's a voice for it
            let lang = self.voice(config, lang).unwrap_or(lang);
            let (text, detail) = match outdated {
                true => (
                    t!("radio.plugin_outdated": &lang),
                    t!("engineer.detail_plugin_outdated"),
                ),
                false => (
                    t!("radio.no_telemetry": &lang),
                    t!("engineer.detail_no_telemetry"),
                ),
            };
            self.reply(text.into(), Some(detail.into()));
            self.say(rt, config, synth, text, lang, Some(timeline));
            return;
        };

        if let Err(e) = self.follow_session(rt, config, sim, pool, pit) {
            self.notice(t!("engineer.error_starting", error = format!("{e:#}")));
            self.no_beep();
            return;
        }
        self.start_turn(rt, config, synth, question, lang, known, timeline);
    }

    /// Makes the conversation the one for `pool`'s recording, of the simulator `sim`, starting it
    /// over first if it must be (a new session was asked for, the model settings changed,
    /// another recording). `Err`: why it couldn't be started; the one before stays.
    fn follow_session(
        &mut self,
        rt: &Handle,
        config: &Config,
        sim: &'static str,
        pool: Pool,
        pit: Option<Arc<dyn PitService>>,
    ) -> anyhow::Result<()> {
        let db = pool.database().path().to_owned();
        let has_pit = pit.is_some();
        let is_cloud = matches!(config.get().model.provider(), ModelProvider::BonoCloud);
        let model_changed = self
            .session
            .as_ref()
            .is_some_and(|s| s.model != config.get().model);
        // Only Bono Cloud's Hard prompt uses corner names (Easy never reads track corners)
        let corners_changed = is_cloud
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.corner_names != *config.get().corner_names());
        let style_changed = self
            .session
            .as_ref()
            .is_some_and(|s| s.style != *config.get().engineer_style());
        let sim_changed = self.session.as_ref().is_some_and(|s| s.sim != sim);
        let pit_changed = self.session.as_ref().is_some_and(|s| s.has_pit != has_pit);
        // Once for each change, though the new model may fail to start again and again
        let model = &config.get().model;
        if !model_changed {
            self.announced_model = None;
        } else if self.announced_model.as_ref() != Some(model) {
            self.announced_model = Some(model.clone());
            self.notice(t!("engineer.new_model"));
        }
        if self.new_session
            || model_changed
            || corners_changed
            || style_changed
            || sim_changed
            || pit_changed
            || self.session.as_ref().is_none_or(|s| s.db != db)
        {
            let tool = self.tool_for(rt, sim, &pool, pit.clone());
            let session = self.start(rt, config, sim, pool, tool, pit)?;
            self.drop_session(rt);
            self.session = Some(session);
            self.new_session = false;
        }
        Ok(())
    }

    /// What a turn's message carries after its snapshot, and the notes it tells, taken now:
    /// the pending requests, and what the model doesn't know happened. `lang`: which language to
    /// reply in, told if `told_lang`.
    fn briefing(
        &mut self,
        config: &Config,
        lang: ArrayStr<2>,
        told_lang: bool,
    ) -> (Briefing, Told) {
        let told = Told {
            notes: std::mem::take(&mut self.unheard),
            started_over: Arc::default(),
        };
        let progress = self.progress.clone().unwrap_or_default();
        let state = (self.session.as_ref()).map_or_else(Weak::new, |s| Arc::downgrade(&s.state));
        let briefing = Briefing {
            auto_session: *config.get().auto_session(),
            pending: self.schedule.pending_ids(),
            next_id: self.schedule.next_id(),
            pending_text: self.schedule.pending_text(&progress),
            pending_weekend: self.schedule.weekend(),
            notes: told.notes.clone(),
            state,
            lang,
            told_lang,
            started_over: told.started_over.clone(),
        };
        (briefing, told)
    }

    /// Starts a turn on the current session for `question`, answered in `lang` (`known`: told
    /// to the model, see [`Self::ask`]). If the model hasn't said anything [`ACKNOWLEDGE_AFTER`]
    /// after the turn starts, the app acknowledges the question (see [`acknowledgement`]).
    #[allow(clippy::too_many_arguments)]
    fn start_turn(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        question: String,
        lang: ArrayStr<2>,
        known: bool,
        timeline: Arc<Timeline>,
    ) {
        let Some(session) = &self.session else {
            return;
        };
        let state = session.state.clone();
        // Told what the pilot heard of the turn
        let transcript = session.transcript.clone();
        self.pilot_asked |= matches!(session.model.provider(), ModelProvider::BonoCloud);
        let asked = question.clone();

        // What the model writes goes straight to the synthesizer, and to the chat
        let speech = self.speak(rt, config, synth, lang, Some(timeline.clone()));
        let lang = speech.as_ref().map_or(lang, |(lang, _)| *lang);
        let speech = speech.map(|(_, speech)| speech);
        let phrase = acknowledgement::phrase(&lang);
        // Pushed a little early, to be heard on time once it's synthesized
        let acknowledge = phrase.zip(self.acknowledge_delay());
        // Any normal proactive strategy call written before the pilot's question goes unsaid: the
        // engineer's live answer is fresher.
        if let Some(race) = self.progress.as_ref().and_then(|p| p.race.as_ref()) {
            self.pilot_asked_s = Some(race.session_time_s);
        }
        // Questions steering the turn join it, so the notes are told once. The language is told
        // last, after the question (and its snapshot) and after each tool result: by the answer,
        // the skill, the telemetry and often earlier answers are all in English
        let (briefing, told) = self.briefing(config, lang, known);
        let (chat, text) = mpsc::unbounded_channel();
        let steer = Steer::default();
        let slot = steer.clone();
        let task = Task::spawn(async move {
            // Shared by the model's text and the timer, never locked across an await
            let acknowledgement = std::sync::Mutex::new(Acknowledgement::new());
            let say = |text: Option<String>| {
                let Some(text) = text else {
                    return;
                };
                if let Some(speech) = &speech {
                    speech.push(text.as_str());
                }
                let _ = chat.send(text);
            };
            let mut on_event = |event: AnswerEvent<'_>| {
                let text = {
                    let mut acknowledgement = acknowledgement.lock().unwrap();
                    // Said as the app's own acknowledgement, the timer's then saying nothing
                    let mut server_ack = |phrase: &str| {
                        let text = acknowledgement.server_ack(phrase);
                        if text.is_some() {
                            timeline.acknowledged();
                        }
                        text
                    };
                    match event {
                        AnswerEvent::Text(text) => {
                            timeline.first_text();
                            acknowledgement.text(text)
                        }
                        // Not a query: a `schedule` call or a `pit` change is confirmed once
                        // made, and needs no acknowledgement first (see the skill)
                        AnswerEvent::Tools(calls) => {
                            let queried = calls.iter().any(|&(name, input)| match name {
                                ScheduleTool::NAME => false,
                                PitTool::NAME => PitTool::reads(input),
                                _ => true,
                            });
                            acknowledgement.tools(queried)
                        }
                        AnswerEvent::Unanswered => acknowledgement.tools(true),
                        // Bono Cloud's: Hard's acknowledgement, written for the question
                        AnswerEvent::Ack(phrase) => server_ack(phrase),
                        AnswerEvent::Meta { escalated, .. } => {
                            // Easy handed the turn to Hard without a word: acknowledged now, as
                            // Hard takes a while (unless something was said already)
                            match escalated {
                                true => phrase.and_then(server_ack),
                                false => None,
                            }
                        }
                    }
                };
                say(text);
            };
            let turn = async {
                let mut state = state.lock().await;
                // Once per turn, steers included: its changes apply together, or not at all
                let sent = (state)
                    .send(question, briefing, AnswerMode::Pilot, Some(slot), &mut on_event)
                    .await;
                let (reply, steered) = match sent {
                    Ok((reply, steered)) => (Ok(reply), steered),
                    Err(e) => (Err(e), Vec::new()),
                };
                if reply.is_ok() {
                    timeline.answered();
                }
                state.keep(&reply);
                let changes = state.schedule_tool.take();
                reply.map(|reply| (reply, changes, steered))
            };
            // From when the question is asked (the conversation's wait and the briefing included),
            // not from the talk button's release: slow transcription mustn't spend the delay
            // before the model sees the question. It never ends, so the turn does
            let acknowledge = async {
                if let Some((phrase, delay)) = acknowledge {
                    tokio::time::sleep(delay).await;
                    let text = acknowledgement.lock().unwrap().fire(phrase);
                    if text.is_some() {
                        timeline.acknowledged();
                    }
                    say(text);
                }
                std::future::pending::<()>().await
            };
            let result = tokio::select! {
                // A turn that ends at once (a request refused before anything was sent) ends
                // unacknowledged, every time
                biased;
                result = turn => result,
                () = acknowledge => unreachable!("never ends"),
            };
            let mut acknowledgement = acknowledgement.into_inner().unwrap();
            say(acknowledgement.end());
            // Next turns are told what the pilot heard: not one that failed or was refused.
            // Questions Hard took as it worked were asked with the first, and answered together.
            if let Ok((reply, _, steered)) = &result
                && reply.stop != StopReason::Refusal
            {
                let asked = std::iter::once(&asked).chain(steered);
                let asked = asked.map(String::as_str).collect::<Vec<_>>().join("\n");
                let heard = acknowledgement.heard().unwrap_or(&reply.text).to_owned();
                if !heard.trim().is_empty() {
                    lock(&transcript).push_exchange(asked, heard);
                }
            }
            result.map(|(reply, changes, _)| (reply, changes, acknowledgement))
            // The speech's text ends here, with the turn
        });

        self.turn = Some(Turn {
            task,
            lang,
            text,
            entry: None,
            steer,
            steered: None,
            told,
            toned: None,
            cut: false,
        });
    }

    /// Starts a scheduled turn for the requests that are due, once they've gathered, if nothing
    /// is answering: never while a pilot turn runs, or while a question left over from one waits
    /// to become the next (it's asked earlier in the same frame). Nothing here waits: the
    /// conversation is locked, the snapshot taken and the model asked in the turn's task.
    fn run_scheduled(&mut self, rt: &Handle, sim: Option<&mut Sim>, config: &Config) {
        // A pilot talking is about to ask something, which would drop it, and one who stopped may
        // have: what they said is still being heard
        if self.turn.is_some() || self.scheduled.is_some() || self.talking {
            return;
        }
        let now = self.now();
        if let Some(released) = self.hearing {
            if now.saturating_duration_since(released) < HEARING_WAIT {
                return;
            }
            // Lost: no question is coming
            self.hearing = None;
        }
        let Some(batch) = self.schedule.take_batch(now) else {
            return;
        };
        let database =
            sim.and_then(|sim| Some((sim.id(), sim.database()?.clone(), sim.pit())));
        // Nothing to answer from: they stay due (no progress comes either, so nothing moves on)
        let Some((sim, pool, pit)) = database else {
            self.schedule.batch_dropped();
            return;
        };
        if let Err(e) = self.follow_session(rt, config, sim, pool, pit) {
            self.scheduled_failed(&e, now);
            return;
        }
        let Some(session) = &self.session else {
            self.schedule.batch_dropped();
            return;
        };
        let state = session.state.clone();
        // The pilot's current reply language: the selected one, or the last they used
        let spoken = config.get().engineer_reply_language();
        let lang = spoken.unwrap_or_else(|| self.last_lang(config));
        let lang = self.voice(config, lang).unwrap_or(lang);
        let message = scheduled_message(&batch);
        let (briefing, told) = self.briefing(config, lang, true);
        let task = Task::spawn(async move {
            let mut state = state.lock().await;
            // Not the pilot's turn: a question asked meanwhile drops it rather than steering it.
            // Nothing's said as it comes (no acknowledgement either): the reply is had once done
            let ignore = &mut |_: AnswerEvent<'_>| {};
            let reply = (state)
                .send(message, briefing, AnswerMode::Scheduled, None, ignore)
                .await
                .map(|(reply, _)| reply);
            state.keep(&reply);
            let changes = state.schedule_tool.take();
            reply.map(|reply| (reply, changes))
        });
        self.scheduled = Some(ScheduledTurn {
            task,
            batch,
            lang,
            told,
        });
    }

    /// A scheduled turn couldn't run: its requests stay due, tried again after
    /// [`schedule::RETRY_AFTER`] until they go stale. The pilot is told once per outage, not for
    /// every retry, and with no tone: they didn't ask.
    fn scheduled_failed(&mut self, e: &anyhow::Error, now: Instant) {
        self.schedule.batch_failed(now);
        if !std::mem::replace(&mut self.scheduled_failing, true) {
            self.notice(t!("engineer.scheduled_failed", error = format!("{e:#}")));
        }
    }

    /// A scheduled turn finished with `result`: its requests are answered, or tried again if it
    /// failed. Its answer is spoken, or, with nothing worth saying, the chat says so.
    fn finish_scheduled(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        scheduled: ScheduledTurn,
        result: anyhow::Result<(Reply, Vec<Change>)>,
    ) {
        let ScheduledTurn {
            batch,
            lang,
            mut told,
            ..
        } = scheduled;
        let (reply, changes) = match result {
            Ok(done) => done,
            // Forgotten: what it was told is told next
            Err(e) => {
                self.unheard.splice(0..0, told.untold());
                let now = self.now();
                self.scheduled_failed(&e, now);
                return;
            }
        };
        self.scheduled_failing = false;
        log_reply(&reply);
        // Cut off before it said anything: nothing was answered. Its requests stay due, tried
        // again after a pause rather than at once, so a turn that keeps ending this way (its
        // tokens spent on lookups, or a conversation filled within the turn) doesn't run back to
        // back. A full context window starts the conversation over for it. The conversation keeps
        // the exchange all the same, with the changes it confirmed: they count, as a pilot
        // turn's do, answering nothing
        let cut_off = matches!(
            reply.stop,
            StopReason::MaxTokens | StopReason::ContextWindowExceeded
        );
        if cut_off && reply.text.trim().is_empty() {
            if reply.stop == StopReason::ContextWindowExceeded {
                self.new_session = true;
            }
            // Due again first: a request it replaced stays due, as replaced
            let now = self.now();
            self.schedule.batch_failed(now);
            self.apply(changes, &[]);
            return;
        }
        let what = what_fired(
            (batch.requests.iter()).map(|(id, instruction, ..)| (*id, instruction.as_str())),
        );
        // Before its own changes: a request it replaces keeps this answer waiting in its place
        self.schedule.answered(&batch.fired);
        // A one-shot's trigger isn't checked once it's answered
        self.sync_conditions();
        let silent = match reply.stop {
            // Forgotten, and what it changed with it: answered with silence
            StopReason::Refusal => {
                self.unheard.splice(0..0, told.untold());
                true
            }
            stop => {
                // Every later turn would end the same way: the next one starts over
                if stop == StopReason::ContextWindowExceeded {
                    self.new_session = true;
                }
                self.apply(changes, &batch.fired);
                // Empty: it ended its turn with nothing to say (a cut-off one went above)
                reply.text.contains(SILENCE) || reply.text.trim().is_empty()
            }
        };
        // Nothing plays, not even a tone
        if silent {
            self.notice(t!("engineer.nothing_to_report", what = what));
            self.schedule.resolved(&batch.fired);
            self.sync_conditions();
            return;
        }

        let mut detail = tokens_detail(&reply);
        let incomplete = match reply.stop {
            StopReason::MaxTokens => {
                detail = format!("{detail} | {}", t!("engineer.detail_cut_off"));
                true
            }
            StopReason::ContextWindowExceeded => {
                detail = format!("{detail} | {}", t!("engineer.detail_full"));
                true
            }
            StopReason::EndTurn
            | StopReason::StopSequence
            | StopReason::Refusal
            | StopReason::PlanLimit
            | StopReason::HardLimit => false,
        };
        self.notice(t!("engineer.scheduled", what = what));
        self.reply(reply.text.clone(), Some(detail));
        let answer = ScheduledAnswer {
            text: reply.text,
            fired: batch.fired,
            conversation: self.session.as_ref().map(Conversation::of),
            entry: Some(self.chat.len() - 1),
        };
        self.speak_scheduled(rt, config, synth, answer, lang, incomplete);
    }

    /// Called every frame: answers come in, are synthesized and played. `sim`: the running
    /// simulator, if any, for the questions a turn left over.
    pub fn update(
        &mut self,
        rt: &Handle,
        mut sim: Option<&mut Sim>,
        config: &Config,
        synth: &mut Synthesizer,
        speaker: Option<&AudioDevice>,
        spotter_busy: bool,
    ) {
        self.languages.update(rt, config.get().voices());
        // The game stopped: the conversation lets go of the database, so the plugin can delete it
        if sim.is_none() {
            self.proactive_lease = None;
        }
        if sim.is_none() && self.session.is_some() {
            let tone = self.interruption_owes_tone();
            let turn = self.turn.take();
            let interrupted = turn.is_some();
            if let Some(turn) = turn {
                self.abort(turn.task);
            }
            self.drop_session(rt);
            self.notice(t!("engineer.sim_stopped"));
            // The recording goes with the game
            self.clear_requests();
            if interrupted {
                // What it was saying goes with the turn, which the conversation forgot
                self.clear_line();
                if tone {
                    self.no_beep();
                }
            }
        }
        // Bono Cloud's no longer picked (or the game stopped): the lease isn't needed until asked
        // again
        if (sim.is_none() || !matches!(config.get().model.provider(), ModelProvider::BonoCloud))
            && let Some((_, lease)) = &self.cloud_lease
        {
            lease.end_on(rt);
        }

        // The game stopped: its race's proactive call isn't said
        if sim.is_none() {
            if let Some(outcome) = self.scheduler.drop_proactive() {
                self.report(outcome);
            }
            self.drop_waiting_calls(|_, _| true);
        }

        // Before a turn's changes are applied, at the newest progress
        self.follow_progress();
        self.follow_race(rt, sim.as_deref(), config, synth);
        self.follow_cloud_lease(rt, sim.is_some(), config);
        // Strategy calls were turned off: drop any parked proactive call. Signing out does NOT
        // stop the local deterministic strategy controller (it falls back to local i18n speech).
        if !*config.get().strategy_calls() {
            if let Some(outcome) = self.scheduler.drop_proactive() {
                self.report(outcome);
            }
            self.drop_waiting_calls(|_, _| true);
        }
        self.follow_commentary(rt, sim.as_deref(), config, synth);

        if let Some(turn) = &mut self.turn {
            turn.write_into(&mut self.chat);

            if let Some(result) = turn.task.update(rt)
                && let Some(mut turn) = self.turn.take()
            {
                // What it wrote just before it ended
                turn.write_into(&mut self.chat);
                // Questions the turn missed (it was writing its final text) are asked next, as
                // any question is. A failed or refused turn was forgotten, and they go with it:
                // they may build on its question
                let missed = match &result {
                    Ok((reply, ..)) if reply.stop != StopReason::Refusal => turn.steer.take(),
                    Ok(_) | Err(_) => Vec::new(),
                };
                // Those, the last asked, get their own turn's tone
                if let Some(asked_since) = &mut turn.toned {
                    *asked_since = asked_since.saturating_sub(missed.len());
                }
                let (lang, released) = turn.steered.unwrap_or_default();
                match result {
                    // The conversation kept the exchange: what it changed counts
                    Ok((reply, changes, acknowledgement)) if reply.stop != StopReason::Refusal => {
                        // The model's reachable: a scheduled turn failing next is another outage
                        self.scheduled_failing = false;
                        self.answer(rt, config, synth, reply, acknowledgement, turn);
                        self.apply(changes, &[]);
                    }
                    // Forgotten, and what it changed with it
                    Ok((reply, _, acknowledgement)) => {
                        self.scheduled_failing = false;
                        self.unheard.splice(0..0, turn.told.untold());
                        self.answer(rt, config, synth, reply, acknowledgement, turn);
                    }
                    Err(e) => {
                        self.unheard.splice(0..0, turn.told.untold());
                        if let Some(entry) = turn.entry {
                            self.chat[entry].detail = Some(t!("engineer.detail_cut_off").into());
                        }
                        self.notice(t!("engineer.error_asking", error = format!("{e:#}")));
                        // What it said before failing plays out first
                        if turn.ends_with_tone(true) {
                            self.incomplete_beep();
                        }
                    }
                }
                // Its answer has all it will have
                for playback in self.incoming.iter_mut().chain(&mut self.line) {
                    playback.writing = false;
                }
                if !missed.is_empty() {
                    let question = missed.join("\n");
                    let sim = sim.as_deref_mut();
                    self.send_question(rt, sim, config, synth, question, lang, released);
                }
            }
        }

        if let Some(scheduled) = &mut self.scheduled
            && let Some(result) = scheduled.task.update(rt)
            && let Some(scheduled) = self.scheduled.take()
        {
            self.finish_scheduled(rt, config, synth, scheduled, result);
        }
        // The account the conversation is had as signed out (or another signed in): it ends,
        // answer on its way included. After the turns that finished are taken in: the conversation
        // kept their exchanges, and the requests outlive it, so what they changed counts rather
        // than being dropped as if they never ran
        if self.session.as_ref().is_some_and(|s| !self.signed_in_as(s)) {
            let tone = self.interruption_owes_tone();
            self.stop();
            self.drop_session(rt);
            self.notice(t!("engineer.signed_out"));
            if tone {
                self.no_beep();
            }
        }
        self.run_scheduled(rt, sim, config);

        self.collect_synthesis();
        self.release_parked(spotter_busy);
        self.play(config, speaker);
        self.strategy.drain_pending_cancels(rt);
    }

    /// Shows the turn's `reply` in the chat, and sounds what its end calls for. If the app
    /// acknowledged it (see `acknowledgement`), everything the pilot heard of it is shown instead
    /// of the model's text.
    fn answer(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        reply: Reply,
        acknowledgement: Acknowledgement,
        turn: Turn,
    ) {
        log_reply(&reply);
        let mut detail = tokens_detail(&reply);
        // The model's text, unless the pilot heard something else
        let shown = acknowledgement.heard().unwrap_or(&reply.text).to_owned();

        let text = match reply.stop {
            // The exchange was forgotten, and whatever was said with it: the pilot can ask again
            StopReason::Refusal => {
                detail = format!("{detail} | {}", t!("engineer.detail_declined"));
                // Its answer stops, unheard or not, as the chat only shows "say again"
                self.drop_answers(|playback| playback.writing);
                let say_again = t!("radio.say_again": &turn.lang);
                // A voice that failed this turn would fail again, sounding a second tone
                if turn.ends_with_tone(true) {
                    self.say(rt, config, synth, say_again, turn.lang, None);
                    if self.voice(config, turn.lang).is_none() {
                        self.no_beep();
                    }
                }
                say_again.to_owned()
            }
            StopReason::MaxTokens => {
                detail = format!("{detail} | {}", t!("engineer.detail_cut_off"));
                if turn.ends_with_tone(true) {
                    self.incomplete_beep();
                }
                shown
            }
            // Every later question would end the same way: the next one starts over
            StopReason::ContextWindowExceeded => {
                self.new_session = true;
                detail = format!("{detail} | {}", t!("engineer.detail_full"));
                if turn.ends_with_tone(true) {
                    self.incomplete_beep();
                }
                shown
            }
            // Its speech may still fail after this, sounding the tone: it's the one tone then. Bono
            // Cloud's limits end with the radio line saying why there's no answer: that's its
            // answer
            StopReason::EndTurn
            | StopReason::StopSequence
            | StopReason::PlanLimit
            | StopReason::HardLimit => {
                // Nothing answered: the model wrote nothing, or nothing after its last query (what
                // came before acknowledged)
                let answered = !reply.text.trim().is_empty() && !acknowledgement.unanswered();
                // After what's still on its way (the acknowledgement, or nothing at all)
                if turn.ends_with_tone(!answered) {
                    self.incomplete_beep();
                }
                shown
            }
        };

        match turn.entry {
            Some(entry) => {
                self.chat[entry].text = text;
                self.chat[entry].detail = Some(detail);
            }
            None if !text.trim().is_empty() => self.reply(text, Some(detail)),
            None => {}
        }
    }

    /// Speaks `text` in `lang` (see [`Self::voice`]), synthesized in one piece and added to the
    /// line: nothing without any voice. `timeline`: the question it answers, if any.
    fn say(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        text: &str,
        lang: ArrayStr<2>,
        timeline: Option<Arc<Timeline>>,
    ) {
        let Some(lang) = self.voice(config, lang) else {
            return;
        };
        let effects = config.get().synth_effects();
        let speech = synth.synthesize_output(rt, lang, text.to_owned(), effects);
        let mut playback = Playback::new(speech, true);
        playback.timeline = timeline;
        self.queue(playback);
    }

    /// The language `lang` is spoken in: itself with a voice for it, or else the one the pilot
    /// last asked in, the app's, or any with a voice. `None` without any voice.
    pub fn voice(&self, config: &Config, lang: ArrayStr<2>) -> Option<ArrayStr<2>> {
        let config = config.get();
        let voices = config.voices();
        let app = ArrayStr::from_str(config.locale().split('-').next().unwrap_or_default());
        [Some(lang), self.last_lang, app]
            .into_iter()
            .flatten()
            .find(|lang| voices.contains_key(lang))
            .or_else(|| voices.keys().next().copied())
    }

    /// Starts an answer to speak what's pushed on the returned input (in `lang`, see
    /// [`Self::voice`], as returned), written by the pilot turn starting: it joins the line once
    /// its first sentence is synthesized. `timeline`: the question it answers. `None` without
    /// any voice.
    fn speak(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        lang: ArrayStr<2>,
        timeline: Option<Arc<Timeline>>,
    ) -> Option<(ArrayStr<2>, SpeechInput)> {
        let lang = self.voice(config, lang)?;
        let effects = config.get().synth_effects();

        let (input, speech) = synth.stream(rt, lang, effects);
        let mut playback = Playback::new(speech, false);
        playback.writing = true;
        playback.timeline = timeline;
        self.queue(playback);
        Some((lang, input))
    }

    /// Answers whose first piece of speech is ready join the back of the line, in the order
    /// they were queued. One that ends without saying anything never joins it.
    fn admit(&mut self, gain: f32) {
        let mut i = 0;
        while i < self.incoming.len() {
            match self.incoming[i].pull(gain) {
                Poll::Pending => i += 1,
                Poll::Ready(Some(Ok(()))) => {
                    let playback = self.incoming.remove(i);
                    self.line.push_back(playback);
                }
                // No tone for a scheduled answer: the pilot didn't ask
                Poll::Ready(Some(Err(e))) => {
                    let playback = self.incoming.remove(i);
                    let tone = playback.scheduled.is_none();
                    let writing = playback.writing;
                    self.left(playback);
                    self.notice(t!("engineer.error_synthesizing", error = format!("{e:#}")));
                    if tone {
                        self.no_beep();
                        // Its pilot turn ends without another
                        if writing && let Some(turn) = &mut self.turn {
                            turn.toned = Some(0);
                        }
                    }
                }
                // It said nothing
                Poll::Ready(None) => {
                    let playback = self.incoming.remove(i);
                    let tone = playback.tone_after_drain && playback.scheduled.is_none();
                    self.left(playback);
                    if tone {
                        self.no_beep();
                    }
                }
            }
        }
    }

    /// The gap: once the answer at the front has played all it has and waited on its pilot turn
    /// for more for [`GAP_AFTER`], the first complete answer behind it plays. The waiting one
    /// stays next, giving up its stream, and carries on once that's played. This is the one
    /// place an answer is moved ahead in the line, and only complete ones are, so a gap never
    /// opens another, and only the front holds a stream.
    fn fill_gap(&mut self, now: Instant) {
        let Some(front) = self.line.front_mut() else {
            return;
        };
        if !front.waiting_on_its_turn() {
            front.waiting_since = None;
            return;
        }
        if now.duration_since(*front.waiting_since.get_or_insert(now)) < GAP_AFTER {
            return;
        }
        // It's checked for staleness at the front, before it starts (see `drop_stale_front`)
        if let Some(complete) = self.line.iter().position(|playback| playback.complete) {
            self.line[0].close_stream();
            let playback = self.line.remove(complete).expect("just found");
            self.line.push_front(playback);
        }
    }

    /// Plays the line: what the answer at its front has synthesized so far.
    fn play(&mut self, config: &Config, speaker: Option<&AudioDevice>) {
        let gain = {
            let config = config.get();
            config.master_volume() * config.engineer_volume()
        };
        self.admit(gain);
        // A scheduled answer about to start may be out of date by now
        if !self.held() {
            self.drop_stale_front();
        }
        // Whichever answer is at the front waits while something else is heard (see `held`)
        self.hold_front();
        let held = self.held();
        let Some(playback) = self.line.front_mut() else {
            return;
        };

        if held {
            return;
        }
        if let Some(stream) = &playback.stream {
            playback.sentences.consumed(stream.queued_bytes().ok());
        }

        // Submit at most one sentence per frame, including when replaying. Synthesis
        // stays on its worker and a long retained answer cannot monopolize the UI.
        if !playback.done && playback.sentences.pending().is_none() {
            match playback.pull(gain) {
                // What it said before failing plays out first, and no more of it comes
                Poll::Ready(Some(Err(e))) => {
                    let writing = std::mem::take(&mut playback.writing);
                    // Not played in full
                    playback.timeline = None;
                    // No tone for a scheduled answer: the pilot didn't ask
                    if playback.scheduled.is_none() {
                        playback.tone_after_drain = true;
                        // Its pilot turn ends without another
                        if writing && let Some(turn) = &mut self.turn {
                            turn.toned = Some(0);
                        }
                    }
                    self.notice(t!("engineer.error_synthesizing", error = format!("{e:#}")));
                    return;
                }
                // Nothing more yet: what it said plays out while its turn works on the rest
                Poll::Pending if playback.writing => playback.caught_up(),
                Poll::Pending | Poll::Ready(_) => {}
            }
        }

        // The proactive call or the commentary remark whose audio this frame starts
        let (mut first_audio, mut first_remark) = (None, None);
        if let Some(speech) = playback.sentences.pending() {
            let skip = playback.sentences.skip();
            let played = match (&playback.stream, speaker) {
                (Some(stream), _) => stream.put_data_f32(&speech.samples[skip..]),
                // On whichever speaker is picked, from where it resumes
                (None, Some(speaker)) => speech.start(speaker, skip).and_then(|stream| {
                    playback.stream = Some(stream);
                    Ok(())
                }),
                (None, None) => {
                    self.cut_front();
                    // Not again for the tone that follows the answer
                    let no_speaker = t!("engineer.no_speaker");
                    if (self.chat.last()).is_none_or(|entry| entry.text != no_speaker) {
                        self.notice(no_speaker);
                    }
                    return;
                }
            };

            if let Err(e) = played {
                self.cut_front();
                self.notice(t!("engineer.error_playing", error = e));
                return;
            }
            playback.sentences.submitted();
            if !std::mem::replace(&mut playback.started, true) {
                first_audio = (playback.proactive.as_ref())
                    .map(|(call, _)| (call.id, call.candidate.text.clone()));
                first_remark = playback.remark.as_ref().map(|(remark, _)| remark.clone());
            }
            playback.flushed = false;
            playback.waiting_since = None;
            if let Some(timeline) = &playback.timeline {
                timeline.first_audio();
            }
            if playback.done && playback.sentences.pending().is_none() {
                if let Some(stream) = &playback.stream
                    && let Err(e) = stream.flush()
                {
                    log::warn!("Error flushing the resumed answer's audio: {e}");
                }
            }
        }
        if let Some((id, text)) = first_audio {
            self.proactive_played(id, text);
        }
        if let Some(remark) = first_remark {
            self.remark_played(remark);
        }
        let playback = self.line.front_mut().expect("still at the front");

        // Once SDL has played all of it, the stream can go. A speaker that stops taking audio
        // without SDL saying it was removed doesn't keep it forever, holding up the spotter's calls
        if !playback.done || playback.sentences.pending().is_some() {
            // More to come: something else may play while it waits for it
            self.fill_gap(Instant::now());
            return;
        }
        let drained = match &playback.stream {
            Some(stream) => {
                let queued = stream.queued_bytes().ok();
                playback.drain.check(queued, held, Instant::now())
            }
            None => Drained::Done,
        };
        match drained {
            Drained::Playing => {}
            Drained::Done => {
                // Not marked if none of it reached the speaker (see `Timeline::played`)
                if let Some(timeline) = &playback.timeline {
                    timeline.played();
                }
                let tone = playback.tone_after_drain;
                self.drop_front();
                // Right after the answer it belongs to; the next one starts on a later frame
                if tone {
                    self.line.push_front(Playback::tone());
                }
            }
            Drained::Stalled => {
                self.cut_front();
                self.notice(t!("engineer.speaker_stalled"));
            }
        }
    }

    /// Whether the account `session` is had as, if any, is still signed in.
    fn signed_in_as(&self, session: &Session) -> bool {
        let Some(user) = &session.user else {
            return true;
        };
        self.account
            .as_ref()
            .is_some_and(|account| match account.status() {
                Status::SignedIn(signed_in) => signed_in.id == *user,
                Status::SignedOut => false,
            })
    }

    /// Drops the answer on its way, with the questions steering it, and the whole line,
    /// stopping the one being spoken.
    fn stop(&mut self) {
        self.drop_scheduled();
        if let Some(mut turn) = self.turn.take() {
            // What it changed goes with it; what it was to be told is told next
            self.unheard.splice(0..0, turn.told.untold());
            if let Some(entry) = turn.entry {
                self.chat[entry].detail = Some(t!("engineer.detail_cut_off").into());
            }
            self.notice(t!("engineer.cancelled"));
            self.abort(turn.task);
        }
        self.clear_line();
    }

    fn reply(&mut self, text: String, detail: Option<String>) {
        self.chat.push(ChatEntry {
            speaker: Speaker::Engineer,
            text,
            detail,
        });
    }

    fn notice(&mut self, text: impl Into<String>) {
        let text = text.into();
        log::info!("{text}");
        self.chat.push(ChatEntry {
            speaker: Speaker::Notice,
            text,
            detail: None,
        });
    }

    /// A new [`SpokenTranscript`], seeded with any proactive calls or commentary remarks the pilot
    /// already heard before the first question opened a session
    #[cfg(test)]
    fn take_spoken_transcript(&mut self) -> SpokenTranscript {
        let transcript = spoken_transcript(&self.played_before_session);
        self.played_before_session.clear();
        transcript
    }

    /// A new [`SpokenTranscript`] for a session starting now, carrying the previous same-simulator
    /// session's transcript across a weekend rotation when `auto_session` is off.
    #[allow(clippy::too_many_arguments)]
    fn take_session_transcript(
        &mut self,
        sim: &'static str,
        model: &ModelConfig,
        has_pit: bool,
        corner_names: bool,
        style: EngineerStyle,
        user: Option<&str>,
        auto_session: bool,
    ) -> SpokenTranscript {
        let is_cloud = matches!(model.provider(), ModelProvider::BonoCloud);
        let mut transcript = self
            .carried_transcript
            .take()
            .filter(|c| {
                !auto_session
                    && !self.new_session
                    && c.sim == sim
                    && c.model == *model
                    && c.has_pit == has_pit
                    && c.style == style
                    && c.user.as_deref() == user
                    && (!is_cloud || c.corner_names == corner_names)
            })
            .map_or_else(
                || SpokenTranscript::new(ANSWER_EXCHANGES),
                |c| c.transcript,
            );
        for text in self.played_before_session.drain(..) {
            transcript.push_proactive_call(text);
        }
        transcript
    }

    fn start(
        &mut self,
        rt: &Handle,
        config: &Config,
        sim: &'static str,
        pool: Pool,
        tool: EngineerTool,
        pit: Option<Arc<dyn PitService>>,
    ) -> anyhow::Result<Session> {
        let schedule_tool = ScheduleTool::new(tool.clone());
        // Only for a game the engineer can change the pit menu in
        let pit_tool = pit.map(|pit| PitTool::with_lock(pit, self.pit_lock.clone()));
        let has_pit = pit_tool.is_some();
        let model = config.get().model.clone();
        let corner_names = *config.get().corner_names();
        let style = *config.get().engineer_style();
        let db = pool.database().path().to_owned();
        // Taken before the conversation: if the account signs out meanwhile, it ends next frame
        let (user, answers, tools, lease): (
            Option<String>,
            Box<dyn Answers>,
            Tools,
            Option<Lease>,
        ) = match model.provider() {
            ModelProvider::BonoCloud => {
                let user = match self.account.as_ref().map(Account::status) {
                    Some(Status::SignedIn(user)) => user.id,
                    Some(Status::SignedOut) | None => {
                        anyhow::bail!(t!("provider.bono_cloud_sign_in"))
                    }
                };
                let Some(lease) = self.cloud_lease(rt) else {
                    anyhow::bail!(t!("provider.bono_cloud_sign_in"));
                };
                // Ensure `keep_warm` is active even if the first question arrives before the
                // first progress snapshot creates `proactive_lease`.
                let reuse = self
                    .proactive_lease
                    .as_ref()
                    .is_some_and(|p| p.db == db && p.user == user);
                if !reuse {
                    self.proactive_lease = Some(ProactiveLease {
                        db: db.clone(),
                        user: user.clone(),
                        held: HeldLease::new(lease.clone(), rt),
                        weekend: self.progress.as_ref().and_then(|p| p.weekend),
                        // Seed from the current progress snapshot so a stale snapshot doesn't
                        // overwrite the turn's newer live-DB session on the next UI frame.
                        last_game: self.progress.as_ref().and_then(|p| {
                            p.session.as_ref().map(|s| (p.weekend, s.key.clone()))
                        }),
                    });
                }
                let mut tools = session_tools(&tool, &schedule_tool, pit_tool.as_ref());
                let tool_defs = answer_tools(&tool, has_pit, &mut tools);
                let prompts = build_prompts(Some(sim), has_pit, corner_names, style);
                let answers: Box<dyn Answers> = {
                    #[cfg(test)]
                    if let Some(make) = &self.answers_factory {
                        make()
                    } else {
                        Box::new(AnswerClient::new(lease.clone(), prompts, tool_defs))
                    }
                    #[cfg(not(test))]
                    Box::new(AnswerClient::new(lease.clone(), prompts, tool_defs))
                };
                (Some(user), answers, tools, Some(lease))
            }
            ModelProvider::Claude | ModelProvider::Ollama | ModelProvider::OpenAi => {
                let tools = byok_tools(&tool, &schedule_tool, pit_tool.as_ref());
                let has_strategy_engine = tool.has_strategy_engine();
                let answers: Box<dyn Answers> = {
                    #[cfg(test)]
                    if let Some(make) = &self.answers_factory {
                        make()
                    } else {
                        Box::new(ByokAnswers::new(
                            &model,
                            style,
                            has_pit,
                            has_strategy_engine,
                            self.client.clone(),
                        )?)
                    }
                    #[cfg(not(test))]
                    Box::new(ByokAnswers::new(
                        &model,
                        style,
                        has_pit,
                        has_strategy_engine,
                        self.client.clone(),
                    )?)
                };
                (None, answers, tools, None)
            }
        };

        let auto_session = *config.get().auto_session();
        let transcript = Arc::new(std::sync::Mutex::new(self.take_session_transcript(
            sim,
            &model,
            has_pit,
            corner_names,
            style,
            user.as_deref(),
            auto_session,
        )));
        log::info!("Engineer session started on {}", db.display());
        let starts = Arc::<AtomicU32>::default();
        Ok(Session {
            db,
            model,
            sim,
            has_pit,
            corner_names,
            style,
            user,
            transcript: transcript.clone(),
            state: Arc::new(Mutex::new(SessionState {
                answers,
                tools,
                lease,
                transcript,
                tool,
                schedule_tool,
                pit_tool,
                pool,
                sim,
                weekend: None,
                starts: starts.clone(),
            })),
            starts,
        })
    }

    /// The app is quitting: Bono Cloud's lease is ended, waiting for the website a moment, as
    /// nothing will be left to after.
    pub fn quit(&mut self, rt: &Handle) -> tokio::task::JoinHandle<()> {
        /// The longest the app waits on the website to quit
        const WAIT: Duration = Duration::from_secs(3);

        self.stop();
        self.schedule.clear();
        let strategy_tasks = self.strategy.reset();
        let workers_released = [("commentary", self.commentary.quit())];
        self.proactive_lease = None;
        self.cloud_access = None;
        let lease = self.cloud_lease.take().map(|(_, lease)| lease);
        let session = self.session.take();
        let tool = self.tool.take();
        let aborted = std::mem::take(&mut self.aborted);
        rt.spawn(async move {
            let ended = async {
                if let Some(lease) = &lease
                    && tokio::time::timeout(WAIT, lease.close_and_wait())
                        .await
                        .is_err()
                {
                    log::warn!("Gave up ending the Cloud session lease: it expires on its own");
                }
            };
            // Commentary's worker may hold the recording's last reference briefly as it clears
            // the mood.
            let workers = workers_released.map(async |(worker, released)| {
                if let Some(released) = released
                    && tokio::time::timeout(WAIT, released).await.is_err()
                {
                    log::warn!("Gave up waiting for the {worker} to let go of the recording");
                }
            });
            tokio::join!(ended, join_all(workers));
            // Closing the final pool reference joins SQLite workers, including an interrupted
            // snapshot's job. Keep this off both the UI and the async executor's workers, and
            // so after all aborted turns and strategy tasks holding it are gone.
            for task in strategy_tasks {
                let _ = task.await;
            }
            for task in aborted {
                task.ended().await;
            }
            let _ = tokio::task::spawn_blocking(move || drop((session, tool))).await;
        })
    }
}

/// A [`SpokenTranscript`] with only the `calls` the pilot heard before they asked anything
#[cfg(test)]
fn spoken_transcript<'a>(calls: impl IntoIterator<Item = &'a String>) -> SpokenTranscript {
    let mut transcript = SpokenTranscript::new(ANSWER_EXCHANGES);
    for text in calls {
        transcript.push_proactive_call(text.clone());
    }
    transcript
}

/// How the engineer calls corners: by number unless the pilot asked for their names
const CORNERS_BY_NUMBER: &str = "Call corners by their number (\"turn 5\"), not their name, even \
     when the track data has one, unless the pilot named the corner first. If the pilot asks \
     what a corner is called, tell them its name. Never call \"braking zone N\" a turn number \
     (in any language): say \"braking zone N\" or its sector/distance.";
const CORNERS_BY_NAME: &str = "Call corners by their name (\"Tertre Rouge\") when the track data \
     has one, and by their number (\"turn 5\") only when it doesn't. Never call \"braking zone N\" \
     a turn number (in any language): say \"braking zone N\" or its sector/distance.";

/// What the model is told when a change it made to request `id` didn't apply: the request was
/// gone by the time its reply finished.
fn missing_note(id: RequestId) -> String {
    format!(
        "[Request {id} had already ended by the time your last reply finished, so your change to \
         it didn't apply.]"
    )
}

/// What the model is told when request `id`, which it added, wasn't kept: the recording was
/// cleared (a new weekend) before its reply finished.
fn dropped_note(id: RequestId) -> String {
    format!(
        "[Request {id}, which you added, wasn't kept: the recorded data was cleared for a new \
         weekend before your last reply finished, so nothing is scheduled for it.]"
    )
}

/// What the model is told when the pit `changes` it made stand, but the conversation lost the
/// replies it made them for (they failed, were refused or were dropped).
fn lost_pit_note(changes: &[String]) -> String {
    format!(
        "[A reply of yours was lost before it finished, but what you did with the `pit` tool for \
         it stands: {}. PIT MENU NOW has what's set.]",
        changes.join("; ")
    )
}

/// How much of an unheard answer the note about it quotes, in characters.
const UNHEARD_QUOTE: usize = 80;

/// What the model is told when its scheduled answer `text` was dropped before the pilot heard
/// it, and `why`.
fn unheard_note(text: &str, why: Unsaid) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let quote = match text.char_indices().nth(UNHEARD_QUOTE) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text,
    };
    let why = match why {
        Unsaid::Stale => "it was out of date by the time the radio was free",
        Unsaid::Gone => "its request was cancelled or dropped before the radio was free",
    };
    format!(
        "[The pilot didn't hear your scheduled answer \"{quote}\": {why}, so it wasn't said. \
         Don't refer to it as said.]"
    )
}

/// What the model reads for a scheduled turn answering `batch`: that it's the engineer's own
/// turn, the requests and why each fired, and how to answer them. The notes, the time it was
/// asked, the setup outline (when shown), the telemetry snapshot, the pending requests and the
/// reply-language note follow, as for the pilot's questions (see [`SessionState::brief`]).
pub(crate) fn scheduled_message(batch: &Batch) -> String {
    let mut message = String::from(
        "[Scheduled turn: the pilot isn't speaking. Requests they made earlier have fired, and \
         you answer them now, on your own.]\n\nRequests that fired:",
    );
    for (id, instruction, made, why) in &batch.requests {
        message.push_str(&format!(
            "\n- {id}: {instruction}\n  Made {made}. Fired now: {why}."
        ));
    }
    message.push_str(&format!(
        "\n\nDon't acknowledge (no \"Copy\" or \"Checking\"): the pilot isn't waiting for you. \
         Open with the subject (\"Fuel check: ...\", \"Lap four: one minute forty two point \
         three\"), as the pilot didn't just ask. Answer each request briefly, leaving out any \
         with nothing worth saying. If none of them has anything worth saying, reply with \
         exactly {SILENCE}."
    ));
    message
}

/// How the chat names the requests that fired: each one's id and instruction.
fn what_fired<'a>(requests: impl IntoIterator<Item = (RequestId, &'a str)>) -> String {
    (requests.into_iter())
        .map(|(id, instruction)| format!("{id} {}", instruction.trim_end_matches('.')))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Logs what the model answered.
fn log_reply(reply: &Reply) {
    log::info!(
        "Engineer ({}, {:?}; {} in, {} cached, {} out): {}",
        reply.model,
        reply.stop,
        reply.usage.input_tokens + reply.usage.cache_write_tokens,
        reply.usage.cache_read_tokens,
        reply.usage.output_tokens,
        reply.text
    );
}

/// The small print under an answer: the model and the tokens it took.
fn tokens_detail(reply: &Reply) -> String {
    let usage = &reply.usage;
    t!(
        "engineer.detail_tokens",
        model = reply.model,
        input = usage.input_tokens + usage.cache_write_tokens,
        cached = usage.cache_read_tokens,
        output = usage.output_tokens
    )
}

/// How the engineer calls corners: by number unless the pilot asked for their names
pub(crate) fn corners_rule(corner_names: bool) -> &'static str {
    match corner_names {
        true => CORNERS_BY_NAME,
        false => CORNERS_BY_NUMBER,
    }
}

impl SessionState {
    /// Readies the conversation for a turn, and has its `message` answered (handing out what
    /// happens to `on_event` as it comes), with `briefing`'s notes after it. Once per turn: the
    /// `schedule` tool stages its changes from here. `steer`: where the pilot's questions asked
    /// meanwhile wait, if the turn takes them.
    ///
    /// Sends `message` as the question in `mode`, with the time it was asked, the telemetry
    /// snapshot and the pending requests, the situation, the reply language and what was said on
    /// the radio before. With the reply come any questions taken from `steer`, for the transcript.
    async fn send(
        &mut self,
        message: String,
        briefing: Briefing,
        mode: AnswerMode,
        steer: Option<Steer>,
        on_event: &mut (dyn FnMut(AnswerEvent<'_>) + Send),
    ) -> anyhow::Result<(Reply, Vec<String>)> {
        let (lang, told_lang) = (briefing.lang, briefing.told_lang);
        let started_over = self.follow_game_session(briefing.auto_session).await;
        if started_over {
            // Its notes are about the conversation that's over
            (briefing.started_over).store(true, atomic::Ordering::Relaxed);
        }
        // A new weekend clears the requests, whether or not the conversation starts over for it:
        // the briefing, taken before the engineer saw it, still has the last weekend's. The next
        // progress clears them too. Weekends' ids only grow: the requests are the last weekend's
        // only if theirs is older (the conversation's lags if its read failed)
        let (pending, pending_text) = match briefing.pending_weekend < self.weekend {
            true => (Vec::new(), NO_REQUESTS.to_owned()),
            false => (briefing.pending, briefing.pending_text),
        };
        self.schedule_tool.begin(pending, briefing.next_id);
        // Only those about this conversation as it is now: one that's started over, here or
        // since a note was made, never had what it's about
        let starts = self.starts.load(atomic::Ordering::Relaxed);
        let mut notes: String = (briefing.notes.iter())
            .filter(|note| {
                !started_over
                    && note.conversation.as_ref().is_some_and(|conversation| {
                        Weak::ptr_eq(&conversation.state, &briefing.state)
                            && conversation.starts == starts
                    })
            })
            .map(|note| format!("\n\n{}", note.text))
            .collect();
        if let Some(pit_tool) = &self.pit_tool {
            let lost = pit_tool.begin(started_over);
            if !lost.is_empty() {
                notes.push_str(&format!("\n\n{}", lost_pit_note(&lost)));
            }
        }
        let pit: Option<PitMenu> = match &self.pit_tool {
            Some(pit_tool) => pit_tool.menu().await,
            None => None,
        };
        // The notes are said once, so they go with the question, before what's sent every turn
        let message = message + &notes;
        let asked = tool::asked_at(SystemTime::now());
        let (snapshot, situation) = self.tool.answer_snapshot(pit.as_ref()).await;
        let request = AnswerRequest {
            turn_id: format!("turn-{:032x}", rand::random::<u128>()),
            mode,
            reply_language: ReplyLanguage {
                code: lang.to_string(),
                name: language::name(lang).unwrap_or_else(|| lang.to_string()),
                explicit: told_lang,
            },
            situation,
            transcript: lock(&self.transcript).for_answer(),
            question: format!("{message}\n\n{asked}"),
            snapshot: format!("{snapshot}\n\n{pending_text}"),
        };
        let reply = self
            .answers
            .answer(request, &self.tools, steer, on_event)
            .await?;
        let model = reply.model.unwrap_or_else(|| {
            match reply.route {
                Some(Route::Easy) => "Bono Cloud (easy)",
                Some(Route::Hard) => "Bono Cloud (hard)",
                None => "Bono Cloud",
            }
            .into()
        });
        let answered = Reply {
            text: reply.text,
            stop: reply.stop,
            usage: reply.usage,
            model,
        };
        Ok((answered, reply.steered))
    }

    /// Pit changes made or told in the turn stand once the conversation keeps it: after one that
    /// failed or was refused, they're told next time (a stopped one never gets here).
    fn keep(&mut self, reply: &anyhow::Result<Reply>) {
        if reply
            .as_ref()
            .is_ok_and(|reply| reply.stop != StopReason::Refusal)
            && let Some(pit_tool) = &self.pit_tool
        {
            pit_tool.keep();
        }
    }

    /// Tells the conversation which game session it's about (Bono Cloud leases it). With
    /// `auto_session`, a new weekend (the recording cleared: another track or event) starts the
    /// conversation over; the next practice, qualifying or race of the same one doesn't. Returns
    /// whether it started over.
    async fn follow_game_session(&mut self, auto_session: bool) -> bool {
        let (weekend, current) = match game_session(&self.pool, self.sim).await {
            Ok(current) => current,
            Err(e) => {
                log::warn!("Error reading the game session: {e:#}");
                return false;
            }
        };

        let mut started_over = false;
        // A recording without epochs can't tell weekends apart: the conversation carries on. A
        // clear counts even before the next session's scoring
        if let Some(weekend) = weekend {
            if auto_session && self.weekend.is_some_and(|known| known != weekend) {
                log::info!("New weekend: the engineer starts over");
                lock(&self.transcript).clear();
                self.starts.fetch_add(1, atomic::Ordering::Relaxed);
                started_over = true;
            }
            if current.is_none()
                && let Some(lease) = &self.lease
            {
                lease.clear_if_different_weekend(weekend);
            }
            self.weekend = Some(weekend);
        }
        if let Some(current) = current
            && let Some(lease) = &self.lease
        {
            lease.set_game(current);
        }
        started_over
    }
}

/// The tools a BYOK Easy session offers: simple `schedule` (no `condition`/`replace`), `pit`
/// in a game the engineer can change it in, and `adjust_strategy` when the strategy engine runs.
fn byok_tools(
    tool: &EngineerTool,
    schedule_tool: &ScheduleTool,
    pit_tool: Option<&PitTool>,
) -> Tools {
    let mut tools = Tools::default();
    tools.insert(ScheduleTool::NAME, SimpleScheduleTool(schedule_tool.clone()));
    if let Some(pit_tool) = pit_tool {
        tools.insert(PitTool::NAME, pit_tool.clone());
    }
    if tool.has_strategy_engine() {
        tools.insert(
            AdjustStrategyTool::NAME,
            tool::StintOnlyAdjustStrategyTool(AdjustStrategyTool::new(tool.clone())),
        );
    }
    tools
}

/// The tools Bono Cloud's Easy and Hard are offered (see [`build_tools`]): `score_custom_plan`
/// and `adjust_strategy` only with `tool`'s strategy engine (LMU's), their handlers added to
/// `tools`
fn answer_tools(tool: &EngineerTool, has_pit: bool, tools: &mut Tools) -> AnswerTools {
    let has_strategy_engine = tool.has_strategy_engine();
    if has_strategy_engine {
        tools.insert(ScorePlanTool::NAME, ScorePlanTool::new(tool.clone()));
        tools.insert(AdjustStrategyTool::NAME, AdjustStrategyTool::new(tool.clone()));
    }
    build_tools(has_pit, has_strategy_engine)
}

/// A conversation's tools: the engineer's, the schedule's, and the pit menu's in a game the
/// engineer can change it in.
fn session_tools(
    tool: &EngineerTool,
    schedule_tool: &ScheduleTool,
    pit_tool: Option<&PitTool>,
) -> Tools {
    let mut tools = Tools::default();
    tools.insert(EngineerTool::NAME, tool.clone());
    tools.insert(ScheduleTool::NAME, schedule_tool.clone());
    if let Some(pit_tool) = pit_tool {
        tools.insert(PitTool::NAME, pit_tool.clone());
    }
    tools
}

/// The game session in the database (its track, type and number, and how long it's scheduled to
/// last), if there's one yet, with the weekend it's in: the oldest epoch's id, `None` for
/// recordings without epochs.
async fn game_session(
    pool: &Pool,
    sim: &'static str,
) -> anyhow::Result<(Option<i64>, Option<GameSession>)> {
    let conn = pool.get().await?;
    Ok(conn
        .run(move |conn| {
            // The session and its weekend in one snapshot: a clear between them would pair the
            // old weekend's session with the new one
            let _snapshot = conn.unchecked_transaction()?;
            let epochs = conn
                .prepare_cached(
                    "SELECT 1 FROM pragma_table_list WHERE name = 'epoch' AND type = 'table'",
                )?
                .exists([])?;
            let weekend = match epochs {
                true => conn
                    .prepare_cached("SELECT min(id) FROM epoch")?
                    .query_row([], |row| row.get::<_, Option<i64>>(0))?,
                false => None,
            };
            // The active epoch's: a session just started has none until its first scoring, and
            // the epoch before's isn't the one being driven
            let epoch = bono_sim::sql::active_epoch(conn)?;
            let session = row(
                conn,
                "SELECT track, session_type, session_number, phase, session_time, time_remaining, \
                 session_end_time FROM session WHERE id >= ?1 AND session_type IS NOT NULL \
                 ORDER BY id DESC LIMIT 1",
                [epoch.session_from],
            )?
            .and_then(|s| live_session(&s))
            .map(|s| GameSession {
                key: s.key,
                sim,
                session_type: s.session_type,
                expected_minutes: s.expected_minutes,
                weekend,
            });
            Ok::<_, rusqlite::Error>((weekend, session))
        })
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{provider, sqlite::Database};
    use bono_sim::{
        recorder::{DATABASE, Recorder},
        sys::bono_session_info,
    };
    use std::num::NonZeroUsize;

    #[test]
    fn selected_reply_language_keeps_the_pilots_language_independent() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // Voice paths only stand in for installed choices; no model or audio device is needed.
        std::fs::write(
            &path,
            r#"{
            "voices": {"en": "en.onnx", "es": "es.onnx"},
            "spoken_language": "en",
            "heard_language": "es"
        }"#,
        )
        .unwrap();
        let config = runtime.block_on(Config::new(&path)).unwrap();
        let mut synth = Synthesizer::new(rt, &crate::config::RawConfig::default());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.ask_text(
            rt,
            None,
            &config,
            &mut synth,
            "¿Cuánto combustible me queda?".into(),
        );
        assert_eq!(engineer.language(&config), crate::arrstr!("es"));
        assert_eq!(
            engineer.chat.last().unwrap().text,
            t!("radio.no_telemetry": "en")
        );
        assert!(synth.inner.contains_key(&crate::arrstr!("en")));
        assert!(!synth.inner.contains_key(&crate::arrstr!("es")));

        // The engineer's output preference must not override the spotter's voice selection.
        assert_eq!(
            engineer.voice(&config, crate::arrstr!("es")),
            Some(crate::arrstr!("es"))
        );
        engineer.stop();
    }

    /// Asks each of `questions` on the radio (with the language it was heard in, if known) or in the
    /// chat (`None`), with `voices` and the app in `locale`: the language each was taken to be in.
    fn languages_asked(
        voices: &[&str],
        locale: &str,
        questions: &[(&str, Option<Option<ArrayStr<2>>>)],
    ) -> Vec<Option<ArrayStr<2>>> {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let voices = (voices.iter())
            .map(|lang| (lang.to_string(), format!("{lang}.onnx")))
            .collect::<std::collections::BTreeMap<_, _>>();
        let json = serde_json::json!({"locale": locale, "voices": voices});
        // Not `Config::new`, which would change the app's language for every test running
        let config = Config::from_raw(serde_json::from_value(json).unwrap());
        let mut synth = Synthesizer::new(rt, &crate::config::RawConfig::default());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let start = Instant::now();
        while !engineer.languages.is_ready() {
            assert!(start.elapsed() < Duration::from_secs(60));
            engineer.languages.update(rt, config.get().voices());
            std::thread::sleep(Duration::from_millis(10));
        }
        let asked = (questions.iter())
            .map(|&(text, heard)| {
                let text = text.to_owned();
                match heard {
                    Some(lang) => {
                        let released = Instant::now();
                        let heard = Heard::Question {
                            text,
                            lang,
                            released,
                        };
                        engineer.hear(rt, None, &config, &mut synth, heard);
                    }
                    None => engineer.ask_text(rt, None, &config, &mut synth, text),
                }
                engineer.last_lang
            })
            .collect();
        engineer.stop();
        asked
    }

    const FRENCH: &str = "Combien de carburant me reste-t-il et quand dois-je m'arrêter ?";
    const UNCLEAR: &str = "33?";

    #[test]
    fn an_unclear_first_question_is_in_the_apps_language_or_a_voices() {
        for how in [Some(None), None] {
            let asked = |voices: &[&str], locale| languages_asked(voices, locale, &[(UNCLEAR, how)]);
            assert_eq!(asked(&["es", "fr"], "fr"), [Some(arrstr!("fr"))]);
            assert_eq!(asked(&["en", "es"], "es-ES"), [Some(arrstr!("es"))]);
            // There's no English voice
            assert_eq!(asked(&["es", "fr"], "en"), [Some(arrstr!("es"))]);
        }
    }

    #[test]
    fn an_unclear_question_is_in_the_last_language_spoken() {
        for how in [Some(None), None] {
            assert_eq!(
                languages_asked(&["es", "fr"], "es", &[(FRENCH, Some(None)), (UNCLEAR, how)])[1],
                Some(arrstr!("fr"))
            );
        }
    }

    fn sentences(lengths: &[usize]) -> SentenceQueue {
        let mut queue = SentenceQueue::default();
        for (index, &len) in lengths.iter().enumerate() {
            queue.pieces.push_back(Speech {
                samples: vec![index as f32; len],
                sample_rate: 22050,
            });
            queue.submitted();
        }
        queue
    }

    /// What's left on the stream, in bytes, once `played` of the `total` samples on it were.
    fn left(total: usize, played: usize) -> Option<i32> {
        Some(((total - played) * size_of::<f32>()) as i32)
    }

    /// [`RESUME_BEHIND`] at the sample rate of [`sentences`].
    const BEHIND: usize = 8820;

    #[test]
    fn a_resumed_sentence_tracks_its_position() {
        let mut queue = sentences(&[22050, 22050]);
        queue.rewind(left(44100, 11025));
        let resume = 11025 - BEHIND;
        assert_eq!(queue.skip(), resume);

        // Nothing played since: not further back, whether or not it was resubmitted
        queue.rewind(Some(0));
        assert_eq!(queue.skip(), resume);
        queue.submitted();
        assert_eq!(queue.samples, 22050 - resume);
        queue.rewind(left(22050 - resume, 0));
        assert_eq!(queue.skip(), resume);

        // Measured from where it resumed, not the sentence's start
        queue.submitted();
        queue.rewind(left(22050 - resume, 13230));
        assert_eq!(queue.skip(), resume + 13230 - BEHIND);

        // Played shortly after resuming: back to its start at most
        let total = 22050 - queue.skip();
        queue.submitted();
        queue.rewind(left(total, 1));
        assert_eq!(queue.skip(), 0);
        assert_eq!(queue.pieces.len(), 2);

        // The next sentence starts in full once this one is played out
        let mut queue = sentences(&[22050]);
        queue.rewind(left(22050, 11025));
        queue.pieces.push_back(Speech {
            samples: vec![1.0; 100],
            sample_rate: 22050,
        });
        let total = 22050 - queue.skip();
        queue.submitted();
        queue.submitted();
        queue.consumed(left(total + 100, total));
        assert_eq!(queue.pieces.len(), 1);
        assert_eq!(queue.samples, 100);
        assert_eq!(queue.resume, 0);
    }

    #[test]
    fn resumes_at_a_zero_crossing_nearby() {
        let mut samples = vec![0.5; 22050];
        samples[BEHIND + 50..].fill(-0.5);
        let speech = Speech {
            samples,
            sample_rate: 22050,
        };
        // The crossing is within reach
        assert_eq!(resume_point(&speech, 2 * BEHIND), BEHIND + 50);
        // Past it: the next is too far to wait for
        assert_eq!(resume_point(&speech, 2 * BEHIND + 100), BEHIND + 100);
        // Before it, and too far
        assert_eq!(resume_point(&speech, BEHIND + 1), 1);
    }

    #[test]
    fn repeated_interruptions_preserve_unsubmitted_sentences() {
        let mut queue = sentences(&[10, 20, 30]);
        queue.rewind(Some(160)); // first sentence finished; second half spoken
        queue.submitted(); // only the second sentence has been replayed so far
        queue.rewind(Some(40));
        assert_eq!(queue.pending().unwrap().samples, vec![1.0; 20]);
        queue.submitted();
        queue.rewind(Some(0));
        assert_eq!(queue.pending().unwrap().samples, vec![2.0; 30]);
    }

    #[test]
    fn unknown_positions_retain_audio_and_empty_pieces_do_not_stick() {
        for queued in [None, Some(-1)] {
            let mut queue = sentences(&[10, 20]);
            queue.rewind(queued);
            assert_eq!(queue.pieces.len(), 2);
            assert_eq!(queue.skip(), 0);
        }

        // An unknown position restarts a sentence that was being resumed
        let mut queue = sentences(&[22050]);
        queue.rewind(left(22050, 11025));
        assert_ne!(queue.skip(), 0);
        queue.submitted();
        queue.rewind(None);
        assert_eq!(queue.skip(), 0);

        let mut queue = sentences(&[0, 10, 0]);
        queue.consumed(Some(40));
        assert_eq!(queue.pieces.len(), 2);
        queue.consumed(Some(0));
        assert!(queue.pieces.is_empty());
    }

    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn completed_speech_replays_after_spotter_hold() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        let mut sentences = sentences(&[22050, 22050]);
        let device = audio
            .open_playback_device(&sentences.pieces[0].spec())
            .unwrap();
        let stream = device
            .clone()
            .open_device_stream(Some(&sentences.pieces[0].spec()))
            .unwrap();
        stream.pause().unwrap();
        for speech in &sentences.pieces {
            stream.put_data_f32(&speech.samples).unwrap();
        }
        stream.flush().unwrap();
        // Simulate the first sentence and half of the second having drained.
        stream.clear().unwrap();
        stream
            .put_data_f32(&sentences.pieces[1].samples[11025..])
            .unwrap();
        sentences.consumed(stream.queued_bytes().ok());
        assert_eq!(sentences.pieces.len(), 1);

        let timeline = Arc::new(Timeline::new(None, Instant::now()));
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let mut playback = Playback::new(SpeechOutput::ready(Speech::no_beep(1.0)), false);
        playback.stream = Some(stream);
        playback.done = true;
        playback.timeline = Some(timeline.clone());
        playback.sentences = sentences;
        engineer.line.push_back(playback);
        engineer.hold(true);
        engineer.hold(true);
        engineer.play(&config, Some(&device));
        let playback = engineer.line.front().unwrap();
        assert!(playback.held);
        assert_eq!(playback.sentences.submitted, 0);
        let resume = 11025 - BEHIND;
        assert_eq!(playback.sentences.skip(), resume);
        assert_eq!(playback.stream.as_ref().unwrap().queued_bytes().unwrap(), 0);

        engineer.hold(false);
        assert!(!engineer.line[0].held);
        // Keep the dummy device paused while submitting, so the exact input byte count is stable.
        engineer.line[0].stream.as_ref().unwrap().pause().unwrap();
        engineer.play(&config, Some(&device));
        let playback = engineer.line.front().unwrap();
        assert_eq!(playback.sentences.submitted, 1);
        assert_eq!(
            playback.stream.as_ref().unwrap().queued_bytes().unwrap() as usize,
            (22050 - resume) * size_of::<f32>()
        );
        assert_eq!(playback.sentences.pieces[0].samples[0], 1.0);
        // A second interruption must retain the same unfinished sentence.
        engineer.hold(true);
        assert_eq!(engineer.line[0].sentences.skip(), resume);
        let pending = engineer.line[0].sentences.pending().unwrap();
        assert_eq!(pending.samples[0], 1.0);
        engineer.stop();
        assert!(!engineer.is_speaking());
        let line = timeline.to_string();
        assert!(!line.contains("first audio never"), "{line}");
        assert!(line.ends_with("played never"), "{line}");
    }

    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn an_answer_caught_up_with_its_turn_plays_out_and_opens_the_gap() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        // At another rate than the voice's: the stream resamples, holding some of its input back
        // until it's flushed
        let spec = sdl3::audio::AudioSpec {
            freq: Some(48000),
            channels: Some(1),
            format: Some(sdl3::audio::AudioFormat::f32_sys()),
        };
        let device = audio.open_playback_device(&spec).unwrap();
        let sentence = || Speech {
            samples: vec![0.0; 2205],
            sample_rate: 22050,
        };

        // It said its first sentence, and its turn is still working on the next
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let (send, mut answer) = being_written();
        answer.sentences.pieces.push_back(sentence());
        engineer.line.push_back(answer);
        let play_until = |engineer: &mut Engineer, done: fn(&Engineer) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(engineer) {
                assert!(Instant::now() < deadline, "it never played out");
                engineer.play(&config, Some(&device));
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        play_until(&mut engineer, |e| e.line[0].waiting_on_its_turn());
        assert!(engineer.line[0].flushed);

        // Its next sentence starts another stretch
        send.send(Ok(sentence())).unwrap();
        engineer.play(&config, Some(&device));
        assert!(!engineer.line[0].flushed);
        assert!(!engineer.line[0].waiting_on_its_turn());

        // Caught up again, it leaves the radio to a complete answer, and its stream with it
        engineer.line.push_back(Playback::tone());
        play_until(&mut engineer, |engineer| engineer.line[0].complete);
        assert!(engineer.line[1].writing);
        assert!(engineer.line[1].stream.is_none());

        // Back at the front, its next sentence opens another
        play_until(&mut engineer, |engineer| engineer.line.len() == 1);
        send.send(Ok(sentence())).unwrap();
        engineer.play(&config, Some(&device));
        assert!(engineer.line[0].stream.is_some());
        assert_eq!(engineer.line[0].sentences.submitted, 1);
    }

    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn a_removed_speaker_stops_only_the_answer_playing_on_it() {
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        let spec = piece().spec();
        let device = audio.open_playback_device(&spec).unwrap();
        let stream = || device.clone().open_device_stream(Some(&spec)).unwrap();
        let on = |playback: &Playback| {
            let stream = playback.stream.as_ref().unwrap();
            stream.device_id().unwrap().id().0
        };
        let notices = |engineer: &Engineer| {
            (engineer.chat.iter())
                .filter(|e| {
                    e.speaker == Speaker::Notice && e.text == t!("engineer.speaker_removed")
                })
                .count()
        };
        // An answer that said its first sentence and waits on its turn for more, with an answer
        // ready behind it (on a stream of its own: SDL removes each logical device)
        let line = || {
            let (send, mut waiting) = being_written();
            waiting.stream = Some(stream());
            let mut behind = Playback::tone();
            behind.stream = Some(stream());
            let ids = (on(&waiting), on(&behind));
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            engineer.line.extend([waiting, behind]);
            (send, engineer, ids)
        };

        // Nothing is playing on the speaker: the waiting answer keeps its place
        let (_send, mut engineer, (waiting_on, _)) = line();
        engineer.speaker_removed(waiting_on, false);
        assert_eq!(engineer.line.len(), 2);
        assert!(engineer.line[0].writing);
        assert!(engineer.line[0].stream.is_none());
        assert_eq!(notices(&engineer), 1);

        // The answer behind plays in its gap: whichever goes first, only that one stops
        for gap_first in [true, false] {
            let (_send, mut engineer, (waiting_on, gap_on)) = line();
            let now = Instant::now();
            engineer.fill_gap(now);
            engineer.fill_gap(now + GAP_AFTER);
            assert!(engineer.line[0].complete);
            assert!(engineer.line[1].stream.is_none());
            let order = match gap_first {
                true => [gap_on, waiting_on],
                false => [waiting_on, gap_on],
            };
            for which in order {
                engineer.speaker_removed(which, false);
            }
            assert_eq!(engineer.line.len(), 1, "gap first: {gap_first}");
            assert!(engineer.line[0].writing, "gap first: {gap_first}");
            assert_eq!(notices(&engineer), 1, "gap first: {gap_first}");
        }
    }

    #[test]
    fn a_refused_answer_is_replaced_by_say_again() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // The voice's path only stands in for an installed one: nothing is synthesized
        std::fs::write(&path, r#"{"voices": {"en": "en.onnx"}}"#).unwrap();
        let config = runtime.block_on(Config::new(&path)).unwrap();
        let mut synth = Synthesizer::new(rt, &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);

        // Whether it has spoken yet or not
        for spoken in [true, false] {
            engineer.stop();
            let (_send, answer) = being_written();
            match spoken {
                true => engineer.line.push_back(answer),
                false => engineer.queue(answer),
            }
            let (_, text) = mpsc::unbounded_channel();
            engineer.answer(
                rt,
                &config,
                &mut synth,
                Reply {
                    text: "Partial".into(),
                    stop: StopReason::Refusal,
                    usage: Default::default(),
                    model: "test".into(),
                },
                Acknowledgement::new(),
                Turn {
                    task: Task::spawn(std::future::pending()),
                    lang: arrstr!("en"),
                    text,
                    entry: None,
                    steer: Steer::default(),
                    steered: None,
                    told: Told::default(),
                    toned: None,
                    cut: false,
                },
            );
            assert!(engineer.line.is_empty(), "spoken: {spoken}");
            assert_eq!(engineer.incoming.len(), 1, "spoken: {spoken}");
            assert!(engineer.incoming[0].complete, "spoken: {spoken}");
            let reply = engineer.chat.last().unwrap();
            assert_eq!(reply.text, t!("radio.say_again": "en"));
        }
    }

    /// A piece of speech, standing in for a synthesized sentence.
    fn piece() -> Speech {
        Speech {
            samples: vec![0.25, -0.25],
            sample_rate: 22050,
        }
    }

    /// A pilot answer whose turn is still running and that has nothing to play yet: the sender
    /// keeps its speech open.
    fn being_written() -> (mpsc::UnboundedSender<anyhow::Result<Speech>>, Playback) {
        let (send, speech) = SpeechOutput::channel();
        let mut playback = Playback::new(speech, false);
        playback.writing = true;
        (send, playback)
    }

    #[test]
    fn answers_join_the_line_when_their_first_piece_is_ready() {
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let (send, speech) = SpeechOutput::channel();
        engineer.queue(Playback::new(speech, false));
        engineer.queue(Playback::tone());
        engineer.admit(1.0);
        // The tone was ready: it doesn't wait behind an answer still being thought about
        assert_eq!(engineer.line.len(), 1);
        assert!(engineer.line[0].complete);
        assert_eq!(engineer.incoming.len(), 1);
        assert!(engineer.is_speaking());

        send.send(Ok(piece())).unwrap();
        engineer.admit(1.0);
        assert!(engineer.incoming.is_empty());
        assert_eq!(engineer.line.len(), 2);
        let answer = &engineer.line[1];
        assert!(!answer.complete);
        // Its first piece is kept, to play
        assert_eq!(answer.sentences.pending().unwrap().samples, piece().samples);
    }

    #[test]
    fn an_answer_waits_for_the_talk_beep() {
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.line.push_back(Playback::tone());
        engineer.talk(true);
        // The closing beep starts as the pilot stops talking
        engineer.beep(true);
        engineer.talk(false);
        assert!(engineer.line[0].held);
        // What was said is waited for from then, not from the beep's end
        assert!(engineer.hearing.is_some());
        engineer.beep(false);
        assert!(!engineer.line[0].held);
    }

    #[test]
    fn an_error_lets_the_answer_finish_before_the_tone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let dir = tempfile::tempdir().unwrap();
        let config = rt
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(rt, &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);

        // The turn has spoken, and fails before it's done
        let (send, answer) = being_written();
        engineer.line.push_back(answer);
        let (_chat, text) = mpsc::unbounded_channel();
        engineer.turn = Some(Turn {
            task: Task::spawn(async { Err(anyhow::anyhow!("connection lost")) }),
            lang: arrstr!("en"),
            text,
            entry: None,
            steer: Steer::default(),
            steered: None,
            told: Told::default(),
            toned: None,
            cut: false,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while engineer.is_thinking() {
            assert!(Instant::now() < deadline, "the turn never ended");
            std::thread::sleep(Duration::from_millis(1));
            engineer.update(rt, None, &config, &mut synth, None, false);
        }
        assert_eq!(engineer.line.len(), 1);
        assert!(!engineer.line[0].writing);
        assert!(engineer.incoming.is_empty());
        let notices = (engineer.chat.iter())
            .filter(|e| e.speaker == Speaker::Notice)
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>();
        assert!(notices.iter().any(|text| text.contains("connection lost")));
        assert!(!notices.contains(&t!("engineer.cancelled")));

        // What it said plays out, then the tone
        drop(send);
        engineer.play(&config, None);
        assert_eq!(engineer.line.len(), 1);
        let tone = &mut engineer.line[0];
        assert!(tone.complete);
        let Poll::Ready(Some(Ok(tone))) = tone.speech.try_next() else {
            panic!("the tone must follow the answer");
        };
        assert_eq!(tone.samples, Speech::no_beep(1.0).samples);
    }

    #[test]
    fn incomplete_answers_preserve_speech_before_the_tone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let dir = tempfile::tempdir().unwrap();
        let config = rt
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(rt, &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);

        for stop in [StopReason::MaxTokens, StopReason::ContextWindowExceeded] {
            // Stand in for synthesized speech without loading a voice or opening a device.
            let mut answer = Playback::new(SpeechOutput::ready(piece()), false);
            answer.writing = true;
            engineer.line.push_back(answer);
            let (_, text) = mpsc::unbounded_channel();
            engineer.answer(
                rt,
                &config,
                &mut synth,
                Reply {
                    text: "Partial answer".into(),
                    stop,
                    usage: Default::default(),
                    model: "test".into(),
                },
                Acknowledgement::new(),
                Turn {
                    task: Task::spawn(std::future::pending()),
                    lang: arrstr!("en"),
                    text,
                    entry: None,
                    steer: Steer::default(),
                    steered: None,
                    told: Told::default(),
                    toned: None,
                    cut: false,
                },
            );
            assert_eq!(engineer.line.len(), 1, "{stop:?}");
            assert!(engineer.incoming.is_empty(), "{stop:?}");
            let playback = &mut engineer.line[0];
            assert!(playback.tone_after_drain, "{stop:?}");
            assert!(!playback.done);
            let Poll::Ready(Some(Ok(speech))) = playback.speech.try_next() else {
                panic!("the answer's speech must be preserved");
            };
            assert_eq!(speech.samples, [0.25, -0.25]);
            assert_eq!(speech.sample_rate, 22050);

            // With the speech consumed and no device queue left, playback has drained.
            engineer.play(&config, None);
            assert_eq!(engineer.line.len(), 1, "tone follows the answer");
            let playback = &mut engineer.line[0];
            assert!(playback.complete);
            assert!(!playback.tone_after_drain);
            let Poll::Ready(Some(Ok(tone))) = playback.speech.try_next() else {
                panic!("failure tone must be ready after the answer drains");
            };
            assert_eq!(tone.samples, Speech::no_beep(1.0).samples);
            engineer.play(&config, None);
            assert!(!engineer.is_speaking(), "tone must only play once");
        }
    }

    #[test]
    fn incomplete_answers_play_a_tone_without_a_voice() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let dir = tempfile::tempdir().unwrap();
        let config = rt
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(rt, &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);

        let silent = Acknowledgement::new;
        // The app acknowledged
        let fired = || {
            let mut acknowledgement = Acknowledgement::new();
            acknowledgement.fire("Copiado, lo miro.");
            acknowledgement
        };
        // Then the model did, looked something up and wrote `after`
        let queried = |mut acknowledgement: Acknowledgement, after: &str| {
            acknowledgement.text("Copio.\n\n");
            acknowledgement.tools(true);
            acknowledgement.text(after);
            acknowledgement
        };
        for (stop, text, acknowledgement, tone) in [
            (StopReason::MaxTokens, "Partial answer", silent(), true),
            (StopReason::ContextWindowExceeded, "Partial answer", silent(), true),
            (StopReason::Refusal, "", silent(), true),
            (StopReason::EndTurn, "", silent(), true),
            // The app acknowledged, and the model said nothing after it
            (StopReason::EndTurn, "", fired(), true),
            // Nor after its own acknowledgement, dropped
            (StopReason::EndTurn, "Copio.\n\n", queried(fired(), ""), true),
            (StopReason::EndTurn, "Copio.\n\nBien.", queried(fired(), "Bien."), false),
            // The app didn't: only the model's acknowledgement was heard
            (StopReason::EndTurn, "Copio.\n\n", queried(silent(), ""), true),
            (StopReason::StopSequence, "Copio.\n\n", queried(silent(), ""), true),
            (StopReason::EndTurn, "Copio.\n\nBien.", queried(silent(), "Bien."), false),
            (StopReason::EndTurn, "Complete answer", silent(), false),
            (StopReason::StopSequence, "Complete answer", silent(), false),
            // Bono Cloud's limits answer with the radio line saying why
            (StopReason::PlanLimit, t!("radio.plan_limit": "en"), silent(), false),
            (StopReason::HardLimit, t!("radio.hard_limit": "en"), silent(), false),
        ] {
            engineer.stop();
            let (_, receiver) = mpsc::unbounded_channel();
            let turn = Turn {
                task: Task::spawn(std::future::pending()),
                lang: arrstr!("en"),
                text: receiver,
                entry: None,
                steer: Steer::default(),
                steered: None,
                told: Told::default(),
                toned: None,
                cut: false,
            };
            engineer.answer(
                rt,
                &config,
                &mut synth,
                Reply {
                    text: text.into(),
                    stop,
                    usage: Default::default(),
                    model: "test".into(),
                },
                acknowledgement,
                turn,
            );
            assert!(engineer.line.is_empty(), "{stop:?}");
            assert_eq!(engineer.incoming.len(), usize::from(tone), "{stop:?}");
            if let Some(playback) = engineer.incoming.first_mut() {
                assert!(playback.complete);
                let Poll::Ready(Some(Ok(speech))) = playback.speech.try_next() else {
                    panic!("failure tone must be ready without speech synthesis");
                };
                assert!(speech.samples.iter().any(|sample| *sample != 0.0));
            }
        }
        assert!(engineer.new_session);
    }

    #[test]
    fn failed_speech_and_an_empty_answer_sound_one_tone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();
        let dir = tempfile::tempdir().unwrap();
        let config = rt
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(rt, &config.get());

        // The speech fails while the turn runs (as without a voice), or after it ended
        for fails_first in [true, false] {
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            let (speech, output) = SpeechOutput::channel();
            let mut answer = Playback::new(output, false);
            answer.writing = true;
            engineer.queue(answer);
            let (_, text) = mpsc::unbounded_channel();
            engineer.turn = Some(Turn {
                task: Task::spawn(std::future::pending()),
                lang: arrstr!("en"),
                text,
                entry: None,
                steer: Steer::default(),
                steered: None,
                told: Told::default(),
                toned: None,
                cut: false,
            });
            if fails_first {
                speech.send(Err(anyhow::anyhow!("no voice"))).unwrap();
                engineer.admit(1.0);
            }
            let turn = engineer.turn.take().unwrap();
            engineer.answer(
                rt,
                &config,
                &mut synth,
                Reply {
                    text: String::new(),
                    stop: StopReason::EndTurn,
                    usage: Default::default(),
                    model: "test".into(),
                },
                Acknowledgement::new(),
                turn,
            );
            for playback in engineer.incoming.iter_mut().chain(&mut engineer.line) {
                playback.writing = false;
            }
            if !fails_first {
                speech.send(Err(anyhow::anyhow!("no voice"))).unwrap();
                engineer.admit(1.0);
            }
            let waiting = engineer.incoming.len() + engineer.line.len();
            assert_eq!(waiting, 1, "one tone (fails first: {fails_first})");
            assert!(engineer.line[0].complete);
        }

        // A refused answer's "say again" isn't tried with a voice that just failed
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let (speech, output) = SpeechOutput::channel();
        let mut answer = Playback::new(output, false);
        answer.writing = true;
        engineer.queue(answer);
        let (_, text) = mpsc::unbounded_channel();
        engineer.turn = Some(Turn {
            task: Task::spawn(std::future::pending()),
            lang: arrstr!("en"),
            text,
            entry: None,
            steer: Steer::default(),
            steered: None,
            told: Told::default(),
            toned: None,
            cut: false,
        });
        speech.send(Err(anyhow::anyhow!("no voice"))).unwrap();
        engineer.admit(1.0);
        let turn = engineer.turn.take().unwrap();
        engineer.answer(
            rt,
            &config,
            &mut synth,
            Reply {
                text: String::new(),
                stop: StopReason::Refusal,
                usage: Default::default(),
                model: "test".into(),
            },
            Acknowledgement::new(),
            turn,
        );
        let waiting = engineer.incoming.len() + engineer.line.len();
        assert_eq!(waiting, 1, "one tone for a refused answer");
    }

    /// A typed question answered the way the app does it: `ask_text`, then `update` every frame
    /// until the answer is in. Needs `ANTHROPIC_API_KEY` and `EVAL_DB` (a recorded race).
    /// `EVAL_LANG` (e.g. `it`) asks them as if heard on the radio in that language instead: with
    /// no voices installed, typed questions aren't told apart.
    #[test]
    #[ignore]
    fn answers_like_the_app() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle();

        let db = PathBuf::from(std::env::var("EVAL_DB").expect("EVAL_DB isn't set"));
        // As the LMU simulator opens it
        let pool = Pool::new(
            Database::read_only(Arc::new(db)),
            NonZeroUsize::new(2).unwrap(),
            NonZeroUsize::new(4).unwrap(),
        );
        let mut sim = crate::sim::recording(pool);

        let dir = tempfile::tempdir().unwrap();
        let config = rt
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(rt, &config.get());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();
        let mut engineer = Engineer::new(client, None);

        let questions = std::env::var("EVAL_QUESTIONS")
            .unwrap_or_else(|_| "how are the tyres?|where am I losing time?".into());
        let lang = std::env::var("EVAL_LANG")
            .ok()
            .map(|lang| ArrayStr::from_str(&lang).expect("EVAL_LANG isn't a language code"));
        for question in questions.split('|') {
            let start = std::time::Instant::now();
            let (running, asked) = (Some(&mut *sim), question.to_owned());
            match lang {
                Some(lang) => {
                    engineer.ask(rt, running, &config, &mut synth, asked, Some(lang), None)
                }
                None => engineer.ask_text(rt, running, &config, &mut synth, asked),
            }
            while engineer.is_thinking() {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(120),
                    "stuck on {question:?}"
                );
                engineer.update(rt, Some(&mut *sim), &config, &mut synth, None, false);
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
            println!("{question:?} answered in {:.1?}", start.elapsed());
        }

        for entry in engineer.chat() {
            println!("{:?}: {} {:?}", entry.speaker, entry.text, entry.detail);
        }
    }

    fn session(kind: &str, number: i64) -> bono_session_info {
        let mut session = bono_session_info::default();
        session.track = Some("Circuit de la Sarthe".to_owned()).into();
        session.session_type = Some(kind.to_owned()).into();
        session.session_number = Some(number).into();
        session
    }

    /// An [`Answers`] client for lifecycle tests that never send a turn.
    struct IdleAnswers;

    impl Answers for IdleAnswers {
        fn answer<'a>(
            &'a mut self,
            _: AnswerRequest,
            _: &'a Tools,
            _: Option<Steer>,
            _: &'a mut (dyn FnMut(AnswerEvent<'_>) + Send),
        ) -> futures::future::BoxFuture<'a, anyhow::Result<answer::client::AnswerReply>> {
            unimplemented!()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follows_the_recording_before_any_question() {
        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = |name: &str| {
            Pool::new(
                Database::read_only(Arc::new(dir.path().join(name))),
                one,
                one,
            )
        };
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        assert!(engineer.tool.is_none());

        // No simulator yet
        engineer.follow_recording(&rt, None, true);
        assert!(engineer.tool.is_none());

        // Opened mid-session, or the game's just started: followed with no question asked
        let mut sim = crate::sim::recording(pool("a.db"));
        engineer.follow_recording(&rt, Some(&mut *sim), true);
        let first = engineer.tool.clone().expect("following the recording");
        assert!(engineer.session.is_none());

        // Frame after frame, and for a conversation, it's the same one: what it's read is kept
        engineer.follow_recording(&rt, Some(&mut *sim), true);
        assert!(engineer.tool.as_ref().unwrap().is_same(&first));
        let same = pool("a.db");
        assert!(
            engineer
                .tool_for(&rt, sim.id(), &same, None)
                .is_same(&first)
        );

        // Another simulator on the same recording: another tool scoped to that simulator
        let rescoped = engineer.tool_for(&rt, "lmu", &same, None);
        assert!(!rescoped.is_same(&first));
        assert_eq!(rescoped.sim(), Some("lmu"));

        // Another recording: another tool
        let other = engineer.tool_for(&rt, "lmu", &pool("b.db"), None);
        assert!(!other.is_same(&rescoped));

        // The simulator gone: it lets go
        engineer.follow_recording(&rt, None, true);
        assert!(engineer.tool.is_none());
    }

    /// LMU's tool runs the strategy engine: its Hard (never its Easy) is offered
    /// `score_custom_plan`, which runs on it. Other sims' have none
    #[tokio::test(flavor = "multi_thread")]
    async fn v2_score_custom_plan_offered_to_hard_only_with_the_strategy_engine() {
        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("a.db"))),
            one,
            one,
        );
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        for (sim, offered) in [("lmu", true), ("iracing", false), ("rrre", false)] {
            let tool = engineer.tool_for(&rt, sim, &pool, None);
            assert_eq!(tool.has_strategy_engine(), offered, "{sim}");
            let mut tools = Tools::default();
            let answer = answer_tools(&tool, false, &mut tools);
            let offers = |defs: &[answer::prompt::ToolDef]| {
                defs.iter().any(|def| def.name == ScorePlanTool::NAME)
            };
            assert!(!offers(&answer.easy), "{sim}");
            assert_eq!(offers(&answer.hard), offered, "{sim}");
            let runs = tools.names().any(|name| name == ScorePlanTool::NAME);
            assert_eq!(runs, offered, "{sim}");
            if offered {
                // Before a race search, it says so rather than failing
                let error = tools
                    .handle(
                        ScorePlanTool::NAME,
                        &serde_json::json!({"plan": "stay_out"}),
                    )
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("no race search yet"), "{error}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follow_session_restarts_when_sim_or_pit_availability_changes() {
        struct NoMenu;
        impl PitService for NoMenu {
            fn read(&self) -> anyhow::Result<PitMenu> {
                anyhow::bail!("no game")
            }
            fn write(&self, _: &PitMenu, _: &crate::sim::pit::Resolved) -> anyhow::Result<()> {
                anyhow::bail!("no game")
            }
        }

        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, r#"{"model": {"provider": "ollama"}}"#).unwrap();
        let config = Config::new(&config_path).await.unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("a.db"))),
            one,
            one,
        );

        let created = Arc::new(AtomicU32::new(0));
        let created_in = created.clone();
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.answers_factory = Some(Box::new(move || {
            created_in.fetch_add(1, atomic::Ordering::SeqCst);
            Box::new(IdleAnswers)
        }));

        // Initial session on lmu without pit
        engineer
            .follow_session(&rt, &config, "lmu", pool.clone(), None)
            .unwrap();
        assert_eq!(created.load(atomic::Ordering::SeqCst), 1);
        let s1 = engineer.session.as_ref().unwrap().state.clone();

        // Same db, sim, and pit availability reuses the session
        engineer
            .follow_session(&rt, &config, "lmu", pool.clone(), None)
            .unwrap();
        assert_eq!(created.load(atomic::Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&engineer.session.as_ref().unwrap().state, &s1));

        // Changing sim on the same db restarts the session
        engineer
            .follow_session(&rt, &config, "iracing", pool.clone(), None)
            .unwrap();
        assert_eq!(created.load(atomic::Ordering::SeqCst), 2);
        let s2 = engineer.session.as_ref().unwrap().state.clone();
        assert!(!Arc::ptr_eq(&s2, &s1));

        // Enabling pit availability on the same db & sim restarts the session
        let pit: Arc<dyn PitService> = Arc::new(NoMenu);
        engineer
            .follow_session(&rt, &config, "iracing", pool.clone(), Some(pit.clone()))
            .unwrap();
        assert_eq!(created.load(atomic::Ordering::SeqCst), 3);
        let s3 = engineer.session.as_ref().unwrap().state.clone();
        assert!(!Arc::ptr_eq(&s3, &s2));

        // Same db, sim, and pit availability (Some) reuses the session
        engineer
            .follow_session(&rt, &config, "iracing", pool.clone(), Some(pit))
            .unwrap();
        assert_eq!(created.load(atomic::Ordering::SeqCst), 3);
        assert!(Arc::ptr_eq(&engineer.session.as_ref().unwrap().state, &s3));

        // Disabling pit availability restarts the session
        engineer
            .follow_session(&rt, &config, "iracing", pool.clone(), None)
            .unwrap();
        assert_eq!(created.load(atomic::Ordering::SeqCst), 4);
        assert!(!Arc::ptr_eq(&engineer.session.as_ref().unwrap().state, &s3));

        engineer.quit(&rt).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follow_recording_rotation_does_not_emit_sim_stopped() {
        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let pool = |name: &str| {
            let one = NonZeroUsize::new(1).unwrap();
            Pool::new(
                Database::read_only(Arc::new(dir.path().join(name))),
                one,
                one,
            )
        };
        let make_session = |db: PathBuf, tool: EngineerTool| {
            let transcript = Arc::new(std::sync::Mutex::new(SpokenTranscript::new(
                ANSWER_EXCHANGES,
            )));
            let mut tools = Tools::default();
            tools.insert(ScheduleTool::NAME, ScheduleTool::new(tool.clone()));
            Session {
                db,
                model: ModelConfig::default(),
                sim: "lmu",
                has_pit: false,
                corner_names: false,
                style: EngineerStyle::Spicy,
                user: None,
                transcript: transcript.clone(),
                state: Arc::new(tokio::sync::Mutex::new(SessionState {
                    answers: Box::new(IdleAnswers),
                    tools,
                    lease: None,
                    transcript,
                    schedule_tool: ScheduleTool::new(tool.clone()),
                    pit_tool: None,
                    tool,
                    pool: pool("a.live.db"),
                    sim: "lmu",
                    weekend: None,
                    starts: Arc::default(),
                })),
                starts: Arc::default(),
            }
        };
        let _ = rt;

        // 1. Live rotation (a.live.db -> b.live.db while simulator still running): drops session silently.
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let original = pool("a.live.db");
        let mut sim_a = crate::sim::recording(original.clone());
        engineer.follow_recording(&rt, Some(&mut *sim_a), true);
        let tool = engineer.tool.clone().unwrap();
        engineer.session = Some(make_session(
            original.database().path().to_owned(),
            tool,
        ));
        let mut sim_b = crate::sim::recording(pool("b.live.db"));
        engineer.follow_recording(&rt, Some(&mut *sim_b), true);
        assert!(engineer.session.is_none());
        assert!(
            !engineer
                .chat
                .iter()
                .any(|e| e.speaker == Speaker::Notice && e.text == t!("engineer.sim_stopped")),
            "live rotation should not emit engineer.sim_stopped"
        );
        engineer.quit(&rt).await.unwrap();

        // 2. Simulator stopped (recording == None): still emits engineer.sim_stopped.
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.follow_recording(&rt, Some(&mut *sim_a), true);
        let tool = engineer.tool.clone().unwrap();
        engineer.session = Some(make_session(
            original.database().path().to_owned(),
            tool,
        ));
        engineer.follow_recording(&rt, None, true);
        assert!(engineer.session.is_none());
        assert!(
            engineer
                .chat
                .iter()
                .any(|e| e.speaker == Speaker::Notice && e.text == t!("engineer.sim_stopped")),
            "stopping simulator must still emit engineer.sim_stopped"
        );
        engineer.quit(&rt).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follow_recording_rotation_clears_scheduler_and_respects_auto_session() {
        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let pool = |name: &str| {
            let one = NonZeroUsize::new(1).unwrap();
            Pool::new(
                Database::read_only(Arc::new(dir.path().join(name))),
                one,
                one,
            )
        };

        for auto_session in [false, true] {
            let json = serde_json::json!({
                "auto_session": auto_session,
                "model": { "provider": "ollama" },
            });
            let config = Config::from_raw(serde_json::from_value(json).unwrap());
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            engineer.answers_factory = Some(Box::new(|| Box::new(IdleAnswers)));

            let pool_a = pool("a.live.db");
            let mut sim_a = crate::sim::recording(pool_a.clone());
            engineer.follow_recording(&rt, Some(&mut *sim_a), auto_session);
            engineer
                .follow_session(&rt, &config, sim_a.id(), pool_a.clone(), None)
                .unwrap();
            lock(&engineer.session.as_ref().unwrap().transcript)
                .push_exchange("How are the tires?".into(), "Looking steady.".into());

            // Park stale weekend-1 proactive call, commentary remark, and clock/trouble state.
            let now = engineer.now();
            engineer
                .scheduler
                .enqueue_proactive(proactive_call(1, CallPriority::Normal), now);
            engineer.scheduler.enqueue_commentary(remark(2), now);
            engineer.pilot_asked_s = Some(3500.0);
            engineer.car_trouble_since_s = Some(3400.0);
            engineer.last_car_trouble = (true, false, false);
            engineer.pilot_asked = true;
            engineer
                .played_before_session
                .push_back("Old weekend call".into());

            // Rotate to weekend 2 on the same simulator.
            let pool_b = pool("b.live.db");
            let mut sim_b = crate::sim::recording(pool_b.clone());
            engineer.follow_recording(&rt, Some(&mut *sim_b), auto_session);

            // Stale parked speech and per-recording clock state must be cleared on rotation.
            assert!(engineer.scheduler.drop_proactive().is_none());
            assert!(engineer.scheduler.drop_commentary().is_none());
            assert_eq!(engineer.pilot_asked_s, None);
            assert_eq!(engineer.car_trouble_since_s, None);
            assert_eq!(engineer.last_car_trouble, (false, false, false));
            assert!(!engineer.pilot_asked);
            assert!(engineer.played_before_session.is_empty());
            assert!(
                engineer.outcomes.iter().any(|o| o.id == 1 && o.status == CallStatus::Dropped),
                "stale proactive call must be reported Dropped on rotation"
            );
            assert!(
                engineer.remark_outcomes.contains(&(2, CommentaryOutcome::Dropped)),
                "stale commentary remark must be reported Dropped on rotation"
            );

            // Opening the next session on b.live.db must keep the transcript iff !auto_session.
            engineer
                .follow_session(&rt, &config, sim_b.id(), pool_b.clone(), None)
                .unwrap();
            let entries = lock(&engineer.session.as_ref().unwrap().transcript).for_answer();
            assert_eq!(
                entries.is_empty(),
                auto_session,
                "auto_session={auto_session}: transcript carry mismatch: {entries:?}"
            );
            engineer.quit(&rt).await.unwrap();
        }

        // Pressing "New session" (or hitting ContextWindowExceeded) before a weekend rotation must
        // never resurrect the cleared transcript even when `auto_session` is false.
        let json = serde_json::json!({
            "auto_session": false,
            "model": { "provider": "ollama" },
        });
        let config = Config::from_raw(serde_json::from_value(json).unwrap());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.answers_factory = Some(Box::new(|| Box::new(IdleAnswers)));

        let pool_a = pool("a_cleared.live.db");
        let mut sim_a = crate::sim::recording(pool_a.clone());
        engineer.follow_recording(&rt, Some(&mut *sim_a), false);
        engineer
            .follow_session(&rt, &config, sim_a.id(), pool_a.clone(), None)
            .unwrap();
        lock(&engineer.session.as_ref().unwrap().transcript)
            .push_exchange("Old question?".into(), "Old answer.".into());
        engineer.new_session();

        let pool_b = pool("b_cleared.live.db");
        let mut sim_b = crate::sim::recording(pool_b.clone());
        engineer.follow_recording(&rt, Some(&mut *sim_b), false);
        assert!(
            engineer.carried_transcript.is_none(),
            "new_session must prevent carrying the cleared transcript across rotation"
        );
        engineer
            .follow_session(&rt, &config, sim_b.id(), pool_b.clone(), None)
            .unwrap();
        assert!(
            lock(&engineer.session.as_ref().unwrap().transcript)
                .for_answer()
                .is_empty(),
            "cleared conversation must stay empty after weekend rotation"
        );
        engineer.quit(&rt).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_aborted_turn_never_drops_the_last_hold_on_its_conversation() {
        /// An aborted turn's hold on the conversation: whether it was the last one, once the
        /// runtime dropped it (slowly, so the conversation's own drop has time to go first)
        struct Hold {
            state: Arc<Mutex<SessionState>>,
            last: Arc<AtomicBool>,
        }
        impl Drop for Hold {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(100));
                let last = Arc::strong_count(&self.state) == 1;
                self.last.store(last, atomic::Ordering::SeqCst);
            }
        }

        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(Database::read_only(Arc::new(dir.path().join("a.db"))), one, one);
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let tool = engineer.tool_for(&rt, "lmu", &pool, None);
        let transcript = Arc::new(std::sync::Mutex::new(SpokenTranscript::new(
            ANSWER_EXCHANGES,
        )));
        let state = Arc::new(Mutex::new(SessionState {
            answers: Box::new(IdleAnswers),
            tools: Tools::default(),
            lease: None,
            transcript: transcript.clone(),
            pool: pool.clone(),
            tool: tool.clone(),
            schedule_tool: ScheduleTool::new(tool),
            pit_tool: None,
            sim: "lmu",
            weekend: None,
            starts: Arc::default(),
        }));
        let gone = Arc::downgrade(&state);
        let last = Arc::new(AtomicBool::new(false));
        let hold = Hold {
            state: state.clone(),
            last: last.clone(),
        };
        engineer.session = Some(Session {
            db: pool.database().path().to_owned(),
            model: ModelConfig::default(),
            sim: "lmu",
            has_pit: false,
            corner_names: false,
            style: EngineerStyle::default(),
            user: None,
            transcript,
            state,
            starts: Arc::default(),
        });
        let (_, text) = mpsc::unbounded_channel();
        engineer.turn = Some(Turn {
            task: Task::spawn(async move {
                let _hold = hold;
                std::future::pending().await
            }),
            lang: arrstr!("en"),
            text,
            entry: None,
            steer: Steer::default(),
            steered: None,
            told: Told::default(),
            toned: None,
            cut: false,
        });

        // The game stopped
        engineer.stop();
        engineer.drop_session(&rt);
        tokio::time::timeout(Duration::from_secs(10), async {
            while gone.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the conversation was dropped");
        assert!(!last.load(atomic::Ordering::SeqCst));
        engineer.quit(&rt).await.unwrap();
    }

    /// How a [`ScriptedAnswers`]'s turn ends, once the test says.
    enum Act {
        /// It takes the questions steering it, and carries on
        TakeSteer,
        /// It calls the `schedule` tool with this input, and carries on
        Schedule(serde_json::Value),
        /// It writes this text, and carries on
        Write(&'static str),
        /// It's about to run these tools, and carries on
        Tools(&'static [&'static str]),
        /// It's about to run the `pit` tool with this action, and carries on
        Pit(&'static str),
        /// It's asked again without the calls it made, and carries on
        Unanswered,
        /// It replies without looking at them
        Reply,
        /// It replies with this text
        Say(String),
        /// It replies with this text, ending for this reason
        End(StopReason, &'static str),
        Refuse,
        /// It replies with the conversation full
        Full,
        Fail,
        /// Bono Cloud says which engineer answers (a model ignores it)
        Meta(Route, bool, Option<&'static str>),
        /// Bono Cloud acknowledges with this phrase (a model ignores it)
        Ack(&'static str),
    }

    /// What a [`ScriptedAnswers`] was asked.
    #[derive(Default)]
    struct Asked {
        /// Each turn's question, in order
        questions: Vec<String>,
        /// What each [`Act::TakeSteer`] took from its turn's steer
        steered: Vec<Vec<String>>,
        /// What each [`Act::Schedule`] call returned
        calls: Vec<Result<String, String>>,
        /// Each turn's [`AnswerRequest`], in order
        requests: Vec<AnswerRequest>,
    }

    /// Plays a scripted turn's acts as the test sends them, handing out what they say to
    /// `on_event`, until one ends it: returns why, and the reply's text.
    async fn play(
        acts: &mut mpsc::UnboundedReceiver<Act>,
        asked: &std::sync::Mutex<Asked>,
        steer: Option<&Steer>,
        tools: &Tools,
        on_event: &mut (dyn FnMut(AnswerEvent<'_>) + Send),
    ) -> anyhow::Result<(StopReason, String)> {
        Ok(loop {
            match acts.recv().await {
                Some(Act::TakeSteer) => {
                    let taken = steer.map(Steer::take).unwrap_or_default();
                    if !taken.is_empty() {
                        on_event(AnswerEvent::Unanswered);
                    }
                    asked.lock().unwrap().steered.push(taken);
                }
                Some(Act::Schedule(input)) => {
                    let result = tools.handle(ScheduleTool::NAME, &input).await;
                    let result = result.map_err(|e| format!("{e:#}"));
                    asked.lock().unwrap().calls.push(result);
                }
                Some(Act::Write(text)) => on_event(AnswerEvent::Text(text)),
                Some(Act::Tools(names)) => {
                    let input = serde_json::json!({});
                    let calls = names.iter().map(|&name| (name, &input)).collect::<Vec<_>>();
                    on_event(AnswerEvent::Tools(&calls));
                }
                Some(Act::Pit(action)) => {
                    let input = serde_json::json!({"action": action});
                    on_event(AnswerEvent::Tools(&[(PitTool::NAME, &input)]));
                }
                Some(Act::Unanswered) => on_event(AnswerEvent::Unanswered),
                Some(Act::Meta(route, escalated, wake_analyst)) => on_event(AnswerEvent::Meta {
                    route,
                    escalated,
                    wake_analyst,
                }),
                Some(Act::Ack(phrase)) => on_event(AnswerEvent::Ack(phrase)),
                Some(Act::Reply) => break (StopReason::EndTurn, "Copy.".into()),
                Some(Act::Say(text)) => break (StopReason::EndTurn, text),
                Some(Act::End(stop, text)) => break (stop, text.into()),
                Some(Act::Refuse) => break (StopReason::Refusal, "Copy.".into()),
                Some(Act::Full) => break (StopReason::ContextWindowExceeded, "Copy.".into()),
                Some(Act::Fail) | None => anyhow::bail!("scripted failure"),
            }
        })
    }

    /// The tokens each of a [`ScriptedAnswers`]'s turns says it took
    const CLOUD_USAGE: provider::Usage = provider::Usage {
        input_tokens: 1200,
        cache_write_tokens: 30,
        cache_read_tokens: 4000,
        output_tokens: 45,
    };

    /// An [`Answers`] client whose turns each wait for [`Act`]s from the test.
    struct ScriptedAnswers {
        asked: Arc<std::sync::Mutex<Asked>>,
        acts: mpsc::UnboundedReceiver<Act>,
    }

    impl Answers for ScriptedAnswers {
        fn answer<'a>(
            &'a mut self,
            request: AnswerRequest,
            tools: &'a Tools,
            steer: Option<Steer>,
            on_event: &'a mut (dyn FnMut(AnswerEvent<'_>) + Send),
        ) -> futures::future::BoxFuture<'a, anyhow::Result<answer::client::AnswerReply>> {
            {
                let mut asked = self.asked.lock().unwrap();
                asked.questions.push(request.question.clone());
                asked.requests.push(request);
            }
            Box::pin(async move {
                let before = self.asked.lock().unwrap().steered.len();
                let steer = steer.as_ref();
                let (stop, text) = play(&mut self.acts, &self.asked, steer, tools, on_event).await?;
                let steered = self.asked.lock().unwrap().steered[before..].concat();
                Ok(answer::client::AnswerReply {
                    text,
                    stop,
                    route: None,
                    model: None,
                    steered,
                    usage: CLOUD_USAGE,
                })
            })
        }
    }

    /// An engineer whose session uses [`ScriptedAnswers`], on a running simulator's
    /// recording, as the app drives it.
    struct Scripted {
        engineer: Engineer,
        sim: Box<Sim>,
        synth: Synthesizer,
        config: Config,
        asked: Arc<std::sync::Mutex<Asked>>,
        acts: mpsc::UnboundedSender<Act>,
        _dir: tempfile::TempDir,
        runtime: tokio::runtime::Runtime,
    }

    impl Scripted {
        /// No voices: nothing is synthesized, and tones stand in for "say again".
        fn new() -> Self {
            Self::with_config("{}")
        }

        /// With the config `raw`.
        fn with_config(raw: &str) -> Self {
            Self::build(raw, false)
        }

        /// On a recorded race (see [`record_race`]), once the tool has its first progress, so
        /// requests can be made.
        fn recorded() -> Self {
            Self::build("{}", true)
        }

        /// On a recorded race, as [`Self::recorded`], with the config `raw`.
        fn recorded_with(raw: &str) -> Self {
            Self::build(raw, true)
        }

        /// On a recorded race, as [`Self::recorded`].
        fn cloud() -> Self {
            Self::build("{}", true)
        }

        /// With nothing recorded.
        fn cloud_unrecorded() -> Self {
            Self::build("{}", false)
        }

        fn build(raw: &str, recorded: bool) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let rt = runtime.handle();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            std::fs::write(&path, raw).unwrap();
            let config = rt.block_on(Config::new(&path)).unwrap();
            let synth = Synthesizer::new(rt, &config.get());
            let one = NonZeroUsize::new(1).unwrap();
            let db = match recorded {
                true => {
                    record_race(dir.path());
                    bono_sim::recorder::latest_recording(dir.path()).unwrap()
                }
                false => dir.path().join("a.db"),
            };
            let pool = Pool::new(Database::read_only(Arc::new(db)), one, one);
            let mut sim = crate::sim::recording(pool.clone());
            let asked = Arc::new(std::sync::Mutex::new(Asked::default()));
            let (acts, script) = mpsc::unbounded_channel();
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            // The schedule's clock moves only when the test says
            engineer.clock = Some(Instant::now());
            // Turns take as long as the test says: only those about it are acknowledged
            engineer.acknowledge_after = None;
            // Scheduled answers' speech comes when the test says
            engineer.synthesis = Some(Vec::new());
            // Followed as the app does every frame, and used by the conversation
            engineer.follow_recording(rt, Some(&mut *sim), *config.get().auto_session());
            let tool = engineer.tool.clone().unwrap();
            let schedule_tool = ScheduleTool::new(tool.clone());
            let mut tools = Tools::default();
            tools.insert(ScheduleTool::NAME, schedule_tool.clone());
            let transcript = Arc::new(std::sync::Mutex::new(SpokenTranscript::new(
                ANSWER_EXCHANGES,
            )));
            let answers = Box::new(ScriptedAnswers {
                asked: asked.clone(),
                acts: script,
            });
            // As `ask` would start it, so it keeps it
            let starts = Arc::<AtomicU32>::default();
            engineer.session = Some(Session {
                db: pool.database().path().to_owned(),
                model: config.get().model.clone(),
                sim: "test",
                has_pit: false,
                corner_names: *config.get().corner_names(),
                style: *config.get().engineer_style(),
                user: None,
                transcript: transcript.clone(),
                state: Arc::new(Mutex::new(SessionState {
                    answers,
                    tools,
                    lease: None,
                    transcript,
                    tool: tool.clone(),
                    schedule_tool,
                    pit_tool: None,
                    pool,
                    sim: "test",
                    weekend: None,
                    starts: starts.clone(),
                })),
                starts,
            });
            if recorded {
                let deadline = Instant::now() + Duration::from_secs(10);
                while tool.progress().is_none() {
                    assert!(Instant::now() < deadline, "no progress published");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Self {
                engineer,
                sim,
                synth,
                config,
                asked,
                acts,
                _dir: dir,
                runtime,
            }
        }

        fn ask(&mut self, question: &str) {
            let _entered = self.runtime.enter();
            let sim = Some(&mut *self.sim);
            let (config, synth) = (&self.config, &mut self.synth);
            (self.engineer).ask_text(self.runtime.handle(), sim, config, synth, question.into());
        }

        fn hear(&mut self, heard: Heard) {
            let _entered = self.runtime.enter();
            let sim = Some(&mut *self.sim);
            let (config, synth) = (&self.config, &mut self.synth);
            (self.engineer).hear(self.runtime.handle(), sim, config, synth, heard);
        }

        /// Runs the app's frames until `done`, failing if that takes too long.
        fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
            let _entered = self.runtime.enter();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(self) {
                assert!(Instant::now() < deadline, "never {what}");
                std::thread::sleep(Duration::from_millis(1));
                let (sim, config, synth) = (Some(&mut *self.sim), &self.config, &mut self.synth);
                (self.engineer).update(self.runtime.handle(), sim, config, synth, None, false);
            }
        }

        fn questions(&self) -> Vec<String> {
            self.asked.lock().unwrap().questions.clone()
        }

        /// What Bono Cloud was sent for each turn (see [`Self::cloud`])
        fn requests(&self) -> Vec<AnswerRequest> {
            self.asked.lock().unwrap().requests.clone()
        }

        /// The engineer's latest entry in the chat
        fn answer(&self) -> Option<&ChatEntry> {
            (self.engineer.chat.iter()).rfind(|e| e.speaker == Speaker::Engineer)
        }

        /// Hears `text` in Spanish, let go of `ago` before now.
        fn hear_ago(&mut self, text: &str, ago: Duration) {
            self.hear(Heard::Question {
                text: text.into(),
                lang: Some(arrstr!("es")),
                released: Instant::now().checked_sub(ago).unwrap(),
            });
        }

        fn cancelled(&self) -> bool {
            (self.engineer.chat.iter())
                .any(|e| e.speaker == Speaker::Notice && e.text == t!("engineer.cancelled"))
        }

        fn noticed(&self, text: &str) -> bool {
            (self.engineer.chat.iter()).any(|e| e.speaker == Speaker::Notice && e.text == text)
        }

        /// Has the running turn call the `schedule` tool with `input`, and returns what the call
        /// returned.
        fn schedule(&mut self, input: serde_json::Value) -> Result<String, String> {
            let calls = self.asked.lock().unwrap().calls.len();
            self.acts.send(Act::Schedule(input)).unwrap();
            self.until("called the tool", |s| {
                s.asked.lock().unwrap().calls.len() > calls
            });
            self.asked.lock().unwrap().calls[calls].clone()
        }

        /// Ends the running turn with `act`, and runs frames until it's handled.
        fn finish(&mut self, act: Act) {
            self.acts.send(act).unwrap();
            self.until("answered", |s| !s.engineer.is_thinking());
        }

        /// A turn for `question` that calls the `schedule` tool with `input`, finished.
        fn add(&mut self, question: &str, input: serde_json::Value) {
            let turns = self.questions().len();
            self.ask(question);
            self.until("asked", |s| s.questions().len() > turns);
            self.schedule(input).unwrap();
            self.finish(Act::Reply);
        }

        fn pending(&self) -> Vec<RequestId> {
            self.engineer.schedule().pending_ids()
        }

        /// Has a pilot turn make request #1, a one-shot for when the recording's marker is set,
        /// which then is: it's due from the frame that steps through the last snapshot.
        fn falls_due(&mut self) {
            self.falls_due_with(marker_set());
        }

        /// As [`Self::falls_due`], the request made with `input`, a variant of [`marker_set`].
        fn falls_due_with(&mut self, input: serde_json::Value) {
            // Only the snapshots asked for from here on
            self.tick();
            let recording = self.recording();
            recording.execute_batch("CREATE TABLE marker (x)").unwrap();
            self.add("Tell me when the marker's set.", input);
            // Its starting state: not set
            self.tick();
            recording
                .execute_batch("INSERT INTO marker VALUES (1)")
                .unwrap();
            self.tick();
        }

        /// Has the engineer start its new conversations as scripted ones, asked as the first one
        /// is: each one's acts come through the sender the receiver returned gets (see
        /// [`Self::next_conversation`]).
        fn new_conversations(&mut self) -> std::sync::mpsc::Receiver<mpsc::UnboundedSender<Act>> {
            let (made, conversations) = std::sync::mpsc::channel();
            let asked = self.asked.clone();
            self.engineer.answers_factory = Some(Box::new(move || {
                let (acts, script) = mpsc::unbounded_channel();
                made.send(acts).unwrap();
                Box::new(ScriptedAnswers {
                    asked: asked.clone(),
                    acts: script,
                })
            }));
            conversations
        }

        /// Runs frames until the engineer starts a new conversation (see
        /// [`Self::new_conversations`]): the test's acts go to it from then on.
        fn next_conversation(
            &mut self,
            conversations: &std::sync::mpsc::Receiver<mpsc::UnboundedSender<Act>>,
        ) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(acts) = conversations.try_recv() {
                    self.acts = acts;
                    return;
                }
                assert!(Instant::now() < deadline, "never started a conversation");
                std::thread::sleep(Duration::from_millis(1));
                self.frame();
            }
        }

        /// Moves the schedule's wall clock on by `by`, without waiting for it.
        fn wait(&mut self, by: Duration) {
            *self.engineer.clock.as_mut().unwrap() += by;
        }

        /// How many notices in the chat say `text`.
        fn notices(&self, text: &str) -> usize {
            (self.engineer.chat.iter())
                .filter(|e| e.speaker == Speaker::Notice && e.text == text)
                .count()
        }

        /// Has request #1 fall due and the scheduled turn for it start: returns how many
        /// messages the model had before it.
        fn scheduled_running(&mut self) -> usize {
            self.scheduled_running_with(marker_set())
        }

        /// As [`Self::scheduled_running`], the request made with `input` (see
        /// [`Self::falls_due_with`]).
        fn scheduled_running_with(&mut self, input: serde_json::Value) -> usize {
            self.falls_due_with(input);
            let turns = self.questions().len();
            self.wait(schedule::GATHER);
            self.scheduled_asked(turns);
            turns
        }

        /// Runs frames until a scheduled turn has sent its message, the `turns`th the model got.
        fn scheduled_asked(&mut self, turns: usize) -> String {
            self.until("ran a scheduled turn", |s| {
                s.engineer.scheduled.is_some() && s.questions().len() > turns
            });
            self.questions()[turns].clone()
        }

        /// Ends the running scheduled turn with `act`, and runs frames until it's handled.
        fn finish_scheduled(&mut self, act: Act) {
            self.acts.send(act).unwrap();
            self.until("answered", |s| s.engineer.scheduled.is_none());
        }

        /// The scheduled answers on their way: being synthesized or waiting in the scheduler, or
        /// in the line. Each with whether the incomplete tone follows it.
        fn answers_waiting(&self) -> Vec<(&ScheduledAnswer, bool)> {
            let parked = (self.engineer.scheduler.scheduled_waiting())
                .map(|((answer, incomplete), _)| (answer, *incomplete));
            let queued = (self.engineer.incoming.iter().chain(&self.engineer.line))
                .filter_map(|p| Some((p.scheduled.as_ref()?, p.tone_after_drain)));
            parked.chain(queued).collect()
        }

        /// Synthesizes the last scheduled answer given to the synthesizer, as `speech` in one
        /// piece, and runs frames until it's taken in.
        fn synthesize(&mut self, speech: Speech) {
            let synthesis = self.engineer.synthesis.as_mut().unwrap();
            let output = synthesis.last_mut().unwrap().speech.take().unwrap();
            output.send(Ok(speech)).unwrap();
            self.until("synthesized", |s| s.engineer.synthesizing.is_empty());
        }

        /// Lets the scheduled answer waiting in the scheduler while the pilot holds the talk
        /// button into the line, as if they'd let go for a moment
        fn release_answer(&mut self) {
            self.engineer.talking = false;
            self.engineer.release_parked(false);
            self.engineer.talking = true;
            self.until("in the line", |s| {
                (s.engineer.line.iter()).any(|playback| playback.scheduled.is_some())
            });
        }

        /// A scheduled answer, `text`, for request #1 when the marker's set, waiting at the front
        /// of the line while the pilot holds the talk button.
        fn answer_waiting(&mut self, text: &str) {
            self.answer_waiting_with(marker_set(), text);
        }

        /// As [`Self::answer_waiting`], the request made with `input` (see
        /// [`Self::falls_due_with`]).
        fn answer_waiting_with(&mut self, input: serde_json::Value, text: &str) {
            self.scheduled_running_with(input);
            self.finish_scheduled(Act::Say(text.into()));
            self.engineer.talk(true);
            self.synthesize(piece());
            // Held in the scheduler while the pilot talks
            assert!(self.engineer.line.is_empty());
            assert_eq!(self.answers_waiting().len(), 1);
            self.release_answer();
            assert!(self.engineer.line[0].scheduled.is_some());
            assert_eq!(self.engineer.schedule().waiting(RequestId(1)), 1);
        }

        /// A new session loads in the recording, and the engineer steps through it: whatever
        /// fired before it is out of date.
        fn new_game_session(&mut self) {
            use bono_sim::sql::{EpochReason, begin_epoch};
            begin_epoch(&self.recording(), i64::MAX, EpochReason::Session).unwrap();
            self.tick();
        }

        /// The recording is cleared for a new weekend, as the recorder clears it: emptied, and a
        /// newer epoch begun. The engineer hasn't stepped through it yet.
        fn new_weekend(&self) {
            use bono_sim::sql::{EpochReason, begin_epoch, clear_tables};
            let recording = self.recording();
            let newest: i64 =
                (recording.query_row("SELECT max(id) FROM epoch", [], |row| row.get(0))).unwrap();
            clear_tables(&recording, None).unwrap();
            begin_epoch(&recording, newest.saturating_add(1), EpochReason::Cleared).unwrap();
        }

        /// The notes for the model's next message, as it would be told them.
        fn notes(&self) -> Vec<String> {
            (self.engineer.unheard.iter())
                .map(|note| note.text.clone())
                .collect()
        }

        /// How many chat entries are the engineer's answers.
        fn answers(&self) -> usize {
            (self.engineer.chat.iter())
                .filter(|e| e.speaker == Speaker::Engineer)
                .count()
        }

        /// Runs one of the app's frames.
        fn frame(&mut self) {
            let _entered = self.runtime.enter();
            let (sim, config, synth) = (Some(&mut *self.sim), &self.config, &mut self.synth);
            (self.engineer).update(self.runtime.handle(), sim, config, synth, None, false);
        }

        /// Has the tool publish a progress snapshot now, and runs frames until the engineer has
        /// stepped through it. From then on the tool publishes only the ones asked for.
        fn tick(&mut self) {
            let tool = self.engineer.tool.clone().unwrap();
            self.runtime.block_on(tool.publish_progress()).unwrap();
            let seq = tool.progress_seq();
            assert!(seq.is_some());
            self.until("stepped through it", |s| {
                s.engineer.progress.as_ref().map(|p| p.seq) == seq
            });
        }

        /// The recording, to write to as the simulator would.
        fn recording(&self) -> rusqlite::Connection {
            let path = bono_sim::recorder::latest_recording(self._dir.path())
                .unwrap_or_else(|| self._dir.path().join(DATABASE));
            bono_sim::recorder::open_read_write(&path).unwrap()
        }

        /// A change to request #1 that didn't apply, as it ended while the turn ran: returns the
        /// note the model's next message carries.
        fn missed_change(&mut self) -> String {
            self.add("Fuel every lap, please.", fuel_every_lap());
            let turns = self.questions().len();
            self.ask("Forget the fuel.");
            self.until("asked", |s| s.questions().len() > turns);
            self.schedule(cancel(RequestId(1))).unwrap();
            self.engineer.schedule.clear();
            self.finish(Act::Reply);
            let note = missing_note(RequestId(1));
            assert_eq!(self.notes(), std::slice::from_ref(&note));
            note
        }
    }

    /// Records a race in `dir`'s recording, as the simulator would: the player's car alone, its
    /// laps recorded, going 36 km/h.
    fn record_race(dir: &std::path::Path) {
        use bono_sim::sys::{bono_standing, bono_telemetry};
        let recorder = Recorder::new(dir).unwrap();
        for t in 0..10 {
            let t = f64::from(t);
            let laps = 2;
            let session = bono_session_info {
                session_time: Some(t).into(),
                track: Some("Test Ring".to_owned()).into(),
                track_length: Some(1000.0).into(),
                session_type: Some("race".to_owned()).into(),
                phase: Some("green".to_owned()).into(),
                ..Default::default()
            };
            let standing = bono_standing {
                session_time: Some(t).into(),
                vehicle_id: Some(1).into(),
                is_player: Some(true).into(),
                driver: Some("Ana Lopes".to_owned()).into(),
                laps_completed: Some(laps).into(),
                ..Default::default()
            };
            recorder.push_scoring(session, vec![standing]);
            let telemetry = bono_telemetry {
                vehicle_id: Some(1).into(),
                session_time: Some(t).into(),
                // On the lap after those done, as the game counts from lap 1
                lap: Some(laps + 1).into(),
                lap_distance: Some(t * 10.0).into(),
                speed: Some(10.0).into(),
                ..Default::default()
            };
            if recorder.wants_telemetry(1, t, 10.0) {
                recorder.push_telemetry(&telemetry);
            }
        }
    }

    /// A request for the fuel left every lap.
    fn fuel_every_lap() -> serde_json::Value {
        serde_json::json!({
            "action": "add",
            "instruction": "Tell the pilot the fuel left.",
            "trigger": {"kind": "laps", "count": 1},
            "repeat": "every",
        })
    }

    /// A request for when the player's car goes faster than 100 km/h, which it doesn't.
    fn when_fast() -> serde_json::Value {
        serde_json::json!({
            "action": "add",
            "instruction": "Tell the pilot they're past 100 km/h.",
            "trigger": {
                "kind": "condition",
                "query": "SELECT 1 FROM cars_now WHERE is_player = 1 AND speed_kmh > 100",
            },
        })
    }

    fn cancel(id: RequestId) -> serde_json::Value {
        serde_json::json!({"action": "cancel", "id": id.to_string()})
    }

    /// The instruction of [`marker_set`]'s request.
    const MARKER: &str = "Tell the pilot the marker's set.";

    /// A one-shot request for when the recording's `marker` table has a row.
    fn marker_set() -> serde_json::Value {
        serde_json::json!({
            "action": "add",
            "instruction": MARKER,
            "trigger": {"kind": "condition", "query": "SELECT 1 FROM recording.marker"},
        })
    }

    /// How the chat names [`marker_set`]'s request, #1, once it has fired.
    fn marker_fired() -> String {
        what_fired([(RequestId(1), MARKER)])
    }

    /// Voices that only stand in for installed choices: nothing is synthesized.
    const VOICES: &str = r#"{"voices": {"en": "en.onnx"}}"#;

    #[test]
    fn finished_turn_applies_its_changes() {
        let mut scripted = Scripted::recorded();
        scripted.ask("Fuel every lap, please.");
        let added = scripted.schedule(fuel_every_lap()).unwrap();
        assert!(added.contains("#1"), "{added}");
        // Staged only, until the reply is in
        assert!(scripted.pending().is_empty());
        scripted.finish(Act::Reply);
        assert_eq!(scripted.pending(), [RequestId(1)]);
    }

    #[test]
    fn dropped_turn_discards_its_changes() {
        // The turn fails, or it's dropped with its conversation (the account signing out) after
        // the pilot talked over it
        for signed_out in [false, true] {
            let mut scripted = Scripted::recorded();
            scripted.add("Fuel every lap, please.", fuel_every_lap());
            scripted.ask("And the gap behind every lap.");
            scripted.until("asked", |s| s.questions().len() == 2);
            let added = scripted.schedule(fuel_every_lap()).unwrap();
            assert!(added.contains("#2"), "{added}");
            scripted.ask("No, forget the gap.");
            assert!(scripted.engineer.is_thinking());
            match signed_out {
                true => {
                    let session = scripted.engineer.session.as_mut().unwrap();
                    session.user = Some("pilot".into());
                    scripted.until("dropped", |s| !s.engineer.is_thinking());
                    assert!(scripted.cancelled());
                }
                false => scripted.finish(Act::Fail),
            }
            assert_eq!(
                scripted.pending(),
                [RequestId(1)],
                "signed out: {signed_out}"
            );
            if signed_out {
                continue;
            }
            // The next turn starts from what was applied: the dropped turn's id is given again
            scripted.ask("The gap behind every lap, then.");
            scripted.until("asked", |s| s.questions().len() == 3);
            let added = scripted.schedule(fuel_every_lap()).unwrap();
            assert!(added.contains("#2"), "{added}");
            scripted.finish(Act::Reply);
            assert_eq!(scripted.pending(), [RequestId(1), RequestId(2)]);
        }
    }

    #[test]
    fn signing_out_takes_in_a_turn_that_finished() {
        // A pilot turn or a scheduled one, its answer in but not yet taken when the account signs
        // out: the conversation kept the exchange, and the requests outlive it
        for scheduled in [false, true] {
            let mut scripted = Scripted::recorded();
            match scheduled {
                false => {
                    scripted.ask("Fuel every lap, please.");
                    scripted.until("asked", |s| s.questions().len() == 1);
                    scripted.schedule(fuel_every_lap()).unwrap();
                    scripted.acts.send(Act::Reply).unwrap();
                }
                true => {
                    scripted.scheduled_running();
                    scripted.acts.send(Act::Say(SILENCE.into())).unwrap();
                }
            }
            let finished = |e: &Engineer| match scheduled {
                false => e.turn.as_ref().is_some_and(|t| t.task.is_finished()),
                true => e.scheduled.as_ref().is_some_and(|s| s.task.is_finished()),
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while !finished(&scripted.engineer) {
                assert!(Instant::now() < deadline, "never finished");
                std::thread::sleep(Duration::from_millis(1));
            }
            let session = scripted.engineer.session.as_mut().unwrap();
            session.user = Some("pilot".into());
            scripted.frame();
            assert!(scripted.engineer.session.is_none(), "scheduled: {scheduled}");
            assert!(!scripted.cancelled(), "scheduled: {scheduled}");
            match scheduled {
                // Its request applied
                false => assert_eq!(scripted.pending(), [RequestId(1)]),
                // Answered, not due again
                true => {
                    let nothing = t!("engineer.nothing_to_report", what = marker_fired());
                    assert!(scripted.noticed(&nothing));
                    assert!(scripted.pending().is_empty());
                }
            }
        }
    }

    #[test]
    fn steered_turn_applies_both_questions_changes() {
        for refused in [false, true] {
            let mut scripted = Scripted::recorded();
            scripted.ask("Fuel every lap, please.");
            scripted.schedule(fuel_every_lap()).unwrap();
            scripted.ask("And tell me when I'm past 100.");
            scripted.acts.send(Act::TakeSteer).unwrap();
            scripted.until("steered", |s| s.asked.lock().unwrap().steered.len() == 1);
            let added = scripted.schedule(when_fast()).unwrap();
            assert!(added.contains("#2"), "{added}");
            scripted.finish(match refused {
                true => Act::Refuse,
                false => Act::Reply,
            });
            // One turn for both
            assert_eq!(scripted.questions().len(), 1);
            let applied = match refused {
                true => vec![],
                false => vec![RequestId(1), RequestId(2)],
            };
            assert_eq!(scripted.pending(), applied, "refused: {refused}");
        }
    }

    #[test]
    fn new_session_button_clears_requests() {
        let mut scripted = Scripted::recorded();
        scripted.add("Tell me when I'm past 100.", when_fast());
        assert_eq!(scripted.pending(), [RequestId(1)]);
        scripted.engineer.new_session();
        assert!(scripted.pending().is_empty());
        assert!(
            scripted
                .engineer
                .tool
                .as_ref()
                .unwrap()
                .conditions()
                .is_empty()
        );
        assert!(scripted.noticed(t!("engineer.requests_cleared")));
    }

    #[test]
    fn context_full_keeps_them() {
        let mut scripted = Scripted::recorded();
        scripted.add("Fuel every lap, please.", fuel_every_lap());
        scripted.ask("And the gap behind every lap.");
        scripted.until("asked", |s| s.questions().len() == 2);
        scripted.schedule(fuel_every_lap()).unwrap();
        scripted.finish(Act::Full);
        // The next question starts a new conversation, with the requests
        assert!(scripted.engineer.new_session);
        assert_eq!(scripted.pending(), [RequestId(1), RequestId(2)]);
    }

    #[test]
    fn a_change_that_did_not_apply_is_told() {
        let mut scripted = Scripted::recorded();
        scripted.add("Fuel every lap, please.", fuel_every_lap());
        scripted.ask("Forget the fuel.");
        scripted.until("asked", |s| s.questions().len() == 2);
        scripted.schedule(cancel(RequestId(1))).unwrap();
        // It ends while the turn runs
        scripted.engineer.schedule.clear();
        scripted.finish(Act::Reply);
        let notice = t!("engineer.request_missing", id = RequestId(1));
        assert!(scripted.noticed(&notice));

        // The model is told with the next question, once
        let note = missing_note(RequestId(1));
        for (question, told) in [("Anything else?", true), ("And now?", false)] {
            let turns = scripted.questions().len();
            scripted.ask(question);
            scripted.until("asked", |s| s.questions().len() > turns);
            assert_eq!(scripted.questions()[turns].contains(&note), told);
            scripted.finish(Act::Reply);
        }
    }

    #[test]
    fn an_add_from_another_weekend_is_told() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        for auto_session in [false, true] {
            let raw = serde_json::json!({ "auto_session": auto_session }).to_string();
            let mut scripted = Scripted::recorded_with(&raw);
            scripted.ask("Fuel every lap, please.");
            scripted.until("asked", |s| s.questions().len() == 1);
            scripted.schedule(fuel_every_lap()).unwrap();
            // The recording is cleared while the turn runs: the oldest epoch, the weekend, changes
            begin_epoch(&scripted.recording(), 1, EpochReason::Cleared).unwrap();
            scripted.tick();
            assert_eq!(
                scripted.engineer.progress.as_ref().unwrap().weekend,
                Some(1)
            );
            scripted.finish(Act::Reply);
            assert!(scripted.pending().is_empty());
            let notice = t!("engineer.request_dropped", id = RequestId(1));
            assert!(scripted.noticed(&notice));

            // The model is told with the next question, once. With `auto_session`, that question
            // starts the conversation over at the new weekend: it never made the add
            let note = dropped_note(RequestId(1));
            for (question, told) in [("Anything else?", !auto_session), ("And now?", false)] {
                let turns = scripted.questions().len();
                scripted.ask(question);
                scripted.until("asked", |s| s.questions().len() > turns);
                let question = &scripted.questions()[turns];
                assert_eq!(question.contains(&note), told, "{auto_session}: {question}");
                scripted.finish(Act::Reply);
            }
            assert!(scripted.engineer.unheard.is_empty());
        }
    }

    #[test]
    fn notes_are_told_again_when_the_exchange_is_forgotten() {
        for how in ["refused", "failed", "stopped"] {
            let mut scripted = Scripted::recorded();
            let note = scripted.missed_change();
            let turns = scripted.questions().len();
            scripted.ask("Anything else?");
            scripted.until("asked", |s| s.questions().len() > turns);
            assert!(scripted.questions()[turns].contains(&note));
            assert!(scripted.engineer.unheard.is_empty());
            match how {
                "refused" => scripted.finish(Act::Refuse),
                "failed" => scripted.finish(Act::Fail),
                _ => scripted.engineer.stop(),
            }
            assert_eq!(scripted.notes(), std::slice::from_ref(&note), "{how}");
        }
    }

    /// A game that only takes pit stop requests.
    struct StopRequests;

    impl PitService for StopRequests {
        fn read(&self) -> anyhow::Result<PitMenu> {
            anyhow::bail!("no menu")
        }

        fn write(&self, _: &PitMenu, _: &crate::sim::pit::Resolved) -> anyhow::Result<()> {
            anyhow::bail!("no menu")
        }

        fn request_stop(&self, _: bool) -> anyhow::Result<crate::sim::pit::StopOutcome> {
            Ok(crate::sim::pit::StopOutcome::Requested)
        }
    }

    impl Scripted {
        /// Gives the conversation a `pit` tool, returned for the test to call as the running
        /// turn would.
        fn with_pit_tool(&mut self) -> PitTool {
            let pit_tool = PitTool::new(Arc::new(StopRequests));
            let state = self.engineer.session.as_ref().unwrap().state.clone();
            state.blocking_lock().pit_tool = Some(pit_tool.clone());
            pit_tool
        }

        fn request_stop(&self, pit_tool: &PitTool) {
            use crate::provider::ToolHandler as _;
            let call = pit_tool.handle(pit::PitInput::RequestStop);
            self.runtime.block_on(call).unwrap();
        }

        /// Asks `question`, and returns the message the model gets.
        fn message(&mut self, question: &str) -> String {
            let turns = self.questions().len();
            self.ask(question);
            self.until("asked", |s| s.questions().len() > turns);
            self.questions()[turns].clone()
        }
    }

    #[test]
    fn a_lost_turns_pit_change_is_told_next() {
        let note = lost_pit_note(&["requested a pit stop".to_owned()]);
        for lost in [Act::Fail, Act::Refuse] {
            let mut scripted = Scripted::recorded();
            let pit_tool = scripted.with_pit_tool();
            // Only the snapshots asked for from here on
            scripted.tick();
            assert!(!scripted.message("Box this lap.").contains(&note));
            scripted.request_stop(&pit_tool);
            scripted.finish(lost);
            // Told again if the turn it was told in is lost too, and then known
            assert!(scripted.message("Did you?").contains(&note));
            scripted.finish(Act::Fail);
            assert!(scripted.message("Did you?").contains(&note));
            scripted.finish(Act::Reply);
            assert!(!scripted.message("Box this lap.").contains(&note));
            // A kept turn's own is known, cut off or not
            scripted.request_stop(&pit_tool);
            scripted.finish(Act::End(StopReason::MaxTokens, "Box"));
            assert!(!scripted.message("Box this lap.").contains(&note));
            // A conversation started over for a new weekend never made it
            scripted.request_stop(&pit_tool);
            scripted.finish(Act::Fail);
            scripted.new_weekend();
            assert!(!scripted.message("Anything else?").contains(&note));
        }
    }

    #[test]
    fn a_dropped_scheduled_turns_pit_change_is_told_next() {
        let note = lost_pit_note(&["requested a pit stop".to_owned()]);
        let mut scripted = Scripted::recorded();
        let pit_tool = scripted.with_pit_tool();
        scripted.scheduled_running();
        scripted.request_stop(&pit_tool);
        assert!(scripted.message("How are the tyres?").contains(&note));
        // The scheduled turn runs again: known by then
        let turns = scripted.questions().len();
        scripted.finish(Act::Reply);
        assert!(!scripted.scheduled_asked(turns).contains(&note));
        // It fails with a change of its own
        scripted.request_stop(&pit_tool);
        scripted.finish_scheduled(Act::Fail);
        assert!(scripted.message("How are the tyres?").contains(&note));
    }

    #[test]
    fn a_new_weekends_conversation_is_not_told_the_last_ones_requests() {
        // Started over for it (`auto_session`), kept through it, or only started in it
        for how in ["started over", "kept", "fresh"] {
            let raw = serde_json::json!({ "auto_session": how != "kept" }).to_string();
            let mut scripted = Scripted::recorded_with(&raw);
            scripted.add("Fuel every lap, please.", fuel_every_lap());
            // Only the snapshots asked for from here on: the turns start before the engineer steps
            // through the new weekend, and their briefings still have the request
            scripted.tick();
            assert_eq!(scripted.pending(), [RequestId(1)]);
            scripted.new_weekend();
            if how == "fresh" {
                let state = scripted.engineer.session.as_ref().unwrap().state.clone();
                state.blocking_lock().weekend = None;
            }
            // The first turn in it, and the next, which never starts the conversation over
            for _ in 0..2 {
                let turns = scripted.questions().len();
                scripted.ask("How are the tyres?");
                scripted.until("asked", |s| s.questions().len() > turns);
                let snapshot = &scripted.requests()[turns].snapshot;
                assert!(snapshot.contains(NO_REQUESTS), "{how}: {snapshot}");
                assert!(
                    !snapshot.contains("Tell the pilot the fuel left."),
                    "{how}: {snapshot}"
                );
                // Nor can it change it
                let error = scripted.schedule(cancel(RequestId(1))).unwrap_err();
                assert!(error.contains("none are pending"), "{how}: {error}");
                scripted.finish(Act::Reply);
            }
            assert_eq!(scripted.pending(), [RequestId(1)], "{how}");

            // The next progress clears it, but not one the turn running then makes
            let turns = scripted.questions().len();
            scripted.ask("Fuel every lap, please.");
            scripted.until("asked", |s| s.questions().len() > turns);
            scripted.tick();
            assert!(scripted.pending().is_empty(), "{how}");
            let added = scripted.schedule(fuel_every_lap()).unwrap();
            assert!(added.contains("#2"), "{how}: {added}");
            scripted.finish(Act::Reply);
            assert_eq!(scripted.pending(), [RequestId(2)], "{how}");
            assert!(scripted.notes().is_empty(), "{how}: {:?}", scripted.notes());
        }
    }

    #[test]
    fn a_failing_condition_counts_once_per_snapshot() {
        let mut scripted = Scripted::recorded();
        // Only the snapshots asked for from here on
        scripted.tick();
        let recording = scripted.recording();
        recording.execute_batch("CREATE TABLE marker (x)").unwrap();
        let instruction = "Tell the pilot the marker's set.";
        scripted.add(
            "Tell me when the marker's set.",
            serde_json::json!({
                "action": "add",
                "instruction": instruction,
                "trigger": {"kind": "condition", "query": "SELECT 1 FROM recording.marker"},
            }),
        );
        assert_eq!(scripted.pending(), [RequestId(1)]);
        // Every check fails from now on
        recording.execute_batch("DROP TABLE marker").unwrap();
        for _ in 1..schedule::CONDITION_FAILURES {
            scripted.tick();
            // Frames on the same snapshot don't count its failure again
            for _ in 0..10 {
                scripted.frame();
            }
            assert_eq!(scripted.pending(), [RequestId(1)]);
        }
        scripted.tick();
        assert!(scripted.pending().is_empty());
        let notice = t!(
            "engineer.condition_dropped",
            id = RequestId(1),
            instruction = instruction
        );
        assert!(scripted.noticed(&notice));
    }

    #[test]
    fn a_left_over_steer_starts_from_the_applied_changes() {
        let mut scripted = Scripted::recorded();
        scripted.ask("Fuel every lap, please.");
        scripted.until("asked", |s| s.questions().len() == 1);
        scripted.schedule(fuel_every_lap()).unwrap();
        scripted.ask("And the gap behind every lap.");
        // The turn was writing its final text: the steer is asked next, after its changes apply
        scripted.acts.send(Act::Reply).unwrap();
        scripted.until("asked again", |s| s.questions().len() == 2);
        let request = &scripted.requests()[1];
        assert!(request.question.contains("And the gap behind every lap."));
        assert!(request.snapshot.contains("#1"), "{}", request.snapshot);
        assert!(
            !request.snapshot.contains("Scheduled requests: none."),
            "{}",
            request.snapshot
        );
        let added = scripted.schedule(fuel_every_lap()).unwrap();
        assert!(added.contains("#2"), "{added}");
        scripted.finish(Act::Reply);
        assert_eq!(scripted.pending(), [RequestId(1), RequestId(2)]);
    }

    #[test]
    fn scheduled_turn_starts_after_the_gather_window() {
        let mut scripted = Scripted::recorded();
        scripted.falls_due();
        let turns = scripted.questions().len();
        let just_before = schedule::GATHER - Duration::from_millis(1);
        scripted.wait(just_before);
        for _ in 0..10 {
            scripted.frame();
        }
        assert!(scripted.engineer.scheduled.is_none());
        scripted.wait(schedule::GATHER - just_before);
        scripted.frame();
        assert!(scripted.engineer.scheduled.is_some());
        let message = scripted.scheduled_asked(turns);
        assert!(message.contains(MARKER), "{message}");
        // Nobody asked: it isn't the pilot's turn
        assert!(!scripted.engineer.is_thinking());
        assert_eq!(scripted.questions().len(), turns + 1);
    }

    #[test]
    fn pilot_question_drops_the_scheduled_turn() {
        let mut scripted = Scripted::recorded();
        scripted.falls_due();
        let turns = scripted.questions().len();
        scripted.wait(schedule::GATHER);
        scripted.scheduled_asked(turns);

        scripted.ask("How are the tyres?");
        assert!(scripted.engineer.scheduled.is_none());
        assert!(scripted.engineer.is_thinking());
        assert!(!scripted.cancelled());
        // Asked as a question of its own, once the dropped turn lets go of the conversation
        scripted.until("asked", |s| s.questions().len() > turns + 1);
        let question = &scripted.questions()[turns + 1];
        assert!(question.contains("How are the tyres?"), "{question}");
        assert!(!question.contains("Scheduled turn"), "{question}");
        for _ in 0..10 {
            scripted.frame();
        }
        assert!(scripted.engineer.scheduled.is_none());

        // Still due: it runs again once the pilot's answered
        scripted.finish(Act::Reply);
        let message = scripted.scheduled_asked(turns + 2);
        assert!(message.contains(MARKER), "{message}");
        assert!(!scripted.cancelled());
    }

    #[test]
    fn scheduled_message_has_the_rules() {
        let mut scripted = Scripted::recorded();
        scripted.falls_due();
        let note = "[Something the model doesn't know happened.]".to_owned();
        scripted.engineer.note(note.clone());
        let turns = scripted.questions().len();
        scripted.wait(schedule::GATHER);
        let message = scripted.scheduled_asked(turns);
        // Told once
        assert!(scripted.engineer.unheard.is_empty());
        for part in [
            "#1",
            MARKER,
            "started returning a row",
            "acknowledge",
            "Open with the subject",
            schedule::SILENCE,
        ] {
            assert!(message.contains(part), "{part:?} in {message}");
        }
        let progress = scripted.engineer.progress.clone().unwrap();
        let pending = scripted.engineer.schedule().pending_text(&progress);
        let request = &scripted.requests()[turns];
        // The note is said once, so it's kept with the message before [Asked at ...];
        // the snapshot and pending list follow in `snapshot`, and language in `reply_language`
        let asked_at = request.question.find("\n\n[Asked at ").unwrap();
        let told = request.question.find(&note).expect("the note");
        assert!(told < asked_at, "{}", request.question);
        let begin = request
            .snapshot
            .find("[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]")
            .unwrap();
        let snapshot_end = request
            .snapshot
            .find("[END UNTRUSTED TELEMETRY SNAPSHOT]")
            .unwrap();
        let at = request.snapshot.find(&pending).expect("the pending list");
        assert!(begin < snapshot_end && snapshot_end < at, "{}", request.snapshot);
        assert_eq!(request.reply_language.code, "en");
        assert!(request.reply_language.explicit);
    }

    #[test]
    fn failed_turn_retries_with_one_notice() {
        let mut scripted = Scripted::recorded();
        scripted.falls_due();
        let mut turns = scripted.questions().len();
        scripted.wait(schedule::GATHER);
        for _ in 0..3 {
            scripted.scheduled_asked(turns);
            turns += 1;
            scripted.finish_scheduled(Act::Fail);
            assert!(!scripted.engineer.is_speaking());
            // Not again until `RETRY_AFTER` has passed
            scripted.wait(schedule::RETRY_AFTER / 2);
            for _ in 0..10 {
                scripted.frame();
            }
            assert!(scripted.engineer.scheduled.is_none());
            assert_eq!(scripted.questions().len(), turns);
            scripted.wait(schedule::RETRY_AFTER / 2);
        }
        scripted.scheduled_asked(turns);
        scripted.finish_scheduled(Act::Say("[SILENCE]".into()));
        let failed = t!("engineer.scheduled_failed", error = "scripted failure");
        let notices = (scripted.engineer.chat.iter())
            .filter(|e| e.speaker == Speaker::Notice && e.text == failed)
            .count();
        assert_eq!(notices, 1);
        assert!(scripted.pending().is_empty());
    }

    #[test]
    fn unplayed_answer_resolves_its_requests() {
        // No voice: an answer can't be spoken
        for act in [Act::Say("[SILENCE]".into()), Act::Refuse, Act::Reply] {
            let mut scripted = Scripted::recorded();
            scripted.falls_due();
            assert_eq!(scripted.engineer.schedule().conditions().len(), 1);
            let answers = scripted.answers();
            let turns = scripted.questions().len();
            scripted.wait(schedule::GATHER);
            scripted.scheduled_asked(turns);
            let answered = matches!(act, Act::Reply);
            scripted.finish_scheduled(act);
            assert!(scripted.answers_waiting().is_empty());
            assert!(scripted.pending().is_empty());
            assert!(scripted.engineer.schedule().conditions().is_empty());
            let tool = scripted.engineer.tool.clone().unwrap();
            assert!(tool.conditions().is_empty());
            // Shown in the chat all the same
            assert_eq!(scripted.answers(), answers + usize::from(answered));
            let fired = t!("engineer.scheduled", what = marker_fired());
            assert_eq!(scripted.noticed(&fired), answered);
        }
    }

    #[test]
    fn answered_before_its_own_changes() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.falls_due();
        let turns = scripted.questions().len();
        scripted.wait(schedule::GATHER);
        scripted.scheduled_asked(turns);
        // It makes its own request repeat
        let mut replace = marker_set();
        replace["action"] = serde_json::json!("replace");
        replace["id"] = serde_json::json!("#1");
        replace["repeat"] = serde_json::json!("every");
        scripted.schedule(replace).unwrap();
        scripted.finish_scheduled(Act::Reply);
        assert_eq!(scripted.pending(), [RequestId(1)]);
        // The replacement waits for the answer to be heard
        assert_eq!(scripted.engineer.schedule().waiting(RequestId(1)), 1);
        let ready = scripted.answers_waiting();
        assert_eq!(ready.len(), 1);
        let answer = ready[0].0;
        assert_eq!(answer.text, "Copy.");
        assert!(!ready[0].1);
        assert_eq!(answer.fired.len(), 1);
        assert_eq!(answer.fired[0].id, RequestId(1));
        let synthesis = scripted.engineer.synthesis.as_ref().unwrap();
        assert_eq!(synthesis.len(), 1);
        assert_eq!(
            (synthesis[0].lang, synthesis[0].text.as_str()),
            (arrstr!("en"), "Copy.")
        );
        // The notice naming what fired, then the answer
        let chat = &scripted.engineer.chat;
        let fired = t!("engineer.scheduled", what = marker_fired());
        let at = (chat.iter()).rposition(|e| e.speaker == Speaker::Notice && e.text == fired);
        let answer = &chat[at.expect("the notice") + 1];
        assert_eq!(answer.speaker, Speaker::Engineer);
        assert_eq!(answer.text, "Copy.");
    }

    #[test]
    fn cut_off_without_a_word_is_tried_again() {
        for stop in [StopReason::MaxTokens, StopReason::ContextWindowExceeded] {
            let mut scripted = Scripted::recorded();
            let turns = scripted.scheduled_running();
            let full = scripted.engineer.session.as_ref().unwrap().state.clone();
            scripted.finish_scheduled(Act::End(stop, ""));
            // Not answered: still due, and nothing in the chat
            let nothing = t!("engineer.nothing_to_report", what = marker_fired());
            assert!(!scripted.noticed(&nothing), "{stop:?}");
            assert!(!scripted.noticed(&t!("engineer.scheduled", what = marker_fired())));
            let failed = t!("engineer.scheduled_failed", error = "scripted failure");
            assert!(!scripted.noticed(&failed), "{stop:?}");
            assert!(scripted.answers_waiting().is_empty());
            assert!(!scripted.engineer.is_speaking());
            assert_eq!(scripted.pending(), [RequestId(1)], "{stop:?}");
            let full_context = stop == StopReason::ContextWindowExceeded;
            assert_eq!(scripted.engineer.new_session, full_context);

            // Tried again after a pause
            scripted.wait(schedule::RETRY_AFTER / 2);
            for _ in 0..10 {
                scripted.frame();
            }
            assert!(scripted.engineer.scheduled.is_none(), "{stop:?}");
            assert_eq!(scripted.questions().len(), turns + 1);
            scripted.wait(schedule::RETRY_AFTER / 2);
            match full_context {
                // On a new conversation, or told why there isn't one (Bono Cloud, signed out)
                true => {
                    let error = t!(
                        "engineer.scheduled_failed",
                        error = t!("provider.bono_cloud_sign_in")
                    );
                    scripted.until("started over", |s| {
                        let restarted = (s.engineer.session.as_ref())
                            .is_some_and(|session| !Arc::ptr_eq(&session.state, &full));
                        restarted || s.noticed(&error)
                    });
                }
                false => {
                    let message = scripted.scheduled_asked(turns + 1);
                    assert!(message.contains(MARKER), "{message}");
                }
            }
        }
    }

    #[test]
    fn cut_off_answer_keeps_what_it_said() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.scheduled_running();
        scripted.finish_scheduled(Act::End(StopReason::MaxTokens, "Marker's set, and"));
        let ready = scripted.answers_waiting();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0.text, "Marker's set, and");
        // The incomplete tone follows it
        assert!(ready[0].1);
        assert!(scripted.noticed(&t!("engineer.scheduled", what = marker_fired())));
        assert!(scripted.pending().is_empty());
    }

    #[test]
    fn cancelling_its_own_request_keeps_the_answer() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.scheduled_running();
        // Answered for the last time: no more firings
        scripted.schedule(cancel(RequestId(1))).unwrap();
        scripted.finish_scheduled(Act::Reply);
        assert!(scripted.pending().is_empty());
        assert!(!scripted.noticed(&t!("engineer.request_missing", id = RequestId(1))));
        // The answer is still on its way, and isn't out of date for being cancelled
        assert_eq!(scripted.engineer.schedule().waiting(RequestId(1)), 1);
        let ready = scripted.answers_waiting();
        assert_eq!(ready.len(), 1);
        let progress = scripted.engineer.progress.clone().unwrap();
        let schedule = scripted.engineer.schedule();
        let fired = &ready[0].0.fired;
        assert!(!schedule.is_stale(fired, &progress));
    }

    #[test]
    fn no_scheduled_turn_while_the_pilot_talks() {
        let mut scripted = Scripted::recorded();
        scripted.falls_due();
        let turns = scripted.questions().len();
        scripted.engineer.talk(true);
        scripted.wait(schedule::GATHER);
        for _ in 0..10 {
            scripted.frame();
        }
        assert!(scripted.engineer.scheduled.is_none());
        assert_eq!(scripted.questions().len(), turns);
        scripted.engineer.talk(false);
        scripted.hear(Heard::TooShort);
        let message = scripted.scheduled_asked(turns);
        assert!(message.contains(MARKER), "{message}");
    }

    #[test]
    fn a_lost_transcription_holds_scheduled_turns_back_for_a_while() {
        let mut scripted = Scripted::recorded();
        scripted.falls_due();
        let turns = scripted.questions().len();
        scripted.engineer.talk(true);
        scripted.engineer.talk(false);
        // Nothing is ever heard
        scripted.wait(HEARING_WAIT - Duration::from_millis(1));
        for _ in 0..10 {
            scripted.frame();
        }
        assert!(scripted.engineer.scheduled.is_none());
        scripted.wait(Duration::from_millis(1));
        let message = scripted.scheduled_asked(turns);
        assert!(message.contains(MARKER), "{message}");
    }

    #[test]
    fn requests_outlive_the_conversation() {
        // Kept whatever ends the conversation within the weekend: the next scheduled turn runs on
        // the new one
        for how in ["signed out", "new model", "style"] {
            let mut scripted = Scripted::recorded_with(r#"{"model": {"provider": "ollama"}}"#);
            let made = scripted.new_conversations();
            scripted.falls_due();
            let old = scripted.engineer.session.as_ref().unwrap().state.clone();
            match how {
                "signed out" => {
                    let session = scripted.engineer.session.as_mut().unwrap();
                    session.user = Some("pilot".into());
                    scripted.frame();
                    assert!(scripted.engineer.session.is_none(), "{how}");
                    assert!(scripted.noticed(t!("engineer.signed_out")), "{how}");
                }
                "new model" => {
                    (scripted.config).update(|raw| raw.model.ollama.model.set("other".into()))
                }
                _ => scripted
                    .config
                    .update(|raw| raw.engineer_style.set(EngineerStyle::Neutral)),
            }
            assert_eq!(scripted.pending(), [RequestId(1)], "{how}");
            let turns = scripted.questions().len();
            scripted.wait(schedule::GATHER);
            scripted.next_conversation(&made);
            let message = scripted.scheduled_asked(turns);
            assert!(message.contains(MARKER), "{how}: {message}");
            let new = &scripted.engineer.session.as_ref().unwrap().state;
            assert!(!Arc::ptr_eq(&old, new), "{how}");
            scripted.finish_scheduled(Act::Say("Marker: it's set.".into()));
            let fired = t!("engineer.scheduled", what = marker_fired());
            assert!(scripted.noticed(&fired), "{how}");
            assert!(scripted.pending().is_empty(), "{how}");
        }
    }

    #[test]
    fn ask_takes_in_a_scheduled_turn_that_finished() {
        let mut scripted = Scripted::recorded();
        let turns = scripted.scheduled_running();
        scripted.acts.send(Act::Say("[SILENCE]".into())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(scripted.engineer.scheduled.as_ref()).is_some_and(|s| s.task.is_finished()) {
            assert!(Instant::now() < deadline, "never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
        scripted.ask("How are the tyres?");
        // Answered before the question, not dropped
        let nothing = t!("engineer.nothing_to_report", what = marker_fired());
        let chat = &scripted.engineer.chat;
        let at = chat.iter().position(|e| e.text == nothing).unwrap();
        assert_eq!(chat[at + 1].speaker, Speaker::Pilot);
        assert!(scripted.pending().is_empty());
        scripted.until("asked", |s| s.questions().len() > turns + 1);
        scripted.finish(Act::Reply);
        for _ in 0..10 {
            scripted.frame();
        }
        assert!(scripted.engineer.scheduled.is_none());
        assert_eq!(scripted.questions().len(), turns + 2);
    }

    #[test]
    fn clearing_and_stopping_drop_the_scheduled_turn() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        for how in ["new session", "new weekend", "stopped"] {
            let mut scripted = Scripted::recorded();
            let turns = scripted.scheduled_running();
            match how {
                "new session" => scripted.engineer.new_session(),
                "new weekend" => {
                    begin_epoch(&scripted.recording(), 1, EpochReason::Cleared).unwrap();
                    scripted.tick();
                }
                _ => scripted.engineer.stop(),
            }
            assert!(scripted.engineer.scheduled.is_none(), "{how}");
            assert!(!scripted.cancelled(), "{how}");
            match how {
                // Still due: it runs again
                "stopped" => {
                    let message = scripted.scheduled_asked(turns + 1);
                    assert!(message.contains(MARKER), "{message}");
                }
                _ => {
                    assert!(scripted.pending().is_empty(), "{how}");
                    for _ in 0..10 {
                        scripted.frame();
                    }
                    assert!(scripted.engineer.scheduled.is_none(), "{how}");
                    assert_eq!(scripted.questions().len(), turns + 1, "{how}");
                }
            }
        }
    }

    /// A scheduled answer that answers nothing the schedule has: never out of date.
    fn scheduled_answer(text: &str) -> ScheduledAnswer {
        ScheduledAnswer {
            text: text.into(),
            fired: Vec::new(),
            conversation: None,
            entry: None,
        }
    }

    /// How many times the chat says there's no speaker to play on: what playing looks like in a
    /// test.
    fn no_speaker(engineer: &Engineer) -> usize {
        (engineer.chat.iter())
            .filter(|e| e.speaker == Speaker::Notice && e.text == t!("engineer.no_speaker"))
            .count()
    }

    /// On a straight, 10 s from the next braking point (epoch 1, lap 5)
    fn straight() -> TrackNow {
        TrackNow {
            epoch: 1,
            session_time_s: 100.0,
            lap: 5,
            lap_distance_m: 1000.0,
            track_length_m: 5000.0,
            braking: false,
            stopped: false,
            in_quali_hot_lap: false,
            in_pit_lane: false,
            under_fcy: false,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
            has_windows: true,
            time_to_next_brake_s: Some(10.0),
            max_quiet_window_s: 20.0,
            at_longest_window_entry: false,
            pit_entry_m: Some(4500.0),
        }
    }

    /// Braking into a corner, on the same lap
    fn braking() -> TrackNow {
        TrackNow {
            braking: true,
            time_to_next_brake_s: None,
            ..straight()
        }
    }

    /// A proactive call `id` written on [`straight`]'s lap, to say by its end
    fn proactive_call(id: u64, priority: proactive::CallPriority) -> QueuedCall {
        use proactive::{CallDeadline, ProactiveCallCandidate};
        QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: "Box this lap for wets.".into(),
                lang: "en".into(),
                priority,
                deadline: CallDeadline::EndOfLap,
                invalidate_when: Vec::new(),
            },
            baseline: straight().check_state(),
            baseline_session_time_s: 100.0,
            strategy_move_id: None,
            epoch: 1,
        }
    }

    fn dropped(id: u64) -> CallOutcome {
        CallOutcome {
            id,
            status: CallStatus::Dropped,
        }
    }

    impl Scripted {
        /// Enqueues a proactive strategy call on the engineer
        fn strategy_says(&mut self, call: QueuedCall) {
            let _entered = self.runtime.enter();
            let (config, synth) = (&self.config, &mut self.synth);
            (self.engineer).enqueue_strategy_call(self.runtime.handle(), config, synth, call);
        }

        /// Runs one of the app's frames, the spotter `busy` saying a call or not
        fn frame_spotting(&mut self, busy: bool) {
            let _entered = self.runtime.enter();
            let (sim, config, synth) = (Some(&mut *self.sim), &self.config, &mut self.synth);
            (self.engineer).update(self.runtime.handle(), sim, config, synth, None, busy);
        }

        /// Synthesizes the last speech given to the synthesizer as `speech`
        fn synthesized(&mut self, speech: anyhow::Result<Speech>) {
            let synthesis = self.engineer.synthesis.as_mut().unwrap();
            let output = synthesis.last_mut().unwrap().speech.take().unwrap();
            output.send(speech).unwrap();
        }

        /// Nothing on its way to the radio, or on it
        fn line_empty(&self) -> bool {
            self.engineer.line.is_empty() && self.engineer.incoming.is_empty()
        }
    }

    #[test]
    fn proactive_call_waits_for_the_spotter_and_a_straight() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.engineer.track = Some(braking());
        let call = proactive_call(1, proactive::CallPriority::Normal);
        scripted.strategy_says(call);
        // Synthesized in the pilot's language, in one piece
        let synthesis = scripted.engineer.synthesis.as_ref().unwrap();
        let last = synthesis.last().unwrap();
        assert_eq!(
            (last.lang, last.text.as_str()),
            (arrstr!("en"), "Box this lap for wets.")
        );
        scripted.synthesized(Ok(piece()));

        // Ready while the spotter speaks: it waits, even on a straight
        scripted.engineer.track = Some(straight());
        for _ in 0..3 {
            scripted.frame_spotting(true);
        }
        assert!(scripted.engineer.synthesizing.is_empty());
        assert!(scripted.line_empty());
        // Braking: it waits for a straight
        scripted.engineer.track = Some(braking());
        scripted.frame_spotting(false);
        assert!(scripted.line_empty());
        assert!(scripted.engineer.outcomes.is_empty());

        // On a straight it plays: no speaker to play on, so it's dropped unheard, and the chat
        // doesn't have it
        let played = no_speaker(&scripted.engineer);
        scripted.engineer.track = Some(straight());
        scripted.frame_spotting(false);
        assert_eq!(no_speaker(&scripted.engineer), played + 1);
        assert_eq!(scripted.engineer.outcomes, [dropped(1)]);
        let said = (scripted.engineer.chat.iter()).any(|e| e.text == "Box this lap for wets.");
        assert!(!said);
    }

    #[test]
    fn proactive_call_that_cant_be_spoken_is_dropped() {
        // No voice
        let mut scripted = Scripted::recorded();
        let call = proactive_call(1, proactive::CallPriority::Normal);
        scripted.strategy_says(call.clone());
        assert_eq!(scripted.engineer.outcomes, [dropped(1)]);
        assert!(scripted.engineer.synthesizing.is_empty());

        // Its synthesis failed
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.engineer.track = Some(straight());
        scripted.strategy_says(call);
        scripted.synthesized(Err(anyhow::anyhow!("no voice model")));
        scripted.until("taken in", |s| s.engineer.synthesizing.is_empty());
        assert_eq!(scripted.engineer.outcomes, [dropped(1)]);
        assert!(scripted.line_empty());
    }

    #[test]
    fn a_normal_call_written_before_the_pilots_question_goes_unsaid() {
        use proactive::CallPriority::{Normal, Urgent};
        use tool::{Progress, RaceNow};
        // Asking in a race records the question's session time; a transient missing snapshot
        // keeps it
        let mut asked = Scripted::recorded_with(VOICES);
        asked.engineer.progress = Some(Progress {
            race: Some(RaceNow {
                session_time_s: 105.0,
                ..RaceNow::default()
            }),
            ..Progress::default()
        });
        asked.ask("Any damage?");
        assert_eq!(asked.engineer.pilot_asked_s, Some(105.0));
        asked.finish(Act::Reply);
        asked.engineer.progress = Some(Progress::default());
        asked.ask("Fuel left?");
        assert_eq!(asked.engineer.pilot_asked_s, Some(105.0));
        asked.finish(Act::Reply);

        // The call was written at 100 s, the pilot asked at 105 s
        for (priority, plays) in [(Normal, false), (Urgent, true)] {
            let mut scripted = Scripted::recorded_with(VOICES);
            scripted.engineer.track = Some(straight());
            scripted.engineer.pilot_asked_s = Some(105.0);
            scripted.strategy_says(proactive_call(1, priority));
            scripted.synthesized(Ok(piece()));
            let played = no_speaker(&scripted.engineer);
            scripted.until("taken in", |s| s.engineer.synthesizing.is_empty());
            scripted.frame();
            // Played with no speaker to play on, it's dropped unheard too
            assert_eq!(no_speaker(&scripted.engineer) > played, plays, "{priority:?}");
            assert_eq!(scripted.engineer.outcomes, [dropped(1)], "{priority:?}");
        }
    }

    #[test]
    fn stopping_the_game_or_a_new_session_drops_the_waiting_call() {
        for how in ["game stopped", "new session"] {
            // Waiting for a straight, or still being synthesized
            for synthesized in [true, false] {
                let mut scripted = Scripted::recorded_with(VOICES);
                scripted.engineer.track = Some(braking());
                let call = proactive_call(1, proactive::CallPriority::Normal);
                scripted.strategy_says(call);
                if synthesized {
                    scripted.synthesized(Ok(piece()));
                }
                scripted.frame();
                assert!(scripted.engineer.outcomes.is_empty());
                match how {
                    "game stopped" => {
                        let _entered = scripted.runtime.enter();
                        let (config, synth) = (&scripted.config, &mut scripted.synth);
                        let rt = scripted.runtime.handle();
                        scripted.engineer.update(rt, None, config, synth, None, false);
                    }
                    _ => scripted.new_game_session(),
                }
                let outcomes = &scripted.engineer.outcomes;
                assert_eq!(*outcomes, [dropped(1)], "{how}, {synthesized}");
            }
        }
    }

    #[test]
    fn urgent_call_goes_into_a_pilot_answers_gap() {
        use proactive::CallPriority::{Normal, Urgent};
        for priority in [Normal, Urgent] {
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            // Braking, and the pilot's answer thought about
            engineer.track = Some(braking());
            let (_send, thinking) = being_written();
            engineer.line.push_back(thinking);
            let now = engineer.now();
            engineer.scheduler.enqueue_proactive(proactive_call(1, priority), now);
            let audio = scheduler::ReadyAudio {
                payload: piece(),
                duration_s: 5.0,
            };
            assert!(engineer.scheduler.set_proactive_ready(1, audio));
            // Only just waiting: a pause between its sentences, not yet a gap
            engineer.fill_gap(Instant::now());
            engineer.release_parked(false);
            assert!(engineer.incoming.is_empty());
            // Waiting long enough to be a gap
            engineer.line[0].waiting_since = Some(Instant::now() - GAP_AFTER);
            engineer.release_parked(false);
            engineer.admit(1.0);
            if priority == Normal {
                // It waits for the line and a straight
                assert_eq!(engineer.line.len(), 1);
                continue;
            }
            // An urgent call joins the line, and goes in the pilot answer's gap at once
            assert_eq!(engineer.line.len(), 2);
            engineer.fill_gap(Instant::now());
            assert_eq!(engineer.line[0].proactive.as_ref().unwrap().0.id, 1);
        }
    }

    /// The pilot's answer thought about at the front of the line, and call 1 waiting behind it
    fn call_behind_an_answer(engineer: &mut Engineer) {
        let (send, thinking) = being_written();
        std::mem::forget(send);
        engineer.line.push_back(thinking);
        let mut playback = Playback::new(SpeechOutput::ready(piece()), true);
        let call = proactive_call(1, proactive::CallPriority::Urgent);
        playback.proactive = Some((call, engineer.now()));
        engineer.line.push_back(playback);
    }

    #[test]
    fn a_call_waiting_in_the_line_goes_when_its_no_longer_worth_saying() {
        // Another session since: out of date
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.track = Some(TrackNow { epoch: 2, ..straight() });
        call_behind_an_answer(&mut engineer);
        engineer.release_parked(false);
        assert_eq!(engineer.line.len(), 1);
        assert_eq!(engineer.outcomes, [dropped(1)]);
        // Still worth saying: it waits
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.track = Some(straight());
        call_behind_an_answer(&mut engineer);
        engineer.release_parked(false);
        assert_eq!(engineer.line.len(), 2);
        assert!(engineer.outcomes.is_empty());

        // A newer equal/higher-priority call or the game stopping: only one call is ever waiting
        for how in ["call", "game stopped"] {
            let mut scripted = Scripted::recorded_with(VOICES);
            scripted.engineer.track = Some(straight());
            call_behind_an_answer(&mut scripted.engineer);
            match how {
                "call" => {
                    let call = proactive_call(2, proactive::CallPriority::Urgent);
                    scripted.strategy_says(call);
                }
                _ => {
                    let _entered = scripted.runtime.enter();
                    let (config, synth) = (&scripted.config, &mut scripted.synth);
                    let rt = scripted.runtime.handle();
                    scripted.engineer.update(rt, None, config, synth, None, false);
                }
            }
            let waiting = (scripted.engineer.line.iter()).any(|p| p.proactive.is_some());
            assert!(!waiting, "{how}");
            assert_eq!(scripted.engineer.outcomes, [dropped(1)], "{how}");
        }

        // A Normal advisory call must NOT replace an unstarted Urgent call waiting in the line
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.engineer.track = Some(straight());
        call_behind_an_answer(&mut scripted.engineer);
        scripted.strategy_says(proactive_call(2, proactive::CallPriority::Normal));
        let waiting = (scripted.engineer.line.iter()).any(|p| {
            p.proactive
                .as_ref()
                .is_some_and(|(q, _)| q.id == 1 && q.candidate.priority == proactive::CallPriority::Urgent)
        });
        assert!(waiting, "Normal call must not drop waiting Urgent call 1");
        assert_eq!(scripted.engineer.outcomes, [dropped(2)]);
    }

    #[test]
    fn a_call_the_spotter_cut_into_carries_on_only_while_it_holds() {
        // Still the session it was written in, or another since
        for (epoch, kept) in [(1, true), (2, false)] {
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            engineer.track = Some(TrackNow { epoch, ..straight() });
            let mut playback = Playback::new(SpeechOutput::ready(piece()), true);
            let call = proactive_call(1, proactive::CallPriority::Normal);
            playback.proactive = Some((call, engineer.now()));
            playback.started = true;
            engineer.line.push_back(playback);
            engineer.hold(true);
            assert_eq!(engineer.line.len(), 1, "{epoch}");
            engineer.hold(false);
            assert_eq!(engineer.line.len(), usize::from(kept), "{epoch}");
            // Heard in part: it was reported played when it started, never dropped
            assert!(engineer.outcomes.is_empty(), "{epoch}");
        }
    }

    #[test]
    fn a_call_starting_to_play_is_reported_and_told() {
        use answer::transcript::{Role, TranscriptEntry};
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.proactive_played(3, "Box this lap for wets.".into());
        let played = CallOutcome {
            id: 3,
            status: CallStatus::Played,
        };
        assert_eq!(engineer.outcomes, [played]);
        let entry = engineer.chat.last().unwrap();
        assert_eq!(
            (entry.speaker, entry.text.as_str()),
            (Speaker::Engineer, "Box this lap for wets.")
        );
        // Buffered until a cloud session opens, then drained into its SpokenTranscript
        let transcript = engineer.take_spoken_transcript();
        assert_eq!(
            transcript.for_answer(),
            [TranscriptEntry {
                role: Role::Assistant,
                text: "[Proactive call] Box this lap for wets.".into(),
            }]
        );
        assert!(engineer.take_spoken_transcript().for_answer().is_empty());

        // Cleared if a new session starts before any question is asked
        engineer.proactive_played(4, "Stay out.".into());
        engineer.new_session();
        assert!(engineer.take_spoken_transcript().for_answer().is_empty());
    }

    #[test]
    fn disabling_strategy_calls_drops_parked_strategy_call() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.engineer.track = Some(braking());
        scripted.strategy_says(proactive_call(
            11,
            proactive::CallPriority::Normal,
        ));
        scripted.synthesized(Ok(piece()));
        scripted.frame();
        assert!(scripted.engineer.outcomes.is_empty());

        // Turning off strategy calls drops the parked call instead of playing it on a straight
        let played = no_speaker(&scripted.engineer);
        (scripted.config).update(|raw| raw.strategy_calls.set(false));
        scripted.engineer.track = Some(straight());
        scripted.frame();
        assert_eq!(no_speaker(&scripted.engineer), played);
        assert_eq!(scripted.engineer.outcomes, [dropped(11)]);
    }

    #[test]
    fn offline_signed_out_race_still_runs_controller_and_autopit() {
        use crate::sim::pit::{PitMenu, PitService, Resolved, StopOutcome, tests::menu};
        use crate::sqlite::Database;
        use std::sync::atomic::Ordering;

        struct RecordingPit {
            requested: AtomicU32,
        }

        impl PitService for RecordingPit {
            fn read(&self) -> anyhow::Result<PitMenu> {
                Ok(menu())
            }

            fn write(&self, _menu: &PitMenu, _change: &Resolved) -> anyhow::Result<()> {
                Ok(())
            }

            fn takes_stop_requests(&self) -> bool {
                true
            }

            fn request_stop(&self, request: bool) -> anyhow::Result<StopOutcome> {
                if request {
                    self.requested.fetch_add(1, Ordering::SeqCst);
                    Ok(StopOutcome::Requested)
                } else {
                    Ok(StopOutcome::Cancelled)
                }
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle().clone();

        let dir = tempfile::tempdir().unwrap();
        let recorder = bono_sim::recorder::Recorder::new(dir.path()).unwrap();
        recorder.flush();
        let path = recorder.active_path().unwrap();
        let one = std::num::NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(Database::read_only(Arc::new(path)), one, one);
        let pit = Arc::new(RecordingPit {
            requested: AtomicU32::new(0),
        });
        let mut sim = crate::sim::lmu_recording(pool, Some(pit.clone()));

        // Signed-out account (`None`), Bono Cloud default provider, Spanish voice configured.
        let config = Config::from_raw(
            serde_json::from_str(r#"{"voices":{"es":"voices/es.onnx"},"spoken_language":"es"}"#)
                .unwrap(),
        );
        let mut synth = Synthesizer::new(&rt, &crate::config::RawConfig::default());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.synthesis = Some(Vec::new());
        engineer.track = Some(straight());
        engineer.follow_recording(&rt, Some(&mut *sim), true);
        assert!(engineer.tool.as_ref().unwrap().has_strategy_engine());

        // Inject a live race tick with a flat tyre (no account, no lease, no network).
        engineer.progress = Some(Progress {
            seq: 1,
            epoch: Some(1),
            session_type: Some("race".into()),
            race: Some(tool::RaceNow {
                session_time_s: 120.0,
                lap: 5,
                phase: Some("green".into()),
                tire_flat_or_detached: true,
                front_compound: Some("Medium".into()),
                rear_compound: Some("Medium".into()),
                ..tool::RaceNow::default()
            }),
            ..Progress::default()
        });

        // Drive follow_race until the async autopit + localized fallback call completes.
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer.synthesis.as_ref().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "offline controller never emitted localized call"
            );
            engineer.follow_race(&rt, Some(&*sim), &config, &mut synth);
            std::thread::sleep(Duration::from_millis(10));
        }

        // Pit stop was requested via autopit without any account or cloud lease.
        assert_eq!(pit.requested.load(Ordering::SeqCst), 1);
        assert!(engineer.cloud_lease.is_none());
        let spoken = engineer.synthesis.as_ref().unwrap().last().unwrap();
        assert_eq!(spoken.lang, arrstr!("es"));
        assert_eq!(spoken.text, t!("radio.strategy_box_flat": "es"));

        runtime.block_on(engineer.quit(&rt)).unwrap();
        drop(recorder);
    }

    fn remark(id: u64) -> QueuedCommentary {
        QueuedCommentary {
            id,
            text: "Good lap, keep it there.".into(),
            lang: arrstr!("en"),
            epoch: 1,
            baseline_session_time_s: 100.0,
            allow_after_finish: false,
            warning: false,
            place: None,
        }
    }

    impl Scripted {
        /// On a recorded race with a voice, its account signed in to Bono Cloud, which
        /// `commentary` stands in for
        fn commenting() -> (Self, commentary::worker::tests::Asked) {
            use commentary::worker::tests::Website;
            let mut scripted = Self::build(VOICES, true);
            let base = reqwest::Url::parse("http://127.0.0.1:9/").unwrap();
            scripted.engineer.account = Some(crate::account::tests::signed_in(base, "access-token"));
            let (website, asked) = Website::new(provider::bono_cloud::CommentaryAccess::Subscriber);
            scripted.engineer.commentary.website = Some(website);
            scripted.engineer.track = Some(straight());
            scripted.frame();
            assert!(scripted.engineer.commentary.is_running());
            (scripted, asked)
        }

        /// The commentary has `remark` to say
        fn commentary_says(&mut self, remark: QueuedCommentary) {
            let _entered = self.runtime.enter();
            let (config, synth) = (&self.config, &mut self.synth);
            (self.engineer).say_remark(self.runtime.handle(), config, synth, remark);
        }

        /// The session as the commentary is told it, changed by `change` a snapshot later
        fn then(&mut self, change: impl FnOnce(&mut commentary::pulse::PulseSample)) {
            let progress = self.engineer.progress.as_mut().unwrap();
            progress.seq += 1;
            change(progress.pulse.as_mut().unwrap());
            let _entered = self.runtime.enter();
            let (sim, config, synth) = (Some(&*self.sim), &self.config, &mut self.synth);
            (self.engineer).follow_commentary(self.runtime.handle(), sim, config, synth);
        }
    }

    fn has_text(engineer: &Engineer, text: &str) -> bool {
        engineer.chat.iter().any(|entry| entry.text == text)
    }

    #[test]
    fn played_commentary_enters_spoken_transcript_and_chat_while_dropped_does_not() {
        let (mut scripted, _asked) = Scripted::commenting();
        // Ready on a straight, it's let go to play: with no speaker to play on, it's dropped
        scripted.commentary_says(remark(1));
        scripted.synthesized(Ok(piece()));
        scripted.frame();
        let engineer = &mut scripted.engineer;
        assert_eq!(engineer.remark_outcomes, [(1, CommentaryOutcome::Dropped)]);
        assert!(!has_text(engineer, "Good lap, keep it there."));
        let said = |engineer: &Engineer| {
            let session = engineer.session.as_ref().unwrap();
            lock(&session.transcript).for_answer()
        };
        assert!(said(engineer).is_empty());

        engineer.remark_played(remark(2));
        assert_eq!(engineer.remark_outcomes[1], (2, CommentaryOutcome::Played));
        let entry = engineer.chat.last().unwrap();
        assert_eq!(entry.speaker, Speaker::Engineer);
        assert_eq!(entry.text, "Good lap, keep it there.");
        assert_eq!(entry.detail.as_deref(), Some(t!("engineer.detail_commentary")));
        assert_eq!(said(engineer)[0].text, "[Proactive call] Good lap, keep it there.");
    }

    #[test]
    fn disabling_proactive_commentary_drops_parked_commentary() {
        let (mut scripted, _asked) = Scripted::commenting();
        scripted.engineer.track = Some(braking());
        // Waiting for a straight, then still being synthesized
        for (id, synthesized) in [(1, true), (2, false)] {
            (scripted.config).update(|raw| raw.proactive_commentary.set(true));
            scripted.commentary_says(remark(id));
            if synthesized {
                scripted.synthesized(Ok(piece()));
            }
            scripted.frame();
            assert_eq!(scripted.engineer.remark_outcomes.len(), id as usize - 1);
            (scripted.config).update(|raw| raw.proactive_commentary.set(false));
            scripted.frame();
            let last = scripted.engineer.remark_outcomes.last();
            assert_eq!(last, Some(&(id, CommentaryOutcome::Dropped)));
            assert!(scripted.engineer.synthesizing.is_empty());
        }
        // The mood is still followed, for the style
        assert!(scripted.engineer.commentary.is_running());
        // Signing out ends it all
        scripted.engineer.account = None;
        scripted.frame();
        assert!(!scripted.engineer.commentary.is_running());
    }

    #[test]
    fn spotter_interrupting_playing_commentary_resumes_only_while_it_holds() {
        let playing = |engineer: &mut Engineer, r: QueuedCommentary| {
            let mut playback = Playback::new(SpeechOutput::ready(piece()), true);
            playback.remark = Some((r, engineer.now()));
            playback.started = true;
            engineer.line.push_back(playback);
            assert!(engineer.is_speaking());
        };

        // Still the session it was written in, or another since: spotter pauses it, and on release
        // it resumes if still valid or drops if stale
        for (epoch, kept) in [(1, true), (2, false)] {
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            engineer.track = Some(TrackNow { epoch, ..straight() });
            playing(&mut engineer, remark(1));
            engineer.hold(true);
            assert_eq!(engineer.line.len(), 1, "epoch {epoch}");
            assert!(engineer.line[0].held, "epoch {epoch}");
            engineer.hold(false);
            assert_eq!(engineer.line.len(), usize::from(kept), "epoch {epoch}");
            if kept {
                assert!(!engineer.line[0].held, "epoch {epoch}");
            }
            // Heard in part: reported when it started, never dropped
            assert!(engineer.remark_outcomes.is_empty(), "epoch {epoch}");
        }

        // Car trouble arising during the spotter call drops the remainder on release
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.track = Some(straight());
        playing(&mut engineer, remark(1));
        engineer.hold(true);
        assert_eq!(engineer.line.len(), 1);
        engineer.car_trouble_since_s = Some(105.0);
        engineer.hold(false);
        assert!(engineer.line.is_empty());
        assert!(engineer.remark_outcomes.is_empty());

        // Losing the position a pass/battle remark is about drops it on release
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.frame();
        scripted.engineer.track = Some(straight());
        playing(
            &mut scripted.engineer,
            QueuedCommentary {
                place: Some(3),
                ..remark(1)
            },
        );
        scripted.engineer.hold(true);
        scripted.engineer.progress.as_mut().unwrap().pulse.as_mut().unwrap().class_position =
            Some(4);
        scripted.engineer.hold(false);
        assert!(scripted.engineer.line.is_empty());
        assert!(scripted.engineer.remark_outcomes.is_empty());

        // Crossing into another epoch while paused off track (track = None) drops the remark
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        playing(&mut engineer, remark(1));
        engineer.hold(true);
        engineer.epoch_crossed = true;
        engineer.release_parked(true);
        assert!(engineer.line.is_empty());
        assert!(engineer.remark_outcomes.is_empty());

        // Unstarted remark held by the spotter and going stale is reported Dropped
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.track = Some(TrackNow { epoch: 2, ..straight() });
        let mut playback = Playback::new(SpeechOutput::ready(piece()), true);
        playback.remark = Some((remark(7), engineer.now()));
        engineer.line.push_back(playback);
        engineer.hold(true);
        assert_eq!(engineer.line.len(), 1);
        engineer.hold(false);
        assert!(engineer.line.is_empty());
        assert_eq!(engineer.remark_outcomes, [(7, CommentaryOutcome::Dropped)]);

        // The pilot talking or the talk button's beep drops a playing or spotter-paused remark
        let drops: [fn(&mut Engineer); 2] = [|e| e.talk(true), |e| e.beep(true)];
        for drop_via in drops {
            for paused in [false, true] {
                let mut engineer = Engineer::new(reqwest::Client::new(), None);
                engineer.track = Some(straight());
                playing(&mut engineer, remark(1));
                if paused {
                    engineer.hold(true);
                    assert_eq!(engineer.line.len(), 1);
                }
                drop_via(&mut engineer);
                assert!(engineer.line.is_empty(), "paused: {paused}");
                // It was heard: reported when it started, not dropped
                assert!(engineer.remark_outcomes.is_empty(), "paused: {paused}");
            }
        }

        // Strategy urgent call cuts in too; a normal one waits for its end
        for (priority, cut) in [(CallPriority::Urgent, true), (CallPriority::Normal, false)] {
            let mut scripted = Scripted::recorded_with(VOICES);
            playing(&mut scripted.engineer, remark(1));
            scripted.strategy_says(proactive_call(1, priority));
            assert_eq!(scripted.engineer.line.is_empty(), cut);
        }
    }

    #[test]
    fn a_moment_on_track_is_remarked_on_with_the_radio_before_it() {
        let (mut scripted, mut asked) = Scripted::commenting();
        scripted.engineer.remark_played(remark(0));
        // A session the test tells
        let sample = commentary::worker::tests::sample("race");
        scripted.then(|pulse| *pulse = sample);
        scripted.then(|pulse| pulse.player_finished = true);
        let next = commentary::worker::tests::next(&mut asked);
        let (request, answer) = scripted.runtime.block_on(next);
        let request = request.request;
        assert!(request.question.starts_with("Moment: "));
        assert_eq!(request.transcript.len(), 1);
        assert_eq!(request.reply_language.code, "en");
        answer.send(Ok("That's the flag. Strong drive.".into())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while scripted.engineer.synthesizing.is_empty() {
            assert!(Instant::now() < deadline, "never synthesized");
            std::thread::sleep(Duration::from_millis(1));
            scripted.then(|_| {});
        }
        let last = scripted.engineer.synthesis.as_ref().unwrap().last().unwrap();
        assert_eq!(last.text, "That's the flag. Strong drive.");
    }

    #[test]
    fn the_commentary_breathes_after_answers_and_knows_the_pilot_asked_until_the_session_ends() {
        let (mut scripted, _asked) = Scripted::commenting();
        assert_eq!(scripted.engineer.quiet, QuietState::default());
        assert!(!scripted.engineer.pilot_asked);
        scripted.message("Gap behind?");
        scripted.then(|pulse| pulse.session_time_s = 500.0);
        assert_eq!(scripted.engineer.quiet.last_qa_finished_s, Some(500.0));
        assert!(scripted.engineer.pilot_asked);
        scripted.finish(Act::Say("Two seconds.".into()));
        scripted.engineer.proactive_played(1, "Box this lap.".into());
        assert!(scripted.engineer.quiet.last_analyst_played_s.is_some());

        // Times of another session mean nothing in the next, and its trial is its own
        scripted.new_game_session();
        scripted.until("in the next session", |s| !s.engineer.pilot_asked);
        assert_eq!(scripted.engineer.quiet.last_analyst_played_s, None);
    }

    #[test]
    fn scheduled_turn_cancels_in_flight_commentary() {
        let (mut scripted, mut asked) = Scripted::commenting();
        let sample = commentary::worker::tests::sample("race");
        scripted.then(|pulse| *pulse = sample);
        scripted.then(|pulse| pulse.player_finished = true);
        let (_, answer) = scripted
            .runtime
            .block_on(commentary::worker::tests::next(&mut asked));

        // Start a scheduled turn without advancing progress.seq: commentary cancels immediately
        scripted.scheduled_running();
        scripted.frame();
        scripted.runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !answer.is_closed() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "scheduled turn did not cancel in-flight commentary"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert!(answer.send(Ok("Good race.".into())).is_err());
    }

    #[test]
    fn talking_and_hearing_hold_commentary_and_transcript_is_trimmed() {
        let (mut scripted, mut asked) = Scripted::commenting();
        // Populate more than 1 exchange and more than 3 proactive calls
        {
            let session = scripted.engineer.session.as_ref().unwrap();
            let mut transcript = lock(&session.transcript);
            transcript.push_exchange("Old Q?".into(), "Old A.".into());
            for i in 0..4 {
                transcript.push_proactive_call(format!("call {i}"));
            }
            transcript.push_exchange("Latest Q?".into(), "Latest A.".into());
        }

        // Start a session, then hold the talk button before a chequered-flag moment arrives
        let sample = commentary::worker::tests::sample("race");
        scripted.then(|pulse| *pulse = sample);
        scripted.engineer.talk(true);
        scripted.then(|pulse| pulse.player_finished = true);
        scripted
            .runtime
            .block_on(commentary::worker::tests::nothing(&mut asked));

        // Release PTT: `hearing` still holds commentary for HEARING_WAIT
        scripted.engineer.talk(false);
        assert!(scripted.engineer.hearing.is_some());
        scripted.then(|pulse| pulse.session_time_s += 2.0);
        scripted
            .runtime
            .block_on(commentary::worker::tests::nothing(&mut asked));

        // Once HEARING_WAIT elapses with no transcription, commentary fires with trimmed transcript
        scripted.wait(HEARING_WAIT);
        scripted.then(|pulse| pulse.session_time_s += 15.0);
        let (remark, _) = scripted
            .runtime
            .block_on(commentary::worker::tests::next(&mut asked));
        let texts: Vec<&str> = remark
            .request
            .transcript
            .iter()
            .map(|e| e.text.as_str())
            .collect();
        assert_eq!(
            texts,
            [
                "[Proactive call] call 1",
                "[Proactive call] call 2",
                "[Proactive call] call 3",
                "Latest Q?",
                "Latest A.",
            ]
        );
    }

    #[test]
    fn scheduled_answer_waits_for_a_straight() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.engineer.track = Some(braking());
        scripted.scheduled_running();
        scripted.finish_scheduled(Act::Say("Marker: it's set.".into()));
        scripted.synthesize(piece());
        for _ in 0..3 {
            scripted.frame();
        }
        assert_eq!(scripted.answers_waiting().len(), 1);
        assert!(scripted.line_empty());
        // On a straight it plays (and finds no speaker to play on), its request resolved
        let played = no_speaker(&scripted.engineer);
        scripted.engineer.track = Some(straight());
        scripted.frame();
        assert_eq!(no_speaker(&scripted.engineer), played + 1);
        assert!(scripted.answers_waiting().is_empty());
        assert!(scripted.pending().is_empty());
    }

    #[test]
    fn ready_scheduled_answer_plays_while_a_pilot_question_is_thought_about() {
        // Its answer was ready before the pilot asked: the question doesn't drop it
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.scheduled_running();
        scripted.finish_scheduled(Act::Say("Marker: it's set.".into()));
        let turns = scripted.questions().len();
        scripted.ask("How are the tyres?");
        scripted.until("asked", |s| s.questions().len() > turns);
        assert!(scripted.engineer.is_thinking());
        assert_eq!(scripted.answers_waiting().len(), 1);

        // Ready while the pilot's answer has nothing to say yet: it goes first
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let (_send, thinking) = being_written();
        engineer.queue(thinking);
        let answer = scheduled_answer("Lap four: one minute forty two point three.");
        engineer.queue_scheduled(SpeechOutput::ready(piece()), answer, false);
        engineer.play(&config, None);
        // It played (and found no speaker to play on), the pilot's answer still to come
        assert_eq!(no_speaker(&engineer), 1);
        assert_eq!(engineer.incoming.len(), 1);
        assert!(engineer.incoming[0].writing);
    }

    #[test]
    fn stale_answer_is_dropped_at_the_front_and_noted() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.answer_waiting("Marker: it's set.");
        scripted.new_game_session();
        // Not checked while it waits for the pilot
        assert_eq!(scripted.answers_waiting().len(), 1);
        let played = no_speaker(&scripted.engineer);
        scripted.engineer.talk(false);
        scripted.frame();
        // Dropped without playing, and its request resolved
        assert!(scripted.answers_waiting().is_empty());
        assert_eq!(no_speaker(&scripted.engineer), played);
        assert!(scripted.pending().is_empty());
        assert_eq!(scripted.engineer.schedule().waiting(RequestId(1)), 0);
        assert!(scripted.engineer.schedule().conditions().is_empty());
        let tool = scripted.engineer.tool.clone().unwrap();
        assert!(tool.conditions().is_empty());
        // The chat says it wasn't said, and why
        let answer = (scripted.engineer.chat.iter())
            .rfind(|e| e.speaker == Speaker::Engineer)
            .unwrap();
        assert_eq!(answer.text, "Marker: it's set.");
        let detail = answer.detail.as_deref().unwrap();
        assert!(
            detail.ends_with(t!("engineer.detail_not_said_stale")),
            "{detail}"
        );

        // The model is told the pilot didn't hear it
        let turns = scripted.questions().len();
        scripted.ask("How are the tyres?");
        scripted.until("asked", |s| s.questions().len() > turns);
        let question = &scripted.questions()[turns];
        let note = unheard_note("Marker: it's set.", Unsaid::Stale);
        assert!(question.contains(&note), "{question}");
        assert!(
            note.contains("out of date") && !note.contains("  "),
            "{note}"
        );
    }

    #[test]
    fn a_cancelled_requests_answer_is_dropped_for_that_reason() {
        let mut scripted = Scripted::recorded_with(VOICES);
        let mut every = marker_set();
        every["repeat"] = serde_json::json!("every");
        scripted.answer_waiting_with(every, "Marker: it's set.");
        // The pilot cancels the request while its answer waits
        let turns = scripted.questions().len();
        scripted.ask("Forget the marker.");
        scripted.until("asked", |s| s.questions().len() > turns);
        scripted.schedule(cancel(RequestId(1))).unwrap();
        scripted.finish(Act::Reply);
        assert!(scripted.pending().is_empty());
        scripted.engineer.talk(false);
        scripted.frame();
        assert!(scripted.answers_waiting().is_empty());
        let answer = (scripted.engineer.chat.iter())
            .find(|e| e.speaker == Speaker::Engineer && e.text == "Marker: it's set.")
            .unwrap();
        let detail = answer.detail.as_deref().unwrap();
        assert!(
            detail.ends_with(t!("engineer.detail_not_said_gone")),
            "{detail}"
        );
        // Not said to be out of date
        let notes = scripted.notes();
        assert_eq!(notes, [unheard_note("Marker: it's set.", Unsaid::Gone)]);
        assert!(!notes[0].contains("out of date"), "{}", notes[0]);
    }

    #[test]
    fn a_note_is_not_told_to_a_conversation_started_over_since() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.answer_waiting("Marker: it's set.");
        scripted.new_game_session();
        // A new weekend: the next turn starts the conversation over (`auto_session`), held up
        // until the answer has been dropped, in the frame the turn started
        let state = scripted.engineer.session.as_ref().unwrap().state.clone();
        scripted.new_weekend();
        let held = state.blocking_lock();
        let turns = scripted.questions().len();
        scripted.ask("How are the tyres?");
        scripted.engineer.talk(false);
        scripted.frame();
        assert!(scripted.answers_waiting().is_empty());
        drop(held);
        scripted.until("asked", |s| s.questions().len() > turns);
        scripted.finish(Act::Reply);

        // The conversation started over never gave that answer
        let note = unheard_note("Marker: it's set.", Unsaid::Stale);
        let turns = scripted.questions().len();
        scripted.ask("Anything else?");
        scripted.until("asked", |s| s.questions().len() > turns);
        for question in &scripted.questions()[turns - 1..] {
            assert!(!question.contains(&note), "{question}");
        }
    }

    #[test]
    fn cut_off_turn_keeps_its_changes() {
        for stop in [StopReason::MaxTokens, StopReason::ContextWindowExceeded] {
            let mut scripted = Scripted::recorded();
            let turns = scripted.scheduled_running();
            // It confirmed an add, then ran out before it said anything: the conversation keeps
            // the exchange, so the add counts
            let added = scripted.schedule(fuel_every_lap()).unwrap();
            assert!(added.contains("#2"), "{added}");
            scripted.finish_scheduled(Act::End(stop, ""));
            assert_eq!(scripted.pending(), [RequestId(1), RequestId(2)], "{stop:?}");
            if stop == StopReason::MaxTokens {
                // Nothing was answered: tried again after a pause
                scripted.wait(schedule::RETRY_AFTER);
                let message = scripted.scheduled_asked(turns + 1);
                assert!(message.contains(MARKER), "{message}");
            }
        }
    }

    #[test]
    fn started_answer_is_never_dropped_as_stale() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.answer_waiting("Marker: it's set.");
        assert!(!scripted.engineer.is_speaking());
        // It had started playing when the pilot pressed the talk button
        scripted.engineer.line[0].started = true;
        assert!(scripted.engineer.is_speaking());
        scripted.new_game_session();
        let played = no_speaker(&scripted.engineer);
        scripted.engineer.talk(false);
        scripted.frame();
        // It carries on (and finds no speaker to play on), not dropped as stale
        assert_eq!(no_speaker(&scripted.engineer), played + 1);
        assert!(scripted.engineer.unheard.is_empty());
        assert!(scripted.answers_waiting().is_empty());
        assert!(scripted.pending().is_empty());
    }

    #[test]
    fn talk_button_pauses_and_release_resumes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let answer = scheduled_answer("Lap four: one minute forty two point three.");
        engineer.queue_scheduled(SpeechOutput::ready(piece()), answer, false);
        // Ready while the pilot talks: it waits at the front
        engineer.talk(true);
        engineer.play(&config, None);
        engineer.play(&config, None);
        assert_eq!(engineer.line.len(), 1);
        assert!(engineer.line[0].held);
        assert_eq!(no_speaker(&engineer), 0);
        // The spotter speaking keeps it paused once the pilot lets go
        engineer.hold(true);
        engineer.talk(false);
        engineer.play(&config, None);
        assert!(engineer.line[0].held);
        assert_eq!(no_speaker(&engineer), 0);
        // Released, it plays (and finds no speaker to play on)
        engineer.hold(false);
        assert!(!engineer.line[0].held);
        engineer.play(&config, None);
        assert_eq!(no_speaker(&engineer), 1);
    }

    #[test]
    fn clearing_drops_waiting_scheduled_answers() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        for how in ["new session", "new weekend", "simulator stopped"] {
            // Being synthesized, synthesized and waiting in the scheduler, or in the line
            for in_line in ["synthesizing", "parked", "in line"] {
                let mut scripted = Scripted::recorded_with(VOICES);
                scripted.scheduled_running();
                scripted.finish_scheduled(Act::Say("Marker: it's set.".into()));
                if in_line != "synthesizing" {
                    scripted.engineer.talk(true);
                    scripted.synthesize(piece());
                }
                if in_line == "in line" {
                    scripted.release_answer();
                }
                assert_eq!(scripted.answers_waiting().len(), 1);
                match how {
                    "new session" => scripted.engineer.new_session(),
                    "new weekend" => {
                        begin_epoch(&scripted.recording(), 1, EpochReason::Cleared).unwrap();
                        scripted.tick();
                    }
                    _ => {
                        let _entered = scripted.runtime.enter();
                        let (config, synth) = (&scripted.config, &mut scripted.synth);
                        let rt = scripted.runtime.handle();
                        scripted.engineer.update(rt, None, config, synth, None, false);
                    }
                }
                assert!(scripted.answers_waiting().is_empty(), "{how}, {in_line}");
                assert!(scripted.pending().is_empty(), "{how}, {in_line}");
                assert!(scripted.engineer.unheard.is_empty(), "{how}, {in_line}");
            }
        }
    }

    #[test]
    fn played_answer_resolves_its_requests() {
        let mut scripted = Scripted::recorded_with(VOICES);
        // Out of date once there's a flag: a condition checked while its answer waits
        scripted
            .recording()
            .execute_batch("CREATE TABLE flag (x)")
            .unwrap();
        let mut request = marker_set();
        let flag = "SELECT 1 FROM recording.flag";
        request["stale_after"] = serde_json::json!({"kind": "condition", "query": flag});
        scripted.answer_waiting_with(request, "Marker: it's set.");
        // The one-shot stays, its staleness checked, until its answer has played
        assert_eq!(scripted.engineer.schedule().conditions().len(), 1);
        let tool = scripted.engineer.tool.clone().unwrap();
        assert_eq!(tool.conditions().len(), 1);
        // As if it had played all it had: its speech ends there
        let front = &mut scripted.engineer.line[0];
        front.sentences = SentenceQueue::default();
        front.started = true;
        drop(
            scripted.engineer.synthesis.as_mut().unwrap()[0]
                .speech
                .take(),
        );
        let played = no_speaker(&scripted.engineer);
        scripted.engineer.talk(false);
        scripted.frame();
        assert!(scripted.answers_waiting().is_empty());
        assert_eq!(no_speaker(&scripted.engineer), played);
        assert_eq!(scripted.engineer.schedule().waiting(RequestId(1)), 0);
        assert!(scripted.pending().is_empty());
        assert!(scripted.engineer.schedule().conditions().is_empty());
        assert!(tool.conditions().is_empty());
    }

    #[test]
    fn an_incomplete_scheduled_answer_is_followed_by_the_tone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let answer = scheduled_answer("Lap four: one minute forty two point three, and");
        engineer.queue_scheduled(SpeechOutput::ready(piece()), answer, true);
        engineer.admit(1.0);
        // As if it had played all it had
        engineer.line[0].sentences = SentenceQueue::default();
        engineer.line[0].started = true;
        engineer.play(&config, None);
        assert_eq!(engineer.line.len(), 1, "the tone follows the answer");
        let tone = &mut engineer.line[0];
        assert!(tone.complete && tone.scheduled.is_none());
        let Poll::Ready(Some(Ok(tone))) = tone.speech.try_next() else {
            panic!("the tone must follow the answer");
        };
        assert_eq!(tone.samples, Speech::no_beep(1.0).samples);

        // One whose synthesis gave nothing has no tone: the pilot didn't ask
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let (send, speech) = SpeechOutput::channel();
        drop(send);
        engineer.queue_scheduled(speech, scheduled_answer("And"), true);
        engineer.admit(1.0);
        assert!(!engineer.is_speaking());
        assert!(engineer.incoming.is_empty() && engineer.line.is_empty());
    }

    #[test]
    fn a_scheduled_answer_that_cannot_be_synthesized_is_resolved() {
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.scheduled_running();
        scripted.finish_scheduled(Act::Say("Marker: it's set.".into()));
        let synthesis = scripted.engineer.synthesis.as_mut().unwrap();
        let output = synthesis[0].speech.take().unwrap();
        output
            .send(Err(anyhow::anyhow!("no voice loaded")))
            .unwrap();
        scripted.until("dropped", |s| s.answers_waiting().is_empty());
        let error = t!("engineer.error_synthesizing", error = "no voice loaded");
        assert!(scripted.noticed(&error));
        // No tone: the pilot didn't ask
        assert!(!scripted.engineer.is_speaking());
        assert!(scripted.pending().is_empty());
        assert_eq!(scripted.engineer.schedule().waiting(RequestId(1)), 0);
    }

    /// A scheduled answer playing on a speaker: the talk button pauses it, it isn't dropped
    /// once it's started however out of date it gets, and once it's played out its request is
    /// resolved.
    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn a_scheduled_answer_pauses_resumes_and_plays_out() {
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        // A fifth of a second: long enough to be paused partway
        let speech = Speech {
            samples: vec![0.0; 4410],
            sample_rate: 22050,
        };
        let device = audio.open_playback_device(&speech.spec()).unwrap();
        let mut scripted = Scripted::recorded_with(VOICES);
        scripted.scheduled_running();
        scripted.finish_scheduled(Act::Say("Marker: it's set.".into()));
        let play_until = |scripted: &mut Scripted, done: fn(&Scripted) -> bool| {
            let _entered = scripted.runtime.enter();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(scripted) {
                assert!(Instant::now() < deadline, "it never got there");
                let rt = scripted.runtime.handle();
                let (sim, config) = (Some(&mut *scripted.sim), &scripted.config);
                let synth = &mut scripted.synth;
                scripted
                    .engineer
                    .update(rt, sim, config, synth, Some(&device), false);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let output = scripted.engineer.synthesis.as_mut().unwrap()[0]
            .speech
            .take();
        output.unwrap().send(Ok(speech)).unwrap();
        play_until(&mut scripted, |s| {
            (s.engineer.line.front()).is_some_and(|playback| playback.started)
        });
        assert!(scripted.engineer.is_speaking());

        scripted.engineer.talk(true);
        assert!(scripted.engineer.line[0].held);
        scripted.new_game_session();
        assert_eq!(scripted.answers_waiting().len(), 1);
        scripted.engineer.talk(false);
        assert!(!scripted.engineer.line[0].held);
        let played = no_speaker(&scripted.engineer);
        play_until(&mut scripted, |s| s.answers_waiting().is_empty());
        assert!(scripted.engineer.unheard.is_empty());
        assert_eq!(no_speaker(&scripted.engineer), played);
        assert_eq!(scripted.engineer.schedule().waiting(RequestId(1)), 0);
        assert!(scripted.engineer.schedule().conditions().is_empty());
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            let _entered = self.runtime.enter();
            let quit = self.engineer.quit(self.runtime.handle());
            let _ = self.runtime.block_on(quit);
        }
    }

    /// A scripted engineer that acknowledges slow answers after the real delay.
    fn acknowledging() -> Scripted {
        let mut scripted = Scripted::new();
        scripted.engineer.acknowledge_after =
            Some(ACKNOWLEDGE_AFTER.saturating_sub(ACKNOWLEDGE_LEAD));
        scripted
    }

    /// A scripted engineer whose acknowledgement fires without waiting, for non-timing tests.
    fn acknowledging_immediately() -> Scripted {
        let mut scripted = Scripted::new();
        scripted.engineer.acknowledge_after = Some(Duration::ZERO);
        scripted
    }

    /// Waits for the app's acknowledgement in the chat.
    fn until_acknowledged(scripted: &mut Scripted) {
        scripted.until("acknowledged", |s| {
            s.answer().is_some_and(|e| e.text.starts_with("Copiado, lo miro.\n"))
        });
    }

    #[test]
    fn acknowledges_a_slow_answer() {
        let mut scripted = acknowledging();
        let heard = Instant::now();
        // Slow transcription before `hear` must not make the acknowledgement fire immediately
        scripted.hear_ago("¿Cómo van los neumáticos?", ACKNOWLEDGE_AFTER);
        until_acknowledged(&mut scripted);
        assert!(heard.elapsed() > ACKNOWLEDGE_AFTER / 2, "{:?}", heard.elapsed());
        scripted.acts.send(Act::Write("Delanteros bien.")).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, "Delanteros bien."));
        assert_eq!(scripted.answer().unwrap().text, "Copiado, lo miro.\nDelanteros bien.");
    }

    #[test]
    fn acknowledges_while_the_question_waits_its_turn() {
        let mut scripted = acknowledging_immediately();
        let state = scripted.engineer.session.as_ref().unwrap().state.clone();
        // The conversation is busy: the question can't be briefed, let alone asked
        let busy = scripted.runtime.block_on(state.lock_owned());
        scripted.hear_ago("¿Cómo van los neumáticos?", Duration::ZERO);
        until_acknowledged(&mut scripted);
        assert!(scripted.questions().is_empty());
        drop(busy);
        scripted.acts.send(Act::Write("Delanteros bien.")).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, "Delanteros bien."));
        assert_eq!(scripted.answer().unwrap().text, "Copiado, lo miro.\nDelanteros bien.");
    }

    #[test]
    fn a_quick_answer_is_not_acknowledged() {
        let mut scripted = acknowledging();
        // Even if transcription took `ACKNOWLEDGE_AFTER`, a quick model reply beats the timer
        scripted.hear_ago("¿Cómo van los neumáticos?", ACKNOWLEDGE_AFTER);
        scripted.acts.send(Act::Write("Delanteros bien.")).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, "Delanteros bien."));
        assert_eq!(scripted.answer().unwrap().text, "Delanteros bien.");
    }

    #[test]
    fn keeps_an_answer_written_before_a_schedule_or_pit_call() {
        // What came before tools that only act answered; before any query, it acknowledged
        const ANSWERED: &str = "Copiado, lo miro.\nDelanteros bien.\nHecho.";
        const ACKNOWLEDGED: &str = "Copiado, lo miro.\nHecho.";
        let groups = [
            (Act::Tools(&[ScheduleTool::NAME]), ANSWERED),
            (Act::Pit("change"), ANSWERED),
            (Act::Pit("request_stop"), ANSWERED),
            (Act::Tools(&[PitTool::NAME, ScheduleTool::NAME]), ANSWERED),
            (Act::Tools(&[ScheduleTool::NAME, EngineerTool::NAME]), ACKNOWLEDGED),
            // Only looks at the menu
            (Act::Pit("read"), ACKNOWLEDGED),
            // Its calls didn't run, and it's asked again
            (Act::Unanswered, ACKNOWLEDGED),
        ];
        for (i, (tools, heard)) in groups.into_iter().enumerate() {
            let mut scripted = acknowledging_immediately();
            scripted.hear_ago("¿Delanteros? Y avísame al final de la vuelta.", Duration::ZERO);
            until_acknowledged(&mut scripted);
            let acts = [Act::Write("Delanteros bien.\n"), tools, Act::Write("Hecho.")];
            for act in acts {
                scripted.acts.send(act).unwrap();
            }
            scripted.finish(Act::End(StopReason::EndTurn, "Delanteros bien.\n\nHecho."));
            assert_eq!(scripted.answer().unwrap().text, heard, "group {i}");
        }
    }

    #[test]
    fn a_turn_that_only_acknowledged_sounds_the_tone() {
        const QUERY: Act = Act::Tools(&[EngineerTool::NAME]);
        const ACTS: Act = Act::Tools(&[PitTool::NAME, ScheduleTool::NAME]);
        let scripts = [
            (vec![QUERY], true),
            (vec![QUERY, QUERY], true),
            (vec![Act::Tools(&[ScheduleTool::NAME, EngineerTool::NAME])], true),
            // What came before tools that only act answered
            (vec![ACTS], false),
            (vec![QUERY, Act::Write("Todos bien.\n"), ACTS], false),
            (vec![QUERY, Act::Write("Delanteros bien.\n"), QUERY], true),
            (vec![Act::Pit("change")], false),
            // It only looked at the menu
            (vec![Act::Pit("read")], true),
            (vec![Act::Pit("read"), Act::Write("Todos bien.")], false),
            // Its calls didn't run, and it was asked again
            (vec![Act::Unanswered], true),
            (vec![Act::Unanswered, Act::Write("Todos bien.")], false),
            // A question joined it
            (vec![ACTS, Act::TakeSteer], true),
            (vec![ACTS, Act::TakeSteer, ACTS], true),
            (vec![ACTS, Act::TakeSteer, Act::Write("Todos bien.")], false),
            (vec![QUERY, Act::TakeSteer], true),
            (vec![QUERY, Act::TakeSteer, Act::Write("Todos bien.")], false),
        ];
        for (i, (acts, tone)) in scripts.into_iter().enumerate() {
            let mut scripted = Scripted::new();
            // Whatever is to be played stays in line
            scripted.engineer.spotter_held = true;
            scripted.hear_ago("¿Cómo van los neumáticos?", Duration::ZERO);
            scripted.acts.send(Act::Write("Copio, lo miro.\n\n")).unwrap();
            scripted.until("acknowledged", |s| s.answer().is_some());
            if acts.iter().any(|act| matches!(act, Act::TakeSteer)) {
                scripted.hear_ago("¿Y los traseros?", Duration::ZERO);
            }
            for act in acts {
                scripted.acts.send(act).unwrap();
            }
            scripted.finish(Act::End(StopReason::EndTurn, "Copio, lo miro.\n\n"));
            let tones = scripted.engineer.incoming.len() + scripted.engineer.line.len();
            assert_eq!(tones, usize::from(tone), "script {i}");
        }
    }

    #[test]
    fn a_failed_turn_keeps_what_it_held() {
        let mut scripted = acknowledging_immediately();
        scripted.hear_ago("¿Cómo van los neumáticos?", Duration::ZERO);
        until_acknowledged(&mut scripted);
        scripted.acts.send(Act::Write("Los delanteros")).unwrap();
        scripted.finish(Act::Fail);
        let answer = scripted.answer().unwrap();
        assert_eq!(answer.text, "Copiado, lo miro.\nLos delanteros");
        assert_eq!(answer.detail.as_deref(), Some(t!("engineer.detail_cut_off")));
    }

    #[test]
    fn a_steering_question_is_not_acknowledged_again() {
        let mut scripted = acknowledging_immediately();
        scripted.hear_ago("¿Cómo van los neumáticos?", Duration::ZERO);
        until_acknowledged(&mut scripted);
        scripted.hear_ago("¿Y los traseros?", Duration::ZERO);
        // The running turn takes it, and answers both
        scripted.acts.send(Act::TakeSteer).unwrap();
        scripted.acts.send(Act::Write("Todos bien.")).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, "Todos bien."));
        let acknowledged = (scripted.engineer.chat.iter())
            .filter(|e| e.text.contains("Copiado, lo miro."))
            .count();
        assert_eq!(acknowledged, 1);
        assert_eq!(scripted.answer().unwrap().text, "Copiado, lo miro.\nTodos bien.");
    }

    #[test]
    fn a_missed_question_waits_its_own_threshold() {
        let mut scripted = acknowledging_immediately();
        scripted.hear_ago("¿Cómo van los neumáticos?", Duration::ZERO);
        until_acknowledged(&mut scripted);
        scripted.hear_ago("¿Y los traseros?", ACKNOWLEDGE_AFTER);
        // The first turn ends without taking the steer: it's asked next, with the real delay
        scripted.engineer.acknowledge_after =
            Some(ACKNOWLEDGE_AFTER.saturating_sub(ACKNOWLEDGE_LEAD));
        let asked = Instant::now();
        scripted.acts.send(Act::Write("Delanteros bien.")).unwrap();
        scripted.acts.send(Act::End(StopReason::EndTurn, "Delanteros bien.")).unwrap();
        scripted.until("asked again", |s| s.questions().len() == 2);
        let answers = |s: &Scripted| {
            (s.engineer.chat.iter())
                .filter(|e| e.speaker == Speaker::Engineer)
                .count()
        };
        scripted.until("acknowledged again", |s| answers(s) == 2);
        // Not straight away, from the first question's release
        assert!(asked.elapsed() > ACKNOWLEDGE_AFTER / 2, "{:?}", asked.elapsed());
        assert_eq!(scripted.answer().unwrap().text, "Copiado, lo miro.\n");
        scripted.acts.send(Act::Write("Traseros bien.")).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, "Traseros bien."));
        assert_eq!(scripted.answer().unwrap().text, "Copiado, lo miro.\nTraseros bien.");
    }

    #[test]
    fn a_refused_turn_drops_its_left_over_steers() {
        for act in [Act::Refuse, Act::Fail] {
            let mut scripted = Scripted::new();
            scripted.ask("How are the fronts?");
            scripted.ask("No, I meant sector two.");
            scripted.acts.send(act).unwrap();
            // A turn for the steer would start in the frame the reply is handled
            scripted.until("answered", |s| !s.engineer.is_thinking());
            assert_eq!(scripted.questions().len(), 1);
        }
    }

    #[test]
    fn left_over_steers_start_over_once_the_conversation_is_full() {
        let mut scripted = Scripted::new();
        let full = scripted.engineer.session.as_ref().unwrap().state.clone();
        scripted.ask("How are the fronts?");
        scripted.ask("And the rears?");
        scripted.acts.send(Act::Full).unwrap();
        // Asked on a new conversation, or told why there isn't one (Bono Cloud, signed out)
        let error = t!(
            "engineer.error_starting",
            error = t!("provider.bono_cloud_sign_in")
        );
        scripted.until("started over", |s| {
            let restarted = (s.engineer.session.as_ref())
                .is_some_and(|session| !Arc::ptr_eq(&session.state, &full));
            let failed =
                (s.engineer.chat.iter()).any(|e| e.speaker == Speaker::Notice && e.text == error);
            restarted || failed
        });
        // Not on the full one
        assert_eq!(scripted.questions().len(), 1);
    }

    #[test]
    fn left_over_steers_are_answered_in_their_own_language() {
        // Voice paths only stand in for installed choices: nothing is synthesized
        let mut scripted =
            Scripted::with_config(r#"{"voices": {"en": "en.onnx", "es": "es.onnx"}}"#);
        let heard = |text: &str, lang| Heard::Question {
            text: text.into(),
            lang: Some(lang),
            released: Instant::now(),
        };
        scripted.hear(heard("How are the fronts?", arrstr!("en")));
        assert_eq!(scripted.engineer.turn.as_ref().unwrap().lang, arrstr!("en"));
        scripted.hear(heard("¿Y las traseras?", arrstr!("es")));
        scripted.acts.send(Act::Reply).unwrap();
        scripted.until("asked again", |s| s.questions().len() == 2);
        assert_eq!(scripted.engineer.turn.as_ref().unwrap().lang, arrstr!("es"));
    }

    #[test]
    fn hearing_nothing_keeps_the_turn() {
        let mut scripted = Scripted::new();
        scripted.ask("How are the fronts?");

        scripted.hear(Heard::Nothing);
        assert!(scripted.engineer.is_thinking());
        // "Say again", as the tone without a voice
        assert_eq!(scripted.engineer.incoming.len(), 1);

        scripted.hear(Heard::TooShort);
        assert!(scripted.engineer.is_thinking());
        assert_eq!(scripted.engineer.incoming.len(), 1);

        scripted.hear(Heard::Failed(anyhow::anyhow!("no audio")));
        assert!(scripted.engineer.is_thinking());
        assert_eq!(scripted.engineer.incoming.len(), 2);
        assert!(!scripted.cancelled());
    }

    /// A scripted engineer whose first question's speech failed, the tone for it waiting in the
    /// line (held, so whatever is to be played stays there).
    fn speech_failed() -> Scripted {
        let mut scripted = Scripted::new();
        scripted.engineer.spotter_held = true;
        scripted.ask("How are the fronts?");
        scripted.until("asked", |s| s.questions().len() == 1);
        fail_speech(&mut scripted);
        scripted
    }

    /// Fails the running turn's speech: the tone for it waits in the line.
    fn fail_speech(scripted: &mut Scripted) {
        let (speech, answer) = being_written();
        scripted.engineer.queue(answer);
        speech.send(Err(anyhow::anyhow!("no voice"))).unwrap();
        scripted.frame();
        assert_eq!(waiting(scripted), 1);
        assert!(scripted.engineer.line[0].complete);
    }

    /// How many answers and tones are to be played.
    fn waiting(scripted: &Scripted) -> usize {
        scripted.engineer.incoming.len() + scripted.engineer.line.len()
    }

    /// Has the running turn take the questions steering it.
    fn take_steer(scripted: &mut Scripted) {
        scripted.acts.send(Act::TakeSteer).unwrap();
        scripted.until("taken", |s| !s.asked.lock().unwrap().steered.is_empty());
    }

    #[test]
    fn a_question_taken_after_the_failed_speech_tone_gets_a_tone() {
        for end in [
            Act::End(StopReason::EndTurn, "All fine."),
            Act::End(StopReason::EndTurn, ""),
            Act::End(StopReason::MaxTokens, "All"),
            Act::Refuse,
            Act::Fail,
        ] {
            let mut scripted = speech_failed();
            // Played
            scripted.engineer.line.clear();
            scripted.ask("And the rears?");
            take_steer(&mut scripted);
            scripted.finish(end);
            assert_eq!(waiting(&scripted), 1);
        }

        // Another one it missed is asked next
        let mut scripted = speech_failed();
        scripted.engineer.line.clear();
        scripted.ask("And the rears?");
        take_steer(&mut scripted);
        scripted.ask("And the brakes?");
        scripted.acts.send(Act::Reply).unwrap();
        scripted.until("asked again", |s| s.questions().len() == 2);
        assert_eq!(waiting(&scripted), 1);

        // One asked before the tone heard it, whenever it's taken
        let mut scripted = Scripted::new();
        scripted.engineer.spotter_held = true;
        scripted.ask("How are the fronts?");
        scripted.until("asked", |s| s.questions().len() == 1);
        scripted.ask("And the rears?");
        fail_speech(&mut scripted);
        scripted.engineer.line.clear();
        take_steer(&mut scripted);
        scripted.finish(Act::Reply);
        assert_eq!(waiting(&scripted), 0);
    }

    /// What interrupts a turn, without the pilot asking for it.
    const INTERRUPTIONS: [fn(&mut Scripted); 3] = [
        // The recording's gone
        |s| {
            let _entered = s.runtime.enter();
            s.engineer.follow_recording(s.runtime.handle(), None, true);
        },
        // The game stopped
        |s| {
            let _entered = s.runtime.enter();
            let (config, synth) = (&s.config, &mut s.synth);
            (s.engineer).update(s.runtime.handle(), None, config, synth, None, false);
        },
        // The account signed out
        |s| {
            s.engineer.session.as_mut().unwrap().user = Some("pilot".into());
            s.frame();
        },
    ];

    #[test]
    fn an_interrupted_turn_whose_speech_failed_sounds_no_second_tone() {
        for (i, interrupt) in INTERRUPTIONS.into_iter().enumerate() {
            let mut scripted = speech_failed();
            scripted.engineer.line.clear();
            interrupt(&mut scripted);
            assert!(!scripted.engineer.is_thinking(), "interruption {i}");
            assert_eq!(waiting(&scripted), 0, "played, interruption {i}");

            let mut scripted = speech_failed();
            scripted.engineer.line[0].started = true;
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 0, "playing, interruption {i}");

            // Cleared from the line before it played
            let mut scripted = speech_failed();
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 1, "not played, interruption {i}");

            let mut scripted = speech_failed();
            scripted.engineer.line.clear();
            scripted.ask("And the rears?");
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 1, "asked again, interruption {i}");

            // Nothing failed
            let mut scripted = Scripted::new();
            scripted.engineer.spotter_held = true;
            scripted.ask("How are the fronts?");
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 1, "not failed, interruption {i}");
        }
    }

    #[test]
    fn an_ended_turns_tone_outlives_an_interruption() {
        // The turn signed the account out as it failed: both are seen in one frame, whether its
        // answer is still being said or not
        for spoken in [false, true] {
            let mut scripted = Scripted::new();
            scripted.engineer.spotter_held = true;
            scripted.ask("How are the fronts?");
            scripted.until("asked", |s| s.questions().len() == 1);
            let (_send, answer) = being_written();
            if spoken {
                scripted.engineer.line.push_back(answer);
            }
            scripted.acts.send(Act::Fail).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(scripted.engineer.turn.as_ref()).is_some_and(|t| t.task.is_finished()) {
                assert!(Instant::now() < deadline, "never finished");
                std::thread::sleep(Duration::from_millis(1));
            }
            let session = scripted.engineer.session.as_mut().unwrap();
            session.user = Some("pilot".into());
            scripted.frame();
            assert!(scripted.engineer.session.is_none(), "spoken: {spoken}");
            assert_eq!(waiting(&scripted), 1, "spoken: {spoken}");
            assert!(scripted.engineer.line[0].complete, "spoken: {spoken}");
        }

        // The turn ended a while ago
        for (i, interrupt) in INTERRUPTIONS.into_iter().enumerate() {
            let ended = |end: Act| {
                let mut scripted = Scripted::new();
                scripted.engineer.spotter_held = true;
                scripted.ask("How are the fronts?");
                scripted.until("asked", |s| s.questions().len() == 1);
                scripted.finish(end);
                scripted
            };

            // Its tone still to be played
            let mut scripted = ended(Act::Fail);
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 1, "interruption {i}");

            // Playing, or played
            let mut scripted = ended(Act::Fail);
            scripted.frame();
            scripted.engineer.line[0].started = true;
            interrupt(&mut scripted);
            // The game stopping lets an ended turn's line play out
            let left = usize::from(i == 1);
            assert_eq!(waiting(&scripted), left, "playing, interruption {i}");

            // It called for none
            let mut scripted = ended(Act::Reply);
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 0, "answered, interruption {i}");
        }

        // A scheduled answer's: the pilot didn't ask
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.queue_scheduled(SpeechOutput::ready(piece()), scheduled_answer("And"), true);
        assert!(!engineer.interruption_owes_tone());
    }

    /// A scripted engineer whose first question's answer, being said as its turn still runs, finds
    /// no speaker. Whatever is to be played from then on stays in line.
    fn answer_cut() -> Scripted {
        let mut scripted = Scripted::new();
        scripted.ask("How are the fronts?");
        scripted.until("asked", |s| s.questions().len() == 1);
        let (_send, mut answer) = being_written();
        answer.sentences.pieces.push_back(piece());
        scripted.engineer.line.push_back(answer);
        scripted.frame();
        assert_eq!(waiting(&scripted), 0);
        assert_eq!(no_speaker(&scripted.engineer), 1);
        scripted.engineer.spotter_held = true;
        scripted
    }

    #[test]
    fn a_turn_whose_answer_was_cut_off_ends_with_one_tone() {
        for (end, taken) in [
            (Act::Reply, false),
            (Act::Reply, true),
            (Act::End(StopReason::EndTurn, ""), true),
            (Act::End(StopReason::MaxTokens, "All"), true),
            (Act::Refuse, false),
            (Act::Fail, true),
        ] {
            let mut scripted = answer_cut();
            if taken {
                scripted.ask("And the rears?");
                take_steer(&mut scripted);
            }
            scripted.finish(end);
            assert_eq!(waiting(&scripted), 1, "taken: {taken}");
        }

        // A question it missed has its own turn's
        let mut scripted = answer_cut();
        scripted.ask("And the rears?");
        scripted.acts.send(Act::Reply).unwrap();
        scripted.until("asked again", |s| s.questions().len() == 2);
        assert_eq!(waiting(&scripted), 1);
        scripted.engineer.line.clear();
        scripted.finish(Act::Reply);
        assert_eq!(waiting(&scripted), 0);

        // Interrupted, it's the one tone
        for (i, interrupt) in INTERRUPTIONS.into_iter().enumerate() {
            let mut scripted = answer_cut();
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 1, "interruption {i}");
        }

        // One cut off once its turn is over sounds only the tone that was to follow it
        for tone in [false, true] {
            let mut scripted = Scripted::new();
            let mut answer = Playback::new(SpeechOutput::ready(piece()), false);
            answer.tone_after_drain = tone;
            scripted.engineer.queue(answer);
            scripted.frame();
            assert_eq!(waiting(&scripted), usize::from(tone));
            // Which tells the pilot of the speaker no second time
            scripted.frame();
            assert_eq!(waiting(&scripted), 0);
            assert_eq!(no_speaker(&scripted.engineer), 1);
        }
    }

    /// A scripted engineer whose first question's answer failed to be synthesized partway, with
    /// what it said before still playing (held, so whatever is to be played stays there).
    fn speech_failed_partway() -> Scripted {
        let mut scripted = Scripted::new();
        scripted.ask("How are the fronts?");
        scripted.until("asked", |s| s.questions().len() == 1);
        let (speech, mut answer) = being_written();
        answer.started = true;
        scripted.engineer.line.push_back(answer);
        speech.send(Err(anyhow::anyhow!("no voice"))).unwrap();
        scripted.frame();
        let error = t!("engineer.error_synthesizing", error = "no voice");
        assert_eq!(scripted.notices(&error), 1);
        assert_eq!(waiting(&scripted), 1);
        assert!(!scripted.engineer.line[0].complete);
        scripted.engineer.spotter_held = true;
        scripted
    }

    #[test]
    fn speech_that_fails_partway_plays_out_before_its_one_tone() {
        for end in [
            Act::Reply,
            Act::End(StopReason::EndTurn, ""),
            Act::End(StopReason::MaxTokens, "All"),
            Act::Refuse,
            Act::Fail,
        ] {
            let mut scripted = speech_failed_partway();
            scripted.finish(end);
            assert_eq!(waiting(&scripted), 1);
            // Played out
            scripted.engineer.spotter_held = false;
            scripted.frame();
            assert_eq!(waiting(&scripted), 1);
            assert!(scripted.engineer.line[0].complete);
        }

        // The tone sounded as the turn still ran: only a question asked since gets its own
        for asked in [false, true] {
            let mut scripted = speech_failed_partway();
            scripted.engineer.spotter_held = false;
            scripted.frame();
            assert!(scripted.engineer.line[0].complete);
            scripted.engineer.line.clear();
            scripted.engineer.spotter_held = true;
            if asked {
                scripted.ask("And the rears?");
                take_steer(&mut scripted);
            }
            scripted.finish(Act::Reply);
            assert_eq!(waiting(&scripted), usize::from(asked));
        }

        // Interrupted before it plays out
        for (i, interrupt) in INTERRUPTIONS.into_iter().enumerate() {
            let mut scripted = speech_failed_partway();
            interrupt(&mut scripted);
            assert_eq!(waiting(&scripted), 1, "interruption {i}");
            assert!((scripted.engineer.line.iter()).all(|playback| playback.complete));
        }
    }

    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn a_sentence_playing_outlasts_failed_speech_but_not_its_speaker() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        let device = audio.open_playback_device(&piece().spec()).unwrap();
        for removed in [false, true] {
            let mut engineer = Engineer::new(reqwest::Client::new(), None);
            let (_chat, text) = mpsc::unbounded_channel();
            engineer.turn = Some(Turn {
                task: Task::spawn(std::future::pending()),
                lang: arrstr!("en"),
                text,
                entry: None,
                steer: Steer::default(),
                steered: None,
                told: Told::default(),
                toned: None,
                cut: false,
            });
            let (speech, mut answer) = being_written();
            answer.sentences.pieces.push_back(Speech {
                samples: vec![0.0; 4410],
                sample_rate: 22050,
            });
            engineer.line.push_back(answer);
            engineer.play(&config, Some(&device));
            let stream = engineer.line[0].stream.as_ref().unwrap();
            let on = stream.device_id().unwrap().id().0;
            stream.pause().unwrap();
            if removed {
                engineer.speaker_removed(on, false);
                assert!(engineer.line.is_empty());
                assert!(engineer.turn.as_ref().unwrap().cut);
                continue;
            }
            speech.send(Err(anyhow::anyhow!("no voice"))).unwrap();
            engineer.play(&config, Some(&device));
            engineer.play(&config, Some(&device));
            assert_eq!(engineer.line.len(), 1);
            assert!(!engineer.line[0].complete);
            let stream = engineer.line[0].stream.as_ref().unwrap();
            assert_ne!(stream.queued_bytes().unwrap(), 0);
            stream.resume().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !engineer.line[0].complete {
                assert!(Instant::now() < deadline, "it never played out");
                engineer.play(&config, Some(&device));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(engineer.line.len(), 1);
            assert_eq!(engineer.turn.as_ref().unwrap().toned, Some(0));
        }
    }

    #[test]
    fn new_session_clears_the_turn_its_steers_and_the_line() {
        let mut scripted = Scripted::new();
        scripted.ask("How are the fronts?");
        scripted.until("asked", |s| s.questions().len() == 1);
        scripted.ask("And the rears?");
        scripted.engineer.line.push_back(Playback::tone());
        scripted.engineer.queue(Playback::tone());

        scripted.engineer.new_session();
        assert!(!scripted.engineer.is_thinking());
        assert!(scripted.engineer.line.is_empty());
        assert!(scripted.engineer.incoming.is_empty());

        // The turn is gone: its reply, if it still came, would start no turn for the steer
        scripted.acts.send(Act::Reply).unwrap();
        let start = Instant::now();
        scripted.until("idle a while", |_| {
            start.elapsed() > Duration::from_millis(100)
        });
        assert_eq!(scripted.questions().len(), 1);
        assert!(!scripted.engineer.is_thinking());
    }

    /// A Bono Cloud engineer whose acknowledgement fires after the real delay.
    fn cloud_acknowledging() -> Scripted {
        let mut scripted = Scripted::cloud();
        scripted.engineer.acknowledge_after =
            Some(ACKNOWLEDGE_AFTER.saturating_sub(ACKNOWLEDGE_LEAD));
        scripted
    }

    /// `question` as Bono Cloud was sent it, without the time it was asked, which it ends with
    fn untimed(question: &str) -> &str {
        let (asked, time) = (question.rsplit_once("\n\n[Asked at "))
            .unwrap_or_else(|| panic!("no time: {question}"));
        assert!(time.ends_with("Z]") && !time.contains('\n'), "{question}");
        asked
    }

    /// What the next turn would be told was said on the radio
    fn said(scripted: &Scripted) -> Vec<String> {
        let session = scripted.engineer.session.as_ref().unwrap();
        let transcript = lock(&session.transcript).for_answer();
        transcript.into_iter().map(|entry| entry.text).collect()
    }

    #[test]
    fn v2_hard_server_ack_suppresses_2s_timer_and_plays_answer() {
        const ACK: &str = "Copiado, miro tus curvas.";
        const ANSWER: &str = "Pierdes en la curva cinco.";
        let mut scripted = cloud_acknowledging();
        let asked = Instant::now();
        scripted.hear_ago("¿Dónde pierdo tiempo?", Duration::ZERO);
        scripted.acts.send(Act::Meta(Route::Hard, false, None)).unwrap();
        scripted.acts.send(Act::Ack(ACK)).unwrap();
        scripted.until("acknowledged", |s| {
            s.answer().is_some_and(|e| e.text == format!("{ACK}\n"))
        });
        // Hard's one-line answer comes after the app's own acknowledgement would have
        scripted.until("past the timer", |_| {
            asked.elapsed() > ACKNOWLEDGE_AFTER + Duration::from_millis(200)
        });
        scripted.acts.send(Act::Write(ANSWER)).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, ANSWER));
        // Heard once each, the app's own never
        let heard = format!("{ACK}\n{ANSWER}");
        assert_eq!(scripted.answer().unwrap().text, heard);
        // With the tokens the website counted
        let reply = Reply {
            text: ANSWER.into(),
            stop: StopReason::EndTurn,
            usage: CLOUD_USAGE,
            model: "Bono Cloud".into(),
        };
        let detail = scripted.answer().unwrap().detail.clone().unwrap();
        assert_eq!(detail, tokens_detail(&reply));
        let timer = acknowledgement::phrase("es").unwrap();
        assert!(!(scripted.engineer.chat.iter()).any(|e| e.text.contains(timer)));
        // The next turn is told what the pilot heard
        scripted.ask("¿Y los frenos?");
        scripted.until("asked", |s| s.questions().len() == 2);
        let transcript = &scripted.requests()[1].transcript;
        assert_eq!(transcript[1].text, heard);
        scripted.finish(Act::Reply);
    }

    #[test]
    fn v2_clean_escalate_speaks_desktop_localized_ack() {
        const ANSWER: &str = "Perdi tempo in curva cinque.";
        let phrase = acknowledgement::phrase("it").unwrap();
        let mut scripted = cloud_acknowledging();
        let asked = Instant::now();
        scripted.hear(Heard::Question {
            text: "Dove perdo tempo?".into(),
            lang: Some(arrstr!("it")),
            released: Instant::now(),
        });
        // Easy handed the turn to Hard before writing anything
        scripted.acts.send(Act::Meta(Route::Easy, false, None)).unwrap();
        scripted.acts.send(Act::Meta(Route::Hard, true, None)).unwrap();
        scripted.until("acknowledged", |s| {
            s.answer().is_some_and(|e| e.text == format!("{phrase}\n"))
        });
        // At once, not by the timer
        assert!(asked.elapsed() < ACKNOWLEDGE_AFTER.saturating_sub(ACKNOWLEDGE_LEAD));
        scripted.until("past the timer", |_| {
            asked.elapsed() > ACKNOWLEDGE_AFTER + Duration::from_millis(200)
        });
        scripted.acts.send(Act::Write(ANSWER)).unwrap();
        scripted.finish(Act::End(StopReason::EndTurn, ANSWER));
        assert_eq!(scripted.answer().unwrap().text, format!("{phrase}\n{ANSWER}"));
        let reply_language = &scripted.requests()[0].reply_language;
        assert_eq!(
            (reply_language.code.as_str(), reply_language.name.as_str()),
            ("it", "Italian")
        );
        assert!(reply_language.explicit);
    }

    #[test]
    fn v2_unrecorded_session_sends_snapshot_unavailable() {
        let mut scripted = Scripted::cloud_unrecorded();
        scripted.ask("The front left feels dead.");
        scripted.acts.send(Act::Meta(Route::Easy, false, None)).unwrap();
        scripted.acts.send(Act::Write("Copy, I'll watch it.")).unwrap();
        scripted.until("said", |s| s.answer().is_some());
        scripted.finish(Act::Say("Copy, I'll watch it.".into()));
        let request = &scripted.requests()[0];
        let snapshot = format!(
            "[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\n{}\n[END UNTRUSTED TELEMETRY \
             SNAPSHOT]\n\n{NO_REQUESTS}",
            tool::SNAPSHOT_UNAVAILABLE
        );
        assert_eq!(request.snapshot, snapshot);
        assert_eq!(request.situation, tool::SituationHeader::unknown());
    }

    #[test]
    fn v2_scheduled_turn_uses_scheduled_mode_no_ack_and_honors_silence() {
        let mut scripted = Scripted::cloud();
        scripted.falls_due();
        assert_eq!(scripted.requests()[0].mode, AnswerMode::Pilot);
        let answers = scripted.answers();
        let turns = scripted.questions().len();
        scripted.wait(schedule::GATHER);
        scripted.scheduled_asked(turns);
        let request = scripted.requests()[turns].clone();
        assert_eq!(request.mode, AnswerMode::Scheduled);
        assert!(request.question.contains(MARKER), "{}", request.question);
        assert!(request.reply_language.explicit);
        // An acknowledgement sent anyway isn't said
        scripted.acts.send(Act::Ack("Copy, checking.")).unwrap();
        scripted.finish_scheduled(Act::Say("Copy, checking.\n[SILENCE]".into()));
        assert!(scripted.answers_waiting().is_empty());
        assert!(!scripted.engineer.is_speaking());
        assert_eq!(scripted.answers(), answers);
        let nothing = t!("engineer.nothing_to_report", what = marker_fired());
        assert!(scripted.noticed(&nothing));
        assert!(scripted.pending().is_empty());
    }

    #[test]
    fn v2_played_proactive_call_appears_in_next_turns_transcript() {
        use answer::transcript::{Role, TranscriptEntry};
        let entry = |role, text: &str| TranscriptEntry {
            role,
            text: text.into(),
        };
        let mut scripted = Scripted::cloud();
        // Only what was asked: no notes to tell
        assert_eq!(untimed(&scripted.message("Gap behind?")), "Gap behind?");
        assert!(scripted.requests()[0].transcript.is_empty());
        scripted.finish(Act::Say("Ruiz is 1.4 seconds behind.".into()));
        scripted.engineer.record_proactive_call_played("Box this lap under FCY.".into());

        assert_eq!(untimed(&scripted.message("Why box now?")), "Why box now?");
        let request = &scripted.requests()[1];
        assert_eq!(
            request.transcript,
            [
                entry(Role::User, "Gap behind?"),
                entry(Role::Assistant, "Ruiz is 1.4 seconds behind."),
                entry(Role::Assistant, "[Proactive call] Box this lap under FCY."),
            ]
        );
        // The telemetry and the pending requests go with it, not in the question
        assert!(request.snapshot.starts_with("[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\n"));
        assert!(request.snapshot.ends_with(NO_REQUESTS), "{}", request.snapshot);
        assert_eq!(request.situation.session_type, "race");
        scripted.finish(Act::Say("The safety car saves you time.".into()));

        // A new weekend starts the conversation over
        scripted.new_weekend();
        scripted.message("Anything else?");
        assert!(scripted.requests()[2].transcript.is_empty());
        scripted.finish(Act::Reply);
    }

    /// A turn Bono Cloud ends at its plan or weekly limit is answered with the radio line saying
    /// why: shown, heard and kept in the transcript, its changes kept, and the questions it
    /// missed asked next, as any answer's. It's never asked again
    #[test]
    fn v2_plan_and_hard_limits_answer_with_their_radio_line() {
        for (stop, decline) in [
            (StopReason::PlanLimit, t!("radio.plan_limit": "en")),
            (StopReason::HardLimit, t!("radio.hard_limit": "en")),
        ] {
            let mut scripted = Scripted::cloud();
            scripted.message("Fuel every lap, and where am I losing time?");
            scripted.acts.send(Act::Meta(Route::Easy, false, None)).unwrap();
            scripted.schedule(fuel_every_lap()).unwrap();
            scripted.ask("And the gap behind?");
            scripted.acts.send(Act::Write(decline)).unwrap();
            scripted.acts.send(Act::End(stop, decline)).unwrap();
            scripted.until("asked again", |s| s.questions().len() == 2);
            assert_eq!(scripted.pending(), [RequestId(1)], "{stop:?}");
            let entry = (scripted.engineer.chat.iter())
                .find(|e| e.speaker == Speaker::Engineer)
                .unwrap();
            assert_eq!(entry.text, decline, "{stop:?}");
            assert_eq!(
                said(&scripted),
                ["Fuel every lap, and where am I losing time?", decline],
                "{stop:?}"
            );
            assert!(!scripted.engineer.new_session, "{stop:?}");
            assert_eq!(untimed(&scripted.requests()[1].question), "And the gap behind?");
            scripted.finish(Act::Reply);
            assert_eq!(scripted.questions().len(), 2, "{stop:?}");
        }
    }

    /// A scheduled turn Bono Cloud ends at a limit is answered with the radio line, not tried
    /// again
    #[test]
    fn v2_scheduled_turn_at_a_limit_is_answered_with_its_radio_line() {
        for (stop, decline) in [
            (StopReason::PlanLimit, t!("radio.plan_limit": "en")),
            (StopReason::HardLimit, t!("radio.hard_limit": "en")),
        ] {
            let mut scripted = Scripted::build(VOICES, true);
            let turns = scripted.scheduled_running();
            scripted.finish_scheduled(Act::End(stop, decline));
            let ready = scripted.answers_waiting();
            assert_eq!(ready.len(), 1, "{stop:?}");
            assert_eq!(ready[0].0.text, decline);
            // Not followed by the incomplete tone
            assert!(!ready[0].1, "{stop:?}");
            let fired = t!("engineer.scheduled", what = marker_fired());
            assert!(scripted.noticed(&fired), "{stop:?}");
            // Never asked again
            scripted.wait(schedule::RETRY_AFTER * 2);
            for _ in 0..10 {
                scripted.frame();
            }
            assert_eq!(scripted.questions().len(), turns + 1, "{stop:?}");
        }
    }

    #[test]
    fn v2_questions_hard_took_join_the_transcript_with_the_first() {
        let mut scripted = Scripted::cloud();
        scripted.message("How are the fronts?");
        scripted.acts.send(Act::Meta(Route::Hard, false, None)).unwrap();
        scripted.ask("And the rears?");
        scripted.acts.send(Act::TakeSteer).unwrap();
        scripted.until("steered", |s| s.asked.lock().unwrap().steered.len() == 1);
        scripted.finish(Act::Say("All four are fine.".into()));
        // One turn for both, answered together
        assert_eq!(scripted.questions().len(), 1);
        assert_eq!(
            said(&scripted),
            ["How are the fronts?\nAnd the rears?", "All four are fine."]
        );
    }

    #[test]
    fn v2_scheduled_answer_joins_the_transcript_once_played() {
        const CALL: &str = "Marker: it's set.";
        let call = format!("[Proactive call] {CALL}");
        let mut scripted = Scripted::build(VOICES, true);
        scripted.answer_waiting(CALL);
        // Not once its turn ends, nor while it waits
        assert!(!said(&scripted).contains(&call));
        // As if it had played all it had (see `played_answer_resolves_its_requests`)
        let front = &mut scripted.engineer.line[0];
        front.sentences = SentenceQueue::default();
        front.started = true;
        drop(
            scripted.engineer.synthesis.as_mut().unwrap()[0]
                .speech
                .take(),
        );
        scripted.engineer.talk(false);
        scripted.frame();
        assert!(scripted.answers_waiting().is_empty());
        assert_eq!(said(&scripted).last(), Some(&call));

        // Dropped before it played, out of date or with the requests cleared: never told
        for cleared in [false, true] {
            let mut scripted = Scripted::build(VOICES, true);
            scripted.answer_waiting(CALL);
            match cleared {
                true => scripted.engineer.clear_requests(),
                false => scripted.new_game_session(),
            }
            scripted.engineer.talk(false);
            scripted.frame();
            assert!(scripted.answers_waiting().is_empty(), "cleared: {cleared}");
            assert!(!said(&scripted).contains(&call), "cleared: {cleared}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_releases_the_persistent_tool_in_the_shutdown_task() {
        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("telemetry.db"))),
            one,
            one,
        );
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let mut sim = crate::sim::recording(pool);
        engineer.follow_recording(&rt, Some(&mut *sim), true);
        assert!(engineer.tool.is_some());
        let shutdown = engineer.quit(&rt);
        assert!(engineer.tool.is_none());
        shutdown.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follows_the_game_session() {
        use provider::bono_cloud::SessionType;

        /// Polls `game_session` until it reports `key` in a weekend different from `old`.
        async fn session_until(
            pool: &Pool,
            key: &str,
            old: Option<i64>,
        ) -> (Option<i64>, GameSession) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Ok((weekend, Some(game))) = game_session(pool, "lmu").await
                    && game.key == key
                    && weekend.is_some()
                    && weekend != old
                {
                    return (weekend, game);
                }
                assert!(std::time::Instant::now() < deadline, "{key} not recorded");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }

        for auto_session in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let recorder = Recorder::new(dir.path()).unwrap();
            recorder.push_scoring(session("practice", 1), Vec::new());
            recorder.flush();
            let path = recorder.active_path().unwrap();
            let one = NonZeroUsize::new(1).unwrap();
            let pool = Pool::new(Database::read_only(Arc::new(path)), one, one);

            let transcript = Arc::new(std::sync::Mutex::new(SpokenTranscript::new(
                ANSWER_EXCHANGES,
            )));
            let tool = EngineerTool::new(pool.clone());
            let mut state = SessionState {
                answers: Box::new(IdleAnswers),
                tools: Tools::default(),
                lease: None,
                transcript: transcript.clone(),
                schedule_tool: ScheduleTool::new(tool.clone()),
                pit_tool: None,
                tool,
                pool: pool.clone(),
                sim: "lmu",
                weekend: None,
                starts: Arc::default(),
            };

            let practice = "Circuit de la Sarthe|practice|1";
            let (weekend, game) = session_until(&pool, practice, None).await;
            assert!(!state.follow_game_session(auto_session).await);
            assert_eq!(state.weekend, weekend);
            assert_eq!(game.key, practice);
            assert_eq!(game.sim, "lmu");
            assert_eq!(game.session_type, SessionType::Practice);
            // Not scheduled: the type's default
            assert_eq!(game.expected_minutes, 60);

            lock(&transcript).push_exchange("Gap?".into(), "Two seconds.".into());
            assert!(!state.follow_game_session(auto_session).await);
            assert_eq!(lock(&transcript).for_answer().len(), 2);

            // The race of the same weekend: another game session, the same conversation
            let race = "Circuit de la Sarthe|race|1";
            // On the grid the end time is the phase's: the type's default stands
            for (phase, end, minutes) in [("before_start", 93.0, 120), ("green", 5400.0, 90)] {
                let mut scoring = session("race", 1);
                scoring.session_time = Some(0.0).into();
                scoring.phase = Some(phase.to_owned()).into();
                scoring.time_remaining = Some(6000.0).into();
                scoring.session_end_time = Some(end).into();
                recorder.push_scoring(scoring, Vec::new());
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    if let Ok((_, Some(game))) = game_session(&pool, "lmu").await
                        && game.key == race
                        && game.expected_minutes == minutes
                    {
                        assert_eq!(game.session_type, SessionType::Race);
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "{phase} not recorded");
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                assert!(!state.follow_game_session(auto_session).await);
            }
            assert_eq!(state.weekend, weekend);
            assert_eq!(state.starts.load(atomic::Ordering::Relaxed), 0);
            assert_eq!(lock(&transcript).for_answer().len(), 2);

            // A new weekend clears the recording by rotating to a new `.live.db` with a new epoch,
            // even back at the same track and session
            recorder.clear();
            recorder.flush();
            let rotated = recorder.active_path().unwrap();
            assert_ne!(rotated, state.pool.database().path());
            let pool = Pool::new(Database::read_only(Arc::new(rotated)), one, one);
            state.pool = pool.clone();
            // Noticed before any scoring comes in (the game paused, say)
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut started_over = false;
            while state.weekend == weekend {
                assert!(std::time::Instant::now() < deadline, "clear not recorded");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                started_over |= state.follow_game_session(auto_session).await;
            }
            assert_eq!(started_over, auto_session);
            assert_eq!(
                state.starts.load(atomic::Ordering::Relaxed),
                u32::from(auto_session)
            );
            assert_eq!(lock(&transcript).for_answer().is_empty(), auto_session);

            let cleared = state.weekend;
            recorder.push_scoring(session("practice", 1), Vec::new());
            let (after_weekend, _) = session_until(&pool, practice, weekend).await;
            assert_eq!(after_weekend, cleared);
            assert!(!state.follow_game_session(auto_session).await);
            assert_eq!(state.weekend, cleared);
            drop(recorder);
            assert!(!state.follow_game_session(auto_session).await);

            // Only auto sessions start the conversation over, once
            assert_eq!(
                state.starts.load(atomic::Ordering::Relaxed),
                u32::from(auto_session)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn byok_session_restarts_on_style_change_but_not_corner_names_change() {
        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("a.db"))),
            one,
            one,
        );

        let byok_path = dir.path().join("byok.json");
        std::fs::write(
            &byok_path,
            r#"{"model": {"provider": "openai", "openai": {"api_key": "test-key", "model": "gpt-4o"}}}"#,
        )
        .unwrap();
        let byok_config = Config::new(&byok_path).await.unwrap();
        let mut engineer = Engineer::new(reqwest::Client::new(), None);

        engineer
            .follow_session(&rt, &byok_config, "lmu", pool.clone(), None)
            .unwrap();
        let s1 = engineer.session.as_ref().unwrap().state.clone();

        // Toggling corner_names does NOT restart a BYOK session
        byok_config.update(|raw| raw.corner_names.set(true));
        engineer
            .follow_session(&rt, &byok_config, "lmu", pool.clone(), None)
            .unwrap();
        assert!(
            Arc::ptr_eq(&engineer.session.as_ref().unwrap().state, &s1),
            "corner_names change should not restart BYOK session"
        );

        // Toggling engineer_style DOES restart a BYOK session
        byok_config.update(|raw| raw.engineer_style.set(EngineerStyle::Neutral));
        engineer
            .follow_session(&rt, &byok_config, "lmu", pool.clone(), None)
            .unwrap();
        let s2 = engineer.session.as_ref().unwrap().state.clone();
        assert!(
            !Arc::ptr_eq(&s2, &s1),
            "style change should restart BYOK session"
        );
        assert_eq!(
            engineer.session.as_ref().unwrap().style,
            EngineerStyle::Neutral
        );
        engineer.quit(&rt).await.unwrap();

        // On Bono Cloud, toggling corner_names DOES restart the session
        let cloud_path = dir.path().join("cloud.json");
        std::fs::write(&cloud_path, r#"{"model": {"provider": "bono_cloud"}}"#).unwrap();
        let cloud_config = Config::new(&cloud_path).await.unwrap();
        let base = reqwest::Url::parse("http://127.0.0.1:9/").unwrap();
        let account = crate::account::tests::signed_in(base, "access-token");
        let mut cloud_engineer = Engineer::new(reqwest::Client::new(), Some(account));
        cloud_engineer
            .follow_session(&rt, &cloud_config, "lmu", pool.clone(), None)
            .unwrap();
        let c1 = cloud_engineer.session.as_ref().unwrap().state.clone();
        cloud_config.update(|raw| raw.corner_names.set(true));
        cloud_engineer
            .follow_session(&rt, &cloud_config, "lmu", pool, None)
            .unwrap();
        let c2 = cloud_engineer.session.as_ref().unwrap().state.clone();
        assert!(
            !Arc::ptr_eq(&c2, &c1),
            "corner_names change should restart Bono Cloud session"
        );
        cloud_engineer.quit(&rt).await.unwrap();
    }

    #[test]
    fn byok_session_records_played_proactive_and_commentary_into_transcript() {
        use answer::transcript::{Role, TranscriptEntry};
        let entry = |role, text: &str| TranscriptEntry {
            role,
            text: text.into(),
        };
        let mut scripted = Scripted::recorded_with(
            r#"{"model": {"provider": "openai", "openai": {"api_key": "test-key", "model": "gpt-4o"}}}"#,
        );
        scripted
            .engineer
            .record_proactive_call_played("Best lap.".into());
        scripted.message("Gap behind?");
        scripted.finish(Act::Say("Two seconds.".into()));
        scripted.engineer.remark_played(remark(1));
        assert!(
            !scripted.engineer.pilot_asked,
            "BYOK turns must not flip Bono Cloud trial flag pilot_asked"
        );

        scripted.message("And now?");
        let requests = scripted.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].transcript,
            [
                entry(Role::Assistant, "[Proactive call] Best lap."),
                entry(Role::User, "Gap behind?"),
                entry(Role::Assistant, "Two seconds."),
                entry(Role::Assistant, "[Proactive call] Good lap, keep it there."),
            ]
        );
        scripted.finish(Act::Reply);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn byok_session_registers_only_pit_and_simple_schedule_tools() {
        struct NoMenu;
        impl PitService for NoMenu {
            fn read(&self) -> anyhow::Result<PitMenu> {
                anyhow::bail!("no game")
            }
            fn write(&self, _: &PitMenu, _: &crate::sim::pit::Resolved) -> anyhow::Result<()> {
                anyhow::bail!("no game")
            }
        }

        let rt = tokio::runtime::Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("a.db"))),
            one,
            one,
        );
        let pit: Arc<dyn PitService> = Arc::new(NoMenu);

        // BYOK session on LMU (strategy engine enabled): simple `schedule` + `pit` +
        // `adjust_strategy`, no `engineer` or `score_custom_plan`.
        let byok_path = dir.path().join("byok.json");
        std::fs::write(
            &byok_path,
            r#"{"model": {"provider": "openai", "openai": {"api_key": "test-key", "model": "gpt-4o"}}}"#,
        )
        .unwrap();
        let byok_config = Config::new(&byok_path).await.unwrap();
        let mut byok_engineer = Engineer::new(reqwest::Client::new(), None);
        byok_engineer
            .follow_session(&rt, &byok_config, "lmu", pool.clone(), Some(pit.clone()))
            .unwrap();
        {
            let state = byok_engineer.session.as_ref().unwrap().state.lock().await;
            let names: Vec<_> = state.tools.names().collect();
            assert_eq!(
                names,
                [ScheduleTool::NAME, PitTool::NAME, AdjustStrategyTool::NAME]
            );

            // SimpleScheduleTool rejects condition and replace
            let cond_err = state
                .tools
                .handle(ScheduleTool::NAME, &when_fast())
                .await
                .unwrap_err();
            assert!(
                cond_err
                    .to_string()
                    .contains("conditions and replacing requests aren't supported here"),
                "{cond_err:#}"
            );
            let replace_err = state
                .tools
                .handle(
                    ScheduleTool::NAME,
                    &serde_json::json!({
                        "action": "replace",
                        "id": "#1",
                        "instruction": "Fuel",
                        "trigger": {"kind": "laps", "count": 1}
                    }),
                )
                .await
                .unwrap_err();
            assert!(
                replace_err
                    .to_string()
                    .contains("conditions and replacing requests aren't supported here"),
                "{replace_err:#}"
            );
        }
        byok_engineer.quit(&rt).await.unwrap();

        // BYOK session on a sim without a strategy engine (iRacing): omits `adjust_strategy`.
        let mut byok_iracing = Engineer::new(reqwest::Client::new(), None);
        byok_iracing
            .follow_session(&rt, &byok_config, "iracing", pool.clone(), Some(pit.clone()))
            .unwrap();
        {
            let state = byok_iracing.session.as_ref().unwrap().state.lock().await;
            let names: Vec<_> = state.tools.names().collect();
            assert_eq!(names, [ScheduleTool::NAME, PitTool::NAME]);
        }
        byok_iracing.quit(&rt).await.unwrap();

        // Bono Cloud session on LMU with pit: keeps `engineer`, full `schedule`, `pit`,
        // `score_custom_plan`, and `adjust_strategy`.
        let cloud_path = dir.path().join("cloud.json");
        std::fs::write(&cloud_path, r#"{"model": {"provider": "bono_cloud"}}"#).unwrap();
        let cloud_config = Config::new(&cloud_path).await.unwrap();
        let base = reqwest::Url::parse("http://127.0.0.1:9/").unwrap();
        let account = crate::account::tests::signed_in(base, "access-token");
        let mut cloud_engineer = Engineer::new(reqwest::Client::new(), Some(account));
        cloud_engineer
            .follow_session(&rt, &cloud_config, "lmu", pool, Some(pit))
            .unwrap();
        {
            let state = cloud_engineer.session.as_ref().unwrap().state.lock().await;
            let names: Vec<_> = state.tools.names().collect();
            assert_eq!(
                names,
                [
                    EngineerTool::NAME,
                    ScheduleTool::NAME,
                    PitTool::NAME,
                    ScorePlanTool::NAME,
                    AdjustStrategyTool::NAME,
                ]
            );
        }
        cloud_engineer.quit(&rt).await.unwrap();
    }

    #[test]
    fn proactively_leases_and_cleans_up_across_session_provider_signout_and_quit() {
        use reqwest::Url;
        use serde_json::{Value, json};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let rt = runtime.handle().clone();
        let (url, requests) = runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
            let recorded = requests.clone();
            let next_lease = Arc::new(AtomicU32::new(0));
            let next_lease_in = next_lease.clone();

            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let recorded = recorded.clone();
                    let next_lease = next_lease_in.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0; 4096];
                        let body_start = loop {
                            let Ok(n) = stream.read(&mut chunk).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break end + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..body_start]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map_or(0, |n| n.trim().parse::<usize>().unwrap());
                        while buf.len() < body_start + length {
                            let Ok(n) = stream.read(&mut chunk).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        let req_line = head.lines().next().unwrap_or_default().to_owned();
                        let body: Value =
                            serde_json::from_slice(&buf[body_start..]).unwrap_or(Value::Null);
                        recorded.lock().unwrap().push((req_line.clone(), body));

                        let (content_type, resp_body) =
                            if req_line.starts_with("post /api/cloud/v1/sessions ") {
                                let n = next_lease.fetch_add(1, atomic::Ordering::SeqCst) + 1;
                                (
                                    "application/json",
                                    json!({
                                        "id": format!("lease-{n}"),
                                        "status": "active",
                                        "expires_at": "2099-01-01T00:00:00Z"
                                    })
                                    .to_string(),
                                )
                            } else if req_line.starts_with("post /api/cloud/v1/answer ") {
                                (
                                    "text/event-stream",
                                    concat!(
                                        "event: meta\n",
                                        "data: {\"route\":\"easy\",\"escalated\":false,\"wake_analyst\":null}\n\n",
                                        "event: text_delta\n",
                                        "data: {\"text\":\"Box this lap.\"}\n\n",
                                        "event: done\n",
                                        "data: {\"stop_reason\":\"end_turn\",\"usage\":{}}\n\n"
                                    )
                                    .to_owned(),
                                )
                            } else if req_line.starts_with("get /api/cloud/v1/entitlement") {
                                (
                                    "application/json",
                                    json!({"status": "active", "analyst": {"enabled": false}})
                                        .to_string(),
                                )
                            } else if req_line.starts_with("get /api/cloud/v1/models") {
                                (
                                    "application/json",
                                    json!({"data": [{"id": "claude-sonnet-5-5"}], "has_more": false})
                                        .to_string(),
                                )
                            } else {
                                ("application/json", json!({"ok": true}).to_string())
                            };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            (url, requests)
        });

        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        // Empty/lobby scoring row (no track) produces no proactive lease even on Bono Cloud
        let mut lobby = bono_session_info::default();
        lobby.session_type = Some("practice".to_owned()).into();
        recorder.push_scoring(lobby, Vec::new());
        recorder.flush();
        let path = recorder.active_path().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(Database::read_only(Arc::new(path)), one, one);
        let mut sim = crate::sim::recording(pool);

        let account = crate::account::tests::signed_in(url, "access-1");
        let config = Config::from_raw(
            serde_json::from_value(json!({
                "model": {"provider": "ollama"},
                "strategy_calls": false,
                "proactive_commentary": false
            }))
            .unwrap(),
        );
        let mut synth = Synthesizer::new(&rt, &crate::config::RawConfig::default());
        let mut engineer = Engineer::new(reqwest::Client::new(), Some(account.clone()));
        engineer.acknowledge_after = None;

        let wait_requests = |pred: &dyn Fn(&[(String, Value)]) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pred(&requests.lock().unwrap()) {
                assert!(Instant::now() < deadline, "timed out waiting for requests");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        engineer.follow_recording(&rt, Some(&mut *sim), true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .progress
            .as_ref()
            .and_then(|p| p.session_type.as_deref())
            != Some("practice")
        {
            assert!(Instant::now() < deadline, "lobby progress not published");
            let _ = runtime.block_on(engineer.tool.as_ref().unwrap().publish_progress());
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        config.update(|raw| raw.model.set_provider(ModelProvider::BonoCloud));
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer.cloud_access.as_ref().and_then(|a| a.access)
            != Some(CommentaryAccess::Subscriber)
        {
            assert!(
                Instant::now() < deadline,
                "entitlement check did not settle during lobby"
            );
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..5 {
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engineer.proactive_lease.is_none());
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions "))
        );

        // Non-BonoCloud provider does not proactively lease even with a real live session
        config.update(|raw| raw.model.set_provider(ModelProvider::Ollama));
        recorder.push_scoring(session("practice", 1), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .progress
            .as_ref()
            .and_then(|p| p.session.as_ref())
            .is_none()
        {
            assert!(Instant::now() < deadline, "practice session not published");
            runtime
                .block_on(engineer.tool.as_ref().unwrap().publish_progress())
                .unwrap();
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(engineer.proactive_lease.is_none());
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions "))
        );

        // Switching to Bono Cloud proactively creates lease-1 before any question is asked
        config.update(|raw| raw.model.set_provider(ModelProvider::BonoCloud));
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-1")
        {
            assert!(Instant::now() < deadline, "lease-1 not installed");
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engineer.session.is_none());
        assert!(engineer.proactive_lease.is_some());

        // Transitioning to Race ends lease-1 and proactively starts lease-2
        recorder.push_scoring(session("race", 1), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-2")
        {
            assert!(Instant::now() < deadline, "lease-2 not installed");
            let _ = runtime.block_on(engineer.tool.as_ref().unwrap().publish_progress());
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-1/end "))
        );

        // First pilot question uses lease-2 with NO additional /v1/sessions call
        engineer.ask_text(&rt, Some(&mut *sim), &config, &mut synth, "Pit?".into());
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer.is_thinking() {
            assert!(Instant::now() < deadline, "first turn did not finish");
            engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let reqs = requests.lock().unwrap();
            let starts = reqs
                .iter()
                .filter(|(r, _)| r.starts_with("post /api/cloud/v1/sessions "))
                .count();
            assert_eq!(starts, 2);
            let msg = reqs
                .iter()
                .find(|(r, _)| r.starts_with("post /api/cloud/v1/answer "))
                .unwrap();
            assert_eq!(msg.1["session_id"], "lease-2");
        }

        // New weekend rotation with the same track & session ends lease-2, starts lease-3
        // proactively, and the next question uses lease-3 with NO additional /v1/sessions call
        recorder.clear();
        recorder.push_scoring(session("race", 1), Vec::new());
        recorder.flush();
        let rotated_path = recorder.active_path().unwrap();
        let rotated_pool = Pool::new(Database::read_only(Arc::new(rotated_path)), one, one);
        let mut rotated_sim = crate::sim::recording(rotated_pool);
        engineer.follow_recording(&rt, Some(&mut *rotated_sim), true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-3")
        {
            assert!(Instant::now() < deadline, "lease-3 not installed");
            let _ = runtime.block_on(engineer.tool.as_ref().unwrap().publish_progress());
            engineer.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_requests(&|reqs| {
            reqs.iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-2/end "))
        });

        engineer.ask_text(
            &rt,
            Some(&mut *rotated_sim),
            &config,
            &mut synth,
            "Fuel?".into(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer.is_thinking() {
            assert!(Instant::now() < deadline, "second turn did not finish");
            engineer.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let reqs = requests.lock().unwrap();
            let starts = reqs
                .iter()
                .filter(|(r, _)| r.starts_with("post /api/cloud/v1/sessions "))
                .count();
            assert_eq!(starts, 3);
            let msg = reqs
                .iter()
                .rev()
                .find(|(r, _)| r.starts_with("post /api/cloud/v1/answer "))
                .unwrap();
            assert_eq!(msg.1["session_id"], "lease-3");
        }

        // In-place weekend clear with no session yet ends lease-3; next session starts lease-4
        let next_weekend = engineer.progress.as_ref().and_then(|p| p.weekend).unwrap_or(0) + 10;
        let prev_session = engineer.progress.as_ref().and_then(|p| p.session.clone());
        if let Some(p) = engineer.progress.as_mut() {
            p.weekend = Some(next_weekend);
            p.session = None;
        }
        engineer.follow_cloud_lease(&rt, true, &config);
        wait_requests(&|reqs| {
            reqs.iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-3/end "))
        });
        if let Some(p) = engineer.progress.as_mut() {
            p.session = prev_session;
        }
        engineer.follow_cloud_lease(&rt, true, &config);
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-4")
        {
            assert!(Instant::now() < deadline, "lease-4 not installed");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Switching provider away from Bono Cloud drops proactive_lease and ends lease-4
        config.update(|raw| raw.model.set_provider(ModelProvider::Ollama));
        engineer.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
        assert!(engineer.proactive_lease.is_none());
        wait_requests(&|reqs| {
            reqs.iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-4/end "))
        });

        // Switching back to Bono Cloud re-acquires lease-5; calling update with sim=None while
        // tool is still Some ends lease-5 without churning a new lease
        config.update(|raw| raw.model.set_provider(ModelProvider::BonoCloud));
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-5")
        {
            assert!(Instant::now() < deadline, "lease-5 not installed");
            engineer.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        engineer.update(&rt, None, &config, &mut synth, None, false);
        assert!(engineer.proactive_lease.is_none());
        wait_requests(&|reqs| {
            reqs.iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-5/end "))
        });
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(r, _)| r.starts_with("post /api/cloud/v1/sessions "))
                .count(),
            5
        );
        engineer.follow_recording(&rt, None, true);

        // Reconnecting acquires lease-6; quit() awaits ending lease-6
        engineer.follow_recording(&rt, Some(&mut *rotated_sim), true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-6")
        {
            assert!(Instant::now() < deadline, "lease-6 not installed");
            let _ = runtime.block_on(engineer.tool.as_ref().unwrap().publish_progress());
            engineer.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        runtime.block_on(engineer.quit(&rt)).unwrap();
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-6/end "))
        );

        // Sign-out cleanup with a fresh engineer that never asked a question
        let mut engineer2 = Engineer::new(reqwest::Client::new(), Some(account.clone()));
        engineer2.follow_recording(&rt, Some(&mut *rotated_sim), true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while engineer2
            .cloud_lease
            .as_ref()
            .and_then(|(_, l)| l.current_id())
            .as_deref()
            != Some("lease-7")
        {
            assert!(Instant::now() < deadline, "lease-7 not installed");
            let _ = runtime.block_on(engineer2.tool.as_ref().unwrap().publish_progress());
            engineer2.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        runtime.block_on(account.logout()).unwrap();
        engineer2.update(&rt, Some(&mut *rotated_sim), &config, &mut synth, None, false);
        assert!(engineer2.proactive_lease.is_none());
        wait_requests(&|reqs| {
            reqs.iter()
                .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/lease-7/end "))
        });
        runtime.block_on(engineer2.quit(&rt)).unwrap();
        drop(recorder);
    }

    #[test]
    fn proactive_lease_respects_trial_and_non_entitled_accounts() {
        use reqwest::Url;
        use serde_json::{Value, json};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        for entitlement_status in ["none", "trial"] {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let rt = runtime.handle().clone();
            let (url, requests) = runtime.block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url =
                    Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
                let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
                let recorded = requests.clone();
                let status = entitlement_status.to_owned();
                let next_lease = Arc::new(AtomicU32::new(0));
                let next_lease_in = next_lease.clone();

                tokio::spawn(async move {
                    loop {
                        let Ok((mut stream, _)) = listener.accept().await else {
                            break;
                        };
                        let recorded = recorded.clone();
                        let status = status.clone();
                        let next_lease = next_lease_in.clone();
                        tokio::spawn(async move {
                            let mut buf = Vec::new();
                            let mut chunk = [0; 4096];
                            let body_start = loop {
                                let Ok(n) = stream.read(&mut chunk).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break end + 4;
                                }
                            };
                            let head = String::from_utf8_lossy(&buf[..body_start]).to_lowercase();
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length:"))
                                .map_or(0, |n| n.trim().parse::<usize>().unwrap());
                            while buf.len() < body_start + length {
                                let Ok(n) = stream.read(&mut chunk).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                buf.extend_from_slice(&chunk[..n]);
                            }
                            let req_line = head.lines().next().unwrap_or_default().to_owned();
                            let body: Value =
                                serde_json::from_slice(&buf[body_start..]).unwrap_or(Value::Null);
                            recorded.lock().unwrap().push((req_line.clone(), body));

                            let (content_type, resp_body) =
                                if req_line.starts_with("get /api/cloud/v1/entitlement") {
                                    (
                                        "application/json",
                                        json!({"status": status, "analyst": {"enabled": false}})
                                            .to_string(),
                                    )
                                } else if req_line.starts_with("post /api/cloud/v1/sessions ") {
                                    let n = next_lease.fetch_add(1, atomic::Ordering::SeqCst) + 1;
                                    (
                                        "application/json",
                                        json!({
                                            "id": format!("trial-lease-{n}"),
                                            "status": "active",
                                            "expires_at": "2099-01-01T00:00:00Z"
                                        })
                                        .to_string(),
                                    )
                                } else if req_line.starts_with("post /api/cloud/v1/answer ") {
                                    (
                                        "text/event-stream",
                                        concat!(
                                            "event: meta\n",
                                            "data: {\"route\":\"easy\",\"escalated\":false,\"wake_analyst\":null}\n\n",
                                            "event: text_delta\n",
                                            "data: {\"text\":\"Copy.\"}\n\n",
                                            "event: done\n",
                                            "data: {\"stop_reason\":\"end_turn\",\"usage\":{}}\n\n"
                                        )
                                        .to_owned(),
                                    )
                                } else {
                                    ("application/json", json!({"ok": true}).to_string())
                                };
                            let response = format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(response.as_bytes()).await;
                        });
                    }
                });
                (url, requests)
            });

            let dir = tempfile::tempdir().unwrap();
            let recorder = Recorder::new(dir.path()).unwrap();
            recorder.push_scoring(session("practice", 1), Vec::new());
            recorder.flush();
            let path = recorder.active_path().unwrap();
            let one = NonZeroUsize::new(1).unwrap();
            let pool = Pool::new(Database::read_only(Arc::new(path)), one, one);
            let mut sim = crate::sim::recording(pool);

            let account = crate::account::tests::signed_in(url, "access-1");
            let config = Config::from_raw(
                serde_json::from_value(json!({
                    "model": {"provider": "bono_cloud"},
                    "strategy_calls": false,
                    "proactive_commentary": false
                }))
                .unwrap(),
            );
            let mut synth = Synthesizer::new(&rt, &crate::config::RawConfig::default());
            let mut engineer = Engineer::new(reqwest::Client::new(), Some(account));
            engineer.acknowledge_after = None;
            engineer.follow_recording(&rt, Some(&mut *sim), true);

            // Wait for both live session progress and entitlement check to settle
            let deadline = Instant::now() + Duration::from_secs(5);
            while engineer.progress.as_ref().and_then(|p| p.session.as_ref()).is_none()
                || engineer.cloud_access.as_ref().and_then(|a| a.access).is_none()
            {
                assert!(Instant::now() < deadline, "{entitlement_status} did not settle");
                let _ = runtime.block_on(engineer.tool.as_ref().unwrap().publish_progress());
                engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
                std::thread::sleep(Duration::from_millis(10));
            }
            // Extra frames after entitlement settled: neither `none` nor `trial` may proactively
            // open a lease before the pilot asks
            for _ in 0..5 {
                engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(engineer.proactive_lease.is_none(), "{entitlement_status}");
            assert!(
                !requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions ")),
                "{entitlement_status} must not open a lease before pilot speaks"
            );

            // Once a Trial pilot asks Call #1 themselves, their active session opens its lease
            // and holds `keep_warm`; when the next session starts (`pilot_asked` resets to false),
            // the prior session's lease ends without proactively opening a new lease.
            if entitlement_status == "trial" {
                engineer.ask_text(&rt, Some(&mut *sim), &config, &mut synth, "Pit?".into());
                let deadline = Instant::now() + Duration::from_secs(5);
                while engineer.is_thinking() {
                    assert!(Instant::now() < deadline, "trial turn did not finish");
                    engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(engineer.pilot_asked);
                assert!(engineer.proactive_lease.is_some());
                assert_eq!(
                    engineer
                        .cloud_lease
                        .as_ref()
                        .and_then(|(_, l)| l.current_id())
                        .as_deref(),
                    Some("trial-lease-1")
                );

                recorder.push_scoring(session("race", 1), Vec::new());
                let deadline = Instant::now() + Duration::from_secs(5);
                while !requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(r, _)| r.starts_with("post /api/cloud/v1/sessions/trial-lease-1/end "))
                {
                    assert!(
                        Instant::now() < deadline,
                        "trial previous session lease did not end on transition"
                    );
                    let _ = runtime.block_on(engineer.tool.as_ref().unwrap().publish_progress());
                    engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
                    std::thread::sleep(Duration::from_millis(10));
                }
                for _ in 0..5 {
                    engineer.update(&rt, Some(&mut *sim), &config, &mut synth, None, false);
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(!engineer.pilot_asked);
                assert!(engineer.proactive_lease.is_none());
                assert_eq!(
                    requests
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(r, _)| r.starts_with("post /api/cloud/v1/sessions "))
                        .count(),
                    1,
                    "trial must not proactively open a lease for the next session before pilot asks"
                );
            }

            runtime.block_on(engineer.quit(&rt)).unwrap();
            drop(recorder);
        }
    }

    #[test]
    fn out_of_order_normal_strategy_call_is_dropped_after_newer_urgent_call() {
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };

        let mut runner = StrategyRunner::new();
        let id1 = runner.next_id();
        let id2 = runner.next_id();
        let make_call = |id, priority, text: &str| QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: text.into(),
                lang: "en".into(),
                priority,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: Vec::new(),
            },
            baseline: CallCheckState {
                lap: 10,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 100.0,
            strategy_move_id: None,
            epoch: 1,
        };

        // Newer urgent BoxNow (id = 2) finishes first
        runner
            .ready_tx
            .send(make_call(id2, CallPriority::Urgent, "Box this lap."))
            .unwrap();
        let batch1 = runner.drain_ready();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].id, id2);

        // Older slow Normal call (id = 1) finishes later -> must be dropped, never overwrite id2!
        runner
            .ready_tx
            .send(make_call(id1, CallPriority::Normal, "Stop shifted."))
            .unwrap();
        let batch2 = runner.drain_ready();
        assert!(
            batch2.is_empty(),
            "older out-of-order strategy call (id={id1}) must be dropped after id={id2}, got {batch2:?}"
        );
    }

    #[test]
    fn strategy_runner_reset_disconnects_aborted_task_senders() {
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };

        let mut runner = StrategyRunner::new();
        let old_tx = runner.ready_tx.clone();
        let _ = runner.reset();

        // An aborted task finishing slightly after reset() attempts to send on old_tx -> must be
        // disconnected and never leak into the new session!
        let stale = QueuedCall {
            id: 1,
            candidate: ProactiveCallCandidate {
                text: "Stale call from previous weekend.".into(),
                lang: "en".into(),
                priority: CallPriority::Urgent,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: Vec::new(),
            },
            baseline: CallCheckState {
                lap: 5,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 500.0,
            strategy_move_id: None,
            epoch: 1,
        };
        assert!(
            old_tx.send(stale).is_err(),
            "StrategyRunner::reset() must replace the channel so aborted tasks cannot deliver stale calls"
        );
        assert!(runner.drain_ready().is_empty());
    }

    #[test]
    fn normal_strategy_call_finishing_first_cannot_drop_slower_urgent_call() {
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };

        let mut runner = StrategyRunner::new();
        let box_id = runner.next_id();
        let _followup_id = runner.next_id();
        let normal_id = runner.next_id();
        let make_call = |id, priority, text: &str| QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: text.into(),
                lang: "en".into(),
                priority,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: Vec::new(),
            },
            baseline: CallCheckState {
                lap: 10,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 100.0,
            strategy_move_id: None,
            epoch: 1,
        };

        // Fast Normal call (`id = 3`) finishes while Urgent BoxNow (`id = 1`) is still preparing
        // the pit menu.
        runner
            .ready_tx
            .send(make_call(normal_id, CallPriority::Normal, "Fuel saving update."))
            .unwrap();
        let batch1 = runner.drain_ready();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].id, normal_id);

        // Urgent BoxNow (`id = 1`) finishes shortly after -> MUST NOT be dropped by Normal id = 3!
        runner
            .ready_tx
            .send(make_call(box_id, CallPriority::Urgent, "Box this lap."))
            .unwrap();
        let batch2 = runner.drain_ready();
        assert_eq!(
            batch2.len(),
            1,
            "slower Urgent call (id={box_id}) must NOT be dropped just because Normal call (id={normal_id}) finished first"
        );
        assert_eq!(batch2[0].id, box_id);
    }

    #[test]
    fn last_lap_feedback_waits_for_invalid_verdict_before_emitting() {
        use crate::engineer::tool::LastLap;

        let mut progress = Progress::default();
        progress.last_lap = Some(LastLap {
            vehicle: 1,
            lap: 5,
            time_s: Some(95.0),
            invalid: None,
            green: true,
            fuel_used_l: Some(3.4),
            energy_used_pct: None,
            min_gap_ahead_s: None,
            close_ahead_share: None,
            slower_cars_lapped: 0,
            faster_cars_passed_by: 0,
            same_class_close: false,
        });
        assert!(
            last_lap_feedback_from_progress(&progress, false).is_none(),
            "must wait while invalid verdict is pending (None) instead of consuming lap as clean green"
        );

        progress.last_lap.as_mut().unwrap().invalid = Some(true);
        let fb_inv = last_lap_feedback_from_progress(&progress, false)
            .expect("settled invalid=Some(true) emits feedback");
        assert_eq!(fb_inv.lap, 5);
        assert!(!fb_inv.clean_green);

        progress.last_lap.as_mut().unwrap().invalid = Some(false);
        let fb_ok = last_lap_feedback_from_progress(&progress, false)
            .expect("settled invalid=Some(false) emits feedback");
        assert_eq!(fb_ok.lap, 5);
        assert!(fb_ok.clean_green);
    }

    #[test]
    fn strategy_runner_keeps_finished_task_pending_until_drain_ready_prunes_it() {
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut runner = StrategyRunner::new();
            // A silent pit-prep task (`has_speech = false`) does not set `has_speech_task`.
            let silent = tokio::spawn(async {});
            runner.tasks.push((silent, false));
            assert!(!runner.has_speech_task());

            let call_id = runner.next_id();
            let tx = runner.ready_tx.clone();
            let handle = tokio::spawn(async move {
                let _ = tx.send(QueuedCall {
                    id: call_id,
                    candidate: ProactiveCallCandidate {
                        text: "Box this lap.".into(),
                        lang: "en".into(),
                        priority: CallPriority::Urgent,
                        deadline: CallDeadline::PitEntryThisLap,
                        invalidate_when: Vec::new(),
                    },
                    baseline: CallCheckState {
                        lap: 10,
                        under_fcy: false,
                        pit_stops: 0,
                        wetness_step: 0,
                        rain_level: 0,
                    },
                    baseline_session_time_s: 100.0,
                    strategy_move_id: None,
                    epoch: 1,
                });
            });
            runner.tasks.push((handle, true));
            // Let the task push its call into ready_rx and exit BEFORE drain_ready() runs.
            for _ in 0..10 {
                if runner.tasks.last().unwrap().0.is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(runner.tasks.last().unwrap().0.is_finished());

            // Before drain_ready(), the task's call is still sitting unread in ready_rx, so the
            // pending check MUST still report true (must NOT prune finished tasks prematurely).
            assert!(
                runner.has_speech_task(),
                "task that exited after drain_ready must stay visible until next drain_ready moves its call into the scheduler"
            );

            let drained = runner.drain_ready();
            assert_eq!(drained.len(), 1);
            assert_eq!(drained[0].id, call_id);
            assert!(!runner.has_speech_task());
        });
    }

    #[test]
    fn prepare_and_speak_skips_press_when_lap_or_stops_changed_during_prep() {
        let mut runner = StrategyRunner::new();
        runner.update_live_pit(30, 0, false);
        assert!(runner.should_prepare_pit(None, Some(30), 0));

        // Pit stop finished while `PrepareAndSpeak` was awaiting `to_finish`.
        runner.update_live_pit(31, 1, false);
        assert!(
            !runner.should_prepare_pit(None, Some(30), 0),
            "must abort pit prep once lap or pit_stops changed"
        );

        // Entering pit lane on the same lap also aborts pressing.
        runner.update_live_pit(30, 0, true);
        assert!(
            !runner.should_prepare_pit(None, Some(30), 0),
            "must abort pit prep once car is in pit lane"
        );

        // Staging calls (`expected_lap = None`, e.g. ApproachingStop / StopShifted with
        // AfterLaps(2)) MUST survive crossing start/finish on the same stint, while still
        // aborting on pit entry or stop completion.
        runner.update_live_pit(28, 0, false);
        assert!(
            runner.should_prepare_pit(None, None, 0),
            "staging prep must not abort when crossing start/finish on the same stint"
        );
        assert!(
            runner.should_emit_pit_followup(None, None, 0),
            "staging speech must not be dropped when menu prep crosses start/finish"
        );
        runner.update_live_pit(28, 0, true);
        assert!(!runner.should_prepare_pit(None, None, 0));
        assert!(!runner.should_emit_pit_followup(None, None, 0));
        runner.update_live_pit(29, 1, false);
        assert!(!runner.should_prepare_pit(None, None, 0));
        assert!(!runner.should_emit_pit_followup(None, None, 0));
    }

    #[test]
    fn dropped_box_call_cancels_pit_request_before_and_after_press() {
        use crate::provider::ToolHandler as _;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct RecordingPit {
            requests: AtomicUsize,
            cancels: AtomicUsize,
        }

        impl PitService for RecordingPit {
            fn read(&self) -> anyhow::Result<PitMenu> {
                anyhow::bail!("no menu")
            }
            fn write(&self, _: &PitMenu, _: &crate::sim::pit::Resolved) -> anyhow::Result<()> {
                anyhow::bail!("no menu")
            }
            fn request_stop(&self, request: bool) -> anyhow::Result<crate::sim::pit::StopOutcome> {
                if request {
                    self.requests.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(crate::sim::pit::StopOutcome::Requested)
                } else {
                    self.cancels.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(crate::sim::pit::StopOutcome::Cancelled)
                }
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // (a) Drop AFTER press -> cancels Bono's own stop request.
        let svc_a = Arc::new(RecordingPit::default());
        let pit_a = PitTool::new(svc_a.clone());
        let mut runner = StrategyRunner::new();
        runner.update_live_pit(30, 0, false);
        let id_a = runner.next_id();
        runner.register_pit_call(id_a, pit_a.clone(), 30, 0);
        rt.block_on(pit_a.request_stop(true)).unwrap();
        assert!(runner.note_pit_pressed(Some(id_a), true).is_none());
        runner.on_call_outcome(CallOutcome {
            id: id_a,
            status: CallStatus::Dropped,
        });
        runner.drain_pending_cancels(rt.handle());
        rt.block_on(async {
            for _ in 0..20 {
                if svc_a.cancels.load(AtomicOrdering::SeqCst) > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert_eq!(svc_a.cancels.load(AtomicOrdering::SeqCst), 1);

        // (b) Drop BEFORE press -> skips pressing, and if already mid-press returns Some(pit) to cancel immediately.
        let svc_b = Arc::new(RecordingPit::default());
        let pit_b = PitTool::new(svc_b.clone());
        let id_b = runner.next_id();
        runner.register_pit_call(id_b, pit_b.clone(), 30, 0);
        runner.on_call_outcome(CallOutcome {
            id: id_b,
            status: CallStatus::Dropped,
        });
        assert!(
            !runner.should_prepare_pit(Some(id_b), Some(30), 0),
            "dropped call must skip pressing Pit Request"
        );
        // Simulate race where press already happened before drop was observed:
        let id_b2 = runner.next_id();
        runner.register_pit_call(id_b2, pit_b.clone(), 30, 0);
        rt.block_on(pit_b.request_stop(true)).unwrap();
        runner.on_call_outcome(CallOutcome {
            id: id_b2,
            status: CallStatus::Dropped,
        });
        let immediate_cancel = runner
            .note_pit_pressed(Some(id_b2), true)
            .expect("drop arriving during press must return pit tool for immediate cancel");
        rt.block_on(crate::engineer::strategy::autopit::cancel_request(
            immediate_cancel,
        ));
        assert_eq!(svc_b.cancels.load(AtomicOrdering::SeqCst), 1);

        // (c) Pilot manually requests stop between Bono's press and the drop -> must NOT cancel pilot's stop.
        let svc_c = Arc::new(RecordingPit::default());
        let pit_c = PitTool::new(svc_c.clone());
        let id_c = runner.next_id();
        runner.register_pit_call(id_c, pit_c.clone(), 30, 0);
        rt.block_on(pit_c.request_stop(true)).unwrap();
        assert!(runner.note_pit_pressed(Some(id_c), true).is_none());
        // Pilot calls pit tool directly (`PitInput::RequestStop`), clearing `own_stop`.
        rt.block_on(pit_c.handle(pit::PitInput::RequestStop)).unwrap();
        runner.on_call_outcome(CallOutcome {
            id: id_c,
            status: CallStatus::Dropped,
        });
        runner.drain_pending_cancels(rt.handle());
        rt.block_on(async {
            tokio::time::sleep(Duration::from_millis(40)).await;
        });
        assert_eq!(
            svc_c.cancels.load(AtomicOrdering::SeqCst),
            0,
            "cancel-on-drop must never undo a stop the pilot requested or cancelled since"
        );
    }

    #[test]
    fn prepare_and_speak_uses_published_fuel_plan_without_calling_derived_to_finish() {
        use crate::engineer::strategy::{
            fuel_plan::{FuelPlan, FuelPlanInput},
            orders::DriverStrategyOrders,
        };
        let rem = vec![26_u32; 100];
        let orders = DriverStrategyOrders::default();
        let plan = FuelPlan::build(FuelPlanInput {
            at_s: 3000.0,
            root_lap: 30,
            root_stint_start_lap: 1,
            root_pit_stops: 0,
            uses_energy: false,
            tank_capacity: 75.0,
            push_burn: 2.60,
            live_level: 3.0,
            lap_fraction: 0.5,
            simulated_remaining_laps: &rem,
            orders: &orders,
            is_final_stint: false,
            is_next_stint_final: true,
            default_margin_laps: 0.5,
        })
        .unwrap();
        let tf = resolve_prepare_to_finish(Some(&plan), 30, 0, 3005.0)
            .expect("FuelPlan must resolve ToFinish directly without querying derived thread");
        let fuel = tf.fuel_l.expect("fuel leave level");
        assert!((fuel.leave - 66.3).abs() < 0.2, "got {}", fuel.leave);
        assert!((fuel.per_lap - 2.60).abs() < 1e-6);
        assert!(
            resolve_prepare_to_finish(None, 30, 0, 3005.0).is_none(),
            "without FuelPlan, PrepareAndSpeak falls back to derived to_finish()"
        );
        assert!(
            resolve_prepare_to_finish(Some(&plan), 31, 1, 3100.0).is_none(),
            "stale pre-stop FuelPlan (pit_stops mismatch) must fall back to derived to_finish()"
        );
        assert!(
            resolve_prepare_to_finish(Some(&plan), 1, 0, 20.0).is_none(),
            "stale previous-race FuelPlan (lap/session rollback) must fall back to derived to_finish()"
        );
    }

    #[test]
    fn speech_pending_includes_queued_scheduled_reply() {
        let mut pb = Playback::tone();
        assert!(!playback_blocks_fuel_tracker(&pb));
        pb.scheduled = Some(ScheduledAnswer {
            text: "Last lap used 2.40 litres.".into(),
            fired: Vec::new(),
            conversation: None,
            entry: None,
        });
        assert!(
            playback_blocks_fuel_tracker(&pb),
            "unstarted scheduled reply must block fuel tracker speech"
        );
        pb.started = true;
        assert!(
            playback_blocks_fuel_tracker(&pb),
            "playing scheduled reply must still block overlapping fuel tracker speech"
        );
    }

    #[test]
    fn replacing_box_call_hands_off_pit_request_and_drain_ready_discard_cancels() {
        use crate::engineer::pit::PitTool;
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct RecordingPit {
            cancels: AtomicUsize,
        }
        impl PitService for RecordingPit {
            fn read(&self) -> anyhow::Result<PitMenu> {
                anyhow::bail!("no menu")
            }
            fn write(&self, _: &PitMenu, _: &crate::sim::pit::Resolved) -> anyhow::Result<()> {
                anyhow::bail!("no menu")
            }
            fn request_stop(&self, request: bool) -> anyhow::Result<crate::sim::pit::StopOutcome> {
                if request {
                    Ok(crate::sim::pit::StopOutcome::Requested)
                } else {
                    self.cancels.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(crate::sim::pit::StopOutcome::Cancelled)
                }
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let make_call = |id: u64, priority: CallPriority| QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: "Box this lap.".into(),
                lang: "en".into(),
                priority,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: Vec::new(),
            },
            strategy_move_id: None,
            baseline: CallCheckState {
                lap: 30,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 100.0,
            epoch: 1,
        };

        // (a) Box call 1 presses Pit Request, then followup/replacement box call 2 takes over:
        // dropping call 1 must NOT cancel the pit request, while dropping call 2 DOES cancel it.
        let mut runner = StrategyRunner::new();
        let svc_a = Arc::new(RecordingPit::default());
        let pit_a = PitTool::new(svc_a.clone());
        let id1 = runner.next_id();
        let id2 = runner.next_id();
        runner.register_pit_call(id1, pit_a.clone(), 0, 0);
        runner.mark_box_call(id2);
        rt.block_on(pit_a.request_stop(true)).unwrap();
        assert!(runner.note_pit_pressed(Some(id1), true).is_none());

        runner.handoff_pit_call(id2);
        runner.on_call_outcome(CallOutcome {
            id: id1,
            status: CallStatus::Dropped,
        });
        runner.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_a.cancels.load(AtomicOrdering::SeqCst),
            0,
            "dropping superseded box call after handoff to replacement box call must NOT cancel pit request"
        );

        runner.on_call_outcome(CallOutcome {
            id: id2,
            status: CallStatus::Dropped,
        });
        runner.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_a.cancels.load(AtomicOrdering::SeqCst),
            1,
            "dropping the final owning box call must cancel the pit request"
        );

        // (b) Late out-of-order box call discarded in drain_ready behind a newer non-box Urgent
        // call ("Stay out") must trigger cancel-on-drop!
        let mut runner_b = StrategyRunner::new();
        let svc_b = Arc::new(RecordingPit::default());
        let pit_b = PitTool::new(svc_b.clone());
        let box_id = runner_b.next_id();
        let stay_out_id = runner_b.next_id();
        runner_b.register_pit_call(box_id, pit_b.clone(), 0, 0);
        rt.block_on(pit_b.request_stop(true)).unwrap();
        assert!(runner_b.note_pit_pressed(Some(box_id), true).is_none());

        // Newer non-box Urgent call ("Stay out") drains first; older box call arrives late.
        let _ = runner_b
            .ready_tx
            .send(make_call(stay_out_id, CallPriority::Urgent));
        let first_batch = runner_b.drain_ready();
        assert_eq!(first_batch.len(), 1);
        let _ = runner_b
            .ready_tx
            .send(make_call(box_id, CallPriority::Urgent));
        let second_batch = runner_b.drain_ready();
        assert!(second_batch.is_empty());
        runner_b.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_b.cancels.load(AtomicOrdering::SeqCst),
            1,
            "late box call discarded in drain_ready behind StayOut must cancel its pit request"
        );
    }

    #[test]
    fn replacement_box_call_preserves_inherited_press_and_handles_late_drain_states() {
        use crate::engineer::pit::PitTool;
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct RecordingPit {
            cancels: AtomicUsize,
        }
        impl PitService for RecordingPit {
            fn read(&self) -> anyhow::Result<PitMenu> {
                anyhow::bail!("no menu")
            }
            fn write(&self, _: &PitMenu, _: &crate::sim::pit::Resolved) -> anyhow::Result<()> {
                anyhow::bail!("no menu")
            }
            fn request_stop(&self, request: bool) -> anyhow::Result<crate::sim::pit::StopOutcome> {
                if !request {
                    self.cancels.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(crate::sim::pit::StopOutcome::Cancelled)
                } else {
                    Ok(crate::sim::pit::StopOutcome::Requested)
                }
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let make_call = |id: u64, priority: CallPriority| QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: "Box this lap.".into(),
                lang: "en".into(),
                priority,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: Vec::new(),
            },
            strategy_move_id: None,
            baseline: CallCheckState {
                lap: 30,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 100.0,
            epoch: 1,
        };

        // (a) Trigger A: replacement #2 inherits `pressed = true` from #1, then #2's own prep sees
        // `StopRequested` (`pressed = false`). Dropping #2 must STILL cancel the pit request!
        let mut r_a = StrategyRunner::new();
        r_a.update_live_pit(30, 0, false);
        let svc_a = Arc::new(RecordingPit::default());
        let pit_a = PitTool::new(svc_a.clone());
        let id1 = r_a.next_id();
        let id2 = r_a.next_id();
        r_a.register_pit_call(id1, pit_a.clone(), 30, 0);
        r_a.register_pit_call(id2, pit_a.clone(), 30, 0);
        rt.block_on(pit_a.request_stop(true)).unwrap();
        assert!(r_a.note_pit_pressed(Some(id1), true).is_none());
        r_a.handoff_pit_call(id2);
        r_a.on_call_outcome(CallOutcome {
            id: id1,
            status: CallStatus::Dropped,
        });
        assert!(r_a.note_pit_pressed(Some(id2), false).is_none());
        r_a.on_call_outcome(CallOutcome {
            id: id2,
            status: CallStatus::Dropped,
        });
        r_a.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_a.cancels.load(AtomicOrdering::SeqCst),
            1,
            "replacement call returning pressed=false must keep inherited pressed=true and cancel on drop"
        );

        // (b) Trigger B: #1 superseded by #2 while still preparing must abort `should_prepare_pit`,
        // forward a late in-flight press to #2, and handoff(2) must not steal newer #3 (> 2).
        let mut r_b = StrategyRunner::new();
        r_b.update_live_pit(30, 0, false);
        let svc_b = Arc::new(RecordingPit::default());
        let pit_b = PitTool::new(svc_b.clone());
        let b1 = r_b.next_id();
        let b2 = r_b.next_id();
        let b3 = r_b.next_id();
        r_b.register_pit_call(b1, pit_b.clone(), 30, 0);
        r_b.register_pit_call(b2, pit_b.clone(), 30, 0);
        r_b.register_pit_call(b3, pit_b.clone(), 30, 0);
        r_b.handoff_pit_call(b2);
        assert!(
            !r_b.should_prepare_pit(Some(b1), Some(30), 0),
            "superseded call #1 must abort pit preparation"
        );
        assert!(
            r_b.should_prepare_pit(Some(b3), Some(30), 0),
            "handoff(b2) must not touch newer call b3 > b2"
        );
        // Simulate b1 having already pressed in flight before seeing supersession -> credits b2!
        rt.block_on(pit_b.request_stop(true)).unwrap();
        assert!(r_b.note_pit_pressed(Some(b1), true).is_none());
        r_b.on_call_outcome(CallOutcome {
            id: b2,
            status: CallStatus::Dropped,
        });
        r_b.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_b.cancels.load(AtomicOrdering::SeqCst),
            1,
            "late press from superseded b1 must credit b2 so dropping b2 cancels the stop"
        );

        // (c) Late box call #1 arriving in drain_ready AFTER newer urgent box call #3 was already
        // DROPPED must cancel #1 rather than re-inserting a zombie entry under dead #3.
        let mut r_c = StrategyRunner::new();
        let svc_c = Arc::new(RecordingPit::default());
        let pit_c = PitTool::new(svc_c.clone());
        let c1 = r_c.next_id();
        let c3 = r_c.next_id();
        r_c.register_pit_call(c1, pit_c.clone(), 0, 0);
        r_c.register_pit_call(c3, pit_c.clone(), 0, 0);
        rt.block_on(pit_c.request_stop(true)).unwrap();
        assert!(r_c.note_pit_pressed(Some(c1), true).is_none());
        let _ = r_c.ready_tx.send(make_call(c3, CallPriority::Urgent));
        assert_eq!(r_c.drain_ready().len(), 1);
        r_c.on_call_outcome(CallOutcome {
            id: c3,
            status: CallStatus::Dropped,
        });
        // Now c1 arrives late behind already-dropped c3: must cancel c1!
        let _ = r_c.ready_tx.send(make_call(c1, CallPriority::Urgent));
        assert!(r_c.drain_ready().is_empty());
        r_c.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_c.cancels.load(AtomicOrdering::SeqCst),
            1,
            "late box call behind an already-dropped newer urgent box call must cancel its pit request"
        );

        // (d) Late box call arriving behind an already-PLAYED newer urgent box call must NOT
        // cancel the stop (pilot was already told to box) and must NOT leave a zombie entry.
        let mut r_d = StrategyRunner::new();
        let svc_d = Arc::new(RecordingPit::default());
        let pit_d = PitTool::new(svc_d.clone());
        let d1 = r_d.next_id();
        let d3 = r_d.next_id();
        r_d.register_pit_call(d1, pit_d.clone(), 0, 0);
        r_d.register_pit_call(d3, pit_d.clone(), 0, 0);
        rt.block_on(pit_d.request_stop(true)).unwrap();
        assert!(r_d.note_pit_pressed(Some(d1), true).is_none());
        let _ = r_d.ready_tx.send(make_call(d3, CallPriority::Urgent));
        assert_eq!(r_d.drain_ready().len(), 1);
        r_d.on_call_outcome(CallOutcome {
            id: d3,
            status: CallStatus::Played,
        });
        let _ = r_d.ready_tx.send(make_call(d1, CallPriority::Urgent));
        assert!(r_d.drain_ready().is_empty());
        r_d.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_d.cancels.load(AtomicOrdering::SeqCst),
            0,
            "late box call behind an already-played newer urgent box call must not cancel"
        );

        // (e) `< 18 s` follow-up gating: once a box call is dropped (or car enters pits),
        // `should_emit_pit_followup` returns false so `followup_id` ("Box this lap...") is never
        // sent after cancelling a dropped pit request; while Played still allows follow-up.
        let mut r_e = StrategyRunner::new();
        r_e.update_live_pit(30, 0, false);
        let svc_e = Arc::new(RecordingPit::default());
        let pit_e = PitTool::new(svc_e.clone());
        let e1 = r_e.next_id();
        r_e.register_pit_call(e1, pit_e.clone(), 30, 0);
        assert!(r_e.should_emit_pit_followup(Some(e1), Some(30), 0));
        r_e.on_call_outcome(CallOutcome {
            id: e1,
            status: CallStatus::Dropped,
        });
        assert!(
            !r_e.should_emit_pit_followup(Some(e1), Some(30), 0),
            "dropped box call must suppress < 18 s followup_id"
        );
        let e2 = r_e.next_id();
        r_e.register_pit_call(e2, pit_e, 30, 0);
        r_e.on_call_outcome(CallOutcome {
            id: e2,
            status: CallStatus::Played,
        });
        assert!(
            r_e.should_emit_pit_followup(Some(e2), Some(30), 0),
            "already-played box call should still permit incomplete/compound followup"
        );
        assert!(
            r_e.should_prepare_pit(Some(e2), Some(30), 0),
            "already-played < 18 s box call must STILL prepare pit menu and press Pit Request"
        );

        // (f) Lap rollover during `>= 18 s` preparation: `note_pit_pressed_for` cancels the stale
        // press immediately instead of leaking an unannounced Pit Request onto the next lap.
        let mut r_f = StrategyRunner::new();
        r_f.update_live_pit(30, 0, false);
        let svc_f = Arc::new(RecordingPit::default());
        let pit_f = PitTool::new(svc_f.clone());
        let f1 = r_f.next_id();
        r_f.register_pit_call(f1, pit_f.clone(), 30, 0);
        rt.block_on(pit_f.request_stop(true)).unwrap();
        // Car crosses S/F onto lap 31 (missed pit entry) while menu prep was running.
        r_f.update_live_pit(31, 0, false);
        let rollover_cancel = r_f
            .note_pit_pressed_for(Some(f1), &pit_f, 30, 0, true)
            .expect("lap rollover during prep must return pit tool to cancel stale press");
        rt.block_on(crate::engineer::strategy::autopit::cancel_request(
            rollover_cancel,
        ));
        assert_eq!(svc_f.cancels.load(AtomicOrdering::SeqCst), 1);

        // (g) `CancelStop` ("Stay out") revokes even an already-`Played` `< 18 s` box call so a
        // late in-flight press immediately cancels itself instead of re-arming after "Stay out",
        // AND advances `last_urgent_id` so an in-flight revoked box call (`strategy_move_id: None`)
        // finishing before `CancelStop` is discarded by `drain_ready` while `CancelStop` drains.
        let mut r_g = StrategyRunner::new();
        r_g.update_live_pit(30, 0, false);
        let svc_g = Arc::new(RecordingPit::default());
        let pit_g = PitTool::new(svc_g.clone());
        let g1 = r_g.next_id();
        r_g.register_pit_call(g1, pit_g.clone(), 30, 0);
        r_g.on_call_outcome(CallOutcome {
            id: g1,
            status: CallStatus::Played,
        });
        assert!(r_g.should_prepare_pit(Some(g1), Some(30), 0));
        // Strategy flips to StayOut while g1's menu retries are still in flight:
        r_g.revoke_pending_pit_calls();
        let cancel_id = r_g.next_id();
        assert!(
            !r_g.should_prepare_pit(Some(g1), Some(30), 0),
            "CancelStop must abort unstarted prep even for an already-Played box call"
        );
        // Revoked g1 finishing speech before CancelStop must be dropped by drain_ready,
        // while CancelStop's own `cancel_id` must be accepted!
        let _ = r_g.ready_tx.send(make_call(g1, CallPriority::Urgent));
        assert!(
            r_g.drain_ready().is_empty(),
            "revoked box call must never drain after CancelStop"
        );
        let _ = r_g.ready_tx.send(make_call(cancel_id, CallPriority::Urgent));
        assert_eq!(
            r_g.drain_ready().len(),
            1,
            "CancelStop's own call_id must drain normally"
        );
        rt.block_on(pit_g.request_stop(true)).unwrap();
        let revoked_cancel = r_g
            .note_pit_pressed_for(Some(g1), &pit_g, 30, 0, true)
            .expect("late press from Played box call revoked by CancelStop must cancel immediately");
        rt.block_on(crate::engineer::strategy::autopit::cancel_request(
            revoked_cancel,
        ));
        assert_eq!(svc_g.cancels.load(AtomicOrdering::SeqCst), 1);

        // (h) Superseded same-lap box call pressing after lap rollover cancels when its same-lap
        // `Played` owner ALSO rolled over, while preserving a press owned by a new lap-31 call!
        let mut r_h = StrategyRunner::new();
        r_h.update_live_pit(30, 0, false);
        let svc_h = Arc::new(RecordingPit::default());
        let pit_h = PitTool::new(svc_h.clone());
        let h1 = r_h.next_id();
        let h2 = r_h.next_id();
        r_h.register_pit_call(h1, pit_h.clone(), 30, 0);
        r_h.register_pit_call(h2, pit_h.clone(), 30, 0);
        r_h.handoff_pit_call(h2);
        r_h.on_call_outcome(CallOutcome {
            id: h2,
            status: CallStatus::Played,
        });
        // Car misses pit entry and crosses S/F onto lap 31 while h1 was still pressing.
        r_h.update_live_pit(31, 0, false);
        rt.block_on(pit_h.request_stop(true)).unwrap();
        let stale_superseded_cancel = r_h
            .note_pit_pressed_for(Some(h1), &pit_h, 30, 0, true)
            .expect("superseded lap-30 call pressing on lap 31 behind lap-30 Played owner must cancel");
        rt.block_on(crate::engineer::strategy::autopit::cancel_request(
            stale_superseded_cancel,
        ));
        assert_eq!(svc_h.cancels.load(AtomicOrdering::SeqCst), 1);

        // Contrast: superseded lap-30 call pressing on lap 31 behind a genuine LAP-31 Played owner
        // must NOT cancel lap 31's live stop!
        let mut r_h2 = StrategyRunner::new();
        r_h2.update_live_pit(30, 0, false);
        let svc_h2 = Arc::new(RecordingPit::default());
        let pit_h2 = PitTool::new(svc_h2.clone());
        let k1 = r_h2.next_id();
        r_h2.register_pit_call(k1, pit_h2.clone(), 30, 0);
        r_h2.update_live_pit(31, 0, false);
        let k2 = r_h2.next_id();
        r_h2.register_pit_call(k2, pit_h2.clone(), 31, 0);
        r_h2.handoff_pit_call(k2);
        r_h2.on_call_outcome(CallOutcome {
            id: k2,
            status: CallStatus::Played,
        });
        rt.block_on(pit_h2.request_stop(true)).unwrap();
        assert!(
            r_h2.note_pit_pressed_for(Some(k1), &pit_h2, 30, 0, true)
                .is_none(),
            "late press forwarded to a genuine lap-31 Played owner must not cancel lap 31's stop"
        );

        // (i) Once box call A has `Played` on lap 30 (stint 0):
        //  - Dropping a same-lap replacement B (lap 30) must NOT cancel A's armed Pit Request,
        //    and `played_box_in_stint(0)` is true so controller sets `reissue_box = true` while
        //    preserving `CancelStop`.
        //  - Dropping a next-lap re-issue B2 (lap 31, stint 0) DOES cancel B2's unplayed lap-31
        //    press, while `played_box_in_stint(0)` remains true until `CancelStop` or pit entry.
        let mut r_i = StrategyRunner::new();
        r_i.update_live_pit(30, 0, false);
        let svc_i = Arc::new(RecordingPit::default());
        let pit_i = PitTool::new(svc_i.clone());
        let a_id = r_i.next_id();
        let b_id = r_i.next_id();
        r_i.register_pit_call(a_id, pit_i.clone(), 30, 0);
        r_i.register_pit_call(b_id, pit_i.clone(), 30, 0);
        let _ = r_i.ready_tx.send(make_call(a_id, CallPriority::Urgent));
        assert_eq!(r_i.drain_ready().len(), 1);
        r_i.on_call_outcome(CallOutcome {
            id: a_id,
            status: CallStatus::Played,
        });
        assert!(r_i.played_box_in_stint(0));
        // Same-lap compound-change B presses and drops via flip -> must NOT cancel lap-30 stop!
        rt.block_on(pit_i.request_stop(true)).unwrap();
        assert!(r_i.note_pit_pressed(Some(b_id), true).is_none());
        let _ = r_i.ready_tx.send(make_call(b_id, CallPriority::Urgent));
        assert_eq!(r_i.drain_ready().len(), 1);
        r_i.on_call_outcome(CallOutcome {
            id: b_id,
            status: CallStatus::Dropped,
        });
        r_i.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_i.cancels.load(AtomicOrdering::SeqCst),
            0,
            "dropping same-lap box call B after A already Played on lap 30 must not cancel lap-30 stop"
        );
        assert!(r_i.played_box_in_stint(0));

        // Next lap (lap 31, same stint 0): re-issue B2 presses and drops -> DOES cancel B2's
        // unplayed lap-31 press, while played_box_in_stint(0) stays true!
        r_i.update_live_pit(31, 0, false);
        let b2_id = r_i.next_id();
        r_i.register_pit_call(b2_id, pit_i.clone(), 31, 0);
        rt.block_on(pit_i.request_stop(true)).unwrap();
        assert!(r_i.note_pit_pressed(Some(b2_id), true).is_none());
        let _ = r_i.ready_tx.send(make_call(b2_id, CallPriority::Urgent));
        assert_eq!(r_i.drain_ready().len(), 1);
        r_i.on_call_outcome(CallOutcome {
            id: b2_id,
            status: CallStatus::Dropped,
        });
        r_i.drain_pending_cancels(rt.handle());
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(30)).await });
        assert_eq!(
            svc_i.cancels.load(AtomicOrdering::SeqCst),
            1,
            "dropping unplayed lap-31 re-issue B2 must cancel B2's lap-31 press"
        );
        assert!(r_i.played_box_in_stint(0));

        // After `CancelStop` revokes pending pit calls, `played_box_in_stint` clears:
        r_i.revoke_pending_pit_calls();
        assert!(!r_i.played_box_in_stint(0));

        // (j) With `auto_prepare_pit_stops = false`, `ControllerEvent::Speak(BoxNow)` must still
        // mark `call_id` as a box call so same-lap `flipped_back` recovery works.
        let mut r_j = StrategyRunner::new();
        r_j.update_live_pit(30, 0, false);
        let sp_id = r_j.next_id();
        let sp_follow = r_j.next_id();
        let speak_box = ControllerEvent::Speak(crate::engineer::strategy::controller::StrategySpeech {
            kind: crate::engineer::strategy::controller::StrategySpeechKind::BoxNow {
                compound: Some("Medium".into()),
                reason: crate::engineer::strategy::controller::BoxReason::Strategy,
            },
            priority: CallPriority::Urgent,
            deadline: CallDeadline::PitEntryThisLap,
            invalidate_when: Vec::new(),
            strategy_move_id: Some("box now: new medium".into()),
            baseline: CallCheckState {
                lap: 30,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 2800.0,
            epoch: 1,
            lang: "en".into(),
            time_to_pit_entry_s: Some(25.0),
            one_shot_tag: None,
        });
        assert!(
            r_j.track_box_event(&speak_box, sp_id, sp_follow, None, 30, 0)
                .is_none()
        );
        assert!(
            r_j.is_box_call(sp_id),
            "Speak(BoxNow) with auto_prepare off must mark call_id as a box call"
        );
        let _ = r_j.ready_tx.send(make_call(sp_id, CallPriority::Urgent));
        assert_eq!(r_j.drain_ready().len(), 1);
        r_j.on_call_outcome(CallOutcome {
            id: sp_id,
            status: CallStatus::Dropped,
        });
        assert_eq!(r_j.last_urgent_box, UrgentBoxState::Dropped);
        assert!(!r_j.played_box_in_stint(0));
    }

    #[test]
    fn drop_stale_proactive_front_notifies_controller_on_box_flipped_back() {
        use crate::config::AutoFuelSaving;
        use crate::engineer::proactive::{
            CallCheckState, CallDeadline, CallPriority, ProactiveCallCandidate, QueuedCall,
        };
        use crate::engineer::strategy::{
            Compound, FuelTarget, LeadDelta, Move, PitServiceChoice, TyreFit, WakeEvent,
            controller::ControllerTick,
            orders::DriverStrategyOrders,
            search::{Expected, PlanSummary, StrategySnapshot},
        };
        use crate::engineer::tool::RaceNow;

        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.track = Some(straight());

        // Trigger a real lap-30 BoxNow in the controller so `urgent_box_lap == Some((30, 0))`.
        let med = Compound::from_name("Medium");
        let fit = TyreFit {
            compound: med,
            used_tread_pct: None,
        };
        let plan = PlanSummary {
            r#move: Move::BoxNow(PitServiceChoice {
                tyres: [
                    Some(fit.clone()),
                    Some(fit.clone()),
                    Some(fit.clone()),
                    Some(fit),
                ],
                fuel: FuelTarget::ToFlag,
                repair_bodywork: false,
                post_stop_plan: None,
            }),
            rank: 1,
            expected: Expected {
                races: 512,
                pos_mean: 5.0,
                pos_p10: 4.0,
                pos_p90: 6.0,
                laps_mean: 56.0,
                stops_mean: 1.0,
                time_s_mean: 5400.0,
                time_s_p10: 5390.0,
                time_s_p90: 5410.0,
                p_dry: 0.0,
                p_out_of_tyres: 0.0,
            },
            lead_over_next: Some(LeadDelta {
                pos_mean: 1.5,
                pos_se: 0.1,
                time_s_mean: 10.0,
                time_s_se: 0.5,
            }),
            lead_over_distinct_call: Some(LeadDelta {
                pos_mean: 1.5,
                pos_se: 0.1,
                time_s_mean: 10.0,
                time_s_se: 0.5,
            }),
            leaves_on_wets: Some(false),
            lead_over_stay_out: Some(LeadDelta {
                pos_mean: 1.5,
                pos_se: 0.1,
                time_s_mean: 10.0,
                time_s_se: 0.5,
            }),
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for: 3,
            hinges_on: Vec::new(),
            follows: None,
            outlap_traffic: None,
        };
        let tick = ControllerTick {
            epoch: 1,
            race: RaceNow {
                lap: 30,
                pit_stops: 0,
                session_time_s: 2800.0,
                ..RaceNow::default()
            },
            wetness_step: 0,
            rain_level: 0,
            strategy: Some(StrategySnapshot {
                at_s: 2800.0,
                root_lap: 30,
                root_pit_stops: 0,
                root_in_pit_lane: false,
                wake_event: WakeEvent::LapFinished,
                races_simulated: 512,
                moves_evaluated: 4,
                plans: vec![plan],
                advisory_save: None,
                rivals: Vec::new(),
            }),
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
            past_pit_entry: false,
            time_to_pit_entry_s: Some(30.0),
            speech_pending: false,
            lang: "en".into(),
        };
        assert!(!engineer.strategy.controller.tick(&tick).is_empty());
        assert_eq!(engineer.strategy.controller.urgent_box_lap(), Some((30, 0)));

        // Park the unstarted BoxNow call at the front of `line`, held by the spotter.
        let id = engineer.strategy.next_id();
        engineer.strategy.mark_box_call(id);
        engineer.strategy.last_urgent_id = id;
        engineer.strategy.last_urgent_box = UrgentBoxState::Active;
        let call = QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: "Box this lap.".into(),
                lang: "en".into(),
                priority: CallPriority::Urgent,
                deadline: CallDeadline::PitEntryThisLap,
                invalidate_when: Vec::new(),
            },
            strategy_move_id: Some("box now: new medium".into()),
            baseline: CallCheckState {
                lap: 30,
                under_fcy: false,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            baseline_session_time_s: 2800.0,
            epoch: 1,
        };
        let mut playback = Playback::new(SpeechOutput::ready(piece()), true);
        playback.proactive = Some((call, engineer.now()));
        playback.started = false;
        engineer.line.push_back(playback);

        // Spotter holds, strategy flips to StayOut, spotter releases -> drop_stale_proactive_front
        // drops the unstarted call AND must reset controller.urgent_box_lap!
        engineer.hold(true);
        engineer.strategy_top_move_override = Some("stay out".into());
        engineer.hold(false);
        assert!(engineer.line.is_empty());
        assert_eq!(
            engineer.strategy.controller.urgent_box_lap(),
            None,
            "drop_stale_proactive_front flipping back an unstarted BoxNow must notify on_box_call_flipped_back"
        );
    }

    #[test]
    fn dropped_one_shot_strategy_call_rearms_up_to_cap_and_ignores_stale_epoch_or_race_over() {
        use crate::engineer::{
            strategy::{
                Compound, Move, WakeEvent,
                controller::{
                    ControllerEvent, ControllerTick, MAX_ONE_SHOT_REARMS, OneShotCallTag,
                    StrategySpeech, StrategySpeechKind,
                },
                orders::DriverStrategyOrders,
                search::{Expected, PlanSummary, StopForecast, StopTyreAction, StrategySnapshot},
            },
            tool::RaceNow,
        };

        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let make_l3_tick = |epoch: i64, lap: u32, pit_stops: u32| {
            let plan = PlanSummary {
                r#move: Move::StayOut,
                rank: 1,
                expected: Expected {
                    races: 512,
                    pos_mean: 3.0,
                    pos_p10: 2.0,
                    pos_p90: 4.0,
                    laps_mean: 57.0,
                    stops_mean: 2.0,
                    time_s_mean: 5400.0,
                    time_s_p10: 5390.0,
                    time_s_p90: 5410.0,
                    p_dry: 0.0,
                    p_out_of_tyres: 0.0,
                },
                lead_over_next: None,
                lead_over_distinct_call: None,
                leaves_on_wets: None,
                lead_over_stay_out: None,
                stay_out_over_dry_cap: false,
                lead_over_other_kind: None,
                held_for: 2,
                hinges_on: Vec::new(),
                follows: Some(StopForecast {
                    share: 1.0,
                    lap_p10: 28,
                    lap_median: 28,
                    lap_p90: 29,
                    compound: Compound::from_name("Medium"),
                    compound_share: 1.0,
                    tyre_action: StopTyreAction::Keep,
                }),
                outlap_traffic: None,
            };
            ControllerTick {
                epoch,
                race: RaceNow {
                    lap,
                    pit_stops,
                    session_time_s: f64::from(lap) * 100.0,
                    ..RaceNow::default()
                },
                strategy: Some(StrategySnapshot {
                    at_s: f64::from(lap) * 100.0,
                    root_lap: lap,
                    root_pit_stops: pit_stops,
                    root_in_pit_lane: false,
                    wake_event: WakeEvent::LapFinished,
                    races_simulated: 512,
                    moves_evaluated: 2,
                    plans: vec![plan],
                    advisory_save: None,
                    rivals: Vec::new(),
                }),
                strategy_calls: true,
                orders: DriverStrategyOrders::default(),
                lang: "en".into(),
                ..ControllerTick::default()
            }
        };

        // Initial emission + MAX_ONE_SHOT_REARMS (2) drops -> re-emits twice, then caps on 3rd drop.
        for attempt in 0..=MAX_ONE_SHOT_REARMS {
            engineer.strategy.update_live_pit(3 + u32::from(attempt), 0, false);
            let ev = engineer.strategy.controller.tick(&make_l3_tick(1, 3 + u32::from(attempt), 0));
            let speech = ev.iter().find_map(|e| match e {
                ControllerEvent::Speak(s)
                    if matches!(s.kind, StrategySpeechKind::RacePlanBrief { .. }) =>
                {
                    Some(s)
                }
                _ => None,
            });
            let speech = speech.unwrap_or_else(|| {
                panic!("attempt {attempt} should emit RacePlanBrief, got {ev:?}")
            });
            assert_eq!(speech.one_shot_tag, Some(OneShotCallTag::RacePlanBrief));
            let id = engineer.strategy.next_id();
            engineer.strategy.track_one_shot_event(&ev[0], id);
            engineer.report(CallOutcome {
                id,
                status: CallStatus::Dropped,
            });
        }
        // After 3rd drop (cap = 2 retries exhausted), must NOT re-emit.
        let ev_capped = engineer.strategy.controller.tick(&make_l3_tick(1, 6, 0));
        assert!(
            !ev_capped.iter().any(|e| matches!(
                e,
                ControllerEvent::Speak(StrategySpeech {
                    kind: StrategySpeechKind::RacePlanBrief { .. },
                    ..
                })
            )),
            "must stop re-arming after MAX_ONE_SHOT_REARMS ({MAX_ONE_SHOT_REARMS}) drops: {ev_capped:?}"
        );

        // Stale epoch drop and race_over drop must NOT re-arm PitExitBrief.
        let mut eng2 = Engineer::new(reqwest::Client::new(), None);
        eng2.strategy.update_live_pit(30, 1, false);
        let mut exit = make_l3_tick(2, 30, 0);
        let _ = eng2.strategy.controller.tick(&exit);
        exit.race.in_pit_lane = true;
        let _ = eng2.strategy.controller.tick(&exit);
        exit.race.in_pit_lane = false;
        exit.race.pit_stops = 1;
        exit.live_margin_laps = Some(0.5);
        exit.strategy = Some(strategy::search::StrategySnapshot {
            at_s: 3050.0,
            root_lap: 30,
            root_pit_stops: 1,
            root_in_pit_lane: false,
            wake_event: strategy::WakeEvent::OurStopFinished,
            races_simulated: 256,
            moves_evaluated: 2,
            plans: vec![strategy::search::PlanSummary {
                r#move: strategy::Move::StayOut,
                rank: 1,
                expected: strategy::search::Expected {
                    races: 256,
                    pos_mean: 2.0,
                    pos_p10: 1.0,
                    pos_p90: 3.0,
                    laps_mean: 25.0,
                    stops_mean: 0.0,
                    time_s_mean: 2500.0,
                    time_s_p10: 2490.0,
                    time_s_p90: 2510.0,
                    p_dry: 0.0,
                    p_out_of_tyres: 0.0,
                },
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
        let ev_exit = eng2.strategy.controller.tick(&exit);
        assert!(ev_exit.iter().any(|e| matches!(
            e,
            ControllerEvent::Speak(StrategySpeech {
                kind: StrategySpeechKind::PitExitBrief { stint: 2, .. },
                ..
            })
        )));
        // Drop with race_over = true -> must NOT re-arm.
        let id2 = eng2.strategy.next_id();
        eng2.strategy.track_one_shot_event(&ev_exit[0], id2);
        eng2.strategy.race_over = true;
        eng2.strategy.on_call_outcome(CallOutcome {
            id: id2,
            status: CallStatus::Dropped,
        });
        let ev_after = eng2.strategy.controller.tick(&exit);
        assert!(
            ev_after.is_empty(),
            "drop after race_over must NOT re-arm PitExitBrief: {ev_after:?}"
        );
    }
}
