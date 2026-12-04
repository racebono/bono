//! The analyst in the app (`ENGINEER_V2_ANALYST.md`, "Activation & lease ownership"): whether it
//! runs for the race being driven, its worker, and the race it's told about tick by tick.
//!
//! It runs in LMU races only, for a signed-in account whose Bono Cloud plan has the analyst, with
//! the setting on: until all of that holds, no worker starts and no lease is opened. What it asks
//! of the website and the recording is asked on the runtime; the UI thread only starts tasks and
//! copies what's already in memory (the progress snapshot, the live weather).

use super::{
    brief::{BriefStore, ProactiveCallCandidate},
    client::{
        AnalystClient, AnalystError, AnalystTurnRequest, AnalystTurnResponse,
        BonoCloudAnalystClient,
    },
    digest::{DigestInput, SpotterNote},
    gate::GateInput,
    plan::CustomPlan,
    worker::{
        AnalystTick, AnalystWorkerHandle, BriefMirror, DerivedSqlExecutor, DigestSource,
        StrategyScorer, WorkerDeps, spawn_analyst_worker,
    },
};
use crate::{
    account::{Account, Status},
    config::ArrayStr,
    engineer::{
        game_session, pit,
        tool::{BriefRow, Engineer as EngineerTool, Progress},
        weather::live::WeatherNow,
    },
    provider::bono_cloud::{self, Lease},
    sim::pit::PitService,
    task::Task,
};
use futures::future::BoxFuture;
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

/// How long after the entitlement couldn't be read it's asked again
const ACCESS_RETRY: Duration = Duration::from_secs(60);

/// What the digest says of the strategy engine, until it's attached
const NO_STRATEGY: &str = "not available: the strategy engine isn't attached yet (the fuel and \
     energy outlook is in CAR)";

/// The race analyst for the race being driven. Everything it does on the UI thread returns at
/// once.
pub struct RaceAnalyst {
    client: reqwest::Client,
    /// Whether the account may use the analyst, as last asked
    access: Option<Access>,
    /// The worker for the race session being driven
    running: Option<Running>,
}

/// Whether one account may use the analyst, asked of the website (`/v1/entitlement`)
struct Access {
    /// The account's user id, and the LMU race session (epoch) it was asked for, if it was asked
    /// for one: each race asks again
    key: (String, Option<i64>),
    asked: Instant,
    check: Option<Task<anyhow::Result<bool>>>,
    /// The answer: none while it's asked, or once asking failed
    entitled: Option<bool>,
    /// The account's latest answer, kept while it's asked again (for the settings' toggle)
    last: Option<bool>,
}

/// The worker for one race session
struct Running {
    /// The account's user id and the race session (epoch) it runs for
    key: (String, i64),
    handle: AnalystWorkerHandle,
    deps: Arc<ToolDeps>,
    client: Arc<LeasedClient>,
    /// The lease its turns draw on: the conversation's, or its own until there's one
    lease: Lease,
    /// Whether `lease` is its own, ended with it (the conversation ends its own)
    own: bool,
    calls: mpsc::UnboundedReceiver<ProactiveCallCandidate>,
    /// Told once the worker let go of the recording's tool
    released: oneshot::Receiver<()>,
    /// The progress snapshot it was last told about
    ticked: Option<u64>,
}

/// The engineer's side of the race, as the analyst needs it at each frame
pub struct Race<'a> {
    /// The setting (`race_analyst`)
    pub enabled: bool,
    pub account: Option<&'a Account>,
    /// The followed recording's tool, and its newest progress snapshot
    pub tool: Option<&'a EngineerTool>,
    pub progress: Option<&'a Progress>,
    /// The game's pit menu, in games the engineer can read it in
    pub pit: Option<Arc<dyn PitService>>,
    /// The conversation's lease, while the conversation is the signed-in account's, on Bono Cloud
    pub lease: Option<&'a Lease>,
    /// The language the pilot speaks
    pub lang: ArrayStr<2>,
}

