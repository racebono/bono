//! The language models the race engineer talks through, whoever runs them: a [`Model`] is one
//! conversation with one, tool calls included. [`claude`] is Claude's (the Claude API),
//! [`ollama`] any model Ollama runs, and [`bono_cloud`] Claude through Bono's website, for the
//! signed-in account; others (e.g. OpenAI's) implement the same trait.

use crate::{
    account::Account,
    config::{ModelConfig, ModelProvider},
    engineer::answer::{prompt::ToolDef, transcript::TranscriptEntry},
};
use futures::future::BoxFuture;
pub use openai::DEFAULT_BASE_URL as OPENAI_DEFAULT_BASE_URL;
use std::{collections::BTreeMap, ops::AddAssign, sync::Arc};

pub mod bono_cloud;
pub mod claude;
pub mod ollama;
pub mod openai;
mod text;
mod tool;

pub use tool::{ToolHandler, Tools};

/// A model a provider offers.
#[derive(Debug, Clone)]
pub struct ModelOption {
    /// What it's asked for by, e.g. `claude-sonnet-5-5` or `qwen3.5:9b`
    pub name: String,
    /// Its size on disk, in bytes, for one run on this PC (or another)
    pub size: Option<u64>,
    /// The effort levels it takes, lowest first, when the provider says (OpenRouter's
    /// `reasoning.supported_efforts`). `None`: not said, any may be tried
    pub efforts: Option<Vec<String>>,
}

/// The models the provider `config` picks offers (for Ollama, the ones pulled at its host; for
/// an OpenAI-compatible API, the ones at its URL; for Bono Cloud, the ones `account` may use).
pub async fn models(
    config: &ModelConfig,
    account: Option<&Account>,
    client: &reqwest::Client,
) -> anyhow::Result<Vec<ModelOption>> {
    match config.provider() {
        ModelProvider::BonoCloud => bono_cloud::models(account, client).await,
        ModelProvider::Claude => claude::models(&config.claude, client).await,
        ModelProvider::Ollama => ollama::models(config.ollama.host().as_deref(), client).await,
        ModelProvider::OpenAi => {
            let openai = &config.openai;
            openai::models(
                openai.base_url().as_deref(),
                openai.api_key().as_deref(),
                client,
            )
            .await
        }
    }
}

/// Input to a stateless single-turn BYOK provider call.
pub struct TurnRequest<'a> {
    pub system: Arc<str>,
    pub messages: &'a [TranscriptEntry],
    pub tool_defs: &'a [ToolDef],
    pub tools: &'a Tools,
    pub tool_result_note: Option<&'a str>,
    pub max_tool_rounds: usize,
    pub max_retries: u32,
}

