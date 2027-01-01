//! BYOK Easy answer runner: runs Claude, Ollama, and OpenAI-compatible providers on v2's
//! stateless `SpokenTranscript` + Easy prompt/tools path.

use super::{
    client::{
        AnswerEvent, AnswerReply, AnswerRequest, Answers, MotivationError, Route,
        easy_cant_schedule,
    },
    prompt::{ToolDef, build_byok_tools, build_easy_prompt},
    transcript::normalize_messages,
};
use crate::{
    config::{EngineerStyle, ModelConfig, ModelProvider},
    engineer::schedule::tool::{ScheduleInput, ScheduleTool},
    provider::{
        Reply, Steer, Streamed, ToolHandler, Tools, TurnRequest, claude, ollama, openai,
    },
};
use anyhow::bail;
use futures::future::BoxFuture;
use reqwest::StatusCode;
use std::sync::Arc;

/// Max tool rounds for BYOK Easy turns, matching Bono Cloud Easy (`Route::Easy.max_rounds()`).
const EASY_MAX_TOOL_ROUNDS: usize = 2;
/// Retries for pilot/scheduled turns on Claude (matching `claude::Conversation`'s default).
const EASY_MAX_RETRIES: u32 = 2;

/// Wraps [`ScheduleTool`] for BYOK Easy: rejects `condition` triggers and `replace` actions at
/// runtime even if a model ignores the simplified JSON schema.
#[derive(Clone)]
pub struct SimpleScheduleTool(pub ScheduleTool);

impl ToolHandler for SimpleScheduleTool {
    type Input = serde_json::Value;

    fn handle(
        &self,
        input: serde_json::Value,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
        let prepared = if easy_cant_schedule(&input) {
            Err(anyhow::anyhow!(
                "conditions and replacing requests aren't supported here, so nothing was changed: \
                 tell the pilot plainly (to change a simple request, cancel and add a new one)"
            ))
        } else {
            // Parse and invoke `ScheduleTool::handle` synchronously so it captures the current
            // turn number at call time, matching Bono Cloud's direct `ScheduleTool` handler.
            serde_json::from_value::<ScheduleInput>(input)
                .map_err(anyhow::Error::from)
                .map(|parsed| self.0.handle(parsed))
        };
        async move {
            match prepared {
                Ok(fut) => fut.await,
                Err(err) => Err(err),
            }
        }
    }
}

enum ByokBackend {
    Claude(claude::Client),
    Ollama(ollama::Client),
    OpenAi(openai::Client),
}