impl RaceAnalyst {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            access: None,
            running: None,
        }
    }

    /// Called every frame: asks whether the account may use the analyst, starts and stops the
    /// worker, and tells it about the race once per progress snapshot.
    pub fn update(&mut self, rt: &Handle, race: Race) {
        let user = race.account.and_then(|account| match account.status() {
            Status::SignedIn(user) => Some(user.id),
            Status::SignedOut => None,
        });
        // The LMU race being driven, and its session
        let session = race
            .tool
            .filter(|tool| tool.sim() == Some("lmu"))
            .zip(race.progress)
            .filter(|(_, progress)| progress.session_type.as_deref() == Some("race"))
            .and_then(|(tool, progress)| Some((tool, progress.epoch?)));
        self.follow_access(rt, race.account, user.as_deref(), {
            session.filter(|_| race.enabled).map(|(_, epoch)| epoch)
        });

        let wanted = (self.wanted(race.enabled, user.as_deref(), session.map(|(_, e)| e)))
            .zip(session.map(|(tool, _)| tool));
        if let Some(running) = &self.running
            && wanted.as_ref().is_none_or(|(key, tool)| {
                running.key != *key || running.deps.tool().path() != tool.path()
            })
        {
            self.stop();
        }
        if self.running.is_none()
            && let Some((key, tool)) = wanted
            && let Some(account) = race.account
        {
            let _entered = rt.enter();
            self.running = Some(Running::start(
                key,
                tool,
                race.pit,
                account,
                &self.client,
                race.lease,
                race.lang,
            ));
        }
        let Some(running) = &mut self.running else {
            return;
        };
        if let Some(account) = race.account {
            running.follow_lease(race.lease, account, &self.client);
        }
        *lock(&running.deps.lang) = race.lang;
        if let Some(progress) = race.progress.filter(|p| running.ticked != Some(p.seq)) {
            let weather = running.deps.tool().weather();
            if let Some(tick) = next_tick(&mut running.ticked, progress, weather.as_ref()) {
                running.handle.push_state(tick);
            }
        }
        while let Ok(call) = running.calls.try_recv() {
            // TODO(Engineer v2: proactive calls and speech scheduler): hand the call to the speech
            // scheduler once it takes them
            log::debug!(
                "The race analyst's proactive call isn't said yet: {:?}",
                call.text
            );
        }
    }

    /// Asks the website whether `user` may use the analyst: once for the account, and again for
    /// each `race` session (epoch) it may run in, or a while after asking failed.
    fn follow_access(
        &mut self,
        rt: &Handle,
        account: Option<&Account>,
        user: Option<&str>,
        race: Option<i64>,
    ) {
        let (Some(account), Some(user)) = (account, user) else {
            self.access = None;
            return;
        };
        let key = (user.to_owned(), race);
        let ask = self.access.as_ref().is_none_or(|access| {
            access.key != key
                || (access.check.is_none()
                    && access.entitled.is_none()
                    && access.asked.elapsed() >= ACCESS_RETRY)
        });
        if ask {
            let last = (self.access.take())
                .filter(|access| access.key.0 == user)
                .and_then(|access| access.last);
            let (account, client) = (account.clone(), self.client.clone());
            let _entered = rt.enter();
            self.access = Some(Access {
                key,
                asked: Instant::now(),
                check: Some(Task::spawn(async move {
                    let entitlement = bono_cloud::entitlement(Some(&account), &client).await?;
                    Ok(entitlement.analyst.is_some_and(|analyst| analyst.enabled))
                })),
                entitled: None,
                last,
            });
        }
        let Some(access) = &mut self.access else {
            return;
        };
        if let Some(check) = &mut access.check
            && let Some(result) = check.update(rt)
        {
            access.check = None;
            match result {
                Ok(entitled) => {
                    access.entitled = Some(entitled);
                    access.last = Some(entitled);
                }
                Err(e) => log::warn!("Couldn't tell whether the race analyst may run: {e:#}"),
            }
        }
    }

    /// The account and race session the worker should run for, if any: the setting is on, and
    /// the website said the account may use the analyst, asked for this race
    fn wanted(
        &self,
        enabled: bool,
        user: Option<&str>,
        race: Option<i64>,
    ) -> Option<(String, i64)> {
        let (user, race) = (user?, race?);
        let access = self.access.as_ref()?;
        (enabled && access.key == (user.to_owned(), Some(race)) && access.entitled == Some(true))
            .then(|| (user.to_owned(), race))
    }

    /// Ends the worker, and its own lease
    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.handle.shutdown();
            if running.own {
                running.lease.end();
            }
        }
    }

    /// Whether the signed-in account may use the analyst, as last asked
    pub fn entitled(&self) -> bool {
        self.access
            .as_ref()
            .is_some_and(|access| access.last == Some(true))
    }

    /// The worker's brief, while it runs
    pub fn brief_store(&self) -> Option<BriefStore> {
        (self.running.as_ref()).map(|running| running.handle.brief_store())
    }

    /// The spotter just said `text`
    pub fn spotter_called(&self, text: String) {
        if let Some(running) = &self.running {
            running
                .handle
                .push_spotter_call(SpotterNote { ago_s: 0.0, text });
        }
    }

    /// The app is quitting: the worker ends. Returns its own lease, to be ended, and what's told
    /// once the worker let go of the recording (whose last reference joins its data thread).
    pub fn quit(&mut self) -> (Option<Lease>, Option<oneshot::Receiver<()>>) {
        let Some(running) = self.running.take() else {
            return (None, None);
        };
        running.handle.shutdown();
        (running.own.then_some(running.lease), Some(running.released))
    }
}