/// What a turn hands out as it runs (see [`Model::send_streaming`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Streamed<'a> {
    /// More of the reply's text
    Text(&'a str),
    /// The model's client tools are about to run, called by these names with these inputs (null
    /// when not valid JSON): everything it wrote before them was handed out
    Tools(&'a [(&'a str, &'a serde_json::Value)]),
    /// What the model wrote so far doesn't answer: it's about to read more of the pilot's
    /// questions (see [`Model::set_steer`]), or to be asked again without the calls it just made,
    /// which don't run
    Unanswered,
}

/// A conversation with a language model.
pub trait Model: Send {
    /// Sends the user's message and runs the model's turn to its end, tool calls included, with
    /// the reply's text handed to `on_event` as the model writes it: put together, the
    /// [`Streamed::Text`] pieces are [`Reply::text`]. [`Streamed::Tools`] comes once before each
    /// response's client tools run, after all of that response's text. Text already handed over
    /// stays said, even if the turn then fails, or ends in a refusal. On an error, or if the
    /// returned future is dropped before it finishes, the conversation is left as it was before
    /// the call.
    fn send_streaming<'a>(
        &'a mut self,
        text: String,
        on_event: &'a mut (dyn FnMut(Streamed<'_>) + Send),
    ) -> BoxFuture<'a, anyhow::Result<Reply>>;

    /// Like [`Self::send_streaming`], without the text as it comes.
    #[cfg_attr(not(test), allow(dead_code))]
    fn send(&mut self, text: String) -> BoxFuture<'_, anyhow::Result<Reply>> {
        Box::pin(async move { self.send_streaming(text, &mut |_: Streamed<'_>| {}).await })
    }

    /// Starts the conversation over, e.g. for a new session: forgets every message. The settings
    /// and tools stay.
    fn reset(&mut self);

    /// Goes up whenever the conversation forgets earlier messages on its own (trimmed to fit a
    /// limit, compacted, started over): what they said may be gone. Not when it drops what a
    /// question brings again with every turn (its telemetry snapshot, old tool results).
    fn forgotten(&self) -> u64 {
        0
    }

    /// Every turn's tokens so far (resets included), by the model that answered it.
    #[allow(dead_code)]
    fn usage(&self) -> &BTreeMap<String, Usage>;

    /// The game session the conversation is about now. Bono Cloud's requests draw on a lease
    /// for it (see [`bono_cloud::Lease`]); the others don't need to know.
    fn set_game_session(&mut self, _game: &bono_cloud::GameSession) {}

    /// A note added after the tool results of the next questions' turns, e.g. which language to
    /// answer in: it's then the last thing the model reads before answering, after telemetry in
    /// another language. `None`: no note. Claude's conversations add it as a text block after the results; the others don't.
    fn set_tool_result_note(&mut self, _note: Option<Arc<str>>) {}

    /// Questions the pilot asks while the next turns run, taken at each tool hand-back and added
    /// after the tool results, before the note (see [`steer_text`]). What's still in the slot when
    /// a turn ends is left there. `None`: no slot. Claude's conversations add it as a text block;
    /// OpenAI's and Ollama's to the last tool result's content, as their APIs document no user
    /// message after tool results.
    fn set_steer(&mut self, _steer: Option<Steer>) {}
}

/// The questions the pilot asks while a turn runs, waiting for the turn to take them (see
/// [`Model::set_steer`]). Clones share the slot; it's locked only to push or take, so a question
/// is either taken by the turn or left for whoever takes it next, never both.
#[derive(Clone, Default)]
pub struct Steer(Arc<std::sync::Mutex<Vec<String>>>);

impl Steer {
    /// Adds a question after the ones waiting.
    pub fn push(&self, question: String) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(question);
    }

    /// Every question waiting, in the order asked, leaving the slot empty.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// What the model reads for `questions` the pilot asked while it was working, the same for every
/// provider.
pub fn steer_text(questions: &[String]) -> String {
    let said = questions
        .iter()
        .map(|question| format!("\"{question}\""))
        .collect::<Vec<_>>()
        .join(", then ");
    format!(
        "[The pilot spoke again while you were working: {said}. Give one reply that covers what \
         they asked.]"
    )
}

/// A conversation with the model `config` picks, with the `system` prompt and `tools`. Bono
/// Cloud's draws on `lease`, the signed-in account's.
pub fn conversation(
    config: &ModelConfig,
    lease: Option<&bono_cloud::Lease>,
    system: Arc<str>,
    tools: Tools,
    client: reqwest::Client,
) -> anyhow::Result<Box<dyn Model>> {
    Ok(match config.provider() {
        ModelProvider::BonoCloud => {
            Box::new(bono_cloud::Conversation::new(lease, system, tools, client)?)
        }
        ModelProvider::Claude => Box::new(claude::Conversation::new(
            &config.claude,
            system,
            tools,
            client,
        )?),
        ModelProvider::Ollama => Box::new(ollama::Conversation::new(
            &config.ollama,
            system,
            tools,
            client,
        )?),
        ModelProvider::OpenAi => Box::new(openai::Conversation::new(
            &config.openai,
            system,
            tools,
            client,
        )?),
    })
}

/// What the model answered to one [`Model::send`].
#[derive(Debug, Clone)]
pub struct Reply {
    /// Every text block of the turn, in order (with tool calls, the model may write some before
    /// the calls and the rest after), separated by blank lines.
    pub text: String,
    pub stop: StopReason,
    /// The tokens of every request the turn took.
    pub usage: Usage,
    /// The model that wrote the turn's end: with fallbacks, not always the one asked for.
    pub model: String,
}

/// Why the model's turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// It finished its answer.
    EndTurn,
    /// It wrote one of the request's stop sequences.
    StopSequence,
    /// The answer was cut off at the most tokens it may write: `text` is incomplete.
    MaxTokens,
    /// The conversation no longer fits in the model's context window: `text` is incomplete, and
    /// every later turn would end the same way, so it needs to start over.
    ContextWindowExceeded,
    /// The model (and every fallback model) declined. The exchange isn't kept in the
    /// conversation, as if it never happened.
    Refusal,
    /// Bono Cloud's answer path: the question needs deep analysis (Hard), which the account's
    /// plan doesn't include. `text` ends with the radio line telling the pilot so.
    PlanLimit,
    /// Bono Cloud's answer path: the question needs deep analysis (Hard), and the account used
    /// this week's. `text` ends with the radio line telling the pilot so.
    HardLimit,
}

/// Tokens, by kind. Models without a prompt cache count all their input as `input_tokens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Read without the cache
    pub input_tokens: u64,
    /// Written to the cache
    pub cache_write_tokens: u64,
    /// Read from the cache
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    /// Every token read, cached or not.
    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn total_input_tokens(&self) -> u64 {
        self.input_tokens + self.cache_write_tokens + self.cache_read_tokens
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.input_tokens += other.input_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.output_tokens += other.output_tokens;
    }
}
