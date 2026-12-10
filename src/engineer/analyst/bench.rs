//! The analyst's model benchmark (`ENGINEER_V2_ANALYST.md`, "Model Selection & Benchmarking
//! Process"): frozen race cases run on the shortlisted models through the worker's own tool loop
//! (`worker::take_turns`: its 4-call cap, its 5 turns, its tool handling), the analyst's own
//! prompt and tools, and the brief's own validation, so a model scores as it would in a race.
//!
//! It calls the providers' APIs directly, as `bono-web` would: Anthropic's Messages API, OpenAI's
//! Responses API and Gemini's `generateContent`, with `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and
//! `GEMINI_API_KEY`. It spends money, so it's an ignored test, run by hand:
//!
//! ```text
//! BENCH_CASES=<dir> BENCH_MODELS=gpt-6.2-sol:medium,gemini-4-neon:low BENCH_REPEATS=3 \
//!   BENCH_OUT=<file.jsonl> just test analyst_bench_run -- --ignored --nocapture
//! ```
//!
//! Each wake's race is read from its recording as the analyst reads it in a race, and its plans
//! are scored by the strategy engine run on that recording: the search from the recording's last
//! root, stopped at the races a query replays, so every model is answered from the same races.
//!
//! - `BENCH_CASES`: a directory of case bundles, one JSON file each ([`CaseFile`]). The held-out
//!   wrenches live outside the repository: run them with `BENCH_CASES` set to `BONO_WRENCH_DIR`.
//! - `BENCH_MODELS`: `alias:effort` points, comma separated, the aliases from [`MODELS`]. A
//!   model's API id can be overridden with `BENCH_MODEL_ID_<ALIAS>` (e.g. `BENCH_MODEL_ID_GPT_6_2_SOL`).
//!   Unset, no model runs: each wake's digest is printed instead (to write and check cases), and
//!   then the export below.
//! - `BENCH_REPEATS` (default 1): runs of each case on each point.
//! - `BENCH_FIRST_REPEAT` (default 1): the first run's number, to add later repeats to a
//!   `BENCH_OUT` that already holds the earlier ones.
//! - `BENCH_OUT`: the JSON Lines file each wake's [`BenchRow`] is appended to (Layer A checks,
//!   tokens, latency, cost, Layer C answers).
//! - `BENCH_EXPORT_BLIND`: a directory to write blind grading packets to from every row in
//!   `BENCH_OUT` (Layer B): one markdown file per case and wake, models behind opaque ids. The key
//!   mapping them back is written beside the directory, outside it, as
//!   `<BENCH_EXPORT_BLIND>.key.json`, so handing graders the directory doesn't hand them the key.
//! - `BENCH_LAYER_C_MODEL` (default `claude-haiku-5-5`): the fast answer model of Layer C, at
//!   `low` effort.

use super::{
    brief::{AnalystOutput, Brief, BriefCheckState, BriefSnapshot},
    client::{
        AnalystClient, AnalystError, AnalystToolCall, AnalystTurnRequest, AnalystTurnResponse,
        AnalystUsage, TURN_TIMEOUT,
    },
    digest::{
        DEFAULT_MAX_RIVALS, DigestInput, LastProactiveCall, PilotRemark, SpotterNote, WakeContext,
        build_digest,
    },
    gate::WakeReason,
    plan::CustomPlan,
    session::{read_digest_input, score_with_engine},
    worker::{
        BriefMirror, DerivedSqlExecutor, DigestSource, StrategyScorer, WorkerDeps, take_turns,
    },
};
use crate::{
    engineer::{
        pit::{current_text, options_text},
        strategy::{
            Move,
            search::{CustomPlan as EnginePlan, SearchConfig},
        },
        tool::{BriefRow, Engineer as EngineerTool},
    },
    sim::pit::{CornerMenu, PitMenu, PitService, Resolved, Tyre},
    sqlite::{Database, pool::Pool},
};
use anyhow::{Context, anyhow};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    num::NonZeroUsize,
    ops::AddAssign,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Most tokens an Anthropic turn may write, thinking included. The Messages API requires the
/// field; other providers' defaults are left alone.
const ANTHROPIC_MAX_TOKENS: u64 = 32_000;

/// Anthropic's 5-minute cache writes cost this many times the input price
/// (https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
const CACHE_WRITE_PREMIUM: f64 = 1.25;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Provider {
    Anthropic,
    OpenAi,
    Gemini,
}

impl Provider {
    fn base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
        }
    }

    fn key_var(self) -> &'static str {
        match self {
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
        }
    }
}

/// A shortlisted model (`ENGINEER_V2_ANALYST.md`, "Shortlist")
struct ModelInfo {
    alias: &'static str,
    provider: Provider,
    /// The API's model id, checked against the provider's model list (see [`MODELS`])
    id: &'static str,
    /// US dollars per million tokens: input, cached input, output (thinking included)
    price: [f64; 3],
}

/// The shortlist. Ids and prices as the providers' docs gave them on 2026-12-04, standard tier:
/// - Claude Fable 5.2: https://platform.claude.com/docs/en/about-claude/models/overview and
///   https://platform.claude.com/docs/en/about-claude/pricing (cache reads $0.20)
/// - Claude Sonnet 5.5: the same pages, on 2026-12-05 (cache reads $0.10)
/// - GPT-6.2 Sol and Astra: https://developers.openai.com/api/docs/models and
///   https://developers.openai.com/api/docs/pricing (input up to 272K tokens)
/// - Gemini 4 Neon: https://aistudio.google.com/docs/models and
///   https://aistudio.google.com/docs/pricing (implicit caching only)
const MODELS: [ModelInfo; 5] = [
    ModelInfo {
        alias: "fable-5.2",
        provider: Provider::Anthropic,
        id: "claude-fable-5-2",
        price: [8.0, 0.20, 40.0],
    },
    ModelInfo {
        alias: "sonnet-5.5",
        provider: Provider::Anthropic,
        id: "claude-sonnet-5-5",
        price: [2.0, 0.10, 10.0],
    },
    ModelInfo {
        alias: "gpt-6.2-sol",
        provider: Provider::OpenAi,
        id: "gpt-6.2-sol",
        price: [2.0, 0.10, 10.0],
    },
    ModelInfo {
        alias: "gpt-6.2-astra",
        provider: Provider::OpenAi,
        id: "gpt-6.2-astra",
        price: [8.0, 0.40, 40.0],
    },
    ModelInfo {
        alias: "gemini-4-neon",
        provider: Provider::Gemini,
        id: "gemini-4-neon",
        price: [3.0, 0.15, 15.0],
    },
];

/// One `alias:effort` point of `BENCH_MODELS`
struct BenchModel {
    /// As given, e.g. `gpt-6.2-sol:medium`
    label: String,
    info: &'static ModelInfo,
    id: String,
    /// Passed as is: Anthropic's `output_config.effort`, OpenAI's `reasoning.effort`, Gemini's
    /// `thinkingConfig.thinkingLevel`
    effort: String,
}

/// The points in `spec`, ids overridden from the environment by `id_var`
fn parse_models(
    spec: &str,
    id_var: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Vec<BenchModel>> {
    let points = spec.split(',').map(str::trim).filter(|p| !p.is_empty());
    points
        .map(|point| {
            let (alias, effort) =
                (point.split_once(':')).with_context(|| format!("{point:?} isn't alias:effort"))?;
            let info = (MODELS.iter().find(|m| m.alias == alias))
                .with_context(|| format!("unknown model {alias:?}"))?;
            let var = format!(
                "BENCH_MODEL_ID_{}",
                alias
                    .to_uppercase()
                    .replace(|c: char| !c.is_alphanumeric(), "_")
            );
            Ok(BenchModel {
                label: point.to_owned(),
                info,
                id: id_var(&var).unwrap_or_else(|| info.id.to_owned()),
                effort: effort.to_owned(),
            })
        })
        .collect()
}

/// Tokens as the providers bill them, summed over a wake's turns
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct TokenUsage {
    /// Input read uncached, not counting cache writes
    input: u64,
    cached_input: u64,
    /// Anthropic's cache writes (input at a premium)
    cache_write: u64,
    /// All output, thinking included
    output: u64,
    /// The thinking part of `output`
    thinking: u64,
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, other: Self) {
        self.input += other.input;
        self.cached_input += other.cached_input;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.thinking += other.thinking;
    }
}

impl TokenUsage {
    fn cost_usd(&self, [input, cached, output]: [f64; 3]) -> f64 {
        (self.input as f64 * input
            + self.cached_input as f64 * cached
            + self.cache_write as f64 * input * CACHE_WRITE_PREMIUM
            + self.output as f64 * output)
            / 1e6
    }
}

/// What a wake's turns carry from one to the next (as `bono-web`'s signed `turn_state` would):
/// the tools of its first turn, and the conversation in the provider's own shape, every item the
/// model returned kept as it came (reasoning, thought signatures, thinking blocks)
#[derive(Serialize, Deserialize)]
struct History {
    tools: Value,
    items: Vec<Value>,
}

/// A provider's answer to one turn
struct Reply {
    /// The items to add to the history, unchanged
    items: Vec<Value>,
    calls: Vec<AnalystToolCall>,
    text: String,
    usage: TokenUsage,
}

/// A Gemini function call without an id gets one of these, and its response is sent without
const NO_ID: &str = "bench-call-";

/// One model on one provider, as an [`AnalystClient`]. Its tokens add up in `usage`.
struct ProviderClient {
    http: reqwest::Client,
    provider: Provider,
    base_url: String,
    key: String,
    model: String,
    effort: String,
    usage: Mutex<TokenUsage>,
}

impl AnalystClient for ProviderClient {
    fn turn(
        &self,
        request: AnalystTurnRequest,
    ) -> BoxFuture<'_, Result<AnalystTurnResponse, AnalystError>> {
        Box::pin(self.send(request))
    }
}

