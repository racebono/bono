//! Models run by Ollama (<https://ollama.com>), on this PC or another, through its chat API.

use super::{ModelOption, Reply, StopReason, Streamed, TurnRequest, Usage, text::TextSink};
use crate::{config::OllamaConfig, engineer::answer::transcript::Role};
use anyhow::{Context, bail};
use bono_i18n::t;
use futures::future::join_all;
use reqwest::{
    StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::{
    env::VarError,
    fmt::{self, Display, Formatter},
    num::NonZeroU32,
    time::Duration,
};

/// Where Ollama listens unless `OLLAMA_HOST` says otherwise.
const DEFAULT_HOST: &str = "http://127.0.0.1:11434";

/// The models pulled on Ollama at `host` (as `OLLAMA_HOST` says it: when `None`, `OLLAMA_HOST`,
/// or this PC), by name.
pub async fn models(
    host: Option<&str>,
    client: &reqwest::Client,
) -> anyhow::Result<Vec<ModelOption>> {
    #[derive(Deserialize)]
    struct Tags {
        #[serde(default)]
        models: Vec<Tag>,
    }

    #[derive(Deserialize)]
    struct Tag {
        name: String,
        #[serde(default)]
        size: Option<u64>,
    }

    let base_url = match host {
        Some(host) => host_url(host),
        None => default_base_url()?,
    };
    let mut request = client
        .get(format!("{base_url}/api/tags"))
        .timeout(Duration::from_secs(10));
    if let Some(api_key) = env("OLLAMA_API_KEY")? {
        request = request.bearer_auth(api_key);
    }

    let resp = request
        .send()
        .await
        .with_context(|| t!("provider.ollama_unreachable", url = base_url))?;
    if !resp.status().is_success() {
        return Err(ApiError::read(resp).await.into());
    }

    let tags = resp
        .json::<Tags>()
        .await
        .context("Ollama sent a list of models that couldn't be read")?;
    let mut models = tags
        .models
        .into_iter()
        .map(|tag| ModelOption {
            name: tag.name,
            size: tag.size,
            efforts: None,
        })
        .collect::<Vec<_>>();
    models.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(models)
}

/// A stateless single-turn Ollama client for BYOK Easy turns and commentary.
pub struct Client {
    client: reqwest::Client,
    base_url: String,
    headers: HeaderMap,
    model: String,
    think: Option<serde_json::Value>,
    can_think: tokio::sync::Mutex<Option<bool>>,
    context_length: NonZeroU32,
    max_tokens: NonZeroU32,
    keep_alive: Option<f64>,
    timeout: Duration,
}

impl Client {
    pub fn new(config: &OllamaConfig, client: reqwest::Client) -> anyhow::Result<Self> {
        let base_url = match config.host() {
            Some(host) => host_url(host).trim_end_matches('/').to_owned(),
            None => default_base_url()?,
        };
        let mut headers = HeaderMap::new();
        if let Some(api_key) = env("OLLAMA_API_KEY")? {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {api_key}"))?,
            );
        }
        let think = match config.effort().trim() {
            "" => None,
            "none" | "off" | "false" => Some(false.into()),
            "xhigh" | "max" => Some("high".into()),
            effort => Some(effort.into()),
        };
        Ok(Self {
            client,
            base_url,
            headers,
            model: config.model().clone(),
            think,
            can_think: tokio::sync::Mutex::new(None),
            context_length: *config.context_length(),
            max_tokens: *config.max_tokens(),
            keep_alive: *config.keep_alive(),
            timeout: Duration::from_mins(10),
        })
    }

    async fn can_think(&self) -> anyhow::Result<bool> {
        if self.think.is_none() {
            return Ok(false);
        }
        let mut cached = self.can_think.lock().await;
        if let Some(can_think) = *cached {
            return Ok(can_think);
        }
        #[derive(Serialize)]
        struct ShowRequest<'a> {
            model: &'a str,
        }
        #[derive(Deserialize)]
        struct ShowResponse {
            #[serde(default)]
            capabilities: Vec<String>,
        }
        let resp = self
            .client
            .post(format!("{}/api/show", self.base_url))
            .headers(self.headers.clone())
            .timeout(Duration::from_secs(10))
            .json(&ShowRequest { model: &self.model })
            .send()
            .await
            .with_context(|| t!("provider.ollama_unreachable", url = self.base_url))?;
        if !resp.status().is_success() {
            return Err(ApiError::read(resp).await.into());
        }
        let show = resp
            .json::<ShowResponse>()
            .await
            .context("Ollama sent a model description that couldn't be read")?;
        let can_think = show.capabilities.iter().any(|c| c == "thinking");
        if !can_think {
            log::info!("{} can't think: it answers straight away", self.model);
        }
        *cached = Some(can_think);
        Ok(can_think)
    }

    /// Runs one stateless turn (up to `req.max_tool_rounds` tool rounds plus a final tool-less
    /// round). Omits `tools` when `max_tool_rounds == 0` and on the final round.
    pub async fn run_turn(
        &self,
        req: TurnRequest<'_>,
        on_event: &mut (dyn FnMut(Streamed<'_>) + Send),
    ) -> anyhow::Result<Reply> {
        let think = match self.can_think().await? {
            true => self.think.clone(),
            false => None,
        };
        let mut messages = Vec::new();
        if !req.system.trim().is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": &*req.system,
            }));
        }
        for entry in req.messages {
            messages.push(serde_json::json!({
                "role": match entry.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                },
                "content": entry.text,
            }));
        }
        let offered_tools: Vec<RequestTool> = req
            .tool_defs
            .iter()
            .map(|tool| RequestTool {
                r#type: "function",
                function: RequestFunction {
                    name: tool.name.clone(),
                    description: Some(tool.description.clone()),
                    parameters: tool.input_schema.clone(),
                },
            })
            .collect();
        let mut body = RequestBody {
            model: self.model.clone(),
            messages,
            tools: Vec::new(),
            stream: true,
            think,
            options: RequestOptions {
                num_ctx: self.context_length,
                num_predict: self.max_tokens,
            },
            keep_alive: self.keep_alive,
        };
        let mut sink = TextSink::new(on_event);
        let mut turn_usage = Usage::default();

        for round in 0..=req.max_tool_rounds {
            let last = round == req.max_tool_rounds;
            body.tools = if last { Vec::new() } else { offered_tools.clone() };
            sink.start_response();
            let response = self.post(&body, &mut sink).await?;
            sink.end_block();

            let model = response.model.unwrap_or_else(|| body.model.clone());
            let cached = response.prompt_eval_cached_count;
            turn_usage += Usage {
                input_tokens: response.prompt_eval_count.saturating_sub(cached),
                cache_write_tokens: 0,
                cache_read_tokens: cached,
                output_tokens: response.eval_count,
            };
            let calls = response.tool_calls;
            let ctx = u64::from(self.context_length.get());
            if response.done_reason.as_deref() == Some("stop") && response.prompt_eval_count >= ctx
            {
                log::warn!(
                    "Ollama prompt ({} tokens) reached the {ctx}-token context window \
                     (`num_ctx`): earlier messages may have been truncated",
                    response.prompt_eval_count
                );
            }
            let stop = match response.done_reason.as_deref() {
                Some("stop") if !calls.is_empty() => None,
                Some("stop") => Some(StopReason::EndTurn),
                Some("length") if response.prompt_eval_count + response.eval_count >= ctx => {
                    Some(StopReason::ContextWindowExceeded)
                }
                Some("length") => Some(StopReason::MaxTokens),
                other => bail!("Unexpected stop reason from Ollama: {other:?}"),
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
                log::warn!("Ollama called tools on its final tool-less round: they don't run");
                return Ok(Reply {
                    text: std::mem::take(&mut sink.text),
                    stop: StopReason::EndTurn,
                    usage: turn_usage,
                    model,
                });
            }

            let mut message = serde_json::json!({
                "role": "assistant",
                "content": response.content,
            });
            if !response.thinking.is_empty() {
                message["thinking"] = response.thinking.into();
            }
            message["tool_calls"] = calls.clone().into();
            body.messages.push(message);

            let inputs = calls
                .iter()
                .map(|call| match &call["function"]["arguments"] {
                    serde_json::Value::String(json) => {
                        serde_json::from_str(json).unwrap_or(serde_json::Value::Null)
                    }
                    arguments => arguments.clone(),
                })
                .collect::<Vec<_>>();
            let called = calls
                .iter()
                .zip(&inputs)
                .map(|(call, input)| {
                    (call["function"]["name"].as_str().unwrap_or_default(), input)
                })
                .collect::<Vec<_>>();
            sink.before_tools(&called);
            let results = join_all(calls.iter().zip(&inputs).map(|(call, input)| {
                let name = call["function"]["name"].as_str().unwrap_or_default().to_owned();
                let handled = req.tools.handle(&name, input);
                let id = call.get("id").cloned();
                async move {
                    let content = match handled.await {
                        Ok(content) => content,
                        Err(e) => format!("Error: {e:#}"),
                    };
                    let mut result = serde_json::json!({
                        "role": "tool",
                        "tool_name": name,
                        "content": content,
                    });
                    if let Some(id) = id {
                        result["tool_call_id"] = id;
                    }
                    result
                }
            }))
            .await;
            body.messages.extend(results);
        }
        unreachable!("loop returns on final round")
    }

    async fn post(&self, body: &RequestBody, sink: &mut TextSink<'_>) -> anyhow::Result<Response> {
        let raw = serde_json::to_vec(body)?;
        let mut resp = self
            .client
            .post(format!("{}/api/chat", self.base_url))
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .timeout(self.timeout)
            .body(raw)
            .send()
            .await
            .with_context(|| t!("provider.ollama_unreachable", url = self.base_url))?;
        if !resp.status().is_success() {
            return Err(ApiError::read(resp).await.into());
        }
        let mut response = Response::default();
        let mut line = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .context("Ollama's response stream failed")?
        {
            for &byte in chunk.iter() {
                if byte != b'\n' {
                    line.push(byte);
                    continue;
                }
                if response.chunk(&line, sink)? {
                    return Ok(response);
                }
                line.clear();
            }
        }
        if response.chunk(&line, sink)? {
            return Ok(response);
        }
        bail!("Ollama's response stream ended before the message did")
    }
}

