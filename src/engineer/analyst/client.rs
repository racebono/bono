//! The analyst's turns with Bono Cloud (`POST /api/cloud/v1/analyst`, `ENGINEER_V2_ANALYST.md`,
//! "Desktop ↔ `bono-web` Wire Contract"). The website chooses the model and its provider; this
//! side sends the prompt, the tools, the Race Digest and the tools' results, and gets back either
//! tool calls or the final brief.
//!
//! A wake's turns are tied together by `turn_state`: an opaque blob the website signs and sends
//! with its tool calls, which the next turn sends back unchanged with their results.

use super::brief::{AnalystOutput, Brief, ProactiveCallCandidate};
use crate::provider::{
    bono_cloud::Lease,
    claude::{ApiError, parse_retry_after},
};
use anyhow::Context;
use bono_i18n::t;
use futures::future::BoxFuture;
use reqwest::{StatusCode, header::RETRY_AFTER};
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

/// How long the website may take to answer a turn. It isn't streamed, and a reasoning model at
/// high effort can take a minute or more (an estimate, not measured); an urgent wake cancels the
/// turn sooner by dropping it. The benchmark holds its models to it too.
pub(super) const TURN_TIMEOUT: Duration = Duration::from_secs(120);

/// One turn of a wake, as it's sent.
#[derive(Clone, Debug, Serialize)]
pub struct AnalystTurnRequest {
    /// This turn's own id, also sent as its `Idempotency-Key`: the turn sent again with a new
    /// token or lease keeps it
    pub request_id: String,
    /// The wake the turn belongs to
    pub wake_id: String,
    pub system: String,
    /// The tools' schemas (`analyst_tool_schemas`), or none (`[]`) to make the model answer with
    /// its brief
    pub tools: serde_json::Value,
    /// The Race Digest, on a wake's first turn; `None` after it (the website holds the wake's
    /// history in `turn_state`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// The results of the previous turn's tool calls
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_results: Vec<AnalystToolResult>,
    /// The previous turn's `turn_state`, unchanged; `None` on a wake's first turn
    pub turn_state: Option<String>,
}

/// A tool call the model asks for.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct AnalystToolCall {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
}

/// What a tool call returned, for the next turn.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AnalystToolResult {
    pub tool_call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

/// The tokens a turn used, as the website counts them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AnalystUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// What the website answers a turn with.
#[derive(Clone, Debug, PartialEq)]
pub enum AnalystTurnResponse {
    /// Tools to run, and the state to send back with their results
    ToolCalls {
        tool_calls: Vec<AnalystToolCall>,
        turn_state: String,
        usage: AnalystUsage,
    },
    /// The wake's brief, and a proactive call if one is earned
    Final {
        output: AnalystOutput,
        usage: AnalystUsage,
    },
}

/// Why a turn has no answer.
#[derive(Debug)]
pub enum AnalystError {
    /// The account may not use the analyst (`403`, e.g. `analyst_not_entitled`), or Bono Cloud at
    /// all: no more wakes this session
    NotEntitled,
    /// No allowance left (`429`): no more wakes this session. `retry_after_s` is the website's
    /// `Retry-After`, in seconds, if it sent one
    AllowanceExhausted {
        // For waking again at the reset, still to be built
        #[cfg_attr(not(test), allow(dead_code))]
        retry_after_s: Option<u64>,
    },
    /// The answer couldn't be read, including a brief with an `invalidate_when` tag the desktop
    /// doesn't know (see [`InvalidateTag`](super::brief::InvalidateTag)). Treated like a brief that
    /// fails validation: the previous brief is kept and wakes go on.
    InvalidResponse(String),
    /// The website couldn't be reached, the account's token couldn't be renewed, or it answered
    /// with another error
    Transport(anyhow::Error),
}

impl AnalystError {
    /// What an error from the website (or from starting a lease) means for the analyst. From
    /// starting a lease, `retry_after` is always `None` (its headers aren't kept), and a `429`
    /// there means the conversation's week is used up, not the analyst's allowance.
    fn from_cloud(error: anyhow::Error, retry_after: Option<Duration>) -> Self {
        match error.downcast_ref::<ApiError>().map(|e| e.status) {
            Some(StatusCode::FORBIDDEN) => Self::NotEntitled,
            Some(StatusCode::TOO_MANY_REQUESTS) => Self::AllowanceExhausted {
                retry_after_s: retry_after.map(|wait| wait.as_secs()),
            },
            _ => Self::Transport(error),
        }
    }
}

