//! Bono Cloud: leases, entitlement, and account access for Bono's website at [`PATH`], with the
//! account's access token as the bearer token (`403` to accounts without access).
//!
//! Each game session's requests draw on a [`Lease`]: a share of the account's weekly allowance
//! reserved for it up front (`/v1/sessions`). Requests without one count against a rolling
//! 24-hour ceiling instead, a fraction of the week, which a long race can run into midway.

use super::{ModelOption, claude};
use crate::account::{Account, Status};
use anyhow::Context;
use bono_i18n::t;
use futures::future::{BoxFuture, join_all};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::runtime::Handle;

/// Where the API is, on the account's website
const PATH: &str = "/api/cloud";

/// How long requests go without a lease after one failed to start, before another is tried
const LEASE_RETRY: Duration = Duration::from_secs(60);

/// How long the website may take to answer anything but a conversation's request
const TIMEOUT: Duration = Duration::from_secs(30);

/// How long a streamed answer may take, start to end: as long as a conversation's request
const STREAM_TIMEOUT: Duration = Duration::from_mins(10);

/// How often a failed request is retried, when retrying can help: as often as a conversation's
const MAX_RETRIES: u32 = 2;

/// How long an engineer session's connection may sit idle before it's pinged: short enough to
/// keep it, and the website's worker and its database connection, from going cold between turns.
/// Each wait is up to a fifth longer, at random, so clients don't ping in step.
const KEEP_WARM: Duration = Duration::from_secs(60);

/// How long the pings go on without a turn: past it, the pilot isn't talking to the engineer
/// (e.g. the game's left open), and there's nothing to keep warm until they do
const KEEP_WARM_IDLE: Duration = Duration::from_secs(20 * 60);

/// The longest the pings back off to after failing, or being told to slow down
const KEEP_WARM_MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// Turns had with Bono Cloud since the app started, answered or not
static TURNS: AtomicU64 = AtomicU64::new(0);

/// The models Bono Cloud offers `account`.
pub async fn models(
    account: Option<&Account>,
    client: &reqwest::Client,
) -> anyhow::Result<Vec<ModelOption>> {
    let account = signed_in(account)?;
    let token = access_token(account).await?;
    let result = list_models(account, &token, client).await;
    let result = if result.as_ref().is_err_and(|error| unauthorized(error)) {
        let token = refresh_token(account, &token).await?;
        list_models(account, &token, client).await
    } else {
        result
    };
    result.map_err(readable_error)
}

async fn list_models(
    account: &Account,
    token: &str,
    client: &reqwest::Client,
) -> anyhow::Result<Vec<ModelOption>> {
    claude::list_models(
        client,
        &base_url(account),
        &claude::api_headers("")?,
        Some(token),
        t!("provider.bono_cloud_unreachable"),
    )
    .await
}

