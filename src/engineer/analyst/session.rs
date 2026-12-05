//! The analyst in the app (`ENGINEER_V2_ANALYST.md`, "Activation & lease ownership"): whether it
//! runs for the race being driven, its worker, and the race it's told about tick by tick.
//!
//! It runs in LMU races only, for a signed-in account whose Bono Cloud plan has the analyst, with
//! the setting on: until all of that holds, no worker starts and no lease is opened. What it asks
//! of the website, the recording and the strategy engine is asked on the runtime; the UI thread
//! only starts tasks and copies what's already in memory (the progress snapshot, the live weather,
//! the strategy engine's latest plans).

use super::{
    brief::ProactiveCallCandidate,
    client::BonoCloudAnalystClient,
    digest::{DigestInput, SpotterNote},
    gate::GateInput,
    plan::CustomPlan,
    worker::{
        AnalystTick, AnalystWorkerHandle, BriefMirror, DerivedSqlExecutor, DigestSource,
        RemarkSender, StrategyScorer, WorkerDeps, spawn_analyst_worker,
    },
};
use crate::{
    account::{Account, Status},
    config::ArrayStr,
    engineer::{
        game_session, pit,
        strategy::{Move, search::StrategySnapshot},
        tool::{BriefRow, Engineer as EngineerTool, Progress, call_text, custom_plan_text},
        weather::{scenario::WeatherState, surprise::Surprise},
    },
    provider::bono_cloud::{self, Lease},
    sim::pit::PitService,
    task::Task,
};
use anyhow::Context as _;
use futures::future::BoxFuture;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

/// How long after the entitlement couldn't be read it's asked again
const ACCESS_RETRY: Duration = Duration::from_secs(60);

/// What the digest says of the strategy engine before it has anything in `strategy_now`
const NO_STRATEGY: &str = "not available: the strategy engine has no plans yet (the fuel and \
     energy outlook is in CAR)";