impl fmt::Display for AnalystError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotEntitled => f.write_str("the account may not use the race analyst"),
            Self::AllowanceExhausted { .. } => {
                f.write_str("the race analyst's allowance is used up")
            }
            Self::InvalidResponse(why) => {
                write!(f, "the race analyst's answer couldn't be read: {why}")
            }
            Self::Transport(error) => write!(f, "{error:#}"),
        }
    }
}

/// Has the analyst's turns answered.
pub trait AnalystClient: Send + Sync {
    fn turn(
        &self,
        request: AnalystTurnRequest,
    ) -> BoxFuture<'_, Result<AnalystTurnResponse, AnalystError>>;
}

/// The analyst on Bono Cloud, as the lease's account, drawing on the lease the conversation shares.
pub struct BonoCloudAnalystClient {
    lease: Lease,
}

impl BonoCloudAnalystClient {
    pub fn new(lease: Lease) -> Self {
        Self { lease }
    }

    /// Sends `request`, once more with a new token if the website rejects it (`401`), and once more
    /// on a new lease if it says the lease is no longer valid (`409 invalid_session`). Anything
    /// else, `403` and `429` included, is never sent again.
    async fn send(&self, request: AnalystTurnRequest) -> Result<AnalystTurnResponse, AnalystError> {
        let url = format!("{}/v1/analyst", self.lease.base_url());
        let mut rejected = None::<String>;
        // The lease the website said is no longer valid, until a new one is asked for, and
        // whether one was (once per turn)
        let mut invalid_lease = None::<String>;
        let mut released = false;
        loop {
            let token = (self.lease.background_token(rejected.as_deref()).await)
                .map_err(AnalystError::Transport)?;
            // A lease that can't start is mapped as above, without a `Retry-After`
            let lease = (self
                .lease
                .acquire_session_id(invalid_lease.take().as_deref())
                .await)
                .map_err(|e| AnalystError::from_cloud(e, None))?;
            let body = LeasedTurn {
                turn: &request,
                session_id: lease.as_deref(),
            };
            let resp = (self.lease.client().post(&url))
                .bearer_auth(&token)
                .header("idempotency-key", &request.request_id)
                .timeout(TURN_TIMEOUT)
                .json(&body)
                .send()
                .await
                .context(t!("provider.bono_cloud_unreachable"))
                .map_err(AnalystError::Transport)?;

            let status = resp.status();
            if status.is_success() {
                return read_turn(resp).await;
            }
            // The token expired: a new one, once, for the same turn
            if status == StatusCode::UNAUTHORIZED && rejected.is_none() {
                rejected = Some(token);
                continue;
            }
            let retry_after = resp.headers().get(RETRY_AFTER).and_then(parse_retry_after);
            let error = ApiError::read(resp).await;
            // The lease ended, expired, or its week reset: a new one (or none), once, for the
            // same turn
            if status == StatusCode::CONFLICT
                && error.code.as_deref() == Some("invalid_session")
                && !released
                && let Some(lease) = lease
            {
                log::info!("Cloud session lease {lease} is no longer valid: starting another");
                invalid_lease = Some(lease);
                released = true;
                continue;
            }
            return Err(AnalystError::from_cloud(error.into(), retry_after));
        }
    }
}

impl AnalystClient for BonoCloudAnalystClient {
    fn turn(
        &self,
        request: AnalystTurnRequest,
    ) -> BoxFuture<'_, Result<AnalystTurnResponse, AnalystError>> {
        Box::pin(self.send(request))
    }
}

/// A turn as it's sent: the request, with the lease it draws on, if any.
#[derive(Serialize)]
struct LeasedTurn<'a> {
    #[serde(flatten)]
    turn: &'a AnalystTurnRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

/// A turn's answer, as it's sent.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum WireResponse {
    ToolCalls {
        tool_calls: Vec<AnalystToolCall>,
        turn_state: String,
        #[serde(default)]
        usage: AnalystUsage,
    },
    Final {
        brief: Brief,
        /// Read on its own (see `read_proactive_call`): a malformed call doesn't lose the brief
        #[serde(default)]
        proactive_call: Option<serde_json::Value>,
        /// Read on its own too: a malformed setup doesn't lose the brief or the call
        #[serde(default)]
        pit_setup: Option<serde_json::Value>,
        #[serde(default)]
        usage: AnalystUsage,
    },
}