/// Whether `account` may use Bono Cloud, as the website says. A website without the API (`404`)
/// doesn't offer it to anyone.
pub async fn authorized(account: &Account, client: &reqwest::Client) -> anyhow::Result<bool> {
    match models(Some(account), client).await {
        Ok(_) => Ok(true),
        Err(e)
            if e.downcast_ref::<claude::ApiError>().is_some_and(|e| {
                matches!(e.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
            }) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Whether `account` may use the race analyst, as the website says. Like [`authorized`], a `403`
/// or `404` is a final no.
pub async fn analyst_enabled(account: &Account, client: &reqwest::Client) -> anyhow::Result<bool> {
    match entitlement(Some(account), client).await {
        Ok(entitlement) => Ok(entitlement.analyst.is_some_and(|analyst| analyst.enabled)),
        Err(e)
            if e.downcast_ref::<claude::ApiError>().is_some_and(|e| {
                matches!(e.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
            }) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// How the account has Bono Cloud, for the engineer's unasked commentary
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentaryAccess {
    /// Subscribed: it may run whenever they drive
    Subscriber,
    /// On the trial: only once they use Bono Cloud themselves, so it never starts the trial
    Trial,
    None,
}

/// What `account` has for the engineer's commentary, as the website says. Like [`authorized`], a
/// `403` or `404` is a final no.
pub async fn commentary_access(
    account: &Account,
    client: &reqwest::Client,
) -> anyhow::Result<CommentaryAccess> {
    match entitlement(Some(account), client).await {
        Ok(entitlement) => Ok(match entitlement.status.as_str() {
            "active" | "grace" => CommentaryAccess::Subscriber,
            "trial" => CommentaryAccess::Trial,
            _ => CommentaryAccess::None,
        }),
        Err(e)
            if e.downcast_ref::<claude::ApiError>().is_some_and(|e| {
                matches!(e.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
            }) =>
        {
            Ok(CommentaryAccess::None)
        }
        Err(e) => Err(e),
    }
}

/// What an account may still use of Bono Cloud, as the website says (`/v1/entitlement`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entitlement {
    /// `none` without access
    pub status: String,
    #[serde(default)]
    pub week: Option<Week>,
    /// How long the rest of the week's allowance lasts, roughly, in hours of driving
    #[serde(default)]
    pub estimated_hours_left: Option<f64>,
    /// The race analyst's access and allowance, from websites that offer it. One that can't be
    /// read is none (no access), and leaves the rest readable.
    #[serde(default, deserialize_with = "or_none")]
    pub analyst: Option<AnalystEntitlement>,
}

/// A field's value, or none if it can't be read.
fn or_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// How much of the week's deep analysis (the answer path's Hard) is used, in the website's own
/// units. Once it's used up, questions that need it end at `hard_limit`, and the rest are still
/// answered.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardAllowance {
    pub used: f64,
    pub budget: f64,
    /// Used up, as the website says, whatever `used` and `budget` say
    #[serde(default)]
    pub exhausted: bool,
}

impl HardAllowance {
    /// Whether no more is left this week.
    pub fn is_exhausted(&self) -> bool {
        self.exhausted || (self.budget > 0.0 && self.used >= self.budget)
    }

    /// Whether at least 80% of it is used.
    pub fn is_low(&self) -> bool {
        self.budget > 0.0 && self.used >= 0.8 * self.budget
    }
}

/// Whether an account may use the race analyst (`/v1/analyst`), and its own weekly allowance,
/// apart from the conversation's.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalystEntitlement {
    pub enabled: bool,
    #[serde(default)]
    #[cfg_attr(not(test), allow(dead_code))] // shown with the allowance, still to be built
    pub week: Option<Week>,
}

/// The week's allowance, in micro-USD.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Week {
    pub used: i64,
    pub budget: i64,
    /// Held for sessions' leases
    pub reserved: i64,
    /// When the allowance starts over (RFC 3339)
    #[serde(default)]
    pub resets_at: Option<String>,
    /// The week's share of the allowance for deep analysis (the answer path's Hard), from
    /// websites with plans that cap it. Without it (`null` on Base, or one that can't be read),
    /// it's not offered: the rest of the allowance says.
    #[serde(default, deserialize_with = "or_none")]
    pub hard: Option<HardAllowance>,
}

/// What `account` may still use of Bono Cloud.
pub async fn entitlement(
    account: Option<&Account>,
    client: &reqwest::Client,
) -> anyhow::Result<Entitlement> {
    let account = signed_in(account)?;
    let url = format!("{}/v1/entitlement", base_url(account));
    let resp = call(account, |token| {
        client.get(&url).bearer_auth(token).timeout(TIMEOUT).send()
    })
    .await
    .map_err(readable_error)?;
    resp.json()
        .await
        .context("Bono Cloud sent an allowance that couldn't be read")
}

/// How many turns have been had with Bono Cloud: each changes what's left of the allowance.
#[inline]
pub fn turns() -> u64 {
    TURNS.load(Ordering::Relaxed)
}

/// Counts a turn had with Bono Cloud, answered or not (see [`turns`]).
pub(crate) fn count_turn() {
    TURNS.fetch_add(1, Ordering::Relaxed);
}

/// A new request's tries: retried as often as a conversation's, each inference with its own
/// `request_id` (see [`TurnLease::post`]).
pub(crate) fn attempts() -> claude::Attempts {
    claude::Attempts::new(MAX_RETRIES, true)
}

/// The tries of a request that isn't worth asking again (see [`attempts`])
pub(crate) fn single_attempt() -> claude::Attempts {
    claude::Attempts::new(0, true)
}

/// Sends the request `send` makes with the account's token, and once more with a new one if the
/// website rejects it. A response that isn't a success is an error ([`claude::ApiError`]).
async fn call<F>(account: &Account, send: impl Fn(&str) -> F) -> anyhow::Result<reqwest::Response>
where
    F: Future<Output = reqwest::Result<reqwest::Response>>,
{
    call_with_token(account, send).await.map(|(resp, _)| resp)
}

/// Like [`call`], also returning the bearer token that succeeded.
async fn call_with_token<F>(
    account: &Account,
    send: impl Fn(&str) -> F,
) -> anyhow::Result<(reqwest::Response, String)>
where
    F: Future<Output = reqwest::Result<reqwest::Response>>,
{
    let mut token = access_token(account).await?;
    let mut resp = send(&token)
        .await
        .context(t!("provider.bono_cloud_unreachable"))?;
    if resp.status() == StatusCode::UNAUTHORIZED {
        token = refresh_token(account, &token).await?;
        resp = send(&token)
            .await
            .context(t!("provider.bono_cloud_unreachable"))?;
    }
    if !resp.status().is_success() {
        return Err(claude::ApiError::read(resp).await.into());
    }
    Ok((resp, token))
}

/// The game session a conversation is about, for its [`Lease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameSession {
    /// Tells it apart from the others: its track, type and number
    pub key: String,
    /// The app's identifier for the simulator, e.g. `lmu`
    pub sim: &'static str,
    pub session_type: SessionType,
    /// How long it's expected to last: the lease reserves the allowance for as long
    pub expected_minutes: u32,
    /// The recording's weekend id, when it has epochs: a new weekend at the same track and
    /// session still gets its own lease
    pub weekend: Option<i64>,
}

/// A session's type, as leases know them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionType {
    Practice,
    Qualifying,
    Race,
}

impl SessionType {
    /// The type the simulators call `session_type` (`test`, `practice`, `qualifying`, `warmup`,
    /// `race`): any but qualifying and race is practice.
    pub fn from_sim(session_type: &str) -> Self {
        match session_type {
            "qualifying" => Self::Qualifying,
            "race" => Self::Race,
            _ => Self::Practice,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Practice => "practice",
            Self::Qualifying => "qualifying",
            Self::Race => "race",
        }
    }

    /// How long a session of the type lasts, when the simulator doesn't say. Too long only
    /// reserves more: what's left is given back once the lease ends
    fn default_minutes(self) -> u32 {
        match self {
            Self::Practice => 60,
            Self::Qualifying => 30,
            Self::Race => 120,
        }
    }
}

impl GameSession {
    /// The session `key` of `sim`, of the simulator's `session_type`, scheduled to end
    /// `scheduled` seconds in, if the simulator says (timed sessions).
    pub fn new(key: String, sim: &'static str, session_type: &str, scheduled: Option<f64>) -> Self {
        /// The most a lease may be asked for, in minutes
        const MAX_MINUTES: f64 = 1440.0;

        let session_type = SessionType::from_sim(session_type);
        let expected_minutes = scheduled
            .map(|seconds| (seconds / 60.0).ceil())
            .filter(|minutes| minutes.is_finite() && *minutes > 0.0)
            .map(|minutes| minutes.clamp(1.0, MAX_MINUTES))
            .map_or(session_type.default_minutes(), |minutes| minutes as u32);
        Self {
            key,
            sim,
            session_type,
            expected_minutes,
            weekend: None,
        }
    }

    fn same_session(&self, other: &Self) -> bool {
        self.key == other.key && self.weekend == other.weekend
    }
}

/// An account's Cloud session lease, shared by the engineer's conversation and the race analyst: a
/// share of the week's allowance the website reserves for one game session, which their requests
/// draw on (sent as their `session_id`) instead of the daily ceiling. Started before the session's
/// first request, and ended when the session changes or by whoever holds it (the engineer) once
/// it's not needed, though not before the turns pinned to it are over (see [`TurnLease`]). One
/// never ended expires on its own, and gives back what it held then.
///
/// Clones share the lease: ending any ends it.
#[derive(Clone)]
pub struct Lease(Arc<LeaseKeeper>);

struct LeaseKeeper {
    account: Account,
    client: reqwest::Client,
    base_url: String,
    /// Tells this conversation's `client_session_id`s from any other's: the website answers one
    /// it's seen before with the same lease, even once it's ended
    nonce: u64,
    state: Mutex<LeaseState>,
    /// Held while a lease is asked for, so requests sharing it (the conversation's and the
    /// analyst's) start one, not one each
    starting: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct LeaseState {
    game: Option<GameSession>,
    /// The lease's id, once it's started
    id: Option<String>,
    /// The leases turns under way are pinned to, once for each turn (see [`TurnLease`])
    pinned: Vec<String>,
    /// The pinned leases no new request draws on: each ends with the last turn pinned to it
    pending_end: Vec<String>,
    /// Unpinned leases let go and waiting to be ended on the website: drained inside `starting`
    /// (and by `close`), so `close_and_wait` and subsequent `acquire` calls never overtake an end.
    ending: Vec<String>,
    /// How many leases were asked for, numbering the next `client_session_id`
    started: u64,
    /// After one failed to start, no other is tried before then
    retry_at: Option<Instant>,
    /// The token the last request or lease start was sent with: once the account signs out, the
    /// lease is ended with it
    token: Option<String>,
    /// When the conversation last sent a request (pings and the analyst's turns aren't counted)
    last_request: Option<Instant>,
    /// When the current lease was proactively started or warmed: `keep_warm` also pings for
    /// [`KEEP_WARM_IDLE`] after this, so the connection stays warm before the pilot's first call
    warm_since: Option<Instant>,
    /// Bumped whenever proactive warming stops or a lease is let go/closed, so an in-flight
    /// proactive task can't re-arm `warm_since` after `stop_warming()`.
    warm_epoch: u64,
    /// Ended for good (see [`Lease::close`]): no request starts another
    closed: bool,
}

impl LeaseState {
    /// Lets go of the lease, if there's one: the next request starts another. Returns `true` if
    /// an unpinned lease was queued in [`Self::ending`] to be ended now, rather than waiting for
    /// the last turn pinned to it.
    fn let_go(&mut self) -> bool {
        self.warm_since = None;
        self.warm_epoch += 1;
        let Some(id) = self.id.take() else {
            return false;
        };
        if self.pinned.contains(&id) {
            self.pending_end.push(id);
            return false;
        }
        self.ending.push(id);
        true
    }

    /// Takes one turn's pin off `id`. Returns it if it's to end now: it was only kept for the
    /// turn.
    fn unpin(&mut self, id: String) -> Option<String> {
        let pin = self.pinned.iter().position(|pinned| *pinned == id)?;
        self.pinned.swap_remove(pin);
        if self.pinned.contains(&id) {
            return None;
        }
        let pending = self.pending_end.iter().position(|ended| *ended == id)?;
        Some(self.pending_end.swap_remove(pending))
    }

    /// Closes the lease for good. Returns every lease to end now, whatever turns are pinned to
    /// them.
    fn close(&mut self) -> Vec<String> {
        self.closed = true;
        self.started += 1;
        self.warm_since = None;
        self.warm_epoch += 1;
        let mut ended = std::mem::take(&mut self.ending);
        ended.extend(std::mem::take(&mut self.pending_end));
        ended.extend(self.id.take());
        ended
    }
}

/// What the website answers a lease with.
#[derive(Deserialize)]
struct LeaseBody {
    id: String,
}

impl Lease {
    /// A lease for `account`'s requests, started by the first one with a game session to draw
    /// on (see [`Self::set_game`]).
    pub fn new(account: Account, client: reqwest::Client) -> Self {
        Self(Arc::new(LeaseKeeper {
            base_url: base_url(&account),
            account,
            client,
            nonce: rand::random(),
            state: Mutex::default(),
            starting: tokio::sync::Mutex::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, LeaseState> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Where the website's API is (`…/api/cloud`)
    pub fn base_url(&self) -> &str {
        &self.0.base_url
    }

    /// The client the lease's requests go through
    pub fn client(&self) -> &reqwest::Client {
        &self.0.client
    }

    /// The game session the requests are for now: another one ends the lease (once no turn is
    /// pinned to it), and the next request starts one for it.
    pub fn set_game(&self, game: GameSession) {
        let queued = {
            let mut state = self.state();
            let same = state.game.as_ref().is_some_and(|g| g.same_session(&game));
            state.game = Some(game);
            match same {
                true => false,
                false => {
                    state.started += 1;
                    state.retry_at = None;
                    state.let_go()
                }
            }
        };
        if queued {
            self.spawn_drain_ending();
        }
    }

    /// Sets the active game session and proactively starts its lease in the background on `rt`
    /// (ending any unpinned previous session's lease inside `starting` first so its reservation
    /// is released before asking for the next).
    pub fn warm_on(&self, rt: &Handle, game: GameSession) {
        let (queued, start) = {
            let mut state = self.state();
            if state.closed {
                return;
            }
            let same = state.game.as_ref().is_some_and(|g| g.same_session(&game));
            state.game = Some(game);
            if same {
                if state.id.is_some() {
                    if state.warm_since.is_none() {
                        state.warm_since = Some(Instant::now());
                    }
                    (false, None)
                } else {
                    let needs_start = !state.retry_at.is_some_and(|at| Instant::now() < at);
                    (false, needs_start.then_some((state.started, state.warm_epoch)))
                }
            } else {
                state.started += 1;
                state.retry_at = None;
                let queued = state.let_go();
                (queued, Some((state.started, state.warm_epoch)))
            }
        };
        if !queued && start.is_none() {
            return;
        }
        let lease = self.clone();
        rt.spawn(async move {
            let _starting = lease.0.starting.lock().await;
            if let Some(proactive) = start {
                let _ = lease.acquire_locked(false, Some(proactive)).await;
            } else {
                lease.drain_ending_locked().await;
            }
        });
    }

    /// Clears the active game session and ends any unpinned lease in the background on `rt`.
    pub fn clear_game_on(&self, rt: &Handle) {
        let queued = {
            let mut state = self.state();
            state.game = None;
            state.started += 1;
            state.retry_at = None;
            state.let_go()
        };
        if queued {
            self.spawn_drain_ending_on(rt);
        }
    }

    /// Ends any unpinned lease held for an earlier weekend than `weekend`, clearing its game
    /// session.
    pub fn clear_if_different_weekend(&self, weekend: i64) {
        if self.queue_if_different_weekend(weekend) {
            self.spawn_drain_ending();
        }
    }

    /// Like [`Self::clear_if_different_weekend`], spawning the end request on `rt` directly.
    pub fn clear_if_different_weekend_on(&self, rt: &Handle, weekend: i64) {
        if self.queue_if_different_weekend(weekend) {
            self.spawn_drain_ending_on(rt);
        }
    }

    fn queue_if_different_weekend(&self, weekend: i64) -> bool {
        let mut state = self.state();
        if state
            .game
            .as_ref()
            .is_some_and(|g| g.weekend != Some(weekend))
        {
            state.game = None;
            state.started += 1;
            state.retry_at = None;
            state.let_go()
        } else {
            false
        }
    }

    /// Stops pre-turn keep-warm eligibility without ending the lease (e.g. when Bono Cloud is no
    /// longer the active radio provider while the race analyst still draws on the lease).
    pub fn stop_warming(&self) {
        let mut state = self.state();
        state.warm_since = None;
        state.warm_epoch += 1;
    }

    /// The currently active lease id, for test synchronization.
    #[cfg(test)]
    pub(crate) fn current_id(&self) -> Option<String> {
        self.state().id.clone()
    }

    /// Ends the lease, if there's one, without waiting for the website: the next request starts
    /// another. Turns pinned to it finish first.
    pub fn end(&self) {
        let queued = {
            let mut state = self.state();
            state.started += 1;
            state.retry_at = None;
            state.let_go()
        };
        if queued {
            self.spawn_drain_ending();
        }
    }

    /// Like [`Self::end`], spawning the end request on `rt` directly.
    pub fn end_on(&self, rt: &Handle) {
        let queued = {
            let mut state = self.state();
            state.started += 1;
            state.retry_at = None;
            state.let_go()
        };
        if queued {
            self.spawn_drain_ending_on(rt);
        }
    }

    /// Ends the lease for good, without waiting for the website or for the turns pinned to it: no
    /// request starts another, so a turn still under way on it can't start one nobody would end.
    pub fn close(&self) {
        let ended = self.state().close();
        for id in ended {
            self.end_in_background(id);
        }
    }

    /// Like [`Self::close`], spawning the end requests on `rt` directly.
    pub fn close_on(&self, rt: &Handle) {
        let ended = self.state().close();
        for id in ended {
            rt.spawn(self.clone().end_lease(id));
        }
    }

    /// Ends the lease for good, as [`Lease::close`], and waits for the website to say so (e.g.
    /// as the app quits, when nothing would be left to wait for it), including any in-flight
    /// lease start that finishes after close.
    pub async fn close_and_wait(&self) {
        let ended = self.state().close();
        let end_known = join_all(ended.into_iter().map(|id| self.clone().end_lease(id)));
        let drain_starting = async {
            let _ = self.0.starting.lock().await;
        };
        tokio::join!(end_known, drain_starting);
    }

    /// The lease for one turn's requests, all of them drawing on the one the first draws on.
    /// Captures the current Tokio runtime, if any, so the lease can still end if dropped elsewhere.
    pub(crate) fn for_turn(&self) -> TurnLease {
        TurnLease {
            lease: self.clone(),
            drawn: Mutex::default(),
            runtime: Handle::try_current().ok(),
        }
    }

    async fn drain_ending_locked(&self) {
        let ended = std::mem::take(&mut self.state().ending);
        if !ended.is_empty() {
            join_all(ended.into_iter().map(|id| self.clone().end_lease(id))).await;
        }
    }

    fn spawn_drain_ending_on(&self, rt: &Handle) {
        let lease = self.clone();
        rt.spawn(async move {
            let _starting = lease.0.starting.lock().await;
            lease.drain_ending_locked().await;
        });
    }

    fn spawn_drain_ending(&self) {
        match Handle::try_current() {
            Ok(rt) => self.spawn_drain_ending_on(&rt),
            Err(_) => log::debug!("Not ending Cloud session lease: no runtime available"),
        }
    }

    fn end_in_background(&self, id: String) {
        match Handle::try_current() {
            Ok(rt) => {
                rt.spawn(self.clone().end_lease(id));
            }
            Err(_) => log::debug!("Not ending Cloud session lease {id}: no runtime available"),
        }
    }

    async fn end_lease(self, id: String) {
        let keeper = &self.0;
        let url = format!("{}/v1/sessions/{id}/end", keeper.base_url);
        let send = |token: &str| {
            keeper
                .client
                .post(&url)
                .bearer_auth(token)
                .timeout(TIMEOUT)
                .send()
        };
        let result = match keeper.account.status() {
            Status::SignedIn(_) => call(&keeper.account, send).await.map(drop),
            // Signed out since: with the token it was used with, if it's still good
            Status::SignedOut => {
                let token = self.state().token.clone();
                match token {
                    Some(token) => match send(&token).await {
                        Ok(resp) if resp.status().is_success() => Ok(()),
                        Ok(resp) => Err(claude::ApiError::read(resp).await.into()),
                        Err(e) => Err(e.into()),
                    },
                    None => Err(anyhow::anyhow!("signed out")),
                }
            }
        };
        match result {
            Ok(()) => log::info!("Ended Cloud session lease {id}"),
            Err(e) => {
                log::warn!("Couldn't end Cloud session lease {id} (it expires on its own): {e:#}")
            }
        }
    }

    /// Pings the website with a cheap authenticated request whenever the conversation's gone
    /// [`KEEP_WARM`] without one, until aborted. Only while a lease is held (a session's being
    /// raced) and within [`KEEP_WARM_IDLE`] of either a proactive lease start or the pilot's last
    /// turn; failures and `429`s back off (as long as `Retry-After` says, if longer), and `401`s
    /// and `403`s stop the pings.
    async fn keep_warm(self) {
        self.keep_warm_with(KEEP_WARM, KEEP_WARM_IDLE).await;
    }

    async fn keep_warm_with(self, interval: Duration, idle_limit: Duration) {
        let keeper = &self.0;
        let url = format!("{}/v1/models", keeper.base_url);
        let min_wait = interval.min(Duration::from_secs(1));
        let max_backoff = KEEP_WARM_MAX_BACKOFF.max(interval);
        let mut backoff = interval;
        loop {
            let jitter = interval.mul_f64(rand::random::<f64>() * 0.2);
            let (leased, active_at) = {
                let state = self.state();
                (state.id.is_some(), state.last_request.max(state.warm_since))
            };
            let idle = active_at.map_or(Duration::MAX, |at| at.elapsed());
            if !leased || idle >= idle_limit || idle < interval {
                // Nothing to keep warm, or a turn/lease start did it: wait for the next chance
                let wait = interval.saturating_sub(idle.min(interval));
                tokio::time::sleep(wait.max(min_wait) + jitter).await;
                continue;
            }
            if !matches!(keeper.account.status(), Status::SignedIn(_)) {
                return;
            }

            let send = |token: &str| {
                keeper
                    .client
                    .get(&url)
                    .bearer_auth(token)
                    .headers(claude::api_headers("").unwrap_or_default())
                    .timeout(TIMEOUT)
                    .send()
            };
            let result = async {
                let mut token = access_token(&keeper.account).await?;
                let mut resp = send(&token).await?;
                if resp.status() == StatusCode::UNAUTHORIZED {
                    token = refresh_token(&keeper.account, &token).await?;
                    self.state().token = Some(token.clone());
                    resp = send(&token).await?;
                }
                if resp.status().is_success() {
                    self.state().token = Some(token);
                }
                anyhow::Ok(resp)
            }
            .await;
            let wait = match result {
                Ok(resp) if resp.status().is_success() => {
                    backoff = interval;
                    interval
                }
                Ok(resp)
                    if matches!(
                        resp.status(),
                        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                    ) =>
                {
                    log::debug!("Stopped keeping Bono Cloud warm: {}", resp.status());
                    return;
                }
                failed => {
                    let retry_after = match &failed {
                        Ok(resp) => {
                            log::debug!("Couldn't keep Bono Cloud warm: {}", resp.status());
                            resp.headers()
                                .get(reqwest::header::RETRY_AFTER)
                                .and_then(claude::parse_retry_after)
                        }
                        Err(e) => {
                            log::debug!("Couldn't keep Bono Cloud warm: {e:#}");
                            None
                        }
                    };
                    backoff = (backoff * 2).min(max_backoff);
                    backoff.max(retry_after.unwrap_or_default())
                }
            };
            tokio::time::sleep(wait + jitter).await;
        }
    }

    /// [`TurnLease::post`], for a request on its own (it's not pinned to the lease) that isn't the
    /// pilot's: it doesn't keep the website warm
    pub(crate) async fn post_background<T: Serialize>(
        &self,
        path: &str,
        body: &T,
        attempts: &mut claude::Attempts,
    ) -> anyhow::Result<reqwest::Response> {
        self.post_as(&BackgroundBearer(self), self, path, body, attempts)
            .await
    }

    async fn post_as<T: Serialize>(
        &self,
        bearer: &dyn claude::BearerSource,
        lease: &dyn claude::LeaseSource,
        path: &str,
        body: &T,
        attempts: &mut claude::Attempts,
    ) -> anyhow::Result<reqwest::Response> {
        #[derive(Serialize)]
        struct Leased<'a, T> {
            #[serde(flatten)]
            body: &'a T,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_id: Option<&'a str>,
            request_id: Option<&'a str>,
        }

        let keeper = &self.0;
        let url = format!("{}{path}", keeper.base_url);
        let (resp, mut timing) = claude::send(
            attempts,
            Some(bearer),
            Some(lease),
            |bearer, session_id, request_id| {
                let request = keeper.client.post(&url).timeout(STREAM_TIMEOUT).json(&Leased {
                    body,
                    session_id,
                    request_id,
                });
                match bearer {
                    Some(bearer) => request.bearer_auth(bearer),
                    None => request,
                }
            },
        )
        .await
        .map_err(readable_error)?;
        timing.log("streaming");
        Ok(resp)
    }

    /// Asks the website for a lease for `game`, returning its id and the bearer token used.
    async fn start(
        &self,
        game: &GameSession,
        client_session_id: &str,
    ) -> anyhow::Result<(String, String)> {
        #[derive(Serialize)]
        struct NewLease<'a> {
            client_session_id: &'a str,
            sim: &'a str,
            session_type: &'static str,
            expected_minutes: u32,
        }

        let keeper = &self.0;
        let url = format!("{}/v1/sessions", keeper.base_url);
        let body = NewLease {
            client_session_id,
            sim: game.sim,
            session_type: game.session_type.as_str(),
            expected_minutes: game.expected_minutes,
        };
        let (resp, token) = call_with_token(&keeper.account, |token| {
            keeper
                .client
                .post(&url)
                .bearer_auth(token)
                .timeout(TIMEOUT)
                .json(&body)
                .send()
        })
        .await?;
        let lease = resp
            .json::<LeaseBody>()
            .await
            .context("Bono Cloud sent a session lease that couldn't be read")?;
        Ok((lease.id, token))
    }
}

/// The `client_session_id` of the `count`th lease asked for the game session `key`: at most 128
/// characters, the key (cut short if need be) last.
fn client_session_id(nonce: u64, count: u64, key: &str) -> String {
    let mut id = format!("{nonce:016x}-{count}-{key}");
    if let Some((end, _)) = id.char_indices().nth(128) {
        id.truncate(end);
    }
    id
}

impl Lease {
    /// The account's token for the conversation's next request, or a new one in place of
    /// `rejected`, which the website turned down (`401`). The request counts as the pilot's, for
    /// keeping the website warm.
    pub async fn bearer_token(&self, rejected: Option<&str>) -> anyhow::Result<String> {
        let token = self.token(rejected).await?;
        self.state().last_request = Some(Instant::now());
        Ok(token)
    }

    /// The account's token as [`Lease::bearer_token`], for a request that isn't the pilot's (the
    /// race analyst's): it doesn't keep the website warm.
    pub async fn background_token(&self, rejected: Option<&str>) -> anyhow::Result<String> {
        self.token(rejected).await
    }

    async fn token(&self, rejected: Option<&str>) -> anyhow::Result<String> {
        let account = &self.0.account;
        let token = match rejected {
            Some(token) => refresh_token(account, token).await,
            None => access_token(account).await,
        }?;
        self.state().token = Some(token.clone());
        Ok(token)
    }

    /// The lease's id for the next request, starting one if need be (`None`: it's sent without
    /// one), or another in place of `rejected`, which the website said is no longer valid
    /// (`409 invalid_session`). An error when the website won't lease anything to the account
    /// (no access, or no allowance left).
    pub async fn acquire_session_id(
        &self,
        rejected: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        self.acquire(rejected, false).await
    }

    /// [`Self::acquire_session_id`], pinning the lease it returns if `pin`: under the same lock, so
    /// it can't end in between. Whoever asks unpins it (see [`LeaseState::unpin`]).
    async fn acquire(&self, rejected: Option<&str>, pin: bool) -> anyhow::Result<Option<String>> {
        if rejected.is_some() {
            let mut state = self.state();
            if state.id.as_deref() == rejected {
                state.id = None;
            }
        }
        // One lease is asked for at a time: a request that waited for it finds it started
        let _starting = self.0.starting.lock().await;
        self.acquire_locked(pin, None).await
    }

    /// Runs with `self.0.starting` held so lease end/start transitions and concurrent callers
    /// never overlap or double-reserve.
    async fn acquire_locked(
        &self,
        pin: bool,
        proactive: Option<(u64, u64)>,
    ) -> anyhow::Result<Option<String>> {
        self.drain_ending_locked().await;
        let (game, client_session_id, generation) = {
            let mut state = self.state();
            if state.closed {
                return match proactive.is_some() {
                    true => Ok(None),
                    false => anyhow::bail!("the Cloud session lease was closed"),
                };
            }
            let Some(game) = state.game.clone() else {
                return Ok(None);
            };
            if let Some((_, expected_warm_epoch)) = proactive
                && (state.warm_epoch != expected_warm_epoch
                    || !matches!(self.0.account.status(), Status::SignedIn(_)))
            {
                return Ok(None);
            }
            if let Some(id) = state.id.clone() {
                if pin {
                    state.pinned.push(id.clone());
                }
                if proactive.is_some() && state.warm_since.is_none() {
                    state.warm_since = Some(Instant::now());
                }
                return Ok(Some(id));
            }
            if let Some((expected_started, _)) = proactive
                && state.started != expected_started
            {
                return Ok(None);
            }
            if state.retry_at.is_some_and(|at| Instant::now() < at) {
                return Ok(None);
            }
            state.started += 1;
            let id = client_session_id(self.0.nonce, state.started, &game.key);
            (game, id, state.started)
        };

        match self.start(&game, &client_session_id).await {
            Ok((id, token)) => {
                let closed = {
                    let mut state = self.state();
                    state.token = Some(token);
                    let current = state.game.as_ref().is_some_and(|g| g.same_session(&game));
                    if current && state.started == generation && state.id.is_none() && !state.closed
                    {
                        log::info!(
                            "Started Cloud session lease {id} for {} ({} minutes)",
                            game.key,
                            game.expected_minutes
                        );
                        state.id = Some(id.clone());
                        if pin {
                            state.pinned.push(id.clone());
                        }
                        if let Some((_, expected_warm_epoch)) = proactive
                            && state.warm_epoch == expected_warm_epoch
                        {
                            state.warm_since = Some(Instant::now());
                        }
                        return Ok(Some(id));
                    }
                    state.closed
                };
                // The session changed meanwhile, or the lease was closed: end it before releasing
                // `starting` so `close_and_wait` waits for it and the next session doesn't overlap.
                self.clone().end_lease(id).await;
                match closed && proactive.is_none() {
                    true => anyhow::bail!("the Cloud session lease was closed"),
                    false => Ok(None),
                }
            }
            Err(e) if no_lease_allowed(&e) => {
                if proactive.is_some() {
                    log::debug!(
                        "Not starting proactive Cloud session lease for {}: {e:#}",
                        game.key
                    );
                    Ok(None)
                } else {
                    Err(readable_error(e))
                }
            }
            Err(e) => {
                if proactive.is_some() {
                    log::warn!(
                        "Couldn't proactively start a Cloud session lease for {}: {e:#}",
                        game.key
                    );
                } else {
                    log::warn!(
                        "Couldn't start a Cloud session lease, asking without one (it counts \
                         against the daily ceiling): {e:#}"
                    );
                }
                self.state().retry_at = Some(Instant::now() + LEASE_RETRY);
                Ok(None)
            }
        }
    }
}

impl claude::BearerSource for Lease {
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(self.bearer_token(rejected))
    }
}

/// The lease's token for requests that aren't the pilot's (see [`Lease::background_token`])
struct BackgroundBearer<'a>(&'a Lease);

impl claude::BearerSource for BackgroundBearer<'_> {
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(self.0.background_token(rejected))
    }
}

