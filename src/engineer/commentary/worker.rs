//! The commentary's worker, off the UI thread: it follows the session (its moments and its mood)
//! and has Easy write a remark about each moment, one at a time.

use super::{
    CommentaryOutcome, QueuedCommentary,
    pulse::{
        CommentaryMoment, CommentaryThresholds, MomentKind, PulseSample, PulseTracker, QuietState,
    },
};
use crate::{
    account::Account,
    config::{ArrayStr, EngineerStyle, ModelConfig, ModelProvider},
    engineer::{
        answer::{
            byok::ByokAnswers,
            client::{AnswerClient, AnswerMode, AnswerRequest, MotivationError, ReplyLanguage},
            prompt::{AnswerPrompts, AnswerTools, build_prompts, build_tools},
            transcript::TranscriptEntry,
        },
        game_session,
        tool::Engineer as EngineerTool,
    },
    language,
    provider::{
        bono_cloud::{self, CommentaryAccess, GameSession, Lease},
        claude,
    },
};
use futures::future::BoxFuture;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

/// The longest remark said. Easy is told 16 words, some 7 s, to fit most straights: a longer one is
/// still said on a longer straight, running on isn't.
const MAX_WORDS: usize = 35;
/// The same, for languages that don't put spaces between words
const MAX_CHARS: usize = 300;
/// What Easy replies when a moment isn't worth a word
const SILENCE: &str = "[SILENCE]";
/// The spotter's calls a moment is told with: the latest, from the last while
const SPOTTER_CALLS: usize = 5;
const SPOTTER_CALLS_FOR: Duration = Duration::from_secs(30);
/// How long a commentary request may take before it's dropped so a stall can't outlive the moment
const WRITE_TIMEOUT: Duration = Duration::from_secs(12);

/// One progress snapshot, with the engineer's side of it
#[derive(Clone, Debug)]
pub struct CommentaryTick {
    pub sample: PulseSample,
    pub quiet: QuietState,
    /// The setting (`proactive_commentary`). Without it only the mood is followed: nothing is
    /// asked of the model.
    pub remarks: bool,
    /// The pilot asked something in this session: on the trial, nothing is said before
    pub pilot_asked: bool,
    pub style: EngineerStyle,
    pub corner_names: bool,
    /// The engineer can change the game's pit menu
    pub has_pit: bool,
    pub lang: ArrayStr<2>,
    /// What was said on the radio before
    pub transcript: Vec<TranscriptEntry>,
}

pub enum Message {
    Tick(Box<CommentaryTick>),
    /// A pilot turn started: drop any in-flight remark immediately so the provider isn't busy.
    CancelWriting,
    /// What became of a remark
    Outcome(u64, CommentaryOutcome),
    Spotter {
        text: String,
        /// It's about a car alongside
        traffic: bool,
    },
}

/// What a remark is written from
pub struct RemarkRequest {
    /// The game session it's for
    pub game: Option<GameSession>,
    pub style: EngineerStyle,
    pub has_pit: bool,
    pub prompts: AnswerPrompts,
    pub tools: AnswerTools,
    pub request: AnswerRequest,
}

/// What the worker asks of the model backend
pub trait CommentaryClient: Send + Sync {
    fn access(&self) -> BoxFuture<'_, anyhow::Result<CommentaryAccess>>;
    fn write(&self, remark: RemarkRequest) -> BoxFuture<'_, Result<String, MotivationError>>;
}

pub struct BonoCloudCommentaryClient {
    pub account: Account,
    pub client: reqwest::Client,
    /// The account's lease, which the conversation and the race analyst share
    pub lease: Lease,
}

impl CommentaryClient for BonoCloudCommentaryClient {
    fn access(&self) -> BoxFuture<'_, anyhow::Result<CommentaryAccess>> {
        Box::pin(bono_cloud::commentary_access(&self.account, &self.client))
    }

    fn write(&self, remark: RemarkRequest) -> BoxFuture<'_, Result<String, MotivationError>> {
        Box::pin(async move {
            if let Some(game) = remark.game {
                self.lease.set_game(game);
            }
            AnswerClient::new(self.lease.clone(), remark.prompts, remark.tools)
                .send_motivation(remark.request)
                .await
        })
    }
}

/// Runs commentary remarks directly against a BYOK provider (`Claude`, `Ollama`, or `OpenAi`)
/// through [`ByokAnswers`], initializing the client lazily off the UI thread so Ollama's
/// thinking-capability check stays cached across remarks.
pub struct ByokCommentaryClient {
    model: ModelConfig,
    client: reqwest::Client,
    answers: tokio::sync::Mutex<Option<Arc<ByokAnswers>>>,
}

impl ByokCommentaryClient {
    pub fn new(model: ModelConfig, client: reqwest::Client) -> Self {
        Self {
            model,
            client,
            answers: tokio::sync::Mutex::new(None),
        }
    }
}