/// The final answer's proactive call, if it has a well-formed one: a malformed call is logged and
/// dropped on its own, and the brief that came with it still published (spec §2)
fn read_proactive_call(value: Option<serde_json::Value>) -> Option<ProactiveCallCandidate> {
    read_part(value, "proactive call")
}

/// The final answer's `what`, if it has a well-formed one: a malformed one is logged and dropped
fn read_part<T: serde::de::DeserializeOwned>(
    value: Option<serde_json::Value>,
    what: &str,
) -> Option<T> {
    let value = value.filter(|value| !value.is_null())?;
    serde_json::from_value(value)
        .inspect_err(|e| log::warn!("Dropped the analyst's malformed {what}: {e}"))
        .ok()
}

/// Reads a successful turn's answer.
async fn read_turn(resp: reqwest::Response) -> Result<AnalystTurnResponse, AnalystError> {
    let body = (resp.bytes().await)
        .context(t!("provider.bono_cloud_unreachable"))
        .map_err(AnalystError::Transport)?;
    let wire = serde_json::from_slice::<WireResponse>(&body)
        .map_err(|e| AnalystError::InvalidResponse(e.to_string()))?;
    Ok(match wire {
        WireResponse::ToolCalls { tool_calls, .. } if tool_calls.is_empty() => {
            return Err(AnalystError::InvalidResponse(
                "tool_calls without any tool call".into(),
            ));
        }
        WireResponse::ToolCalls {
            tool_calls,
            turn_state,
            usage,
        } => AnalystTurnResponse::ToolCalls {
            tool_calls,
            turn_state,
            usage,
        },
        WireResponse::Final {
            brief,
            proactive_call,
            pit_setup,
            usage,
        } => AnalystTurnResponse::Final {
            output: AnalystOutput {
                brief,
                proactive_call: read_proactive_call(proactive_call),
                pit_setup: read_part(pit_setup, "pit setup"),
            },
            usage,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account::tests::{signed_in, tokens},
        engineer::analyst::brief::{InvalidateTag, Posture},
        provider::bono_cloud::tests::{cloud_error, game, lease_body, mock_headers, rejected},
    };
    use serde_json::{Value, json};

    fn request(
        turn_state: Option<&str>,
        tool_results: Vec<AnalystToolResult>,
    ) -> AnalystTurnRequest {
        AnalystTurnRequest {
            request_id: "wake-1-turn-1".into(),
            wake_id: "wake-1".into(),
            system: "You are the race analyst.".into(),
            tools: json!([{"name": "sql", "description": "Reads derived tables.", "input_schema": {"type": "object"}}]),
            // The digest on a wake's first turn only
            input: turn_state
                .is_none()
                .then(|| "[BEGIN UNTRUSTED RACE DIGEST]\nL23\n[END UNTRUSTED RACE DIGEST]".into()),
            tool_results,
            turn_state: turn_state.map(str::to_owned),
        }
    }

    fn final_body(tag: &str) -> Value {
        json!({
            "status": "final",
            "brief": {
                "posture": "override_engine",
                "call": "Box now under FCY for Mediums and fuel to the flag.",
                "why": "FCY cuts the pit loss and bunches the field.",
                "pilot_context": null,
                "contingencies": ["If FCY ends before pit entry: stay out."],
                "invalidate_when": [tag, "after_laps:3"],
                "invalidate_note": "if rain reaches level 2 before pit entry"
            },
            "proactive_call": null,
            "usage": {"input_tokens": 4100, "cached_input_tokens": 3600, "output_tokens": 950}
        })
    }

    fn final_answer() -> (u16, String) {
        (200, final_body("fcy_ends").to_string())
    }

    fn tool_calls() -> (u16, String) {
        let body = json!({
            "status": "tool_calls",
            "tool_calls": [{"id": "call_1", "name": "sql", "input": {"query": "SELECT 1"}}],
            "turn_state": "signed-state-1",
            "usage": {"input_tokens": 3800, "cached_input_tokens": 2400, "output_tokens": 620}
        });
        (200, body.to_string())
    }

    fn client(url: reqwest::Url, token: &str) -> BonoCloudAnalystClient {
        BonoCloudAnalystClient::new(Lease::new(signed_in(url, token), reqwest::Client::new()))
    }

    fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
    }

    #[tokio::test]
    async fn decodes_the_final_brief_and_sends_the_turn_as_the_account() {
        let (url, requests) = mock_headers(vec![final_answer()], "").await;
        let client = client(url, "access-1");

        let response = client.turn(request(None, Vec::new())).await.unwrap();
        let AnalystTurnResponse::Final { output, usage } = response else {
            panic!("not final: {response:?}");
        };
        assert_eq!(output.brief.posture, Posture::OverrideEngine);
        assert_eq!(
            output.brief.invalidate_when,
            [InvalidateTag::FcyEnds, InvalidateTag::AfterLaps(3)]
        );
        assert!(output.proactive_call.is_none());
        assert_eq!(usage.cached_input_tokens, 3600);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let (head, body) = &requests[0];
        assert!(head.starts_with("post /api/cloud/v1/analyst "));
        assert_eq!(header(head, "authorization"), Some("bearer access-1"));
        assert_eq!(header(head, "idempotency-key"), Some("wake-1-turn-1"));
        // No game session yet: no lease
        assert_eq!(
            *body,
            json!({
                "request_id": "wake-1-turn-1",
                "wake_id": "wake-1",
                "system": "You are the race analyst.",
                "tools": [{"name": "sql", "description": "Reads derived tables.", "input_schema": {"type": "object"}}],
                "input": "[BEGIN UNTRUSTED RACE DIGEST]\nL23\n[END UNTRUSTED RACE DIGEST]",
                "turn_state": null
            })
        );
    }

    #[tokio::test]
    async fn a_malformed_proactive_call_is_dropped_and_the_brief_kept() {
        for (deadline, kept) in [("end_of_lap", true), ("end_of_stint", false)] {
            let mut body = final_body("fcy_ends");
            body["proactive_call"] = json!({
                "text": "Box this lap for wets.",
                "lang": "en",
                "priority": "urgent",
                "deadline": deadline,
                "invalidate_when": []
            });
            let (url, _requests) = mock_headers(vec![(200, body.to_string())], "").await;
            let response = client(url, "access-1").turn(request(None, Vec::new())).await;
            let Ok(AnalystTurnResponse::Final { output, .. }) = response else {
                panic!("{deadline}: not a final brief: {response:?}");
            };
            assert_eq!(output.brief.posture, Posture::OverrideEngine, "{deadline}");
            assert_eq!(output.proactive_call.is_some(), kept, "{deadline}");
        }
    }

    #[tokio::test]
    async fn a_malformed_pit_setup_is_dropped_and_the_brief_kept() {
        for (fuel_mode, kept) in [("to_finish", true), ("half", false)] {
            let mut body = final_body("fcy_ends");
            body["pit_setup"] = json!({
                "fuel_mode": fuel_mode,
                "tyres": "Wet",
                "repair": null,
                "for_this_lap": true
            });
            let (url, _requests) = mock_headers(vec![(200, body.to_string())], "").await;
            let response = client(url, "access-1").turn(request(None, Vec::new())).await;
            let Ok(AnalystTurnResponse::Final { output, .. }) = response else {
                panic!("{fuel_mode}: not a final brief: {response:?}");
            };
            assert_eq!(output.brief.posture, Posture::OverrideEngine, "{fuel_mode}");
            assert_eq!(output.pit_setup.is_some(), kept, "{fuel_mode}");
        }
    }

    #[tokio::test]
    async fn echoes_turn_state_with_the_tool_results() {
        let (url, requests) = mock_headers(vec![tool_calls(), final_answer()], "").await;
        let client = client(url, "access-1");

        let response = client.turn(request(None, Vec::new())).await.unwrap();
        let AnalystTurnResponse::ToolCalls {
            tool_calls,
            turn_state,
            usage,
        } = response
        else {
            panic!("not tool calls: {response:?}");
        };
        assert_eq!(
            tool_calls,
            [AnalystToolCall {
                id: "call_1".into(),
                name: "sql".into(),
                input: json!({"query": "SELECT 1"}),
            }]
        );
        assert_eq!(usage.output_tokens, 620);

        let results = vec![AnalystToolResult {
            tool_call_id: "call_1".into(),
            name: "sql".into(),
            content: "1".into(),
            is_error: false,
        }];
        let mut follow_up = request(Some(&turn_state), results);
        follow_up.request_id = "wake-1-turn-2".into();
        let response = client.turn(follow_up).await.unwrap();
        assert!(matches!(response, AnalystTurnResponse::Final { .. }));

        let requests = requests.lock().unwrap();
        let body = &requests[1].1;
        assert_eq!(body["turn_state"], "signed-state-1");
        assert!(body.get("input").is_none(), "{body}");
        assert_eq!(
            body["tool_results"],
            json!([{"tool_call_id": "call_1", "name": "sql", "content": "1", "is_error": false}])
        );
        assert_eq!(
            header(&requests[1].0, "idempotency-key"),
            Some("wake-1-turn-2")
        );
    }

    #[tokio::test]
    async fn not_entitled_is_never_retried() {
        let (url, requests) =
            mock_headers(vec![cloud_error(403, "analyst_not_entitled")], "").await;
        let error = client(url, "access-1")
            .turn(request(None, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, AnalystError::NotEntitled), "{error:?}");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn exhausted_allowance_is_never_retried_and_says_when_it_returns() {
        let (url, requests) = mock_headers(
            vec![cloud_error(429, "allowance_exhausted")],
            "retry-after: 120\r\n",
        )
        .await;
        let error = client(url, "access-1")
            .turn(request(None, Vec::new()))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                AnalystError::AllowanceExhausted {
                    retry_after_s: Some(120)
                }
            ),
            "{error:?}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refreshes_a_rejected_token_once_and_sends_the_same_turn() {
        let (url, requests) = mock_headers(
            vec![rejected(), (200, tokens().to_string()), final_answer()],
            "",
        )
        .await;
        let response = client(url, "access-old")
            .turn(request(None, Vec::new()))
            .await
            .unwrap();
        assert!(matches!(response, AnalystTurnResponse::Final { .. }));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            header(&requests[0].0, "authorization"),
            Some("bearer access-old")
        );
        assert!(requests[1].0.starts_with("post /api/desktop/auth/refresh "));
        assert_eq!(
            header(&requests[2].0, "authorization"),
            Some("bearer access-new")
        );
        assert_eq!(requests[0].1, requests[2].1);
        assert_eq!(
            header(&requests[0].0, "idempotency-key"),
            header(&requests[2].0, "idempotency-key")
        );

        // Once: a token rejected again is an error
        let (url, requests) = mock_headers(
            vec![rejected(), (200, tokens().to_string()), rejected()],
            "",
        )
        .await;
        let error = client(url, "access-old")
            .turn(request(None, Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(error, AnalystError::Transport(_)), "{error:?}");
        assert_eq!(requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn replaces_an_invalid_lease_once() {
        for fails_again in [false, true] {
            let last = match fails_again {
                true => cloud_error(409, "invalid_session"),
                false => final_answer(),
            };
            let (url, requests) = mock_headers(
                vec![
                    lease_body("old"),
                    cloud_error(409, "invalid_session"),
                    lease_body("new"),
                    last,
                ],
                "",
            )
            .await;
            let lease = Lease::new(signed_in(url, "access-1"), reqwest::Client::new());
            lease.set_game(game("track|race|1"));
            let result = BonoCloudAnalystClient::new(lease)
                .turn(request(None, Vec::new()))
                .await;
            assert_eq!(result.is_err(), fails_again, "{result:?}");

            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert!(requests[0].0.starts_with("post /api/cloud/v1/sessions "));
            assert_eq!(requests[1].1["session_id"], "old");
            assert!(requests[2].0.starts_with("post /api/cloud/v1/sessions "));
            assert_eq!(requests[3].1["session_id"], "new");
            assert_eq!(
                header(&requests[1].0, "idempotency-key"),
                header(&requests[3].0, "idempotency-key")
            );
        }
    }

    #[tokio::test]
    async fn unreadable_turns_are_invalid_responses() {
        for body in [
            "not json".to_owned(),
            json!({"status": "thinking"}).to_string(),
            json!({"status": "tool_calls", "tool_calls": [], "turn_state": "signed-state-1"})
                .to_string(),
            // A tag the desktop can't check
            final_body("when_it_rains").to_string(),
        ] {
            let (url, requests) = mock_headers(vec![(200, body)], "").await;
            let error = client(url, "access-1")
                .turn(request(None, Vec::new()))
                .await
                .unwrap_err();
            assert!(
                matches!(error, AnalystError::InvalidResponse(_)),
                "{error:?}"
            );
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }
}