impl Running {
    fn start(
        key: (String, i64),
        tool: &EngineerTool,
        pit: Option<Arc<dyn PitService>>,
        account: &Account,
        client: &reqwest::Client,
        shared: Option<&Lease>,
        lang: ArrayStr<2>,
    ) -> Self {
        log::info!("The race analyst starts for this race");
        let (lease, own) = match shared {
            Some(lease) => (lease.clone(), false),
            None => (Lease::new(account.clone(), client.clone()), true),
        };
        let client = Arc::new(LeasedClient(Mutex::new(Arc::new(
            BonoCloudAnalystClient::new(lease.clone()),
        ))));
        let (released_tx, released) = oneshot::channel();
        let deps = Arc::new(ToolDeps {
            tool: Some(tool.clone()),
            pit,
            lang: Mutex::new(lang),
            released: Some(released_tx),
        });
        let (call_tx, calls) = mpsc::unbounded_channel();
        let handle = spawn_analyst_worker(
            WorkerDeps {
                client: client.clone(),
                digest: deps.clone(),
                scorer: Arc::new(UnavailableStrategyScorer),
                sql: deps.clone(),
                mirror: deps.clone(),
            },
            call_tx,
        );
        lease_game(tool, &lease);
        Self {
            key,
            handle,
            deps,
            client,
            lease,
            own,
            calls,
            released,
            ticked: None,
        }
    }

    /// Moves the turns onto the conversation's lease once there's one (or a new one: the
    /// conversation was started over), and onto a lease of its own while there's none
    fn follow_lease(
        &mut self,
        shared: Option<&Lease>,
        account: &Account,
        client: &reqwest::Client,
    ) {
        match shared {
            Some(shared) if !self.lease.same(shared) => {
                if self.own {
                    self.lease.end();
                }
                self.lease = shared.clone();
                self.own = false;
            }
            None if !self.own => {
                self.lease = Lease::new(account.clone(), client.clone());
                self.own = true;
            }
            _ => return,
        }
        *lock(&self.client.0) = Arc::new(BonoCloudAnalystClient::new(self.lease.clone()));
        lease_game(self.deps.tool(), &self.lease);
    }
}

