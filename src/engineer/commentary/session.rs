//! The commentary in the app: whether it runs, its worker for the recording being followed, and
//! what the worker is told of the session at each progress snapshot.

use super::{
    CommentaryOutcome, QueuedCommentary,
    pulse::QuietState,
    worker::{
        BonoCloudCommentaryClient, ByokCommentaryClient, CommentaryClient, CommentaryTick, Message,
        WorkerHandle, spawn_commentary_worker,
    },
};
use crate::{
    account::{Account, Status},
    config::{ArrayStr, EngineerStyle, ModelConfig},
    engineer::{
        answer::transcript::TranscriptEntry,
        tool::{Engineer as EngineerTool, Progress},
    },
    provider::bono_cloud::Lease,
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{runtime::Handle, sync::oneshot};

/// The commentary for the recording being followed. It runs on Bono Cloud (for a signed-in
/// account with a lease) and on BYOK providers: for the remarks, with the setting on, and for the
/// mood, with the Spicy style. Everything it does on the UI thread returns at once.
pub struct CommentarySession {
    client: reqwest::Client,
    running: Option<Running>,
    /// Whether the website told this Bono Cloud account (its user id) it doesn't know these
    /// requests
    unsupported: Option<(String, Arc<AtomicBool>)>,
    /// Stands in for the commentary backend, in tests
    #[cfg(test)]
    pub website: Option<Arc<dyn CommentaryClient>>,
}

/// Which provider backend commentary runs against.
pub enum CommentaryBackend<'a> {
    BonoCloud {
        account: Option<&'a Account>,
        lease: Option<&'a Lease>,
    },
    Byok(&'a ModelConfig),
}

#[derive(PartialEq)]
enum BackendKey {
    BonoCloud(String),
    Byok(ModelConfig),
}

enum StartTarget<'a> {
    BonoCloud(&'a Account, &'a Lease),
    Byok(&'a ModelConfig),
}

struct Running {
    /// The backend identity and the recording
    key: (BackendKey, PathBuf),
    worker: WorkerHandle,
    /// The progress snapshot it was last told about
    ticked: Option<u64>,
    /// Whether a pilot turn was active on the previous frame
    turn_active: bool,
}

/// The engineer's side of the session, as the commentary needs it at each frame
pub struct CommentaryInput<'a> {
    /// The setting (`proactive_commentary`)
    pub enabled: bool,
    /// Which provider backend to send remarks to
    pub backend: CommentaryBackend<'a>,
    /// The setting (`engineer_style`)
    pub style: EngineerStyle,
    pub corner_names: bool,
    /// The engineer can change the game's pit menu
    pub has_pit: bool,
    /// The followed recording's tool, and its newest progress snapshot
    pub tool: Option<&'a EngineerTool>,
    pub progress: Option<&'a Progress>,
    /// The language the pilot speaks
    pub lang: ArrayStr<2>,
    /// The pilot asked something in this session
    pub pilot_asked: bool,
    /// A pilot or scheduled answer turn is currently in flight
    pub turn_active: bool,
    pub quiet: QuietState,
}