impl claude::LeaseSource for Lease {
    fn lease<'a>(
        &'a self,
        rejected: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
        Box::pin(self.acquire_session_id(rejected))
    }
}

/// The account's [`Lease`] for one turn of several requests: the website takes a turn's
/// `turn_state` back only with the `session_id` it came with. They all draw on the lease the first
/// one drew on (or on none, if there was none), even once the game session changes or the lease is
/// ended meanwhile: it's then ended once the last turn pinned to it is dropped.
pub(crate) struct TurnLease {
    lease: Lease,
    /// What the turn draws on, once its first request asked: a lease's id, pinned, or none
    drawn: Mutex<Option<Option<String>>>,
    /// Where the lease ends, wherever the turn is dropped
    runtime: Option<Handle>,
}

impl TurnLease {
    /// Posts `body` to `path` (under the API's, e.g. `/v1/answer`) as the account, with the
    /// lease's `session_id` (if there's one) and a `request_id` for each inference added, and
    /// returns the response once the website takes it, its body unread. A rejected token, an
    /// invalid lease and failures are handled as for a conversation's requests (see
    /// [`claude::send`]), counting against `attempts` (see [`attempts`]), which a response that
    /// breaks off may retry too; errors are readable.
    pub(crate) async fn post<T: Serialize>(
        &self,
        path: &str,
        body: &T,
        attempts: &mut claude::Attempts,
    ) -> anyhow::Result<reqwest::Response> {
        let lease = &self.lease;
        lease.post_as(lease, self, path, body, attempts).await
    }