/// A response put together from its stream.
#[derive(Default)]
struct Response {
    model: Option<String>,
    content: String,
    thinking: String,
    tool_calls: Vec<serde_json::Value>,
    done_reason: Option<String>,
    /// Every token of the prompt, those read from the cache included
    prompt_eval_count: u64,
    prompt_eval_cached_count: u64,
    eval_count: u64,
}

impl Response {
    /// One line of the stream. Returns whether the response is complete.
    fn chunk(&mut self, line: &[u8], sink: &mut TextSink<'_>) -> anyhow::Result<bool> {
        #[derive(Deserialize)]
        struct Chunk {
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            message: Option<ChunkMessage>,
            #[serde(default)]
            done: bool,
            #[serde(default)]
            done_reason: Option<String>,
            #[serde(default)]
            prompt_eval_count: u64,
            #[serde(default)]
            prompt_eval_cached_count: u64,
            #[serde(default)]
            eval_count: u64,
            #[serde(default)]
            error: Option<String>,
        }

        #[derive(Deserialize)]
        struct ChunkMessage {
            #[serde(default)]
            content: String,
            #[serde(default)]
            thinking: String,
            #[serde(default)]
            tool_calls: Vec<serde_json::Value>,
        }

        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(false);
        }

        let chunk = serde_json::from_slice::<Chunk>(line)
            .context("Ollama sent a stream chunk that couldn't be read")?;
        if let Some(error) = chunk.error {
            bail!("Ollama error: {error}");
        }