impl CommentaryClient for ByokCommentaryClient {
    fn access(&self) -> BoxFuture<'_, anyhow::Result<CommentaryAccess>> {
        Box::pin(async { Ok(CommentaryAccess::Subscriber) })
    }

    fn write(&self, remark: RemarkRequest) -> BoxFuture<'_, Result<String, MotivationError>> {
        Box::pin(async move {
            let answers = {
                let mut slot = self.answers.lock().await;
                if let Some(existing) = slot.as_ref() {
                    existing.clone()
                } else {
                    if *self.model.provider() == ModelProvider::Claude
                        && !claude::has_credentials(&self.model.claude)
                    {
                        return Err(MotivationError::Forbidden);
                    }
                    let built = Arc::new(
                        ByokAnswers::new(
                            &self.model,
                            remark.style,
                            remark.has_pit,
                            false,
                            self.client.clone(),
                        )
                        .map_err(MotivationError::Other)?,
                    );
                    *slot = Some(built.clone());
                    built
                }
            };
            answers
                .send_motivation(remark.style, remark.has_pit, remark.request)
                .await
        })
    }
}

/// The recording's tool, let go of off the runtime's workers: the last of a recording's tools
/// joins its data thread as it's dropped
struct Recording {
    tool: Option<EngineerTool>,
    released: Option<oneshot::Sender<()>>,
}

impl Recording {
    fn tool(&self) -> &EngineerTool {
        self.tool.as_ref().expect("only taken as it's dropped")
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let (tool, released) = (self.tool.take(), self.released.take());
        let release = move || {
            drop(tool);
            if let Some(released) = released {
                let _ = released.send(());
            }
        };
        match Handle::try_current() {
            Ok(rt) => drop(rt.spawn_blocking(release)),
            Err(_) => release(),
        }
    }
}

/// The worker's ends: it stops once `messages` is dropped
pub struct WorkerHandle {
    pub messages: mpsc::UnboundedSender<Message>,
    pub remarks: mpsc::UnboundedReceiver<QueuedCommentary>,
    /// Told once the worker let go of the recording's tool
    pub released: oneshot::Receiver<()>,
    /// Whether exiting clears the recording's mood; set to `false` when replaced by another
    /// worker on the same recording while `Spicy` stays active.
    pub clear_mood_on_exit: Arc<AtomicBool>,
}

/// Starts the worker for `tool`'s recording, on the current runtime. `unsupported` is set once the
/// website says it doesn't know these requests, and nothing is asked while it is.
pub fn spawn_commentary_worker(
    tool: EngineerTool,
    client: Arc<dyn CommentaryClient>,
    unsupported: Arc<AtomicBool>,
) -> WorkerHandle {
    spawn_commentary_worker_with_timeout(tool, client, unsupported, WRITE_TIMEOUT)
}

fn spawn_commentary_worker_with_timeout(
    tool: EngineerTool,
    client: Arc<dyn CommentaryClient>,
    unsupported: Arc<AtomicBool>,
    write_timeout: Duration,
) -> WorkerHandle {
    let (messages, inbox) = mpsc::unbounded_channel();
    let (send, remarks) = mpsc::unbounded_channel();
    let (released_tx, released) = oneshot::channel();
    let clear_mood_on_exit = Arc::new(AtomicBool::new(true));
    let worker = Worker {
        recording: Arc::new(Recording {
            tool: Some(tool),
            released: Some(released_tx),
        }),
        client,
        unsupported,
        clear_mood_on_exit: clear_mood_on_exit.clone(),
        write_timeout,
        remarks: send,
        tracker: PulseTracker::new(CommentaryThresholds::default()),
        now_s: 0.0,
        access: None,
        writing: None,
        spotter_calls: VecDeque::new(),
    };
    tokio::spawn(worker.run(inbox));
    WorkerHandle {
        messages,
        remarks,
        released,
        clear_mood_on_exit,
    }
}

struct Worker {
    recording: Arc<Recording>,
    client: Arc<dyn CommentaryClient>,
    unsupported: Arc<AtomicBool>,
    clear_mood_on_exit: Arc<AtomicBool>,
    write_timeout: Duration,
    remarks: mpsc::UnboundedSender<QueuedCommentary>,
    tracker: PulseTracker,
    /// The session's time at the last tick
    now_s: f64,
    /// What the account may have in the session (epoch) it was asked for. Set to
    /// [`CommentaryAccess::None`] once the website refuses a remark: the next session asks again.
    access: Option<(i64, CommentaryAccess)>,
    /// The remark being written
    writing: Option<Writing>,
    spotter_calls: VecDeque<(Instant, String)>,
}

struct Writing {
    moment: CommentaryMoment,
    lang: ArrayStr<2>,
    reply: BoxFuture<'static, Result<Reply, MotivationError>>,
}

struct Reply {
    access: CommentaryAccess,
    /// What Easy wrote; none when the account's `access` doesn't let it be asked
    text: Option<String>,
}