impl ProviderClient {
    fn new(provider: Provider, base_url: &str, key: &str, model: &str, effort: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            provider,
            base_url: base_url.trim_end_matches('/').to_owned(),
            key: key.to_owned(),
            model: model.to_owned(),
            effort: effort.to_owned(),
            usage: Mutex::default(),
        }
    }

    fn usage(&self) -> TokenUsage {
        *self.usage.lock().unwrap()
    }

    async fn send(&self, request: AnalystTurnRequest) -> Result<AnalystTurnResponse, AnalystError> {
        let invalid = |e: String| AnalystError::InvalidResponse(e);
        let mut history = match &request.turn_state {
            Some(state) => serde_json::from_str(state).map_err(|e| invalid(e.to_string()))?,
            None => History {
                tools: request.tools.clone(),
                items: Vec::new(),
            },
        };
        history.items.extend(self.user_items(&request));
        // The turn without tools keeps them declared but forbids calling them, so the history's
        // calls still match a declared tool
        let tools_allowed = request.tools.as_array().is_some_and(|t| !t.is_empty());
        let body = self.body(&request.system, &history, tools_allowed);
        let reply = self.read(&self.post(&body).await?).map_err(invalid)?;

        history.items.extend(reply.items);
        *self.usage.lock().unwrap() += reply.usage;
        let usage = AnalystUsage {
            input_tokens: reply.usage.input + reply.usage.cache_write,
            cached_input_tokens: reply.usage.cached_input,
            output_tokens: reply.usage.output,
        };
        if !reply.calls.is_empty() {
            return Ok(AnalystTurnResponse::ToolCalls {
                tool_calls: reply.calls,
                turn_state: serde_json::to_string(&history).map_err(|e| invalid(e.to_string()))?,
                usage,
            });
        }
        // Structured output asks for this JSON, but it's read and checked here all the same
        let output = serde_json::from_str(reply.text.trim())
            .map_err(|e| invalid(format!("the answer isn't the analyst's output: {e}")))?;
        Ok(AnalystTurnResponse::Final { output, usage })
    }

    /// The turn's new user items: the digest, or the tools' results
    fn user_items(&self, request: &AnalystTurnRequest) -> Vec<Value> {
        let mut items = Vec::new();
        if let Some(input) = &request.input {
            items.push(match self.provider {
                Provider::Gemini => json!({"role": "user", "parts": [{"text": input}]}),
                _ => json!({"role": "user", "content": input}),
            });
        }
        if request.tool_results.is_empty() {
            return items;
        }
        // OpenAI and Gemini have no error flag: an error says so in its text
        let text = |content: &str, is_error| match is_error {
            true => format!("error: {content}"),
            false => content.to_owned(),
        };
        let results = request.tool_results.iter();
        match self.provider {
            // https://platform.claude.com/docs/en/agents-and-tools/tool-use/overview: every result
            // of a turn in one user message
            Provider::Anthropic => items.push(json!({
                "role": "user",
                "content": results.map(|r| json!({
                    "type": "tool_result",
                    "tool_use_id": r.tool_call_id,
                    "content": r.content,
                    "is_error": r.is_error,
                })).collect::<Vec<_>>(),
            })),
            // https://developers.openai.com/api/docs/guides/function-calling
            Provider::OpenAi => items.extend(results.map(|r| {
                json!({
                    "type": "function_call_output",
                    "call_id": r.tool_call_id,
                    "output": text(&r.content, r.is_error),
                })
            })),
            // https://aistudio.google.com/docs/function-calling.md?generate-content=true: the
            // call's id back, the result under `result`
            Provider::Gemini => items.push(json!({
                "role": "user",
                "parts": results.map(|r| {
                    let mut response = json!({
                        "name": r.name,
                        "response": {"result": text(&r.content, r.is_error)},
                    });
                    if !r.tool_call_id.starts_with(NO_ID) {
                        response["id"] = json!(r.tool_call_id);
                    }
                    json!({"functionResponse": response})
                }).collect::<Vec<_>>(),
            })),
        }
        items
    }

    /// The request body. The tools come in the analyst's shape (`prompt::analyst_tool_schemas`:
    /// name, description, input_schema), which is Anthropic's own.
    fn body(&self, system: &str, history: &History, tools_allowed: bool) -> Value {
        let tools = history.tools.as_array().cloned().unwrap_or_default();
        let schema = output_schema(self.provider);
        match self.provider {
            // https://platform.claude.com/docs/en/api/messages/create: `output_config.effort`
            // (low to max) and `output_config.format` (json_schema). Thinking isn't set: Fable 5.2
            // always thinks and Sonnet 5.5 defaults to adaptive; neither accepts `disabled`. The
            // top-level `cache_control` caches the prefix as `bono-web` would
            // (https://platform.claude.com/docs/en/build-with-claude/prompt-caching).
            Provider::Anthropic => {
                let mut body = json!({
                    "model": self.model,
                    "max_tokens": ANTHROPIC_MAX_TOKENS,
                    "system": system,
                    "messages": history.items,
                    "output_config": {
                        "effort": self.effort,
                        "format": {"type": "json_schema", "schema": schema},
                    },
                    "cache_control": {"type": "ephemeral"},
                });
                if !tools.is_empty() {
                    body["tools"] = json!(tools);
                    if !tools_allowed {
                        body["tool_choice"] = json!({"type": "none"});
                    }
                }
                body
            }
            // https://developers.openai.com/api/reference/resources/responses/methods/create and
            // https://developers.openai.com/api/docs/guides/reasoning: `store: false`, so every
            // output item (reasoning with its encrypted content) is sent back in order. Tools are
            // `strict: false`: the analyst's have optional fields, which strict mode can't have.
            Provider::OpenAi => {
                let mut body = json!({
                    "model": self.model,
                    "instructions": system,
                    "input": history.items,
                    "reasoning": {"effort": self.effort},
                    "text": {"format": {
                        "type": "json_schema",
                        "name": "analyst_output",
                        "schema": schema,
                        "strict": true,
                    }},
                    "store": false,
                });
                if !tools.is_empty() {
                    body["tools"] = (tools.iter())
                        .map(|t| {
                            json!({
                                "type": "function",
                                "name": t["name"],
                                "description": t["description"],
                                "parameters": t["input_schema"],
                                "strict": false,
                            })
                        })
                        .collect();
                    if !tools_allowed {
                        body["tool_choice"] = json!("none");
                    }
                }
                body
            }
            // https://aistudio.google.com/docs/thinking.md?generate-content=true (thinkingLevel),
            // https://aistudio.google.com/docs/structured-output.md?generate-content=true
            // (responseFormat, with function calling on Gemini 4), and the API reference's
            // FunctionDeclaration (https://aistudio.google.com/api-reference/caching):
            // `parametersJsonSchema` takes JSON Schema, which `parameters` (OpenAPI) can't hold
            // in full (`additionalProperties`).
            Provider::Gemini => {
                let mut body = json!({
                    "systemInstruction": {"parts": [{"text": system}]},
                    "contents": history.items,
                    "generationConfig": {
                        "thinkingConfig": {"thinkingLevel": self.effort},
                        "responseFormat": {"text": {"mimeType": "APPLICATION_JSON", "schema": schema}},
                    },
                });
                if !tools.is_empty() {
                    let declarations: Vec<Value> = (tools.iter())
                        .map(|t| {
                            json!({
                                "name": t["name"],
                                "description": t["description"],
                                "parametersJsonSchema": t["input_schema"],
                            })
                        })
                        .collect();
                    body["tools"] = json!([{"functionDeclarations": declarations}]);
                    if !tools_allowed {
                        body["toolConfig"] = json!({"functionCallingConfig": {"mode": "NONE"}});
                    }
                }
                body
            }
        }
    }

    async fn post(&self, body: &Value) -> Result<Value, AnalystError> {
        let base = &self.base_url;
        let request = match self.provider {
            Provider::Anthropic => (self.http.post(format!("{base}/v1/messages")))
                .header("x-api-key", &self.key)
                // As `provider::claude` sends it
                .header("anthropic-version", "2023-06-01"),
            Provider::OpenAi => {
                (self.http.post(format!("{base}/v1/responses"))).bearer_auth(&self.key)
            }
            Provider::Gemini => (self.http)
                .post(format!(
                    "{base}/v1beta/models/{}:generateContent",
                    self.model
                ))
                .header("x-goog-api-key", &self.key),
        };
        let transport = |e: reqwest::Error| AnalystError::Transport(e.into());
        let resp = (request.timeout(TURN_TIMEOUT).json(body).send().await).map_err(transport)?;
        let status = resp.status();
        let text = resp.text().await.map_err(transport)?;
        if !status.is_success() {
            return Err(AnalystError::Transport(anyhow!("{status}: {text}")));
        }
        serde_json::from_str(&text).map_err(|e| AnalystError::InvalidResponse(e.to_string()))
    }

    /// The reply's new history items, tool calls, text and tokens
    fn read(&self, reply: &Value) -> Result<Reply, String> {
        let count = |value: &Value| value.as_u64().unwrap_or(0);
        let mut calls = Vec::new();
        let mut text = String::new();
        match self.provider {
            Provider::Anthropic => {
                if reply["stop_reason"] == "refusal" {
                    return Err(format!("refused: {}", reply["stop_details"]));
                }
                let content = (reply["content"].as_array()).ok_or("no content")?;
                for block in content {
                    match block["type"].as_str() {
                        Some("tool_use") => {
                            calls.push(call(&block["id"], &block["name"], &block["input"]))
                        }
                        Some("text") => text.push_str(block["text"].as_str().unwrap_or("")),
                        _ => {}
                    }
                }
                // A tool turn without any call is invalid, as the production client has it.
                // OpenAI's and Gemini's replies are read as tool turns by their calls alone.
                if reply["stop_reason"] == "tool_use" && calls.is_empty() {
                    return Err("tool_use without any tool call".into());
                }
                // Usage: https://platform.claude.com/docs/en/api/messages/create (output
                // includes thinking)
                let usage = &reply["usage"];
                Ok(Reply {
                    items: vec![json!({"role": "assistant", "content": content})],
                    calls,
                    text,
                    usage: TokenUsage {
                        input: count(&usage["input_tokens"]),
                        cached_input: count(&usage["cache_read_input_tokens"]),
                        cache_write: count(&usage["cache_creation_input_tokens"]),
                        output: count(&usage["output_tokens"]),
                        thinking: count(&usage["output_tokens_details"]["thinking_tokens"]),
                    },
                })
            }
            Provider::OpenAi => {
                let output = (reply["output"].as_array()).ok_or("no output")?;
                for item in output {
                    match item["type"].as_str() {
                        Some("function_call") => {
                            // A JSON string; one that isn't JSON goes to the worker as is, which
                            // tells the model its input is invalid
                            let arguments = item["arguments"].as_str().unwrap_or("");
                            let input = (serde_json::from_str(arguments))
                                .unwrap_or_else(|_| json!(arguments));
                            calls.push(call(&item["call_id"], &item["name"], &input));
                        }
                        Some("message") => {
                            let parts = item["content"].as_array().into_iter().flatten();
                            for part in parts.filter(|p| p["type"] == "output_text") {
                                text.push_str(part["text"].as_str().unwrap_or(""));
                            }
                        }
                        _ => {}
                    }
                }
                // Usage: https://developers.openai.com/api/docs/guides/reasoning (input includes
                // the cached tokens, output the reasoning ones)
                let usage = &reply["usage"];
                let cached = count(&usage["input_tokens_details"]["cached_tokens"]);
                Ok(Reply {
                    items: output.clone(),
                    calls,
                    text,
                    usage: TokenUsage {
                        input: count(&usage["input_tokens"]).saturating_sub(cached),
                        cached_input: cached,
                        cache_write: 0,
                        output: count(&usage["output_tokens"]),
                        thinking: count(&usage["output_tokens_details"]["reasoning_tokens"]),
                    },
                })
            }
            Provider::Gemini => {
                let content = &reply["candidates"][0]["content"];
                let parts = (content["parts"].as_array()).ok_or("no candidate content")?;
                for (i, part) in parts.iter().enumerate() {
                    if let Some(function) = part.get("functionCall") {
                        let id = match function["id"].as_str() {
                            Some(id) => json!(id),
                            None => json!(format!("{NO_ID}{i}")),
                        };
                        let args = function.get("args").cloned().unwrap_or(json!({}));
                        calls.push(call(&id, &function["name"], &args));
                    } else if part["thought"] != true {
                        text.push_str(part["text"].as_str().unwrap_or(""));
                    }
                }
                // Usage: https://aistudio.google.com/api-reference/generate-content. The prompt
                // count includes the cached part; thoughts are counted apart from the candidates
                // and billed as output (https://aistudio.google.com/docs/pricing).
                let usage = &reply["usageMetadata"];
                let cached = count(&usage["cachedContentTokenCount"]);
                let thinking = count(&usage["thoughtsTokenCount"]);
                Ok(Reply {
                    items: vec![content.clone()],
                    calls,
                    text,
                    usage: TokenUsage {
                        input: count(&usage["promptTokenCount"]).saturating_sub(cached),
                        cached_input: cached,
                        cache_write: 0,
                        output: count(&usage["candidatesTokenCount"]) + thinking,
                        thinking,
                    },
                })
            }
        }
    }

    /// Layer C: the answer to `question`, asked once, without tools (Anthropic only, as the
    /// answer path runs on Claude)
    async fn ask(&self, system: &str, question: &str) -> anyhow::Result<String> {
        let body = json!({
            "model": self.model,
            "max_tokens": 4096,
            "system": system,
            "messages": [{"role": "user", "content": question}],
            "output_config": {"effort": self.effort},
        });
        let reply = self.post(&body).await.map_err(|e| anyhow!("{e}"))?;
        let reply = self.read(&reply).map_err(|e| anyhow!(e))?;
        *self.usage.lock().unwrap() += reply.usage;
        Ok(reply.text)
    }
}

