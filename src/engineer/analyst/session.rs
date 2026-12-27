//! The analyst in the app: whether it runs for the race being driven, its worker, and the race
//! it's told about tick by tick.
//!
//! It runs in LMU races only, for a signed-in account whose Bono Cloud plan has the analyst, with
//! the setting on: until all of that holds, no worker starts and no lease is opened. What it asks
//! of the website, the recording and the strategy engine is asked on the runtime; the UI thread
//! only starts tasks and copies what's already in memory (the progress snapshot, the live weather,
//! the strategy engine's latest plans).

pub use super::worker::AnalystEvent;
use super::{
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
    config::{ArrayStr, EngineerStyle},
    engineer::{
        game_session,
        pit::{self, PitLock, PitTool},
        proactive::{CallOutcome, ProactiveThresholds},
        scheduler::TrackNow,
        strategy::{
            Move,
            search::{SearchConfig, StrategySnapshot},
        },
        tool::{BriefRow, Engineer as EngineerTool, Progress, ToFinish, custom_plan_text},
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
    /// Proactive calls, and briefs that make older ones out of date
    events: mpsc::UnboundedReceiver<AnalystEvent>,
    /// Told once the worker let go of the recording's tool
    released: oneshot::Receiver<()>,
    /// The progress snapshot it was last told about
    ticked: Option<u64>,
    /// The class rivals whose stop under way the worker was told the chance of
    stops_told: BTreeSet<i64>,
    /// When the worker was last told of a rival's stop it looks into (session time)
    rival_stop_s: Option<f64>,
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
    /// Taken by every change to the pit menu, the conversation's too: one at a time
    pub pit_lock: PitLock,
    /// The setting (`auto_prepare_pit_stops`): the analyst's stops are prepared in the pit menu
    pub auto_prepare: bool,
    /// The signed-in account's lease, which the conversation shares: the engineer ends it
    pub lease: Option<&'a Lease>,
    /// The language the engineer speaks to the pilot in
    pub lang: ArrayStr<2>,
    /// The setting (`engineer_style`): how the engineer sounds
    pub style: EngineerStyle,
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
    /// worker, and tells it about the race once per progress snapshot. What the worker sent for
    /// the speech scheduler since the last frame.
    pub fn update(&mut self, rt: &Handle, race: Race) -> Vec<AnalystEvent> {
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
            let pit = (race.pit).map(|service| (service, race.pit_lock.clone()));
            self.running = Some(Running::start(key, tool, pit, lease, race.lang));
        }
        let Some(running) = &mut self.running else {
            return Vec::new();
        };
        *lock(&running.deps.lang) = race.lang;
        // Not until the weather's known: a brief's baseline would read it as dry
        if let Some(progress) = race.progress.filter(|p| running.ticked != Some(p.seq))
            && let Some(weather) = running.deps.tool().weather()
            && let Some(mut tick) = next_tick(
                (&mut running.ticked, &mut running.stops_told),
                progress,
                &weather.state,
                weather.surprise.as_ref(),
                running.deps.tool().strategy(),
                running.key.1,
                &lock(&running.deps.nearby).clone(),
            )
        {
            let lap_s = progress.last_lap.as_ref().and_then(|lap| lap.time_s);
            let track = running.deps.tool().track_now();
            tick.time_to_pit_entry_s = time_to_pit_entry_s(track.as_ref(), running.key.1, lap_s);
            let track = track.filter(|track| track.epoch == running.key.1);
            tick.past_pit_entry =
                (track.as_ref()).is_some_and(|track| track.in_pit_lane || track.past_pit_entry());
            tick.race.in_pit_lane = track.is_some_and(|track| track.in_pit_lane);
            tick.pilot_lang = race.lang.to_string();
            tick.auto_prepare_pit_stops = race.auto_prepare;
            tick.style = race.style;
            tick.mood = (running.deps.tool().mood(running.key.1))
                .filter(|_| race.style == EngineerStyle::Spicy)
                .map(|mood| mood.summary());
            if (tick.rival_stop_chances.iter())
                .any(|&chance| ProactiveThresholds::default().rival_stop_is_surprising(chance))
            {
                running.rival_stop_s = Some(tick.race.now_s);
            }
            running.handle.push_state(tick);
        }
        std::iter::from_fn(|| running.events.try_recv().ok()).collect()
    }

    /// What became of a proactive call the worker sent
    pub fn report_call_outcome(&self, outcome: CallOutcome) {
        if let Some(running) = &self.running {
            running.handle.report_call_outcome(outcome);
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

    /// Whether the worker is currently running
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// When the worker last had a rival's stop to look into, in the race's session time
    pub fn last_rival_stop_s(&self) -> Option<f64> {
        self.running.as_ref()?.rival_stop_s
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

    /// `pit`: the game's pit menu, and the lock its changes take turns with
    fn start(
        key: (String, i64),
        tool: &EngineerTool,
        pit: Option<(Arc<dyn PitService>, PitLock)>,
        lease: &Lease,
        lang: ArrayStr<2>,
    ) -> Self {
        log::info!("The race analyst starts for this race");
        let (released_tx, released) = oneshot::channel();
        let pit_tool = (pit.clone()).map(|(service, lock)| PitTool::with_lock(service, lock));
        let deps = Arc::new(ToolDeps {
            tool: Some(tool.clone()),
            pit: pit.map(|(service, _)| service),
            lang: Mutex::new(lang),
            nearby: Mutex::default(),
            released: Some(released_tx),
        });
        let (call_tx, events) = mpsc::unbounded_channel();
        let handle = spawn_analyst_worker(
            WorkerDeps {
                client: Arc::new(BonoCloudAnalystClient::new(lease.clone())),
                digest: deps.clone(),
                scorer: deps.clone(),
                sql: deps.clone(),
                mirror: deps.clone(),
                pit: pit_tool,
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
            events,
            released,
            ticked: None,
            stops_told: BTreeSet::new(),
            rival_stop_s: None,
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

/// The race at `progress` in race session `epoch`, with the strategy engine's latest plans, for
/// the worker, once per snapshot: none for the snapshot `ticked` last, or without the player's
/// race in it. `stops_told` keeps the rivals whose stop's chance was told, so each stop is told
/// once.
fn next_tick(
    (ticked, stops_told): (&mut Option<u64>, &mut BTreeSet<i64>),
    progress: &Progress,
    weather: &WeatherState,
    surprise: Option<&Surprise>,
    strategy: Option<StrategySnapshot>,
    epoch: i64,
    nearby: &BTreeSet<i64>,
) -> Option<AnalystTick> {
    if *ticked == Some(progress.seq) {
        return None;
    }
    *ticked = Some(progress.seq);
    let race = progress.race.as_ref()?;
    let top = strategy
        .as_ref()
        .and_then(|strategy| strategy.plans.first());
    let (mut rival_stop_chances, mut nearby_stop_chances) = (Vec::new(), Vec::new());
    for rival in strategy.iter().flat_map(|strategy| &strategy.rivals) {
        match rival.last_actual_stop_prob {
            // Held from the stop's start to its end: told once
            Some(p) if stops_told.insert(rival.vehicle_id) => {
                rival_stop_chances.push(p);
                if nearby.contains(&rival.vehicle_id) {
                    nearby_stop_chances.push(p);
                }
            }
            Some(_) => {}
            None => {
                stops_told.remove(&rival.vehicle_id);
            }
        }
    }
    Some(AnalystTick {
        race: GateInput {
            is_race: progress.session_type.as_deref() == Some("race"),
            now_s: race.session_time_s,
            lap: race.lap,
            under_fcy: race.under_fcy,
            phase: race.phase.clone(),
            max_damage: race.max_damage,
            body_damage: race.body_damage,
            parts_detached: race.parts_detached,
            tire_flat_or_detached: race.tire_flat_or_detached,
            engine_overheating: race.engine_overheating,
            penalties: race.penalties,
            track_limit_points_left: race.track_limit_points_left,
            // The engine publishes once a search has run enough races
            strategy_settled: strategy.is_some(),
            // The worker's to set, from the plans
            strategy_flip: false,
            immediate_strategy_flip: false,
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
            nearby_rival_stop: None,
            wetness_step: weather.step,
            rain_level: weather.level,
            // The worker's to set, from the plans and the brief they cover
            strategy_pressure: false,
            pilot_remark: None,
            pit_prep_failed: false,
            // The caller's to set, from the track now
            in_pit_lane: false,
        },
        weather_surprise: surprise.cloned(),
        rival_stop_chances,
        nearby_stop_chances,
        strategy,
        epoch,
        // The caller's to set, from the track now, the pilot's language and the setting
        time_to_pit_entry_s: None,
        past_pit_entry: false,
        pilot_lang: String::new(),
        auto_prepare_pit_stops: false,
        style: EngineerStyle::default(),
        mood: None,
    })
}

/// Driven seconds from our car to pit entry this lap, at the average pace of a lap of `lap_s` (our
/// last lap's time): an estimate, as pace varies round the lap. None once past pit entry, in the
/// pit lane, or without the track now in race session `epoch`, its pit entry or a lap time.
fn time_to_pit_entry_s(track: Option<&TrackNow>, epoch: i64, lap_s: Option<f64>) -> Option<f64> {
    let track = track.filter(|track| track.epoch == epoch && !track.in_pit_lane)?;
    let lap_s = lap_s.filter(|s| s.is_finite() && *s > 0.0)?;
    let left_m = track.pit_entry_m? - track.lap_distance_m;
    (track.track_length_m > 0.0 && left_m > 0.0).then(|| left_m / track.track_length_m * lap_s)
}

/// What the worker reads and writes through the recording's tool
struct ToolDeps {
    /// Taken only as it's dropped (see the `Drop` impl)
    tool: Option<EngineerTool>,
    pit: Option<Arc<dyn PitService>>,
    /// The language the engineer speaks to the pilot in now
    lang: Mutex<ArrayStr<2>>,
    /// The class rivals near us as the last digest read them (see `nearby_rivals`): at most as old
    /// as the last wake, so recent whenever a rival's stop is being held back after one
    nearby: Mutex<BTreeSet<i64>>,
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
            let input = read_digest_input(self.tool(), lang, pit_menu_and_tyres_text).await?;
            *lock(&self.nearby) = nearby_rivals(&input);
            Ok(input)
        })
    }

    fn to_finish(&self) -> BoxFuture<'_, anyhow::Result<ToFinish>> {
        Box::pin(async move { Ok(self.tool().analyst_race().await?.to_finish) })
    }
}

/// The class rivals near us: next to us in the class, or within the gap the strategy engine
/// reacts to a stop at
fn nearby_rivals(input: &DigestInput) -> BTreeSet<i64> {
    let reaction_gap_s = SearchConfig::default().reaction_gap_s;
    (input.rivals.iter())
        .filter(|rival| {
            rival.class_pos.abs_diff(input.our_class_pos) == 1
                || rival.gap_to_us_s.abs() <= reaction_gap_s
        })
        .filter_map(|rival| rival.vehicle_id)
        .collect()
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

    fn pit_menu_changed(&self) {
        self.tool().pit_menu_changed();
    }

    fn new_tyres_left(&self) -> Option<u32> {
        self.tool().calibration()?.new_tyres_left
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
    let result = (tool.score_custom_plan(plan).await)
        .context("the strategy engine didn't score it: no race search yet, or no answer in time")?
        .map_err(|rule| anyhow::anyhow!("our tyres left can't cover this stop: {rule}"))?;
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
        config::Config,
        engineer::{
            Engineer,
            analyst::digest::{PilotRemark, RivalDigestLine},
            strategy::{
                Compound, FuelTarget, LeadDelta, PitServiceChoice, WakeEvent,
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
            style: EngineerStyle::default(),
            enabled,
            account: Some(account),
            tool: Some(tool),
            progress: Some(progress),
            pit: None,
            pit_lock: PitLock::default(),
            auto_prepare: true,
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
            answered: None,
        });
        assert!(analyst.remark_sender().is_none());
        assert_eq!(
            analyst.access.as_ref().unwrap().key,
            ("user-1".into(), Some(8))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_analyst_writes_in_the_language_the_engineer_speaks() {
        let rt = Handle::current();
        let dir = tempfile::tempdir().unwrap();
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.account = Some(account());
        engineer.tool = Some(lmu_tool(&dir));
        engineer.progress = Some(progress(1, "race"));
        engineer.analyst = asked(true, "user-1", Some(7));
        // The pilot speaks Spanish, with replies in English
        let json = serde_json::json!({
            "locale": "en",
            "race_analyst": true,
            "voices": {"en": "en.onnx", "es": "es.onnx"},
            "heard_language": "es",
            "spoken_language": "en",
        });
        let config = Config::from_raw(serde_json::from_value(json).unwrap());
        let mut written_in = |config: &Config| {
            engineer.follow_race(&rt, None, config);
            *lock(&engineer.analyst.running.as_ref().unwrap().deps.lang)
        };
        assert_eq!(written_in(&config), arrstr!("en"));

        // Changed mid-race: the worker running follows it
        config.update(|raw| raw.spoken_language.set(None));
        assert_eq!(written_in(&config), arrstr!("es"));
        // No voice for the language they speak: the one whose voice will say it
        config.update(|raw| raw.heard_language.set(Some(arrstr!("fr"))));
        assert_eq!(written_in(&config), arrstr!("en"));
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
    fn time_to_pit_entry_is_estimated_at_the_last_laps_pace() {
        let track = TrackNow {
            epoch: 7,
            session_time_s: 1000.0,
            lap: 5,
            lap_distance_m: 4000.0,
            track_length_m: 5000.0,
            braking: false,
            stopped: false,
            in_pit_lane: false,
            in_quali_hot_lap: false,
            under_fcy: false,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
            has_windows: true,
            time_to_next_brake_s: None,
            max_quiet_window_s: 0.0,
            at_longest_window_entry: false,
            pit_entry_m: Some(4500.0),
        };
        // 500 m of a 5 km lap at 100 s a lap
        let estimate = time_to_pit_entry_s(Some(&track), 7, Some(100.0)).unwrap();
        assert!((estimate - 10.0).abs() < 1e-9, "{estimate}");

        // Past pit entry, at it, or in the pit lane: nothing left to beat this lap
        for past in [
            TrackNow {
                lap_distance_m: 4600.0,
                ..track.clone()
            },
            TrackNow {
                lap_distance_m: 4500.0,
                ..track.clone()
            },
            TrackNow {
                in_pit_lane: true,
                ..track.clone()
            },
        ] {
            assert_eq!(time_to_pit_entry_s(Some(&past), 7, Some(100.0)), None);
            assert!(past.in_pit_lane || past.past_pit_entry());
        }
        assert!(!track.past_pit_entry());
        // Unknown: no track now, another session's, no pit entry, track length or lap time
        let no_entry = TrackNow {
            pit_entry_m: None,
            ..track.clone()
        };
        let no_length = TrackNow {
            track_length_m: 0.0,
            ..track.clone()
        };
        assert!(!no_entry.past_pit_entry());
        assert_eq!(time_to_pit_entry_s(None, 7, Some(100.0)), None);
        assert_eq!(time_to_pit_entry_s(Some(&track), 8, Some(100.0)), None);
        assert_eq!(time_to_pit_entry_s(Some(&no_entry), 7, Some(100.0)), None);
        assert_eq!(time_to_pit_entry_s(Some(&no_length), 7, Some(100.0)), None);
        for lap_s in [None, Some(0.0), Some(f64::NAN)] {
            assert_eq!(time_to_pit_entry_s(Some(&track), 7, lap_s), None);
        }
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
            p_out_of_tyres: 0.0,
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
            lead_over_distinct_call: None,
            leaves_on_wets: None,
            // Staying out is legal, and clearly behind
            lead_over_stay_out: Some(LeadDelta {
                pos_mean: 0.0,
                pos_se: 0.0,
                time_s_mean: 4.5,
                time_s_se: 0.4,
            }),
            stay_out_over_dry_cap: false,
            lead_over_other_kind: None,
            held_for,
            hinges_on: vec![],
            follows: Some(stop.clone()),
            outlap_traffic: None,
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
                strategy.cloned(),
                7,
                // Rival 12 is near us from its second stop on
                &BTreeSet::from_iter((seq > 7).then_some(12)),
            )
            .unwrap()
        };

        // Before the engine's first plans: nothing settled, nothing to wait for
        let tick = next(None);
        assert!(!tick.race.strategy_settled);
        assert_eq!(tick.race.projected_stop_lap, None);
        assert_eq!(tick.strategy, None);
        assert_eq!(tick.epoch, 7);

        // Staying out leads: our next stop is the one projected
        let plans = strategy(250.0, Move::StayOut, 4, None);
        let tick = next(Some(&plans));
        assert!(tick.race.strategy_settled);
        assert_eq!(tick.race.projected_stop_lap, Some(30));
        assert_eq!(tick.strategy, Some(plans));
        assert!(tick.rival_stop_chances.is_empty());
        // A stop few of its races make isn't one to approach
        let mut unlikely = strategy(255.0, Move::StayOut, 4, None);
        unlikely.plans[0].follows.as_mut().unwrap().share = 0.3;
        assert_eq!(next(Some(&unlikely)).race.projected_stop_lap, None);

        // Boxing leads: the stop is this lap's, so none is projected beyond it
        let service = PitServiceChoice::new_set(Compound::from_name("Wet"), FuelTarget::ToFlag);
        let tick = next(Some(&strategy(260.0, Move::BoxNow(service), 1, None)));
        assert_eq!(tick.race.projected_stop_lap, None);

        // A rival's stop is told once, however many snapshots carry it, and again for its next
        let pitting = strategy(270.0, Move::StayOut, 5, Some(0.05));
        let tick = next(Some(&pitting));
        assert_eq!(tick.rival_stop_chances, vec![0.05]);
        assert!(tick.nearby_stop_chances.is_empty());
        assert!(next(Some(&pitting)).rival_stop_chances.is_empty());
        assert!(
            next(Some(&strategy(280.0, Move::StayOut, 6, None)))
                .rival_stop_chances
                .is_empty()
        );
        let again = strategy(290.0, Move::StayOut, 7, Some(0.4));
        let tick = next(Some(&again));
        assert_eq!(tick.rival_stop_chances, vec![0.4]);
        assert_eq!(tick.nearby_stop_chances, vec![0.4]);
    }

    #[test]
    fn rivals_are_nearby_next_to_us_in_class_or_within_the_reaction_gap() {
        let rival = |id: u32, gap_to_us_s| RivalDigestLine {
            class_pos: id,
            car_number: id.to_string(),
            vehicle_id: Some(id.into()),
            name: "x".into(),
            gap_to_us_s,
            compound: String::new(),
            summary: String::new(),
        };
        let input = DigestInput {
            track: "Spa".into(),
            lap: 1,
            sector: 1,
            our_class_pos: 5,
            time_or_laps_left: String::new(),
            pilot_lang: "en".into(),
            strategy_now_text: String::new(),
            weather_now_text: String::new(),
            car_quick_text: String::new(),
            pit_menu_and_tyres_text: String::new(),
            static_tires_in_garage: None,
            rivals: vec![
                rival(2, 30.0),
                rival(3, 4.0),
                rival(4, f64::NAN),
                rival(6, -40.0),
                rival(7, -6.0),
            ],
        };
        assert_eq!(nearby_rivals(&input), BTreeSet::from([3, 4, 6]));
    }
}