impl Worker {
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Message>) {
        loop {
            let written = async {
                match &mut self.writing {
                    Some(writing) => (&mut writing.reply).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                message = inbox.recv() => match message {
                    Some(message) => self.take(message),
                    None => break,
                },
                reply = written => self.written(reply),
            }
        }
        if self.clear_mood_on_exit.load(Ordering::Acquire) {
            self.recording.tool().set_mood(None);
        }
    }

    fn take(&mut self, message: Message) {
        match message {
            Message::Tick(tick) => self.tick(&tick),
            Message::CancelWriting => self.drop_writing(),
            Message::Outcome(id, outcome) => self.tracker.on_outcome(id, outcome, self.now_s),
            Message::Spotter { text, traffic } => {
                if traffic {
                    self.tracker.record_spotter_traffic(self.now_s);
                }
                self.spotter_calls.push_back((Instant::now(), text));
                if self.spotter_calls.len() > SPOTTER_CALLS {
                    self.spotter_calls.pop_front();
                }
            }
        }
    }

    fn drop_writing(&mut self) {
        if let Some(writing) = self.writing.take() {
            self.tracker
                .on_outcome(writing.moment.id, CommentaryOutcome::Dropped, self.now_s);
        }
    }

    fn tick(&mut self, tick: &CommentaryTick) {
        let epoch = tick.sample.epoch;
        self.now_s = tick.sample.session_time_s;
        let moment = self.tracker.tick(&tick.sample, tick.quiet);
        if tick.style == EngineerStyle::Spicy {
            self.recording.tool().set_mood(self.tracker.mood());
        }
        if let Some(writing) = &self.writing
            && (!tick.remarks || tick.quiet.turn_active || writing.moment.epoch != epoch)
        {
            self.drop_writing();
        }
        let Some(moment) = moment else {
            return;
        };
        let known = (self.access.as_ref())
            .filter(|(asked_for, _)| *asked_for == epoch)
            .map(|(_, access)| *access);
        if !tick.remarks
            || self.unsupported.load(Ordering::Relaxed)
            || known.is_some_and(|access| !may_speak(access, tick.pilot_asked))
        {
            self.tracker
                .on_outcome(moment.id, CommentaryOutcome::Dropped, self.now_s);
            return;
        }
        log::debug!(
            "Commentary moment {} sent to Easy: {} (mood: {})",
            moment.id,
            moment.summary,
            (self.tracker.mood()).map_or_else(|| "none".to_owned(), |mood| mood.summary()),
        );
        // The tracker only gives another while one is being written when it matters more
        self.writing = Some(Writing {
            reply: self.write(&moment, tick, known),
            moment,
            lang: tick.lang,
        });
    }

    /// Has Easy write a remark about `moment`, with the snapshot and prompts of a pilot's turn.
    /// `known`: what the account may have, when it was asked already.
    fn write(
        &self,
        moment: &CommentaryMoment,
        tick: &CommentaryTick,
        known: Option<CommentaryAccess>,
    ) -> BoxFuture<'static, Result<Reply, MotivationError>> {
        let question = question(&moment.summary, &self.spotter_calls);
        let include_tyres = moment.kinds.iter().any(|kind| {
            matches!(
                kind,
                MomentKind::TyreOrBrakeDrift | MomentKind::TyreIgnoredWarning
            )
        });
        let (recording, client, write_timeout) = (
            self.recording.clone(),
            self.client.clone(),
            self.write_timeout,
        );
        let tick = tick.clone();
        Box::pin(async move {
            let access = match known {
                Some(access) => access,
                None => client.access().await.map_err(MotivationError::Other)?,
            };
            if !may_speak(access, tick.pilot_asked) {
                return Ok(Reply { access, text: None });
            }
            let tool = recording.tool();
            let sim = tool.sim().unwrap_or_default();
            let game = match game_session(tool.pool(), sim).await {
                Ok((_, game)) => game,
                Err(e) => {
                    log::warn!("Couldn't read the game session for the commentary: {e:#}");
                    None
                }
            };
            let (snapshot, situation) = tool.motivation_snapshot(include_tyres).await;
            let remark = RemarkRequest {
                game,
                style: tick.style,
                has_pit: tick.has_pit,
                prompts: build_prompts(Some(sim), tick.has_pit, tick.corner_names, tick.style),
                tools: build_tools(tick.has_pit, tool.has_strategy_engine()),
                request: AnswerRequest {
                    turn_id: format!("turn-{:032x}", rand::random::<u128>()),
                    mode: AnswerMode::Motivation,
                    reply_language: ReplyLanguage {
                        code: tick.lang.to_string(),
                        name: language::name(tick.lang).unwrap_or_else(|| tick.lang.to_string()),
                        explicit: true,
                    },
                    situation,
                    transcript: tick.transcript,
                    question,
                    snapshot,
                },
            };
            let text = tokio::time::timeout(write_timeout, client.write(remark))
                .await
                .map_err(|_| {
                    MotivationError::Other(anyhow::anyhow!("commentary request timed out"))
                })??;
            Ok(Reply {
                access,
                text: Some(text),
            })
        })
    }

    fn written(&mut self, reply: Result<Reply, MotivationError>) {
        let Some(Writing { moment, lang, .. }) = self.writing.take() else {
            return;
        };
        let outcome = match reply {
            Ok(Reply { access, text }) => {
                self.access = Some((moment.epoch, access));
                match text.as_deref().map(spoken) {
                    Some(Ok(text)) => {
                        let _ = self.remarks.send(QueuedCommentary {
                            id: moment.id,
                            text,
                            lang,
                            epoch: moment.epoch,
                            baseline_session_time_s: moment.session_time_s,
                            allow_after_finish: moment.allow_after_finish,
                            warning: moment.warning,
                            place: moment.place,
                        });
                        // The engineer tells what becomes of it
                        return;
                    }
                    Some(Err(unsaid)) => {
                        match unsaid {
                            Unsaid::Silence => {
                                log::debug!("Commentary moment {}: Easy chose silence", moment.id)
                            }
                            reason => log::info!(
                                "Commentary moment {}: Easy's reply isn't said ({reason:?}): \
                                 {:?}",
                                moment.id,
                                text.as_deref().unwrap_or_default(),
                            ),
                        }
                        CommentaryOutcome::Silenced
                    }
                    None => {
                        log::debug!("Commentary moment {}: the account may not ask", moment.id);
                        CommentaryOutcome::Dropped
                    }
                }
            }
            Err(error @ (MotivationError::AllowanceExhausted | MotivationError::Forbidden)) => {
                log::info!("No more race commentary this session: {error:?}");
                self.access = Some((moment.epoch, CommentaryAccess::None));
                CommentaryOutcome::Dropped
            }
            Err(MotivationError::UnsupportedMode) => {
                log::info!("Bono Cloud doesn't take race commentary yet: it's off");
                self.unsupported.store(true, Ordering::Relaxed);
                CommentaryOutcome::Dropped
            }
            Err(MotivationError::Other(e)) => {
                log::warn!("Couldn't write a race commentary remark: {e:#}");
                CommentaryOutcome::Dropped
            }
        };
        self.tracker.on_outcome(moment.id, outcome, self.now_s);
    }
}