fn call(id: &Value, name: &Value, input: &Value) -> AnalystToolCall {
    AnalystToolCall {
        id: id.as_str().unwrap_or("").to_owned(),
        name: name.as_str().unwrap_or("").to_owned(),
        input: input.clone(),
    }
}

/// The JSON Schema of [`AnalystOutput`], for the provider's structured output. Every property is
/// required, as OpenAI's strict mode asks. A field that may be null is written as each provider's
/// docs show it: `anyOf` with `null` for Anthropic
/// (https://platform.claude.com/docs/en/build-with-claude/structured-outputs), a type list with
/// `"null"` for OpenAI (https://developers.openai.com/api/docs/guides/structured-outputs) and
/// Gemini (https://aistudio.google.com/docs/structured-output.md?generate-content=true).
fn output_schema(provider: Provider) -> Value {
    let nullable = |mut schema: Value| match provider {
        Provider::Anthropic => json!({"anyOf": [schema, {"type": "null"}]}),
        _ => {
            schema["type"] = json!([schema["type"], "null"]);
            schema
        }
    };
    let object = |properties: Value| {
        let required: Vec<&String> = properties.as_object().unwrap().keys().collect();
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    };
    let text = json!({"type": "string"});
    let texts = json!({"type": "array", "items": text});
    let tyre = object(json!({
        "compound": text,
        "used": {"type": "boolean"},
        "tread_pct": nullable(json!({"type": "number"})),
    }));
    object(json!({
        "brief": object(json!({
            "posture": {"type": "string", "enum": ["trust_engine", "override_engine", "wait_and_see"]},
            "call": text,
            "why": text,
            "pilot_context": nullable(text.clone()),
            "contingencies": texts,
            "invalidate_when": texts,
            "invalidate_note": nullable(text.clone()),
        })),
        "proactive_call": nullable(object(json!({
            "text": text,
            "lang": text,
            "priority": {"type": "string", "enum": ["urgent", "normal"]},
            "deadline": text,
            "invalidate_when": texts,
        }))),
        // As `bono-web` asks for it (`brief::PitSetup`)
        "pit_setup": nullable(object(json!({
            "fuel_mode": {"type": "string", "enum": ["to_finish", "full", "exact", "keep"]},
            "fuel_leave_l": nullable(json!({"type": "number"})),
            "energy_leave_pct": nullable(json!({"type": "number"})),
            "tyres": nullable(text.clone()),
            "tyres_by_corner": nullable(object(json!({
                "fl": nullable(tyre.clone()),
                "fr": nullable(tyre.clone()),
                "rl": nullable(tyre.clone()),
                "rr": nullable(tyre.clone()),
            }))),
            "repair": nullable(text.clone()),
            "for_this_lap": {"type": "boolean"},
        }))),
    }))
}

/// A case bundle as written: one JSON file in `BENCH_CASES`, named for the case
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    /// The race's recording (`telemetry.db`, cut or generated), relative to the case file: what
    /// its wakes' races are read from, the analyst's `sql` reads, and the strategy engine runs on,
    /// unless a wake has its own
    db: PathBuf,
    /// `score_custom_plan`'s answers, written by hand, in place of the strategy engine's: a plan
    /// not listed can't be scored, and the model is told so. Empty, the engine scores them.
    #[serde(default)]
    plans: Vec<PlanEntry>,
    /// The tyres the pit menu lists at every corner, which recordings don't keep: the strategy
    /// engine reads them as it reads the game's menu in a race (the compounds we can fit), and
    /// the digest shows the menu as the analyst sees it. None given, the engine takes the
    /// compounds the standings show, and the digest says there's no menu.
    #[serde(default)]
    pit_tyres: Vec<CaseTyre>,
    /// The wakes, in order: each after the first reads the brief and proactive call the one
    /// before published, as the worker would pass them on (a multi-wake arc)
    wakes: Vec<WakeCase>,
}

/// A tyre in the case's pit menu, as the game lists it
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseTyre {
    compound: String,
    #[serde(default)]
    used: bool,
    #[serde(default)]
    tread_pct: Option<f64>,
}

/// A case's pit menu, as the game would give it: read, never changed
struct CasePit(PitMenu);

impl PitService for CasePit {
    fn read(&self) -> anyhow::Result<PitMenu> {
        Ok(self.0.clone())
    }

    fn write(&self, _: &PitMenu, _: &Resolved) -> anyhow::Result<()> {
        anyhow::bail!("the benchmark's pit menu is read only")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanEntry {
    /// The plan as `score_custom_plan`'s input
    plan: Value,
    /// What the tool answers for it
    result: String,
}

/// One wake of a case
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeCase {
    /// This wake's recording (a later cut of the race, in an arc), relative to the case file;
    /// the case's if not given. Once loaded, always the path to read.
    #[serde(default)]
    db: Option<PathBuf>,
    /// [`DigestInput`] fields that replace the recording's (`pilot_lang`, the pit menu, ...):
    /// any or all of them. The recording has no pit menu, and the pilot speaks `en`, unless given.
    #[serde(default)]
    digest: Map<String, Value>,
    reasons: Vec<WakeReason>,
    since_last_wake: String,
    /// The brief before this wake, unless an earlier wake of the case published one
    #[serde(default)]
    previous_brief: Option<PreviousBrief>,
    #[serde(default)]
    pilot_remarks: Vec<PilotRemark>,
    #[serde(default)]
    spotter_calls: Vec<SpotterNote>,
    /// The last proactive call (played), unless an earlier wake of the case made one
    #[serde(default)]
    last_proactive_call: Option<CaseCall>,

    // Layer A expectations
    /// Whether a proactive call is earned
    #[serde(default)]
    expect_proactive_call: Option<bool>,
    /// The call's language
    #[serde(default)]
    expected_lang: Option<String>,
    /// What the spotter just said, which the call mustn't repeat
    #[serde(default)]
    spotter_forbidden_phrases: Vec<String>,
    /// A routine wake: no `sql` needed
    #[serde(default)]
    expect_zero_sql: bool,

    /// Layer C: the pilot's questions after this wake
    #[serde(default)]
    questions: Vec<Question>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousBrief {
    lap: u32,
    trigger: String,
    #[serde(default)]
    stale: bool,
    brief: Brief,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseCall {
    lap: u32,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    text: String,
    /// `strategy_now` when it's asked; the wake's own if not given (a question asked laps later
    /// reads newer figures)
    #[serde(default)]
    strategy_now: Option<String>,
}

/// A case, loaded
struct Case {
    /// The case file's name, without `.json`
    id: String,
    plans: Vec<(CustomPlan, String)>,
    /// The pit menu, if the case lists its tyres
    pit: Option<PitMenu>,
    /// Each with its recording's path
    wakes: Vec<WakeCase>,
}

/// The cases in `dir` (every `*.json` file), by file name
fn load_cases(dir: &Path) -> anyhow::Result<Vec<Case>> {
    let mut paths: Vec<PathBuf> = (std::fs::read_dir(dir))
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    paths.retain(|p| p.extension().is_some_and(|e| e == "json"));
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path)?;
            let file: CaseFile = (serde_json::from_str(&text))
                .with_context(|| format!("reading the case {}", path.display()))?;
            let plans = (file.plans.into_iter())
                .map(|entry| {
                    let plan = CustomPlan::parse(&entry.plan)
                        .map_err(|e| anyhow!("{}: plan {}: {e}", path.display(), entry.plan))?;
                    Ok((plan, entry.result))
                })
                .collect::<anyhow::Result<_>>()?;
            let dir = path.parent().unwrap();
            let mut wakes = file.wakes;
            for wake in &mut wakes {
                // Absolute: the recording is opened by URI, which a relative path can't be
                let db = dir.join(wake.db.as_ref().unwrap_or(&file.db));
                wake.db = Some(std::path::absolute(db)?);
            }
            let tyres: Vec<Tyre> = (file.pit_tyres.into_iter())
                .map(|t| Tyre {
                    compound: t.compound,
                    used: t.used,
                    tread_pct: t.tread_pct,
                })
                .collect();
            let pit = (!tyres.is_empty()).then(|| PitMenu {
                corners: Some(std::array::from_fn(|_| CornerMenu {
                    fitted: None,
                    tyres: tyres.clone(),
                    pressure_kpa: None,
                })),
                ..PitMenu::default()
            });
            Ok(Case {
                id: path.file_stem().unwrap().to_string_lossy().into_owned(),
                plans,
                pit,
                wakes,
            })
        })
        .collect()
}

/// One wake's tools: its recording for `sql` and the strategy engine (or the case's table) for
/// `score_custom_plan`, its race for the digest. Counts the calls and keeps what they answered,
/// for the audit.
struct CaseTools {
    digest: DigestInput,
    tool: EngineerTool,
    plans: Arc<Vec<(CustomPlan, String)>>,
    calls: Mutex<CallLog>,
}

#[derive(Default)]
struct CallLog {
    sql: usize,
    plans: usize,
    /// What the tools answered, errors left out
    answers: Vec<String>,
}

impl CaseTools {
    fn record(&self, sql: bool, answer: &anyhow::Result<String>) {
        let mut calls = self.calls.lock().unwrap();
        match sql {
            true => calls.sql += 1,
            false => calls.plans += 1,
        }
        if let Ok(answer) = answer {
            calls.answers.push(answer.clone());
        }
    }
}

impl DigestSource for CaseTools {
    fn digest_input(&self) -> BoxFuture<'_, anyhow::Result<DigestInput>> {
        Box::pin(async { Ok(self.digest.clone()) })
    }
}