        if let Some(message) = chunk.message {
            sink.push(&message.content);
            self.content.push_str(&message.content);
            self.thinking.push_str(&message.thinking);
            self.tool_calls.extend(message.tool_calls);
        }
        if chunk.model.is_some() {
            self.model = chunk.model;
        }
        if chunk.done {
            self.done_reason = chunk.done_reason;
            self.prompt_eval_count = chunk.prompt_eval_count;
            self.prompt_eval_cached_count = chunk.prompt_eval_cached_count;
            self.eval_count = chunk.eval_count;
        }
        Ok(chunk.done)
    }
}

/// An error Ollama answered with.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: Option<String>,
}

impl ApiError {
    async fn read(resp: reqwest::Response) -> Self {
        #[derive(Deserialize)]
        struct Body {
            error: String,
        }

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let message = match serde_json::from_str::<Body>(&body) {
            Ok(body) => Some(body.error),
            Err(_) => Some(body).filter(|body| !body.trim().is_empty()),
        };
        Self { status, message }
    }
}

impl Display for ApiError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "Ollama error {}", self.status)?;
        if let Some(message) = &self.message {
            write!(f, ": {message}")?;
        }
        if self.status == StatusCode::NOT_FOUND {
            f.write_str(t!("provider.ollama_pull_hint"))?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

fn env(name: &str) -> anyhow::Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) | Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(s)) => {
            bail!("environment variable was not valid unicode: {:?}", s)
        }
    }
}