/// Which kind of unasked Motivation call is being evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotivationKind {
    /// Optional flavor commentary (`proactive_commentary`); Trial waits for first PTT.
    Flavor,
    /// Deterministic strategy / fuel-saving radio call; Trial allowed from lap 1.
    Strategy,
}

/// On the trial, only once the pilot used Bono Cloud themselves: commentary never starts it
fn may_speak(access: CommentaryAccess, pilot_asked: bool) -> bool {
    may_speak_for(MotivationKind::Flavor, access, pilot_asked)
}

pub(crate) fn may_speak_for(
    kind: MotivationKind,
    access: CommentaryAccess,
    pilot_asked: bool,
) -> bool {
    match kind {
        MotivationKind::Flavor => match access {
            CommentaryAccess::Subscriber => true,
            CommentaryAccess::Trial => pilot_asked,
            CommentaryAccess::None => false,
        },
        MotivationKind::Strategy => {
            matches!(
                access,
                CommentaryAccess::Subscriber | CommentaryAccess::Trial
            )
        }
    }
}

/// Prompt for strategy/fuel-saving Motivation turns: relays the concrete instruction from the
/// `Moment:` line in 16-22 spoken words, forbidding `[SILENCE]` on urgent pit calls.
pub(crate) fn strategy_question(moment: &str, urgent: bool) -> String {
    if urgent {
        format!(
            "Moment: {moment}\nRelay the strategy instruction from the Moment line in 16 to 22 \
             spoken words, plain speech; never reply {SILENCE} on urgent pit calls."
        )
    } else {
        format!(
            "Moment: {moment}\nRelay the strategy update from the Moment line in 16 to 22 spoken \
             words, plain speech; do not add unstated pit instructions."
        )
    }
}

/// Validates Easy's strategy Motivation reply (`[SILENCE]` is rejected on urgent calls).
pub(crate) fn spoken_strategy(reply: &str, urgent: bool) -> Result<String, Unsaid> {
    match spoken(reply) {
        Ok(text) => Ok(text),
        Err(Unsaid::Silence) if urgent => Err(Unsaid::Silence),
        Err(err) => Err(err),
    }
}

/// What Easy is asked about a moment (see `## Motivation turns` in `easy.md`)
fn question(summary: &str, spotter_calls: &VecDeque<(Instant, String)>) -> String {
    let recent = (spotter_calls.iter())
        .filter(|(at, _)| at.elapsed() < SPOTTER_CALLS_FOR)
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>();
    let recent = match recent.is_empty() {
        true => "nothing".to_owned(),
        false => recent.join("; "),
    };
    format!(
        "Moment: {summary}\nRecent spotter: {recent}.\nGive no pit or strategy instruction. \
         Speak in one short sentence, two at most, of 8 to 12 words, at most 16 words in all, any \
         warning first, or reply {SILENCE}."
    )
}

/// Why Easy's reply isn't said
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unsaid {
    /// It replied [`SILENCE`]: the moment isn't worth a word
    Silence,
    Empty,
    /// More than [`MAX_WORDS`] words or [`MAX_CHARS`] characters
    TooLong,
    /// Markdown, symbols or control characters: not plain speech
    NotPlainSpeech,
}