/// Has `lease` draw on the game session `tool`'s recording is in (as the conversation's does),
/// read on the runtime
fn lease_game(tool: &EngineerTool, lease: &Lease) {
    let (pool, lease) = (tool.pool().clone(), lease.clone());
    tokio::spawn(async move {
        match game_session(&pool, "lmu").await {
            Ok((_, Some(game))) => lease.set_game(game),
            Ok((_, None)) => {}
            Err(e) => log::warn!("Couldn't read the game session for the race analyst: {e:#}"),
        }
        // It may be the pool's last reference, whose connections join their threads as they close
        let _ = tokio::task::spawn_blocking(move || drop(pool)).await;
    });
}

/// The race at `progress`, for the worker, once per snapshot: none for the snapshot `ticked`
/// last, or without the player's race in it
fn next_tick(
    ticked: &mut Option<u64>,
    progress: &Progress,
    weather: Option<&WeatherNow>,
) -> Option<AnalystTick> {
    if *ticked == Some(progress.seq) {
        return None;
    }
    *ticked = Some(progress.seq);
    let race = progress.race.as_ref()?;
    Some(AnalystTick {
        race: GateInput {
            is_race: progress.session_type.as_deref() == Some("race"),
            now_s: race.session_time_s,
            lap: race.lap,
            under_fcy: race.under_fcy,
            phase: race.phase.clone(),
            max_damage: race.max_damage,
            parts_detached: race.parts_detached,
            tire_flat_or_detached: race.tire_flat_or_detached,
            engine_overheating: race.engine_overheating,
            penalties: race.penalties,
            track_limit_points_left: race.track_limit_points_left,
            // No strategy engine to wait for yet: the baseline wakes at the green flag, and
            // nothing flips or approaches a stop
            strategy_settled: true,
            top_move_id: None,
            top_move_held_for: 0,
            projected_stop_lap: None,
            in_pit_window: race.in_pit_window,
            our_pit_stops: race.pit_stops,
            // The worker's to set, from the tick's surprise and its own remarks
            weather_change_at: None,
            weather_forecast_surprising: false,
            weather_plan_surprising: false,
            unexpected_rival_stop: None,
            wetness_step: weather.map_or(0, |weather| weather.state.step),
            rain_level: weather.map_or(0, |weather| weather.state.level),
            pilot_remark: None,
        },
        weather_surprise: weather.and_then(|weather| weather.surprise.clone()),
        // No strategy engine yet to say how likely a rival's stop was
        rival_stop_chances: Vec::new(),
    })
}

/// The analyst on Bono Cloud, on the lease it's given now (see [`Running::follow_lease`]). A
/// turn under way keeps the one it started on.
struct LeasedClient(Mutex<Arc<BonoCloudAnalystClient>>);

impl AnalystClient for LeasedClient {
    fn turn(
        &self,
        request: AnalystTurnRequest,
    ) -> BoxFuture<'_, Result<AnalystTurnResponse, AnalystError>> {
        let client = lock(&self.0).clone();
        Box::pin(async move { client.turn(request).await })
    }
}

/// What the worker reads and writes through the recording's tool
struct ToolDeps {
    /// Taken only as it's dropped (see the `Drop` impl)
    tool: Option<EngineerTool>,
    pit: Option<Arc<dyn PitService>>,
    /// The language the pilot speaks now
    lang: Mutex<ArrayStr<2>>,
    /// Told once the tool is dropped, for the app to wait on as it quits
    released: Option<oneshot::Sender<()>>,
}

impl ToolDeps {
    fn tool(&self) -> &EngineerTool {
        self.tool
            .as_ref()
            .expect("the tool is kept until it's dropped")
    }
}