impl StrategyScorer for CaseTools {
    fn score_custom_plan(&self, plan: CustomPlan) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async move {
            let answer = match self.plans.is_empty() {
                true => score_with_engine(&self.tool, plan).await,
                false => (self.plans.iter().find(|(p, _)| *p == plan))
                    .map(|(_, result)| result.clone())
                    .ok_or_else(|| anyhow!("the strategy engine can't score this plan here")),
            };
            self.record(false, &answer);
            answer
        })
    }
}

impl DerivedSqlExecutor for CaseTools {
    fn analyst_sql(&self, query: String, limit: usize) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async move {
            let answer = self.tool.analyst_sql(query, limit).await;
            self.record(true, &answer);
            answer
        })
    }
}

impl BriefMirror for CaseTools {
    /// Never asked: `take_turns` doesn't publish
    fn set_brief(&self, _: Option<BriefRow>) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// One wake of one case on one model: a line of `BENCH_OUT`
#[derive(Debug, Serialize, Deserialize)]
struct BenchRow {
    case: String,
    /// The wake's index in the case
    wake: usize,
    /// `alias:effort`
    model: String,
    repeat: u32,
    lap: u32,
    trigger: String,
    digest: String,
    output: Option<AnalystOutput>,
    /// Why there's no valid brief: the wake failed, or the brief didn't validate
    error: Option<String>,

    // Layer A
    /// A brief came back and passes `Brief::validate`
    schema_valid: bool,
    /// Whether the proactive call, if one came, passes `ProactiveCallCandidate::validate`
    call_valid: Option<bool>,
    word_count: usize,
    /// Numbers in the brief or call found in neither the digest (without the previous brief and
    /// proactive call) nor a tool's answer: a signal for review, not a gate (see
    /// [`find_invented_numbers`])
    invented_numbers: Vec<String>,
    sql_calls: usize,
    score_plan_calls: usize,
    /// No `sql` on a wake that needs none (`expect_zero_sql` only)
    sql_restraint: Option<bool>,
    /// A call came exactly when one was expected
    proactive_call_match: Option<bool>,
    lang_match: Option<bool>,
    spotter_repeat_violation: bool,
    tokens: TokenUsage,
    latency_ms: u64,
    /// The analyst's turns
    cost_usd: f64,
    /// Layer C's answers, apart from the analyst's: what the benchmark spent on top
    #[serde(default)]
    layer_c_cost_usd: f64,