/// Where Ollama is without a host given: `OLLAMA_HOST`, or this PC.
fn default_base_url() -> anyhow::Result<String> {
    Ok(match env("OLLAMA_HOST")? {
        Some(host) => host_url(&host),
        None => DEFAULT_HOST.to_owned(),
    })
}

/// `OLLAMA_HOST` as the `ollama` command reads it: a host, with or without a scheme or port
/// (`0.0.0.0`, where the server listens on every address, is reached on this PC).
fn host_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    let (scheme, rest) = match host.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => ("http", host),
    };
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, String::new()),
    };

    // An IPv6 address's colons aren't a port's
    let has_port = match host.rfind(']') {
        Some(end) => host[end..].contains(':'),
        None => host.contains(':'),
    };
    let host = match host {
        "" | "0.0.0.0" => "127.0.0.1",
        host => host,
    };
    let port = match (has_port, scheme) {
        (true, _) => "",
        (false, "https") => ":443",
        (false, _) => ":11434",
    };
    format!("{scheme}://{host}{port}{path}")
}

#[derive(Serialize)]
struct RequestBody {
    model: String,
    /// Each message as it's sent: the model's own are kept as received
    messages: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<RequestTool>,
    /// Always: answers are spoken as they're written
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    think: Option<serde_json::Value>,
    options: RequestOptions,
    /// Seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<f64>,
}

#[derive(Serialize)]
struct RequestOptions {
    num_ctx: NonZeroU32,
    num_predict: NonZeroU32,
}

#[derive(Clone, Serialize)]
struct RequestTool {
    r#type: &'static str,
    function: RequestFunction,
}

#[derive(Clone, Serialize)]
struct RequestFunction {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    parameters: serde_json::Value,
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

    /// Answers each request with the next of `responses` (status and body: lines of JSON are a
    /// stream), and records each request's path and body. Past the last one, accepts connections
    /// and never answers.
    async fn mock(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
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
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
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
                    .push((path, serde_json::from_slice(&buf[body_start..]).unwrap()));

                let Some((status, body)) = responses.next() else {
                    held.push(stream);
                    continue;
                };
                let response = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: application/x-ndjson\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        (url, requests)
    }