    fn drawn(&self) -> MutexGuard<'_, Option<Option<String>>> {
        self.drawn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The `session_id` for the turn's next request, or another in place of `rejected` (see
    /// [`Lease::acquire_session_id`]).
    async fn session_id(&self, rejected: Option<&str>) -> anyhow::Result<Option<String>> {
        if rejected.is_some() {
            self.unpin();
        }
        let drawn = self.drawn().clone();
        if let Some(id) = drawn {
            anyhow::ensure!(
                !self.lease.state().closed,
                "the Cloud session lease was closed"
            );
            return Ok(id);
        }
        let id = self.lease.acquire(rejected, true).await?;
        *self.drawn() = Some(id.clone());
        Ok(id)
    }

    /// Lets go of the lease the turn is pinned to, if any, ending it if it was only kept for the
    /// turn.
    fn unpin(&self) {
        let Some(id) = self.drawn().take().flatten() else {
            return;
        };
        let ended = self.lease.state().unpin(id);
        if let Some(id) = ended {
            let _runtime = self.runtime.as_ref().map(Handle::enter);
            self.lease.end_in_background(id);
        }
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.unpin();
    }
}

impl claude::LeaseSource for TurnLease {
    fn lease<'a>(
        &'a self,
        rejected: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
        Box::pin(self.session_id(rejected))
    }
}

/// Whether the website won't lease anything to the account: nothing's left this week, or it has
/// no access.
fn no_lease_allowed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<claude::ApiError>().is_some_and(|e| {
        e.status == StatusCode::FORBIDDEN || e.code.as_deref() == Some("allowance_exhausted")
    })
}

/// A hold on the account's shared [`Lease`] (see `Engineer::cloud_lease`) that keeps the website
/// warm while the engineer follows a live game session. Ending or closing the lease is its
/// owner's (the engineer's), not the hold's.
pub struct HeldLease {
    lease: Lease,
    rt: Handle,
    /// Keeps the website warm while the engineer follows a game session
    keep_warm: Option<tokio::task::AbortHandle>,
}