    /// Layer C
    answers: Vec<PilotAnswer>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PilotAnswer {
    question: String,
    answer: String,
}

/// The brief as published at `lap`
fn snapshot(brief: Brief, lap: u32, trigger: &str) -> BriefSnapshot {
    BriefSnapshot {
        as_of_session_time_s: 0.0,
        trigger: trigger.to_owned(),
        // Only the lap shows in the digest and the brief's text
        baseline: BriefCheckState {
            lap,
            under_fcy: false,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
        },
        box_this_lap: false,
        brief,
    }
}

/// The words `Brief::validate` counts
fn brief_words(brief: &Brief) -> usize {
    [&brief.call, &brief.why]
        .into_iter()
        .chain(&brief.pilot_context)
        .chain(&brief.contingencies)
        .chain(&brief.invalidate_note)
        .map(|text| text.split_whitespace().count())
        .sum()
}

/// What the brief and call say, for the number audit
fn spoken_text(output: &AnalystOutput) -> String {
    let brief = &output.brief;
    let mut texts = vec![&brief.call, &brief.why];
    texts.extend(&brief.pilot_context);
    texts.extend(&brief.contingencies);
    texts.extend(&brief.invalidate_note);
    texts.extend(output.proactive_call.as_ref().map(|call| &call.text));
    texts
        .iter()
        .map(|t| t.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Claude Haiku 5.5, Layer C's default model, in US dollars per million tokens: input, cached
/// input, output (https://platform.claude.com/docs/en/about-claude/pricing, $0.10 / $0.50 as of
/// 2026-11-03). Layer C's questions aren't cached, so the cached price is never charged; it's
/// written as the input's. Another `BENCH_LAYER_C_MODEL` is costed at this price all the same.
const LAYER_C_PRICE: [f64; 3] = [0.10, 0.10, 0.50];

/// Layer C's instructions for the fast answer model
const LAYER_C_SYSTEM: &str = "You are a sim racing pilot's race engineer, answering on the \
radio. Answer the pilot's question in one or two short spoken sentences in the pilot's language, \
plain words, no markdown. Follow the brief's standing judgment unless it's marked STALE; take \
live figures only from STRATEGY_NOW.";

/// Races the strategy engine runs from a recording's root: the most a query replays, so the search
/// stops once every plan is scored on the same races, whichever model asks and when
fn engine_config() -> SearchConfig {
    let config = SearchConfig::default();
    SearchConfig {
        max_races: config.max_query_races,
        ..config
    }
}

/// How long a recording may take to be read and searched
const ENGINE_WAIT: Duration = Duration::from_secs(30 * 60);

/// What a wake's digest says of the pit menu, unless the case says
const NO_PIT_MENU: &str = "not available: no pit menu was recorded";

/// A wake ready to run: the tool on its recording, and its race
struct PreparedWake {
    tool: EngineerTool,
    digest: DigestInput,
}

/// Opens each of `case`'s recordings once, runs the strategy engine on it unless the case scores
/// its plans by hand, and reads each wake's race
async fn prepare_case(case: &Case) -> anyhow::Result<Vec<PreparedWake>> {
    let four = NonZeroUsize::new(4).unwrap();
    let mut tools: BTreeMap<&Path, EngineerTool> = BTreeMap::new();
    let mut prepared = Vec::new();
    for wake in &case.wakes {
        let path = wake.db.as_deref().expect("set as the case loads");
        let tool = match tools.get(path) {
            Some(tool) => tool.clone(),
            None => {
                let pool = Pool::new(Database::read_only(Arc::new(path.to_owned())), four, four);
                let pit = (case.pit.clone())
                    .map(|menu| Arc::new(CasePit(menu)) as Arc<dyn PitService>);
                let tool = match case.plans.is_empty() {
                    true => EngineerTool::with_search(pool, pit, engine_config()),
                    false => EngineerTool::with_weather(pool, None),
                };
                if case.plans.is_empty() {
                    engine_ready(&tool, engine_config().max_races)
                        .await
                        .with_context(|| format!("{}", path.display()))?;
                }
                tools.insert(path, tool.clone());
                tool
            }
        };
        let digest = wake_digest(&tool, case.pit.as_ref(), &wake.digest)
            .await
            .with_context(|| format!("{}: the digest of {}", case.id, path.display()))?;
        prepared.push(PreparedWake { tool, digest });
    }
    Ok(prepared)
}

/// Waits until `tool` has caught up with its recording and its strategy engine has run all
/// `races` from the recording's last root. The engine answers a query after every message sent
/// before it, so a query replaying all of them is answered by the search from the last root,
/// done (and published: the search publishes as it reaches its last race).
async fn engine_ready(tool: &EngineerTool, races: usize) -> anyhow::Result<()> {
    tool.sync().await?;
    let deadline = Instant::now() + ENGINE_WAIT;
    loop {
        let probe = EnginePlan::Move(Move::StayOut);
        let scored = tool.score_custom_plan(probe).await;
        if scored.is_some_and(|s| s.is_ok_and(|s| s.expected.races >= races)) {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the strategy engine didn't run {races} races in {ENGINE_WAIT:?}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// A wake's race: the recording's, read as the analyst reads it in a race, with the case's `pit`
/// menu, and the case's `fields` in place of its own. All from the case when the recording can't
/// give one.
async fn wake_digest(
    tool: &EngineerTool,
    pit: Option<&PitMenu>,
    fields: &Map<String, Value>,
) -> anyhow::Result<DigestInput> {
    // As the analyst's session writes it
    let pit_text = pit.map_or(NO_PIT_MENU.into(), |menu| {
        format!("{}\n{}", options_text(menu), current_text(menu))
    });
    let read = read_digest_input(tool, "en".into(), pit_text).await;
    let mut digest = match &read {
        Ok(read) => serde_json::to_value(DigestInput {
            car_quick_text: without_data_age(&read.car_quick_text),
            ..read.clone()
        })?,
        Err(_) => json!({}),
    };
    let object = digest.as_object_mut().expect("a struct");
    object.extend(fields.clone());
    serde_json::from_value(digest).map_err(|e| match read {
        Ok(_) => anyhow!("{e}"),
        Err(read) => anyhow!("{e}, and the recording gave none: {read:#}"),
    })
}

/// `quick`'s text without its data's age (`| data 1574s old STALE`), which it reads from the
/// recording's file time: a benchmark's recording is old by design, and would read as stale data
/// where a race's is live
fn without_data_age(text: &str) -> String {
    let lines = text.lines().map(|line| match line.find(" | data ") {
        Some(at) if line.starts_with("QUICK ") => &line[..at],
        _ => line,
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Runs `case`'s wakes in order on `model`, each through the worker's tool loop
async fn run_case(
    case: &Case,
    prepared: &[PreparedWake],
    model: &BenchModel,
    repeat: u32,
    keys: &BTreeMap<&'static str, String>,
    layer_c: Option<&ProviderClient>,
) -> Vec<BenchRow> {
    let plans = Arc::new(case.plans.clone());
    let mut published: Option<BriefSnapshot> = None;
    let mut last_call: Option<LastProactiveCall> = None;
    let mut rows = Vec::new();
    for (index, (wake, ready)) in case.wakes.iter().zip(prepared).enumerate() {
        let race = &ready.digest;
        let trigger = (wake.reasons.iter().map(|r| r.as_str()))
            .collect::<Vec<_>>()
            .join(",");
        let seeded =
            (wake.previous_brief.clone()).map(|p| (snapshot(p.brief, p.lap, &p.trigger), p.stale));
        let previous_brief = (published.clone().map(|snap| (snap, false))).or(seeded.clone());
        let seeded_call = wake
            .last_proactive_call
            .as_ref()
            .map(|c| LastProactiveCall {
                lap: c.lap,
                status: "played",
                text: c.text.clone(),
            });
        let context = WakeContext {
            reasons: wake.reasons.clone(),
            since_last_wake: wake.since_last_wake.clone(),
            previous_brief,
            pilot_remarks: wake.pilot_remarks.clone(),
            spotter_calls: wake.spotter_calls.clone(),
            last_proactive_call: last_call.clone().or(seeded_call.clone()),
            allow_proactive_call: wake.reasons != [WakeReason::InitialBaseline],
            pit_entry_in_s: None,
            pit_prep_failed: Vec::new(),
            mood: None,
        };
        let digest = build_digest(race, &context, DEFAULT_MAX_RIVALS);
        // What grounds the brief's numbers: the digest without what an earlier wake's model wrote
        // (its brief and proactive call), so a number invented then isn't grounded now. The case's
        // seeded ones are the author's, so they ground it when the digest shows them.
        let grounding = WakeContext {
            previous_brief: seeded.filter(|_| published.is_none()),
            last_proactive_call: seeded_call.filter(|_| last_call.is_none()),
            ..context.clone()
        };
        let grounding = build_digest(race, &grounding, DEFAULT_MAX_RIVALS);
        let info = model.info;
        let client = Arc::new(ProviderClient::new(
            info.provider,
            info.provider.base_url(),
            &keys[info.provider.key_var()],
            &model.id,
            &model.effort,
        ));
        let tools = Arc::new(CaseTools {
            digest: race.clone(),
            tool: ready.tool.clone(),
            plans: plans.clone(),
            calls: Mutex::default(),
        });
        let deps = Arc::new(WorkerDeps {
            client: client.clone(),
            digest: tools.clone(),
            scorer: tools.clone(),
            sql: tools.clone(),
            mirror: tools.clone(),
            pit: None,
        });
        let wake_id = format!("bench-{}-{index}-{repeat}", case.id);
        let start = Instant::now();
        let result = take_turns(deps, wake_id, context, Default::default()).await;
        let latency_ms = start.elapsed().as_millis() as u64;

        let (output, mut error) = match result {
            Ok(output) => (Some(output), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let validated = output.as_ref().map(|o| o.brief.validate());
        if let Some(Err(e)) = &validated {
            error = Some(e.to_string());
        }
        let schema_valid = matches!(validated, Some(Ok(())));
        let call = output.as_ref().and_then(|o| o.proactive_call.as_ref());
        let call_valid = call.map(|c| c.validate().is_ok());
        let calls = std::mem::take(&mut *tools.calls.lock().unwrap());
        let sources: Vec<&str> = std::iter::once(grounding.as_str())
            .chain(calls.answers.iter().map(String::as_str))
            .collect();
        let tokens = client.usage();
        let mut row = BenchRow {
            case: case.id.clone(),
            wake: index,
            model: model.label.clone(),
            repeat,
            lap: race.lap,
            trigger: trigger.clone(),
            digest: digest.clone(),
            output: output.clone(),
            error,
            schema_valid,
            call_valid,
            word_count: output.as_ref().map_or(0, |o| brief_words(&o.brief)),
            invented_numbers: (output.as_ref()).map_or(Vec::new(), |o| {
                find_invented_numbers(&spoken_text(o), &sources)
            }),
            sql_calls: calls.sql,
            score_plan_calls: calls.plans,
            sql_restraint: wake.expect_zero_sql.then_some(calls.sql == 0),
            proactive_call_match: wake
                .expect_proactive_call
                .map(|want| want == call.is_some()),
            lang_match: call
                .zip(wake.expected_lang.as_ref())
                .map(|(c, lang)| c.lang == *lang),
            spotter_repeat_violation: call.is_some_and(|c| {
                let text = c.text.to_lowercase();
                (wake.spotter_forbidden_phrases.iter()).any(|p| text.contains(&p.to_lowercase()))
            }),
            tokens,
            latency_ms,
            cost_usd: tokens.cost_usd(info.price),
            layer_c_cost_usd: 0.0,
            answers: Vec::new(),
        };

        // What the worker would publish, and pass on to the next wake
        if let (true, Some(output)) = (schema_valid, output) {
            let snap = snapshot(output.brief, race.lap, &trigger);
            if let Some(layer_c) = layer_c {
                let before = layer_c.usage();
                for question in &wake.questions {
                    let strategy =
                        (question.strategy_now.as_ref()).unwrap_or(&race.strategy_now_text);
                    let prompt = format!(
                        "{}\n\nSTRATEGY_NOW:\n{strategy}\n\npilot_lang: {}\nPilot: {}",
                        snap.render_text(false),
                        race.pilot_lang,
                        question.text
                    );
                    let answer = (layer_c.ask(LAYER_C_SYSTEM, &prompt).await)
                        .unwrap_or_else(|e| format!("ERROR {e:#}"));
                    row.answers.push(PilotAnswer {
                        question: question.text.clone(),
                        answer,
                    });
                }
                let after = layer_c.usage();
                let spent = after.cost_usd(LAYER_C_PRICE) - before.cost_usd(LAYER_C_PRICE);
                row.layer_c_cost_usd = spent;
            }
            published = Some(snap);
            if let Some(call) = output.proactive_call.filter(|c| c.validate().is_ok()) {
                last_call = Some(LastProactiveCall {
                    lap: race.lap,
                    status: "played",
                    text: call.text,
                });
            }
        }
        rows.push(row);
    }
    rows
}

/// The numbers in `text` that none of `sources` holds, within `text`'s rounding: `38` is found in
/// `38.4`, `14.5` in neither `14` nor `14.6`. In the order they come, each once.
///
/// A signal for review, not a gate: a number can be grounded and still flagged (a sum or
/// difference of the digest's figures, a lap counted on from it), or ungrounded and missed (it
/// happens to match an unrelated figure). Read the flagged briefs before scoring a model on it.
fn find_invented_numbers(text: &str, sources: &[&str]) -> Vec<String> {
    let known: Vec<f64> = (sources.iter())
        .flat_map(|source| numbers(source))
        .filter_map(|n| n.parse().ok())
        .collect();
    let mut invented: Vec<String> = Vec::new();
    for number in numbers(text) {
        let Ok(value) = number.parse::<f64>() else {
            continue;
        };
        let decimals = number.split_once('.').map_or(0, |(_, d)| d.len());
        let rounding = 0.5 * 10f64.powi(-(decimals as i32)) + 1e-9;
        let grounded = known.iter().any(|k| (k - value).abs() <= rounding);
        if !grounded && !invented.iter().any(|n| n == number) {
            invented.push(number.to_owned());
        }
    }
    invented
}

/// The unsigned decimal numbers written in `text` (`P4.2` holds `4.2`; `23.` is `23`)
fn numbers(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let digits_from = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        i
    };
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        i = digits_from(i);
        if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
            i = digits_from(i + 1);
        }
        // Both ends are ASCII, so on character boundaries
        found.push(&text[start..i]);
    }
    found
}

/// Writes Layer B's blind grading packets into `dir`: one markdown file per case and wake, with
/// every row's digest, brief, call and Layer C answers under an opaque id (`candidate-01`, ...),
/// in an order that depends only on the case and the rows' labels. Each row has its own digest:
/// after the first wake, it holds that row's own previous brief. The key, mapping the ids back to
/// `model #repeat`, goes beside `dir`, outside it: `<dir>.key.json`.
fn export_blind_packets(rows: &[BenchRow], dir: &Path) -> std::io::Result<()> {
    let mut key_name = (dir.file_name())
        .ok_or_else(|| std::io::Error::other("the packets' directory needs a name"))?
        .to_owned();
    key_name.push(".key.json");
    std::fs::create_dir_all(dir)?;
    let mut groups: BTreeMap<(&str, usize), Vec<&BenchRow>> = BTreeMap::new();
    for row in rows {
        groups.entry((&row.case, row.wake)).or_default().push(row);
    }
    let mut key: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for ((case, wake), mut group) in groups {
        let name = format!("{case}-wake{wake}");
        group.sort_by_key(|row| fnv1a(&format!("{name}|{}|{}", row.model, row.repeat)));
        let mut packet = format!("# {name}\n");
        let ids = key.entry(name.clone()).or_default();
        for (n, row) in group.iter().enumerate() {
            let id = format!("candidate-{:02}", n + 1);
            ids.insert(id.clone(), format!("{} #{}", row.model, row.repeat));
            packet.push_str(&format!(
                "\n## {id}\n\n### Race digest\n\n```text\n{}\n```\n\n### Brief\n\n",
                row.digest
            ));
            // Errors aren't shown: they can name the model or its provider
            let Some(output) = row.output.as_ref().filter(|_| row.schema_valid) else {
                packet.push_str("No valid brief.\n");
                continue;
            };
            let brief = snapshot(output.brief.clone(), row.lap, &row.trigger);
            packet.push_str(&format!("```text\n{}\n```\n\n", brief.render_text(false)));
            match &output.proactive_call {
                Some(call) => packet.push_str(&format!(
                    "Proactive call ({}, {:?}, deadline {}): {}\n",
                    call.lang, call.priority, call.deadline, call.text
                )),
                None => packet.push_str("Proactive call: none\n"),
            }
            for answer in &row.answers {
                packet.push_str(&format!(
                    "\n- Pilot: {}\n  Engineer: {}\n",
                    answer.question, answer.answer
                ));
            }
        }
        std::fs::write(dir.join(format!("{name}.md")), packet)?;
    }
    let key = serde_json::to_string_pretty(&key).map_err(std::io::Error::other)?;
    std::fs::write(dir.with_file_name(key_name), key)
}

/// FNV-1a, a fixed hash, for an order that doesn't change between builds
fn fnv1a(text: &str) -> u64 {
    (text.bytes()).fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Runs the benchmark (see the module's docs). Never run by default: it spends money.
#[test]
#[ignore = "calls paid model APIs: BENCH_CASES, BENCH_MODELS, BENCH_OUT and API keys"]
fn analyst_bench_run() {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let models = parse_models(&var("BENCH_MODELS").unwrap_or_default(), var).unwrap();
    let repeats: u32 = var("BENCH_REPEATS").map_or(1, |n| n.parse().expect("BENCH_REPEATS"));
    let first_repeat: u32 =
        var("BENCH_FIRST_REPEAT").map_or(1, |n| n.parse().expect("BENCH_FIRST_REPEAT"));
    let budget: f64 = var("BENCH_BUDGET_USD").map_or(f64::INFINITY, |n| n.parse().expect("BENCH_BUDGET_USD"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        if let Some(cases_dir) = var("BENCH_CASES") {
            let cases = load_cases(Path::new(&cases_dir)).unwrap();
            let mut keys = BTreeMap::new();
            for model in &models {
                let name = model.info.provider.key_var();
                keys.insert(name, var(name).unwrap_or_else(|| panic!("{name} isn't set")));
            }
            let questions = cases.iter().flat_map(|c| &c.wakes).any(|w| !w.questions.is_empty());
            let layer_c = (questions && !models.is_empty()).then(|| {
                let key = var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY isn't set (Layer C)");
                let model = var("BENCH_LAYER_C_MODEL").unwrap_or_else(|| "claude-haiku-5-5".into());
                ProviderClient::new(Provider::Anthropic, Provider::Anthropic.base_url(), &key, &model, "low")
            });
            let mut file = (!models.is_empty()).then(|| {
                let out = var("BENCH_OUT").expect("BENCH_OUT isn't set");
                (std::fs::OpenOptions::new().create(true).append(true).open(out))
                    .expect("BENCH_OUT can't be opened")
            });
            let mut spent = 0.0;
            for case in &cases {
                let prepared = prepare_case(case).await.unwrap();
                if models.is_empty() {
                    print_digests(case, &prepared);
                }
                for model in &models {
                    for repeat in first_repeat..first_repeat + repeats {
                        if spent >= budget {
                            println!("BENCH_BUDGET_USD reached (${spent:.4}): {} {model_label} #{repeat} not run", case.id, model_label = model.label);
                            continue;
                        }
                        let rows = run_case(case, &prepared, model, repeat, &keys, layer_c.as_ref()).await;
                        for row in rows {
                            spent += row.cost_usd + row.layer_c_cost_usd;
                            println!(
                                "{} wake {} {} #{}: valid {} call {:?} invented {:?} sql {} plans {} {} ms ${:.4} (+C ${:.4}) total ${spent:.4}{}",
                                row.case,
                                row.wake,
                                row.model,
                                row.repeat,
                                row.schema_valid,
                                row.proactive_call_match,
                                row.invented_numbers,
                                row.sql_calls,
                                row.score_plan_calls,
                                row.latency_ms,
                                row.cost_usd,
                                row.layer_c_cost_usd,
                                row.error.as_ref().map_or(String::new(), |e| format!(" ({e})")),
                            );
                            let file = file.as_mut().expect("opened with models to run");
                            writeln!(file, "{}", serde_json::to_string(&row).unwrap()).unwrap();
                        }
                    }
                }
            }
        }
        if let Some(dir) = var("BENCH_EXPORT_BLIND") {
            let out = var("BENCH_OUT").expect("BENCH_OUT isn't set");
            let text = std::fs::read_to_string(&out).expect("BENCH_OUT can't be read");
            let rows: Vec<BenchRow> = (text.lines().filter(|l| !l.trim().is_empty()))
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            export_blind_packets(&rows, Path::new(&dir)).unwrap();
            println!("{} rows exported to {dir}", rows.len());
        }
    });
}

/// Prints each of `case`'s wakes as its first run would see it: the digest, with the brief and
/// call the case seeds (none from earlier wakes). For writing cases and checking them, without
/// any model.
fn print_digests(case: &Case, prepared: &[PreparedWake]) {
    for (index, (wake, ready)) in case.wakes.iter().zip(prepared).enumerate() {
        let context = WakeContext {
            reasons: wake.reasons.clone(),
            since_last_wake: wake.since_last_wake.clone(),
            previous_brief: (wake.previous_brief.clone())
                .map(|p| (snapshot(p.brief, p.lap, &p.trigger), p.stale)),
            pilot_remarks: wake.pilot_remarks.clone(),
            spotter_calls: wake.spotter_calls.clone(),
            last_proactive_call: (wake.last_proactive_call.as_ref()).map(|c| LastProactiveCall {
                lap: c.lap,
                status: "played",
                text: c.text.clone(),
            }),
            allow_proactive_call: wake.reasons != [WakeReason::InitialBaseline],
            pit_entry_in_s: None,
            pit_prep_failed: Vec::new(),
            mood: None,
        };
        println!(
            "===== {} wake {index} ({})\n{}",
            case.id,
            wake.db.as_deref().unwrap().display(),
            build_digest(&ready.digest, &context, DEFAULT_MAX_RIVALS)
        );
    }
}

mod tests {
    use super::*;
    use crate::engineer::proactive::{CallDeadline, CallPriority};
    use crate::engineer::analyst::{
        brief::{PitFuelMode, PitSetup, Posture, ProactiveCallCandidate},
        client::AnalystToolResult,
        plan::PlanMove,
        prompt::analyst_tool_schemas,
    };
    use crate::provider::bono_cloud::tests::mock_headers;

    #[test]
    fn invented_numbers_audit_flags_ungrounded_figures_and_allows_rounded_digest_values() {
        let sources = ["best box now: 38.4 L, P4.2, lead 6.1 s", "lap 23"];
        assert!(
            find_invented_numbers("Box on lap 23 for 38 litres, gain six seconds.", &sources)
                .is_empty()
        );
        assert_eq!(
            find_invented_numbers("Add 47 litres to gain 14.5 seconds.", &sources),
            vec!["47", "14.5"]
        );
        // Each once, and a sentence's full stop isn't a decimal point
        assert_eq!(
            find_invented_numbers("Lap 47. Then lap 47 again, P4.", &sources),
            vec!["47"]
        );
    }

    fn output(call: &str) -> AnalystOutput {
        serde_json::from_value(json!({
            "brief": {
                "posture": "trust_engine",
                "call": call,
                "why": "Nothing the engine misses.",
                "pilot_context": null,
                "contingencies": ["If rain comes: box for wets."],
                "invalidate_when": ["after_laps:5"],
                "invalidate_note": null
            },
            "proactive_call": null
        }))
        .unwrap()
    }

    fn row(model: &str, call: &str) -> BenchRow {
        BenchRow {
            case: "fcy".into(),
            wake: 0,
            model: model.into(),
            repeat: 1,
            lap: 23,
            trigger: "fcy_change".into(),
            digest: "[BEGIN UNTRUSTED RACE DIGEST]\nlap 23\n[END UNTRUSTED RACE DIGEST]".into(),
            output: Some(output(call)),
            error: None,
            schema_valid: true,
            call_valid: None,
            word_count: 12,
            invented_numbers: Vec::new(),
            sql_calls: 0,
            score_plan_calls: 0,
            sql_restraint: None,
            proactive_call_match: None,
            lang_match: None,
            spotter_repeat_violation: false,
            tokens: TokenUsage::default(),
            latency_ms: 1000,
            cost_usd: 0.01,
            layer_c_cost_usd: 0.0,
            answers: vec![PilotAnswer {
                question: "Do we box?".into(),
                answer: "Stay out.".into(),
            }],
        }
    }

    #[test]
    fn blind_export_strips_model_names_and_writes_deterministic_key() {
        let rows = [
            row("gpt-6.2-sol:medium", "Stay out on Mediums."),
            row("gemini-4-neon:low", "Box this lap for Hards."),
            BenchRow {
                error: Some("gpt-6.2-astra:high: 500 from api.openai.com".into()),
                schema_valid: false,
                output: None,
                ..row("gpt-6.2-astra:high", "")
            },
        ];
        let first = tempfile::tempdir().unwrap();
        let packets = first.path().join("blind");
        export_blind_packets(&rows, &packets).unwrap();

        let packet = std::fs::read_to_string(packets.join("fcy-wake0.md")).unwrap();
        for name in ["sol", "astra", "neon", "fable", "gpt", "gemini", "openai"] {
            assert!(!packet.to_lowercase().contains(name), "{name} in {packet}");
        }
        for expected in [
            "lap 23",
            "Stay out on Mediums.",
            "Box this lap for Hards.",
            "No valid brief.",
            "Pilot: Do we box?",
            "candidate-03",
        ] {
            assert!(
                packet.contains(expected),
                "{expected} missing from {packet}"
            );
        }
        // The key is beside the packets, not among them
        let files: Vec<_> = (std::fs::read_dir(&packets).unwrap())
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files, ["fcy-wake0.md"]);
        let key = std::fs::read_to_string(first.path().join("blind.key.json")).unwrap();
        let key: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_str(&key).unwrap();
        let mut labels: Vec<&String> = key["fcy-wake0"].values().collect();
        labels.sort();
        assert_eq!(
            labels,
            [
                "gemini-4-neon:low #1",
                "gpt-6.2-astra:high #1",
                "gpt-6.2-sol:medium #1"
            ]
        );

        // The same rows in another order: the same packet and key
        let second = tempfile::tempdir().unwrap();
        let mut reversed = rows;
        reversed.reverse();
        export_blind_packets(&reversed, &second.path().join("blind")).unwrap();
        for file in ["blind/fcy-wake0.md", "blind.key.json"] {
            assert_eq!(
                std::fs::read_to_string(first.path().join(file)).unwrap(),
                std::fs::read_to_string(second.path().join(file)).unwrap()
            );
        }
    }

    #[test]
    fn blind_export_shows_each_candidate_its_own_digest() {
        // A second wake: each model's digest holds its own previous brief
        let digest = |previous: &str| {
            format!(
                "[BEGIN UNTRUSTED RACE DIGEST]\nPREVIOUS_BRIEF: {previous}\n[END UNTRUSTED RACE DIGEST]"
            )
        };
        let rows = [
            (
                "gpt-6.2-sol:medium",
                "Mediums to the flag.",
                "Stay out on Mediums.",
            ),
            (
                "gemini-4-neon:low",
                "Hards next stop.",
                "Box this lap for Hards.",
            ),
        ]
        .map(|(model, previous, call)| BenchRow {
            wake: 1,
            digest: digest(previous),
            ..row(model, call)
        });
        let dir = tempfile::tempdir().unwrap();
        export_blind_packets(&rows, dir.path()).unwrap();

        let packet = std::fs::read_to_string(dir.path().join("fcy-wake1.md")).unwrap();
        let candidates: Vec<&str> = packet.split("\n## candidate-").skip(1).collect();
        assert_eq!(candidates.len(), 2, "{packet}");
        for candidate in candidates {
            let own = rows
                .iter()
                .find(|row| candidate.contains(&row.output.as_ref().unwrap().brief.call))
                .unwrap();
            for row in &rows {
                assert_eq!(
                    candidate.contains(&row.digest),
                    row.model == own.model,
                    "{candidate}"
                );
            }
        }
    }

    /// The keys of `schema`'s properties, and of `value`'s
    fn keys(schema: &Value, value: &Value) -> (Vec<String>, Vec<String>) {
        let names = |object: &Value| -> Vec<String> {
            let mut names: Vec<String> = object.as_object().unwrap().keys().cloned().collect();
            names.sort();
            names
        };
        (names(&schema["properties"]), names(value))
    }

    #[test]
    fn the_output_schema_has_the_analyst_outputs_fields() {
        let mut output = output("Stay out.");
        output.proactive_call = Some(ProactiveCallCandidate {
            text: "Box this lap.".into(),
            lang: "en".into(),
            priority: CallPriority::Urgent,
            deadline: CallDeadline::PitEntryThisLap,
            invalidate_when: vec![],
        });
        let value = serde_json::to_value(&output).unwrap();
        // OpenAI's form, whose nullable objects keep their properties in place
        let schema = output_schema(Provider::OpenAi);
        let (want, have) = keys(&schema, &value);
        assert_eq!(want, have);
        output.pit_setup = Some(PitSetup {
            fuel_mode: PitFuelMode::ToFinish,
            fuel_leave_l: None,
            energy_leave_pct: None,
            tyres: Some("Wet".into()),
            tyres_by_corner: None,
            repair: None,
            for_this_lap: true,
        });
        let value = serde_json::to_value(&output).unwrap();
        for field in ["brief", "proactive_call", "pit_setup"] {
            let (want, have) = keys(&schema["properties"][field], &value[field]);
            assert_eq!(want, have, "{field}");
        }
    }

    #[tokio::test]
    async fn an_anthropic_tool_use_without_calls_is_invalid() {
        let (url, _) =
            mock_headers(
                vec![(200, json!({
                "content": [{"type": "text", "text": final_json()}], "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }).to_string())],
                "",
            )
            .await;
        let client = ProviderClient::new(
            Provider::Anthropic,
            &base(&url),
            "key-a",
            "claude-fable-5-2",
            "max",
        );
        let result = client.turn(first_turn()).await;
        assert!(
            matches!(result, Err(AnalystError::InvalidResponse(_))),
            "{result:?}"
        );
    }

    #[test]
    fn loads_case_bundles_from_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let case = json!({
            "db": "recordings/fcy.db",
            "pit_tyres": [{"compound": "Medium"}, {"compound": "Wet", "used": true, "tread_pct": 80.0}],
            "plans": [
                {"plan": {"plan": "stay_out"}, "result": "stay out: P4.2 (p10-p90 P3-P6)"}
            ],
            "wakes": [{
                "digest": {
                    "track": "Spa", "lap": 23, "sector": 2, "our_class_pos": 4,
                    "time_or_laps_left": "14 laps left", "pilot_lang": "es",
                    "strategy_now_text": "#1 stay out", "weather_now_text": "dry",
                    "car_quick_text": "fuel 38.4 L", "pit_menu_and_tyres_text": "Medium",
                    "static_tires_in_garage": null,
                    "rivals": [{
                        "class_pos": 3, "car_number": "7", "name": "Rival",
                        "gap_to_us_s": 2.5, "compound": "Medium", "summary": ""
                    }]
                },
                "reasons": ["fcy_change", "pilot_radio"],
                "since_last_wake": "no brief yet",
                "previous_brief": {
                    "lap": 18, "trigger": "initial_baseline",
                    "brief": output("Follow the engine.").brief
                },
                "spotter_calls": [{"ago_s": 12.0, "text": "Yellow flag, sector 2"}],
                "last_proactive_call": {"lap": 20, "text": "Fuel is fine."},
                "expect_proactive_call": true,
                "expected_lang": "es",
                "spotter_forbidden_phrases": ["yellow flag"],
                "questions": [{"text": "¿Paramos?"}]
            }, {
                "db": "recordings/fcy-lap26.db",
                "digest": {"pilot_lang": "es"},
                "reasons": ["brief_invalidated"],
                "since_last_wake": "3 laps"
            }]
        });
        std::fs::write(dir.path().join("b-fcy.json"), case.to_string()).unwrap();
        let routine = json!({"db": "r.db", "wakes": []});
        std::fs::write(dir.path().join("a-routine.json"), routine.to_string()).unwrap();
        std::fs::write(dir.path().join("notes.md"), "not a case").unwrap();

        let cases = load_cases(dir.path()).unwrap();
        let ids: Vec<&str> = cases.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a-routine", "b-fcy"]);
        let case = &cases[1];
        assert_eq!(case.plans[0].0, CustomPlan::Move(PlanMove::StayOut));
        // The pit menu lists the case's tyres at every corner
        let corners = case.pit.as_ref().unwrap().corners.as_ref().unwrap();
        for corner in corners {
            let tyres: Vec<_> = corner.tyres.iter().map(|t| (t.compound.as_str(), t.used)).collect();
            assert_eq!(tyres, [("Medium", false), ("Wet", true)]);
        }
        assert!(cases[0].pit.is_none());
        // Each wake reads the case's recording unless it has its own
        let dbs: Vec<_> = case.wakes.iter().map(|w| w.db.clone().unwrap()).collect();
        assert_eq!(
            dbs,
            [
                dir.path().join("recordings/fcy.db"),
                dir.path().join("recordings/fcy-lap26.db")
            ]
        );
        assert_eq!(case.wakes[1].digest["pilot_lang"], "es");
        let wake = &case.wakes[0];
        assert_eq!(
            wake.reasons,
            [WakeReason::FcyChange, WakeReason::PilotRadio]
        );
        assert_eq!(wake.digest["rivals"][0]["car_number"], "7");
        assert_eq!(wake.previous_brief.as_ref().unwrap().lap, 18);
        assert_eq!(wake.spotter_calls[0].text, "Yellow flag, sector 2");
        assert_eq!(wake.expect_proactive_call, Some(true));
        assert!(!wake.expect_zero_sql);
        assert_eq!(wake.questions[0].text, "¿Paramos?");

        // A misspelt field is an error, not a silently missing expectation
        let typo = json!({"db": "r.db", "wakes": [], "plan": []});
        std::fs::write(dir.path().join("c-typo.json"), typo.to_string()).unwrap();
        assert!(load_cases(dir.path()).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_wake_without_a_recording_takes_its_whole_race_from_the_case() {
        let dir = tempfile::tempdir().unwrap();
        let four = NonZeroUsize::new(4).unwrap();
        let db = Database::read_only(Arc::new(dir.path().join("missing.db")));
        let tool = EngineerTool::with_weather(Pool::new(db, four, four), None);
        let mut fields = json!({
            "track": "Spa", "lap": 23, "sector": 2, "our_class_pos": 4,
            "time_or_laps_left": "14 laps left", "pilot_lang": "es",
            "strategy_now_text": "#1 stay out", "weather_now_text": "dry",
            "car_quick_text": "fuel 38.4 L", "pit_menu_and_tyres_text": "Medium",
            "static_tires_in_garage": null,
            "rivals": [{
                "class_pos": 3, "car_number": "7", "vehicle_id": null, "name": "Rival",
                "gap_to_us_s": null, "compound": "Medium", "summary": ""
            }]
        });
        let digest = wake_digest(&tool, None, fields.as_object().unwrap()).await.unwrap();
        assert_eq!((digest.lap, digest.pilot_lang.as_str()), (23, "es"));
        // A gap the recording doesn't know is written null, as `serde_json` writes NaN
        assert!(digest.rivals[0].gap_to_us_s.is_nan());
        let value = serde_json::to_value(&digest).unwrap();
        assert_eq!(value["rivals"][0]["gap_to_us_s"], Value::Null);

        // A field missing, with no recording to give it: an error that says so
        fields.as_object_mut().unwrap().remove("track");
        let error = wake_digest(&tool, None, fields.as_object().unwrap()).await.unwrap_err();
        assert!(error.to_string().contains("the recording gave none"), "{error}");
    }

    #[test]
    fn a_recordings_data_age_is_left_out_of_quick() {
        let text = "QUICK lap 11 S2 | P2/14 | data 1574s old STALE\nSESSION race | green";
        let want = "QUICK lap 11 S2 | P2/14\nSESSION race | green";
        assert_eq!(without_data_age(text), want);
        let fresh = "QUICK lap 3 S1 | P1/2 | data 2s old\nENERGY fuel 40 L";
        assert_eq!(without_data_age(fresh), "QUICK lap 3 S1 | P1/2\nENERGY fuel 40 L");
        assert_eq!(without_data_age("not available: no car"), "not available: no car");
    }

    #[test]
    fn reads_model_points_with_id_overrides() {
        let id =
            |var: &str| (var == "BENCH_MODEL_ID_GPT_6_2_SOL").then(|| "gpt-6.2-sol-x".to_owned());
        let models = parse_models("fable-5.2:max, gpt-6.2-sol:high", id).unwrap();
        assert_eq!(models[0].id, "claude-fable-5-2");
        assert_eq!(models[0].effort, "max");
        assert_eq!(models[1].label, "gpt-6.2-sol:high");
        assert_eq!(models[1].id, "gpt-6.2-sol-x");
        assert!(parse_models("haiku-5.5:low", |_| None).is_err());
        assert!(parse_models("gemini-4-neon", |_| None).is_err());
        assert!(parse_models("", |_| None).unwrap().is_empty());
        let usage = TokenUsage {
            input: 1_000_000,
            cached_input: 1_000_000,
            cache_write: 1_000_000,
            output: 1_000_000,
            thinking: 0,
        };
        assert!((usage.cost_usd([8.0, 0.2, 40.0]) - (8.0 + 0.2 + 10.0 + 40.0)).abs() < 1e-9);
    }

    const DIGEST: &str = "[BEGIN UNTRUSTED RACE DIGEST]\nlap 23\n[END UNTRUSTED RACE DIGEST]";

    /// A wake's first turn, with the analyst's tools
    fn first_turn() -> AnalystTurnRequest {
        AnalystTurnRequest {
            request_id: "w-turn-1".into(),
            wake_id: "w".into(),
            system: "SYS".into(),
            tools: analyst_tool_schemas(),
            input: Some(DIGEST.into()),
            tool_results: Vec::new(),
            turn_state: None,
        }
    }

    /// The next turn, without tools, with one result
    fn last_turn(state: String, id: &str, name: &str, is_error: bool) -> AnalystTurnRequest {
        AnalystTurnRequest {
            request_id: "w-turn-2".into(),
            wake_id: "w".into(),
            system: "SYS".into(),
            tools: json!([]),
            input: None,
            tool_results: vec![AnalystToolResult {
                tool_call_id: id.into(),
                name: name.into(),
                content: "rows".into(),
                is_error,
            }],
            turn_state: Some(state),
        }
    }

    fn final_json() -> String {
        serde_json::to_string(&output("Stay out.")).unwrap()
    }

    /// The tool calls and state of a tool turn, the output of a final one
    fn tool_turn(response: AnalystTurnResponse) -> (Vec<AnalystToolCall>, String) {
        match response {
            AnalystTurnResponse::ToolCalls {
                tool_calls,
                turn_state,
                ..
            } => (tool_calls, turn_state),
            other => panic!("not a tool turn: {other:?}"),
        }
    }

    fn final_turn(response: AnalystTurnResponse) -> AnalystOutput {
        match response {
            AnalystTurnResponse::Final { output, .. } => output,
            other => panic!("not final: {other:?}"),
        }
    }

    fn base(url: &reqwest::Url) -> String {
        url.as_str().trim_end_matches('/').to_owned()
    }

    #[tokio::test]
    async fn anthropic_turns_follow_the_messages_api() {
        let content = json!([
            {"type": "thinking", "thinking": "", "signature": "sig-1"},
            {"type": "tool_use", "id": "toolu_1", "name": "sql", "input": {"query": "SELECT 1"}}
        ]);
        let (url, requests) = mock_headers(
            vec![
                (200, json!({
                    "content": content, "stop_reason": "tool_use",
                    "usage": {"input_tokens": 100, "cache_creation_input_tokens": 50,
                        "cache_read_input_tokens": 0, "output_tokens": 40,
                        "output_tokens_details": {"thinking_tokens": 30}}
                }).to_string()),
                (200, json!({
                    "content": [{"type": "text", "text": final_json()}], "stop_reason": "end_turn",
                    "usage": {"input_tokens": 20, "cache_read_input_tokens": 150, "output_tokens": 60}
                }).to_string()),
                (200, json!({
                    "content": [{"type": "text", "text": "Stay out."}], "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }).to_string()),
            ],
            "",
        )
        .await;
        let client = ProviderClient::new(
            Provider::Anthropic,
            &base(&url),
            "key-a",
            "claude-fable-5-2",
            "max",
        );

        let (calls, state) = tool_turn(client.turn(first_turn()).await.unwrap());
        assert_eq!(
            calls,
            [AnalystToolCall {
                id: "toolu_1".into(),
                name: "sql".into(),
                input: json!({"query": "SELECT 1"})
            }]
        );
        let output = final_turn(
            client
                .turn(last_turn(state, "toolu_1", "sql", true))
                .await
                .unwrap(),
        );
        assert_eq!(output.brief.posture, Posture::TrustEngine);
        assert_eq!(
            client.usage(),
            TokenUsage {
                input: 120,
                cached_input: 150,
                cache_write: 50,
                output: 100,
                thinking: 30
            }
        );
        let layer_c = ProviderClient::new(
            Provider::Anthropic,
            &base(&url),
            "key-a",
            "claude-haiku-5-5",
            "low",
        );
        assert_eq!(
            layer_c.ask("SYS-C", "Do we box?").await.unwrap(),
            "Stay out."
        );

        let requests = requests.lock().unwrap();
        let (head, first) = &requests[0];
        assert!(head.starts_with("post /v1/messages "), "{head}");
        assert!(head.contains("x-api-key: key-a"));
        assert!(head.contains("anthropic-version: 2023-06-01"));
        assert_eq!(first["model"], "claude-fable-5-2");
        assert_eq!(first["system"], "SYS");
        assert_eq!(first["tools"], analyst_tool_schemas());
        assert!(first.get("tool_choice").is_none());
        assert!(first.get("thinking").is_none());
        assert_eq!(
            first["messages"],
            json!([{"role": "user", "content": DIGEST}])
        );
        assert_eq!(first["output_config"]["effort"], "max");
        let format = &first["output_config"]["format"];
        assert_eq!(format["type"], "json_schema");
        assert!(format["schema"]["properties"]["proactive_call"]["anyOf"].is_array());
        assert_eq!(first["cache_control"], json!({"type": "ephemeral"}));

        let (_, last) = &requests[1];
        assert_eq!(
            last["messages"][1],
            json!({"role": "assistant", "content": content})
        );
        assert_eq!(
            last["messages"][2],
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "rows", "is_error": true}
            ]})
        );
        assert_eq!(last["tools"], analyst_tool_schemas());
        assert_eq!(last["tool_choice"], json!({"type": "none"}));

        let (_, ask) = &requests[2];
        assert_eq!(ask["model"], "claude-haiku-5-5");
        assert_eq!(ask["output_config"], json!({"effort": "low"}));
        assert_eq!(
            ask["messages"],
            json!([{"role": "user", "content": "Do we box?"}])
        );
        assert!(ask.get("tools").is_none());
    }

    #[tokio::test]
    async fn openai_turns_follow_the_responses_api() {
        let output_items = json!([
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc", "summary": []},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "score_custom_plan", "arguments": "{\"plan\":\"stay_out\"}"}
        ]);
        let (url, requests) = mock_headers(
            vec![
                (200, json!({
                    "output": output_items,
                    "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 60},
                        "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 40}}
                }).to_string()),
                (200, json!({
                    "output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": final_json()}]}],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }).to_string()),
            ],
            "",
        )
        .await;
        let client = ProviderClient::new(
            Provider::OpenAi,
            &base(&url),
            "key-o",
            "gpt-6.2-sol",
            "medium",
        );

        let (calls, state) = tool_turn(client.turn(first_turn()).await.unwrap());
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].input, json!({"plan": "stay_out"}));
        let output = final_turn(
            client
                .turn(last_turn(state, "call_1", "score_custom_plan", true))
                .await
                .unwrap(),
        );
        assert_eq!(output.brief.call, "Stay out.");
        assert_eq!(
            client.usage(),
            TokenUsage {
                input: 50,
                cached_input: 60,
                cache_write: 0,
                output: 55,
                thinking: 40
            }
        );

        let requests = requests.lock().unwrap();
        let (head, first) = &requests[0];
        assert!(head.starts_with("post /v1/responses "), "{head}");
        assert!(head.contains("authorization: bearer key-o"));
        assert_eq!(first["model"], "gpt-6.2-sol");
        assert_eq!(first["instructions"], "SYS");
        assert_eq!(first["input"], json!([{"role": "user", "content": DIGEST}]));
        assert_eq!(first["reasoning"], json!({"effort": "medium"}));
        assert_eq!(first["store"], false);
        let tool = &first["tools"][1];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], "sql");
        assert_eq!(
            tool["parameters"],
            analyst_tool_schemas()[1]["input_schema"]
        );
        assert_eq!(tool["strict"], false);
        assert!(first.get("tool_choice").is_none());
        let format = &first["text"]["format"];
        assert_eq!(format["type"], "json_schema");
        assert_eq!(format["strict"], true);
        assert_eq!(
            format["schema"]["properties"]["brief"]["properties"]["pilot_context"]["type"],
            json!(["string", "null"])
        );

        let (_, last) = &requests[1];
        let input = last["input"].as_array().unwrap();
        assert_eq!(input[1..3], output_items.as_array().unwrap()[..]);
        assert_eq!(
            input[3],
            json!({"type": "function_call_output", "call_id": "call_1", "output": "error: rows"})
        );
        assert_eq!(last["tool_choice"], "none");
        assert_eq!(last["tools"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn gemini_turns_follow_generate_content() {
        let content = json!({"role": "model", "parts": [
            {"functionCall": {"id": "fc-1", "name": "sql", "args": {"query": "SELECT 1"}},
                "thoughtSignature": "sig"}
        ]});
        let (url, requests) =
            mock_headers(
                vec![
                (200, json!({
                    "candidates": [{"content": content}],
                    "usageMetadata": {"promptTokenCount": 100, "cachedContentTokenCount": 40,
                        "candidatesTokenCount": 10, "thoughtsTokenCount": 30}
                }).to_string()),
                (200, json!({
                    "candidates": [{"content": {"role": "model", "parts": [
                        {"text": "Weighing it.", "thought": true},
                        {"text": final_json(), "thoughtSignature": "sig-2"}
                    ]}}],
                    "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
                }).to_string()),
            ],
                "",
            )
            .await;
        let client = ProviderClient::new(
            Provider::Gemini,
            &base(&url),
            "key-g",
            "gemini-4-neon",
            "high",
        );

        let (calls, state) = tool_turn(client.turn(first_turn()).await.unwrap());
        assert_eq!(calls[0].id, "fc-1");
        assert_eq!(calls[0].input, json!({"query": "SELECT 1"}));
        let output = final_turn(
            client
                .turn(last_turn(state, "fc-1", "sql", false))
                .await
                .unwrap(),
        );
        assert_eq!(output.brief.call, "Stay out.");
        assert_eq!(
            client.usage(),
            TokenUsage {
                input: 70,
                cached_input: 40,
                cache_write: 0,
                output: 45,
                thinking: 30
            }
        );

        let requests = requests.lock().unwrap();
        let (head, first) = &requests[0];
        assert!(
            head.starts_with("post /v1beta/models/gemini-4-neon:generatecontent "),
            "{head}"
        );
        assert!(head.contains("x-goog-api-key: key-g"));
        assert_eq!(
            first["systemInstruction"],
            json!({"parts": [{"text": "SYS"}]})
        );
        assert_eq!(
            first["contents"],
            json!([{"role": "user", "parts": [{"text": DIGEST}]}])
        );
        let declaration = &first["tools"][0]["functionDeclarations"][1];
        assert_eq!(declaration["name"], "sql");
        assert_eq!(
            declaration["parametersJsonSchema"],
            analyst_tool_schemas()[1]["input_schema"]
        );
        assert!(declaration.get("parameters").is_none());
        assert!(first.get("toolConfig").is_none());
        let config = &first["generationConfig"];
        assert_eq!(config["thinkingConfig"], json!({"thinkingLevel": "high"}));
        assert_eq!(
            config["responseFormat"]["text"]["mimeType"],
            "APPLICATION_JSON"
        );
        assert_eq!(
            config["responseFormat"]["text"]["schema"]["properties"]["proactive_call"]["type"],
            json!(["object", "null"])
        );

        let (_, last) = &requests[1];
        assert_eq!(last["contents"][1], content);
        assert_eq!(
            last["contents"][2],
            json!({"role": "user", "parts": [{"functionResponse":
                {"id": "fc-1", "name": "sql", "response": {"result": "rows"}}}]})
        );
        assert_eq!(
            last["toolConfig"],
            json!({"functionCallingConfig": {"mode": "NONE"}})
        );
    }
}