/// What's said of Easy's `reply`, or why nothing is
fn spoken(reply: &str) -> Result<String, Unsaid> {
    let text = reply.split_whitespace().collect::<Vec<_>>().join(" ");
    let words = text.split(' ').count();
    let written = |c: char| c.is_control() || "*#`/_[]<>|".contains(c);
    if text.is_empty() {
        Err(Unsaid::Empty)
    } else if text.contains(SILENCE) {
        Err(Unsaid::Silence)
    } else if words > MAX_WORDS || text.chars().count() > MAX_CHARS {
        Err(Unsaid::TooLong)
    } else if text.contains(written) {
        Err(Unsaid::NotPlainSpeech)
    } else {
        Ok(text)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        account::tests::signed_in,
        arrstr,
        engineer::{commentary::pulse::Rival, tool::SituationHeader},
        provider::bono_cloud::tests::{cloud_error, lease_body, mock_headers},
        sqlite::{Database, pool::Pool},
    };
    use std::{num::NonZeroUsize, sync::Mutex};

    type Written = Result<String, MotivationError>;

    /// Stands in for the website: what it's asked for, answered as the test says
    pub struct Website {
        access: Mutex<CommentaryAccess>,
        pub access_asked: Mutex<u32>,
        asked: mpsc::UnboundedSender<(RemarkRequest, oneshot::Sender<Written>)>,
    }

    pub type Asked = mpsc::UnboundedReceiver<(RemarkRequest, oneshot::Sender<Written>)>;

    impl Website {
        pub fn new(access: CommentaryAccess) -> (Arc<Self>, Asked) {
            let (asked, requests) = mpsc::unbounded_channel();
            let website = Self {
                access: Mutex::new(access),
                access_asked: Mutex::default(),
                asked,
            };
            (Arc::new(website), requests)
        }
    }

    impl CommentaryClient for Website {
        fn access(&self) -> BoxFuture<'_, anyhow::Result<CommentaryAccess>> {
            *self.access_asked.lock().unwrap() += 1;
            let access = *self.access.lock().unwrap();
            Box::pin(async move { Ok(access) })
        }

        fn write(&self, remark: RemarkRequest) -> BoxFuture<'_, Written> {
            let (answer, written) = oneshot::channel();
            let _ = self.asked.send((remark, answer));
            Box::pin(async move {
                (written.await)
                    .unwrap_or_else(|_| Err(MotivationError::Other(anyhow::anyhow!("gone"))))
            })
        }
    }

    /// The next thing `events` has, which must come
    pub async fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> T {
        (tokio::time::timeout(Duration::from_secs(10), events.recv()).await)
            .expect("nothing came")
            .expect("it ended")
    }

    /// Nothing comes from `events`, though there's been time for it
    pub async fn nothing<T>(events: &mut mpsc::UnboundedReceiver<T>) {
        let more = tokio::time::timeout(Duration::from_millis(300), events.recv()).await;
        assert!(more.is_err(), "something came");
    }

    pub fn tool(dir: &tempfile::TempDir, sim: &'static str) -> EngineerTool {
        let one = NonZeroUsize::new(1).unwrap();
        let db = Database::read_only(Arc::new(dir.path().join("race.db")));
        EngineerTool::new(Pool::new(db, one, one)).with_sim(sim)
    }

    /// A session with a rival behind, its clock and rival the test's to move
    pub fn sample(session_type: &str) -> PulseSample {
        PulseSample {
            epoch: 1,
            sim: Some("lmu".into()),
            session_type: Some(session_type.into()),
            phase: Some("green".into()),
            session_time_s: 1000.0,
            lap: 5,
            laps_completed: 4,
            stint: Some(1),
            rival_behind: Some(Rival {
                vehicle: 7,
                name: "Moreau".into(),
                gap_s: Some(20.0),
                ..Rival::default()
            }),
            ..PulseSample::default()
        }
    }

    struct Run {
        tick: CommentaryTick,
        worker: WorkerHandle,
        requests: Asked,
        tool: EngineerTool,
        _dir: tempfile::TempDir,
    }

    impl Run {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let tool = tool(&dir, "lmu");
            let (website, requests) = Website::new(CommentaryAccess::Subscriber);
            let worker = spawn_commentary_worker(tool.clone(), website, Arc::default());
            let run = Self {
                tick: CommentaryTick {
                    sample: sample("race"),
                    quiet: QuietState::default(),
                    remarks: true,
                    pilot_asked: false,
                    style: EngineerStyle::Spicy,
                    corner_names: true,
                    has_pit: true,
                    lang: arrstr!("it"),
                    transcript: Vec::new(),
                },
                worker,
                requests,
                tool,
                _dir: dir,
            };
            run.send();
            run
        }

        fn send(&self) {
            let tick = Message::Tick(Box::new(self.tick.clone()));
            let _ = self.worker.messages.send(tick);
        }

        /// The rival behind stops, `after_s` from the last moment: worth a remark
        fn rival_stops(&mut self, after_s: f64) {
            let s = &mut self.tick.sample;
            s.session_time_s += after_s;
            s.lap += 1;
            let rival = s.rival_behind.as_mut().unwrap();
            rival.in_pit_lane = false;
            self.send();
            let s = &mut self.tick.sample;
            s.session_time_s += 1.0;
            let rival = s.rival_behind.as_mut().unwrap();
            (rival.in_pit_lane, rival.pit_stops) = (true, rival.pit_stops + 1);
            self.send();
            self.tick.sample.session_time_s += 2.0;
            self.send();
        }

        fn finishes(&mut self) {
            self.tick.sample.session_time_s += 1.0;
            self.tick.sample.player_finished = true;
            self.send();
        }

        fn next_session(&mut self) {
            self.tick.sample.epoch += 1;
            self.send();
        }
    }

    #[test]
    fn validates_plain_tts_rejects_markdown_and_over_35_words_and_silences_on_marker() {
        let says = |text: &str| spoken(text);
        assert_eq!(
            says(" Good lap.\nKeep it there. "),
            Ok("Good lap. Keep it there.".into())
        );
        assert_eq!(says("È a 2,1 secondi."), Ok("È a 2,1 secondi.".into()));
        for (nothing, why) in [
            ("", Unsaid::Empty),
            ("  ", Unsaid::Empty),
            ("[SILENCE]", Unsaid::Silence),
            ("[SILENCE].", Unsaid::Silence),
            ("**Good lap**", Unsaid::NotPlainSpeech),
            ("# Good", Unsaid::NotPlainSpeech),
            ("`good`", Unsaid::NotPlainSpeech),
            ("good/bad", Unsaid::NotPlainSpeech),
            ("good\u{7}", Unsaid::NotPlainSpeech),
        ] {
            assert_eq!(says(nothing), Err(why), "{nothing:?}");
        }
        assert!(says(&["word"; 35].join(" ")).is_ok());
        assert_eq!(says(&["word"; 36].join(" ")), Err(Unsaid::TooLong));
        // Without spaces
        assert_eq!(says(&"字".repeat(301)), Err(Unsaid::TooLong));
        // Too long wins over the symbols in it, so a regression in length is never mislabelled
        let symbols_and_long = format!("**{}", ["word"; 40].join(" "));
        assert_eq!(says(&symbols_and_long), Err(Unsaid::TooLong));
    }

    #[tokio::test]
    async fn a_remark_is_written_from_the_moment_and_the_radio() {
        let mut run = Run::new();
        for text in ["car left", "clear left"] {
            let text = text.to_owned();
            let _ = (run.worker.messages).send(Message::Spotter {
                text,
                traffic: true,
            });
        }
        run.rival_stops(0.0);
        let (asked, answer) = next(&mut run.requests).await;
        let request = asked.request;
        assert_eq!(request.mode, AnswerMode::Motivation);
        assert!(
            request.question.starts_with("Moment: "),
            "{}",
            request.question
        );
        assert!(
            request
                .question
                .contains("Give no pit or strategy instruction."),
            "{}",
            request.question
        );
        assert!(request.question.contains("at most 16 words in all, any warning first"));
        assert!(request.question.contains("Moreau"));
        assert!(
            request
                .question
                .contains("\nRecent spotter: car left; clear left.\n")
        );
        assert_eq!(request.reply_language.code, "it");
        assert_eq!(request.reply_language.name, "Italian");
        assert!(request.reply_language.explicit);

        answer.send(Ok("Moreau si ferma.".into())).unwrap();
        let remark = next(&mut run.worker.remarks).await;
        assert_eq!(
            remark,
            QueuedCommentary {
                id: remark.id,
                text: "Moreau si ferma.".into(),
                lang: arrstr!("it"),
                epoch: 1,
                baseline_session_time_s: 1003.0,
                allow_after_finish: false,
                // A rival's stop: nothing to act on, nor about the player's place
                warning: false,
                place: None,
            }
        );
        // Heard: the next routine moment keeps quiet for a while
        let played = Message::Outcome(remark.id, CommentaryOutcome::Played);
        let _ = run.worker.messages.send(played);
        run.rival_stops(40.0);
        nothing(&mut run.requests).await;
        run.rival_stops(100.0);
        next(&mut run.requests).await;
    }

    /// The first thing asked of the website starts the account's lease, for the session driven
    #[tokio::test]
    async fn a_remark_opens_the_lease_for_its_game_session() {
        let refused = cloud_error(429, "allowance_exhausted");
        let (url, requests) = mock_headers(vec![lease_body("lease-1"), refused], "").await;
        let (account, client) = (signed_in(url, "access-1"), reqwest::Client::new());
        let website = BonoCloudCommentaryClient {
            lease: Lease::new(account.clone(), client.clone()),
            account,
            client,
        };
        let remark = RemarkRequest {
            game: Some(GameSession::new(
                "Spa|race|1".into(),
                "iracing",
                "race",
                None,
            )),
            style: EngineerStyle::Spicy,
            has_pit: false,
            prompts: build_prompts(Some("iracing"), false, false, EngineerStyle::Spicy),
            tools: build_tools(false, false),
            request: AnswerRequest {
                turn_id: "turn-1".into(),
                mode: AnswerMode::Motivation,
                reply_language: ReplyLanguage {
                    code: "en".into(),
                    name: "English".into(),
                    explicit: true,
                },
                situation: SituationHeader::unknown(),
                transcript: Vec::new(),
                question: "Moment: personal best".into(),
                snapshot: "QUICK".into(),
            },
        };
        let refused = website.write(remark).await.unwrap_err();
        assert!(matches!(refused, MotivationError::AllowanceExhausted));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].1["sim"], "iracing");
        assert_eq!(requests[1].1["session_id"], "lease-1");
        assert_eq!(requests[1].1["mode"], "motivation");
    }

    #[tokio::test]
    async fn chequered_or_track_limit_supersedes_lower_priority_inflight_request() {
        let mut run = Run::new();
        run.rival_stops(0.0);
        let (_, routine) = next(&mut run.requests).await;
        // Another routine one waits its turn
        run.rival_stops(10.0);
        nothing(&mut run.requests).await;
        run.finishes();
        let (asked, flag) = next(&mut run.requests).await;
        assert!(
            asked.request.question.contains("finish"),
            "{}",
            asked.request.question
        );
        assert!(
            routine.send(Ok("Moreau stops.".into())).is_err(),
            "given up"
        );
        flag.send(Ok("Good race.".into())).unwrap();
        let remark = next(&mut run.worker.remarks).await;
        assert_eq!(remark.text, "Good race.");
        assert!(remark.allow_after_finish);
    }

    #[tokio::test]
    async fn halts_for_session_on_429_or_403_and_permanently_on_400() {
        for (error, next_session) in [
            (MotivationError::AllowanceExhausted, true),
            (MotivationError::Forbidden, true),
            (MotivationError::UnsupportedMode, false),
        ] {
            let mut run = Run::new();
            run.rival_stops(0.0);
            next(&mut run.requests).await.1.send(Err(error)).unwrap();
            // Taken in before the next moment
            nothing(&mut run.worker.remarks).await;
            run.rival_stops(100.0);
            nothing(&mut run.requests).await;

            run.next_session();
            run.rival_stops(100.0);
            match next_session {
                true => drop(next(&mut run.requests).await),
                false => nothing(&mut run.requests).await,
            }
        }
        // Passing trouble only costs the one
        let mut run = Run::new();
        run.rival_stops(0.0);
        let trouble = MotivationError::Other(anyhow::anyhow!("no network"));
        next(&mut run.requests).await.1.send(Err(trouble)).unwrap();
        nothing(&mut run.worker.remarks).await;
        run.rival_stops(100.0);
        next(&mut run.requests).await;
    }

    #[tokio::test]
    async fn a_remark_being_written_goes_with_its_session_and_the_setting() {
        let mut run = Run::new();
        run.rival_stops(0.0);
        let (_, answer) = next(&mut run.requests).await;
        run.next_session();
        nothing(&mut run.worker.remarks).await;
        assert!(answer.send(Ok("Moreau stops.".into())).is_err());

        run.rival_stops(100.0);
        let (_, answer) = next(&mut run.requests).await;
        run.tick.remarks = false;
        run.send();
        nothing(&mut run.worker.remarks).await;
        assert!(answer.send(Ok("Moreau stops.".into())).is_err());
        run.rival_stops(100.0);
        nothing(&mut run.requests).await;
    }

    #[tokio::test]
    async fn the_worker_ends_with_its_messages_and_takes_the_mood_along() {
        let run = Run::new();
        let mood = async {
            while run.tool.mood(1).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), mood)
            .await
            .unwrap();
        let WorkerHandle {
            messages, released, ..
        } = run.worker;
        drop(messages);
        let released = tokio::time::timeout(Duration::from_secs(10), released).await;
        assert!(matches!(released, Ok(Ok(()))));
        assert!(run.tool.mood(1).is_none());
    }

    #[tokio::test]
    async fn pilot_turn_active_cancels_in_flight_commentary_and_reports_dropped() {
        let mut run = Run::new();
        run.rival_stops(0.0);
        let (_, answer) = next(&mut run.requests).await;

        run.tick.quiet.turn_active = true;
        run.send();
        nothing(&mut run.worker.remarks).await;
        assert!(answer.send(Ok("Moreau stops.".into())).is_err());

        // Once the pilot turn finishes, the next moment is not blocked
        run.tick.quiet.turn_active = false;
        run.rival_stops(100.0);
        let (_, answer) = next(&mut run.requests).await;
        answer.send(Ok("Moreau pits again.".into())).unwrap();
        let remark = next(&mut run.worker.remarks).await;
        assert_eq!(remark.text, "Moreau pits again.");
    }

    #[tokio::test]
    async fn one_shot_moment_during_scheduled_turn_is_buffered_and_delivered_after() {
        let mut run = Run::new();
        // Scheduled turn in flight: turn_active is true, last_qa_finished_s stays None
        run.tick.quiet.turn_active = true;
        run.finishes();
        nothing(&mut run.requests).await;

        // Once the scheduled turn finishes, the buffered chequered-flag moment fires immediately
        run.tick.quiet.turn_active = false;
        run.tick.sample.session_time_s += 2.0;
        run.send();
        let (asked, answer) = next(&mut run.requests).await;
        assert!(
            asked.request.question.contains("finish"),
            "{}",
            asked.request.question
        );
        answer.send(Ok("That's the flag.".into())).unwrap();
        let remark = next(&mut run.worker.remarks).await;
        assert_eq!(remark.text, "That's the flag.");
        assert!(remark.allow_after_finish);
    }

    #[tokio::test]
    async fn byok_commentary_client_access_is_subscriber_and_writes_via_byok_answers() {
        use crate::{
            config::{ModelConfig, ModelProvider},
            engineer::answer::transcript::Role,
        };
        use serde_json::json;

        let chunk = json!({
            "model": "gpt-5-mini",
            "choices": [{"delta": {"content": "Good lap, keep it there."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 50, "completion_tokens": 8}
        });
        let ok_sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let (url, requests) = mock_headers(
            vec![
                (200, ok_sse),
                (401, json!({"error": {"message": "bad key"}}).to_string()),
            ],
            "Content-Type: text/event-stream\r\n",
        )
        .await;

        let mut model = ModelConfig::default();
        model.set_provider(ModelProvider::OpenAi);
        model.openai.base_url.set(Some(format!("{url}v1")));
        model.openai.model.set("gpt-5-mini".into());

        let client = ByokCommentaryClient::new(model, reqwest::Client::new());
        assert_eq!(client.access().await.unwrap(), CommentaryAccess::Subscriber);

        let make_remark = || RemarkRequest {
            game: None,
            style: EngineerStyle::Spicy,
            has_pit: true,
            prompts: build_prompts(Some("lmu"), true, false, EngineerStyle::Spicy),
            tools: build_tools(true, false),
            request: AnswerRequest {
                turn_id: "turn-m".into(),
                mode: AnswerMode::Motivation,
                reply_language: ReplyLanguage {
                    code: "en".into(),
                    name: "English".into(),
                    explicit: true,
                },
                situation: SituationHeader::unknown(),
                transcript: vec![
                    TranscriptEntry {
                        role: Role::User,
                        text: "Gap ahead?".into(),
                    },
                    TranscriptEntry {
                        role: Role::Assistant,
                        text: "Two seconds.".into(),
                    },
                ],
                question: "Moment: personal best".into(),
                snapshot: "QUICK".into(),
            },
        };

        let text = client.write(make_remark()).await.unwrap();
        assert_eq!(text, "Good lap, keep it there.");

        let err = client.write(make_remark()).await.unwrap_err();
        assert!(matches!(err, MotivationError::Forbidden), "{err:?}");

        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let msgs = recorded[0].1["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        let system = msgs[0]["content"].as_str().unwrap();
        assert!(!system.to_lowercase().contains("escalate"), "{system}");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "Gap ahead?");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "Two seconds.");
        assert!(recorded[0].1.get("tools").is_none());

        // When no Claude credentials are configured, write returns Forbidden cleanly
        let mut claude_model = ModelConfig::default();
        claude_model.set_provider(ModelProvider::Claude);
        if !claude::has_credentials(&claude_model.claude) {
            let claude_client = ByokCommentaryClient::new(claude_model, reqwest::Client::new());
            let err = claude_client.write(make_remark()).await.unwrap_err();
            assert!(matches!(err, MotivationError::Forbidden), "{err:?}");
        }
    }

    #[tokio::test]
    async fn stalled_commentary_request_times_out_and_does_not_block_next_moment() {
        let dir = tempfile::tempdir().unwrap();
        let tool = tool(&dir, "lmu");
        let (website, mut requests) = Website::new(CommentaryAccess::Subscriber);
        let mut worker = spawn_commentary_worker_with_timeout(
            tool,
            website,
            Arc::default(),
            Duration::from_millis(50),
        );
        let mut tick = CommentaryTick {
            sample: sample("race"),
            quiet: QuietState::default(),
            remarks: true,
            pilot_asked: false,
            style: EngineerStyle::Spicy,
            corner_names: true,
            has_pit: true,
            lang: arrstr!("en"),
            transcript: Vec::new(),
        };
        let _ = worker.messages.send(Message::Tick(Box::new(tick.clone())));

        let stop = |tick: &mut CommentaryTick, after_s: f64| {
            tick.sample.session_time_s += after_s;
            tick.sample.lap += 1;
            let rival = tick.sample.rival_behind.as_mut().unwrap();
            rival.in_pit_lane = false;
            let _ = worker.messages.send(Message::Tick(Box::new(tick.clone())));
            tick.sample.session_time_s += 1.0;
            let rival = tick.sample.rival_behind.as_mut().unwrap();
            (rival.in_pit_lane, rival.pit_stops) = (true, rival.pit_stops + 1);
            let _ = worker.messages.send(Message::Tick(Box::new(tick.clone())));
            tick.sample.session_time_s += 2.0;
            let _ = worker.messages.send(Message::Tick(Box::new(tick.clone())));
        };

        // First request hangs: worker drops it after the timeout
        stop(&mut tick, 0.0);
        let (_asked, stalled) = next(&mut requests).await;
        nothing(&mut worker.remarks).await;
        assert!(stalled.send(Ok("Too late.".into())).is_err());

        // Subsequent moment succeeds normally
        stop(&mut tick, 100.0);
        let (_asked, answer) = next(&mut requests).await;
        answer.send(Ok("Moreau boxed.".into())).unwrap();
        let remark = next(&mut worker.remarks).await;
        assert_eq!(remark.text, "Moreau boxed.");
    }
}
