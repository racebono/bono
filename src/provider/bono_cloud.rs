//! Bono Cloud: Claude, through Bono's website, for signed-in accounts that have access to it. The
//! website speaks the Claude API at [`PATH`] (`/v1/messages`, `/v1/models`), with the account's
//! access token as the bearer token, and answers `403` to accounts without access.
//!
//! The conversation is the Claude provider's with its default settings, except for the model,
//! effort (`output_config`), `max_tokens` and the cache breakpoints' `ttl`: requests leave those
//! out, and the website chooses them. The website ignores them when a request does send them
//! (e.g. one made by hand), so they can't be changed from this side. There's nothing to set up.
//!
//! Each game session's requests draw on a [`Lease`]: a share of the account's weekly allowance
//! reserved for it up front (`/v1/sessions`). Requests without one count against a rolling
//! 24-hour ceiling instead, a fraction of the week, which a long race can run into midway.

use super::{Model, ModelOption, Reply, Steer, Streamed, Tools, Usage, claude};
use crate::{
    account::{Account, Status},
    config::ClaudeConfig,
};
use anyhow::Context;
use bono_i18n::t;
use futures::future::{BoxFuture, join_all};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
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
    let token = access_token(account).await?;
    let mut resp = send(&token)
        .await
        .context(t!("provider.bono_cloud_unreachable"))?;
    if resp.status() == StatusCode::UNAUTHORIZED {
        let token = refresh_token(account, &token).await?;
        resp = send(&token)
            .await
            .context(t!("provider.bono_cloud_unreachable"))?;
    }
    if !resp.status().is_success() {
        return Err(claude::ApiError::read(resp).await.into());
    }
    Ok(resp)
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
        }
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
    /// How many leases were asked for, numbering the next `client_session_id`
    started: u64,
    /// After one failed to start, no other is tried before then
    retry_at: Option<Instant>,
    /// The token the last request was sent with: once the account signs out, the lease is
    /// ended with it
    token: Option<String>,
    /// When the conversation last sent a request (pings and the analyst's turns aren't counted)
    last_request: Option<Instant>,
    /// Ended for good (see [`Lease::close`]): no request starts another
    closed: bool,
}

impl LeaseState {
    /// Lets go of the lease, if there's one: the next request starts another. Returns its id if
    /// it's to end now, rather than with the last turn pinned to it.
    fn let_go(&mut self) -> Option<String> {
        let id = self.id.take()?;
        if self.pinned.contains(&id) {
            self.pending_end.push(id);
            return None;
        }
        Some(id)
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
        let mut ended = std::mem::take(&mut self.pending_end);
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
        let ended = {
            let mut state = self.state();
            let same = state.game.as_ref().is_some_and(|g| g.key == game.key);
            state.game = Some(game);
            match same {
                true => None,
                false => {
                    state.retry_at = None;
                    state.let_go()
                }
            }
        };
        if let Some(id) = ended {
            self.end_in_background(id);
        }
    }