/// The race analyst for the race being driven. Everything it does on the UI thread returns at
/// once.
pub struct RaceAnalyst {
    client: reqwest::Client,
    /// Whether the account may use the analyst, as last asked
    access: Option<Access>,
    /// The worker for the race session being driven
    running: Option<Running>,
    /// Hears the pilot's remarks in the worker's place, for tests of the answer path
    #[cfg(test)]
    listener: Option<RemarkSender>,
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
    calls: mpsc::UnboundedReceiver<ProactiveCallCandidate>,
    /// Told once the worker let go of the recording's tool
    released: oneshot::Receiver<()>,
    /// The progress snapshot it was last told about
    ticked: Option<u64>,
    /// The class rivals whose stop under way the worker was told the chance of
    stops_told: BTreeSet<i64>,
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
    /// The signed-in account's lease, which the conversation shares: the engineer ends it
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
            #[cfg(test)]
            listener: None,
        }
    }

    /// Called every frame: asks whether the account may use the analyst, starts and stops the
    /// worker, and tells it about the race once per progress snapshot.
    pub fn update(&mut self, rt: &Handle, race: Race) {
        // For the tasks it starts
        let _entered = rt.enter();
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
            && let Some(lease) = race.lease
        {
            self.running = Some(Running::start(key, tool, race.pit, lease, race.lang));
        }
        let Some(running) = &mut self.running else {
            return;
        };
        *lock(&running.deps.lang) = race.lang;
        // Not until the weather's known: a brief's baseline would read it as dry
        if let Some(progress) = race.progress.filter(|p| running.ticked != Some(p.seq))
            && let Some(weather) = running.deps.tool().weather()
            && let Some(tick) = next_tick(
                (&mut running.ticked, &mut running.stops_told),
                progress,
                &weather.state,
                weather.surprise.as_ref(),
                running.deps.tool().strategy().as_ref(),
            )
        {
            running.handle.push_state(tick);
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
            self.access = Some(Access {
                key,
                asked: Instant::now(),
                check: Some(Task::spawn(async move {
                    bono_cloud::analyst_enabled(&account, &client).await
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

    /// Ends the worker
    pub fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.shutdown();
        }
    }

    /// Whether the worker runs and may still wake, drawing on the lease: once Bono Cloud refused
    /// it (halted), it won't ask again this race
    pub fn draws_on_lease(&self) -> bool {
        (self.running.as_ref()).is_some_and(|running| !running.handle.halted())
    }

    /// Whether the signed-in account may use the analyst, as last asked
    pub fn entitled(&self) -> bool {
        self.access
            .as_ref()
            .is_some_and(|access| access.last == Some(true))
    }

    /// Where the answer path sends what the pilot said that bears on strategy (Bono Cloud's
    /// `wake_analyst`), while the worker runs: to that worker only, so a remark taken for one race
    /// never wakes the next
    pub fn remark_sender(&self) -> Option<RemarkSender> {
        #[cfg(test)]
        if let Some(listener) = &self.listener {
            return Some(listener.clone());
        }
        (self.running.as_ref()).map(|running| running.handle.remark_sender())
    }

    /// Has `listener` hear the pilot's remarks, as a running worker would
    #[cfg(test)]
    pub fn listen_for_remarks(&mut self, listener: RemarkSender) {
        self.listener = Some(listener);
    }

    /// The spotter just said `text`
    pub fn spotter_called(&self, text: String) {
        if let Some(running) = &self.running {
            running
                .handle
                .push_spotter_call(SpotterNote { ago_s: 0.0, text });
        }
    }

    /// The app is quitting: the worker ends. Returns what's told once the worker let go of the
    /// recording (whose last reference joins its data thread).
    pub fn quit(&mut self) -> Option<oneshot::Receiver<()>> {
        let running = self.running.take()?;
        running.shutdown();
        Some(running.released)
    }
}

impl Running {
    /// Ends the worker. `quick` stops reading its brief at once: the worker only clears it as it
    /// gets to the message.
    fn shutdown(&self) {
        self.deps.tool().set_brief_store(None);
        self.handle.shutdown();
    }

    fn start(
        key: (String, i64),
        tool: &EngineerTool,
        pit: Option<Arc<dyn PitService>>,
        lease: &Lease,
        lang: ArrayStr<2>,
    ) -> Self {
        log::info!("The race analyst starts for this race");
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
                client: Arc::new(BonoCloudAnalystClient::new(lease.clone())),
                digest: deps.clone(),
                scorer: deps.clone(),
                sql: deps.clone(),
                mirror: deps.clone(),
            },
            call_tx,
        );
        lease_game(tool, lease);
        // `quick` reads its brief from now on
        tool.set_brief_store(Some(handle.brief_store()));
        Self {
            key,
            handle,
            deps,
            calls,
            released,
            ticked: None,
            stops_told: BTreeSet::new(),
        }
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

/// The race at `progress`, with the strategy engine's latest plans, for the worker, once per
/// snapshot: none for the snapshot `ticked` last, or without the player's race in it.
/// `stops_told` keeps the rivals whose stop's chance was told, so each stop is told once.
fn next_tick(
    (ticked, stops_told): (&mut Option<u64>, &mut BTreeSet<i64>),
    progress: &Progress,
    weather: &WeatherState,
    surprise: Option<&Surprise>,
    strategy: Option<&StrategySnapshot>,
) -> Option<AnalystTick> {
    if *ticked == Some(progress.seq) {
        return None;
    }
    *ticked = Some(progress.seq);
    let race = progress.race.as_ref()?;
    let top = strategy.and_then(|strategy| strategy.plans.first());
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
            // The engine publishes once a search has run enough races
            strategy_settled: strategy.is_some(),
            // The call as `held_for` counts it, whatever the fuel: a short fill that shrinks lap by
            // lap is no flip
            top_move_id: top.map(|plan| call_text(&plan.r#move)),
            top_move_held_for: top.map_or(0, |plan| plan.held_for),
            // Our next stop while the engine would stay out, if most of its races make it; a box
            // move is a stop this lap
            projected_stop_lap: top
                .filter(|plan| plan.r#move == Move::StayOut)
                .and_then(|plan| plan.follows.as_ref())
                .filter(|stop| stop.share >= 0.5)
                .map(|stop| stop.lap_median),
            in_pit_window: race.in_pit_window,
            our_pit_stops: race.pit_stops,
            // The worker's to set, from the tick's surprise and its own remarks
            weather_change_at: None,
            weather_forecast_surprising: false,
            weather_plan_surprising: false,
            unexpected_rival_stop: None,
            wetness_step: weather.step,
            rain_level: weather.level,
            pilot_remark: None,
        },
        weather_surprise: surprise.cloned(),
        rival_stop_chances: strategy.map_or_else(Vec::new, |strategy| {
            let mut chances = Vec::new();
            for rival in &strategy.rivals {
                match rival.last_actual_stop_prob {
                    // Held from the stop's start to its end: told once
                    Some(p) if stops_told.insert(rival.vehicle_id) => chances.push(p),
                    Some(_) => {}
                    None => {
                        stops_told.remove(&rival.vehicle_id);
                    }
                }
            }
            chances
        }),
        strategy_root_s: strategy.map(|strategy| strategy.at_s),
    })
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
            let lang = lock(&self.lang).to_string();
            read_digest_input(self.tool(), lang, pit_menu_and_tyres_text).await
        })
    }
}

/// The digest's race as `tool` reads it now, in the pilot's `lang`, with the pit menu's text
/// (also the benchmark's, on its recordings)
pub(super) async fn read_digest_input(
    tool: &EngineerTool,
    pilot_lang: String,
    pit_menu_and_tyres_text: String,
) -> anyhow::Result<DigestInput> {
    let race = tool.analyst_race().await?;
    let car_quick_text =
        (tool.quick_text().await).unwrap_or_else(|e| format!("not available: {e:#}"));
    Ok(DigestInput {
        track: race.track,
        lap: race.lap,
        sector: race.sector,
        our_class_pos: race.class_pos,
        time_or_laps_left: race.time_or_laps_left,
        pilot_lang,
        strategy_now_text: race.strategy.unwrap_or_else(|| NO_STRATEGY.into()),
        weather_now_text: (race.weather)
            .unwrap_or_else(|| "not available: the weather isn't followed yet".into()),
        car_quick_text,
        pit_menu_and_tyres_text,
        static_tires_in_garage: race.tyre_rules,
        rivals: race.rivals,
    })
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

impl StrategyScorer for ToolDeps {
    fn score_custom_plan(&self, plan: CustomPlan) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(score_with_engine(self.tool(), plan))
    }
}

/// Scores `plan` with the strategy engine `tool` runs (also the benchmark's, on its recordings).
/// It asks the engine's thread, which answers between its batches: nothing here waits on a
/// thread. A rival's car number is looked up among the class rivals the digest lists.
pub(super) async fn score_with_engine(
    tool: &EngineerTool,
    plan: CustomPlan,
) -> anyhow::Result<String> {
    let rivals = match plan.target_car_number() {
        Some(_) => tool.analyst_race().await?.rivals,
        None => Vec::new(),
    };
    let plan = plan
        .resolve(|number| {
            (rivals.iter())
                .find(|rival| rival.car_number == number)
                .and_then(|rival| rival.vehicle_id)
        })
        .map_err(anyhow::Error::msg)?;
    let result = (tool.score_custom_plan(plan).await).context(
        "the strategy engine didn't score it: no race search yet, or no answer in time",
    )?;
    Ok(custom_plan_text(&result))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        arrstr,
        engineer::{
            analyst::{
                digest::PilotRemark,
                gate::{WakeConfig, WakeDecision, WakeGate, WakeReason},
            },
            strategy::{
                Compound, FuelTarget, PitServiceChoice, WakeEvent,
                search::{Expected, PlanSummary, RivalStopSummary, StopForecast},
            },
            tool::RaceNow,
        },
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
        (account, lease): &'a (Account, Lease),
        tool: &'a EngineerTool,
        progress: &'a Progress,
    ) -> Race<'a> {
        Race {
            enabled,
            account: Some(account),
            tool: Some(tool),
            progress: Some(progress),
            pit: None,
            lease: Some(lease),
            lang: arrstr!("en"),
        }
    }

    /// A signed-in account, with its lease
    fn signed_in() -> (Account, Lease) {
        let account = account();
        let lease = Lease::new(account.clone(), reqwest::Client::new());
        (account, lease)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_worker_starts_only_in_an_entitled_race_with_the_setting_on() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let (account, tool) = (signed_in(), lmu_tool(&dir));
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
        assert!(analyst.remark_sender().is_none());
        assert!(tool.brief_store().is_none());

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
        (signed_out.account, signed_out.lease) = (None, None);
        analyst.update(&rt, signed_out);
        assert!(analyst.running.is_none());
        assert!(analyst.access.is_none());

        // Entitled, in the race asked about, with the setting on: it runs
        let mut analyst = asked(true, user, Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));
        assert!(analyst.draws_on_lease());
        assert!(analyst.remark_sender().is_some());
        assert!(tool.brief_store().is_some());

        // Turned off: it stops, and `quick` no longer reads its brief
        analyst.update(&rt, race(false, &account, &tool, &in_race));
        assert!(analyst.running.is_none());
        assert!(analyst.remark_sender().is_none());
        assert!(tool.brief_store().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_worker_stops_with_the_race() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let (account, tool) = (signed_in(), lmu_tool(&dir));
        let in_race = progress(1, "race");
        let mut analyst = asked(true, "user-1", Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));
        assert!(analyst.draws_on_lease());
        let remarks = analyst.remark_sender().unwrap();

        // The next session: the worker for this race ends, until the website says for that one,
        // and its brief with it
        let next = Progress {
            epoch: Some(8),
            ..progress(2, "race")
        };
        analyst.update(&rt, race(true, &account, &tool, &next));
        assert!(analyst.running.is_none());
        assert!(tool.brief_store().is_none());
        // A remark taken for the race that ended is dropped, without waiting
        remarks.send(PilotRemark {
            lap: 2,
            session_time_s: 1.0,
            text: "front left feels dead".into(),
        });
        assert!(analyst.remark_sender().is_none());
        assert_eq!(
            analyst.access.as_ref().unwrap().key,
            ("user-1".into(), Some(8))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_tells_once_the_worker_let_go_of_the_recording() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let (account, tool) = (signed_in(), lmu_tool(&dir));
        let in_race = progress(1, "race");
        let mut analyst = asked(true, "user-1", Some(7));
        analyst.update(&rt, race(true, &account, &tool, &in_race));

        let released = analyst.quit();
        assert!(!analyst.draws_on_lease());
        let released = tokio::time::timeout(Duration::from_secs(5), released.unwrap()).await;
        assert!(matches!(released, Ok(Ok(()))));
    }

    #[test]
    fn the_race_is_told_once_per_progress_snapshot() {
        let weather = weather();
        let (mut ticked, mut told) = (None, BTreeSet::new());
        let mut next = |progress: &Progress| {
            next_tick((&mut ticked, &mut told), progress, &weather, None, None)
        };
        let tick = next(&progress(1, "race")).unwrap();
        assert!(tick.race.is_race);
        assert_eq!((tick.race.now_s, tick.race.lap), (1.0, 2));
        assert_eq!(tick.race.phase.as_deref(), Some("green"));
        assert_eq!((tick.race.wetness_step, tick.race.rain_level), (3, 2));
        // Every frame until the next snapshot: not again
        assert!(next(&progress(1, "race")).is_none());
        assert!(next(&progress(2, "race")).is_some());

        // Without the player's race in it: nothing to tell
        let empty = Progress {
            race: None,
            ..progress(3, "race")
        };
        assert!(next(&empty).is_none());
    }

    fn weather() -> WeatherState {
        WeatherState {
            t: 0.0,
            level: 2,
            water: 0.5,
            step: 3,
            track_c: 20.0,
        }
    }

    /// The engine's plans from the state at `at_s`: `top` leading for `held_for` restarts, with our
    /// next stop after it on lap 30, and rival 12's stop under way given `stop_chance`
    fn strategy(at_s: f64, top: Move, held_for: u32, stop_chance: Option<f64>) -> StrategySnapshot {
        let expected = Expected {
            races: 64,
            pos_mean: 3.0,
            pos_p10: 2.0,
            pos_p90: 4.0,
            laps_mean: 40.0,
            time_s_mean: 3600.0,
            time_s_p10: 3590.0,
            time_s_p90: 3610.0,
            p_dry: 0.0,
        };
        let stop = StopForecast {
            share: 0.9,
            lap_p10: 29,
            lap_median: 30,
            lap_p90: 31,
            compound: Compound::from_name("Medium"),
            compound_share: 1.0,
        };
        let plan = |r#move, rank, held_for| PlanSummary {
            r#move,
            rank,
            expected: expected.clone(),
            lead_over_next: None,
            held_for,
            hinges_on: vec![],
            follows: Some(stop.clone()),
        };
        StrategySnapshot {
            at_s,
            wake_event: WakeEvent::LapFinished,
            races_simulated: 64,
            moves_evaluated: 2,
            plans: vec![plan(top, 1, held_for), plan(Move::StayOut, 2, 0)],
            rivals: vec![RivalStopSummary {
                vehicle_id: 12,
                next_stop: None,
                last_actual_stop_prob: stop_chance,
            }],
        }
    }

    #[test]
    fn the_gate_reads_the_strategy_engines_latest_plans() {
        let weather = weather();
        let (mut ticked, mut told) = (None, BTreeSet::new());
        let mut seq = 0;
        let mut next = |strategy: Option<&StrategySnapshot>| {
            seq += 1;
            let progress = progress(seq, "race");
            next_tick(
                (&mut ticked, &mut told),
                &progress,
                &weather,
                None,
                strategy,
            )
            .unwrap()
        };

        // Before the engine's first plans: nothing settled, nothing to wait for
        let tick = next(None);
        assert!(!tick.race.strategy_settled);
        assert_eq!(tick.race.top_move_id, None);
        assert_eq!(tick.race.top_move_held_for, 0);
        assert_eq!(tick.race.projected_stop_lap, None);
        assert_eq!(tick.strategy_root_s, None);

        // Staying out leads: our next stop is the one projected
        let tick = next(Some(&strategy(250.0, Move::StayOut, 4, None)));
        assert!(tick.race.strategy_settled);
        assert_eq!(tick.race.top_move_id.as_deref(), Some("stay out"));
        assert_eq!(tick.race.top_move_held_for, 4);
        assert_eq!(tick.race.projected_stop_lap, Some(30));
        assert_eq!(tick.strategy_root_s, Some(250.0));
        assert!(tick.rival_stop_chances.is_empty());
        // A stop few of its races make isn't one to approach
        let mut unlikely = strategy(255.0, Move::StayOut, 4, None);
        unlikely.plans[0].follows.as_mut().unwrap().share = 0.3;
        assert_eq!(next(Some(&unlikely)).race.projected_stop_lap, None);

        // Boxing leads: the stop is this lap's, so none is projected beyond it
        let service = PitServiceChoice {
            compound: Compound::from_name("Wet"),
            change_tyres: true,
            fuel: FuelTarget::ToFlag,
            repair_bodywork: false,
        };
        let tick = next(Some(&strategy(260.0, Move::BoxNow(service), 1, None)));
        assert_eq!(tick.race.top_move_id.as_deref(), Some("box now: new wet"));
        assert_eq!(tick.race.projected_stop_lap, None);

        // A rival's stop is told once, however many snapshots carry it, and again for its next
        let pitting = strategy(270.0, Move::StayOut, 5, Some(0.05));
        assert_eq!(next(Some(&pitting)).rival_stop_chances, vec![0.05]);
        assert!(next(Some(&pitting)).rival_stop_chances.is_empty());
        assert!(
            next(Some(&strategy(280.0, Move::StayOut, 6, None)))
                .rival_stop_chances
                .is_empty()
        );
        let again = strategy(290.0, Move::StayOut, 7, Some(0.4));
        assert_eq!(next(Some(&again)).rival_stop_chances, vec![0.4]);
    }

    /// The engine's `held_for` counts a call whatever its fuel, so a short fill shrinking lap by
    /// lap while one box call leads wakes the analyst for no flip; a new compound does
    #[test]
    fn only_a_new_call_is_a_strategy_flip() {
        let weather = weather();
        let (mut ticked, mut told) = (None, BTreeSet::new());
        let mut gate = WakeGate::new(WakeConfig::default());
        let mut woken = Vec::new();
        let calls = [
            ("Medium", FuelTarget::ShortFillLaps(12.0)),
            ("Medium", FuelTarget::ShortFillLaps(11.0)),
            ("Medium", FuelTarget::ShortFillLaps(10.0)),
            ("Hard", FuelTarget::ShortFillLaps(10.0)),
        ];
        for (n, (compound, fuel)) in (1..).zip(calls) {
            let service = PitServiceChoice {
                compound: Compound::from_name(compound),
                change_tyres: true,
                fuel,
                repair_bodywork: false,
            };
            // A new call has led for 2 restarts, the same one for one more each lap
            let held_for = if compound == "Hard" { 2 } else { n + 1 };
            let plans = strategy(0.0, Move::BoxNow(service), held_for, None);
            // A lap and well past the cooldown apart
            let progress = Progress {
                race: Some(RaceNow {
                    session_time_s: 200.0 * f64::from(n),
                    lap: 2 + n,
                    phase: Some("green".into()),
                    ..RaceNow::default()
                }),
                ..progress(u64::from(n), "race")
            };
            let tick = next_tick(
                (&mut ticked, &mut told),
                &progress,
                &weather,
                None,
                Some(&plans),
            )
            .unwrap();
            if let WakeDecision::Start { reasons, .. } = gate.evaluate(&tick.race, None) {
                woken.extend(reasons);
                gate.mark_finished(tick.race.top_move_id.clone());
            }
        }
        assert_eq!(
            woken,
            [WakeReason::InitialBaseline, WakeReason::StrategyFlipHeld]
        );
    }
}