impl HeldLease {
    /// A hold on `lease`, starting its `keep_warm` task on `rt`.
    pub fn new(lease: Lease, rt: &Handle) -> Self {
        let keep_warm = Some(rt.spawn(lease.clone().keep_warm()).abort_handle());
        Self {
            lease,
            rt: rt.clone(),
            keep_warm,
        }
    }

    /// Sets the active game session and proactively starts its lease in the background.
    pub fn warm(&self, game: GameSession) {
        self.lease.warm_on(&self.rt, game);
    }

    /// Ends any unpinned lease held for an earlier weekend than `weekend`, clearing its game
    /// session.
    pub fn clear_if_different_weekend(&self, weekend: i64) {
        self.lease.clear_if_different_weekend_on(&self.rt, weekend);
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        if let Some(keep_warm) = self.keep_warm.take() {
            keep_warm.abort();
        }
        self.lease.stop_warming();
    }
}

fn signed_in(account: Option<&Account>) -> anyhow::Result<&Account> {
    account
        .filter(|account| matches!(account.status(), Status::SignedIn(_)))
        .with_context(|| t!("provider.bono_cloud_sign_in"))
}

async fn access_token(account: &Account) -> anyhow::Result<String> {
    account
        .access_token()
        .await
        .with_context(|| token_error(account))
}

async fn refresh_token(account: &Account, rejected: &str) -> anyhow::Result<String> {
    account
        .refresh_access_token(rejected)
        .await
        .with_context(|| token_error(account))
}

fn token_error(account: &Account) -> &'static str {
    match account.status() {
        Status::SignedOut => t!("provider.bono_cloud_session_ended"),
        Status::SignedIn(_) => t!("provider.bono_cloud_refresh_failed"),
    }
}

fn unauthorized(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<claude::ApiError>()
        .is_some_and(|error| error.status == StatusCode::UNAUTHORIZED)
}

fn readable_error(error: anyhow::Error) -> anyhow::Error {
    let Some(api) = error.downcast_ref::<claude::ApiError>() else {
        return error;
    };
    let readable = match (api.status, api.code.as_deref()) {
        (StatusCode::UNAUTHORIZED, _) => t!("provider.bono_cloud_session_ended"),
        (StatusCode::FORBIDDEN, _) => t!("provider.bono_cloud_unavailable"),
        // Sent alike when a trial's allowance is used up (it never resets), a subscription's week
        // is, or what's left can't cover the request, so the message must hold for all three
        (_, Some("allowance_exhausted")) => t!("provider.bono_cloud_no_allowance"),
        (_, Some("daily_allowance_exhausted")) => t!("provider.bono_cloud_daily_allowance"),
        (StatusCode::PAYLOAD_TOO_LARGE, _) => t!("provider.bono_cloud_too_long"),
        _ => return error,
    };
    error.context(readable)
}