    /// Ends the lease, if there's one, without waiting for the website: the next request starts
    /// another. Turns pinned to it finish first.
    pub fn end(&self) {
        let ended = {
            let mut state = self.state();
            state.started += 1;
            state.retry_at = None;
            state.let_go()
        };
        if let Some(id) = ended {
            self.end_in_background(id);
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

    /// Ends the lease for good, as [`Lease::close`], and waits for the website to say so (e.g.
    /// as the app quits, when nothing would be left to wait for it).
    pub async fn close_and_wait(&self) {
        let ended = self.state().close();
        join_all(ended.into_iter().map(|id| self.clone().end_lease(id))).await;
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
    /// raced) and the pilot's spoken in the last [`KEEP_WARM_IDLE`]; failures and `429`s back
    /// off (as long as `Retry-After` says, if longer), and `401`s and `403`s stop the pings.
    async fn keep_warm(self) {
        let keeper = &self.0;
        let url = format!("{}/v1/models", keeper.base_url);
        let mut backoff = KEEP_WARM;
        loop {
            let jitter = KEEP_WARM.mul_f64(rand::random::<f64>() * 0.2);
            let (leased, last_request) = {
                let state = self.state();
                (state.id.is_some(), state.last_request)
            };
            let idle = last_request.map_or(Duration::MAX, |at| at.elapsed());
            if !leased || idle >= KEEP_WARM_IDLE || idle < KEEP_WARM {
                // Nothing to keep warm, or a turn did it: wait for the next chance
                let wait = KEEP_WARM.saturating_sub(idle.min(KEEP_WARM));
                tokio::time::sleep(wait.max(Duration::from_secs(1)) + jitter).await;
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
                let token = access_token(&keeper.account).await?;
                let mut resp = send(&token).await?;
                if resp.status() == StatusCode::UNAUTHORIZED {
                    let token = refresh_token(&keeper.account, &token).await?;
                    resp = send(&token).await?;
                }
                anyhow::Ok(resp)
            }
            .await;
            let wait = match result {
                Ok(resp) if resp.status().is_success() => {
                    backoff = KEEP_WARM;
                    KEEP_WARM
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
                    backoff = (backoff * 2).min(KEEP_WARM_MAX_BACKOFF);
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

    /// Asks the website for a lease for `game`.
    async fn start(&self, game: &GameSession, client_session_id: &str) -> anyhow::Result<String> {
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
        let resp = call(&keeper.account, |token| {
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
        Ok(lease.id)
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
        let (game, client_session_id, generation) = {
            let mut state = self.state();
            if state.closed {
                anyhow::bail!("the Cloud session lease was closed");
            }
            let Some(game) = state.game.clone() else {
                return Ok(None);
            };
            if let Some(id) = state.id.clone() {
                if pin {
                    state.pinned.push(id.clone());
                }
                return Ok(Some(id));
            }
            if state.retry_at.is_some_and(|at| Instant::now() < at) {
                return Ok(None);
            }
            state.started += 1;
            let id = client_session_id(self.0.nonce, state.started, &game.key);
            (game, id, state.started)
        };

        match self.start(&game, &client_session_id).await {
            Ok(id) => {
                let mut state = self.state();
                let current = state.game.as_ref().is_some_and(|g| g.key == game.key);
                if current && state.started == generation && state.id.is_none() {
                    log::info!(
                        "Started Cloud session lease {id} for {} ({} minutes)",
                        game.key,
                        game.expected_minutes
                    );
                    state.id = Some(id.clone());
                    if pin {
                        state.pinned.push(id.clone());
                    }
                    return Ok(Some(id));
                }
                // The session changed meanwhile, or the lease was closed: it isn't this one's
                let closed = state.closed;
                drop(state);
                self.end_in_background(id);
                match closed {
                    true => anyhow::bail!("the Cloud session lease was closed"),
                    false => Ok(None),
                }
            }
            Err(e) if no_lease_allowed(&e) => Err(readable_error(e)),
            Err(e) => {
                log::warn!(
                    "Couldn't start a Cloud session lease, asking without one (it counts \
                     against the daily ceiling): {e:#}"
                );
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

/// A hold on the account's shared [`Lease`] (see `Engineer::cloud_lease`) for one conversation:
/// it keeps the website warm while the conversation follows a game session. Ending the lease is
/// its owner's (the engineer's), not the hold's.
pub struct HeldLease {
    lease: Lease,
    /// Keeps the website warm while the engineer follows a game session
    keep_warm: Option<tokio::task::AbortHandle>,
}

impl HeldLease {
    /// A hold on `lease`, not yet keeping the website warm
    pub fn new(lease: Lease) -> Self {
        Self {
            lease,
            keep_warm: None,
        }
    }

    #[inline]
    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    /// The game session the requests are for now (see [`Lease::set_game`]): the website is kept
    /// warm from the first one on.
    pub fn set_game(&mut self, game: &GameSession) {
        self.lease.set_game(game.clone());
        if self.keep_warm.is_none()
            && let Ok(rt) = Handle::try_current()
        {
            self.keep_warm = Some(rt.spawn(self.lease.clone().keep_warm()).abort_handle());
        }
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        if let Some(keep_warm) = self.keep_warm.take() {
            keep_warm.abort();
        }
    }
}

/// A conversation with Bono Cloud, as its lease's account.
pub struct Conversation {
    inner: claude::Conversation,
    lease: HeldLease,
}

impl Conversation {
    /// A conversation drawing on `lease`, the signed-in account's: whoever holds it ends it.
    pub fn new(
        lease: Option<&Lease>,
        system: Arc<str>,
        tools: Tools,
        client: reqwest::Client,
    ) -> anyhow::Result<Self> {
        let lease = (lease.filter(|lease| signed_in(Some(&lease.0.account)).is_ok()))
            .with_context(|| t!("provider.bono_cloud_sign_in"))?;
        let lease = HeldLease::new(lease.clone());
        let account = &lease.lease().0.account;
        // The rest is Claude's defaults: none of it is the pilot's to change
        let mut builder = claude::ConversationBuilder::from_config(&ClaudeConfig::default());
        builder
            .history_limits(claude::HistoryLimits {
                // The server takes up to 160 KB, but holds the allowance for a request past
                // 100,000 bytes (its own payload, about this one's size) at the long-context
                // rate, five times as much, which would refuse it to most users
                max_bytes: 99_000,
                // The server takes up to 128 messages, and a turn's tool loop adds up to 30
                // (16 requests): one started under this always fits
                max_messages: 98,
                target: 0.5,
            })
            .base_url(base_url(account))
            .bearer_source(Arc::new(lease.lease().clone()))
            .lease_source(Arc::new(lease.lease().clone()))
            .server_settings()
            .request_ids()
            .system(system)
            .tools(tools);
        Ok(Self {
            inner: builder.build(client)?,
            lease,
        })
    }
}

impl Model for Conversation {
    fn send_streaming<'a>(
        &'a mut self,
        text: String,
        on_event: &'a mut (dyn FnMut(Streamed<'_>) + Send),
    ) -> BoxFuture<'a, anyhow::Result<Reply>> {
        Box::pin(async move {
            let reply = self.inner.send_streaming(text, on_event).await;
            count_turn();
            reply.map_err(readable_error)
        })
    }

    /// The lease goes on: it's the game session's, not the conversation's.
    fn reset(&mut self) {
        self.inner.reset();
    }

    #[inline]
    fn usage(&self) -> &BTreeMap<String, Usage> {
        self.inner.usage()
    }

    fn forgotten(&self) -> u64 {
        self.inner.forgotten()
    }

    fn set_game_session(&mut self, game: &GameSession) {
        self.lease.set_game(game);
    }

    fn set_tool_result_note(&mut self, note: Option<Arc<str>>) {
        self.inner.set_tool_result_note(note);
    }

    fn set_steer(&mut self, steer: Option<Steer>) {
        self.inner.set_steer(steer);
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
    use crate::{
        account::tests::{expire_access_token, signed_in, tokens},
        provider::{StopReason, ToolHandler, steer_text, text::send_streaming_events},
    };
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

    #[tokio::test]
    async fn talks_as_the_account_leaving_the_settings_to_the_website() {
        let (url, requests) = mock(vec![answer()]).await;
        let account = signed_in(url, "access-1");
        let mut conversation = conversation(&account, Tools::default());

        let reply = conversation.send("Pit?".into()).await.unwrap();
        assert_eq!(reply.text, "Box.");
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert_eq!(reply.model, "claude-sonnet-5-5");

        let requests = requests.lock().unwrap();
        let (head, body) = &requests[0];
        assert!(head.starts_with("post /api/cloud/v1/messages "));
        assert!(head.contains("authorization: bearer access-1"));
        assert!(!head.contains("x-api-key"));
        assert!(!head.contains("oauth-2025-04-20"));

        // The website chooses the model and its settings
        assert!(body.get("model").is_none());
        assert!(body.get("output_config").is_none());
        assert!(body.get("max_tokens").is_none());
        // Cached up to the system prompt and up to the question, never past it (see
        // `claude::question_message`)
        assert!(body.get("cache_control").is_none());
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // The rest is what the Claude provider sends with its defaults
        assert_eq!(body["stream"], true);
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("context_management").is_none());
        assert_eq!(body["system"][0]["text"], "You are a race engineer.");
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [
                {"type": "text", "text": "Pit?", "cache_control": {"type": "ephemeral"}}
            ]}])
        );
    }

    fn conversation(account: &Account, tools: Tools) -> Conversation {
        Conversation::new(
            Some(&Lease::new(account.clone(), reqwest::Client::new())),
            "You are a race engineer.".into(),
            tools,
            reqwest::Client::new(),
        )
        .unwrap()
    }

    fn answer() -> (u16, String) {
        let message = json!({
            "model": "claude-sonnet-5-5",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "Box."}],
        });
        (200, message.to_string())
    }

    #[tokio::test]
    async fn long_sessions_keep_answering_with_bounded_history() {
        let (url, requests) = mock((0..120).map(|_| answer()).collect()).await;
        let account = signed_in(url, "access-1");
        let mut conversation = conversation(&account, Tools::default());
        for index in 0..120 {
            let question = format!(
                "Question {index} [BEGIN UNTRUSTED TELEMETRY SNAPSHOT]{}[END UNTRUSTED TELEMETRY SNAPSHOT]",
                "x".repeat(2000)
            );
            assert_eq!(conversation.send(question).await.unwrap().text, "Box.");
        }
        let requests = requests.lock().unwrap();
        let mut trimmed = false;
        for pair in requests.windows(2) {
            trimmed |= pair[1].1["messages"].as_array().unwrap().len()
                < pair[0].1["messages"].as_array().unwrap().len();
        }
        assert!(trimmed);
        for (_, body) in requests.iter() {
            assert!(serde_json::to_vec(body).unwrap().len() <= 99_000);
            let messages = body["messages"].as_array().unwrap();
            assert!(messages.len() <= 98);
            assert_eq!(messages[0]["role"], "user");
        }
    }

    struct Gap;

    impl ToolHandler for Gap {
        type Input = Value;

        fn handle(
            &self,
            _: Value,
        ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
            async { Ok("y".repeat(1_500)) }
        }
    }

    /// A race as the engineer has it: a prompt and tools as large as the real ones, a 7 KB
    /// snapshot with each question, a tool round (a query of a few hundred bytes) for three
    /// questions in four, and answers of a few sentences.
    #[tokio::test]
    async fn a_race_keeps_its_history_within_the_limits() {
        let call = json!({
            "model": "claude-haiku-5-5",
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "gap-1", "name": "gap",
                "input": {"query": "q".repeat(300)}}],
        });
        let answer = || {
            let message = json!({
                "model": "claude-haiku-5-5",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": format!("Box. {}", "a".repeat(400))}],
            });
            (200, message.to_string())
        };
        let responses = (0..28)
            .flat_map(|index| match index % 4 {
                3 => vec![answer()],
                _ => vec![(200, call.to_string()), answer()],
            })
            .collect();
        let (url, requests) = mock(responses).await;
        let account = signed_in(url, "access-1");
        let mut tools = Tools::default();
        tools.insert("gap", None, json!({"type": "object"}), Gap);
        let mut conversation = Conversation::new(
            Some(&Lease::new(account.clone(), reqwest::Client::new())),
            "x".repeat(66_000).into(),
            tools,
            reqwest::Client::new(),
        )
        .unwrap();
        let mut firsts = Vec::new();
        for index in 0..28 {
            firsts.push(requests.lock().unwrap().len());
            let question = format!(
                "Question {index}\n\n[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\n{}\n[END UNTRUSTED TELEMETRY SNAPSHOT]",
                "z".repeat(7_000)
            );
            let reply = conversation.send(question).await.unwrap();
            assert!(reply.text.starts_with("Box. "));
        }
        let requests = requests.lock().unwrap();
        let is_question =
            |message: &Value| message["role"] == "user" && message["content"][0]["type"] == "text";
        for (_, body) in requests.iter() {
            // Under the 100,000 bytes past which the server holds the allowance at the
            // long-context rate
            assert!(serde_json::to_vec(body).unwrap().len() <= 99_000);
            assert!(body.get("cache_control").is_none());
            let messages = body["messages"].as_array().unwrap();
            assert!(messages.len() <= 128);
            assert_eq!(messages[0]["role"], "user");
            let newest = messages.iter().rposition(is_question).unwrap();
            for (index, message) in messages.iter().enumerate() {
                let blocks = message["content"].as_array().unwrap();
                if is_question(message) {
                    // Only the newest question has its snapshot, and the breakpoint
                    assert_eq!(blocks.len(), if index == newest { 2 } else { 1 });
                    assert_eq!(blocks[0].get("cache_control").is_some(), index == newest);
                }
                for block in blocks.iter().filter(|b| b["type"] == "tool_result") {
                    let live = block["content"].as_str().unwrap().starts_with('y');
                    assert_eq!(live, index > newest, "{block}");
                }
            }
        }
        // No trim in the first 10 questions, and a trim after them still keeps several
        // exchanges: never only the newest
        for (index, &first) in firsts.iter().enumerate() {
            let messages = requests[first].1["messages"].as_array().unwrap();
            let questions = messages.iter().filter(|m| is_question(m)).count();
            match index < 10 {
                true => assert_eq!(questions, index + 1, "question {index}"),
                false => assert!(questions > 5, "question {index}: {questions}"),
            }
        }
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
            answer(),
            answer(),
            (200, json!({"ok": true}).to_string()),
            lease_body("second"),
            answer(),
        ])
        .await;
        let account = signed_in(url, "access-1");
        let mut conversation = conversation(&account, Tools::default());
        conversation.set_game_session(&game("track|race|1"));
        conversation.send("Pit?".into()).await.unwrap();
        conversation.send("Now?".into()).await.unwrap();
        conversation.set_game_session(&game("track|race|2"));
        received(&requests, 4).await;
        conversation.send("Pit?".into()).await.unwrap();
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
                answer()
            };
            let (url, requests) = mock(vec![
                lease_body("old"),
                cloud_error(409, "invalid_session"),
                lease_body("new"),
                last,
            ])
            .await;
            let account = signed_in(url, "access-1");
            let mut conversation = conversation(&account, Tools::default());
            conversation.set_game_session(&game("track|race|1"));
            assert_eq!(conversation.send("Pit?".into()).await.is_err(), fails_again);
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert_ne!(
                requests[0].1["client_session_id"],
                requests[2].1["client_session_id"]
            );
            assert_eq!(requests[1].1["session_id"], "old");
            assert_eq!(requests[3].1["session_id"], "new");
            assert_eq!(requests[1].1["messages"], requests[3].1["messages"]);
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
                responses.extend([answer(), answer()]);
            }
            let (url, requests) = mock(responses).await;
            let account = signed_in(url, "access-1");
            let mut conversation = conversation(&account, Tools::default());
            conversation.set_game_session(&game("track|race|1"));
            assert_eq!(conversation.send("Pit?".into()).await.is_err(), denied);
            if !denied {
                conversation.send("Now?".into()).await.unwrap();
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
            let account = signed_in(url, "access-1");
            let mut conversation = conversation(&account, Tools::default());
            let result =
                tokio::time::timeout(Duration::from_secs(1), conversation.send("Pit?".into()))
                    .await
                    .unwrap();
            assert!(result.is_err());
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn refreshes_rejected_chat_and_retries_the_same_request() {
        let (url, requests) = mock(vec![rejected(), (200, tokens().to_string()), answer()]).await;
        let account = signed_in(url, "access-old");
        let mut conversation = conversation(&account, Tools::default());
        let mut pieces = Vec::new();
        let reply = conversation
            .send_streaming("Pit?".into(), &mut |event| {
                if let Streamed::Text(piece) = event {
                    pieces.push(piece.to_owned())
                }
            })
            .await
            .unwrap();
        assert_eq!(reply.text, "Box.");
        assert_eq!(pieces, ["Box."]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].0.contains("authorization: bearer access-old"));
        assert!(requests[1].0.starts_with("post /api/desktop/auth/refresh "));
        assert_eq!(requests[1].1["refresh_token"], "refresh-old");
        assert!(requests[2].0.contains("authorization: bearer access-new"));
        assert_eq!(requests[0].1, requests[2].1);
        assert_eq!(requests[2].1["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn revoked_chat_signs_out_with_a_readable_error() {
        let (url, requests) = mock(vec![
            rejected(),
            (400, json!({"error": "invalid_grant"}).to_string()),
        ])
        .await;
        let account = signed_in(url, "access-old");
        let mut conversation = conversation(&account, Tools::default());
        let mut status = account.subscribe();
        let error = conversation.send("Pit?".into()).await.unwrap_err();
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
        let mut conversation = conversation(&account, Tools::default());
        let error = conversation.send("Pit?".into()).await.unwrap_err();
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
            answer(),
        ])
        .await;
        let account = signed_in(url, "access-old");
        let mut conversation = conversation(&account, Tools::default());
        let error = conversation.send("Pit?".into()).await.unwrap_err();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_session_ended"));
        let error = conversation.send("Pit?".into()).await.unwrap_err();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_unavailable"));
        assert_eq!(conversation.send("Pit?".into()).await.unwrap().text, "Box.");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[0].1, requests[4].1);
    }

    struct ExpireBearer {
        account: Account,
        expire: bool,
    }

    impl ToolHandler for ExpireBearer {
        type Input = Value;

        fn handle(
            &self,
            _: Value,
        ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
            let account = self.account.clone();
            let expire = self.expire;
            async move {
                if expire {
                    expire_access_token(&account).await;
                }
                Ok("Gap: 2s".into())
            }
        }
    }

    #[tokio::test]
    async fn renews_bearer_between_tool_requests_without_replaying_the_turn() {
        for expire in [true, false] {
            let thinking =
                json!({"type": "thinking", "thinking": "Gap first.", "signature": "signed"});
            let call = json!({
                "model": "claude-sonnet-5-5",
                "stop_reason": "tool_use",
                "content": [
                    thinking,
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "gap-1", "name": "gap", "input": {}},
                ],
            });
            let mut responses = vec![lease_body("tool-session"), (200, call.to_string())];
            if !expire {
                responses.push(rejected());
            }
            responses.extend([(200, tokens().to_string()), answer()]);
            let (url, requests) = mock(responses).await;
            let account = signed_in(url, "access-old");
            let mut tools = Tools::default();
            tools.insert(
                "gap",
                None,
                json!({"type": "object"}),
                ExpireBearer {
                    account: account.clone(),
                    expire,
                },
            );
            let mut conversation = conversation(&account, tools);
            conversation.set_game_session(&game("track|race|1"));
            let reply = conversation.send("Pit?".into()).await.unwrap();
            assert_eq!(reply.text, "Checking.\n\nBox.");
            let requests = requests.lock().unwrap();
            let last = requests.last().unwrap();
            for (_, body) in requests
                .iter()
                .filter(|(head, _)| head.starts_with("post /api/cloud/v1/messages "))
            {
                assert_eq!(body["session_id"], "tool-session");
            }
            assert!(last.0.contains("authorization: bearer access-new"));
            let messages = last.1["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 3);
            // The signed thinking goes back as received
            assert_eq!(messages[1]["content"][0], thinking);
            assert_eq!(messages[1]["content"][2]["id"], "gap-1");
            assert_eq!(messages[2]["content"][0]["tool_use_id"], "gap-1");
            assert_eq!(messages[2]["content"][0]["content"], "Gap: 2s");
            if !expire {
                assert_eq!(requests[2].1, last.1);
            }
        }
    }

    /// Pushes the pilot's next question into the slot when it's called.
    struct SteerOnCall(Steer);

    impl ToolHandler for SteerOnCall {
        type Input = Value;

        fn handle(
            &self,
            _: Value,
        ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
            self.0.push("And the rears?".into());
            async { Ok("Gap: 2s".into()) }
        }
    }

    #[tokio::test]
    async fn steers_reach_the_conversation() {
        let call = json!({
            "model": "claude-sonnet-5-5",
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "gap-1", "name": "gap", "input": {}}],
        });
        let (url, requests) = mock(vec![(200, call.to_string()), answer()]).await;
        let account = signed_in(url, "access-1");
        let steer = Steer::default();
        let mut tools = Tools::default();
        tools.insert(
            "gap",
            None,
            json!({"type": "object"}),
            SteerOnCall(steer.clone()),
        );
        let mut conversation = conversation(&account, tools);
        conversation.set_steer(Some(steer));

        let (reply, events) = send_streaming_events(&mut conversation, "Pit?").await;
        assert_eq!(reply.unwrap().text, "Box.");
        // It's told it took the question, once the tool ran
        let called = vec!["gap {}".to_owned()];
        assert_eq!(events, [Err(called), Err(vec![]), Ok("Box.".to_owned())]);
        let requests = requests.lock().unwrap();
        let content = &requests[1].1["messages"][2]["content"];
        assert_eq!(content[1]["text"], steer_text(&["And the rears?".into()]));
    }

    #[tokio::test]
    async fn never_retries_a_failed_stream_after_emitting_text() {
        let events = [
            json!({"type": "message_start", "message": {"model": "claude-sonnet-5-5", "content": []}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Box."}}),
        ]
        .iter()
        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
        .collect::<String>();
        let (url, requests) = mock(vec![(200, events)]).await;
        let account = signed_in(url, "access-old");
        let mut conversation = conversation(&account, Tools::default());
        let mut text = String::new();
        assert!(
            conversation
                .send_streaming("Pit?".into(), &mut |event| {
                    if let Streamed::Text(piece) = event {
                        text.push_str(piece)
                    }
                })
                .await
                .is_err()
        );
        assert_eq!(text, "Box.");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    fn idempotency_key(head: &str) -> &str {
        head.lines()
            .find_map(|line| line.strip_prefix("idempotency-key:"))
            .map(str::trim)
            .expect("an idempotency key")
    }

    #[tokio::test]
    async fn sends_nothing_for_a_router() {
        let (url, requests) = mock(vec![answer()]).await;
        let account = signed_in(url, "access-1");
        let mut conversation = conversation(&account, Tools::default());
        conversation.send("Pit?".into()).await.unwrap();
        let requests = requests.lock().unwrap();
        let (_, body) = &requests[0];
        assert!(body.get("routing_turn").is_none());
        assert!(body.get("routing_context").is_none());
    }

    #[tokio::test]
    async fn a_lost_answer_is_asked_for_again_under_a_new_id() {
        let (url, requests) = mock(vec![cloud_error(409, "duplicate_request"), answer()]).await;
        let account = signed_in(url, "access-1");
        let mut first = conversation(&account, Tools::default());
        assert_eq!(first.send("Pit?".into()).await.unwrap().text, "Box.");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_ne!(
            idempotency_key(&requests[0].0),
            idempotency_key(&requests[1].0)
        );
        assert_eq!(requests[0].1["messages"], requests[1].1["messages"]);

        // Once: a server that keeps saying so isn't asked forever
        let (url, requests) = mock(vec![
            cloud_error(409, "duplicate_request"),
            cloud_error(409, "duplicate_request"),
        ])
        .await;
        let account = signed_in(url, "access-1");
        let mut conversation = conversation(&account, Tools::default());
        assert!(conversation.send("Pit?".into()).await.is_err());
        assert!(requests.lock().unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn every_inference_has_its_own_request_id() {
        for status in [503, 429] {
            let (url, requests) = mock_headers(
                vec![
                    cloud_error(status, "temporarily_unavailable"),
                    cloud_error(status, "temporarily_unavailable"),
                    answer(),
                ],
                "x-should-retry: true\r\nretry-after: 0\r\n",
            )
            .await;
            let account = signed_in(url, "access-1");
            let mut conversation = conversation(&account, Tools::default());
            assert_eq!(conversation.send("Pit?".into()).await.unwrap().text, "Box.");
            let requests = requests.lock().unwrap();
            let keys = requests
                .iter()
                .map(|(head, _)| idempotency_key(head))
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

    #[test]
    fn needs_a_signed_in_account() {
        let error = Conversation::new(
            None,
            Arc::default(),
            Tools::default(),
            reqwest::Client::new(),
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), t!("provider.bono_cloud_sign_in"));
    }
}
