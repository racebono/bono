//! The commentary in the app: whether it runs, its worker for the recording being followed, and
//! what the worker is told of the session at each progress snapshot.

use super::{
    CommentaryOutcome, QueuedCommentary,
    pulse::QuietState,
    worker::{
        BonoCloudCommentaryClient, CommentaryClient, CommentaryTick, Message, WorkerHandle,
        spawn_commentary_worker,
    },
};
use crate::{
    account::{Account, Status},
    config::{ArrayStr, EngineerStyle},
    engineer::{
        answer::transcript::TranscriptEntry,
        tool::{Engineer as EngineerTool, Progress},
    },
    provider::bono_cloud::Lease,
};
use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::{runtime::Handle, sync::oneshot};

/// The commentary for the recording being followed. It runs for a signed-in account with Bono
/// Cloud picked: for the remarks, with the setting on, and for the mood, with the Spicy style.
/// Everything it does on the UI thread returns at once.
pub struct CommentarySession {
    client: reqwest::Client,
    running: Option<Running>,
    /// Whether the website told this account (its user id) it doesn't know these requests
    unsupported: Option<(String, Arc<AtomicBool>)>,
    /// Stands in for the website, in tests
    #[cfg(test)]
    pub website: Option<Arc<dyn CommentaryClient>>,
}

struct Running {
    /// The account's user id, and the recording
    key: (String, PathBuf),
    worker: WorkerHandle,
    /// The progress snapshot it was last told about
    ticked: Option<u64>,
}

/// The engineer's side of the session, as the commentary needs it at each frame
pub struct CommentaryInput<'a> {
    /// The setting (`proactive_commentary`)
    pub enabled: bool,
    /// Bono Cloud is the model picked
    pub is_bono_cloud: bool,
    /// The setting (`engineer_style`)
    pub style: EngineerStyle,
    pub corner_names: bool,
    /// The engineer can change the game's pit menu
    pub has_pit: bool,
    pub account: Option<&'a Account>,
    /// The followed recording's tool, and its newest progress snapshot
    pub tool: Option<&'a EngineerTool>,
    pub progress: Option<&'a Progress>,
    /// The signed-in account's lease, which the conversation and the race analyst share
    pub lease: Option<&'a Lease>,
    /// The language the pilot speaks
    pub lang: ArrayStr<2>,
    /// The pilot asked something in this session
    pub pilot_asked: bool,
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
        let account = input.account.filter(|_| input.is_bono_cloud);
        let user = account.and_then(|account| match account.status() {
            Status::SignedIn(user) => Some((account, user.id)),
            Status::SignedOut => None,
        });
        let spicy = input.style == EngineerStyle::Spicy;
        if let Some(tool) = input.tool
            && (!spicy || user.is_none())
        {
            tool.set_mood(None);
        }

        let wanted = (user.filter(|_| input.enabled || spicy))
            .zip(input.tool.filter(|tool| tool.sim().is_some()))
            .zip(input.lease)
            .map(|(((account, user), tool), lease)| {
                ((user, tool.path().to_owned()), account, tool, lease)
            });
        if (self.running.as_ref())
            .is_some_and(|running| wanted.as_ref().is_none_or(|(key, ..)| running.key != *key))
        {
            self.running = None;
        }
        if self.running.is_none()
            && let Some((key, account, tool, lease)) = wanted
        {
            self.running = Some(self.start(key, account, tool, lease));
        }
        let Some(running) = &mut self.running else {
            return Vec::new();
        };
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
        key: (String, PathBuf),
        account: &Account,
        tool: &EngineerTool,
        lease: &Lease,
    ) -> Running {
        if (self.unsupported.as_ref()).is_none_or(|(user, _)| *user != key.0) {
            self.unsupported = Some((key.0.clone(), Arc::default()));
        }
        let unsupported = (self.unsupported.as_ref()).map(|(_, flag)| flag.clone());
        let client: Arc<dyn CommentaryClient> = Arc::new(BonoCloudCommentaryClient {
            account: account.clone(),
            client: self.client.clone(),
            lease: lease.clone(),
        });
        #[cfg(test)]
        let client = self.website.clone().unwrap_or(client);
        Running {
            key,
            worker: spawn_commentary_worker(tool.clone(), client, unsupported.unwrap_or_default()),
            ticked: None,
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
        account: Account,
        lease: Lease,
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
            Self {
                session,
                website,
                requests,
                lease: Lease::new(account.clone(), client),
                account,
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
            let input = CommentaryInput {
                enabled: self.enabled,
                is_bono_cloud: self.is_bono_cloud,
                style: self.style,
                corner_names: false,
                has_pit: false,
                account: Some(&self.account),
                tool: Some(&self.tool),
                progress: Some(&self.progress),
                lease: Some(&self.lease),
                lang: arrstr!("en"),
                pilot_asked: self.pilot_asked,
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
        // Another model is picked
        run.is_bono_cloud = false;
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
}
