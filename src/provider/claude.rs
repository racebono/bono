//! Claude, through the Claude API.

use super::{ModelOption, Reply, StopReason, Streamed, TurnRequest, Usage, text::TextSink};
use crate::{
    config::{ClaudeCacheTtl, ClaudeConfig},
    engineer::answer::transcript::Role,
};
use anyhow::{Context, bail};
use bono_i18n::t;
use futures::future::{BoxFuture, join_all};
use reqwest::{
    RequestBuilder, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    env::VarError,
    fmt::{self, Display, Formatter},
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

/// Where the Claude API is.
const BASE_URL: &str = "https://api.anthropic.com";

/// The models the Claude API offers, newest first, asked with `config`'s credentials (or the
/// defaults, `ANTHROPIC_API_KEY`...).
pub async fn models(
    config: &ClaudeConfig,
    client: &reqwest::Client,
) -> anyhow::Result<Vec<ModelOption>> {
    let headers = headers(
        config.api_key().clone(),
        config.workspace_id().clone(),
        String::new(),
    )?;
    list_models(
        client,
        BASE_URL,
        &headers,
        None,
        t!("provider.claude_unreachable"),
    )
    .await
}

/// The models the API at `base_url` offers, newest first, asked with `headers` (and `bearer`, if
/// any). `unreachable` explains a request that never got an answer.
pub(super) async fn list_models(
    client: &reqwest::Client,
    base_url: &str,
    headers: &HeaderMap,
    bearer: Option<&str>,
    unreachable: &'static str,
) -> anyhow::Result<Vec<ModelOption>> {
    #[derive(Deserialize)]
    struct Page {
        data: Vec<Entry>,
        #[serde(default)]
        has_more: bool,
        #[serde(default)]
        last_id: Option<String>,
    }

    #[derive(Deserialize)]
    struct Entry {
        id: String,
    }

    let mut models = Vec::new();
    let mut after = None::<String>;
    loop {
        let mut url = format!("{base_url}/v1/models?limit=1000");
        if let Some(after) = &after {
            url.push_str("&after_id=");
            url.push_str(after);
        }

        let mut request = client
            .get(url)
            .headers(headers.clone())
            .timeout(Duration::from_secs(30));
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        let resp = request.send().await.context(unreachable)?;
        if !resp.status().is_success() {
            return Err(ApiError::read(resp).await.into());
        }

        let page = resp
            .json::<Page>()
            .await
            .context("Claude sent a list of models that couldn't be read")?;
        models.extend(page.data.into_iter().map(|entry| ModelOption {
            name: entry.id,
            size: None,
            efforts: None,
        }));
        match (page.has_more, page.last_id) {
            (true, Some(last)) => after = Some(last),
            _ => return Ok(models),
        }
    }
}

/// Whether there are credentials for the API: `config`'s key, `ANTHROPIC_API_KEY`, or
/// `ANTHROPIC_AUTH_TOKEN`.
pub fn has_credentials(config: &ClaudeConfig) -> bool {
    config.api_key().is_some()
        || ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
            .iter()
            .any(|var| std::env::var_os(var).is_some())
}

/// The API's headers: the credentials (`api_key`, or else `ANTHROPIC_API_KEY`, then
/// `ANTHROPIC_AUTH_TOKEN` as a bearer token), the workspace (or `ANTHROPIC_WORKSPACE_ID`), and
/// the `betas` (comma-separated).
fn headers(
    api_key: Option<String>,
    workspace_id: Option<String>,
    mut betas: String,
) -> anyhow::Result<HeaderMap> {
    let (api_key, use_bearer) = match api_key {
        Some(api_key) => (api_key, false),
        None => match std::env::var("ANTHROPIC_API_KEY") {
            Ok(api_key) => (api_key, false),
            Err(VarError::NotPresent) => match std::env::var("ANTHROPIC_AUTH_TOKEN") {
                Ok(auth_token) => (auth_token, true),
                Err(VarError::NotPresent) => bail!(t!("provider.no_claude_credentials")),
                Err(VarError::NotUnicode(s)) => {
                    bail!("environment variable was not valid unicode: {:?}", s)
                }
            },
            Err(VarError::NotUnicode(s)) => {
                bail!("environment variable was not valid unicode: {:?}", s)
            }
        },
    };

    let workspace_id = match workspace_id {
        Some(workspace_id) => Some(workspace_id),
        None => match std::env::var("ANTHROPIC_WORKSPACE_ID") {
            Ok(workspace_id) => Some(workspace_id),
            Err(VarError::NotPresent) => None,
            Err(VarError::NotUnicode(s)) => {
                bail!("environment variable was not valid unicode: {:?}", s)
            }
        },
    };

    const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");
    const ANTHROPIC_WORKSPACE_ID: HeaderName = HeaderName::from_static("anthropic-workspace-id");

    if use_bearer {
        if !betas.is_empty() {
            betas.push(',');
        }
        betas.push_str("oauth-2025-04-20");
    }

    let mut headers = api_headers(&betas)?;
    if use_bearer {
        let bearer = format!("Bearer {api_key}");
        headers.insert(AUTHORIZATION, HeaderValue::from_str(&bearer)?);
    } else {
        headers.insert(X_API_KEY, HeaderValue::from_str(&api_key)?);
    }

    if let Some(workspace_id) = workspace_id {
        headers.insert(
            ANTHROPIC_WORKSPACE_ID,
            HeaderValue::from_str(&workspace_id)?,
        );
    }
    Ok(headers)
}

/// The API's headers without credentials: the version, and the `betas` (comma-separated).
pub(super) fn api_headers(betas: &str) -> anyhow::Result<HeaderMap> {
    const ANTHROPIC_BETA: HeaderName = HeaderName::from_static("anthropic-beta");
    const ANTHROPIC_VERSION: HeaderName = HeaderName::from_static("anthropic-version");
    const ANTHROPIC_VERSION_VALUE: HeaderValue = HeaderValue::from_static("2023-06-01");

    let mut headers = HeaderMap::new();
    headers.insert(ANTHROPIC_VERSION, ANTHROPIC_VERSION_VALUE);
    if !betas.is_empty() {
        headers.insert(ANTHROPIC_BETA, HeaderValue::from_str(betas)?);
    }
    Ok(headers)
}

/// Credentials that expire, sent as a bearer token in place of an API key (Bono Cloud's).
pub(super) trait BearerSource: Send + Sync {
    /// The token for the next request, or a new one in place of `rejected`.
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, anyhow::Result<String>>;
}

/// A session lease the requests draw on, sent as their `session_id` (Bono Cloud's): the server
/// answers `409 invalid_session` once it's no longer valid.
pub(super) trait LeaseSource: Send + Sync {
    /// The lease for the next request (`None`: it's sent without one), or another in place of
    /// `rejected`, which the server said is no longer valid.
    fn lease<'a>(
        &'a self,
        rejected: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>>;
}

/// The longest `Retry-After` waited for: past it, the request is given up on.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// One request's tries so far (see [`send`]), kept across the retries of a response that failed
/// midway, which count against the same limit.
pub(crate) struct Attempts {
    attempt: u32,
    max_retries: u32,
    /// The token the server rejected: a new one is asked for in its place, once per request
    rejected: Option<String>,
    /// The lease the server said is no longer valid, until a new one is asked for, and whether
    /// one was (once per request)
    invalid_lease: Option<String>,
    released: bool,
    /// Transport retries keep the identity because the inference may still be running.
    /// Retrying a server error starts a new inference: Cloud retains failed request IDs.
    request_id: Option<String>,
    /// Whether the server already said it has this ID (once per request)
    duplicate: bool,
}

impl Attempts {
    /// Up to `max_retries` retries, each inference with its own ID if `request_ids`.
    pub(super) fn new(max_retries: u32, request_ids: bool) -> Self {
        Self {
            attempt: 0,
            max_retries,
            rejected: None,
            invalid_lease: None,
            released: false,
            request_id: request_ids.then(new_request_id),
            duplicate: false,
        }
    }

    /// Whether a retry is left.
    pub(crate) fn left(&self) -> bool {
        self.attempt < self.max_retries
    }

    /// Waits `wait` (a backoff without one) before retrying, as a new inference.
    pub(crate) async fn retry(&mut self, wait: Option<Duration>) {
        if self.request_id.is_some() {
            self.request_id = Some(new_request_id());
        }
        tokio::time::sleep(wait.unwrap_or_else(|| backoff(self.attempt))).await;
        self.attempt += 1;
    }
}

/// Sends the request `request` builds (with the bearer token, the lease and the request ID, when
/// there are) until the server takes it, and returns its response, the body unread. A rejected
/// token is replaced once, and a lease the server says is no longer valid (`409
/// invalid_session`); a request whose answer was lost (`409 duplicate_request`) goes once more
/// under a new ID; and failures are retried when the server says it can help (by default,
/// overloaded and transient ones), unless it asks for too long a wait. Any other response is an
/// [`ApiError`].
pub(super) async fn send(
    attempts: &mut Attempts,
    bearer_source: Option<&dyn BearerSource>,
    lease_source: Option<&dyn LeaseSource>,
    request: impl Fn(Option<&str>, Option<&str>, Option<&str>) -> RequestBuilder,
) -> anyhow::Result<(reqwest::Response, RequestTiming)> {
    const RETRY_AFTER: HeaderName = HeaderName::from_static("retry-after");
    const SHOULD_RETRY: HeaderName = HeaderName::from_static("x-should-retry");

    loop {
        let bearer = match bearer_source {
            Some(source) => Some(source.token(attempts.rejected.as_deref()).await?),
            None => None,
        };
        let lease = match lease_source {
            Some(source) => source.lease(attempts.invalid_lease.take().as_deref()).await?,
            None => None,
        };
        let request_id = attempts.request_id.as_deref();
        let mut timing = RequestTiming::new(request_id);
        let resp = request(bearer.as_deref(), lease.as_deref(), request_id)
            .send()
            .await;
        if resp.is_err() {
            timing.log("no response");
        }
        let resp = match resp {
            Ok(resp) => resp,
            // The request may never have reached the API: worth another try
            Err(e) if attempts.left() && (e.is_connect() || e.is_timeout() || e.is_request()) => {
                log::warn!("Claude request failed, retrying: {e}");
                tokio::time::sleep(backoff(attempts.attempt)).await;
                attempts.attempt += 1;
                continue;
            }
            Err(e) => return Err(e).context("Claude request failed"),
        };

        timing.response(&resp);
        let status = resp.status();
        // The token expired: a new one, once, for the same request
        if status == StatusCode::UNAUTHORIZED && attempts.rejected.is_none() && bearer.is_some() {
            timing.log(format_args!("failed with {status}"));
            attempts.rejected = bearer;
            continue;
        }

        if status.is_success() {
            return Ok((resp, timing));
        }

        // The API says whether retrying can help; without it, overloaded and transient errors
        let retryable = match resp.headers().get(SHOULD_RETRY).map(HeaderValue::as_bytes) {
            Some(b"true") => true,
            Some(b"false") => false,
            _ => {
                status.is_server_error()
                    || matches!(
                        status,
                        StatusCode::REQUEST_TIMEOUT
                            | StatusCode::CONFLICT
                            | StatusCode::TOO_MANY_REQUESTS
                    )
            }
        };
        let retry_after = resp.headers().get(RETRY_AFTER).and_then(parse_retry_after);
        let error = ApiError::read(resp).await;
        timing.log(format_args!("failed with {status}"));

        // The lease ended, expired, or its week reset: a new one (or none), once, for the same
        // request
        if status == StatusCode::CONFLICT && error.code.as_deref() == Some("invalid_session") {
            if !attempts.released
                && let Some(lease) = lease
            {
                log::info!("Cloud session lease {lease} is no longer valid: starting another");
                attempts.invalid_lease = Some(lease);
                attempts.released = true;
                continue;
            }
            return Err(error.into());
        }

        // A connection was lost after the server took the request, and it can't replay the
        // answer: only a new inference gets one, or the pilot's question goes unanswered
        if status == StatusCode::CONFLICT
            && attempts.request_id.is_some()
            && !attempts.duplicate
            && error.code.as_deref() == Some("duplicate_request")
        {
            log::warn!("The answer to a request was lost, asking again: {error}");
            attempts.duplicate = true;
            attempts.request_id = Some(new_request_id());
            continue;
        }

        // A wait that long would hold the pilot's question up: given up on instead
        if !retryable || !attempts.left() || retry_after.is_some_and(|wait| wait > MAX_RETRY_WAIT)
        {
            return Err(error.into());
        }

        log::warn!("{error}, retrying");
        attempts.retry(retry_after).await;
    }
}

/// A stateless single-turn Claude client for BYOK Easy turns and commentary.
pub struct Client {
    client: reqwest::Client,
    base_url: String,
    headers: HeaderMap,
    model: String,
    effort: String,
    cache_ttl: ClaudeCacheTtl,
    max_tokens: NonZeroU32,
    timeout: Duration,
}

impl Client {
    pub fn new(config: &ClaudeConfig, client: reqwest::Client) -> anyhow::Result<Self> {
        let headers = headers(
            config.api_key().clone(),
            config.workspace_id().clone(),
            String::from("server-side-fallback-2026-07-01"),
        )?;
        Ok(Self {
            client,
            base_url: BASE_URL.into(),
            headers,
            model: config.model().clone(),
            effort: config.effort().clone(),
            cache_ttl: *config.cache_ttl(),
            max_tokens: *config.max_tokens(),
            timeout: Duration::from_mins(10),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Runs one stateless turn (up to `req.max_tool_rounds` tool rounds plus a final tool-less
    /// round). Only `system[0]` carries a cache breakpoint (`tools` + `system`); `tool_defs` are
    /// kept even when `max_tool_rounds == 0` with `tool_choice: {"type": "none"}` so commentary
    /// shares Q&A's prompt cache.
    pub async fn run_turn(
        &self,
        req: TurnRequest<'_>,
        on_event: &mut (dyn FnMut(Streamed<'_>) + Send),
    ) -> anyhow::Result<Reply> {
        let ttl = Some(self.cache_ttl.as_str());
        let system = match req.system.trim().is_empty() {
            true => Vec::new(),
            false => vec![RequestSystemBlock {
                r#type: "text",
                text: req.system,
                cache_control: RequestCacheControl {
                    r#type: "ephemeral",
                    ttl,
                },
            }],
        };
        let tools = req
            .tool_defs
            .iter()
            .map(|tool| RequestTool {
                name: tool.name.clone(),
                description: Some(tool.description.clone()),
                input_schema: tool.input_schema.clone(),
            })
            .collect::<Vec<_>>();
        let messages = req
            .messages
            .iter()
            .map(|entry| RequestMessage {
                role: match entry.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                },
                content: serde_json::Value::String(entry.text.clone()),
            })
            .collect::<Vec<_>>();
        let mut body = RequestBody {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            stream: true,
            fallbacks: "default",
            output_config: RequestOutputConfig {
                effort: self.effort.clone(),
            },
            system,
            messages,
            tools,
            tool_choice: None,
        };
        let mut sink = TextSink::new(on_event);
        let mut turn_usage = Usage::default();

        for round in 0..=req.max_tool_rounds {
            let last = round == req.max_tool_rounds;
            body.tool_choice = (last && !body.tools.is_empty())
                .then(|| serde_json::json!({"type": "none"}));
            let mut response = self.post(&body, req.max_retries, &mut sink).await?;
            let model = response.model.unwrap_or_else(|| body.model.clone());
            turn_usage += response.usage.total();
            drop_declined(&mut response.content);

            let calls = response
                .content
                .iter()
                .filter(|block| block["type"] == "tool_use")
                .cloned()
                .collect::<Vec<_>>();
            let stop = match response.stop_reason.as_deref() {
                Some("tool_use") if !calls.is_empty() => None,
                Some("tool_use") => bail!("Claude stopped for tool calls, but made none"),
                Some("end_turn") => Some(StopReason::EndTurn),
                Some("stop_sequence") => Some(StopReason::StopSequence),
                Some("max_tokens") => Some(StopReason::MaxTokens),
                Some("model_context_window_exceeded") => Some(StopReason::ContextWindowExceeded),
                Some("refusal") => Some(StopReason::Refusal),
                other => bail!("Unexpected stop reason from Claude: {other:?}"),
            };
            if let Some(stop) = stop {
                return Ok(Reply {
                    text: std::mem::take(&mut sink.text),
                    stop,
                    usage: turn_usage,
                    model,
                });
            }
            if last {
                log::warn!("Claude called tools on its final tool-less round: they don't run");
                return Ok(Reply {
                    text: std::mem::take(&mut sink.text),
                    stop: StopReason::EndTurn,
                    usage: turn_usage,
                    model,
                });
            }

            if !response.content.is_empty() {
                body.messages.push(RequestMessage {
                    role: "assistant",
                    content: serde_json::Value::Array(response.content),
                });
            }
            let called = calls
                .iter()
                .map(|call| (call["name"].as_str().unwrap_or_default(), &call["input"]))
                .collect::<Vec<_>>();
            sink.before_tools(&called);
            let results = join_all(calls.iter().map(|call| {
                let name = call.get("name").and_then(serde_json::Value::as_str);
                let input = call.get("input");
                let handled = name
                    .zip(input)
                    .map(|(name, input)| req.tools.handle(name, input));
                let tool_use_id = call["id"].clone();
                async move {
                    let (content, is_error) = match handled {
                        Some(handled) => match handled.await {
                            Ok(content) => (content, false),
                            Err(e) => (format!("{e:#}"), true),
                        },
                        None => ("Invalid tool call request".into(), true),
                    };
                    ResultBody {
                        r#type: "tool_result",
                        tool_use_id,
                        content,
                        is_error,
                    }
                }
            }))
            .await;
            body.messages.push(RequestMessage {
                role: "user",
                content: tool_results(&results, req.tool_result_note)?,
            });
        }
        unreachable!("loop returns on final round")
    }

    async fn post(
        &self,
        body: &RequestBody,
        max_retries: u32,
        sink: &mut TextSink<'_>,
    ) -> anyhow::Result<ResponseBody> {
        let mut attempts = Attempts::new(max_retries, false);
        let url = format!("{}/v1/messages", self.base_url);
        loop {
            sink.start_response();
            let (resp, mut timing) = send(&mut attempts, None, None, |_, _, _| {
                self.client
                    .post(&url)
                    .headers(self.headers.clone())
                    .timeout(self.timeout)
                    .json(body)
            })
            .await?;
            let said = sink.text.len();
            let parsed = read_response(resp, sink).await;
            match &parsed {
                Ok(parsed) => timing.log(format_args!("stopped by {:?}", parsed.stop_reason)),
                Err(_) => timing.log("failed midway"),
            }
            match parsed {
                Ok(parsed) => return Ok(parsed),
                Err(e)
                    if attempts.left()
                        && sink.text.len() == said
                        && retryable_stream_error(&e) =>
                {
                    log::warn!("Claude's response failed midway, retrying: {e:#}");
                    attempts.retry(None).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Tokens billed, by kind, as the API counts them.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct Tokens {
    #[serde(default, deserialize_with = "null_as_default")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_creation_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_read_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    output_tokens: u64,
}

impl From<Tokens> for Usage {
    fn from(tokens: Tokens) -> Self {
        Self {
            input_tokens: tokens.input_tokens,
            cache_write_tokens: tokens.cache_creation_input_tokens,
            cache_read_tokens: tokens.cache_read_input_tokens,
            output_tokens: tokens.output_tokens,
        }
    }
}

/// Streamed counts can be `null` (e.g. the cache's, before they're known).
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// The content of the message carrying `results` back, with an optional trailing `note`
/// (e.g. reply language): the API takes text in that message once every tool result is in.
fn tool_results(results: &[ResultBody], note: Option<&str>) -> anyhow::Result<serde_json::Value> {
    let mut content = serde_json::to_value(results)?;
    if let (Some(blocks), Some(text)) = (content.as_array_mut(), note) {
        blocks.push(serde_json::json!({"type": "text", "text": text}));
    }
    Ok(content)
}

/// An error the API answered with.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    /// e.g. `invalid_request_error`, `authentication_error`, `overloaded_error`
    pub r#type: Option<String>,
    /// What exactly went wrong, from APIs that say (Bono Cloud's), e.g. `invalid_session`
    pub code: Option<String>,
    pub message: Option<String>,
    pub request_id: Option<String>,
}

impl ApiError {
    pub(crate) async fn read(resp: reqwest::Response) -> Self {
        const REQUEST_ID: HeaderName = HeaderName::from_static("request-id");

        #[derive(Deserialize)]
        struct Body {
            error: Detail,
        }

        #[derive(Deserialize)]
        struct Detail {
            r#type: Option<String>,
            #[serde(default)]
            code: Option<String>,
            message: Option<String>,
        }

        let status = resp.status();
        let request_id = resp
            .headers()
            .get(REQUEST_ID)
            .and_then(|id| id.to_str().ok())
            .map(str::to_owned);

        let body = resp.text().await.unwrap_or_default();
        let (r#type, code, message) = match serde_json::from_str::<Body>(&body) {
            Ok(body) => (body.error.r#type, body.error.code, body.error.message),
            Err(_) => (
                None,
                None,
                Some(body).filter(|body| !body.trim().is_empty()),
            ),
        };

        Self {
            status,
            r#type,
            code,
            message,
            request_id,
        }
    }

    /// An `error` event in a streamed response, which arrives after the 200: the status is the
    /// one the error has when it's answered straight away.
    fn from_event(error: &serde_json::Value) -> Self {
        let r#type = error["type"].as_str().map(str::to_owned);
        let status = match r#type.as_deref() {
            Some("invalid_request_error") => StatusCode::BAD_REQUEST,
            Some("authentication_error") => StatusCode::UNAUTHORIZED,
            Some("billing_error") => StatusCode::PAYMENT_REQUIRED,
            Some("permission_error") => StatusCode::FORBIDDEN,
            Some("not_found_error") => StatusCode::NOT_FOUND,
            Some("request_too_large") => StatusCode::PAYLOAD_TOO_LARGE,
            Some("rate_limit_error") => StatusCode::TOO_MANY_REQUESTS,
            Some("timeout_error") => StatusCode::GATEWAY_TIMEOUT,
            Some("overloaded_error") => StatusCode::from_u16(529).unwrap(),
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };

        Self {
            status,
            r#type,
            code: error["code"].as_str().map(str::to_owned),
            message: error["message"].as_str().map(str::to_owned),
            request_id: None,
        }
    }
}

impl Display for ApiError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "Claude API error {}", self.status)?;
        if let Some(r#type) = &self.r#type {
            write!(f, " ({type})")?;
        }
        if let Some(message) = &self.message {
            write!(f, ": {message}")?;
        }
        if let Some(request_id) = &self.request_id {
            write!(f, " [request {request_id}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

/// A new `Idempotency-Key`, for one inference.
fn new_request_id() -> String {
    format!("req-{:032x}", rand::random::<u128>())
}

#[derive(Serialize)]
struct RequestBody {
    model: String,
    max_tokens: NonZeroU32,
    /// Always: answers are spoken as they're written, and long requests don't time out
    stream: bool,
    /// Retries refusals on Anthropic's recommended model for the refusal's category (needs the
    /// `server-side-fallback-2026-07-01` beta)
    fallbacks: &'static str,
    output_config: RequestOutputConfig,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<RequestSystemBlock>,
    messages: Vec<RequestMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<RequestTool>,
    /// `{"type": "none"}` on the final tool-less round or zero-round commentary turns so tools
    /// stay in the cached prefix without being invoked.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct RequestSystemBlock {
    r#type: &'static str,
    text: Arc<str>,
    cache_control: RequestCacheControl,
}

#[derive(Clone, Serialize)]
struct RequestMessage {
    role: &'static str,
    content: serde_json::Value,
}

#[derive(Serialize)]
struct RequestTool {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "serde_json::Value::is_null")]
    input_schema: serde_json::Value,
}

#[derive(Serialize)]
struct RequestOutputConfig {
    effort: String,
}

#[derive(Serialize)]
struct RequestCacheControl {
    r#type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

#[derive(Deserialize)]
struct ResponseBody {
    #[serde(default)]
    model: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    usage: ResponseUsage,
    #[serde(default)]
    stop_reason: Option<String>,
    /// Kept as raw JSON so it can be sent back unchanged (thinking blocks carry signatures)
    #[serde(default)]
    content: Vec<serde_json::Value>,
}

#[derive(Default, Deserialize)]
struct ResponseUsage {
    #[serde(flatten)]
    usage: Tokens,
    /// Present when the request ran server-side steps, each billed apart: the top-level counts are
    /// then only part of it
    #[serde(default, deserialize_with = "null_as_default")]
    iterations: Vec<Tokens>,
}

impl ResponseUsage {
    fn total(&self) -> Usage {
        match self.iterations.is_empty() {
            true => self.usage.into(),
            false => self
                .iterations
                .iter()
                .fold(Usage::default(), |mut total, usage| {
                    total += Usage::from(*usage);
                    total
                }),
        }
    }
}

#[derive(Serialize)]
struct ResultBody {
    r#type: &'static str,
    tool_use_id: serde_json::Value,
    content: String,
    is_error: bool,
}

/// A content block starts: a `fallback` block marks where a model declined midway, and the
/// fallback model's text carries on from the declined one's.
fn start_block(sink: &mut TextSink<'_>, block: &serde_json::Value) {
    sink.end_block();
    if block["type"] == "fallback" {
        sink.carry_on();
    }
}

/// How long a request took, and what the server says it spent the time on: logged next to the
/// request's ID, which finds it on the server's side too. Dropped before being logged, the request
/// was cancelled: the pilot moved on while it was running.
pub(super) struct RequestTiming {
    sent: Instant,
    id: Option<String>,
    headers: Option<Duration>,
    server: Option<String>,
    logged: bool,
}

impl RequestTiming {
    /// `id`: the ID it's sent with, if any, until the response says its own.
    fn new(id: Option<&str>) -> Self {
        Self {
            sent: Instant::now(),
            id: id.map(str::to_owned),
            headers: None,
            server: None,
            logged: false,
        }
    }

    /// The response's headers arrived.
    fn response(&mut self, resp: &reqwest::Response) {
        self.headers = Some(self.sent.elapsed());
        let id = resp.headers().get("request-id");
        if let Some(id) = id.and_then(|id| id.to_str().ok()) {
            self.id = Some(id.to_owned());
        }
        self.server = server_timing(resp.headers());
    }

    /// `outcome`: how the request ended.
    pub(super) fn log(&mut self, outcome: impl Display) {
        self.logged = true;
        log::debug!(
            "Request {}: {}, done in {:?}, {outcome}; server: {}",
            self.id.as_deref().unwrap_or("without an ID"),
            self.headers.map_or_else(
                || "no headers".to_owned(),
                |headers| format!("headers in {headers:?}"),
            ),
            self.sent.elapsed(),
            self.server.as_deref().unwrap_or("no timing"),
        );
    }
}

impl Drop for RequestTiming {
    fn drop(&mut self) {
        if !self.logged {
            self.log("cancelled");
        }
    }
}

/// The server's `Server-Timing`, which it may split over several header fields.
fn server_timing(headers: &HeaderMap) -> Option<String> {
    let values = headers
        .get_all("server-timing")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(", "))
}

/// Reads a response, streamed or whole, handing its text to `sink`.
async fn read_response(
    mut resp: reqwest::Response,
    sink: &mut TextSink<'_>,
) -> anyhow::Result<ResponseBody> {
    let streamed = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));

    if !streamed {
        let body = resp
            .json::<ResponseBody>()
            .await
            .context("Claude sent a response that couldn't be read")?;
        for block in &body.content {
            start_block(sink, block);
            if block["type"] == "text"
                && let Some(text) = block["text"].as_str()
            {
                sink.push(text);
            }
            sink.end_block();
        }
        return Ok(body);
    }

    let mut events = ServerEvents::default();
    let mut message = MessageStream::default();
    let mut data = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context("Claude's response stream failed")?
    {
        events.feed(&chunk, &mut data);
        // Claude's data says what each event is, so their names aren't needed
        for event in data.drain(..) {
            message.event(&event.data, sink)?;
        }
        if message.done {
            break;
        }
    }

    return message.finish();
}

/// One server-sent event.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ServerEvent {
    /// Its `event:` name, empty without one
    pub name: String,
    pub data: String,
}

/// Splits a server-sent event stream into its events, however its bytes are split into chunks.
#[derive(Default)]
pub(crate) struct ServerEvents {
    /// The start of a line that's still coming
    line: Vec<u8>,
    /// The name of the event being read
    name: String,
    /// The data of the event being read
    data: String,
}

impl ServerEvents {
    /// Adds the stream's next `bytes`, and each event they complete to `events`.
    pub(crate) fn feed(&mut self, bytes: &[u8], events: &mut Vec<ServerEvent>) {
        self.line.extend_from_slice(bytes);

        let mut start = 0;
        while let Some(len) = self.line[start..].iter().position(|&b| b == b'\n') {
            let line = &self.line[start..start + len];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            start += len + 1;

            // A blank line ends the event
            if line.is_empty() {
                let name = std::mem::take(&mut self.name);
                if !self.data.is_empty() {
                    let data = std::mem::take(&mut self.data);
                    events.push(ServerEvent { name, data });
                }
                continue;
            }

            // Comments, `id:` and `retry:` aren't needed
            if let Some(value) = line.strip_prefix(b"data:") {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(&String::from_utf8_lossy(value));
            } else if let Some(value) = line.strip_prefix(b"event:") {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                self.name = String::from_utf8_lossy(value).into_owned();
            }
        }

        self.line.drain(..start);
    }
}

/// A message put together from its stream of events.
#[derive(Default)]
struct MessageStream {
    message: serde_json::Map<String, serde_json::Value>,
    blocks: Vec<serde_json::Value>,
    /// Each block's tool input so far, as JSON text
    inputs: Vec<String>,
    /// The message is complete
    done: bool,
}

impl MessageStream {
    fn event(&mut self, data: &str, sink: &mut TextSink<'_>) -> anyhow::Result<()> {
        use serde_json::Value;

        let mut event = serde_json::from_str::<Value>(data)
            .context("Claude sent a stream event that couldn't be read")?;

        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                if let Value::Object(message) = event["message"].take() {
                    self.message = message;
                }
            }
            "content_block_start" => {
                let index = block_index(&event)?;
                let block = event["content_block"].take();
                if self.blocks.len() <= index {
                    self.blocks.resize(index + 1, Value::Null);
                    self.inputs.resize(index + 1, String::new());
                }

                start_block(sink, &block);
                if block["type"] == "text"
                    && let Some(text) = block["text"].as_str()
                {
                    sink.push(text);
                }
                self.blocks[index] = block;
            }
            "content_block_delta" => {
                let index = block_index(&event)?;
                let Some(block) = self.blocks.get_mut(index).filter(|block| block.is_object())
                else {
                    bail!("Claude streamed a delta for a block it never started");
                };
                let Value::Object(delta) = event["delta"].take() else {
                    return Ok(());
                };

                // Each delta's field goes onto the block's field of the same name: `text`,
                // `thinking`, `signature`, a compaction's `content`... Tool inputs are JSON,
                // complete only at the block's end
                let is_text = block["type"] == "text";
                for (key, value) in delta {
                    match (key.as_str(), value) {
                        ("type", _) => {}
                        ("partial_json", Value::String(json)) => self.inputs[index].push_str(&json),
                        ("citation", citation) => match &mut block["citations"] {
                            Value::Array(citations) => citations.push(citation),
                            other => *other = Value::Array(vec![citation]),
                        },
                        (key, Value::String(piece)) => {
                            if is_text && key == "text" {
                                sink.push(&piece);
                            }
                            match &mut block[key] {
                                Value::String(field) => field.push_str(&piece),
                                other => *other = Value::String(piece),
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let index = block_index(&event)?;
                if let Some(json) = self.inputs.get_mut(index).filter(|json| !json.is_empty()) {
                    match serde_json::from_str::<Value>(json) {
                        Ok(input) => self.blocks[index]["input"] = input,
                        // Cut off (at `max_tokens`): the call won't run
                        Err(e) => {
                            log::warn!("Claude streamed a tool input that couldn't be read: {e}")
                        }
                    }
                    json.clear();
                }
                sink.end_block();
            }
            "message_delta" => {
                // The stop reason, and the like
                if let Value::Object(delta) = event["delta"].take() {
                    self.message.extend(delta);
                }
                // The counts so far, replacing the ones before
                if let Value::Object(usage) = event["usage"].take() {
                    let usage = usage.into_iter().filter(|(_, value)| !value.is_null());
                    match self
                        .message
                        .entry("usage")
                        .or_insert_with(|| Value::Object(Default::default()))
                    {
                        Value::Object(total) => total.extend(usage),
                        other => *other = Value::Object(usage.collect()),
                    }
                }
            }
            "message_stop" => self.done = true,
            "error" => return Err(ApiError::from_event(&event["error"]).into()),
            // `ping`, and event types added later, which the API asks clients to ignore
            _ => {}
        }

        Ok(())
    }

    fn finish(mut self) -> anyhow::Result<ResponseBody> {
        if !self.done {
            return Err(StreamEnded.into());
        }

        let blocks = self.blocks.into_iter().filter(|block| !block.is_null());
        self.message
            .insert("content".into(), serde_json::Value::Array(blocks.collect()));
        serde_json::from_value(serde_json::Value::Object(self.message))
            .context("Claude sent a response that couldn't be read")
    }
}

fn block_index(event: &serde_json::Value) -> anyhow::Result<usize> {
    event["index"]
        .as_u64()
        .and_then(|index| usize::try_from(index).ok())
        .context("Claude streamed a block event without an index")
}

#[derive(Debug)]
struct StreamEnded;

impl Display for StreamEnded {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("Claude's response stream ended before the message did")
    }
}

impl std::error::Error for StreamEnded {}

/// Whether a response that failed midway is worth asking for again.
fn retryable_stream_error(error: &anyhow::Error) -> bool {
    if let Some(error) = error.downcast_ref::<ApiError>() {
        return error.status.is_server_error()
            || matches!(
                error.status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            );
    }
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        return error.is_body() || error.is_decode() || error.is_timeout();
    }
    return error.is::<StreamEnded>();
}

/// When a model declined midway and a fallback model carried on (a `fallback` block marks
/// where), drops what the declined model started that can't go back in the history: its
/// thinking, its tool calls (which never run) and server tool calls without their results. Its
/// text stays: the fallback model carried on from it.
fn drop_declined(content: &mut Vec<serde_json::Value>) {
    let Some(boundary) = content
        .iter()
        .rposition(|block| block["type"] == "fallback")
    else {
        return;
    };

    let results = content
        .iter()
        .filter(|block| {
            block["type"]
                .as_str()
                .is_some_and(|r#type| r#type.ends_with("_tool_result"))
        })
        .filter_map(|block| block["tool_use_id"].as_str())
        .map(str::to_owned)
        .collect::<HashSet<_>>();

    let mut index = 0;
    content.retain(|block| {
        let keep = index >= boundary
            || match block["type"].as_str().unwrap_or_default() {
                "text" | "fallback" | "compaction" => true,
                "server_tool_use" | "mcp_tool_use" => {
                    block["id"].as_str().is_some_and(|id| results.contains(id))
                }
                r#type => r#type.ends_with("_tool_result"),
            };
        index += 1;
        keep
    });
}

/// 0.5s, 1s, 2s, ... with up to half of it added or taken away at random, so clients that failed
/// together don't all retry together.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(500)
        .saturating_mul(1 << attempt.min(16))
        .mul_f64(rand::random_range(0.5..1.5))
}

pub(crate) fn parse_retry_after(value: &HeaderValue) -> Option<Duration> {
    let value = value.to_str().ok()?.trim();

    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse::<u64>().ok()?));
    }

    let at = httpdate::parse_http_date(value).ok()?;
    return Some(
        at.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engineer::answer::{prompt::ToolDef, transcript::TranscriptEntry},
        provider::{ToolHandler, Tools, text::around_tools},
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    /// Answers each request with the next of `responses` (status, extra headers, body), and
    /// records the request bodies. Past the last one, accepts connections and never answers.
    async fn mock(responses: Vec<(u16, &'static str, Value)>) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();

        tokio::spawn(async move {
            let mut responses = responses.into_iter();
            let mut held = Vec::new();
            loop {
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
                recorded
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&buf[body_start..]).unwrap());

                let Some((status, headers, body)) = responses.next() else {
                    held.push(stream);
                    continue;
                };
                // A string is a stream of events (see `sse`)
                let (content_type, body) = match body {
                    Value::String(events) => ("text/event-stream", events),
                    body => ("application/json", body.to_string()),
                };
                let response = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: {content_type}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        (url, requests)
    }

    struct Lookup(Arc<AtomicUsize>);

    impl ToolHandler for Lookup {
        type Input = Value;

        fn handle(
            &self,
            input: Value,
        ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
            self.0.fetch_add(1, Ordering::Relaxed);
            async move { Ok(format!("looked up {}", input["what"])) }
        }
    }

    fn message(stop_reason: &str, content: Value) -> (u16, &'static str, Value) {
        (
            200,
            "",
            json!({"stop_reason": stop_reason, "content": content}),
        )
    }

    /// A streamed response: each event as the API sends it, with CRLF line ends.
    fn sse(events: Vec<Value>) -> (u16, &'static str, Value) {
        let events = events
            .into_iter()
            .map(|event| {
                format!(
                    "event: {}\r\ndata: {event}\r\n\r\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        (200, "", Value::String(events))
    }

    fn text_delta(index: usize, text: &str) -> Value {
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}})
    }

    fn block_start(index: usize, block: Value) -> Value {
        json!({"type": "content_block_start", "index": index, "content_block": block})
    }

    fn block_stop(index: usize) -> Value {
        json!({"type": "content_block_stop", "index": index})
    }

    fn message_start(model: &str) -> Value {
        json!({"type": "message_start", "message": {
            "model": model, "role": "assistant", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 10, "cache_creation_input_tokens": null, "cache_read_input_tokens": null, "output_tokens": 1}
        }})
    }

    fn message_end(stop_reason: &str, output_tokens: u64) -> [Value; 2] {
        [
            json!({"type": "message_delta", "delta": {"stop_reason": stop_reason, "stop_sequence": null}, "usage": {"output_tokens": output_tokens}}),
            json!({"type": "message_stop"}),
        ]
    }

    fn test_client(url: &str) -> Client {
        let mut cfg = ClaudeConfig::default();
        cfg.api_key.set(Some("test".into()));
        Client::new(&cfg, reqwest::Client::new())
            .unwrap()
            .with_base_url(url)
    }

    fn lookup_tools(calls: &Arc<AtomicUsize>) -> (Tools, Vec<ToolDef>) {
        let mut tools = Tools::default();
        let schema = json!({"type": "object"});
        tools.insert("lookup", Lookup(calls.clone()));
        let defs = vec![ToolDef {
            name: "lookup".into(),
            description: "Lookup".into(),
            input_schema: schema,
        }];
        (tools, defs)
    }

    async fn run_streaming(
        client: &Client,
        tools: &Tools,
        tool_defs: &[ToolDef],
        question: &str,
        note: Option<&str>,
    ) -> (anyhow::Result<Reply>, Vec<String>) {
        let messages = [TranscriptEntry {
            role: Role::User,
            text: question.into(),
        }];
        let mut pieces = Vec::new();
        let reply = timeout(
            Duration::from_secs(5),
            client.run_turn(
                TurnRequest {
                    system: "You are a race engineer.".into(),
                    messages: &messages,
                    tool_defs,
                    tools,
                    tool_result_note: note,
                    max_tool_rounds: 2,
                    max_retries: 2,
                },
                &mut |event| {
                    if let Streamed::Text(piece) = event {
                        pieces.push(piece.to_owned())
                    }
                },
            ),
        )
        .await
        .expect("timed out");
        (reply, pieces)
    }

    #[tokio::test]
    async fn streams_the_text_as_it_comes() {
        let mut first = vec![
            message_start("claude-sonnet-5-5"),
            json!({"type": "ping"}),
            block_start(
                0,
                json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Need the "}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "gap."}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
            block_stop(0),
            block_start(1, json!({"type": "text", "text": ""})),
            text_delta(1, "Checking"),
            text_delta(1, " the gap."),
            block_stop(1),
            block_start(
                2,
                json!({"type": "tool_use", "id": "t1", "name": "lookup", "input": {}}),
            ),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"what\": "}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "\"gap\"}"}}),
            block_stop(2),
        ];
        first.extend(message_end("tool_use", 20));

        let mut second = vec![
            message_start("claude-sonnet-5-5"),
            // Says nothing: left out
            block_start(0, json!({"type": "text", "text": ""})),
            text_delta(0, "\n"),
            block_stop(0),
            block_start(1, json!({"type": "text", "text": ""})),
            text_delta(1, " "),
            text_delta(1, "You are 2.1s"),
            text_delta(1, " ahead."),
            block_stop(1),
        ];
        second.extend(message_end("end_turn", 7));

        let (url, requests) = mock(vec![sse(first), sse(second)]).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let (reply, pieces) = run_streaming(&client, &tools, &defs, "What is the gap?", None).await;
        let reply = reply.unwrap();
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert_eq!(reply.text, "Checking the gap.\n\nYou are 2.1s ahead.");
        assert_eq!(pieces.concat(), reply.text);
        assert_eq!(pieces[0], "Checking");
        assert_eq!(reply.usage.input_tokens, 20);
        assert_eq!(reply.usage.output_tokens, 27);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let requests = requests.lock().unwrap();
        assert_eq!(requests[0]["stream"], true);
        // The streamed turn goes back whole: thinking with its signature, the tool input parsed
        let turn = &requests[1]["messages"][1]["content"];
        assert_eq!(turn[0]["thinking"], "Need the gap.");
        assert_eq!(turn[0]["signature"], "sig");
        assert_eq!(turn[1]["text"], "Checking the gap.");
        assert_eq!(turn[2]["input"], json!({"what": "gap"}));
        assert_eq!(
            requests[1]["messages"][2]["content"][0]["content"],
            "looked up \"gap\""
        );
    }

    #[tokio::test]
    async fn streams_tools_between_the_texts() {
        let mut first = vec![
            message_start("claude-sonnet-5-5"),
            block_start(0, json!({"type": "text", "text": ""})),
            text_delta(0, "Checking"),
            text_delta(0, " the gap."),
            block_stop(0),
            block_start(
                1,
                json!({"type": "tool_use", "id": "t1", "name": "lookup", "input": {}}),
            ),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
            block_stop(1),
        ];
        first.extend(message_end("tool_use", 20));
        let mut second = vec![
            message_start("claude-sonnet-5-5"),
            block_start(0, json!({"type": "text", "text": ""})),
            text_delta(0, "You are 2.1s"),
            text_delta(0, " ahead."),
            block_stop(0),
        ];
        second.extend(message_end("end_turn", 7));
        let (url, _) = mock(vec![sse(first), sse(second)]).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);
        let messages = [TranscriptEntry {
            role: Role::User,
            text: "What is the gap?".into(),
        }];
        let mut events = Vec::new();
        let reply = timeout(
            Duration::from_secs(5),
            client.run_turn(
                TurnRequest {
                    system: "You are a race engineer.".into(),
                    messages: &messages,
                    tool_defs: &defs,
                    tools: &tools,
                    tool_result_note: None,
                    max_tool_rounds: 2,
                    max_retries: 2,
                },
                &mut |event| {
                    events.push(match event {
                        Streamed::Text(piece) => Ok(piece.to_owned()),
                        Streamed::Tools(calls) => Err(calls
                            .iter()
                            .map(|(name, input)| format!("{name} {input}"))
                            .collect()),
                        Streamed::Unanswered => Err(Vec::new()),
                    });
                },
            ),
        )
        .await
        .expect("timed out")
        .unwrap();
        assert_eq!(
            around_tools(&events),
            (
                "Checking the gap.\n\n".into(),
                vec!["lookup {}".to_owned()],
                "You are 2.1s ahead.".into()
            )
        );
        assert_eq!(events.iter().flatten().cloned().collect::<String>(), reply.text);
    }

    #[tokio::test]
    async fn retries_streams_that_fail_before_saying_anything() {
        let (url, requests) = mock(vec![
            sse(vec![
                message_start("claude-sonnet-5-5"),
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
            ]),
            sse({
                let mut events = vec![
                    message_start("claude-sonnet-5-5"),
                    block_start(0, json!({"type": "text", "text": ""})),
                    text_delta(0, "Box this lap."),
                    block_stop(0),
                ];
                events.extend(message_end("end_turn", 5));
                events
            }),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let (reply, pieces) = run_streaming(&client, &tools, &defs, "Pit?", None).await;
        assert_eq!(reply.unwrap().text, "Box this lap.");
        assert_eq!(pieces, ["Box this lap."]);
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn doesnt_retry_streams_that_fail_midway() {
        let (url, requests) = mock(vec![sse(vec![
            message_start("claude-sonnet-5-5"),
            block_start(0, json!({"type": "text", "text": ""})),
            text_delta(0, "Box"),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        ])])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let (reply, pieces) = run_streaming(&client, &tools, &defs, "Pit?", None).await;
        let error = reply.unwrap_err();
        assert_eq!(
            error.downcast_ref::<ApiError>().unwrap().r#type.as_deref(),
            Some("overloaded_error")
        );
        assert_eq!(pieces, ["Box"]);
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fails_streams_that_end_early() {
        let (url, _) = mock(vec![
            sse(vec![message_start("claude-sonnet-5-5")]),
            sse(vec![message_start("claude-sonnet-5-5")]),
            sse(vec![message_start("claude-sonnet-5-5")]),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let (reply, _) = run_streaming(&client, &tools, &defs, "Pit?", None).await;
        assert!(reply.unwrap_err().is::<StreamEnded>());
    }

    /// Against the real API: needs `ANTHROPIC_API_KEY`.
    #[tokio::test]
    #[ignore]
    async fn lists_the_models() {
        let models = super::models(&ClaudeConfig::default(), &reqwest::Client::new())
            .await
            .unwrap();
        println!("{models:#?}");
        assert!(models.iter().any(|model| model.name.starts_with("claude-")));
    }

    #[tokio::test]
    async fn carries_on_after_a_midway_fallback() {
        let mut events = vec![
            message_start("claude-fable-5-1"),
            block_start(
                0,
                json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            block_stop(0),
            block_start(1, json!({"type": "text", "text": ""})),
            text_delta(1, "You are P3, the gap"),
            block_stop(1),
            block_start(
                2,
                json!({"type": "tool_use", "id": "t1", "name": "lookup", "input": {}}),
            ),
            block_stop(2),
            block_start(
                3,
                json!({"type": "fallback", "from": {"model": "claude-fable-5-1"}, "to": {"model": "claude-opus-5-5"}}),
            ),
            block_stop(3),
            block_start(4, json!({"type": "text", "text": ""})),
            text_delta(4, " behind is 2s."),
            block_stop(4),
        ];
        events.extend(message_end("end_turn", 9));

        let (url, _) = mock(vec![sse(events)]).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let (reply, _) = run_streaming(&client, &tools, &defs, "Gap?", None).await;
        let reply = reply.unwrap();
        // The fallback model carried on mid-sentence
        assert_eq!(reply.text, "You are P3, the gap behind is 2s.");
        // The declined model's tool call never runs
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn configured_cache_ttl_applies_to_system_breakpoint_only() {
        for (value, expected) in [(None, "1h"), (Some("5m"), "5m"), (Some("1h"), "1h")] {
            let mut json = json!({"api_key": "test-key"});
            if let Some(value) = value {
                json["cache_ttl"] = json!(value);
            }
            let config: ClaudeConfig = serde_json::from_value(json).unwrap();
            let (url, requests) = mock(vec![message(
                "end_turn",
                json!([{"type": "text", "text": "Box."}]),
            )])
            .await;
            let client = Client::new(&config, reqwest::Client::new())
                .unwrap()
                .with_base_url(url);
            let empty = Tools::default();
            run_streaming(&client, &empty, &[], "Pit?", None)
                .await
                .0
                .unwrap();
            let requests = requests.lock().unwrap();
            assert!(requests[0].get("cache_control").is_none());
            assert_eq!(
                requests[0]["system"][0]["cache_control"],
                json!({"type": "ephemeral", "ttl": expected})
            );
            let saved = serde_json::to_value(&config).unwrap();
            let restored: ClaudeConfig = serde_json::from_value(saved).unwrap();
            assert_eq!(restored.cache_ttl().as_str(), expected);
        }
        assert!(serde_json::from_value::<ClaudeConfig>(json!({"cache_ttl": "10m"})).is_err());
    }

    #[tokio::test]
    async fn runs_tool_calls_and_returns_the_text() {
        let (url, requests) = mock(vec![
            message(
                "tool_use",
                json!([
                    {"type": "text", "text": "Checking the gap."},
                    {"type": "tool_use", "id": "t1", "name": "lookup", "input": {"what": "gap"}}
                ]),
            ),
            message(
                "end_turn",
                json!([{"type": "text", "text": "You are 2.1s ahead."}]),
            ),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let reply = run_streaming(&client, &tools, &defs, "What is the gap?", None)
            .await
            .0
            .unwrap();
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert_eq!(reply.text, "Checking the gap.\n\nYou are 2.1s ahead.");
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let requests = requests.lock().unwrap();
        assert_eq!(requests[0]["system"][0]["text"], "You are a race engineer.");
        assert_eq!(
            requests[0]["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        for request in requests.iter() {
            assert!(request.get("cache_control").is_none());
        }
        let result = &requests[1]["messages"][2]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "t1");
        assert_eq!(result["content"], "looked up \"gap\"");
        assert_eq!(requests[0]["messages"][0]["content"], "What is the gap?");
    }

    #[tokio::test]
    async fn notes_come_last_after_tool_results() {
        let calls_two = json!([
            {"type": "tool_use", "id": "t1", "name": "lookup", "input": {"what": "gap"}},
            {"type": "tool_use", "id": "t2", "name": "lookup", "input": {"what": "fuel"}}
        ]);
        let (url, requests) = mock(vec![
            message("tool_use", calls_two),
            message("end_turn", json!([{"type": "text", "text": "Due decimi."}])),
            message(
                "tool_use",
                json!([{"type": "tool_use", "id": "t3", "name": "lookup", "input": {}}]),
            ),
            message("end_turn", json!([{"type": "text", "text": "Fine."}])),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let note = "[Reply in Italian, the pilot's language.]";
        run_streaming(&client, &tools, &defs, "Distacco?", Some(note))
            .await
            .0
            .unwrap();
        {
            let requests = requests.lock().unwrap();
            let content = &requests[1]["messages"][2]["content"];
            assert_eq!(content[0]["tool_use_id"], "t1");
            assert_eq!(content[1]["tool_use_id"], "t2");
            assert_eq!(content[2], json!({"type": "text", "text": note}));
            assert_eq!(content.as_array().unwrap().len(), 3);
        }

        // Without one, the results go alone
        run_streaming(&client, &tools, &defs, "And now?", None)
            .await
            .0
            .unwrap();
        let requests = requests.lock().unwrap();
        let content = &requests[3]["messages"][2]["content"];
        assert_eq!(content[0]["tool_use_id"], "t3");
        assert_eq!(content.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reports_api_errors() {
        let (url, requests) = mock(vec![(
            400,
            "request-id: req_123\r\n",
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad"}}),
        )])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let error = run_streaming(&client, &tools, &defs, "Hi", None)
            .await
            .0
            .unwrap_err();
        let error = error.downcast_ref::<ApiError>().unwrap();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.r#type.as_deref(), Some("invalid_request_error"));
        assert_eq!(error.message.as_deref(), Some("bad"));
        assert_eq!(
            error.to_string(),
            "Claude API error 400 Bad Request (invalid_request_error): bad [request req_123]"
        );
        // Not retried
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn reads_every_server_timing_field() {
        let mut headers = HeaderMap::new();
        assert_eq!(server_timing(&headers), None);
        headers.append("server-timing", HeaderValue::from_static("upstream;dur=1"));
        headers.append("server-timing", HeaderValue::from_static("cfWorker;dur=2"));
        assert_eq!(
            server_timing(&headers).as_deref(),
            Some("upstream;dur=1, cfWorker;dur=2")
        );
    }

    #[tokio::test]
    async fn retries_overloaded_requests() {
        let (url, requests) = mock(vec![
            (
                529,
                "retry-after: 0\r\n",
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
            ),
            message(
                "end_turn",
                json!([{"type": "text", "text": "Box this lap."}]),
            ),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let reply = run_streaming(&client, &tools, &defs, "Pit?", None)
            .await
            .0
            .unwrap();
        assert_eq!(reply.text, "Box this lap.");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn counts_usage_across_rounds_and_iterations() {
        let (url, _) = mock(vec![
            (
                200,
                "",
                json!({
                    "model": "claude-sonnet-5-5",
                    "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": "t1", "name": "lookup", "input": {}}],
                    "usage": {"input_tokens": 100, "cache_read_input_tokens": 50, "output_tokens": 10}
                }),
            ),
            (
                200,
                "",
                json!({
                    "model": "claude-opus-5-5",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "Done."}],
                    "usage": {
                        "input_tokens": 1, "output_tokens": 1,
                        "iterations": [
                            {"input_tokens": 200, "output_tokens": 30},
                            {"input_tokens": 20, "cache_creation_input_tokens": 5, "output_tokens": 7}
                        ]
                    }
                }),
            ),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        let reply = run_streaming(&client, &tools, &defs, "Hi", None)
            .await
            .0
            .unwrap();
        assert_eq!(reply.model, "claude-opus-5-5");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 320,
                cache_write_tokens: 5,
                cache_read_tokens: 50,
                output_tokens: 47,
            }
        );
    }

    #[test]
    fn server_events_keep_their_names_whatever_the_chunks() {
        let stream = "event: meta\r\ndata: {\"route\":\"hard\"}\r\n\r\n: a comment\n\
                      data: {\"type\":\"ping\"}\n\n\
                      event: text_delta\ndata: {\"text\":\"Pi\u{f9}\"}\ndata: more\n\n";
        let expected = [
            ServerEvent {
                name: "meta".into(),
                data: "{\"route\":\"hard\"}".into(),
            },
            ServerEvent {
                name: String::new(),
                data: "{\"type\":\"ping\"}".into(),
            },
            ServerEvent {
                name: "text_delta".into(),
                data: "{\"text\":\"Pi\u{f9}\"}\nmore".into(),
            },
        ];
        // Whole, and a byte at a time (splitting the CRLFs and the two-byte character too)
        for size in [stream.len(), 1] {
            let mut parser = ServerEvents::default();
            let mut events = Vec::new();
            for chunk in stream.as_bytes().chunks(size) {
                parser.feed(chunk, &mut events);
            }
            assert_eq!(events, expected, "chunks of {size}");
        }
    }

    #[tokio::test]
    async fn stateless_client_caches_only_system_and_sends_tools_with_choice_none_when_zero_rounds()
    {
        use crate::engineer::answer::{
            prompt::ToolDef,
            transcript::{Role, TranscriptEntry},
        };

        let (url, requests) = mock(vec![message(
            "end_turn",
            json!([{"type": "text", "text": "Good pace."}]),
        )])
        .await;
        let mut cfg = ClaudeConfig::default();
        cfg.api_key.set(Some("test".into()));
        cfg.cache_ttl.set(ClaudeCacheTtl::FiveMinutes);
        let client = Client::new(&cfg, reqwest::Client::new())
            .unwrap()
            .with_base_url(url);
        let tool_defs = vec![ToolDef {
            name: "pit".into(),
            description: "Pit menu".into(),
            input_schema: json!({"type": "object"}),
        }];
        let messages = vec![TranscriptEntry {
            role: Role::User,
            text: "Moment: best lap".into(),
        }];
        let empty = Tools::default();
        let reply = client
            .run_turn(
                crate::provider::TurnRequest {
                    system: "Easy prompt".into(),
                    messages: &messages,
                    tool_defs: &tool_defs,
                    tools: &empty,
                    tool_result_note: None,
                    max_tool_rounds: 0,
                    max_retries: 0,
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(reply.text, "Good pace.");
        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].get("cache_control").is_none());
        assert_eq!(
            reqs[0]["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "5m"})
        );
        assert_eq!(reqs[0]["tools"][0]["name"], "pit");
        assert_eq!(reqs[0]["tool_choice"], json!({"type": "none"}));
    }

    #[tokio::test]
    async fn stateless_client_ignores_tool_calls_on_final_round_and_attaches_tool_result_note() {
        use crate::engineer::answer::{
            prompt::ToolDef,
            transcript::{Role, TranscriptEntry},
        };

        let (url, requests) = mock(vec![
            message(
                "tool_use",
                json!([{"type": "tool_use", "id": "tu_1", "name": "lookup", "input": {"what": "gap"}}]),
            ),
            message(
                "tool_use",
                json!([
                    {"type": "text", "text": "Due secondi."},
                    {"type": "tool_use", "id": "tu_2", "name": "lookup", "input": {"what": "fuel"}}
                ]),
            ),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tools = Tools::default();
        tools.insert("lookup", Lookup(calls.clone()));
        let tool_defs = vec![ToolDef {
            name: "lookup".into(),
            description: "Lookup".into(),
            input_schema: json!({"type": "object"}),
        }];
        let mut cfg = ClaudeConfig::default();
        cfg.api_key.set(Some("test".into()));
        let client = Client::new(&cfg, reqwest::Client::new())
            .unwrap()
            .with_base_url(url);
        let messages = vec![TranscriptEntry {
            role: Role::User,
            text: "Distacco?".into(),
        }];
        let reply = client
            .run_turn(
                crate::provider::TurnRequest {
                    system: "Easy prompt".into(),
                    messages: &messages,
                    tool_defs: &tool_defs,
                    tools: &tools,
                    tool_result_note: Some("[Reply in Italian.]"),
                    max_tool_rounds: 1,
                    max_retries: 0,
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert_eq!(reply.text, "Due secondi.");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].get("tool_choice").is_none());
        assert_eq!(reqs[1]["tool_choice"], json!({"type": "none"}));
        let last_user = &reqs[1]["messages"][2]["content"];
        assert_eq!(last_user[0]["type"], "tool_result");
        assert_eq!(last_user[1]["text"], "[Reply in Italian.]");
    }

    #[tokio::test]
    async fn maps_stop_reasons_and_doesnt_run_cut_off_tool_calls() {
        let (url, _) = mock(vec![
            message("stop_sequence", json!([{"type": "text", "text": "Stop."}])),
            message("max_tokens", json!([{"type": "text", "text": "Cut off"}])),
            message(
                "model_context_window_exceeded",
                json!([{"type": "text", "text": "Full"}]),
            ),
            message("refusal", json!([{"type": "text", "text": "No."}])),
            message(
                "max_tokens",
                json!([{"type": "tool_use", "id": "tu_1", "name": "lookup", "input": {"what": "gap"}}]),
            ),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url);

        for expected in [
            StopReason::StopSequence,
            StopReason::MaxTokens,
            StopReason::ContextWindowExceeded,
            StopReason::Refusal,
        ] {
            let reply = run_streaming(&client, &tools, &defs, "Gap?", None)
                .await
                .0
                .unwrap();
            assert_eq!(reply.stop, expected);
        }
        let reply = run_streaming(&client, &tools, &defs, "Gap?", None)
            .await
            .0
            .unwrap();
        assert_eq!(reply.stop, StopReason::MaxTokens);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
}