impl CommentarySession {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            running: None,
            unsupported: None,
            #[cfg(test)]
            website: None,
        }
    }

    /// Called every frame: starts and stops the worker, and tells it about the session once per
    /// progress snapshot, with the radio's `transcript`. The remarks ready to be said since the
    /// last frame.
    pub fn update(
        &mut self,
        rt: &Handle,
        input: CommentaryInput<'_>,
        transcript: impl FnOnce() -> Vec<TranscriptEntry>,
    ) -> Vec<QueuedCommentary> {
        // For the worker it starts
        let _entered = rt.enter();
        let spicy = input.style == EngineerStyle::Spicy;
        let ready = match input.backend {
            CommentaryBackend::BonoCloud { account, lease } => {
                let user = account.and_then(|account| match account.status() {
                    Status::SignedIn(user) => Some((account, user.id)),
                    Status::SignedOut => None,
                });
                user.zip(lease).map(|((account, user), lease)| {
                    (BackendKey::BonoCloud(user), StartTarget::BonoCloud(account, lease))
                })
            }
            CommentaryBackend::Byok(model) => Some((
                BackendKey::Byok(model.clone()),
                StartTarget::Byok(model),
            )),
        };
        if let Some(tool) = input.tool
            && (!spicy || ready.is_none())
        {
            tool.set_mood(None);
        }

        let wanted = (ready.filter(|_| input.enabled || spicy))
            .zip(input.tool.filter(|tool| tool.sim().is_some()))
            .map(|((backend_key, target), tool)| {
                ((backend_key, tool.path().to_owned()), target, tool)
            });
        if let Some(running) = &self.running
            && wanted.as_ref().is_none_or(|(key, ..)| running.key != *key)
        {
            if spicy && wanted.as_ref().is_some_and(|(key, ..)| key.1 == running.key.1) {
                running
                    .worker
                    .clear_mood_on_exit
                    .store(false, Ordering::Release);
            }
            self.running = None;
        }
        if self.running.is_none()
            && let Some((key, target, tool)) = wanted
        {
            self.running = Some(self.start(key, target, tool));
        }
        let Some(running) = &mut self.running else {
            return Vec::new();
        };
        if input.turn_active && !running.turn_active {
            let _ = running.worker.messages.send(Message::CancelWriting);
        }
        running.turn_active = input.turn_active;
        if let Some(progress) = input.progress.filter(|p| running.ticked != Some(p.seq)) {
            running.ticked = Some(progress.seq);
            if let Some(mut sample) = progress.pulse.clone() {
                sample.sim = input.tool.and_then(|tool| tool.sim()).map(str::to_owned);
                let _ = running
                    .worker
                    .messages
                    .send(Message::Tick(Box::new(CommentaryTick {
                        sample,
                        quiet: input.quiet,
                        remarks: input.enabled,
                        pilot_asked: input.pilot_asked,
                        turn_active: input.turn_active,
                        style: input.style,
                        corner_names: input.corner_names,
                        has_pit: input.has_pit,
                        lang: input.lang,
                        transcript: transcript(),
                    })));
            }
        }
        std::iter::from_fn(|| running.worker.remarks.try_recv().ok()).collect()
    }

    fn start(
        &mut self,
        key: (BackendKey, PathBuf),
        target: StartTarget<'_>,
        tool: &EngineerTool,
    ) -> Running {
        let (client, unsupported): (Arc<dyn CommentaryClient>, Arc<AtomicBool>) = match target {
            StartTarget::BonoCloud(account, lease) => {
                let user_id = match &key.0 {
                    BackendKey::BonoCloud(id) => id,
                    BackendKey::Byok(_) => unreachable!(),
                };
                if (self.unsupported.as_ref()).is_none_or(|(user, _)| user != user_id) {
                    self.unsupported = Some((user_id.clone(), Arc::default()));
                }
                let flag = (self.unsupported.as_ref())
                    .map(|(_, flag)| flag.clone())
                    .unwrap_or_default();
                let client = Arc::new(BonoCloudCommentaryClient {
                    account: account.clone(),
                    client: self.client.clone(),
                    lease: lease.clone(),
                });
                (client, flag)
            }
            StartTarget::Byok(model) => (
                Arc::new(ByokCommentaryClient::new(model.clone(), self.client.clone())),
                Arc::default(),
            ),
        };
        #[cfg(test)]
        let client = self.website.clone().unwrap_or(client);
        Running {
            key,
            worker: spawn_commentary_worker(tool.clone(), client, unsupported),
            ticked: None,
            turn_active: false,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// What became of the remark `id`
    pub fn report_outcome(&self, id: u64, outcome: CommentaryOutcome) {
        self.tell(Message::Outcome(id, outcome));
    }

    /// The spotter just said `text`, about a car alongside if `traffic`
    pub fn spotter_called(&self, text: String, traffic: bool) {
        self.tell(Message::Spotter { text, traffic });
    }

    fn tell(&self, message: Message) {
        if let Some(running) = &self.running {
            let _ = running.worker.messages.send(message);
        }
    }

    /// Ends the worker, and the remark it's having written
    pub fn stop(&mut self) {
        self.running = None;
    }

    /// The app is quitting: the worker ends. Returns what's told once it let go of the recording
    /// (whose last reference joins its data thread).
    pub fn quit(&mut self) -> Option<oneshot::Receiver<()>> {
        Some(self.running.take()?.worker.released)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        arrstr,
        config::ModelProvider,
        engineer::commentary::{
            pulse::PulseSample,
            worker::tests::{Asked, Website, next, nothing, sample, tool},
        },
        provider::bono_cloud::CommentaryAccess,
    };
    use std::time::Duration;

    struct Run {
        session: CommentarySession,
        website: Arc<Website>,
        requests: Asked,
        account: Option<Account>,
        lease: Option<Lease>,
        model: ModelConfig,
        tool: EngineerTool,
        progress: Progress,
        enabled: bool,
        is_bono_cloud: bool,
        style: EngineerStyle,
        pilot_asked: bool,
        _dir: tempfile::TempDir,
    }

    impl Run {
        fn new(access: CommentaryAccess, sim: &'static str, session_type: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let base = reqwest::Url::parse("http://127.0.0.1:9/").unwrap();
            let account = crate::account::tests::signed_in(base, "access-token");
            let client = reqwest::Client::new();
            let (website, requests) = Website::new(access);
            let mut session = CommentarySession::new(client.clone());
            session.website = Some(website.clone());
            let mut model = ModelConfig::default();
            model.set_provider(ModelProvider::OpenAi);
            Self {
                session,
                website,
                requests,
                lease: Some(Lease::new(account.clone(), client)),
                account: Some(account),
                model,
                tool: tool(&dir, sim),
                progress: Progress {
                    seq: 1,
                    epoch: Some(1),
                    pulse: Some(sample(session_type)),
                    ..Progress::default()
                },
                enabled: true,
                is_bono_cloud: true,
                style: EngineerStyle::Spicy,
                pilot_asked: false,
                _dir: dir,
            }
        }

        fn frame(&mut self) -> Vec<QueuedCommentary> {
            let backend = match self.is_bono_cloud {
                true => CommentaryBackend::BonoCloud {
                    account: self.account.as_ref(),
                    lease: self.lease.as_ref(),
                },
                false => CommentaryBackend::Byok(&self.model),
            };
            let input = CommentaryInput {
                enabled: self.enabled,
                backend,
                style: self.style,
                corner_names: false,
                has_pit: false,
                tool: Some(&self.tool),
                progress: Some(&self.progress),
                lang: arrstr!("en"),
                pilot_asked: self.pilot_asked,
                turn_active: false,
                quiet: QuietState::default(),
            };
            self.session.update(&Handle::current(), input, Vec::new)
        }

        fn then(&mut self, seconds: f64, change: impl FnOnce(&mut PulseSample)) {
            self.progress.seq += 1;
            let sample = self.progress.pulse.as_mut().unwrap();
            sample.session_time_s += seconds;
            change(sample);
            self.frame();
        }

        /// A clean lap half a second quicker than the best: worth a remark in any session
        fn best_lap(&mut self) {
            self.then(100.0, |s| {
                let best = s.best_lap_s.unwrap_or(100.0) - 0.5;
                s.last_lap = Some(super::super::pulse::LapPulse {
                    lap: s.lap,
                    time_s: Some(best),
                    invalid: Some(false),
                    green: true,
                });
                s.best_lap_s = Some(best);
                s.lap += 1;
                s.laps_completed += 1;
            });
            self.then(2.0, |_| {});
        }

        /// The mood quick tells, once the worker has caught up
        async fn mood(&mut self, there: bool) {
            let follow = async {
                while self.tool.mood(1).is_some() != there {
                    self.frame();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), follow)
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn subscriber_active_or_grace_starts_and_sets_lease_across_all_sims_while_trial_waits_for_first_qa()
     {
        for sim in ["lmu", "iracing", "rrre"] {
            for session_type in ["practice", "qualifying", "race"] {
                let mut run = Run::new(CommentaryAccess::Subscriber, sim, session_type);
                run.frame();
                run.best_lap();
                run.best_lap();
                let (asked, _) = next(&mut run.requests).await;
                assert!(asked.request.question.starts_with("Moment: "));
                assert_eq!(*run.website.access_asked.lock().unwrap(), 1);
            }
        }

        let mut run = Run::new(CommentaryAccess::Trial, "lmu", "practice");
        run.frame();
        run.best_lap();
        run.best_lap();
        nothing(&mut run.requests).await;
        run.pilot_asked = true;
        for _ in 0..3 {
            run.best_lap();
        }
        next(&mut run.requests).await;
        // Asked of the website once for the session
        assert_eq!(*run.website.access_asked.lock().unwrap(), 1);

        let mut run = Run::new(CommentaryAccess::None, "lmu", "practice");
        (run.pilot_asked, _) = (true, run.frame());
        run.best_lap();
        run.best_lap();
        nothing(&mut run.requests).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn updates_tool_mood_when_spicy_and_clears_tool_mood_when_neutral() {
        let mut run = Run::new(CommentaryAccess::Subscriber, "lmu", "practice");
        run.mood(true).await;
        run.style = EngineerStyle::Neutral;
        run.mood(false).await;
        // Its remarks go on, without one
        assert!(run.session.running.is_some());
        run.then(1.0, |_| {});
        nothing(&mut run.requests).await;
        assert!(run.tool.mood(1).is_none());

        run.style = EngineerStyle::Spicy;
        run.then(1.0, |_| {});
        run.mood(true).await;
        // Switching to a BYOK provider keeps Spicy mood active
        run.is_bono_cloud = false;
        run.then(1.0, |_| {});
        run.mood(true).await;
        assert!(run.session.running.is_some());
        // Signing out on Bono Cloud clears mood and stops the worker
        run.is_bono_cloud = true;
        run.account = None;
        run.lease = None;
        run.mood(false).await;
        assert!(run.session.running.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mood_updates_for_spicy_qa_even_when_proactive_commentary_is_off_with_no_lease_or_http()
    {
        let mut run = Run::new(CommentaryAccess::Subscriber, "lmu", "practice");
        run.enabled = false;
        run.mood(true).await;
        for _ in 0..3 {
            run.best_lap();
        }
        nothing(&mut run.requests).await;
        assert_eq!(*run.website.access_asked.lock().unwrap(), 0);
        assert!(run.tool.mood(1).unwrap().score > 0.0);

        // Nor is there anything to follow without the style
        run.style = EngineerStyle::Neutral;
        run.mood(false).await;
        assert!(run.session.running.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn byok_runs_mood_and_commentary_without_account_and_restarts_on_model_change() {
        let dir = tempfile::tempdir().unwrap();
        let client = reqwest::Client::new();
        let (website, mut requests) = Website::new(CommentaryAccess::Subscriber);
        let mut session = CommentarySession::new(client);
        session.website = Some(website.clone());
        let tool = tool(&dir, "lmu");
        let mut progress = Progress {
            seq: 1,
            epoch: Some(1),
            pulse: Some(sample("practice")),
            ..Progress::default()
        };
        let mut model = ModelConfig::default();
        model.set_provider(ModelProvider::OpenAi);
        model.openai.model.set("gpt-4o-mini".into());

        let frame = |session: &mut CommentarySession,
                     model: &ModelConfig,
                     progress: &Progress,
                     enabled: bool| {
            session.update(
                &Handle::current(),
                CommentaryInput {
                    enabled,
                    backend: CommentaryBackend::Byok(model),
                    style: EngineerStyle::Spicy,
                    corner_names: false,
                    has_pit: false,
                    tool: Some(&tool),
                    progress: Some(progress),
                    lang: arrstr!("en"),
                    pilot_asked: false,
                    turn_active: false,
                    quiet: QuietState::default(),
                },
                Vec::new,
            )
        };

        // Spicy sets mood on BYOK with no Account and no Lease, even when remarks are off
        frame(&mut session, &model, &progress, false);
        tokio::time::timeout(Duration::from_secs(10), async {
            while tool.mood(1).is_none() {
                frame(&mut session, &model, &progress, false);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*website.access_asked.lock().unwrap(), 0);

        // Enabling commentary dispatches Moment: without pilot_asked
        let best_lap = |session: &mut CommentarySession,
                        model: &ModelConfig,
                        progress: &mut Progress| {
            progress.seq += 1;
            let s = progress.pulse.as_mut().unwrap();
            s.session_time_s += 100.0;
            let best = s.best_lap_s.unwrap_or(100.0) - 0.5;
            s.last_lap = Some(super::super::pulse::LapPulse {
                lap: s.lap,
                time_s: Some(best),
                invalid: Some(false),
                green: true,
            });
            s.best_lap_s = Some(best);
            s.lap += 1;
            s.laps_completed += 1;
            frame(session, model, progress, true);
            progress.seq += 1;
            progress.pulse.as_mut().unwrap().session_time_s += 2.0;
            frame(session, model, progress, true);
        };
        best_lap(&mut session, &model, &mut progress);
        best_lap(&mut session, &model, &mut progress);
        let (asked, answer) = next(&mut requests).await;
        assert!(asked.request.question.starts_with("Moment: "));
        answer.send(Ok("Good lap.".into())).unwrap();
        assert_eq!(*website.access_asked.lock().unwrap(), 1);

        // Changing the BYOK model restarts the worker
        model.openai.model.set("gpt-5-mini".into());
        frame(&mut session, &model, &progress, true);
        best_lap(&mut session, &model, &mut progress);
        best_lap(&mut session, &model, &mut progress);
        let (asked, _) = next(&mut requests).await;
        assert!(asked.request.question.starts_with("Moment: "));
        assert_eq!(*website.access_asked.lock().unwrap(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rising_edge_turn_active_cancels_in_flight_commentary_without_new_progress() {
        let mut run = Run::new(CommentaryAccess::Subscriber, "lmu", "practice");
        run.frame();
        run.best_lap();
        run.best_lap();
        let (_, answer) = next(&mut run.requests).await;

        // Flip turn_active on the exact same progress.seq (no new progress snapshot)
        let input = CommentaryInput {
            enabled: run.enabled,
            backend: CommentaryBackend::BonoCloud {
                account: run.account.as_ref(),
                lease: run.lease.as_ref(),
            },
            style: run.style,
            corner_names: false,
            has_pit: false,
            tool: Some(&run.tool),
            progress: Some(&run.progress),
            lang: arrstr!("en"),
            pilot_asked: run.pilot_asked,
            turn_active: true,
            quiet: QuietState::default(),
        };
        run.session.update(&Handle::current(), input, Vec::new);

        tokio::time::timeout(Duration::from_secs(5), async {
            while !answer.is_closed() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(answer.send(Ok("Good lap.".into())).is_err());
    }
}