impl Drop for ToolDeps {
    /// The last of a recording's tools joins its data thread as it's dropped: not on the
    /// runtime's workers, where the worker ends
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

impl DigestSource for ToolDeps {
    fn digest_input(&self) -> BoxFuture<'_, anyhow::Result<DigestInput>> {
        Box::pin(async move {
            let tool = self.tool();
            let race = tool.analyst_race().await?;
            let car_quick_text =
                (tool.quick_text().await).unwrap_or_else(|e| format!("not available: {e:#}"));
            let pit_menu_and_tyres_text = match self.pit.clone() {
                Some(service) => match tokio::task::spawn_blocking(move || service.read()).await {
                    Ok(Ok(menu)) => {
                        format!("{}\n{}", pit::options_text(&menu), pit::current_text(&menu))
                    }
                    Ok(Err(e)) => format!("not available: {e:#}"),
                    Err(e) => format!("not available: {e}"),
                },
                None => "not available in this game".into(),
            };
            Ok(DigestInput {
                track: race.track,
                lap: race.lap,
                sector: race.sector,
                our_class_pos: race.class_pos,
                time_or_laps_left: race.time_or_laps_left,
                pilot_lang: lock(&self.lang).to_string(),
                strategy_now_text: NO_STRATEGY.into(),
                weather_now_text: (race.weather)
                    .unwrap_or_else(|| "not available: the weather isn't followed yet".into()),
                car_quick_text,
                pit_menu_and_tyres_text,
                static_tires_in_garage: race.tyre_rules,
                rivals: race.rivals,
            })
        })
    }
}

impl DerivedSqlExecutor for ToolDeps {
    fn analyst_sql(&self, query: String, limit: usize) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(self.tool().analyst_sql(query, limit))
    }
}

impl BriefMirror for ToolDeps {
    fn set_brief(&self, row: Option<BriefRow>) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(self.tool().set_brief(row))
    }
}

/// Scores no plan: the strategy engine isn't attached yet. The analyst reads the error as the
/// tool's result.
struct UnavailableStrategyScorer;

impl StrategyScorer for UnavailableStrategyScorer {
    fn score_custom_plan(&self, _: CustomPlan) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async {
            anyhow::bail!("the strategy engine isn't available yet: plans can't be scored")
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        arrstr,
        engineer::tool::RaceNow,
        sqlite::{Database, pool::Pool},
    };
    use std::num::NonZeroUsize;

    fn account() -> Account {
        let base = reqwest::Url::parse("http://127.0.0.1:9/").unwrap();
        crate::account::tests::signed_in(base, "access-token")
    }

    fn lmu_tool(dir: &tempfile::TempDir) -> EngineerTool {
        let one = NonZeroUsize::new(1).unwrap();
        let db = Database::read_only(Arc::new(dir.path().join("race.db")));
        EngineerTool::new(Pool::new(db, one, one)).with_sim("lmu")
    }

    fn progress(seq: u64, session_type: &str) -> Progress {
        Progress {
            seq,
            epoch: Some(7),
            session_type: Some(session_type.into()),
            race: Some(RaceNow {
                session_time_s: seq as f64,
                lap: 2,
                phase: Some("green".into()),
                ..RaceNow::default()
            }),
            ..Progress::default()
        }
    }

    /// An analyst that already asked the website about `user` for race session `race`
    fn asked(entitled: bool, user: &str, race: Option<i64>) -> RaceAnalyst {
        let mut analyst = RaceAnalyst::new(reqwest::Client::new());
        analyst.access = Some(Access {
            key: (user.into(), race),
            asked: Instant::now(),
            check: None,
            entitled: Some(entitled),
            last: Some(entitled),
        });
        analyst
    }