impl ByokBackend {
    async fn run_turn(
        &self,
        req: TurnRequest<'_>,
        on_event: &mut (dyn FnMut(Streamed<'_>) + Send),
    ) -> anyhow::Result<Reply> {
        match self {
            Self::Claude(client) => client.run_turn(req, on_event).await,
            Self::Ollama(client) => client.run_turn(req, on_event).await,
            Self::OpenAi(client) => client.run_turn(req, on_event).await,
        }
    }
}

/// Runs BYOK Easy turns (pilot, scheduled, and motivation/commentary) through Claude, Ollama, or
/// an OpenAI-compatible API.
pub struct ByokAnswers {
    backend: ByokBackend,
    system: Arc<str>,
    tool_defs: Vec<ToolDef>,
}

impl ByokAnswers {
    pub fn new(
        config: &ModelConfig,
        style: EngineerStyle,
        has_pit: bool,
        has_strategy_engine: bool,
        client: reqwest::Client,
    ) -> anyhow::Result<Self> {
        let backend = match config.provider() {
            ModelProvider::BonoCloud => bail!("ByokAnswers does not handle Bono Cloud"),
            ModelProvider::Claude => ByokBackend::Claude(claude::Client::new(&config.claude, client)?),
            ModelProvider::Ollama => ByokBackend::Ollama(ollama::Client::new(&config.ollama, client)?),
            ModelProvider::OpenAi => ByokBackend::OpenAi(openai::Client::new(&config.openai, client)?),
        };
        Ok(Self {
            backend,
            system: build_easy_prompt(style, false).into(),
            tool_defs: build_byok_tools(has_pit, has_strategy_engine),
        })
    }

    /// Runs a single-shot, zero-tool-call, zero-retry commentary remark using `style` and
    /// `has_pit` while reusing the underlying provider client (preserving Ollama's cached
    /// `can_think` capability check).
    pub async fn send_motivation(
        &self,
        style: EngineerStyle,
        _has_pit: bool,
        request: AnswerRequest,
    ) -> Result<String, MotivationError> {
        let system: Arc<str> = super::prompt::build_motivation_prompt(style).into();
        let (messages, _) = build_turn_messages(&request);
        let empty = Tools::default();
        let req = TurnRequest {
            system,
            messages: &messages,
            tool_defs: &[],
            tools: &empty,
            tool_result_note: None,
            max_tool_rounds: 0,
            max_retries: 0,
        };
        let reply = self
            .backend
            .run_turn(req, &mut |_| {})
            .await
            .map_err(map_motivation_error)?;
        if matches!(
            reply.stop,
            crate::provider::StopReason::MaxTokens
                | crate::provider::StopReason::ContextWindowExceeded
                | crate::provider::StopReason::Refusal
        ) {
            return Err(MotivationError::Other(anyhow::anyhow!(
                "motivation reply terminated with {:?}",
                reply.stop
            )));
        }
        Ok(reply.text)
    }
}

impl Answers for ByokAnswers {
    fn answer<'a>(
        &'a mut self,
        request: AnswerRequest,
        tools: &'a Tools,
        _steer: Option<Steer>,
        on_event: &'a mut (dyn FnMut(AnswerEvent<'_>) + Send),
    ) -> BoxFuture<'a, anyhow::Result<AnswerReply>> {
        Box::pin(async move {
            let (messages, reply_note) = build_turn_messages(&request);
            let req = TurnRequest {
                system: self.system.clone(),
                messages: &messages,
                tool_defs: &self.tool_defs,
                tools,
                tool_result_note: reply_note.as_deref(),
                max_tool_rounds: EASY_MAX_TOOL_ROUNDS,
                max_retries: EASY_MAX_RETRIES,
            };
            let mut forward = |event: Streamed<'_>| match event {
                Streamed::Text(text) => on_event(AnswerEvent::Text(text)),
                Streamed::Tools(calls) => on_event(AnswerEvent::Tools(calls)),
                Streamed::Unanswered => on_event(AnswerEvent::Unanswered),
            };
            let reply = self.backend.run_turn(req, &mut forward).await?;
            Ok(AnswerReply {
                text: reply.text,
                stop: reply.stop,
                route: Some(Route::Easy),
                model: Some(reply.model),
                steered: Vec::new(),
                usage: reply.usage,
            })
        })
    }
}

/// Formats `request`'s current user message and normalizes it with `request.transcript`.
fn build_turn_messages(
    request: &AnswerRequest,
) -> (Vec<super::transcript::TranscriptEntry>, Option<String>) {
    let reply_note = request
        .reply_language
        .explicit
        .then(|| format!("[Reply in {}.]", request.reply_language.name));
    let mut user = format!("{}\n\n{}", request.question, request.snapshot);
    if let Some(note) = &reply_note {
        user.push_str("\n\n");
        user.push_str(note);
    }
    (normalize_messages(&request.transcript, user), reply_note)
}