    /// A streamed response: `pieces` of text, then `calls`, then the end.
    fn stream(pieces: &[&str], calls: Value, done_reason: &str) -> (u16, String) {
        let mut lines = pieces
            .iter()
            .map(|piece| {
                json!({"model": "qwen3.5:9b", "message": {"role": "assistant", "content": piece}, "done": false})
            })
            .collect::<Vec<_>>();
        if calls != Value::Null {
            lines.push(json!({"model": "qwen3.5:9b", "message": {"role": "assistant", "content": "", "tool_calls": calls}, "done": false}));
        }
        lines.push(json!({
            "model": "qwen3.5:9b",
            "message": {"role": "assistant", "content": ""},
            "done": true,
            "done_reason": done_reason,
            "prompt_eval_count": 300,
            "prompt_eval_cached_count": 200,
            "eval_count": 20,
        }));
        let lines = lines.iter().map(Value::to_string).collect::<Vec<_>>();
        (200, lines.join("\n") + "\n")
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

    fn test_client(url: &str, effort: Option<&str>) -> Client {
        let mut cfg = OllamaConfig::default();
        cfg.host.set(Some(url.to_owned()));
        cfg.model.set("qwen3.5:9b".into());
        cfg.effort.set(effort.unwrap_or_default().to_owned());
        Client::new(&cfg, reqwest::Client::new()).unwrap()
    }

    fn lookup_tools(calls: &Arc<AtomicUsize>) -> (Tools, Vec<ToolDef>) {
        let mut tools = Tools::default();
        let schema = json!({"type": "object", "properties": {"what": {"type": "string"}}});
        tools.insert("lookup", Lookup(calls.clone()));
        let defs = vec![ToolDef {
            name: "lookup".into(),
            description: "Looks things up".into(),
            input_schema: schema,
        }];
        (tools, defs)
    }

    async fn run_streaming(
        client: &Client,
        tools: &Tools,
        tool_defs: &[ToolDef],
        question: &str,
    ) -> anyhow::Result<(Reply, Vec<String>)> {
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
                    tool_result_note: None,
                    max_tool_rounds: 2,
                    max_retries: 0,
                },
                &mut |event| {
                    if let Streamed::Text(piece) = event {
                        pieces.push(piece.to_owned())
                    }
                },
            ),
        )
        .await
        .expect("timed out")?;
        Ok((reply, pieces))
    }

    #[tokio::test]
    async fn streams_tools_between_the_texts() {
        let (url, _) = mock(vec![
            stream(
                &["Let me ", "check."],
                json!([{"id": "call_1", "function": {"index": 0, "name": "lookup", "arguments": {"what": "gap"}}}]),
                "stop",
            ),
            stream(&["\n", "The gap ", "is 1.2s."], Value::Null, "stop"),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url, None);
        let messages = [TranscriptEntry {
            role: Role::User,
            text: "Gap?".into(),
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
                    max_retries: 0,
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
                "Let me check.\n\n".into(),
                vec![r#"lookup {"what":"gap"}"#.to_owned()],
                "The gap is 1.2s.".into()
            )
        );
        assert_eq!(events.iter().flatten().cloned().collect::<String>(), reply.text);
    }

    #[tokio::test]
    async fn runs_tool_calls_and_streams_the_text() {
        let (url, requests) = mock(vec![
            stream(
                &["Let me ", "check."],
                json!([{"id": "call_1", "function": {"index": 0, "name": "lookup", "arguments": {"what": "gap"}}}]),
                "stop",
            ),
            stream(&["\n", "The gap ", "is 1.2s."], Value::Null, "stop"),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url, None);

        let (reply, pieces) = run_streaming(&client, &tools, &defs, "Gap?").await.unwrap();
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert_eq!(reply.text, "Let me check.\n\nThe gap is 1.2s.");
        assert_eq!(pieces.concat(), reply.text);
        assert_eq!(reply.model, "qwen3.5:9b");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 200,
                cache_write_tokens: 0,
                cache_read_tokens: 400,
                output_tokens: 40,
            }
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let (path, first) = &requests[0];
        assert_eq!(path, "/api/chat");
        assert_eq!(first["stream"], true);
        assert!(first.get("think").is_none());
        assert_eq!(first["tools"][0]["type"], "function");
        assert_eq!(first["tools"][0]["function"]["name"], "lookup");
        assert_eq!(first["messages"][0]["role"], "system");
        assert_eq!(first["options"]["num_ctx"], 32768);

        let messages = requests[1].1["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "Let me check.");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_name"], "lookup");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
        assert_eq!(messages[3]["content"], "looked up \"gap\"");
    }

    #[tokio::test]
    async fn thinks_only_on_models_that_can() {
        let show = |capabilities: Value| (200, json!({"capabilities": capabilities}).to_string());
        let (url, requests) = mock(vec![
            show(json!(["completion", "tools", "thinking"])),
            stream(&["Box."], Value::Null, "stop"),
            stream(&["Stay out."], Value::Null, "stop"),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url, Some("max"));
        run_streaming(&client, &tools, &defs, "Pit?").await.unwrap();
        run_streaming(&client, &tools, &defs, "Pit?").await.unwrap();

        let requests = requests.lock().unwrap();
        // Asked once
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].0, "/api/show");
        assert_eq!(requests[0].1["model"], "qwen3.5:9b");
        assert_eq!(requests[1].1["think"], "high");
        assert_eq!(requests[2].1["think"], "high");
        drop(requests);

        let (url, requests) = mock(vec![
            show(json!(["completion", "tools"])),
            stream(&["Box."], Value::Null, "stop"),
        ])
        .await;
        let client = test_client(&url, Some("low"));
        run_streaming(&client, &tools, &defs, "Pit?").await.unwrap();
        assert!(requests.lock().unwrap()[1].1.get("think").is_none());
    }

    #[tokio::test]
    async fn tells_cut_off_answers_from_a_full_conversation() {
        let (url, _) = mock(vec![
            stream(&["Box, box"], Value::Null, "length"),
            stream(&["Box"], Value::Null, "length"),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let mut client = test_client(&url, None);
        let (reply, _) = run_streaming(&client, &tools, &defs, "Pit?").await.unwrap();
        assert_eq!(reply.stop, StopReason::MaxTokens);

        // 300 prompt and 20 written fill a 320-token window
        client.context_length = NonZeroU32::new(320).unwrap();
        let (reply, _) = run_streaming(&client, &tools, &defs, "Pit?").await.unwrap();
        assert_eq!(reply.stop, StopReason::ContextWindowExceeded);
    }

    #[tokio::test]
    async fn doesnt_run_tool_calls_that_were_cut_off() {
        let (url, _) = mock(vec![stream(
            &[],
            json!([{"function": {"name": "lookup", "arguments": {"what": "gap"}}}]),
            "length",
        )])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url, None);
        let (reply, _) = run_streaming(&client, &tools, &defs, "Gap?").await.unwrap();
        assert_eq!(reply.stop, StopReason::MaxTokens);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn reports_errors() {
        let (url, _) = mock(vec![
            (404, json!({"error": "model 'nope' not found"}).to_string()),
            (
                200,
                json!({"model": "qwen3.5:9b", "message": {"role": "assistant", "content": "Bo"}, "done": false}).to_string()
                    + "\n"
                    + &json!({"error": "out of memory"}).to_string()
                    + "\n",
            ),
            (200, json!({"model": "qwen3.5:9b", "message": {"role": "assistant", "content": "Bo"}, "done": false}).to_string()),
        ])
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let client = test_client(&url, None);

        let error = run_streaming(&client, &tools, &defs, "Pit?")
            .await
            .unwrap_err();
        let error = error.downcast_ref::<ApiError>().unwrap();
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        assert_eq!(error.message.as_deref(), Some("model 'nope' not found"));

        let error = run_streaming(&client, &tools, &defs, "Pit?")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("out of memory"), "{error:#}");

        let error = run_streaming(&client, &tools, &defs, "Pit?")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("ended before"), "{error:#}");
    }

    #[test]
    fn reads_the_host_like_ollama() {
        assert_eq!(host_url("0.0.0.0"), "http://127.0.0.1:11434");
        assert_eq!(host_url("192.168.1.5"), "http://192.168.1.5:11434");
        assert_eq!(host_url("pc:8080"), "http://pc:8080");
        assert_eq!(host_url("https://ollama.com"), "https://ollama.com:443");
        assert_eq!(host_url("http://[::1]"), "http://[::1]:11434");
        assert_eq!(host_url("http://[::1]:9000/"), "http://[::1]:9000");
    }

    /// The models pulled on the Ollama running on this PC.
    #[tokio::test]
    #[ignore]
    async fn lists_the_pulled_models() {
        let models = models(None, &reqwest::Client::new()).await.unwrap();
        println!("{models:#?}");
        assert!(models.iter().all(|model| model.size.is_some()));
    }

    /// Against the Ollama running on this PC, with a model that's been pulled (`OLLAMA_MODEL`,
    /// default `qwen3.5:9b`).
    #[tokio::test]
    #[ignore]
    async fn answers_from_ollama() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tools, defs) = lookup_tools(&calls);
        let mut cfg = OllamaConfig::default();
        cfg.model
            .set(std::env::var("OLLAMA_MODEL").unwrap_or_else(|_| "qwen3.5:9b".into()));
        cfg.effort.set("none".into());
        let client = Client::new(&cfg, reqwest::Client::new()).unwrap();
        let (reply, pieces) = run_streaming(
            &client,
            &tools,
            &defs,
            "Look up the gap, then tell me it.",
        )
        .await
        .unwrap();

        println!("{reply:#?}\n{pieces:?}");
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert!(calls.load(Ordering::Relaxed) > 0);
        assert_eq!(pieces.concat(), reply.text);
    }

    #[tokio::test]
    async fn stateless_client_caches_thinking_check_and_omits_tools_when_zero_rounds() {
        use crate::engineer::answer::{
            prompt::ToolDef,
            transcript::{Role, TranscriptEntry},
        };

        let (url, requests) = mock(vec![
            (200, json!({"capabilities": ["thinking"]}).to_string()),
            stream(&["Best lap."], Value::Null, "stop"),
            stream(
                &["Two seconds."],
                json!([{"id": "c1", "function": {"name": "lookup", "arguments": {"what": "gap"}}}]),
                "stop",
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
        let mut cfg = OllamaConfig::default();
        cfg.host.set(Some(url));
        cfg.effort.set("low".into());
        let client = Client::new(&cfg, reqwest::Client::new()).unwrap();
        let messages = vec![TranscriptEntry {
            role: Role::User,
            text: "Gap?".into(),
        }];

        let first = client
            .run_turn(
                crate::provider::TurnRequest {
                    system: "Easy".into(),
                    messages: &messages,
                    tool_defs: &tool_defs,
                    tools: &tools,
                    tool_result_note: None,
                    max_tool_rounds: 0,
                    max_retries: 0,
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(first.text, "Best lap.");

        let second = client
            .run_turn(
                crate::provider::TurnRequest {
                    system: "Easy".into(),
                    messages: &messages,
                    tool_defs: &tool_defs,
                    tools: &tools,
                    tool_result_note: None,
                    max_tool_rounds: 0,
                    max_retries: 0,
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(second.stop, StopReason::EndTurn);
        assert_eq!(second.text, "Two seconds.");
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].0, "/api/show");
        assert_eq!(reqs[1].0, "/api/chat");
        assert_eq!(reqs[2].0, "/api/chat");
        assert!(reqs[1].1.get("tools").is_none());
        assert!(reqs[2].1.get("tools").is_none());
    }
}