    fn race<'a>(
        enabled: bool,
        account: &'a Account,
        tool: &'a EngineerTool,
        progress: &'a Progress,
    ) -> Race<'a> {
        Race {
            enabled,
            account: Some(account),
            tool: Some(tool),
            progress: Some(progress),
            pit: None,
            lease: None,
            lang: arrstr!("en"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_worker_starts_only_in_an_entitled_race_with_the_setting_on() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let (account, tool) = (account(), lmu_tool(&dir));
        let user = "user-1";
        let in_race = progress(1, "race");

        // The setting off: no worker, and no lease, whatever the account may do
        let mut analyst = asked(true, user, None);
        analyst.update(&rt, race(false, &account, &tool, &in_race));
        assert!(analyst.running.is_none());
        // Nor is the website asked about the race
        assert_eq!(analyst.access.as_ref().unwrap().key, (user.into(), None));

        // Not entitled
        let mut analyst = asked(false, user, Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));
        assert!(analyst.running.is_none());
        assert!(analyst.brief_store().is_none());

        // Practice and qualifying
        for session_type in ["practice", "qualifying"] {
            let mut analyst = asked(true, user, None);
            let outside = progress(1, session_type);
            analyst.update(&rt, race(true, &account, &tool, &outside));
            assert!(analyst.running.is_none(), "{session_type}");
        }

        // Another game's race
        let mut analyst = asked(true, user, Some(7));
        let other = tool.clone().with_sim("iracing");
        analyst.update(&rt, race(true, &account, &other, &in_race));
        assert!(analyst.running.is_none());

        // Signed out
        let mut analyst = asked(true, user, Some(7));
        let mut signed_out = race(true, &account, &tool, &in_race);
        signed_out.account = None;
        analyst.update(&rt, signed_out);
        assert!(analyst.running.is_none());
        assert!(analyst.access.is_none());

        // Entitled, in the race asked about, with the setting on: it runs, on a lease of its own
        let mut analyst = asked(true, user, Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));
        assert!(analyst.running.as_ref().is_some_and(|running| running.own));
        assert!(analyst.brief_store().is_some());

        // Turned off: it stops
        analyst.update(&rt, race(false, &account, &tool, &in_race));
        assert!(analyst.running.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_worker_takes_the_conversations_lease_and_stops_with_the_race() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let (account, tool) = (account(), lmu_tool(&dir));
        let in_race = progress(1, "race");
        let mut analyst = asked(true, "user-1", Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));
        assert!(analyst.running.as_ref().unwrap().own);

        // A conversation starts: its lease is shared
        let conversation = Lease::new(account.clone(), reqwest::Client::new());
        let mut with_lease = race(true, &account, &tool, &in_race);
        with_lease.lease = Some(&conversation);
        analyst.update(&rt, with_lease);
        let running = analyst.running.as_ref().unwrap();
        assert!(!running.own && running.lease.same(&conversation));

        // Gone again: back on one of its own
        analyst.update(&rt, race(true, &account, &tool, &in_race));
        let running = analyst.running.as_ref().unwrap();
        assert!(running.own && !running.lease.same(&conversation));

        // The next session: the worker for this race ends, until the website says for that one
        let next = Progress {
            epoch: Some(8),
            ..progress(2, "race")
        };
        analyst.update(&rt, race(true, &account, &tool, &next));
        assert!(analyst.running.is_none());
        assert_eq!(
            analyst.access.as_ref().unwrap().key,
            ("user-1".into(), Some(8))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_tells_once_the_worker_let_go_of_the_recording() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let (account, tool) = (account(), lmu_tool(&dir));
        let in_race = progress(1, "race");
        let mut analyst = asked(true, "user-1", Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));

        let (lease, released) = analyst.quit();
        assert!(analyst.running.is_none() && lease.is_some());
        let released = tokio::time::timeout(Duration::from_secs(5), released.unwrap()).await;
        assert!(matches!(released, Ok(Ok(()))));
    }

    #[test]
    fn the_race_is_told_once_per_progress_snapshot() {
        let mut ticked = None;
        let tick = next_tick(&mut ticked, &progress(1, "race"), None).unwrap();
        assert!(tick.race.is_race);
        assert_eq!((tick.race.now_s, tick.race.lap), (1.0, 2));
        assert_eq!(tick.race.phase.as_deref(), Some("green"));
        // Every frame until the next snapshot: not again
        assert!(next_tick(&mut ticked, &progress(1, "race"), None).is_none());
        assert!(next_tick(&mut ticked, &progress(2, "race"), None).is_some());

        // Without the player's race in it: nothing to tell
        let empty = Progress {
            race: None,
            ..progress(3, "race")
        };
        assert!(next_tick(&mut ticked, &empty, None).is_none());
    }
}