/// Maps BYOK auth/credential failures to [`MotivationError::Forbidden`] so commentary stops
/// retrying for the session; everything else is [`MotivationError::Other`].
pub(crate) fn map_motivation_error(error: anyhow::Error) -> MotivationError {
    let status = error
        .downcast_ref::<claude::ApiError>()
        .map(|e| e.status)
        .or_else(|| error.downcast_ref::<openai::ApiError>().map(|e| e.status))
        .or_else(|| error.downcast_ref::<ollama::ApiError>().map(|e| e.status));
    if matches!(status, Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)) {
        return MotivationError::Forbidden;
    }
    MotivationError::Other(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{EngineerStyle, ModelConfig, ModelProvider},
        engineer::{
            answer::{
                client::{AnswerMode, AnswerRequest, Answers, MotivationError, ReplyLanguage},
                transcript::{Role, TranscriptEntry},
            },
            schedule::tool::ScheduleTool,
            tool::{Engineer as EngineerTool, SituationHeader},
        },
        provider::{Steer, ToolHandler, Tools},
        sqlite::{Database, pool::Pool},
    };
    use serde_json::json;
    use std::{num::NonZeroUsize, sync::Arc};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn mock_openai(
        responses: Vec<(u16, String)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        tokio::spawn(async move {
            let mut responses = responses.into_iter();
            while let Some((status, body)) = responses.next() {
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
                let parsed = serde_json::from_slice(&buf[body_start..]).unwrap_or(json!(null));
                recorded.lock().unwrap().push(parsed);
                let resp = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (url, requests)
    }

    fn openai_sse(model: &str, text: &str) -> (u16, String) {
        let chunk = json!({
            "model": model,
            "choices": [{"delta": {"content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 10}
        });
        (200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }

    #[tokio::test]
    async fn simple_schedule_tool_rejects_condition_and_replace_without_mentioning_escalate() {
        let dir = tempfile::tempdir().unwrap();
        let one = NonZeroUsize::new(1).unwrap();
        let pool = Pool::new(
            Database::read_only(Arc::new(dir.path().join("none.db"))),
            one,
            one,
        );
        let schedule = SimpleScheduleTool(ScheduleTool::new(EngineerTool::new(pool)));
        for bad in [
            json!({"action": "replace", "id": "#1", "instruction": "Fuel", "trigger": {"kind": "laps", "count": 1}}),
            json!({"action": "add", "instruction": "Rain", "trigger": {"kind": "condition", "query": "SELECT 1"}}),
            json!({"action": "add", "instruction": "Rain", "trigger": {"kind": "laps", "count": 1}, "until": {"kind": "condition", "query": "SELECT 1"}}),
        ] {
            let err = schedule.handle(bad).await.unwrap_err().to_string();
            assert!(!err.to_lowercase().contains("escalate"), "{err}");
        }
    }

    #[tokio::test]
    async fn byok_answers_normalizes_transcript_leaves_steer_and_returns_provider_model() {
        let (url, requests) = mock_openai(vec![openai_sse("gpt-5-mini", "Due secondi.")]).await;
        let mut cfg = ModelConfig::default();
        cfg.set_provider(ModelProvider::OpenAi);
        cfg.openai.base_url.set(Some(url));
        cfg.openai.model.set("gpt-5-mini".into());

        let mut answers = ByokAnswers::new(
            &cfg,
            EngineerStyle::Neutral,
            false,
            false,
            reqwest::Client::new(),
        )
        .unwrap();
        let steer = Steer::default();
        steer.push("And fuel?".into());
        let request = AnswerRequest {
            turn_id: "turn-1".into(),
            mode: AnswerMode::Pilot,
            reply_language: ReplyLanguage {
                code: "it".into(),
                name: "Italian".into(),
                explicit: true,
            },
            situation: SituationHeader::unknown(),
            transcript: vec![TranscriptEntry {
                role: Role::Assistant,
                text: "[Proactive call] Best lap.".into(),
            }],
            question: "Distacco?".into(),
            snapshot: "[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\nQUICK\n[END UNTRUSTED TELEMETRY SNAPSHOT]".into(),
        };
        let reply = answers
            .answer(request, &Tools::default(), Some(steer.clone()), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reply.text, "Due secondi.");
        assert_eq!(reply.model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(steer.take(), vec!["And fuel?".to_owned()]);

        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let msgs = reqs[0]["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert!(!msgs[0]["content"].as_str().unwrap().to_lowercase().contains("escalate"));
        assert_eq!(msgs[1]["role"], "user");
        let user = msgs[1]["content"].as_str().unwrap();
        assert!(user.starts_with("[Proactive call] Best lap.\n\nDistacco?"));
        assert!(user.ends_with("[Reply in Italian.]"));
    }

    #[tokio::test]
    async fn byok_send_motivation_maps_auth_errors_to_forbidden_and_skips_retries() {
        for status in [401u16, 403u16] {
            let (url, requests) = mock_openai(vec![(
                status,
                json!({"error": {"message": "unauthorized"}}).to_string(),
            )])
            .await;
            let mut cfg = ModelConfig::default();
            cfg.set_provider(ModelProvider::OpenAi);
            cfg.openai.base_url.set(Some(url));
            cfg.openai.model.set("gpt-5-mini".into());

            let answers = ByokAnswers::new(
                &cfg,
                EngineerStyle::Spicy,
                true,
                false,
                reqwest::Client::new(),
            )
            .unwrap();
            let request = AnswerRequest {
                turn_id: "turn-m".into(),
                mode: AnswerMode::Motivation,
                reply_language: ReplyLanguage {
                    code: "en".into(),
                    name: "English".into(),
                    explicit: true,
                },
                situation: SituationHeader::unknown(),
                transcript: Vec::new(),
                question: "Moment: best lap".into(),
                snapshot: "[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\nQUICK\n[END UNTRUSTED TELEMETRY SNAPSHOT]".into(),
            };
            let err = answers
                .send_motivation(EngineerStyle::Spicy, true, request)
                .await
                .unwrap_err();
            assert!(matches!(err, MotivationError::Forbidden), "{status}: {err:?}");
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn claude_and_ollama_send_motivation_map_auth_errors_and_skip_retries() {
        let make_request = || AnswerRequest {
            turn_id: "turn-m".into(),
            mode: AnswerMode::Motivation,
            reply_language: ReplyLanguage {
                code: "en".into(),
                name: "English".into(),
                explicit: true,
            },
            situation: SituationHeader::unknown(),
            transcript: Vec::new(),
            question: "Moment: best lap".into(),
            snapshot: "QUICK".into(),
        };

        // Claude: 401 -> Forbidden (1 request), 529 overloaded -> Other with 0 retries (1 request)
        let (url, requests) = mock_openai(vec![
            (
                401,
                json!({"type": "error", "error": {"type": "authentication_error", "message": "bad key"}})
                    .to_string(),
            ),
            (
                529,
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}})
                    .to_string(),
            ),
        ])
        .await;
        let mut claude_cfg = crate::config::ClaudeConfig::default();
        claude_cfg.api_key.set(Some("test".into()));
        let claude_client = claude::Client::new(&claude_cfg, reqwest::Client::new())
            .unwrap()
            .with_base_url(url.trim_end_matches("/v1"));
        let answers = ByokAnswers {
            backend: ByokBackend::Claude(claude_client),
            system: build_easy_prompt(EngineerStyle::Spicy, false).into(),
            tool_defs: build_byok_tools(true, false),
        };
        let err = answers
            .send_motivation(EngineerStyle::Spicy, true, make_request())
            .await
            .unwrap_err();
        assert!(matches!(err, MotivationError::Forbidden), "{err:?}");
        let err = answers
            .send_motivation(EngineerStyle::Spicy, true, make_request())
            .await
            .unwrap_err();
        assert!(matches!(err, MotivationError::Other(_)), "{err:?}");
        assert_eq!(requests.lock().unwrap().len(), 2);

        // Ollama: 401 -> Forbidden (1 request)
        let (url, requests) = mock_openai(vec![(
            401,
            json!({"error": "unauthorized"}).to_string(),
        )])
        .await;
        let mut cfg = ModelConfig::default();
        cfg.set_provider(ModelProvider::Ollama);
        cfg.ollama.host.set(Some(url.trim_end_matches("/v1").to_owned()));
        cfg.ollama.effort.set(String::new());
        let answers = ByokAnswers::new(
            &cfg,
            EngineerStyle::Spicy,
            false,
            false,
            reqwest::Client::new(),
        )
        .unwrap();
        let err = answers
            .send_motivation(EngineerStyle::Spicy, false, make_request())
            .await
            .unwrap_err();
        assert!(matches!(err, MotivationError::Forbidden), "{err:?}");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn byok_send_motivation_uses_motivation_prompt_without_strategy_now_ban() {
        let (url, requests) =
            mock_openai(vec![openai_sse("gpt-5-mini", "Box this lap for wets.")]).await;
        let mut cfg = ModelConfig::default();
        cfg.set_provider(ModelProvider::OpenAi);
        cfg.openai.base_url.set(Some(url));
        cfg.openai.model.set("gpt-5-mini".into());
        let answers = ByokAnswers::new(
            &cfg,
            EngineerStyle::Neutral,
            true,
            true,
            reqwest::Client::new(),
        )
        .unwrap();
        let request = AnswerRequest {
            turn_id: "turn-m".into(),
            mode: AnswerMode::Motivation,
            reply_language: ReplyLanguage {
                code: "en".into(),
                name: "English".into(),
                explicit: true,
            },
            situation: SituationHeader::unknown(),
            transcript: Vec::new(),
            question: "Moment: Strategy call: box this lap for Wet tyres.".into(),
            snapshot: "[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\nSTRATEGY_NOW\n[END UNTRUSTED TELEMETRY SNAPSHOT]".into(),
        };
        let reply = answers
            .send_motivation(EngineerStyle::Neutral, true, request)
            .await
            .unwrap();
        assert_eq!(reply, "Box this lap for wets.");
        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let body = serde_json::to_string(&reqs[0]).unwrap();
        assert!(
            !body.contains("Give no pit or strategy instruction"),
            "BYOK Motivation prompt must not ban strategy instructions when STRATEGY_NOW is present"
        );
    }

    #[tokio::test]
    async fn byok_send_motivation_rejects_max_tokens_and_refusal() {
        let truncated_chunk = json!({
            "model": "gpt-5-mini",
            "choices": [{"delta": {"content": "Levanta"}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 512}
        });
        let sse = (200, format!("data: {truncated_chunk}\n\ndata: [DONE]\n\n"));
        let (url, _requests) = mock_openai(vec![sse]).await;
        let mut cfg = ModelConfig::default();
        cfg.set_provider(ModelProvider::OpenAi);
        cfg.openai.base_url.set(Some(url));
        cfg.openai.model.set("gpt-5-mini".into());
        let answers = ByokAnswers::new(
            &cfg,
            EngineerStyle::Neutral,
            false,
            false,
            reqwest::Client::new(),
        )
        .unwrap();
        let request = AnswerRequest {
            turn_id: "turn-trunc".into(),
            mode: AnswerMode::Motivation,
            reply_language: ReplyLanguage {
                code: "es".into(),
                name: "Spanish".into(),
                explicit: true,
            },
            situation: SituationHeader::unknown(),
            transcript: Vec::new(),
            question: "Moment: Fuel coaching.".into(),
            snapshot: String::new(),
        };
        let err = answers
            .send_motivation(EngineerStyle::Neutral, false, request.clone())
            .await
            .expect_err("MaxTokens reply must be rejected so caller falls back to template");
        assert!(matches!(err, MotivationError::Other(_)), "{err:?}");

        // ContextWindowExceeded (e.g. OpenAI model_length / Ollama full context) must also reject.
        let ctx_chunk = json!({
            "model": "gpt-5-mini",
            "choices": [{"delta": {"content": "Box"}, "finish_reason": "model_length"}],
            "usage": {"prompt_tokens": 8000, "completion_tokens": 1}
        });
        let (url2, _) = mock_openai(vec![(
            200,
            format!("data: {ctx_chunk}\n\ndata: [DONE]\n\n"),
        )])
        .await;
        let mut cfg2 = ModelConfig::default();
        cfg2.set_provider(ModelProvider::OpenAi);
        cfg2.openai.base_url.set(Some(url2));
        cfg2.openai.model.set("gpt-5-mini".into());
        let answers2 = ByokAnswers::new(
            &cfg2,
            EngineerStyle::Neutral,
            false,
            false,
            reqwest::Client::new(),
        )
        .unwrap();
        let err2 = answers2
            .send_motivation(EngineerStyle::Neutral, false, request)
            .await
            .expect_err("ContextWindowExceeded reply must be rejected");
        assert!(matches!(err2, MotivationError::Other(_)), "{err2:?}");
    }
}