fn base_url(account: &Account) -> String {
    account.url(PATH).to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::account::tests::{signed_in, tokens};
    use reqwest::Url;
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    /// Answers each request with the next of `responses` (status and body: a stream of events
    /// when it starts with `event:`, JSON otherwise), and records each request's head
    /// (lowercased) and body. A status of 0 answers nothing.
    async fn mock(responses: Vec<(u16, String)>) -> (Url, Arc<Mutex<Vec<(String, Value)>>>) {
        mock_headers(responses, "").await
    }

    pub(crate) async fn mock_headers(
        responses: Vec<(u16, String)>,
        headers: &'static str,
    ) -> (Url, Arc<Mutex<Vec<(String, Value)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();

        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0; 4096];
                let body_start = loop {
                    let n = stream.read(&mut chunk).await.unwrap();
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
                    let n = stream.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request = serde_json::from_slice(&buf[body_start..]).unwrap_or(Value::Null);
                recorded.lock().unwrap().push((head, request));

                if status == 0 {
                    continue;
                }

                let content_type = match body.starts_with("event:") {
                    true => "text/event-stream",
                    false => "application/json",
                };
                let response = format!(
                    "HTTP/1.1 {status} Mock\r\n{headers}content-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        (url, requests)
    }

    fn model_list() -> (u16, String) {
        (
            200,
            json!({"data": [{"id": "claude-sonnet-5-5"}], "has_more": false}).to_string(),
        )
    }

    #[tokio::test]
    async fn asks_the_website_whether_the_account_may_use_it() {
        let (url, requests) = mock(vec![
            model_list(),
            (403, json!({"type": "error", "error": {"type": "permission_error", "message": "forbidden"}}).to_string()),
        ])
        .await;
        let account = signed_in(url, "access-1");
        let client = reqwest::Client::new();

        assert!(authorized(&account, &client).await.unwrap());
        assert!(!authorized(&account, &client).await.unwrap());

        let requests = requests.lock().unwrap();
        assert!(requests[0].0.starts_with("get /api/cloud/v1/models?"));
        assert!(requests[0].0.contains("authorization: bearer access-1"));
        assert!(requests[0].0.contains("anthropic-version: 2023-06-01"));
    }

    #[tokio::test]
    async fn website_without_the_api_offers_nothing() {
        let (url, _) = mock(vec![(404, "<!doctype html><title>404</title>".into())]).await;
        let account = signed_in(url, "access-1");
        assert!(!authorized(&account, &reqwest::Client::new()).await.unwrap());
    }

    fn ok_answer() -> (u16, String) {
        (200, json!({"ok": true}).to_string())
    }

    pub(crate) fn rejected() -> (u16, String) {
        let error = json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid token"}});
        (401, error.to_string())
    }

    pub(crate) fn lease_body(id: &str) -> (u16, String) {
        (
            200,
            json!({"id": id, "status": "active", "expires_at": "2099-01-01T00:00:00Z"}).to_string(),
        )
    }

    pub(crate) fn cloud_error(status: u16, code: &str) -> (u16, String) {
        (
            status,
            json!({"type": "error", "error": {"type": "api_error", "code": code, "message": code}})
                .to_string(),
        )
    }

    pub(crate) fn game(key: &str) -> GameSession {
        GameSession::new(key.into(), "lmu", "race", Some(5400.0))
    }

    /// Waits until the mock website has had `count` requests.
    pub(crate) async fn received(requests: &Mutex<Vec<(String, Value)>>, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while requests.lock().unwrap().len() < count {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn leases_once_per_session_and_ends_before_the_next() {
        let (url, requests) = mock(vec![
            lease_body("first"),
            ok_answer(),
            ok_answer(),
            ok_answer(),
            lease_body("second"),
            ok_answer(),
        ])
        .await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        lease.set_game(game("track|race|1"));
        let body = json!({"question": "Pit?"});
        lease.for_turn().post("/v1/answer", &body, &mut attempts()).await.unwrap();
        lease.for_turn().post("/v1/answer", &body, &mut attempts()).await.unwrap();
        lease.set_game(game("track|race|2"));
        received(&requests, 4).await;
        lease.for_turn().post("/v1/answer", &body, &mut attempts()).await.unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
        assert_eq!(requests[0].1["sim"], "lmu");
        assert_eq!(requests[0].1["session_type"], "race");
        assert_eq!(requests[0].1["expected_minutes"], 90);
        assert_eq!(requests[1].1["session_id"], "first");
        assert_eq!(requests[2].1["session_id"], "first");
        assert!(
            requests[3]
                .0
                .starts_with("post /api/cloud/v1/sessions/first/end ")
        );
        assert_ne!(
            requests[0].1["client_session_id"],
            requests[4].1["client_session_id"]
        );
        assert_eq!(requests[5].1["session_id"], "second");
    }

    #[tokio::test]
    async fn replaces_invalid_lease_once() {
        for fails_again in [false, true] {
            let last = if fails_again {
                cloud_error(409, "invalid_session")
            } else {
                ok_answer()
            };
            let (url, requests) = mock(vec![
                lease_body("old"),
                cloud_error(409, "invalid_session"),
                lease_body("new"),
                last,
            ])
            .await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            lease.set_game(game("track|race|1"));
            let body = json!({"question": "Pit?"});
            let result = lease.for_turn().post("/v1/answer", &body, &mut attempts()).await;
            assert_eq!(result.is_err(), fails_again);
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert_ne!(
                requests[0].1["client_session_id"],
                requests[2].1["client_session_id"]
            );
            assert_eq!(requests[1].1["session_id"], "old");
            assert_eq!(requests[3].1["session_id"], "new");
            assert_eq!(requests[1].1["question"], requests[3].1["question"]);
        }
    }

    #[tokio::test]
    async fn lease_failure_falls_back_but_denied_allowance_stops_the_turn() {
        for (status, code, denied) in [
            (503, "unavailable", false),
            (429, "allowance_exhausted", true),
            (403, "forbidden", true),
        ] {
            let mut responses = vec![cloud_error(status, code)];
            if !denied {
                responses.extend([ok_answer(), ok_answer()]);
            }
            let (url, requests) = mock(responses).await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            lease.set_game(game("track|race|1"));
            let body = json!({"question": "Pit?"});
            assert_eq!(
                lease
                    .for_turn()
                    .post("/v1/answer", &body, &mut attempts())
                    .await
                    .is_err(),
                denied
            );
            if !denied {
                lease
                    .for_turn()
                    .post("/v1/answer", &body, &mut attempts())
                    .await
                    .unwrap();
                let requests = requests.lock().unwrap();
                assert_eq!(requests.len(), 3);
                assert!(requests[1].1.get("session_id").is_none());
                assert!(requests[2].1.get("session_id").is_none());
            } else {
                assert_eq!(requests.lock().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn used_up_trial_isnt_told_its_allowance_resets_weekly() {
        let trial = claude::ApiError {
            status: StatusCode::TOO_MANY_REQUESTS,
            r#type: Some("rate_limit_error".into()),
            code: Some("allowance_exhausted".into()),
            message: Some(
                "Your Bono Cloud trial allowance is used up. Trial allowance does not reset.".into(),
            ),
            request_id: None,
        };
        let error = readable_error(trial.into());
        assert_eq!(error.to_string(), t!("provider.bono_cloud_no_allowance"));
        let english = t!("provider.bono_cloud_no_allowance": "en");
        assert!(english.contains("a trial's doesn't"), "{english}");
    }

    #[tokio::test]
    async fn long_retry_after_never_holds_the_turn() {
        for headers in [
            "retry-after: 86400\r\nx-should-retry: false\r\n",
            "retry-after: 86400\r\nx-should-retry: true\r\n",
        ] {
            let (url, requests) =
                mock_headers(vec![cloud_error(429, "rate_limited")], headers).await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            let body = json!({"question": "Pit?"});
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                lease.for_turn().post("/v1/answer", &body, &mut attempts()),
            )
            .await
            .unwrap();
            assert!(result.is_err());
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn refreshes_rejected_chat_and_retries_the_same_request() {
        let (url, requests) =
            mock(vec![rejected(), (200, tokens().to_string()), ok_answer()]).await;
        let lease = Lease::new(signed_in(url, "access-old"), reqwest::Client::new());
        let body = json!({"question": "Pit?"});
        lease
            .for_turn()
            .post("/v1/answer", &body, &mut attempts())
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].0.contains("authorization: bearer access-old"));
        assert!(requests[1].0.starts_with("post /api/desktop/auth/refresh "));
        assert_eq!(requests[1].1["refresh_token"], "refresh-old");
        assert!(requests[2].0.contains("authorization: bearer access-new"));
        assert_eq!(requests[0].1, requests[2].1);
    }

    #[tokio::test]
    async fn revoked_chat_signs_out_with_a_readable_error() {
        let (url, requests) = mock(vec![
            rejected(),
            (400, json!({"error": "invalid_grant"}).to_string()),
        ])
        .await;
        let account = signed_in(url, "access-old");
        let lease = Lease::new(account.clone(), reqwest::Client::new());
        let mut status = account.subscribe();
        let error = lease
            .for_turn()
            .post("/v1/answer", &json!({"question": "Pit?"}), &mut attempts())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_session_ended"));
        assert_eq!(account.status(), Status::SignedOut);
        assert_eq!(*status.borrow_and_update(), Status::SignedOut);
        assert!(account.access_token().await.is_err());
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn refreshes_rejected_models_before_checking_access() {
        let (url, requests) =
            mock(vec![rejected(), (200, tokens().to_string()), model_list()]).await;
        let account = signed_in(url, "access-old");
        assert!(authorized(&account, &reqwest::Client::new()).await.unwrap());
        let requests = requests.lock().unwrap();
        assert!(requests[0].0.starts_with("get /api/cloud/v1/models?"));
        assert!(requests[2].0.starts_with("get /api/cloud/v1/models?"));
        assert!(requests[2].0.contains("authorization: bearer access-new"));
    }

    #[tokio::test]
    async fn refresh_network_failure_retains_the_session() {
        let (url, requests) = mock(vec![rejected(), (0, String::new())]).await;
        let account = signed_in(url, "access-old");
        let lease = Lease::new(account.clone(), reqwest::Client::new());
        let error = lease
            .for_turn()
            .post("/v1/answer", &json!({"question": "Pit?"}), &mut attempts())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_refresh_failed"));
        assert!(matches!(account.status(), Status::SignedIn(_)));
        assert_eq!(account.access_token().await.unwrap(), "access-old");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn retries_unauthorized_only_once_and_explains_forbidden() {
        let (url, requests) = mock(vec![
            rejected(),
            (200, tokens().to_string()),
            rejected(),
            (403, json!({"type": "error", "error": {"type": "permission_error", "message": "forbidden"}}).to_string()),
            ok_answer(),
        ])
        .await;
        let lease = Lease::new(signed_in(url, "access-old"), reqwest::Client::new());
        let body = json!({"question": "Pit?"});
        let error = lease
            .for_turn()
            .post("/v1/answer", &body, &mut attempts())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_session_ended"));
        let error = lease
            .for_turn()
            .post("/v1/answer", &body, &mut attempts())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_unavailable"));
        lease
            .for_turn()
            .post("/v1/answer", &body, &mut attempts())
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[0].1["question"], requests[4].1["question"]);
    }

    #[tokio::test]
    async fn a_lost_answer_is_asked_for_again_under_a_new_id() {
        let (url, requests) = mock(vec![cloud_error(409, "duplicate_request"), ok_answer()]).await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        let body = json!({"question": "Pit?"});
        lease
            .for_turn()
            .post("/v1/answer", &body, &mut attempts())
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_ne!(requests[0].1["request_id"], requests[1].1["request_id"]);
        assert_eq!(requests[0].1["question"], requests[1].1["question"]);

        // Once: a server that keeps saying so isn't asked forever
        let (url, requests) = mock(vec![
            cloud_error(409, "duplicate_request"),
            cloud_error(409, "duplicate_request"),
        ])
        .await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        assert!(
            lease
                .for_turn()
                .post("/v1/answer", &body, &mut attempts())
                .await
                .is_err()
        );
        assert!(requests.lock().unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn every_inference_has_its_own_request_id() {
        for status in [503, 429] {
            let (url, requests) = mock_headers(
                vec![
                    cloud_error(status, "temporarily_unavailable"),
                    cloud_error(status, "temporarily_unavailable"),
                    ok_answer(),
                ],
                "x-should-retry: true\r\nretry-after: 0\r\n",
            )
            .await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            lease
                .for_turn()
                .post("/v1/answer", &json!({"question": "Pit?"}), &mut attempts())
                .await
                .unwrap();
            let requests = requests.lock().unwrap();
            let keys = requests
                .iter()
                .map(|(_, body)| body["request_id"].as_str().unwrap())
                .collect::<std::collections::HashSet<_>>();
            assert_eq!(keys.len(), 3);
        }
    }

    #[test]
    fn entitlement_deserializes_with_and_without_analyst_field() {
        let legacy: Entitlement =
            serde_json::from_str(r#"{"status":"active","week":null}"#).unwrap();
        assert!(legacy.analyst.is_none());
        let v2: Entitlement = serde_json::from_str(
            r#"{"status":"active","analyst":{"enabled":true,"week":{"used":10,"budget":500000,"reserved":0}}}"#,
        )
        .unwrap();
        let analyst = v2.analyst.unwrap();
        assert!(analyst.enabled);
        assert_eq!(analyst.week.unwrap().budget, 500_000);
    }

    #[test]
    fn unreadable_analyst_entitlement_is_none_and_leaves_the_rest() {
        for analyst in [
            r#"{"enabled":true,"week":{"used":10,"budget":500000}}"#,
            r#""yes""#,
            r#"{"week":null}"#,
        ] {
            let entitlement: Entitlement = serde_json::from_str(&format!(
                r#"{{"status":"active","estimatedHoursLeft":3.5,"analyst":{analyst}}}"#
            ))
            .unwrap();
            assert!(entitlement.analyst.is_none(), "{analyst}");
            assert_eq!(entitlement.status, "active");
            assert_eq!(entitlement.estimated_hours_left, Some(3.5));
        }
    }

    /// The deep-analysis share, in `week.hard`: none from older websites, as `null` (Base), or
    /// when it can't be read, which leaves the rest readable
    #[test]
    fn hard_allowance_is_optional_and_never_breaks_the_rest() {
        for hard in ["", r#","hard":null"#, r#","hard":"yes""#, r#","hard":{"used":1}"#] {
            let entitlement: Entitlement = serde_json::from_str(&format!(
                r#"{{"status":"active","tier":"base","week":{{"used":100000,"budget":550000,"reserved":0,"startedAt":"2026-11-30T00:00:00.000Z","resetsAt":"2026-12-07T00:00:00.000Z"{hard}}},"estimatedHoursLeft":3.5}}"#
            ))
            .unwrap();
            let week = entitlement.week.unwrap();
            assert!(week.hard.is_none(), "{hard}");
            assert_eq!(week.budget, 550_000);
            assert_eq!(entitlement.estimated_hours_left, Some(3.5));
        }

        // As the website sends it on Plus
        let plus: Entitlement = serde_json::from_str(
            r#"{"status":"active","tier":"plus","week":{"used":100000,"budget":550000,"reserved":0,"startedAt":"2026-11-30T00:00:00.000Z","resetsAt":"2026-12-07T00:00:00.000Z","hard":{"budget":330000,"used":80000,"remaining":250000,"exhausted":false}},"trial":null,"estimatedHoursLeft":3.5,"analyst":{"enabled":false}}"#,
        )
        .unwrap();
        let hard = plus.week.unwrap().hard.unwrap();
        assert_eq!((hard.used, hard.budget), (80_000.0, 330_000.0));
        assert!(!hard.is_low() && !hard.is_exhausted());

        let hard = |json: &str| {
            let entitlement: Entitlement = serde_json::from_str(&format!(
                r#"{{"status":"active","week":{{"used":0,"budget":1,"reserved":0,"hard":{json}}}}}"#
            ))
            .unwrap();
            let hard = entitlement.week.unwrap().hard.unwrap();
            (hard.is_low(), hard.is_exhausted())
        };
        assert_eq!(hard(r#"{"used":79,"budget":100}"#), (false, false));
        assert_eq!(hard(r#"{"used":80,"budget":100}"#), (true, false));
        assert_eq!(hard(r#"{"used":100.0,"budget":100}"#), (true, true));
        assert_eq!(hard(r#"{"used":0,"budget":100,"exhausted":true}"#), (false, true));
        // A plan without it
        assert_eq!(hard(r#"{"used":0,"budget":0}"#), (false, false));
    }

    #[tokio::test]
    async fn analyst_access_is_final_on_403_and_404_but_not_on_other_errors() {
        for (status, enabled) in [(403, Some(false)), (404, Some(false)), (500, None)] {
            let (url, _) = mock(vec![cloud_error(status, "error")]).await;
            let account = signed_in(url, "access-1");
            let result = analyst_enabled(&account, &reqwest::Client::new()).await;
            assert_eq!(result.ok(), enabled, "{status}");
        }
        let (url, _) = mock(vec![(
            200,
            json!({"status": "active", "analyst": {"enabled": true}}).to_string(),
        )])
        .await;
        let account = signed_in(url, "access-1");
        assert!(
            analyst_enabled(&account, &reqwest::Client::new())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn post_background_attaches_lease_without_updating_last_request() {
        let ok = || (200, json!({"ok": true}).to_string());
        let (url, requests) = mock(vec![lease_body("only"), ok(), ok()]).await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        lease.set_game(game("track|race|1"));
        let body = json!({"question": "Moment"});
        lease
            .post_background("/v1/answer", &body, &mut single_attempt())
            .await
            .unwrap();
        assert!(lease.state().last_request.is_none());
        lease
            .for_turn()
            .post("/v1/answer", &body, &mut single_attempt())
            .await
            .unwrap();
        assert!(lease.state().last_request.is_some());

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (head, body) in &requests[1..] {
            assert!(head.starts_with("post /api/cloud/v1/answer "), "{head}");
            assert!(head.contains("authorization: bearer access-1"));
            assert_eq!(body["session_id"], "only");
            assert_eq!(body["question"], "Moment");
        }
    }

    #[tokio::test]
    async fn entitlement_commentary_access_classifies_active_grace_trial_and_none() {
        for (status, access) in [
            ("active", CommentaryAccess::Subscriber),
            ("grace", CommentaryAccess::Subscriber),
            ("trial", CommentaryAccess::Trial),
            ("none", CommentaryAccess::None),
            ("something_new", CommentaryAccess::None),
        ] {
            let (url, _) = mock(vec![(200, json!({"status": status}).to_string())]).await;
            let account = signed_in(url, "access-1");
            let found = commentary_access(&account, &reqwest::Client::new()).await;
            assert_eq!(found.unwrap(), access, "{status}");
        }
        for (status, code) in [(403, "no_access"), (404, "not_found")] {
            let (url, _) = mock(vec![cloud_error(status, code)]).await;
            let account = signed_in(url, "access-1");
            let found = commentary_access(&account, &reqwest::Client::new()).await;
            assert_eq!(found.unwrap(), CommentaryAccess::None);
        }
    }

    #[tokio::test]
    async fn a_closed_lease_starts_no_other_and_background_requests_dont_keep_it_warm() {
        let (url, requests) = mock(vec![
            lease_body("only"),
            (200, json!({"ok": true}).to_string()),
        ])
        .await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        lease.set_game(game("track|race|1"));
        lease.background_token(None).await.unwrap();
        assert!(lease.state().last_request.is_none());
        lease.bearer_token(None).await.unwrap();
        assert!(lease.state().last_request.is_some());

        assert_eq!(
            lease.acquire_session_id(None).await.unwrap().as_deref(),
            Some("only")
        );
        lease.close_and_wait().await;
        // A turn still under way on it
        assert!(lease.acquire_session_id(None).await.is_err());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .0
                .starts_with("post /api/cloud/v1/sessions/only/end ")
        );
    }

    #[tokio::test]
    async fn a_lease_ends_with_the_last_turn_pinned_to_it() {
        let ok = || (200, json!({"ok": true}).to_string());
        // Whatever ends the lease: another game session, or its owner
        for next in ["track|race|2", "track|race|1"] {
            let (url, requests) =
                mock(vec![lease_body("old"), lease_body("new"), ok(), ok()]).await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            lease.set_game(game("track|race|1"));
            let (first, second) = (lease.for_turn(), lease.for_turn());
            for turn in [&first, &second] {
                let id = turn.session_id(None).await.unwrap();
                assert_eq!(id.as_deref(), Some("old"));
            }
            match next {
                "track|race|1" => lease.end(),
                next => lease.set_game(game(next)),
            }

            // New turns and other requests draw on a new one, those under way on theirs
            let id = lease.acquire_session_id(None).await.unwrap();
            assert_eq!(id.as_deref(), Some("new"));
            let third = lease.for_turn();
            let id = third.session_id(None).await.unwrap();
            assert_eq!(id.as_deref(), Some("new"));
            drop(first);
            let id = second.session_id(None).await.unwrap();
            assert_eq!(id.as_deref(), Some("old"));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(requests.lock().unwrap().len(), 2);

            // Off the runtime's threads, too
            std::thread::spawn(move || drop(second)).join().unwrap();
            received(&requests, 3).await;
            assert!(
                (requests.lock().unwrap()[2].0).starts_with("post /api/cloud/v1/sessions/old/end ")
            );
            // One still in use goes on once its turn is over
            drop(third);
            lease.end();
            received(&requests, 4).await;
            assert!(
                (requests.lock().unwrap()[3].0).starts_with("post /api/cloud/v1/sessions/new/end ")
            );
            let state = lease.state();
            assert!(state.pinned.is_empty() && state.pending_end.is_empty());
        }
    }

    #[tokio::test]
    async fn closing_ends_pinned_leases_at_once() {
        let ok = || (200, json!({"ok": true}).to_string());
        for wait in [true, false] {
            let (url, requests) =
                mock(vec![lease_body("old"), lease_body("new"), ok(), ok()]).await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            lease.set_game(game("track|race|1"));
            let old = lease.for_turn();
            old.session_id(None).await.unwrap();
            lease.set_game(game("track|race|2"));
            let new = lease.for_turn();
            new.session_id(None).await.unwrap();

            match wait {
                true => lease.close_and_wait().await,
                false => {
                    lease.close();
                    received(&requests, 4).await;
                }
            }
            for turn in [old, new] {
                assert!(turn.session_id(None).await.is_err());
            }
            // Dropping them ends nothing again
            tokio::time::sleep(Duration::from_millis(50)).await;
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            for id in ["old", "new"] {
                let end = format!("post /api/cloud/v1/sessions/{id}/end ");
                assert!(requests[2..].iter().any(|(head, _)| head.starts_with(&end)));
            }
        }
    }

    #[tokio::test]
    async fn requests_sharing_a_lease_start_one() {
        let (url, requests) = mock(vec![lease_body("only")]).await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        lease.set_game(game("track|race|1"));
        let (first, second) = tokio::join!(
            lease.acquire_session_id(None),
            lease.acquire_session_id(None)
        );
        assert_eq!(first.unwrap().as_deref(), Some("only"));
        assert_eq!(second.unwrap().as_deref(), Some("only"));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
    }

    async fn wait_for_lease_id(lease: &Lease, expected: Option<&str>) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while lease.current_id().as_deref() != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn proactive_warm_acquires_lease_before_first_question() {
        let ok = || (200, json!({"ok": true}).to_string());
        let (url, requests) = mock(vec![lease_body("proactive-1"), ok(), ok()]).await;
        let account = signed_in(url, "access-1");
        let rt = Handle::current();
        let lease = Lease::new(account, reqwest::Client::new());
        let held = HeldLease::new(lease.clone(), &rt);
        let session = game("track|race|1");

        // Lease is acquired proactively before any pilot turn runs
        held.warm(session.clone());
        wait_for_lease_id(&lease, Some("proactive-1")).await;
        {
            let requests = requests.lock().unwrap();
            assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
            assert_eq!(requests[0].1["session_type"], "race");
        }

        // First pilot turn reuses the proactively acquired lease without another /v1/sessions call
        let body = json!({"question": "Pit?"});
        lease
            .for_turn()
            .post("/v1/answer", &body, &mut single_attempt())
            .await
            .unwrap();
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].0.starts_with("post /api/cloud/v1/answer "));
            assert_eq!(requests[1].1["session_id"], "proactive-1");
        }

        // Dropping HeldLease aborts keep_warm and clears warm_since without ending the shared Lease
        drop(held);
        assert!(lease.state().warm_since.is_none());
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(requests.lock().unwrap().len(), 2);

        // Closing the shared Lease cleanly ends the lease
        lease.close_and_wait().await;
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[2]
                .0
                .starts_with("post /api/cloud/v1/sessions/proactive-1/end ")
        );
    }

    #[tokio::test]
    async fn concurrent_first_question_coalesces_with_in_flight_proactive_lease() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let requests = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let recorded = requests.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let mut started_tx = Some(started_tx);
            let mut release_rx = Some(release_rx);
            let ok = (200, json!({"ok": true}).to_string());
            for (status, body) in [lease_body("coalesced"), ok.clone(), ok] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0; 4096];
                let body_start = loop {
                    let n = stream.read(&mut chunk).await.unwrap();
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
                    let n = stream.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request = serde_json::from_slice(&buf[body_start..]).unwrap_or(Value::Null);
                recorded.lock().unwrap().push((head, request));

                if let Some(tx) = started_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.take() {
                    let _ = rx.await;
                }

                let response = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let rt = Handle::current();
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        let held = HeldLease::new(lease.clone(), &rt);
        held.warm(game("track|race|1"));
        started_rx.await.unwrap();

        let turn_lease = lease.clone();
        let turn_task = tokio::spawn(async move {
            let body = json!({"question": "Pit?"});
            turn_lease
                .for_turn()
                .post("/v1/answer", &body, &mut single_attempt())
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        release_tx.send(()).unwrap();
        turn_task.await.unwrap().unwrap();

        drop(held);
        lease.close_and_wait().await;
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
        assert!(requests[1].0.starts_with("post /api/cloud/v1/answer "));
        assert_eq!(requests[1].1["session_id"], "coalesced");
        assert!(
            requests[2]
                .0
                .starts_with("post /api/cloud/v1/sessions/coalesced/end ")
        );
    }

    #[tokio::test]
    async fn proactive_session_and_weekend_transitions_end_old_lease_first() {
        let ok = || (200, json!({"ok": true}).to_string());
        let (url, requests) = mock(vec![
            lease_body("p1"),
            ok(),
            lease_body("r1"),
            ok(),
            lease_body("r2"),
            ok(),
        ])
        .await;
        let rt = Handle::current();
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        let held = HeldLease::new(lease.clone(), &rt);

        let mut practice = GameSession::new("spa|practice|1".into(), "lmu", "practice", None);
        practice.weekend = Some(1);
        held.warm(practice);
        wait_for_lease_id(&lease, Some("p1")).await;

        let mut race = GameSession::new("spa|race|1".into(), "lmu", "race", Some(3600.0));
        race.weekend = Some(1);
        held.warm(race.clone());
        wait_for_lease_id(&lease, Some("r1")).await;

        // Same track & session key in a new weekend still transitions to a fresh lease
        let mut next_weekend = race;
        next_weekend.weekend = Some(2);
        held.warm(next_weekend);
        wait_for_lease_id(&lease, Some("r2")).await;

        drop(held);
        lease.close_and_wait().await;
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
        assert!(requests[1].0.starts_with("post /api/cloud/v1/sessions/p1/end "));
        assert!(requests[2].0.starts_with("post /api/cloud/v1/sessions "));
        assert!(requests[3].0.starts_with("post /api/cloud/v1/sessions/r1/end "));
        assert!(requests[4].0.starts_with("post /api/cloud/v1/sessions "));
        assert!(requests[5].0.starts_with("post /api/cloud/v1/sessions/r2/end "));
    }

    #[tokio::test]
    async fn keep_warm_pings_after_proactive_lease_and_stops_past_idle_limit() {
        let ok = || (200, json!({"ok": true}).to_string());
        let mut responses = vec![lease_body("warm-1"), ok()];
        // Supply far more ping responses than the idle window allows so a broken idle check fails
        responses.extend((0..12).map(|_| model_list()));
        let (url, requests) = mock(responses).await;
        let rt = Handle::current();
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        let session = game("track|race|1");

        let ping_task = rt
            .spawn(
                lease
                    .clone()
                    .keep_warm_with(Duration::from_millis(50), Duration::from_millis(220)),
            )
            .abort_handle();

        // Background-only request (commentary/analyst) acquires the lease without activating keep_warm
        lease.set_game(session.clone());
        lease
            .post_background(
                "/v1/answer",
                &json!({"question": "Moment"}),
                &mut single_attempt(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert!(lease.state().last_request.is_none());
        assert!(lease.state().warm_since.is_none());

        // Proactive warm activates keep_warm on the existing lease before any pilot turn
        lease.warm_on(&rt, session);
        received(&requests, 3).await;
        {
            let requests = requests.lock().unwrap();
            assert!(requests[2].0.starts_with("get /api/cloud/v1/models "));
        }
        assert!(lease.state().last_request.is_none());

        // Past idle_limit without a pilot turn, pings stop well short of exhausting the 12 mocks
        tokio::time::sleep(Duration::from_millis(300)).await;
        let count_after_idle = requests.lock().unwrap().len();
        tokio::time::sleep(Duration::from_millis(180)).await;
        let final_count = requests.lock().unwrap().len();
        assert_eq!(final_count, count_after_idle);
        let pings = final_count - 2;
        assert!((1..=6).contains(&pings), "unexpected ping count: {pings}");

        ping_task.abort();
    }

    #[tokio::test]
    async fn proactive_failure_respects_retry_backoff_and_no_lease_allowed() {
        let ok = || (200, json!({"ok": true}).to_string());
        let rt = Handle::current();
        let session = game("track|race|1");

        // Transient 503 sets retry_at so Call #1 falls back without another /v1/sessions call
        let (url, requests) = mock(vec![cloud_error(503, "unavailable"), ok()]).await;
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        let held = HeldLease::new(lease.clone(), &rt);
        held.warm(session.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while lease.state().retry_at.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        lease
            .for_turn()
            .post(
                "/v1/answer",
                &json!({"question": "Pit?"}),
                &mut single_attempt(),
            )
            .await
            .unwrap();
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
            assert!(requests[1].0.starts_with("post /api/cloud/v1/answer "));
            assert!(requests[1].1.get("session_id").is_none());
        }
        drop(held);
        lease.close_and_wait().await;

        // no_lease_allowed (403 / allowance_exhausted) does not set retry_at, so a subsequent
        // pilot turn still gets the server's authoritative decision
        for (status, code) in [(403, "forbidden"), (429, "allowance_exhausted")] {
            let (url, requests) =
                mock(vec![cloud_error(status, code), cloud_error(status, code)]).await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            let held = HeldLease::new(lease.clone(), &rt);
            held.warm(session.clone());
            received(&requests, 1).await;
            // Wait for the proactive task to finish and release `starting`
            let _ = lease.0.starting.lock().await;

            assert!(
                lease
                    .for_turn()
                    .post(
                        "/v1/answer",
                        &json!({"question": "Pit?"}),
                        &mut single_attempt(),
                    )
                    .await
                    .is_err()
            );
            assert_eq!(requests.lock().unwrap().len(), 2);
            drop(held);
            lease.close_and_wait().await;
        }
    }

    #[tokio::test]
    async fn proactive_lease_ends_cleanly_after_sign_out_without_any_turn() {
        let ok = || (200, json!({"ok": true}).to_string());
        let (url, requests) = mock(vec![lease_body("signed-out-lease"), ok(), ok()]).await;
        let account = signed_in(url, "access-proactive");
        let rt = Handle::current();
        let lease = Lease::new(account.clone(), reqwest::Client::new());
        let held = HeldLease::new(lease.clone(), &rt);
        held.warm(game("track|race|1"));
        wait_for_lease_id(&lease, Some("signed-out-lease")).await;

        // Sign out before any conversation turn was ever sent
        account.logout().await.unwrap();
        assert_eq!(account.status(), Status::SignedOut);

        // Closing the lease still succeeds using the bearer token saved during Lease::start
        drop(held);
        lease.close_and_wait().await;
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
        assert!(requests[1].0.starts_with("post /api/desktop/auth/logout "));
        assert!(
            requests[2]
                .0
                .starts_with("post /api/cloud/v1/sessions/signed-out-lease/end ")
        );
        assert!(requests[2].0.contains("authorization: bearer access-proactive"));
    }

    #[tokio::test]
    async fn close_and_wait_waits_for_in_flight_proactive_start_and_ends_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let requests = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let recorded = requests.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let mut started_tx = Some(started_tx);
            let mut release_rx = Some(release_rx);
            for (status, body) in [
                lease_body("in-flight"),
                (200, json!({"ok": true}).to_string()),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0; 4096];
                let body_start = loop {
                    let n = stream.read(&mut chunk).await.unwrap();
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
                    let n = stream.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request = serde_json::from_slice(&buf[body_start..]).unwrap_or(Value::Null);
                recorded.lock().unwrap().push((head, request));

                if let Some(tx) = started_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.take() {
                    let _ = rx.await;
                }

                let response = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let rt = Handle::current();
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        lease.warm_on(&rt, game("track|race|1"));
        started_rx.await.unwrap();

        let close_lease = lease.clone();
        let closing = tokio::spawn(async move { close_lease.close_and_wait().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Must still be waiting because the in-flight start hasn't returned and ended yet
        assert!(!closing.is_finished());
        release_tx.send(()).unwrap();
        closing.await.unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
        assert!(
            requests[1]
                .0
                .starts_with("post /api/cloud/v1/sessions/in-flight/end ")
        );
    }

    #[tokio::test]
    async fn keep_warm_token_refresh_updates_saved_token_for_sign_out_end() {
        let ok = || (200, json!({"ok": true}).to_string());
        let (url, requests) = mock(vec![
            lease_body("refreshed-lease"),
            rejected(),
            (200, tokens().to_string()),
            model_list(),
            ok(),
            ok(),
        ])
        .await;
        let account = signed_in(url, "access-old");
        let rt = Handle::current();
        let lease = Lease::new(account.clone(), reqwest::Client::new());
        let ping_task = rt
            .spawn(
                lease
                    .clone()
                    .keep_warm_with(Duration::from_millis(250), Duration::from_secs(10)),
            )
            .abort_handle();

        lease.warm_on(&rt, game("track|race|1"));
        wait_for_lease_id(&lease, Some("refreshed-lease")).await;
        // Wait until keep_warm refreshes the token and completes the retried /v1/models ping
        received(&requests, 4).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while lease.state().token.as_deref() != Some("access-new") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        ping_task.abort();

        account.logout().await.unwrap();
        lease.close_and_wait().await;
        let requests = requests.lock().unwrap();
        let end = requests.last().unwrap();
        assert!(
            end.0
                .starts_with("post /api/cloud/v1/sessions/refreshed-lease/end ")
        );
        assert!(end.0.contains("authorization: bearer access-new"));
    }

    #[tokio::test]
    async fn stop_warming_prevents_in_flight_proactive_start_from_rearming_warm_since() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = started_tx.send(());
            let _ = release_rx.await;
            let (_, body) = lease_body("still-valid");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let rt = Handle::current();
        let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
        let held = HeldLease::new(lease.clone(), &rt);
        held.warm(game("track|race|1"));
        started_rx.await.unwrap();

        // Dropping HeldLease calls stop_warming() while /v1/sessions is still in flight
        drop(held);
        release_tx.send(()).unwrap();
        wait_for_lease_id(&lease, Some("still-valid")).await;
        assert!(lease.state().warm_since.is_none());
    }
}
