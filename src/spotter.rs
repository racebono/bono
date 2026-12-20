//! The spotter: follows the running simulator's telemetry about thirty times a second and calls
//! cars alongside, flags, the car's own alerts and the weather the moment they happen, without
//! anyone asking (and, if asked to, the pilot's lap times in qualifying). A port of my-engineer's
//! `spotter.cpp`.
//!
//! It reads the database on a thread of its own, with a read-only connection of its own (closed as
//! soon as the game stops, so the plugin can delete the file), and turns what changed into calls.
//! They're said in the engineer's voice: urgent ones (traffic, the pit limiter, full course
//! yellows, red flags) cut in over the engineer, which carries on afterwards; the rest wait for it
//! to finish. A call a newer one makes out of date (a car called on a side that's just cleared) is
//! dropped before it's said, or cut off while it is, and the newer call is said in its place.

use crate::{
    arrstr,
    config::{ArrayStr, Config, SpotterConfig},
    engineer::Engineer,
    sim::Sim,
    synthesizer::{Drain, Drained, Effects, Speech, Synthesizer, plays_on},
};
use bono_i18n::t;
use bono_sim::sql::{Epoch, active_epoch};
use rusqlite::{Connection, OptionalExtension, Row};
use sdl3::audio::{AudioDevice, AudioStreamOwner};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::oneshot, sync::watch};

/// Rows searched either side of the player's row for the other cars: the most cars a simulator
/// maps, plus slack.
const FRAME_WINDOW: i64 = 110;
/// Another car's row further than this (in session time) from the player's isn't used.
const MAX_FRAME_AGE: f64 = 0.5;
/// How long the database may be busy (the recorder committing) before a poll gives up.
const BUSY_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long a call is still worth saying.
const URGENT_FOR: Duration = Duration::from_millis(1500);
const OTHER_FOR: Duration = Duration::from_secs(10);
/// A lap's time is still news well into the next lap, after an engineer's long answer
const LAP_TIME_FOR: Duration = Duration::from_secs(30);
const WARM_RETRY_AFTER: Duration = Duration::from_secs(5);
/// A gap behind called this close is "close behind" rather than "within a second".
const CLOSE_BEHIND: f64 = 0.15;
/// The gap behind isn't called in the session's first seconds (the start, the field nose to tail).
const GAP_BEHIND_AFTER: f64 = 20.0;
/// The lap count and the lap's time can come a few rows apart, either way round: within this
/// (in session time), they're the same lap's.
const LAP_MATCH: f64 = 3.0;
/// The lap invalidated just past the line is the lap before, until the simulator clears it;
/// invalidated for longer, the lap after is too.
const LAP_INVALID_GRACE: f64 = 1.0;
/// A lap's time: its number is in milliseconds.
const LAP_TIME: &str = "lap time {}";
/// Calls synthesized ahead, so the first of each is said without waiting for the voice.
const WARM: [&str; 7] = [
    "car left",
    "car right",
    "three wide",
    "clear left",
    "clear right",
    "clear all round",
    "green, green, green",
];

/// Something the spotter says. `text` is English (a `{}` in it takes `number`); [`Raised::words`]
/// gives it in the pilot's language.
#[derive(Debug, Clone, PartialEq)]
pub struct Raised {
    pub text: &'static str,
    pub number: Option<i64>,
    /// Traffic, the limiter and flags that change what the pilot does right now: stale within a
    /// second or two, so they interrupt the engineer
    pub urgent: bool,
    /// When it happened, from the player's car
    pub session_time: f64,
}

impl Raised {
    fn valid_at(&self, at: Instant, now: Instant) -> bool {
        now.duration_since(at)
            < match self.urgent {
                true => URGENT_FOR,
                false if self.text == LAP_TIME => LAP_TIME_FOR,
                false => OTHER_FOR,
            }
    }

    /// Traffic updates replace the state of the sides they describe. Unrelated alerts do not.
    fn traffic_sides(&self) -> u8 {
        match self.text {
            "car left" | "still there left" | "clear left" => 1,
            "car right" | "still there right" | "clear right" => 2,
            "three wide left" => 1,
            "three wide right" => 2,
            "three wide" | "clear all round" => 3,
            _ => 0,
        }
    }

    /// What's said, in `lang` (or in English when there's no translation).
    pub fn words(&self, lang: ArrayStr<2>) -> String {
        let text = translate(self.text, lang);
        match self.number {
            Some(millis) if self.text == LAP_TIME => {
                text.replacen("{}", &lap_time(millis, lang), 1)
            }
            Some(number) => text.replacen("{}", &number.to_string(), 1),
            None => text.to_owned(),
        }
    }

    /// Worth keeping synthesized for next time: a lap time is hardly ever said again.
    fn said_again(&self) -> bool {
        self.text != LAP_TIME
    }
}

/// A lap time to the tenth, as it's said: "1 42.3" (one forty-two point three), with `lang`'s
/// decimal separator so the voice reads it as a number. In Japanese, with its units: "1分42秒3".
fn lap_time(millis: i64, lang: ArrayStr<2>) -> String {
    let tenths = (millis.max(0) + 50) / 100;
    let (minutes, seconds, tenth) = (tenths / 600, tenths % 600 / 10, tenths % 10);
    if &*lang == "ja" {
        return match minutes {
            0 => format!("{seconds}秒{tenth}"),
            _ => format!("{minutes}分{seconds}秒{tenth}"),
        };
    }
    let point = match &*lang {
        "en" | "zh" | "ko" | "hi" | "th" => '.',
        _ => ',',
    };
    match minutes {
        0 => format!("{seconds}{point}{tenth}"),
        _ => format!("{minutes} {seconds:02}{point}{tenth}"),
    }
}

/// What a call is about. A newer call about the same thing makes an older one out of date; calls
/// about anything else are left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarningCategory {
    Traffic,
    Limiter,
    Flag,
    GapBehind,
    /// One-off news (a puncture, a penalty, the weather changing): never out of date by another
    Other(&'static str),
}

impl Raised {
    fn warning_category(&self) -> WarningCategory {
        match self.text {
            "car left" | "car right" | "three wide" | "three wide left" | "three wide right"
            | "clear left" | "clear right" | "clear all round" | "still there left"
            | "still there right" => WarningCategory::Traffic,
            "limiter, limiter" => WarningCategory::Limiter,
            "full course yellow"
            | "green flag, green flag"
            | "red flag"
            | "green, green, green" => WarningCategory::Flag,
            "car close behind" | "car within a second behind" => WarningCategory::GapBehind,
            text => WarningCategory::Other(text),
        }
    }

    /// What's still true of a pending call this replaces: the side still taken when a clear
    /// replaces three wide, and the side still clear when a car comes back to the other after
    /// clear all round.
    fn remaining_traffic(&self, older: &Raised) -> Option<Raised> {
        if !self.supersedes(older) {
            return None;
        }
        let text = match (older.text, self.text) {
            ("three wide", "clear left") => "car right",
            ("three wide", "clear right") => "car left",
            ("clear all round", _) => match self.traffic_sides() {
                1 => "clear right",
                2 => "clear left",
                _ => return None,
            },
            _ => return None,
        };
        Some(Raised {
            text,
            ..older.clone()
        })
    }

    /// A traffic update replaces only the sides it describes; other updates replace the older
    /// state in their category, as urgent as they are. Only a red flag, or the race going green
    /// again, replaces a red flag: the session's stopped until it restarts.
    fn supersedes(&self, older: &Raised) -> bool {
        if self.urgent != older.urgent {
            return false;
        }
        match (self.warning_category(), older.warning_category()) {
            (WarningCategory::Traffic, WarningCategory::Traffic) => {
                self.traffic_sides() & older.traffic_sides() != 0
            }
            (WarningCategory::Flag, WarningCategory::Flag) => {
                older.text != "red flag" || matches!(self.text, "red flag" | "green, green, green")
            }
            (WarningCategory::Other(_), _) | (_, WarningCategory::Other(_)) => false,
            (new, old) => new == old,
        }
    }

    /// The same words as `other` (three wide is said the same whichever side has two cars).
    fn says_the_same_as(&self, other: &Raised) -> bool {
        let en = arrstr!("en");
        self.words(en) == other.words(en)
    }

    /// Cuts `playing` off while it's being said: it's out of date, and this says something else
    /// (the same words again would only restart it). Only urgent calls cut in; the rest take
    /// their turn.
    fn interrupts(&self, playing: &Raised) -> bool {
        self.urgent && self.supersedes(playing) && !self.says_the_same_as(playing)
    }
}

pub struct Spotter {
    /// Following the database at this path
    running: Option<Running>,
    /// Calls to say, oldest first, with when they came in
    queue: VecDeque<(Raised, Instant)>,
    /// The call being said
    saying: Option<Saying>,
    /// Calls already synthesized
    cache: HashMap<CacheKey, Arc<Speech>>,
    /// Calls being synthesized ahead
    warming: Vec<(CacheKey, oneshot::Receiver<anyhow::Result<Speech>>)>,
    /// Failed warm-ups wait before retrying the same voice, language and effects
    warm_failed: HashMap<CacheKey, Instant>,
}

/// What a call was synthesized with: the same words said another way are another call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    lang: ArrayStr<2>,
    /// The voice's model (empty without one)
    voice: PathBuf,
    /// The radio effect, as bits
    radio: u32,
    /// The speech speed, as bits
    speed: u32,
    words: String,
}

struct Running {
    db: PathBuf,
    settings: watch::Sender<(SpotterConfig, u32)>,
    calls: mpsc::Receiver<Heard>,
    stop: Arc<AtomicBool>,
}

/// What the thread sends, in order.
enum Heard {
    Call(Raised),
    /// It's gone quiet (qualifying, with the spotter off for it): nothing from before is said but
    /// lap times, if they still are
    Muted {
        lap_times: bool,
    },
    /// The recording moved on to another epoch: the calls before are about another session's cars
    Epoch,
}

impl Drop for Running {
    fn drop(&mut self) {
        // The thread notices within a poll, and closes its connection as it ends
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum Saying {
    Synthesizing {
        key: CacheKey,
        recv: oneshot::Receiver<anyhow::Result<Speech>>,
        call: Raised,
        at: Instant,
    },
    Playing {
        /// Dropping it stops the call, mid-word if need be
        stream: AudioStreamOwner,
        drain: Drain,
        call: Raised,
    },
}

impl Spotter {
    pub fn new() -> Self {
        Self {
            running: None,
            queue: VecDeque::new(),
            saying: None,
            cache: HashMap::new(),
            warming: Vec::new(),
            warm_failed: HashMap::new(),
        }
    }

    /// Whether a call is being said or waits to be: the engineer's unprompted speech waits for it
    pub fn is_busy(&self) -> bool {
        self.saying.is_some() || !self.queue.is_empty()
    }

    /// Called every frame: follows the running simulator's database while the spotter is on, and
    /// says its calls, holding the engineer while it does.
    pub fn update(
        &mut self,
        rt: &Handle,
        sim: Option<&mut Sim>,
        config: &Config,
        synth: &mut Synthesizer,
        speaker: Option<&AudioDevice>,
        engineer: &mut Engineer,
    ) {
        let settings = config.get().spotter.clone();
        let frequency = config.get().opponent_frequency().get();
        let db = sim
            .filter(|_| *settings.enabled())
            .and_then(|sim| sim.database())
            .map(|pool| pool.database().path().to_owned());
        self.follow_database(db, &settings, frequency);

        let lang = self.language(config, &settings, engineer);
        if self.running.is_some() {
            while let Some(heard) = self
                .running
                .as_ref()
                .and_then(|running| running.calls.try_recv().ok())
            {
                self.heard(heard, Instant::now());
            }
            self.warm(rt, config, synth, lang);
        }

        self.say(rt, config, synth, speaker, engineer, lang);
    }

    /// Follows `db`, or stops following when there's none. Starting on another database, or
    /// stopping, drops the calls waiting and the one being said: they're about the old session.
    fn follow_database(&mut self, db: Option<PathBuf>, settings: &SpotterConfig, frequency: u32) {
        match (&mut self.running, db) {
            (Some(running), Some(db)) if running.db == db => {
                running.settings.send_if_modified(|current| {
                    let changed = *current != (settings.clone(), frequency);
                    *current = (settings.clone(), frequency);
                    changed
                });
            }
            (_, Some(db)) => {
                self.running = Some(Running::start(db, settings.clone(), frequency));
                self.queue.clear();
                self.saying = None;
            }
            (_, None) => {
                if self.running.take().is_some() {
                    self.queue.clear();
                    self.saying = None;
                }
            }
        }
    }

    fn heard(&mut self, heard: Heard, at: Instant) {
        match heard {
            Heard::Call(call) => self.hear(call, at),
            // The calls waiting, and the one being said, but for lap times if they're still said
            Heard::Muted { lap_times } => {
                let kept = |call: &Raised| lap_times && call.text == LAP_TIME;
                self.queue.retain(|(call, _)| kept(call));
                if !matches!(
                    &self.saying,
                    Some(Saying::Synthesizing { call, .. } | Saying::Playing { call, .. })
                        if kept(call)
                ) {
                    self.saying = None;
                }
            }
            // The calls waiting, and the one being said
            Heard::Epoch => {
                self.queue.clear();
                self.saying = None;
            }
        }
    }

    /// The speaker `which` is gone (unplugged): the call on it is dropped, so the spotter says the
    /// next ones and the engineer is let go.
    pub fn speaker_removed(&mut self, which: u32) {
        if let Some(Saying::Playing { stream, .. }) = &self.saying
            && plays_on(stream, which)
        {
            log::warn!("The speaker was removed while the spotter was speaking");
            self.saying = None;
        }
    }

    /// A new call: whatever it makes out of date goes before it's said (or, when it's being said,
    /// is cut off), and it waits its turn. Replacing the call being said, it takes that call's
    /// turn: next, after what that call still had to say.
    fn hear(&mut self, call: Raised, at: Instant) {
        // The words being said already say it: they're now about the newer state
        if let Some(Saying::Playing { call: playing, .. }) = &mut self.saying
            && call.supersedes(playing)
            && call.says_the_same_as(playing)
        {
            Self::retire(&mut self.queue, &call);
            *playing = call;
            return;
        }
        let place = self.drop_outdated(at, Some(&call));
        let queued = Self::enqueue(&mut self.queue, call, at);
        if let Some(place) = place.filter(|place| *place < queued)
            && let Some(call) = self.queue.remove(queued)
        {
            self.queue.insert(place, call);
        }
    }

    /// Queues `call`, in the turn of the first call it replaces (after what that call still had
    /// to say), or else at the back. Where it went.
    fn enqueue(queue: &mut VecDeque<(Raised, Instant)>, call: Raised, at: Instant) -> usize {
        let place = Self::retire(queue, &call).unwrap_or(queue.len());
        queue.insert(place, (call, at));
        place
    }

    /// Drops the queued calls `call` makes out of date, keeping what's still true of them. Where
    /// the first of them was, for `call` to take its turn.
    fn retire(queue: &mut VecDeque<(Raised, Instant)>, call: &Raised) -> Option<usize> {
        let mut place = None;
        let mut kept = 0;
        queue.retain_mut(|(queued, _)| {
            let keep = if let Some(remaining) = call.remaining_traffic(queued) {
                *queued = remaining;
                place.get_or_insert(kept + 1);
                true
            } else if call.supersedes(queued) {
                place.get_or_insert(kept);
                false
            } else {
                true
            };
            kept += usize::from(keep);
            keep
        });
        place
    }

    /// The installed voice language the spotter would speak in when enabled, if any.
    pub fn active_voice(&self, config: &Config, engineer: &Engineer) -> Option<ArrayStr<2>> {
        let (enabled, spotter_lang) = {
            let config = config.get();
            (*config.spotter.enabled(), *config.spotter.language())
        };
        if !enabled {
            return None;
        }
        let lang = spotter_lang.unwrap_or_else(|| engineer.language(config));
        engineer.voice(config, lang)
    }

    /// The calls' language: the configured one, or the pilot's; the engineer's fallback without
    /// a voice for it (English without any voice, when nothing can say them anyway).
    fn language(
        &self,
        config: &Config,
        settings: &SpotterConfig,
        engineer: &Engineer,
    ) -> ArrayStr<2> {
        let lang = settings
            .language()
            .unwrap_or_else(|| engineer.language(config));
        engineer.voice(config, lang).unwrap_or(arrstr!("en"))
    }

    fn key(config: &Config, lang: ArrayStr<2>, words: String) -> CacheKey {
        let config = config.get();
        let voice = config
            .voices()
            .get(&lang)
            .map(|path| path.as_std_path().to_owned());
        CacheKey {
            lang,
            voice: voice.unwrap_or_default(),
            radio: config.radio_effect().to_bits(),
            speed: config.speech_speed().to_bits(),
            words,
        }
    }

    fn effects(config: &Config) -> Effects {
        // Calls are short and come in bursts: no roger beep after each
        Effects {
            beep_volume: 0.0,
            ..config.get().synth_effects()
        }
    }

    /// Synthesizes the traffic calls and the race start ahead, so the first ones aren't late.
    fn warm(&mut self, rt: &Handle, config: &Config, synth: &mut Synthesizer, lang: ArrayStr<2>) {
        self.finish_warming(Instant::now());

        // Ones for other settings (a slider being dragged) would hold up the ones for these: the
        // voice skips those dropped before it gets to them
        let now = Self::key(config, lang, String::new());
        self.warming.retain(|(key, _)| {
            key.lang == now.lang
                && key.voice == now.voice
                && key.radio == now.radio
                && key.speed == now.speed
        });

        let (traffic, race_starts) = {
            let spotter = &config.get().spotter;
            (*spotter.traffic(), *spotter.race_starts())
        };
        for text in WARM {
            let enabled = match text {
                "green, green, green" => race_starts,
                _ => traffic,
            };
            if !enabled {
                continue;
            }
            let words = translate(text, lang).to_owned();
            let key = Self::key(config, lang, words.clone());
            if self.cache.contains_key(&key)
                || self.warm_failed.contains_key(&key)
                || self.warming.iter().any(|(k, _)| *k == key)
            {
                continue;
            }
            let recv = synth.synthesize(rt, lang, words, Self::effects(config));
            self.warming.push((key, recv));
        }
    }

    fn finish_warming(&mut self, now: Instant) {
        self.warm_failed
            .retain(|_, at| now.duration_since(*at) < WARM_RETRY_AFTER);
        self.warming
            .retain_mut(|(key, recv)| match recv.try_recv() {
                Ok(Ok(speech)) => {
                    self.cache.insert(key.clone(), Arc::new(speech));
                    false
                }
                Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {
                    self.warm_failed.insert(key.clone(), now);
                    false
                }
                Err(oneshot::error::TryRecvError::Empty) => true,
            });
    }

    /// Drops the call being said once it's out of date (expired before it was heard, or replaced by
    /// `newer`), so it no longer holds the engineer and the newer call is said straight away.
    /// Replaced by `newer`, where in the queue `newer` goes to take its turn.
    fn drop_outdated(&mut self, now: Instant, newer: Option<&Raised>) -> Option<usize> {
        match &self.saying {
            Some(Saying::Synthesizing { call, at, .. }) => {
                let valid = call.valid_at(*at, now);
                let superseded = newer.is_some_and(|newer| newer.supersedes(call));
                if !valid || superseded {
                    let mut place = None;
                    if valid && let Some(newer) = newer {
                        place = Some(0);
                        if let Some(remaining) = newer.remaining_traffic(call) {
                            self.queue.push_front((remaining, *at));
                            place = Some(1);
                        }
                    }
                    self.saying = None;
                    return place;
                }
                None
            }
            // Started, so not restated: the pilot heard (part of) it, and the newer call is what
            // matters now
            Some(Saying::Playing { call, .. })
                if newer.is_some_and(|newer| newer.interrupts(call)) =>
            {
                log::debug!("Cutting off the spotter's \"{}\": out of date", call.text);
                self.saying = None;
                Some(0)
            }
            _ => None,
        }
    }

    fn say(
        &mut self,
        rt: &Handle,
        config: &Config,
        synth: &mut Synthesizer,
        speaker: Option<&AudioDevice>,
        engineer: &mut Engineer,
        lang: ArrayStr<2>,
    ) {
        self.drop_outdated(Instant::now(), None);

        // The call being said
        match &mut self.saying {
            // Ready or not, it isn't said over the talk button's beep. An urgent call doesn't wait
            // with it
            Some(Saying::Synthesizing { call, at, .. })
                if !call.urgent && engineer.is_beeping() =>
            {
                let now = Instant::now();
                let urgent =
                    |(queued, at): &(Raised, Instant)| queued.urgent && queued.valid_at(*at, now);
                if self.queue.iter().any(urgent) {
                    self.queue.push_front((call.clone(), *at));
                    self.saying = None;
                }
            }
            Some(Saying::Synthesizing {
                key, recv, call, ..
            }) => match recv.try_recv() {
                Ok(Ok(speech)) => {
                    let speech = Arc::new(speech);
                    if call.said_again() {
                        self.cache.insert(key.clone(), speech.clone());
                    }
                    if let Some(Saying::Synthesizing { call, .. }) = self.saying.take() {
                        self.saying = self.play(config, speaker, &speech, call);
                        tell_said(&self.saying, engineer);
                    }
                }
                Ok(Err(e)) => {
                    log::warn!("Error synthesizing a spotter call: {e:#}");
                    self.saying = None;
                }
                Err(oneshot::error::TryRecvError::Closed) => self.saying = None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            },
            // A speaker that stops taking audio doesn't keep the spotter (and the engineer) waiting
            Some(Saying::Playing { stream, drain, .. }) => {
                match drain.check(stream.queued_bytes().ok(), false, Instant::now()) {
                    Drained::Playing => {}
                    Drained::Done => self.saying = None,
                    Drained::Stalled => {
                        log::warn!("The speaker stopped playing a spotter call");
                        self.saying = None;
                    }
                }
            }
            None => {}
        }

        // The next call: urgent ones first, the rest once the engineer and the talk button's beep
        // are quiet
        if self.saying.is_none() {
            let now = Instant::now();
            self.queue.retain(|(call, at)| call.valid_at(*at, now));

            let next = match self.queue.iter().position(|(call, _)| call.urgent) {
                Some(urgent) => Some(urgent),
                None if !engineer.is_speaking() && !engineer.is_beeping() => {
                    (!self.queue.is_empty()).then_some(0)
                }
                None => None,
            };

            if let Some((call, at)) = next.and_then(|next| self.queue.remove(next)) {
                let words = call.words(lang);
                let key = Self::key(config, lang, words.clone());
                self.saying = match self.cache.get(&key).cloned() {
                    Some(speech) => self.play(config, speaker, &speech, call),
                    None => {
                        let recv = synth.synthesize(rt, lang, words, Self::effects(config));
                        Some(Saying::Synthesizing {
                            key,
                            recv,
                            call,
                            at,
                        })
                    }
                };
                tell_said(&self.saying, engineer);
            }
        }

        // The engineer waits while the spotter speaks, and carries on after
        engineer.hold(self.saying.is_some());
    }

    fn play(
        &self,
        config: &Config,
        speaker: Option<&AudioDevice>,
        speech: &Speech,
        call: Raised,
    ) -> Option<Saying> {
        let speaker = speaker?;
        let gain = {
            let config = config.get();
            *config.master_volume() * *config.spotter_volume()
        };
        let mut speech = Speech {
            samples: speech.samples.clone(),
            sample_rate: speech.sample_rate,
        };
        speech.amplify(gain);
        match speech.play(speaker) {
            Ok(stream) => Some(Saying::Playing {
                stream,
                drain: Drain::new(Instant::now()),
                call,
            }),
            Err(e) => {
                log::warn!("Error playing a spotter call: {e}");
                None
            }
        }
    }
}

/// Tells the engineer the call that just started playing, if one did: they don't say it again
fn tell_said(saying: &Option<Saying>, engineer: &Engineer) {
    if let Some(Saying::Playing { call, .. }) = saying {
        engineer.notify_spotter_call(call.words(arrstr!("en")), call.traffic_sides() != 0);
    }
}

impl Running {
    fn start(db: PathBuf, settings: SpotterConfig, frequency: u32) -> Self {
        let (settings, settings_recv) = watch::channel((settings, frequency));
        let (send, calls) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));

        let thread_db = db.clone();
        let thread_stop = stop.clone();
        let spawned = std::thread::Builder::new()
            .name("spotter".into())
            .spawn(move || follow(&thread_db, settings_recv, send, &thread_stop));
        if let Err(e) = spawned {
            log::error!("Couldn't start the spotter: {e}");
        }

        log::info!("Spotter following {}", db.display());
        Self {
            db,
            settings,
            calls,
            stop,
        }
    }
}

/// Polls the database until stopped, sending the calls.
fn follow(
    db: &Path,
    settings: watch::Receiver<(SpotterConfig, u32)>,
    calls: mpsc::Sender<Heard>,
    stop: &AtomicBool,
) {
    let conn = match open(db) {
        Ok(conn) => conn,
        Err(e) => {
            log::error!("The spotter couldn't open {}: {e}", db.display());
            return;
        }
    };

    let mut logic = Logic::default();
    let mut sizes = Sizes::default();
    let mut last_id = None;
    let mut epoch = None;
    let mut failing = false;
    let mut muted = false;
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let (config, frequency) = settings.borrow().clone();

        let followed = epoch;
        let polled = poll(
            &conn,
            &mut logic,
            &mut sizes,
            &config,
            frequency,
            &mut last_id,
            &mut epoch,
        );
        if epoch != followed && calls.send(Heard::Epoch).is_err() {
            return;
        }
        match polled {
            Ok(raised) => {
                failing = false;
                let lap_times = *config.qualifying_lap_times();
                for heard in outgoing(raised, logic.muted, lap_times, &mut muted) {
                    if calls.send(heard).is_err() {
                        return;
                    }
                }
            }
            // The recorder is busy, or hasn't made its tables yet: the next poll tries again
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    log::debug!("Spotter poll failed: {e}");
                }
            }
        }

        let period = Duration::from_secs_f64(config.poll_interval().clamp(0.005, 1.0));
        std::thread::sleep(period.saturating_sub(start.elapsed()));
    }
}

/// What a poll sends: [`Heard::Muted`] if it's just gone quiet, then its calls (quiet, only lap
/// times, which aren't to be dropped with what came before). `lap_times`: whether they're said.
fn outgoing(raised: Vec<Raised>, muted: bool, lap_times: bool, was_muted: &mut bool) -> Vec<Heard> {
    let went_quiet = muted && !*was_muted;
    *was_muted = muted;
    went_quiet
        .then_some(Heard::Muted { lap_times })
        .into_iter()
        .chain(raised.into_iter().map(Heard::Call))
        .collect()
}

pub(crate) fn open(db: &Path) -> rusqlite::Result<Connection> {
    let conn = bono_sim::recorder::open_read_only(db)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // The default 2 MiB cache is smaller than one 8 MiB BONOVFS1 chunk
    conn.pragma_update(None, "cache_size", -16_384)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(conn)
}

/// The calls for the player's newest row, if it's new. Only the newest epoch's rows count (see
/// `bono_sim::sql`): in another session, what was called before starts over, and until the player
/// has a row in it (spectating, or a replay, which isn't recorded) there's nothing to call. The
/// epoch and its rows are read in one transaction, so they're as of the same write.
fn poll(
    conn: &Connection,
    logic: &mut Logic,
    sizes: &mut Sizes,
    config: &SpotterConfig,
    frequency: u32,
    last_id: &mut Option<i64>,
    seen_epoch: &mut Option<i64>,
) -> rusqlite::Result<Vec<Raised>> {
    let _snapshot = conn.unchecked_transaction()?;
    let epoch = active_epoch(conn)?;
    if epoch.id != *seen_epoch {
        *seen_epoch = epoch.id;
        *logic = Logic::default();
        // Its cars' sizes are read again from its own standings (preserving schema flags)
        sizes.reset_for_epoch();
        // A cleared recording numbers its rows from 1 again
        *last_id = None;
    }
    let schema = sizes.schema(conn)?;
    let Some(mut row) = latest_live(conn, &epoch, sizes, schema)? else {
        return Ok(Vec::new());
    };
    if Some(row.car.id) == *last_id {
        // Switched off for qualifying while no new rows come (the game paused): quiet all the same
        logic.mute(config);
        return Ok(Vec::new());
    }

    // Only once it's all read: a row that failed is tried again, rather than left unfollowed
    let id = row.car.id;
    sizes.update(conn, None, &epoch)?;
    sizes.apply(&mut row.car);
    let player = player_from_latest(conn, row)?;
    let mut others = frame(conn, &player.car, frequency, &epoch)?;
    others.iter_mut().for_each(|other| sizes.apply(other));
    let wheels = wheels(conn, player.car.id)?;
    let scoring = scoring_live(conn, &epoch, sizes, schema)?;
    *last_id = Some(id);
    Ok(logic.update(config, &player, &others, &wheels, scoring.as_ref()))
}

/// Runs the spotter over a recording, as fast as it can, from the player's first row to the last:
/// every call it would have made, for testing without the game.
#[cfg_attr(not(test), allow(dead_code))]
pub fn replay(db: &Path, config: &SpotterConfig) -> rusqlite::Result<Vec<Raised>> {
    let conn = open(db)?;
    let mut statement = conn.prepare(&format!(
        "SELECT {CAR_COLUMNS} FROM telemetry WHERE is_player = 1 ORDER BY id"
    ))?;
    let cars = statement
        .query_map([], car)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut logic = Logic::default();
    let mut sizes = Sizes::default();
    let mut calls = Vec::new();
    for mut car in cars.into_iter().filter(|car| car.time.is_some()) {
        let time = car.time;
        sizes.update(&conn, time, &Epoch::ALL)?;
        sizes.apply(&mut car);
        let player = player(&conn, car)?;
        let mut others = frame(&conn, &player.car, 5, &Epoch::ALL)?;
        others.iter_mut().for_each(|other| sizes.apply(other));
        let wheels = wheels(&conn, player.car.id)?;
        let scoring = scoring(&conn, time, &Epoch::ALL)?;
        calls.extend(logic.update(config, &player, &others, &wheels, scoring.as_ref()));
    }
    Ok(calls)
}

// --------------------------------------------------------------------------- what it reads

const CAR_COLUMNS: &str =
    "id, vehicle_id, session_time, in_pit_lane, speed, position_x, position_y, position_z, heading";

#[derive(Debug, Clone, Default)]
struct Car {
    id: i64,
    vehicle: i64,
    time: Option<f64>,
    in_pit_lane: bool,
    speed: Option<f64>,
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
    heading: Option<f64>,
    /// The car's size, when its slot's newest standing gives a plausible one
    size: Option<Size>,
}

/// The car size the overlap distances in [`SpotterConfig`] are for (metres): both cars about a
/// GT3 car's size.
const REFERENCE_LENGTH: f64 = 4.8;
const REFERENCE_WIDTH: f64 = 2.0;
/// Recorded sizes outside these (metres) aren't trusted: the car's taken to be the reference size.
const PLAUSIBLE_LENGTH: std::ops::RangeInclusive<f64> = 2.0..=7.0;
const PLAUSIBLE_WIDTH: std::ops::RangeInclusive<f64> = 1.2..=2.6;

/// A car's size in metres.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Size {
    width: f64,
    length: f64,
}

impl Size {
    /// Both recorded dimensions, when both are there and plausible.
    fn plausible(width: Option<f64>, length: Option<f64>) -> Option<Size> {
        let (width, length) = (width?, length?);
        (PLAUSIBLE_WIDTH.contains(&width) && PLAUSIBLE_LENGTH.contains(&length))
            .then_some(Size { width, length })
    }
}

/// Column capability flags probed once per spotter connection instead of at 30 Hz.
#[derive(Debug, Clone, Copy)]
struct SchemaFlags {
    has_alongside: bool,
    has_under_yellow: bool,
    has_lap_time_counts: bool,
    has_finish_status: bool,
    has_forecast_generation: bool,
}

impl SchemaFlags {
    fn read(conn: &Connection) -> rusqlite::Result<Self> {
        let has_alongside = conn
            .prepare_cached(
                "SELECT count(*) FROM pragma_table_info('telemetry') \
                 WHERE name IN ('cars_left', 'cars_right')",
            )?
            .query_row([], |row| row.get::<_, i64>(0))?
            == 2;
        Ok(Self {
            has_alongside,
            has_under_yellow: conn.column_exists(None, "standings", "under_yellow")?,
            has_lap_time_counts: conn.column_exists(None, "standings", "lap_time_counts")?,
            has_finish_status: conn.column_exists(None, "standings", "finish_status")?,
            has_forecast_generation: conn.column_exists(None, "forecast", "generation")?,
        })
    }
}

/// The player's latest telemetry row with its per-row alert columns read in one query.
#[derive(Debug, Clone)]
struct LatestPlayer {
    car: Car,
    lap_invalidated: bool,
    engine_overheating: bool,
    gap_behind: Option<f64>,
    alongside: Option<[u8; 2]>,
}

/// Every car's size, from the newest standing of its slot, plus per-epoch live cursors so 30 Hz
/// polling stays O(new rows) even while the player is garaged, retired, or spectating.
#[derive(Debug, Default)]
struct Sizes {
    /// The newest standing read: (id, vehicle, session time), to tell it's still there
    last: Option<(i64, Option<i64>, Option<f64>)>,
    /// Vehicle -> size; a vehicle missing has none
    sizes: HashMap<i64, Size>,
    /// The recording has the columns (recordings made before them don't)
    recorded: bool,
    /// Replaying: the sessions (their clocks started again) the player's rows and the standings
    /// read have gone through, and their latest clocks
    replay: [(u32, Option<f64>); 2],
    /// Schema capability flags cached once per connection
    schema: Option<SchemaFlags>,
    /// Highest `telemetry.id` already scanned for `is_player = 1` in the current epoch
    seen_telemetry_max: i64,
    /// Cached latest player telemetry row for the current epoch
    latest_player: Option<LatestPlayer>,
    /// Highest `standings.id` already scanned for `is_player = 1` in the current epoch
    seen_standings_max: i64,
    /// Cached latest player standing tuple for the current epoch
    cached_standing: Option<Standing>,
}

/// [`Sizes::replay`]'s, for the player's rows and for the standings.
const PLAYER: usize = 0;
const STANDINGS: usize = 1;

/// Session `clock` belongs to, for a recording that's been through `sessions` up to `latest`: a
/// clock gone back starts the next one.
fn session_of((sessions, latest): (u32, Option<f64>), clock: f64) -> u32 {
    sessions + u32::from(latest.is_some_and(|latest| clock < latest - 1.0))
}

impl Sizes {
    fn reset_for_epoch(&mut self) {
        let schema = self.schema;
        let recorded = self.recorded;
        *self = Self {
            schema,
            recorded,
            ..Self::default()
        };
    }

    fn schema(&mut self, conn: &Connection) -> rusqlite::Result<SchemaFlags> {
        if let Some(flags) = self.schema {
            return Ok(flags);
        }
        let flags = SchemaFlags::read(conn)?;
        self.schema = Some(flags);
        Ok(flags)
    }

    /// Reads `epoch`'s standings written since the last call (only up to the player's session time
    /// `upto`, in the same session, when replaying). A recording cleared since (its rows deleted,
    /// their ids reused) is read again from the start.
    fn update(
        &mut self,
        conn: &Connection,
        upto: Option<f64>,
        epoch: &Epoch,
    ) -> rusqlite::Result<()> {
        if let Some(upto) = upto {
            self.replay[PLAYER] = (session_of(self.replay[PLAYER], upto), Some(upto));
        }
        if let Some((id, vehicle, time)) = self.last {
            let still = conn
                .prepare_cached("SELECT vehicle_id, session_time FROM standings WHERE id = ?1")?
                .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if still != Some((vehicle, time)) {
                let schema = self.schema;
                let replay = self.replay;
                *self = Sizes {
                    replay,
                    schema,
                    ..Sizes::default()
                };
            }
        }
        if !self.recorded {
            self.recorded = conn
                .prepare_cached(
                    "SELECT count(*) FROM pragma_table_info('standings') \
                     WHERE name IN ('vehicle_width', 'vehicle_length')",
                )?
                .query_row([], |row| row.get::<_, i64>(0))?
                == 2;
            if !self.recorded {
                return Ok(());
            }
        }
        // Live initial load: walk backwards from the tail (bounded) instead of scanning the entire
        // epoch from row 1 across hundreds of cold `BONOVFS1` chunks.
        if self.last.is_none() && upto.is_none() {
            const INIT_SCAN: i64 = 500;
            const INIT_MAX_ROWS: i64 = 4_000;
            let expected: Option<i64> = conn
                .prepare_cached(
                    "SELECT vehicle_count FROM session WHERE id >= ?1 ORDER BY id DESC LIMIT 1",
                )
                .ok()
                .and_then(|mut stmt| {
                    stmt.query_row([epoch.session_from], |r| r.get::<_, Option<i64>>(0))
                        .optional()
                        .ok()
                        .flatten()
                        .flatten()
                })
                .filter(|n| *n > 0);
            let mut hi: i64 = conn
                .prepare_cached("SELECT coalesce(max(id), 0) FROM standings")?
                .query_row([], |r| r.get(0))?;
            let first = epoch.standings_from.max(1);
            let mut seen = HashSet::new();
            let mut newer_t: Option<f64> = None;
            let mut scanned = 0i64;
            let mut stmt = conn.prepare_cached(
                "SELECT id, vehicle_id, session_time, vehicle_width, vehicle_length FROM standings \
                 WHERE id BETWEEN ?1 AND ?2 ORDER BY id DESC",
            )?;
            while hi >= first && scanned < INIT_MAX_ROWS {
                let lo = (hi - INIT_SCAN + 1).max(first);
                let mut boundary = false;
                let mut rows = stmt.query([lo, hi])?;
                while let Some(row) = rows.next()? {
                    let id: i64 = row.get(0)?;
                    let vehicle: Option<i64> = row.get(1)?;
                    let time: Option<f64> = row.get(2)?;
                    if self.last.is_none() {
                        self.last = Some((id, vehicle, time));
                    }
                    if let (Some(newer), Some(t)) = (newer_t, time)
                        && t > newer + 1.0
                    {
                        boundary = true;
                        break;
                    }
                    if time.is_some() {
                        newer_t = time;
                    }
                    if let Some(v) = vehicle
                        && seen.insert(v)
                        && let Some(size) = Size::plausible(row.get(3)?, row.get(4)?)
                    {
                        self.sizes.insert(v, size);
                    }
                }
                scanned += hi - lo + 1;
                if boundary || expected.is_some_and(|n| seen.len() as i64 >= n) {
                    break;
                }
                hi = lo - 1;
            }
            return Ok(());
        }
        let mut statement = conn.prepare_cached(
            "SELECT id, vehicle_id, session_time, vehicle_width, vehicle_length FROM standings \
             WHERE id > ?1 AND id >= ?2 ORDER BY id",
        )?;
        let mut rows =
            statement.query([self.last.map_or(0, |(id, ..)| id), epoch.standings_from])?;
        while let Some(row) = rows.next()? {
            let vehicle = row.get::<_, Option<i64>>(1)?;
            let time = row.get::<_, Option<f64>>(2)?;
            if let (Some(upto), Some(time)) = (upto, time) {
                // Replaying, a standing of a later session than the player's waits for the
                // player's to start, and one of the player's session for its clock. Standings of
                // an earlier session are behind: read at once
                let session = session_of(self.replay[STANDINGS], time);
                let player = self.replay[PLAYER].0;
                if session > player || (session == player && time > upto) {
                    break;
                }
                self.replay[STANDINGS] = (session, Some(time));
            }
            self.last = Some((row.get(0)?, vehicle, time));
            let Some(vehicle) = vehicle else {
                continue;
            };
            match Size::plausible(row.get(3)?, row.get(4)?) {
                Some(size) => self.sizes.insert(vehicle, size),
                None => self.sizes.remove(&vehicle),
            };
        }
        Ok(())
    }

    fn apply(&self, car: &mut Car) {
        car.size = self.sizes.get(&car.vehicle).copied();
    }
}

/// The player's car, with what only the player's own alerts need.
#[derive(Debug, Clone, Default)]
struct Player {
    car: Car,
    lap_invalidated: bool,
    engine_overheating: bool,
    gap_behind: Option<f64>,
    /// Unknown isn't off: some simulators only report the limiter while the pilot drives
    limiter: Option<bool>,
    parts_detached: bool,
    /// Cars alongside (left, right) as the simulator itself reports them, for simulators that
    /// don't give the other cars' positions. `None` when it doesn't: they're worked out from the
    /// positions instead.
    alongside: Option<[u8; 2]>,
}

#[derive(Debug, Clone, Default)]
struct Wheels {
    /// Wheel (0 front left .. 3 rear right) -> flat
    flat: [Option<bool>; 4],
    /// How many tyres are on a wet surface
    wet: usize,
}

fn car(row: &Row) -> rusqlite::Result<Car> {
    Ok(Car {
        id: row.get(0)?,
        vehicle: row.get::<_, Option<i64>>(1)?.unwrap_or(-1),
        time: row.get(2)?,
        in_pit_lane: row.get::<_, Option<bool>>(3)?.unwrap_or(false),
        speed: row.get(4)?,
        x: row.get(5)?,
        y: row.get(6)?,
        z: row.get(7)?,
        heading: row.get(8)?,
        size: None,
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Scoring {
    full_course_yellow: Option<String>,
    phase: Option<String>,
    /// A local yellow in the player's sector or the next (or the yellow shown to the player, for
    /// simulators that don't say which sectors are yellow), outside a full course caution
    yellow: bool,
    /// The flag shown to the player
    flag: Option<String>,
    penalties: Option<i64>,
    /// The player's laps, and the time of the last one
    laps_completed: Option<i64>,
    last_lap_time: Option<f64>,
    /// Whether the player's lap's time counts, for simulators that say (LMU)
    lap_time_counts: Option<bool>,
    /// The player's: none, finished, dnf, ...
    finish_status: Option<String>,
    /// 0-1
    rain: Option<f64>,
    /// 0-1
    wetness: Option<f64>,
    session_type: Option<String>,
    session_end_time: Option<f64>,
    /// The newest forecast for this session: (how far through it, 0-1; chance of rain, 0-1), in
    /// order
    forecast: Vec<(f64, f64)>,
}

/// The player's newest row in `epoch`, reading only rows past `sizes.seen_telemetry_max` so 30 Hz
/// polling never scans backwards through the entire epoch when the player is garaged or spectating.
fn latest_live(
    conn: &Connection,
    epoch: &Epoch,
    sizes: &mut Sizes,
    schema: SchemaFlags,
) -> rusqlite::Result<Option<LatestPlayer>> {
    let max_id: i64 = conn
        .prepare_cached("SELECT coalesce(max(id), 0) FROM telemetry")?
        .query_row([], |r| r.get(0))?;
    if max_id < sizes.seen_telemetry_max {
        sizes.seen_telemetry_max = 0;
        sizes.latest_player = None;
    }
    let scan_from = epoch.telemetry_from.max(sizes.seen_telemetry_max + 1);
    if max_id >= scan_from {
        let extra = if schema.has_alongside {
            "lap_invalidated, engine_overheating, gap_to_place_behind, cars_left, cars_right"
        } else {
            "lap_invalidated, engine_overheating, gap_to_place_behind, NULL, NULL"
        };
        let found = conn
            .prepare_cached(&format!(
                "SELECT {CAR_COLUMNS}, {extra} FROM telemetry \
                 WHERE is_player = 1 AND id >= ?1 ORDER BY id DESC LIMIT 1"
            ))?
            .query_row([scan_from], |row| {
                let c = car(row)?;
                let lap_invalidated = row.get::<_, Option<bool>>(9)?.unwrap_or(false);
                let engine_overheating = row.get::<_, Option<bool>>(10)?.unwrap_or(false);
                let gap_behind = row.get(11)?;
                let left: Option<i64> = row.get(12)?;
                let right: Option<i64> = row.get(13)?;
                let count = |cars: i64| u8::try_from(cars.clamp(0, 2)).unwrap_or(0);
                let alongside = left.zip(right).map(|(l, r)| [count(l), count(r)]);
                Ok(LatestPlayer {
                    car: c,
                    lap_invalidated,
                    engine_overheating,
                    gap_behind,
                    alongside,
                })
            })
            .optional()?;
        sizes.seen_telemetry_max = max_id;
        if let Some(found) = found {
            sizes.latest_player = Some(found);
        }
    }
    Ok(sizes.latest_player.clone())
}

fn player_from_latest(conn: &Connection, latest: LatestPlayer) -> rusqlite::Result<Player> {
    let state = conn
        .prepare_cached(
            "SELECT speed_limiter_on, parts_detached FROM car_state \
             WHERE vehicle_id = ?1 AND telemetry_id <= ?2 ORDER BY telemetry_id DESC LIMIT 1",
        )?
        .query_row([latest.car.vehicle, latest.car.id], |row| {
            Ok((
                row.get::<_, Option<bool>>(0)?,
                row.get::<_, Option<bool>>(1)?,
            ))
        })
        .optional()?;
    let (limiter, parts_detached) = state.unwrap_or_default();
    Ok(Player {
        alongside: latest.alongside,
        car: latest.car,
        lap_invalidated: latest.lap_invalidated,
        engine_overheating: latest.engine_overheating,
        gap_behind: latest.gap_behind,
        limiter,
        parts_detached: parts_detached.unwrap_or(false),
    })
}

/// The player's row with its own alerts, and the car's state in force at it.
fn player(conn: &Connection, car: Car) -> rusqlite::Result<Player> {
    let (lap_invalidated, engine_overheating, gap_behind) = conn
        .prepare_cached(
            "SELECT lap_invalidated, engine_overheating, gap_to_place_behind FROM telemetry \
             WHERE id = ?1",
        )?
        .query_row([car.id], |row| {
            Ok((
                row.get::<_, Option<bool>>(0)?.unwrap_or(false),
                row.get::<_, Option<bool>>(1)?.unwrap_or(false),
                row.get(2)?,
            ))
        })?;

    let state = conn
        .prepare_cached(
            "SELECT speed_limiter_on, parts_detached FROM car_state \
             WHERE vehicle_id = ?1 AND telemetry_id <= ?2 ORDER BY telemetry_id DESC LIMIT 1",
        )?
        .query_row([car.vehicle, car.id], |row| {
            Ok((
                row.get::<_, Option<bool>>(0)?,
                row.get::<_, Option<bool>>(1)?,
            ))
        })
        .optional()?;
    let (limiter, parts_detached) = state.unwrap_or_default();

    Ok(Player {
        alongside: alongside(conn, car.id)?,
        car,
        lap_invalidated,
        engine_overheating,
        gap_behind,
        limiter,
        parts_detached: parts_detached.unwrap_or(false),
    })
}

/// The cars alongside the simulator reports at the player's row, when it reports them (both
/// sides). Recordings made before the columns existed don't have them.
fn alongside(conn: &Connection, telemetry_id: i64) -> rusqlite::Result<Option<[u8; 2]>> {
    let columns = conn
        .prepare_cached(
            "SELECT count(*) FROM pragma_table_info('telemetry') \
             WHERE name IN ('cars_left', 'cars_right')",
        )?
        .query_row([], |row| row.get::<_, i64>(0))?;
    if columns != 2 {
        return Ok(None);
    }
    let (left, right) = conn
        .prepare_cached("SELECT cars_left, cars_right FROM telemetry WHERE id = ?1")?
        .query_row([telemetry_id], |row| {
            Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?))
        })?;
    let count = |cars: i64| u8::try_from(cars.clamp(0, 2)).unwrap_or(0);
    Ok(left
        .zip(right)
        .map(|(left, right)| [count(left), count(right)]))
}

/// The player's tyres at their row.
fn wheels(conn: &Connection, telemetry_id: i64) -> rusqlite::Result<Wheels> {
    let mut statement = conn.prepare_cached(
        "SELECT wheel, tire_flat, surface_type FROM telemetry_wheel WHERE telemetry_id = ?1",
    )?;
    let mut rows = statement.query([telemetry_id])?;
    let mut wheels = Wheels::default();
    while let Some(row) = rows.next()? {
        let wheel = row.get::<_, Option<i64>>(0)?;
        if let Some(flat) = wheel
            .and_then(|wheel| usize::try_from(wheel).ok())
            .and_then(|wheel| wheels.flat.get_mut(wheel))
        {
            *flat = Some(row.get::<_, Option<bool>>(1)?.unwrap_or(false));
        }
        // 1 is a wet surface
        if row.get::<_, Option<i64>>(2)? == Some(1) {
            wheels.wet += 1;
        }
    }
    Ok(wheels)
}

/// Every other car near the player's row in `epoch`, moved to the player's time.
fn frame(
    conn: &Connection,
    player: &Car,
    frequency: u32,
    epoch: &Epoch,
) -> rusqlite::Result<Vec<Car>> {
    let Some(time) = player.time else {
        return Ok(Vec::new());
    };

    // Keep the default frame unchanged; sparse recordings need a full opponent cycle,
    // with slack for polling and rows for the rest of the field.
    let (window, max_age) = if frequency > 5 {
        let previous = conn
            .prepare_cached(
                "SELECT session_time FROM telemetry WHERE is_player = 1 AND id < ?1 \
                 AND id >= ?2 ORDER BY id DESC LIMIT 1",
            )?
            .query_row([player.id, epoch.telemetry_from], |row| {
                row.get::<_, Option<f64>>(0)
            })
            .optional()?
            .flatten();
        let interval = previous.map_or(0.0, |previous| (time - previous).max(0.0));
        (
            FRAME_WINDOW * ((i64::from(frequency) + 4) / 5),
            MAX_FRAME_AGE.max(interval * f64::from(frequency) * 1.5),
        )
    } else {
        (FRAME_WINDOW, MAX_FRAME_AGE)
    };
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {CAR_COLUMNS} FROM telemetry WHERE id BETWEEN ?1 AND ?2"
    ))?;
    let rows = statement.query_map(
        [
            (player.id - window).max(epoch.telemetry_from),
            player.id + window,
        ],
        car,
    )?;

    // Per car, the row closest in time (then in id) to the player's
    let mut best = HashMap::<i64, ((f64, i64), Car)>::new();
    for row in rows {
        let car = row?;
        let Some(car_time) = car.time else {
            continue;
        };
        if car.vehicle == player.vehicle {
            continue;
        }
        let key = ((car_time - time).abs(), (car.id - player.id).abs());
        if key.0 >= max_age {
            continue;
        }
        if best.get(&car.vehicle).is_none_or(|(best, _)| key < *best) {
            best.insert(car.vehicle, (key, car));
        }
    }

    Ok(best
        .into_values()
        .map(|(_, car)| at_time(car, time))
        .collect())
}

/// Live scoring poll using cached schema flags and an incremental standings cursor so 30 Hz
/// polling avoids repeated `pragma_table_info` checks and unbounded backwards `standings` scans.
fn scoring_live(
    conn: &Connection,
    epoch: &Epoch,
    sizes: &mut Sizes,
    schema: SchemaFlags,
) -> rusqlite::Result<Option<Scoring>> {
    let session = conn
        .prepare_cached(
            "SELECT full_course_yellow, phase, \
             rain, track_wetness_average, session_type, session_end_time, \
             EXISTS (SELECT 1 FROM session_sector WHERE session_id = session.id \
                 AND local_yellow IS NOT NULL), \
             id, sector_count \
             FROM session WHERE id >= ?1 \
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row([epoch.session_from], |row| {
            Ok((
                Scoring {
                    full_course_yellow: row.get(0)?,
                    phase: row.get(1)?,
                    rain: row.get(2)?,
                    wetness: row.get(3)?,
                    session_type: row.get(4)?,
                    session_end_time: row.get(5)?,
                    ..Scoring::default()
                },
                row.get::<_, bool>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<i64>>(8)?,
            ))
        })
        .optional()?;
    let Some((mut scoring, sector_yellows, session_id, sector_count)) = session else {
        return Ok(None);
    };

    let under_yellow = if schema.has_under_yellow {
        "under_yellow"
    } else {
        "NULL"
    };
    let lap_time_counts = if schema.has_lap_time_counts {
        "lap_time_counts"
    } else {
        "NULL"
    };
    let finish_status = if schema.has_finish_status {
        "finish_status"
    } else {
        "NULL"
    };
    let columns = format!(
        "flag, penalties, laps_completed, last_lap_time, {under_yellow}, {lap_time_counts}, \
         {finish_status}, sector"
    );

    let max_standings: i64 = conn
        .prepare_cached("SELECT coalesce(max(id), 0) FROM standings")?
        .query_row([], |r| r.get(0))?;
    if max_standings < sizes.seen_standings_max {
        sizes.seen_standings_max = 0;
        sizes.cached_standing = None;
    }
    let scan_from = epoch.standings_from.max(sizes.seen_standings_max + 1);
    if max_standings >= scan_from {
        let found: Option<Standing> = if sizes.seen_standings_max == 0 {
            // First poll of the epoch: try the newest 5,000 rows first, then fall back to epoch start
            conn.prepare_cached(&format!(
                "SELECT {columns} FROM standings WHERE is_player = 1 \
                 AND id > ?2 AND id >= ?1 ORDER BY id DESC LIMIT 1"
            ))?
            .query_row([epoch.standings_from, max_standings.saturating_sub(5000)], standing)
            .optional()?
            .map(|s| Ok(Some(s)))
            .unwrap_or_else(|| {
                conn.prepare_cached(&format!(
                    "SELECT {columns} FROM standings WHERE is_player = 1 AND id >= ?1 \
                     ORDER BY id DESC LIMIT 1"
                ))?
                .query_row([epoch.standings_from], standing)
                .optional()
            })?
        } else {
            conn.prepare_cached(&format!(
                "SELECT {columns} FROM standings WHERE is_player = 1 AND id >= ?1 \
                 ORDER BY id DESC LIMIT 1"
            ))?
            .query_row([scan_from], standing)
            .optional()?
        };
        sizes.seen_standings_max = max_standings;
        if let Some(found) = found {
            sizes.cached_standing = Some(found);
        }
    }
    if let Some((
        flag,
        penalties,
        laps_completed,
        last_lap_time,
        under_yellow,
        lap_time_counts,
        finish_status,
        sector,
    )) = sizes.cached_standing.clone()
    {
        scoring.flag = flag;
        scoring.penalties = penalties;
        scoring.laps_completed = laps_completed;
        scoring.last_lap_time = last_lap_time;
        scoring.lap_time_counts = lap_time_counts;
        scoring.finish_status = finish_status;
        let caution = scoring
            .full_course_yellow
            .as_deref()
            .is_some_and(|fcy| fcy != "none");
        scoring.yellow = !caution
            && match sector_yellows {
                true => conn
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM session_sector WHERE session_id = ?1 \
                         AND local_yellow AND sector IN (?2, (?2 + 1) % ?3))",
                    )?
                    .query_row([Some(session_id), sector, sector_count], |row| row.get(0))?,
                false => under_yellow.unwrap_or(false),
            };
    }

    if let Some(kind) = &scoring.session_type {
        let set = if schema.has_forecast_generation {
            "generation"
        } else {
            "session_time"
        };
        let mut statement = conn.prepare_cached(&format!(
            "SELECT session_fraction, rain_chance FROM forecast WHERE session_type = ?1 \
             AND {set} = (SELECT {set} FROM forecast ORDER BY id DESC LIMIT 1) \
             ORDER BY session_fraction",
        ))?;
        let points = statement.query_map([kind], |row| {
            Ok((row.get::<_, Option<f64>>(0)?, row.get::<_, Option<f64>>(1)?))
        })?;
        for point in points {
            if let (Some(fraction), Some(chance)) = point? {
                scoring.forecast.push((fraction, chance));
            }
        }
    }
    Ok(Some(scoring))
}

/// The newest session row, the player's newest standing and the session's newest forecast (at or
/// before `upto`, when replaying), in `epoch`.
fn scoring(
    conn: &Connection,
    upto: Option<f64>,
    epoch: &Epoch,
) -> rusqlite::Result<Option<Scoring>> {
    let session = conn
        .prepare_cached(
            "SELECT full_course_yellow, phase, \
             rain, track_wetness_average, session_type, session_end_time, \
             EXISTS (SELECT 1 FROM session_sector WHERE session_id = session.id \
                 AND local_yellow IS NOT NULL), \
             id, sector_count \
             FROM session WHERE (?1 IS NULL OR session_time <= ?1) AND id >= ?2 \
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row(rusqlite::params![upto, epoch.session_from], |row| {
            Ok((
                Scoring {
                    full_course_yellow: row.get(0)?,
                    phase: row.get(1)?,
                    rain: row.get(2)?,
                    wetness: row.get(3)?,
                    session_type: row.get(4)?,
                    session_end_time: row.get(5)?,
                    ..Scoring::default()
                },
                row.get::<_, bool>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<i64>>(8)?,
            ))
        })
        .optional()?;
    let Some((mut scoring, sector_yellows, session_id, sector_count)) = session else {
        return Ok(None);
    };

    // The yellow shown to the player, for simulators that don't say which sectors are yellow
    // (older recordings have no such column)
    let under_yellow = match conn.column_exists(None, "standings", "under_yellow")? {
        true => "under_yellow",
        false => "NULL",
    };
    // Older recordings have neither
    let lap_time_counts = match conn.column_exists(None, "standings", "lap_time_counts")? {
        true => "lap_time_counts",
        false => "NULL",
    };
    let finish_status = match conn.column_exists(None, "standings", "finish_status")? {
        true => "finish_status",
        false => "NULL",
    };
    let columns = format!(
        "flag, penalties, laps_completed, last_lap_time, {under_yellow}, {lap_time_counts}, \
         {finish_status}, sector"
    );
    // Live, try the newest rows first, then look further back if the player has been in the garage
    let standing: Option<Standing> = match upto {
        None => conn
            .prepare_cached(&format!(
                "SELECT {columns} FROM standings WHERE is_player = 1 \
                 AND id > (SELECT coalesce(max(id), 0) - 5000 FROM standings) AND id >= ?1 \
                 ORDER BY id DESC LIMIT 1"
            ))?
            .query_row([epoch.standings_from], standing)
            .optional()?
            .map(|standing| Ok(Some(standing)))
            .unwrap_or_else(|| {
                conn.prepare_cached(&format!(
                    "SELECT {columns} FROM standings WHERE is_player = 1 AND id >= ?1 \
                     ORDER BY id DESC LIMIT 1"
                ))?
                .query_row([epoch.standings_from], standing)
                .optional()
            })?,
        Some(upto) => conn
            .prepare_cached(&format!(
                "SELECT {columns} FROM standings WHERE is_player = 1 AND session_time <= ?1 \
                 AND id >= ?2 ORDER BY id DESC LIMIT 1"
            ))?
            .query_row(rusqlite::params![upto, epoch.standings_from], standing)
            .optional()?,
    };
    if let Some((
        flag,
        penalties,
        laps_completed,
        last_lap_time,
        under_yellow,
        lap_time_counts,
        finish_status,
        sector,
    )) = standing
    {
        scoring.flag = flag;
        scoring.penalties = penalties;
        scoring.laps_completed = laps_completed;
        scoring.last_lap_time = last_lap_time;
        scoring.lap_time_counts = lap_time_counts;
        scoring.finish_status = finish_status;
        // Not under a full course caution, which is called on its own
        let caution = scoring
            .full_course_yellow
            .as_deref()
            .is_some_and(|fcy| fcy != "none");
        scoring.yellow = !caution
            && match sector_yellows {
                // The first sector comes after the last
                true => conn
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM session_sector WHERE session_id = ?1 \
                         AND local_yellow AND sector IN (?2, (?2 + 1) % ?3))",
                    )?
                    .query_row([Some(session_id), sector, sector_count], |row| row.get(0))?,
                false => under_yellow.unwrap_or(false),
            };
    }

    // The forecast is LMU's only, written as a whole set of rows when it changes
    if let Some(kind) = &scoring.session_type {
        // Older recordings have no set identity beyond the session clock.
        let set = if conn.column_exists(None, "forecast", "generation")? {
            "generation"
        } else {
            "session_time"
        };
        let mut statement = conn.prepare_cached(&format!(
            "SELECT session_fraction, rain_chance FROM forecast WHERE session_type = ?1 \
             AND {set} = (SELECT {set} FROM forecast \
             WHERE ?2 IS NULL OR session_time <= ?2 ORDER BY id DESC LIMIT 1) \
             ORDER BY session_fraction",
        ))?;
        let points = statement.query_map(rusqlite::params![kind, upto], |row| {
            Ok((row.get::<_, Option<f64>>(0)?, row.get::<_, Option<f64>>(1)?))
        })?;
        for point in points {
            if let (Some(fraction), Some(chance)) = point? {
                scoring.forecast.push((fraction, chance));
            }
        }
    }
    Ok(Some(scoring))
}

/// The player's flag, penalties, laps, last lap time, own yellow, whether the lap's time counts,
/// finish status and sector, from a standings row.
type Standing = (
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<f64>,
    Option<bool>,
    Option<bool>,
    Option<String>,
    Option<i64>,
);

fn standing(row: &Row) -> rusqlite::Result<Standing> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

/// The other car relative to the player in metres: (+ahead, +right). Forward is (-sin h, -cos h)
/// and right is (-cos h, sin h) in world x/z.
fn relative(player: &Car, other: &Car) -> Option<(f64, f64)> {
    let h = player.heading?;
    let dx = other.x? - player.x?;
    let dz = other.z? - player.z?;
    Some((dx * -h.sin() + dz * -h.cos(), dx * -h.cos() + dz * h.sin()))
}

/// A car moved along its heading at its speed to session time `t`: opponents are recorded less
/// often than the player's car, and at racing speed a tenth of a second is several metres.
fn at_time(mut car: Car, t: f64) -> Car {
    if let (Some(time), Some(x), Some(z), Some(heading), Some(speed)) =
        (car.time, car.x, car.z, car.heading, car.speed)
    {
        let (x, z) = extrapolate(x, z, heading, speed, t - time);
        car.x = Some(x);
        car.z = Some(z);
    }
    car
}

/// World x/z moved `dt` seconds along `heading` at `speed` (forward is (-sin h, -cos h)).
pub(crate) fn extrapolate(x: f64, z: f64, heading: f64, speed: f64, dt: f64) -> (f64, f64) {
    (
        x - heading.sin() * speed * dt,
        z - heading.cos() * speed * dt,
    )
}

/// The band `value` is in, moving from `current` one band at a time and only `margin` past an
/// edge, so a value sitting on an edge stays put.
fn band(value: Option<f64>, edges: &[f64], current: Option<usize>, margin: f64) -> Option<usize> {
    let Some(value) = value else {
        return current;
    };
    let Some(mut band) = current else {
        return Some(edges.iter().filter(|edge| value >= **edge).count());
    };
    while band < edges.len() && value >= edges[band] + margin {
        band += 1;
    }
    while band > 0 && value < edges[band - 1] - margin {
        band -= 1;
    }
    Some(band)
}

// --------------------------------------------------------------------------- logic

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Side {
    Left,
    Right,
}

impl Side {
    const BOTH: [Side; 2] = [Side::Left, Side::Right];

    fn index(self) -> usize {
        self as usize
    }
}

/// What's beside the player, however it's known: worked out from the cars' positions
/// ([`Geometry`]) or reported by the simulator ([`Player::alongside`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proximity {
    /// Can't tell (no positions, or the simulator isn't reporting): never a reason to say clear
    Unavailable,
    /// Cars alongside on each side, at most two
    Known { left: u8, right: u8 },
}

/// How far from the player another car overlaps (enter) and stops overlapping (exit), along the
/// car and to the side. The configured distances are for two cars of the reference size; when both
/// cars' sizes are known, they move by how much longer or wider the two are on average than it.
/// `min_across` (in line rather than beside) doesn't depend on the cars' size.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reach {
    enter_along: f64,
    exit_along: f64,
    enter_across: f64,
    exit_across: f64,
}

impl Reach {
    fn new(config: &SpotterConfig, player: &Car, other: &Car) -> Self {
        let configured = Self {
            enter_along: *config.enter_along(),
            exit_along: *config.exit_along(),
            enter_across: *config.enter_across(),
            exit_across: *config.exit_across(),
        };
        let (Some(mine), Some(theirs)) = (player.size, other.size) else {
            return configured;
        };
        let along = (mine.length + theirs.length) / 2.0 - REFERENCE_LENGTH;
        let across = (mine.width + theirs.width) / 2.0 - REFERENCE_WIDTH;
        Self {
            enter_along: configured.enter_along + along,
            exit_along: configured.exit_along + along,
            enter_across: configured.enter_across + across,
            exit_across: configured.exit_across + across,
        }
    }
}

/// Works out the cars beside the player from everyone's positions, following each car: it counts
/// once it's been there `debounce`, and stops counting past the (wider) exit distances.
#[derive(Debug, Default)]
struct Geometry {
    /// Cars beside the player, not yet for long enough: vehicle -> (side, since)
    pending: HashMap<i64, (Side, f64)>,
    /// Cars beside the player: vehicle -> side
    overlap: HashMap<i64, Side>,
}

impl Geometry {
    fn reset(&mut self) {
        self.pending.clear();
        self.overlap.clear();
    }

    /// Positions can't tell two cars side by side on one side from two in line there, so a side
    /// counts one car at most.
    fn update(
        &mut self,
        config: &SpotterConfig,
        player: &Car,
        others: &[Car],
        t: f64,
    ) -> Proximity {
        if player.x.is_none() || player.z.is_none() || player.heading.is_none() {
            self.reset();
            return Proximity::Unavailable;
        }
        self.track(config, player, others, t);
        let mut sides = [0; 2];
        for side in self.overlap.values() {
            sides[side.index()] = 1;
        }
        Proximity::Known {
            left: sides[Side::Left.index()],
            right: sides[Side::Right.index()],
        }
    }

    fn track(&mut self, config: &SpotterConfig, player: &Car, others: &[Car], t: f64) {
        self.pending
            .retain(|vehicle, _| others.iter().any(|other| other.vehicle == *vehicle));
        let mut seen = Vec::new();
        for other in others {
            if other.x.is_none() || other.z.is_none() || other.in_pit_lane {
                continue;
            }
            if (other.y.unwrap_or(0.0) - player.y.unwrap_or(0.0)).abs()
                > *config.max_height_difference()
            {
                continue;
            }
            let Some((along, across)) = relative(player, other) else {
                continue;
            };
            let side = if across > 0.0 {
                Side::Right
            } else {
                Side::Left
            };
            let (along, across) = (along.abs(), across.abs());
            let reach = Reach::new(config, player, other);

            if let Some(overlap) = self.overlap.get(&other.vehicle) {
                if along <= reach.exit_along
                    && (*config.min_across()..=reach.exit_across).contains(&across)
                    && side == *overlap
                {
                    seen.push(other.vehicle);
                }
                continue;
            }

            if along <= reach.enter_along
                && (*config.min_across()..=reach.enter_across).contains(&across)
            {
                match self.pending.get(&other.vehicle) {
                    Some(&(pending, since)) if pending == side => {
                        if t - since >= *config.debounce() {
                            self.overlap.insert(other.vehicle, side);
                            self.pending.remove(&other.vehicle);
                            seen.push(other.vehicle);
                        }
                    }
                    _ => {
                        self.pending.insert(other.vehicle, (side, t));
                    }
                }
            } else {
                self.pending.remove(&other.vehicle);
            }
        }
        self.overlap.retain(|vehicle, _| seen.contains(vehicle));
    }
}

struct Logic {
    geometry: Geometry,
    /// Cars alongside on each side as last called (0 while it can't be told)
    alongside: [u8; 2],
    /// When the newest update was: an earlier one is a new session
    time: Option<f64>,
    /// Since when each side has been taken, and when "still there" was last said for it
    side_since: [Option<f64>; 2],
    last_still: [Option<f64>; 2],
    prev: Option<Player>,
    prev_flat: [Option<bool>; 4],
    /// The gap behind opened up since it was last called
    gap_armed: bool,
    prev_scoring: Option<Scoring>,
    /// A caution was still shown as the race went green, which is still racing: the start call
    /// said its end
    start_caution: bool,
    /// The last bands called
    rain_band: Option<usize>,
    track_band: Option<usize>,
    last_rain_call: f64,
    last_track_call: f64,
    last_patch_call: f64,
    prev_wet: usize,
    /// Forecast points already called: (session type, how far through it)
    forecast_called: HashSet<(String, u64)>,
    /// The lap the player's on was invalidated, or has been through the pit lane: its time
    /// isn't called
    lap_invalidated: bool,
    lap_in_pit_lane: bool,
    /// The player's last lap ended (when; whether its time is called)...
    lap_ended: Option<(f64, bool)>,
    /// ...and its time came (when; the time)
    lap_timed: Option<(f64, f64)>,
    /// When the player's lap last ended
    lap_started: Option<f64>,
    /// The player's lap was already handled as invalidated while driven (even if muted/suppressed)
    lap_called: bool,
    /// Whether an invalidation call was actually announced for the player's current lap (controls
    /// "next lap invalidated" wording when a cut carries over)
    lap_said: bool,
    /// The player's lap began where its line is checked: the simulator says whether laps count
    /// (LMU), not a race, the session green and the player not finished, seen from its start
    lap_judged: bool,
    /// The player's last lap ended where the simulator says whether laps count (LMU), until
    /// its time has had `LAP_MATCH` to come
    line_check: Option<LineCheck>,
    /// The newest update was in qualifying, or in a session not known yet (no session row)
    qualifying: bool,
    /// Keeping quiet: qualifying, with the spotter off for it
    muted: bool,
}

impl Default for Logic {
    fn default() -> Self {
        Self {
            geometry: Geometry::default(),
            alongside: [0; 2],
            time: None,
            side_since: [None; 2],
            last_still: [None; 2],
            prev: None,
            prev_flat: [None; 4],
            gap_armed: true,
            prev_scoring: None,
            start_caution: false,
            rain_band: None,
            track_band: None,
            last_rain_call: f64::NEG_INFINITY,
            last_track_call: f64::NEG_INFINITY,
            last_patch_call: f64::NEG_INFINITY,
            prev_wet: 0,
            forecast_called: HashSet::new(),
            lap_invalidated: false,
            lap_in_pit_lane: false,
            lap_ended: None,
            lap_timed: None,
            lap_started: None,
            lap_called: false,
            lap_said: false,
            lap_judged: false,
            line_check: None,
            qualifying: false,
            muted: false,
        }
    }
}

/// A lap the player finished, until it's known whether it got a time.
#[derive(Debug, Clone, Copy)]
struct LineCheck {
    /// When it ended
    at: f64,
    /// It was already handled as invalidated as it was driven (even if suppressed)
    called: bool,
    /// An invalidation call was actually announced for this lap
    said: bool,
    /// Through the pit lane: no time for that
    pit: bool,
    /// Its time came
    timed: bool,
    /// Its own verdict is said (see `Logic::lap_judged`)
    judged: bool,
}

/// The calls of one update.
struct Calls {
    t: f64,
    calls: Vec<Raised>,
}

impl Calls {
    fn raise(&mut self, text: &'static str, urgent: bool) {
        self.raise_number(text, None, urgent);
    }

    fn raise_number(&mut self, text: &'static str, number: Option<i64>, urgent: bool) {
        self.calls.push(Raised {
            text,
            number,
            urgent,
            session_time: self.t,
        });
    }
}

impl Logic {
    /// Keeps quiet if switched off for the qualifying session it's in. Nothing's followed then, so
    /// it starts afresh (as in a new session) once it's on again, instead of calling what changed
    /// while it was off: nothing but the player's laps, whose times can still be said (and the
    /// standings their ends are told by, and when the newest update was), and the forecast points
    /// already called, which aren't called again. Whether it's quiet.
    fn mute(&mut self, config: &SpotterConfig) -> bool {
        self.muted = self.qualifying && !*config.qualifying();
        if self.muted {
            *self = Logic {
                time: self.time,
                prev_scoring: self.prev_scoring.take(),
                forecast_called: std::mem::take(&mut self.forecast_called),
                lap_invalidated: self.lap_invalidated,
                lap_in_pit_lane: self.lap_in_pit_lane,
                lap_ended: self.lap_ended,
                lap_timed: self.lap_timed,
                lap_started: self.lap_started,
                lap_called: self.lap_called,
                lap_said: self.lap_said,
                lap_judged: self.lap_judged,
                qualifying: true,
                muted: true,
                ..Logic::default()
            };
        }
        self.muted
    }

    /// The calls for the player's newest row, given the other cars at the same time.
    fn update(
        &mut self,
        config: &SpotterConfig,
        player: &Player,
        others: &[Car],
        wheels: &Wheels,
        scoring: Option<&Scoring>,
    ) -> Vec<Raised> {
        let p = &player.car;
        let Some(t) = p.time else {
            return Vec::new();
        };
        let mut calls = Calls {
            t,
            calls: Vec::new(),
        };

        // A new session
        if self.time.is_some_and(|prev| t < prev - 1.0) {
            *self = Logic::default();
        }
        self.time = Some(t);

        // Before the session's first row it isn't known yet, so it may be qualifying
        self.qualifying = scoring.is_none_or(|s| s.session_type.as_deref() == Some("qualifying"));
        if self.mute(config) {
            // Its lap times are still said, if asked for (`lap_times` sees to that), so the laps
            // are followed all the same
            if let Some(scoring) = scoring {
                self.follow_lap(player, t);
                self.lap_times(config, scoring, p.in_pit_lane, t, &mut calls);
                self.prev_scoring = Some(scoring.clone());
            }
            return calls.calls;
        }

        let stopped = p.speed.unwrap_or(0.0) < *config.min_speed() || p.in_pit_lane;
        // On the formation lap cars weave and run side by side on purpose
        let formation_lap = scoring.is_some_and(|s| s.phase.as_deref() == Some("formation_lap"));

        let proximity = if stopped || formation_lap {
            self.geometry.reset();
            Proximity::Unavailable
        } else if let Some([left, right]) = player.alongside {
            self.geometry.reset();
            Proximity::Known { left, right }
        } else {
            self.geometry.update(config, p, others, t)
        };
        self.traffic(config, proximity, t, &mut calls);
        self.follow_lap(player, t);
        // Back from quiet (its standings are kept for the laps): the flags start afresh
        let afresh = self.prev.is_none();
        // The simulator says whether laps count (LMU): laps' lines are checked
        let line_checked = scoring.is_some_and(|s| s.lap_time_counts.is_some());
        let prev = self.prev.take();
        if let Some(prev) = &prev {
            let race = scoring.is_some_and(|s| s.session_type.as_deref() == Some("race"));
            self.alerts(
                config,
                player,
                prev,
                wheels,
                t,
                race && !formation_lap,
                line_checked,
                &mut calls,
            );
        }
        if let Some(scoring) = scoring {
            self.lap_times(config, scoring, p.in_pit_lane, t, &mut calls);
            self.line_calls(config, player.lap_invalidated, t, &mut calls);
            if afresh {
                self.prev_scoring = None;
            }
            self.flags(config, scoring, &mut calls);
            self.weather(config, scoring, wheels.wet, t, stopped, &mut calls);
        }
        // After the line's check is opened (the lap count and the flag can come in one update):
        // just past a line the lap's verdict is waiting on, the lap just begun is said with it
        if line_checked
            && prev
                .as_ref()
                .is_some_and(|prev| player.lap_invalidated && !prev.lap_invalidated)
            && self.line_check.is_none()
            && !self.lap_called
        {
            if *config.lap_invalidated() {
                calls.raise("lap invalidated", false);
                self.lap_said = true;
            }
            self.lap_called = true;
        }

        self.prev_flat = wheels.flat;
        self.prev = Some(player.clone());
        calls.calls
    }

    /// Cars alongside: who came, who went, and who's still there. While it can't be told the
    /// sides empty silently, and calls start again from what's next seen.
    fn traffic(&mut self, config: &SpotterConfig, proximity: Proximity, t: f64, calls: &mut Calls) {
        let before = self.alongside;
        let (after, known) = match proximity {
            Proximity::Unavailable => ([0; 2], false),
            Proximity::Known { left, right } => ([left.min(2), right.min(2)], true),
        };
        self.alongside = after;

        let became = Side::BOTH
            .into_iter()
            .filter(|s| after[s.index()] > 0 && before[s.index()] == 0)
            .collect::<Vec<_>>();
        let cleared = Side::BOTH
            .into_iter()
            .filter(|s| before[s.index()] > 0 && after[s.index()] == 0)
            .collect::<Vec<_>>();
        // Three wide: a car each side, or two on one side
        let three_wide = |sides: [u8; 2]| sides[0] + sides[1] >= 2;
        // Two on one side is said the same but is only about that side, so a clear of the
        // other doesn't leave a car there in the queue
        let three_wide_call = |sides: [u8; 2]| match sides {
            [0, _] => "three wide right",
            [_, 0] => "three wide left",
            _ => "three wide",
        };

        let mut clears = Vec::new();
        for &side in &cleared {
            let held = self.side_since[side.index()].map_or(0.0, |since| t - since);
            self.side_since[side.index()] = None;
            self.last_still[side.index()] = None;
            if held >= *config.min_hold_for_clear() && known {
                clears.push(side);
            }
        }
        for side in &became {
            self.side_since[side.index()] = Some(t);
            self.last_still[side.index()] = Some(t);
        }
        let side_call = |side: Side| match side {
            Side::Left => "car left",
            Side::Right => "car right",
        };
        let call_traffic = *config.traffic();
        // What's alongside was said this update
        let mut stated = true;
        if let Some(&first) = became.first() {
            if call_traffic {
                calls.raise(
                    if three_wide(after) {
                        three_wide_call(after)
                    } else {
                        side_call(first)
                    },
                    true,
                );
            }
        } else if three_wide(after) && !three_wide(before) {
            // A second car joined one already alongside on the same side
            if call_traffic {
                calls.raise(three_wide_call(after), true);
            }
        } else if three_wide(before) && !three_wide(after) && clears.is_empty() {
            // One of two went (from one side, or too soon to call clear): the other's still there
            if call_traffic
                && let Some(side) = Side::BOTH.into_iter().find(|s| after[s.index()] > 0)
            {
                calls.raise(side_call(side), true);
            }
        } else {
            stated = false;
        }

        if call_traffic {
            match clears.as_slice() {
                // Both went: one that went too soon to call clear is clear all the same, and a
                // one-sided clear would leave a queued three wide to it
                [_, ..] if cleared.len() == 2 => calls.raise("clear all round", true),
                [Side::Left] => calls.raise("clear left", true),
                [Side::Right] => calls.raise("clear right", true),
                _ => {}
            }
        }
        // A car each side became two on one: still three wide
        if became.is_empty() && !cleared.is_empty() && three_wide(after) {
            if call_traffic {
                calls.raise(three_wide_call(after), true);
            }
            stated = true;
        }
        // A reminder due now would replace what was just said in the queue: it waits
        if stated {
            for side in Side::BOTH {
                if after[side.index()] > 0 {
                    self.last_still[side.index()] = Some(t);
                }
            }
        }

        for side in Side::BOTH {
            if after[side.index()] > 0
                && let Some(last) = self.last_still[side.index()]
                && t - last >= *config.still_there_every()
            {
                self.last_still[side.index()] = Some(t);
                if call_traffic {
                    calls.raise(
                        match side {
                            Side::Left => "still there left",
                            Side::Right => "still there right",
                        },
                        true,
                    );
                }
            }
        }
    }

    /// Rising edges of the player's own alerts.
    #[allow(clippy::too_many_arguments)]
    fn alerts(
        &mut self,
        config: &SpotterConfig,
        p: &Player,
        prev: &Player,
        wheels: &Wheels,
        t: f64,
        race_gap: bool,
        line_checked: bool,
        calls: &mut Calls,
    ) {
        let rose = |now: bool, before: bool| now && !before;

        for (wheel, flat) in wheels.flat.iter().enumerate() {
            if *config.car_damage()
                && flat.unwrap_or(false)
                && !self.prev_flat[wheel].unwrap_or(false)
            {
                calls.raise(PUNCTURES[wheel], false);
            }
        }
        if *config.car_damage() && rose(p.parts_detached, prev.parts_detached) {
            calls.raise("parts off the car", false);
        }
        if *config.car_damage() && rose(p.engine_overheating, prev.engine_overheating) {
            calls.raise("engine overheating", false);
        }
        // In the pit lane with the limiter off: on the way in, or switched off on the way through
        if *config.pit_limiter()
            && p.car.in_pit_lane
            && p.limiter == Some(false)
            && (rose(p.car.in_pit_lane, prev.car.in_pit_lane) || prev.limiter.unwrap_or(false))
        {
            calls.raise("limiter, limiter", true);
        }
        // Where laps' lines are checked, it's said after the line's check (see `update`)
        if *config.lap_invalidated()
            && !line_checked
            && rose(p.lap_invalidated, prev.lap_invalidated)
        {
            calls.raise("lap invalidated", false);
        }

        // A car closing to within a second, called again only once it's dropped back. Not on the
        // formation lap, where the field runs nose to tail. Standings gaps outside races
        // do not describe proximity on track
        let gap = p.gap_behind.unwrap_or(0.0);
        if gap != 0.0 && gap >= *config.gap_behind_off() {
            self.gap_armed = true;
        } else if gap > 0.0
            && gap <= *config.gap_behind_on()
            && self.gap_armed
            && !p.car.in_pit_lane
            && t > GAP_BEHIND_AFTER
            && race_gap
        {
            // Followed while turned off too, so turning it on doesn't call a car already there
            self.gap_armed = false;
            if *config.gap_behind() {
                calls.raise(
                    match gap < CLOSE_BEHIND {
                        true => "car close behind",
                        false => "car within a second behind",
                    },
                    false,
                );
            }
        }
    }

    /// Whether the player's lap has been invalidated (as it's driven, or already when the spotter
    /// starts mid-lap) or through the pit lane, so its time isn't called.
    fn follow_lap(&mut self, player: &Player, t: f64) {
        if player.lap_invalidated
            && self
                .lap_started
                .is_none_or(|started| t - started > LAP_INVALID_GRACE)
        {
            self.lap_invalidated = true;
        }
        self.lap_in_pit_lane |= player.car.in_pit_lane;
    }

    /// In qualifying, the time of each lap the pilot finishes, once both the lap count and the
    /// lap's time have come. Not of laps invalidated, or through the pit lane (in and out laps).
    fn lap_times(
        &mut self,
        config: &SpotterConfig,
        now: &Scoring,
        in_pit_lane: bool,
        t: f64,
        calls: &mut Calls,
    ) {
        // The first we hear of the player says nothing about a lap ending
        let Some(last) = &self.prev_scoring else {
            return;
        };
        if let (Some(before), Some(laps)) = (last.laps_completed, now.laps_completed)
            && laps > before
        {
            let timed = !self.lap_invalidated && !self.lap_in_pit_lane;
            self.lap_ended = Some((t, timed));
            // A lap LMU doesn't count gets no time: whether it did is known once it's had its
            // chance to come (it may already have, a row before the count). Judged by how it
            // began: not in races, which give points instead, nor once the session or the
            // player's over, nor a lap begun before the spotter was following (pit lane unseen)
            // Whatever its own verdict, the lap begun is still said if already lost
            self.line_check = now.lap_time_counts.is_some().then(|| LineCheck {
                at: t,
                called: self.lap_called,
                said: self.lap_said,
                pit: self.lap_in_pit_lane,
                timed: self.lap_timed.is_some_and(|(at, _)| t - at <= LAP_MATCH),
                judged: self.lap_judged,
            });
            self.lap_called = false;
            self.lap_said = false;
            self.lap_judged = now.lap_time_counts.is_some()
                && now.session_type.as_deref() != Some("race")
                && now.phase.as_deref() == Some("green")
                && now
                    .finish_status
                    .as_deref()
                    .is_none_or(|status| status == "none");
            self.lap_started = Some(t);
            self.lap_invalidated = false;
            self.lap_in_pit_lane = in_pit_lane;
        }
        // The first we hear of the player's standing is a lap done long ago
        if let Some(time) = now.last_lap_time.filter(|time| *time > 0.0)
            && last.laps_completed.is_some()
            && last.last_lap_time != Some(time)
        {
            self.lap_timed = Some((t, time));
            if let Some(check) = &mut self.line_check {
                check.timed = true;
            }
        }

        self.lap_ended = self.lap_ended.filter(|(at, _)| t - at <= LAP_MATCH);
        self.lap_timed = self.lap_timed.filter(|(at, _)| t - at <= LAP_MATCH);
        if let (Some((_, timed)), Some((_, time))) = (self.lap_ended, self.lap_timed) {
            self.lap_ended = None;
            self.lap_timed = None;
            let qualifying = now.session_type.as_deref() == Some("qualifying");
            if timed && qualifying && *config.qualifying_lap_times() {
                calls.raise_number(LAP_TIME, Some((time * 1000.0).round() as i64), false);
            }
        }
    }

    /// Once the player's last lap has had its chance to get a time, the lap lost without being
    /// called (no time, not through the pit lane), and the lap begun if it's already lost too
    /// (`invalidated`: LMU carries a late or serious cut over to the next lap).
    fn line_calls(
        &mut self,
        config: &SpotterConfig,
        invalidated: bool,
        t: f64,
        calls: &mut Calls,
    ) {
        let Some(check) = self.line_check.filter(|check| t - check.at > LAP_MATCH) else {
            return;
        };
        self.line_check = None;
        // Long after, with no rows meanwhile (in the garage): no longer worth saying
        if t - check.at > LAP_MATCH + OTHER_FOR.as_secs_f64() {
            return;
        }
        let lost = check.judged && !check.timed && !check.pit && !check.called;
        if *config.lap_invalidated() {
            match (lost, invalidated) {
                (true, true) => calls.raise("lap invalidated, next lap too", false),
                (true, false) => calls.raise("lap invalidated", false),
                // "Next" only after the lap before was actually announced: otherwise this is the
                // first said of it
                (false, true) if check.said => calls.raise("next lap invalidated", false),
                (false, true) => calls.raise("lap invalidated", false),
                (false, false) => {}
            }
            self.lap_said |= invalidated;
        }
        self.lap_called |= invalidated;
    }

    /// Rising edges of flags and penalties, and the race going green: at the start, and as it
    /// restarts after a red flag.
    fn flags(&mut self, config: &SpotterConfig, now: &Scoring, calls: &mut Calls) {
        let Some(last) = self.prev_scoring.replace(now.clone()) else {
            return;
        };
        let caution = |fcy: &Option<String>| fcy.as_deref().is_some_and(|fcy| fcy != "none");

        // A start is called once: a caution ending around it is said by the start call
        let calls_starts = *config.race_starts() && now.session_type.as_deref() == Some("race");
        if calls_starts
            && now.phase.as_deref() == Some("green")
            && matches!(
                last.phase.as_deref(),
                Some("formation_lap" | "countdown" | "stopped")
            )
        {
            calls.raise("green, green, green", true);
            self.start_caution = caution(&last.full_course_yellow);
        }
        // Until the race is held up again: a new caution or a red flag is called as it ends
        self.start_caution &= now.phase.as_deref() == Some("green");
        if caution(&now.full_course_yellow) && !caution(&last.full_course_yellow) {
            if *config.full_course_yellow() {
                calls.raise("full course yellow", true);
            }
        } else if caution(&last.full_course_yellow)
            && now.full_course_yellow.as_deref() == Some("none")
        {
            let started = std::mem::take(&mut self.start_caution);
            // Ending before the race goes green: the start's still to say it
            let said_by_the_start = calls_starts
                && (started || matches!(now.phase.as_deref(), Some("formation_lap" | "countdown")));
            // The caution ending as the session's stopped isn't a restart: it's still red
            if *config.full_course_yellow()
                && !said_by_the_start
                && now.phase.as_deref() != Some("stopped")
            {
                calls.raise("green flag, green flag", true);
            }
        }
        if *config.full_course_yellow()
            && now.phase.as_deref() == Some("stopped")
            && last.phase.as_deref() != Some("stopped")
        {
            calls.raise("red flag", true);
        }
        if *config.yellow_flags() && now.yellow && !last.yellow {
            calls.raise("yellow flag on track", false);
        }
        if *config.blue_flags()
            && now.flag.as_deref() == Some("blue")
            && last.flag.as_deref() != Some("blue")
        {
            calls.raise("blue flag", false);
        }
        if *config.penalties() && now.penalties.unwrap_or(0) > last.penalties.unwrap_or(0) {
            calls.raise("penalty", false);
        }
    }

    /// Rain and track wetness changing band, and running onto a wet patch while the track is dry.
    /// A change within `weather_repeat` of the last call is called once that's passed, if it still
    /// holds. Switched off, changes are followed at once, so none is called late when it's
    /// switched back on.
    fn weather(
        &mut self,
        config: &SpotterConfig,
        scoring: &Scoring,
        wet_wheels: usize,
        t: f64,
        stopped: bool,
        calls: &mut Calls,
    ) {
        let rain = band(
            scoring.rain,
            &*config.rain_bands(),
            self.rain_band,
            *config.band_margin(),
        );
        match (self.rain_band, rain) {
            (None, _) => self.rain_band = rain,
            (Some(was), Some(now))
                if now != was
                    && (!*config.weather()
                        || t - self.last_rain_call >= *config.weather_repeat()) =>
            {
                if *config.weather() {
                    self.last_rain_call = t;
                    calls.raise(
                        match () {
                            _ if was == 0 => "rain starting",
                            _ if now == 0 => "rain stopped",
                            _ if now > was => "rain getting heavier",
                            _ => "rain easing",
                        },
                        false,
                    );
                }
                self.rain_band = rain;
            }
            _ => {}
        }

        let track = band(
            scoring.wetness,
            &*config.wet_bands(),
            self.track_band,
            *config.band_margin(),
        );
        match (self.track_band, track) {
            (None, _) => self.track_band = track,
            (Some(was), Some(now))
                if now != was
                    && (!*config.weather()
                        || t - self.last_track_call >= *config.weather_repeat()) =>
            {
                if *config.weather() {
                    self.last_track_call = t;
                    calls.raise(
                        match () {
                            _ if was == 0 => "track getting wet",
                            _ if now == 0 => "track dry",
                            _ if now > was => "track getting wetter",
                            _ => "track drying",
                        },
                        false,
                    );
                }
                self.track_band = track;
            }
            _ => {}
        }

        // On a wet track every tyre is on a wet surface: only news while it's dry or damp
        if wet_wheels >= 2
            && self.prev_wet < 2
            && !stopped
            && self.track_band.unwrap_or(0) <= 1
            && t - self.last_patch_call >= *config.wet_patch_repeat()
        {
            if *config.weather() {
                calls.raise("wet patch", false);
                self.last_patch_call = t;
            }
        }
        self.prev_wet = wet_wheels;

        self.forecast(config, scoring, t, calls);
    }

    /// Rain on the way: the first forecast point ahead likely to bring rain, once it's a few
    /// minutes away, while it's still dry. Each point is called once.
    fn forecast(&mut self, config: &SpotterConfig, scoring: &Scoring, t: f64, calls: &mut Calls) {
        // Until the session's under way, LMU's end time is the end of the current phase (the
        // countdown, the formation lap), not of the session
        if !matches!(
            scoring.phase.as_deref(),
            Some("green" | "full_course_yellow")
        ) {
            return;
        }
        let Some(end) = scoring.session_end_time.filter(|end| *end > 0.0) else {
            return;
        };
        // Raining already
        if self.rain_band.unwrap_or(0) > 0 {
            return;
        }

        for &(fraction, chance) in &scoring.forecast {
            let at = fraction * end;
            if at <= t || chance < *config.forecast_rain_chance() {
                continue;
            }
            let minutes = (at - t) / 60.0;
            // The next wet point is still far off
            if minutes > *config.forecast_rain_lead_minutes() {
                return;
            }
            let point = (
                scoring.session_type.clone().unwrap_or_default(),
                fraction.to_bits(),
            );
            if !self.forecast_called.insert(point) {
                return;
            }
            if *config.weather() {
                match minutes.round() as i64 {
                    ..=1 => calls.raise("rain likely in about a minute", false),
                    minutes => {
                        calls.raise_number("rain likely in about {} minutes", Some(minutes), false)
                    }
                }
            }
            return;
        }
    }
}

const PUNCTURES: [&str; 4] = [
    "puncture front left",
    "puncture front right",
    "puncture rear left",
    "puncture rear right",
];

// --------------------------------------------------------------------------- words

/// A call in `lang`, or in English when there's no translation for it.
pub fn translate(text: &'static str, lang: ArrayStr<2>) -> &'static str {
    let lang = &*lang;
    match text {
        "car left" => t!("call.car_left": lang),
        "car right" => t!("call.car_right": lang),
        "three wide" | "three wide left" | "three wide right" => t!("call.three_wide": lang),
        "clear left" => t!("call.clear_left": lang),
        "clear right" => t!("call.clear_right": lang),
        "clear all round" => t!("call.clear_all_round": lang),
        "still there left" => t!("call.still_there_left": lang),
        "still there right" => t!("call.still_there_right": lang),
        "puncture front left" => t!("call.puncture_front_left": lang),
        "puncture front right" => t!("call.puncture_front_right": lang),
        "puncture rear left" => t!("call.puncture_rear_left": lang),
        "puncture rear right" => t!("call.puncture_rear_right": lang),
        "parts off the car" => t!("call.parts_off": lang),
        "engine overheating" => t!("call.engine_overheating": lang),
        "limiter, limiter" => t!("call.limiter": lang),
        "lap invalidated" => t!("call.lap_invalidated": lang),
        "lap invalidated, next lap too" => t!("call.lap_and_next_invalidated": lang),
        "next lap invalidated" => t!("call.next_lap_invalidated": lang),
        "car close behind" => t!("call.car_close_behind": lang),
        "car within a second behind" => t!("call.car_within_a_second": lang),
        "full course yellow" => t!("call.full_course_yellow": lang),
        "green flag, green flag" => t!("call.green_flag": lang),
        "green, green, green" => t!("call.race_start": lang),
        "red flag" => t!("call.red_flag": lang),
        "yellow flag on track" => t!("call.yellow_flag": lang),
        "blue flag" => t!("call.blue_flag": lang),
        "penalty" => t!("call.penalty": lang),
        "rain starting" => t!("call.rain_starting": lang),
        "rain getting heavier" => t!("call.rain_heavier": lang),
        "rain easing" => t!("call.rain_easing": lang),
        "rain stopped" => t!("call.rain_stopped": lang),
        "track getting wet" => t!("call.track_wet": lang),
        "track getting wetter" => t!("call.track_wetter": lang),
        "track drying" => t!("call.track_drying": lang),
        "track dry" => t!("call.track_dry": lang),
        "wet patch" => t!("call.wet_patch": lang),
        "rain likely in about {} minutes" => t!("call.rain_in_minutes": lang),
        "rain likely in about a minute" => t!("call.rain_in_a_minute": lang),
        LAP_TIME => t!("call.lap_time": lang),
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoring_uses_newest_forecast_set_with_frozen_session_time() {
        use bono_sim::{sql::ForecastWriter, sys::bono_forecast_point};

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE forecast (id INTEGER PRIMARY KEY{})",
            <bono_forecast_point as bono_sim::sql::Columns>::DEFINITIONS
        ))
        .unwrap();
        bono_sim::sql::recreate_tables(&conn).unwrap();
        conn.execute(
            "INSERT INTO session (session_time, session_type) VALUES (0, 'race')",
            [],
        )
        .unwrap();
        let point = |time, kind: &str, fraction, chance| {
            let mut point = bono_forecast_point::default();
            point.session_time = Some(time).into();
            point.session_type = Some(kind.to_owned()).into();
            point.session_fraction = Some(fraction).into();
            point.rain_chance = Some(chance).into();
            point
        };
        let mut writer = ForecastWriter::new(&conn).unwrap();
        for time in [0.0, 20.0] {
            writer
                .write(vec![
                    point(time, "race", 0.0, 0.0),
                    point(time, "race", 0.5, 0.9),
                    point(time, "race", 1.0, 0.8),
                ])
                .unwrap();
            writer
                .write(vec![
                    point(time, "qualifying", 0.0, 0.7),
                    point(time, "race", 0.0, 0.0),
                    point(time, "race", 1.0, 0.1),
                ])
                .unwrap();
            for upto in [None, Some(time)] {
                assert_eq!(
                    scoring(&conn, upto, &Epoch::ALL).unwrap().unwrap().forecast,
                    vec![(0.0, 0.0), (1.0, 0.1)]
                );
            }
        }
        assert_eq!(
            scoring(&conn, Some(0.0), &Epoch::ALL)
                .unwrap()
                .unwrap()
                .forecast,
            vec![(0.0, 0.0), (1.0, 0.1)]
        );
        writer
            .write(vec![point(30.0, "qualifying", 0.0, 0.6)])
            .unwrap();
        assert!(
            scoring(&conn, None, &Epoch::ALL)
                .unwrap()
                .unwrap()
                .forecast
                .is_empty()
        );
    }

    /// `words` in English, with no voice and no effects.
    fn english_key(words: &str) -> CacheKey {
        CacheKey {
            lang: arrstr!("en"),
            voice: PathBuf::new(),
            radio: 0,
            speed: 0,
            words: words.into(),
        }
    }

    #[test]
    fn failed_warmups_wait_for_backoff_for_the_same_key() {
        let now = Instant::now();
        for closed in [false, true] {
            let mut spotter = Spotter::new();
            let key = english_key("car left");
            let (send, recv) = oneshot::channel();
            spotter.warming.push((key.clone(), recv));
            if closed {
                drop(send);
            } else {
                assert!(send.send(Err(anyhow::anyhow!("No voice loaded"))).is_ok());
            }
            spotter.finish_warming(now);
            assert!(spotter.warming.is_empty());
            assert!(spotter.cache.is_empty());
            assert!(spotter.warm_failed.contains_key(&key));
            for changed in [
                CacheKey {
                    lang: arrstr!("es"),
                    ..key.clone()
                },
                CacheKey {
                    voice: PathBuf::from("voice.onnx"),
                    ..key.clone()
                },
                CacheKey {
                    radio: 1.0_f32.to_bits(),
                    ..key.clone()
                },
                CacheKey {
                    speed: 1.5_f32.to_bits(),
                    ..key.clone()
                },
            ] {
                assert!(!spotter.warm_failed.contains_key(&changed));
            }
            spotter.finish_warming(now + WARM_RETRY_AFTER - Duration::from_nanos(1));
            assert!(spotter.warm_failed.contains_key(&key));
            spotter.finish_warming(now + WARM_RETRY_AFTER);
            assert!(!spotter.warm_failed.contains_key(&key));
        }
    }

    #[test]
    fn a_new_speed_is_a_new_call_with_the_beep_still_off() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let lang = arrstr!("en");
        let before = Spotter::key(&config, lang, "car left".into());

        config.update(|raw| raw.speech_speed.set(1.5));
        assert_ne!(Spotter::key(&config, lang, "car left".into()), before);
        let effects = Spotter::effects(&config);
        assert_eq!(effects.speed, 1.5);
        assert_eq!(effects.beep_volume, 0.0);
    }

    #[test]
    fn warmups_for_old_settings_are_dropped() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(runtime.handle(), &config.get());
        let lang = arrstr!("en");
        let mut spotter = Spotter::new();
        let old = Spotter::key(&config, lang, "car left".into());
        let (_send, recv) = oneshot::channel();
        spotter.warming.push((old.clone(), recv));

        config.update(|raw| raw.speech_speed.set(1.5));
        spotter.warm(runtime.handle(), &config, &mut synth, lang);
        assert!(!spotter.warming.iter().any(|(key, _)| *key == old));
        assert!(!spotter.warm_failed.contains_key(&old));
        assert!(
            spotter
                .warming
                .iter()
                .all(|(key, _)| key.speed == 1.5_f32.to_bits())
        );
    }

    #[test]
    fn warmups_keep_pending_jobs_and_cache_successes() {
        let mut spotter = Spotter::new();
        let key = english_key("car left");
        let (send, recv) = oneshot::channel();
        spotter.warming.push((key.clone(), recv));
        spotter.finish_warming(Instant::now());
        assert_eq!(spotter.warming.len(), 1);
        assert!(
            send.send(Ok(Speech {
                samples: vec![0.5],
                sample_rate: 24000,
            }))
            .is_ok()
        );
        spotter.finish_warming(Instant::now());
        assert!(spotter.warming.is_empty());
        assert_eq!(spotter.cache[&key].samples, [0.5]);
        assert!(spotter.warm_failed.is_empty());
    }

    fn queued(calls: &[(&'static str, bool)]) -> Vec<(Raised, Instant)> {
        let mut queue = VecDeque::new();
        for &(text, urgent) in calls {
            Spotter::enqueue(
                &mut queue,
                Raised {
                    text,
                    urgent,
                    number: None,
                    session_time: 0.0,
                },
                Instant::now(),
            );
        }
        queue.into_iter().collect()
    }

    #[test]
    fn queued_urgent_categories_survive_in_either_order() {
        for calls in [
            [
                ("car right", true),
                ("limiter, limiter", true),
                ("full course yellow", true),
            ],
            [
                ("full course yellow", true),
                ("limiter, limiter", true),
                ("car right", true),
            ],
        ] {
            let queue = queued(&calls);
            assert_eq!(
                queue
                    .iter()
                    .map(|(call, _)| (call.text, call.urgent))
                    .collect::<Vec<_>>(),
                calls
            );
        }
    }

    #[test]
    fn queued_updates_replace_only_their_category() {
        let queue = queued(&[
            ("blue flag", false),
            ("car right", true),
            ("full course yellow", true),
            ("limiter, limiter", true),
            ("clear right", true),
            ("green flag, green flag", true),
            ("red flag", true),
        ]);
        // Each replacement takes the turn of the call it replaces
        assert_eq!(
            queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
            ["blue flag", "clear right", "red flag", "limiter, limiter"]
        );
        assert_eq!(queue.iter().position(|(call, _)| call.urgent), Some(1));
    }

    #[test]
    fn only_a_red_flag_or_the_race_going_green_replaces_a_red_flag() {
        for newer in ["full course yellow", "green flag, green flag"] {
            let queue = queued(&[("red flag", true), (newer, true)]);
            assert_eq!(
                queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
                ["red flag", newer]
            );
        }
        let queue = queued(&[("red flag", true), ("red flag", true)]);
        assert_eq!(queue.len(), 1);
        // The race going green again: the red flag's over
        let queue = queued(&[("red flag", true), ("green, green, green", true)]);
        assert_eq!(
            queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
            ["green, green, green"]
        );
    }

    #[test]
    fn queued_replacement_refreshes_age_and_preserves_unrelated_age() {
        let old = Instant::now();
        let new = old + Duration::from_millis(100);
        let call = |text| Raised {
            text,
            urgent: true,
            number: None,
            session_time: 0.0,
        };
        let mut queue = VecDeque::new();
        Spotter::enqueue(&mut queue, call("car left"), old);
        Spotter::enqueue(&mut queue, call("limiter, limiter"), old);
        Spotter::enqueue(&mut queue, call("still there left"), new);
        assert_eq!(
            queue
                .iter()
                .map(|(call, at)| (call.text, *at))
                .collect::<Vec<_>>(),
            [("still there left", new), ("limiter, limiter", old)]
        );
    }

    #[test]
    fn opposite_side_traffic_updates_do_not_erase_each_other() {
        for calls in [
            [("car right", true), ("clear left", true)],
            [("car left", true), ("clear right", true)],
            [("still there left", true), ("still there right", true)],
        ] {
            let queue = queued(&calls);
            assert_eq!(
                queue
                    .iter()
                    .map(|(call, _)| (call.text, call.urgent))
                    .collect::<Vec<_>>(),
                calls,
            );
        }
        let queue = queued(&[
            ("car right", true),
            ("car left", true),
            ("clear all round", true),
        ]);
        assert_eq!(
            queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
            ["clear all round"]
        );
    }

    #[test]
    fn newer_flag_state_cancels_inflight_synthesis() {
        let at = Instant::now();
        let (mut spotter, send) = pending_call("full course yellow", true, at);
        let newer = Raised {
            text: "green flag, green flag",
            urgent: true,
            number: None,
            session_time: 1.0,
        };
        spotter.drop_outdated(at, Some(&newer));
        Spotter::enqueue(&mut spotter.queue, newer, at);
        assert!(spotter.saying.is_none());
        assert!(send.is_closed());
        assert_eq!(
            spotter.queue.front().unwrap().0.text,
            "green flag, green flag"
        );
    }

    fn pending_call(
        text: &'static str,
        urgent: bool,
        at: Instant,
    ) -> (Spotter, oneshot::Sender<anyhow::Result<Speech>>) {
        let mut spotter = Spotter::new();
        let (send, recv) = oneshot::channel();
        spotter.saying = Some(Saying::Synthesizing {
            key: english_key(text),
            recv,
            call: Raised {
                text,
                urgent,
                number: None,
                session_time: 0.0,
            },
            at,
        });
        (spotter, send)
    }

    #[test]
    fn following_another_database_drops_the_call_being_said() {
        // Neither database exists, so the spotter's thread ends straight away
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first.db"), dir.path().join("second.db"));
        let config = SpotterConfig::default();
        let at = Instant::now();
        let (mut spotter, send) = pending_call("car right", true, at);
        let saying = spotter.saying.take();
        spotter.follow_database(Some(first.clone()), &config, 1);
        spotter.saying = saying;
        Spotter::enqueue(&mut spotter.queue, call("car left", true), at);

        // Still the same database: the call carries on
        spotter.follow_database(Some(first), &config, 1);
        assert!(spotter.saying.is_some());

        // Another sim's: the old session's calls are dropped, and the synthesis cancelled
        spotter.follow_database(Some(second), &config, 1);
        assert!(spotter.saying.is_none());
        assert!(spotter.queue.is_empty());
        assert!(send.is_closed());
    }

    #[test]
    fn synthesis_expires_at_the_original_queue_deadline() {
        let at = Instant::now();
        for (urgent, lifetime) in [(true, URGENT_FOR), (false, OTHER_FOR)] {
            let (mut spotter, send) = pending_call("car right", urgent, at);
            spotter.drop_outdated(at + lifetime - Duration::from_nanos(1), None);
            assert!(spotter.saying.is_some());
            // Completion at the deadline must not reach playback, even if already received.
            assert!(
                send.send(Ok(Speech {
                    samples: vec![],
                    sample_rate: 24000,
                }))
                .is_ok()
            );
            spotter.drop_outdated(at + lifetime, None);
            assert!(spotter.saying.is_none());
        }
    }

    #[test]
    fn expired_pending_synthesis_releases_the_call_without_waiting_for_completion() {
        let at = Instant::now();
        let (mut spotter, send) = pending_call("car right", true, at);
        spotter.drop_outdated(at + URGENT_FOR, None);
        assert!(spotter.saying.is_none());
        assert!(send.is_closed());
    }

    #[test]
    fn newer_traffic_cancels_pending_or_completed_synthesis() {
        let at = Instant::now();
        for completed in [false, true] {
            for (old, new) in [
                ("car right", "clear right"),
                ("still there left", "clear left"),
                ("car left", "clear all round"),
                ("clear right", "car right"),
            ] {
                let (mut spotter, send) = pending_call(old, true, at);
                if completed {
                    assert!(
                        send.send(Ok(Speech {
                            samples: vec![],
                            sample_rate: 24000,
                        }))
                        .is_ok()
                    );
                }
                let newer = Raised {
                    text: new,
                    urgent: true,
                    number: None,
                    session_time: 1.0,
                };
                spotter.drop_outdated(at, Some(&newer));
                assert!(spotter.saying.is_none(), "{old} superseded by {new}");
            }
        }
    }

    #[test]
    fn single_side_clear_preserves_remaining_queued_traffic() {
        // The first car call has already left the queue for playback.
        for (first, clear, remaining) in [
            ("car left", "clear left", "car right"),
            ("car right", "clear right", "car left"),
        ] {
            let mut queue: VecDeque<_> = queued(&[(first, true)]).into();
            queue.pop_front();
            let at = Instant::now();
            for text in ["three wide", clear] {
                Spotter::enqueue(
                    &mut queue,
                    Raised {
                        text,
                        number: None,
                        urgent: true,
                        session_time: 1.0,
                    },
                    at,
                );
            }
            assert_eq!(
                queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
                [remaining, clear],
            );
        }
    }

    #[test]
    fn clearing_two_on_one_side_leaves_no_car_on_the_other() {
        for (three_wide, clear) in [
            ("three wide right", "clear right"),
            ("three wide left", "clear left"),
        ] {
            let mut queue = VecDeque::new();
            for text in [three_wide, clear] {
                Spotter::enqueue(
                    &mut queue,
                    Raised {
                        text,
                        number: None,
                        urgent: true,
                        session_time: 1.0,
                    },
                    Instant::now(),
                );
            }
            assert_eq!(
                queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
                [clear],
            );
        }
    }

    #[test]
    fn single_side_clear_preserves_remaining_synthesizing_traffic() {
        for completed in [false, true] {
            for (clear, remaining) in [("clear left", "car right"), ("clear right", "car left")] {
                let at = Instant::now();
                let (mut spotter, send) = pending_call("three wide", true, at);
                if completed {
                    assert!(
                        send.send(Ok(Speech {
                            samples: vec![],
                            sample_rate: 24000
                        }))
                        .is_ok()
                    );
                }
                let newer = Raised {
                    text: clear,
                    number: None,
                    urgent: true,
                    session_time: 1.0,
                };
                spotter.drop_outdated(at, Some(&newer));
                Spotter::enqueue(&mut spotter.queue, newer, at);
                assert!(spotter.saying.is_none());
                assert_eq!(
                    spotter
                        .queue
                        .iter()
                        .map(|(call, queued_at)| (call.text, *queued_at))
                        .collect::<Vec<_>>(),
                    [(remaining, at), (clear, at)],
                );
            }
        }
    }

    #[test]
    fn unrelated_calls_preserve_fresh_synthesis() {
        let at = Instant::now();
        for new in ["car left", "limiter, limiter", "red flag", "rain starting"] {
            let (mut spotter, _send) = pending_call("car right", true, at);
            let newer = Raised {
                text: new,
                urgent: true,
                number: None,
                session_time: 1.0,
            };
            spotter.drop_outdated(at, Some(&newer));
            assert!(spotter.saying.is_some(), "unrelated {new}");
        }
    }

    fn call(text: &'static str, urgent: bool) -> Raised {
        Raised {
            text,
            urgent,
            number: None,
            session_time: 1.0,
        }
    }

    #[test]
    fn is_busy_is_true_while_queued_or_saying() {
        let mut spotter = Spotter::new();
        assert!(!spotter.is_busy());
        // Waiting for the engineer to finish, not yet said
        spotter.queue.push_back((call("car left", false), Instant::now()));
        assert!(spotter.is_busy());
        spotter.queue.clear();
        let (_send, recv) = oneshot::channel();
        spotter.saying = Some(Saying::Synthesizing {
            key: english_key("car left"),
            recv,
            call: call("car left", false),
            at: Instant::now(),
        });
        assert!(spotter.is_busy());
        spotter.saying = None;
        assert!(!spotter.is_busy());
    }

    #[test]
    fn a_change_of_the_same_state_cuts_off_the_call_being_said() {
        for (playing, newer) in [
            ("car right", "clear right"),
            ("car left", "clear left"),
            ("car left", "clear all round"),
            ("still there right", "clear right"),
            ("three wide", "clear left"),
            ("three wide", "car right"),
            ("three wide right", "clear right"),
            ("car right", "three wide"),
            ("clear right", "car right"),
            ("full course yellow", "green flag, green flag"),
            ("green flag, green flag", "red flag"),
        ] {
            assert!(
                call(newer, true).interrupts(&call(playing, true)),
                "{newer} over {playing}"
            );
        }
    }

    #[test]
    fn other_news_waits_for_the_call_being_said() {
        for (playing, newer) in [
            // Another side, or something else altogether
            ("car right", "clear left"),
            ("car left", "car right"),
            ("three wide left", "clear right"),
            ("car right", "limiter, limiter"),
            ("limiter, limiter", "full course yellow"),
            ("full course yellow", "car left"),
            // Saying it again would only restart it
            ("car right", "car right"),
            ("limiter, limiter", "limiter, limiter"),
            ("three wide left", "three wide"),
            ("three wide", "three wide right"),
        ] {
            assert!(
                !call(newer, true).interrupts(&call(playing, true)),
                "{newer} over {playing}"
            );
        }
        // Calls that aren't urgent take their turn
        assert!(!call("car close behind", false).interrupts(&call("car right", true)));
        assert!(
            !call("car close behind", false).interrupts(&call("car within a second behind", false))
        );
        assert!(!call("rain stopped", false).interrupts(&call("rain starting", false)));
    }

    fn texts_of(queue: &VecDeque<(Raised, Instant)>) -> Vec<&'static str> {
        queue.iter().map(|(call, _)| call.text).collect()
    }

    #[test]
    fn a_replacement_takes_the_turn_of_the_call_it_replaces() {
        let at = Instant::now();
        for (pending, newer, expected) in [
            (
                "car right",
                "clear right",
                &["clear right", "limiter, limiter"][..],
            ),
            (
                "three wide",
                "clear left",
                &["car right", "clear left", "limiter, limiter"][..],
            ),
            (
                "clear all round",
                "car right",
                &["clear left", "car right", "limiter, limiter"][..],
            ),
        ] {
            let (mut spotter, _send) = pending_call(pending, true, at);
            spotter.hear(call("limiter, limiter", true), at);
            spotter.hear(call(newer, true), at);
            assert!(spotter.saying.is_none());
            assert_eq!(texts_of(&spotter.queue), expected, "{newer} over {pending}");
        }
        // A second replacement before the first is said keeps the turn
        let (mut spotter, _send) = pending_call("green flag, green flag", true, at);
        for newer in ["limiter, limiter", "full course yellow", "red flag"] {
            spotter.hear(call(newer, true), at);
        }
        assert_eq!(texts_of(&spotter.queue), ["red flag", "limiter, limiter"]);
        // Unrelated news still waits its turn
        let (mut spotter, _send) = pending_call("car right", true, at);
        spotter.hear(call("limiter, limiter", true), at);
        spotter.hear(call("red flag", true), at);
        assert!(spotter.saying.is_some());
        assert_eq!(texts_of(&spotter.queue), ["limiter, limiter", "red flag"]);
    }

    #[test]
    fn a_car_back_on_one_side_keeps_the_other_side_clear() {
        for (newer, remaining) in [
            ("car right", "clear left"),
            ("three wide right", "clear left"),
            ("car left", "clear right"),
            ("three wide left", "clear right"),
        ] {
            let queue = queued(&[("clear all round", true), (newer, true)]);
            assert_eq!(
                queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
                [remaining, newer],
            );
        }
        let queue = queued(&[("clear all round", true), ("three wide", true)]);
        assert_eq!(
            queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
            ["three wide"],
        );
    }

    #[test]
    fn a_newer_gap_behind_replaces_the_queued_one() {
        let queue = queued(&[
            ("car within a second behind", false),
            ("penalty", false),
            ("car close behind", false),
            ("penalty", false),
        ]);
        assert_eq!(
            queue.iter().map(|(call, _)| call.text).collect::<Vec<_>>(),
            ["car close behind", "penalty", "penalty"]
        );
    }

    #[test]
    fn a_newer_gap_behind_replaces_the_one_being_synthesized() {
        let at = Instant::now();
        let (mut spotter, send) = pending_call("car within a second behind", false, at);
        spotter.hear(call("car close behind", false), at);
        assert!(spotter.saying.is_none());
        assert!(send.is_closed());
        assert_eq!(
            spotter
                .queue
                .iter()
                .map(|(call, _)| call.text)
                .collect::<Vec<_>>(),
            ["car close behind"]
        );
    }

    /// What's left to say, after a frame, of a `call` synthesized while the talk beep plays. With
    /// no speaker, a call said is gone at once.
    fn left_after_talk_beep(text: &'static str, urgent: bool, queued: bool) -> (bool, usize) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(runtime.handle(), &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.beep(true);
        let lang = arrstr!("en");
        let speech = Speech::no_beep(1.0);
        let at = Instant::now();

        let mut spotter = if queued {
            let mut spotter = Spotter::new();
            let key = Spotter::key(&config, lang, call(text, urgent).words(lang));
            spotter.cache.insert(key, Arc::new(speech));
            spotter.hear(call(text, urgent), at);
            spotter
        } else {
            let (spotter, send) = pending_call(text, urgent, at);
            assert!(send.send(Ok(speech)).is_ok());
            spotter
        };
        let rt = runtime.handle();
        spotter.say(rt, &config, &mut synth, None, &mut engineer, lang);
        let left = (spotter.saying.is_some(), spotter.queue.len());

        // It's said once the beep is over
        engineer.beep(false);
        spotter.say(rt, &config, &mut synth, None, &mut engineer, lang);
        assert!(spotter.saying.is_none() && spotter.queue.is_empty());
        left
    }

    #[test]
    fn only_urgent_calls_play_over_the_talk_beep() {
        assert_eq!(left_after_talk_beep("penalty", false, true), (false, 1));
        assert_eq!(left_after_talk_beep("penalty", false, false), (true, 0));
        assert_eq!(left_after_talk_beep("car left", true, true), (false, 0));
        assert_eq!(left_after_talk_beep("car left", true, false), (false, 0));
    }

    #[test]
    fn an_urgent_call_goes_ahead_of_one_waiting_for_the_talk_beep() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(runtime.handle(), &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.beep(true);
        let lang = arrstr!("en");
        let at = Instant::now();

        let (mut spotter, _send) = pending_call("penalty", false, at);
        let key = Spotter::key(&config, lang, call("car left", true).words(lang));
        (spotter.cache).insert(key, Arc::new(Speech::no_beep(1.0)));
        spotter.hear(call("car left", true), at);
        let rt = runtime.handle();
        spotter.say(rt, &config, &mut synth, None, &mut engineer, lang);
        // Said (with no speaker, gone at once), and the other still to say
        assert!(spotter.saying.is_none());
        assert_eq!(texts_of(&spotter.queue), ["penalty"]);
    }

    #[test]
    fn an_expired_urgent_call_doesnt_go_ahead_of_one_waiting_for_the_talk_beep() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(runtime.handle(), &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        engineer.beep(true);
        let lang = arrstr!("en");
        let at = Instant::now();

        let (mut spotter, _send) = pending_call("penalty", false, at);
        spotter.hear(call("car left", true), at - URGENT_FOR);
        let rt = runtime.handle();
        spotter.say(rt, &config, &mut synth, None, &mut engineer, lang);
        // It still waits for the beep, with its speech
        assert!(matches!(spotter.saying, Some(Saying::Synthesizing { .. })));
    }

    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn a_clear_cuts_off_the_car_call_being_said_and_is_said_instead() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(runtime.handle(), &config.get());
        let mut engineer = Engineer::new(reqwest::Client::new(), None);
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        let lang = arrstr!("en");
        // Long enough to still be playing when the clear comes
        let speech = || Speech {
            samples: vec![0.0; 24000 * 5],
            sample_rate: 24000,
        };
        let device = audio.open_playback_device(&speech().spec()).unwrap();

        let mut spotter = Spotter::new();
        spotter.cache.insert(
            Spotter::key(&config, lang, call("clear right", true).words(lang)),
            Arc::new(speech()),
        );
        spotter.saying = spotter.play(&config, Some(&device), &speech(), call("car right", true));
        let playing = |spotter: &Spotter| match &spotter.saying {
            Some(Saying::Playing { call, .. }) => Some(call.text),
            _ => None,
        };
        assert_eq!(playing(&spotter), Some("car right"));

        // News about something else waits for it
        spotter.hear(call("limiter, limiter", true), Instant::now());
        assert_eq!(playing(&spotter), Some("car right"));

        // The clear takes its turn, ahead of what was waiting
        spotter.hear(call("clear right", true), Instant::now());
        assert_eq!(playing(&spotter), None);
        assert_eq!(
            texts_of(&spotter.queue),
            ["clear right", "limiter, limiter"]
        );
        spotter.say(
            runtime.handle(),
            &config,
            &mut synth,
            Some(&device),
            &mut engineer,
            lang,
        );
        assert_eq!(playing(&spotter), Some("clear right"));
        assert_eq!(texts_of(&spotter.queue), ["limiter, limiter"]);
    }

    #[test]
    #[ignore = "run alone with SDL_AUDIO_DRIVER=dummy"]
    fn the_same_words_carry_on_about_the_newer_state() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let sdl = sdl3::init().unwrap();
        let audio = sdl.audio().unwrap();
        let speech = Speech {
            samples: vec![0.0; 24000 * 5],
            sample_rate: 24000,
        };
        let device = audio.open_playback_device(&speech.spec()).unwrap();
        let mut spotter = Spotter::new();
        spotter.saying = spotter.play(
            &config,
            Some(&device),
            &speech,
            call("three wide left", true),
        );
        let playing = |spotter: &Spotter| match &spotter.saying {
            Some(Saying::Playing { call, .. }) => Some(call.text),
            _ => None,
        };

        // Two cars on the left become one each side: still three wide, said once
        spotter.hear(call("three wide", true), Instant::now());
        assert_eq!(playing(&spotter), Some("three wide"));
        assert!(spotter.queue.is_empty());

        // So the right clearing cuts it off
        spotter.hear(call("clear right", true), Instant::now());
        assert_eq!(playing(&spotter), None);
        assert_eq!(texts_of(&spotter.queue), ["clear right"]);
    }

    /// The player at `t`, heading along -z (heading 0) at 50 m/s.
    fn player(t: f64) -> Player {
        Player {
            car: Car {
                id: 1,
                vehicle: 1,
                time: Some(t),
                speed: Some(50.0),
                x: Some(0.0),
                y: Some(0.0),
                z: Some(0.0),
                heading: Some(0.0),
                ..Car::default()
            },
            limiter: Some(false),
            ..Player::default()
        }
    }

    /// Another car `ahead` metres ahead and `right` metres to the right of the player.
    fn other(vehicle: i64, ahead: f64, right: f64) -> Car {
        Car {
            vehicle,
            time: Some(0.0),
            speed: Some(50.0),
            // Forward is -z and right is -x at heading 0
            x: Some(-right),
            y: Some(0.0),
            z: Some(-ahead),
            heading: Some(0.0),
            ..Car::default()
        }
    }

    fn texts(calls: Vec<Raised>) -> Vec<&'static str> {
        calls.into_iter().map(|call| call.text).collect()
    }

    /// Runs the logic at 30 Hz from `from` to `to` with the same cars, returning the calls.
    fn run(logic: &mut Logic, from: f64, to: f64, others: &[Car]) -> Vec<&'static str> {
        run_sized(logic, from, to, None, others)
    }

    /// [`run`], with the player's car of size `size`.
    fn run_sized(
        logic: &mut Logic,
        from: f64,
        to: f64,
        size: Option<Size>,
        others: &[Car],
    ) -> Vec<&'static str> {
        let config = SpotterConfig::default();
        let mut calls = Vec::new();
        let mut t = from;
        while t < to {
            let mut player = player(t);
            player.car.size = size;
            calls.extend(texts(logic.update(
                &config,
                &player,
                others,
                &Wheels::default(),
                Some(&Scoring::default()),
            )));
            t += 1.0 / 30.0;
        }
        calls
    }

    #[test]
    fn calls_a_car_alongside_and_clear() {
        let mut logic = Logic::default();
        // Alongside on the right, for a second
        assert_eq!(
            run(&mut logic, 0.0, 1.0, &[other(2, 1.0, 3.0)]),
            ["car right"]
        );
        // Gone
        assert_eq!(run(&mut logic, 1.0, 1.5, &[]), ["clear right"]);
    }

    #[test]
    fn waits_for_the_debounce() {
        let mut logic = Logic::default();
        // Alongside for less than the debounce: nothing
        assert!(run(&mut logic, 0.0, 0.08, &[other(2, 1.0, -3.0)]).is_empty());
        assert!(run(&mut logic, 0.08, 0.5, &[]).is_empty());
    }

    #[test]
    fn missing_car_restarts_the_debounce() {
        let mut logic = Logic::default();
        let config = SpotterConfig::default();
        let others = [other(2, 1.0, 3.0)];
        logic
            .geometry
            .track(&config, &player(0.0).car, &others, 0.0);
        logic.geometry.track(&config, &player(0.1).car, &[], 0.1);
        assert!(logic.geometry.pending.is_empty());
        logic
            .geometry
            .track(&config, &player(1.0).car, &others, 1.0);
        assert!(logic.geometry.overlap.is_empty());
        logic
            .geometry
            .track(&config, &player(1.2).car, &others, 1.2);
        assert!(logic.geometry.overlap.get(&2) == Some(&Side::Right));
    }

    #[test]
    fn sparse_frames_keep_traffic_until_it_really_clears() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE telemetry (
                id INTEGER PRIMARY KEY, vehicle_id INTEGER, session_time REAL,
                is_player INTEGER, in_pit_lane INTEGER, speed REAL,
                position_x REAL, position_y REAL, position_z REAL, heading REAL
            );",
        )
        .unwrap();
        let mut logic = Logic::default();
        let mut calls = Vec::new();
        let mut default_expired = false;
        for tick in 0..240 {
            let t = tick as f64 / 60.0;
            // Sixty opponents, recorded once a second; the player is kept at 60 Hz.
            if tick % 60 == 0 {
                for vehicle in 2..=61 {
                    let x = if vehicle == 2 { -3.0 } else { -100.0 };
                    let z = -50.0 * t + if tick < 120 { 0.0 } else { -100.0 };
                    conn.execute(
                        "INSERT INTO telemetry VALUES (NULL, ?1, ?2, 0, 0, 50, ?3, 0, ?4, 0)",
                        rusqlite::params![vehicle, t, x, z],
                    )
                    .unwrap();
                }
            }
            conn.execute(
                "INSERT INTO telemetry VALUES (NULL, 1, ?1, 1, 0, 50, 0, 0, 0, 0)",
                [t],
            )
            .unwrap();
            let mut p = player(t);
            p.car.id = conn.last_insert_rowid();
            p.car.z = Some(-50.0 * t);
            let others = frame(&conn, &p.car, 60, &Epoch::ALL).unwrap();
            assert_eq!(others.len(), 60);
            if tick == 59 {
                default_expired = frame(&conn, &p.car, 5, &Epoch::ALL).unwrap().is_empty();
            }
            calls.extend(texts(logic.update(
                &SpotterConfig::default(),
                &p,
                &others,
                &Wheels::default(),
                Some(&Scoring::default()),
            )));
        }
        assert!(default_expired);
        assert_eq!(calls, ["car right", "clear right"]);
    }

    #[test]
    fn calls_three_wide_and_clear_all_round() {
        let mut logic = Logic::default();
        assert_eq!(
            run(&mut logic, 0.0, 1.0, &[other(2, 0.0, 3.0)]),
            ["car right"]
        );
        assert_eq!(
            run(
                &mut logic,
                1.0,
                2.0,
                &[other(2, 0.0, 3.0), other(3, 0.0, -3.0)]
            ),
            ["three wide"]
        );
        assert_eq!(run(&mut logic, 2.0, 2.5, &[]), ["clear all round"]);
    }

    #[test]
    fn keeps_a_car_at_the_edge_without_chattering() {
        let mut logic = Logic::default();
        assert_eq!(
            run(&mut logic, 0.0, 1.0, &[other(2, 4.0, 3.0)]),
            ["car right"]
        );
        // Past the way in (4.8 m) but within the way out (5.8 m): still there
        assert!(run(&mut logic, 1.0, 3.0, &[other(2, 5.3, 3.0)]).is_empty());
        assert_eq!(
            run(&mut logic, 3.0, 3.5, &[other(2, 6.5, 3.0)]),
            ["clear right"]
        );
    }

    fn size(width: f64, length: f64) -> Option<Size> {
        Some(Size { width, length })
    }

    fn sized(mut car: Car, size: Option<Size>) -> Car {
        car.size = size;
        car
    }

    #[test]
    fn sizes_the_overlap_to_the_cars() {
        let short = size(1.8, 3.8);
        // 4.5 m ahead: within the reference cars' 4.8 m...
        let ahead = other(2, 4.5, 3.0);
        assert_eq!(
            run(
                &mut Logic::default(),
                0.0,
                1.0,
                std::slice::from_ref(&ahead)
            ),
            ["car right"]
        );
        // ...but past where two 3.8 m cars overlap
        assert!(
            run_sized(
                &mut Logic::default(),
                0.0,
                1.0,
                short,
                &[sized(ahead, short)]
            )
            .is_empty()
        );

        // A 4.8 m car beside a 6 m one: they overlap up to 5.4 m apart
        let ahead = other(2, 5.2, 3.0);
        assert!(
            run(
                &mut Logic::default(),
                0.0,
                1.0,
                std::slice::from_ref(&ahead)
            )
            .is_empty()
        );
        let long = sized(ahead, size(2.0, 6.0));
        let mut logic = Logic::default();
        assert_eq!(
            run_sized(
                &mut logic,
                0.0,
                1.0,
                size(2.0, 4.8),
                std::slice::from_ref(&long)
            ),
            ["car right"]
        );
        // And stop overlapping past 6.4 m (the way out moves with them)
        let mut further = long.clone();
        further.z = Some(-6.2);
        assert!(run_sized(&mut logic, 1.0, 2.0, size(2.0, 4.8), &[further]).is_empty());
        let mut gone = long;
        gone.z = Some(-6.6);
        assert_eq!(
            run_sized(&mut logic, 2.0, 2.5, size(2.0, 4.8), &[gone]),
            ["clear right"]
        );

        // Two wide cars still count 6 m to the side
        let wide = size(2.6, 4.8);
        let beside = other(2, 0.0, 6.0);
        assert!(
            run(
                &mut Logic::default(),
                0.0,
                1.0,
                std::slice::from_ref(&beside)
            )
            .is_empty()
        );
        assert_eq!(
            run_sized(
                &mut Logic::default(),
                0.0,
                1.0,
                wide,
                &[sized(beside, wide)]
            ),
            ["car right"]
        );
    }

    #[test]
    fn keeps_the_configured_overlap_without_both_sizes() {
        let short = size(1.8, 3.8);
        let ahead = other(2, 4.5, 3.0);
        // Only the player's size, or only the other car's: as if neither were known
        assert_eq!(
            run_sized(
                &mut Logic::default(),
                0.0,
                1.0,
                short,
                std::slice::from_ref(&ahead)
            ),
            ["car right"]
        );
        assert_eq!(
            run(&mut Logic::default(), 0.0, 1.0, &[sized(ahead, short)]),
            ["car right"]
        );

        // Whatever's configured, even distances that never let a car in
        let config: SpotterConfig = serde_json::from_str(
            r#"{"enter_along": -1.0, "exit_along": 0.5, "enter_across": 1.5, "exit_across": 9.0}"#,
        )
        .unwrap();
        let configured = Reach {
            enter_along: -1.0,
            exit_along: 0.5,
            enter_across: 1.5,
            exit_across: 9.0,
        };
        let mut mine = player(0.0).car;
        let theirs = other(2, 0.0, 0.0);
        assert_eq!(Reach::new(&config, &mine, &theirs), configured);
        mine.size = short;
        assert_eq!(Reach::new(&config, &mine, &theirs), configured);
        assert_eq!(Reach::new(&config, &theirs, &mine), configured);
    }

    #[test]
    fn distrusts_implausible_sizes() {
        assert_eq!(Size::plausible(Some(1.78), Some(4.13)), size(1.78, 4.13));
        for (width, length) in [
            (None, Some(4.5)),
            (Some(1.9), None),
            (Some(0.0), Some(4.5)),
            (Some(1.9), Some(-4.5)),
            // Centimetres, or another unit
            (Some(190.0), Some(450.0)),
            (Some(0.019), Some(0.045)),
            (Some(f64::NAN), Some(4.5)),
            (Some(1.9), Some(f64::INFINITY)),
        ] {
            assert_eq!(
                Size::plausible(width, length),
                None,
                "{width:?} by {length:?}"
            );
        }
    }

    #[test]
    fn sizes_follow_the_slots_occupant() {
        let conn = Connection::open_in_memory().unwrap();
        // A recording from before the columns existed
        conn.execute_batch(
            "CREATE TABLE standings (id INTEGER PRIMARY KEY, vehicle_id INTEGER, \
             session_time REAL);
             INSERT INTO standings VALUES (1, 2, 1.0);",
        )
        .unwrap();
        let mut sizes = Sizes::default();
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert!(sizes.sizes.is_empty());

        let size_of = |sizes: &Sizes, vehicle| {
            let mut car = Car {
                vehicle,
                ..Car::default()
            };
            sizes.apply(&mut car);
            car.size
        };
        conn.execute_batch(
            "ALTER TABLE standings ADD COLUMN vehicle_width REAL;
             ALTER TABLE standings ADD COLUMN vehicle_length REAL;
             INSERT INTO standings VALUES (2, 2, 2.0, 1.8, 4.5), (3, 3, 2.0, 2.0, 5.0);",
        )
        .unwrap();
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert_eq!(size_of(&sizes, 2), size(1.8, 4.5));
        assert_eq!(size_of(&sizes, 3), size(2.0, 5.0));
        assert_eq!(size_of(&sizes, 4), None);

        // Slot 2 taken by a car without a size, then by another car; slot 3 by an implausible one
        conn.execute("INSERT INTO standings VALUES (4, 2, 3.0, NULL, NULL)", [])
            .unwrap();
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert_eq!(size_of(&sizes, 2), None);
        conn.execute_batch(
            "INSERT INTO standings VALUES (5, 2, 4.0, 1.9, 4.7), (6, 3, 4.0, 190, 470);",
        )
        .unwrap();
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert_eq!(size_of(&sizes, 2), size(1.9, 4.7));
        assert_eq!(size_of(&sizes, 3), None);

        // Replaying, standings after the player's time aren't read yet
        let mut replaying = Sizes::default();
        replaying.update(&conn, Some(3.5), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 2), None);
        assert_eq!(size_of(&replaying, 3), size(2.0, 5.0));
        replaying.update(&conn, Some(4.0), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 2), size(1.9, 4.7));
        assert_eq!(size_of(&replaying, 3), None);

        // The next session, its clock started again: not read before the player's is there too
        conn.execute_batch(
            "INSERT INTO standings VALUES (7, 2, 0.5, 2.0, 5.5), (8, 2, 2.5, 1.8, 4.2);",
        )
        .unwrap();
        replaying.update(&conn, Some(5.0), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 2), size(1.9, 4.7));
        replaying.update(&conn, Some(1.0), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 2), size(2.0, 5.5));
        replaying.update(&conn, Some(3.0), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 2), size(1.8, 4.2));
        // A third session, which the player's rows join at a later clock than its last standing
        conn.execute("INSERT INTO standings VALUES (9, 5, 0.3, 2.0, 4.6)", [])
            .unwrap();
        replaying.update(&conn, Some(100.0), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 5), None);
        replaying.update(&conn, Some(20.0), &Epoch::ALL).unwrap();
        assert_eq!(size_of(&replaying, 5), size(2.0, 4.6));

        // The recording cleared, its ids used again: read from the start (slot 3 has no standing
        // yet, so no size)
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert_eq!(size_of(&sizes, 2), size(1.8, 4.2));
        conn.execute_batch(
            "DELETE FROM standings;
             INSERT INTO standings VALUES (1, 2, 9.0, 2.0, 4.9), (2, 4, 9.0, 1.9, 4.6);",
        )
        .unwrap();
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert_eq!(size_of(&sizes, 2), size(2.0, 4.9));
        assert_eq!(size_of(&sizes, 3), None);
        assert_eq!(size_of(&sizes, 4), size(1.9, 4.6));
        // Cleared and written past where it had read
        conn.execute_batch(
            "DELETE FROM standings;
             INSERT INTO standings VALUES (1, 2, 12.0, 1.8, 4.3), (2, 3, 12.0, 1.8, 4.3),
                 (3, 4, 12.0, 2.1, 5.1);",
        )
        .unwrap();
        sizes.update(&conn, None, &Epoch::ALL).unwrap();
        assert_eq!(size_of(&sizes, 2), size(1.8, 4.3));
        assert_eq!(size_of(&sizes, 4), size(2.1, 5.1));
    }

    /// What a poll calls over a recording with a 6 m car 5.2 m ahead and 3 m right of the
    /// player's 4.8 m one (only beside it once their sizes are known), recorded with `sizes`.
    fn poll_beside_a_long_car(sizes: bool) -> Vec<&'static str> {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        let (mine, theirs) = if sizes {
            ((Some(2.0), Some(4.8)), (Some(2.0), Some(6.0)))
        } else {
            ((None, None), (None, None))
        };
        conn.execute(
            "INSERT INTO session (session_time, session_type) VALUES (0, 'race')",
            [],
        )
        .unwrap();
        for (vehicle, (width, length), is_player) in [(1, mine, true), (2, theirs, false)] {
            conn.execute(
                "INSERT INTO standings (vehicle_id, session_time, is_player, vehicle_width, \
                 vehicle_length) VALUES (?1, 0, ?2, ?3, ?4)",
                rusqlite::params![vehicle, is_player, width, length],
            )
            .unwrap();
        }

        let (mut logic, mut sizes, mut last_id, mut epoch) =
            (Logic::default(), Sizes::default(), None, None);
        let mut calls = Vec::new();
        for tick in 0..30 {
            let t = f64::from(tick) / 30.0;
            for (vehicle, is_player, x, ahead) in [(2, false, -3.0, 5.2), (1, true, 0.0, 0.0)] {
                conn.execute(
                    "INSERT INTO telemetry (vehicle_id, session_time, is_player, in_pit_lane, \
                     speed, position_x, position_y, position_z, heading) \
                     VALUES (?1, ?2, ?3, 0, 50, ?4, 0, ?5, 0)",
                    rusqlite::params![vehicle, t, is_player, x, -50.0 * t - ahead],
                )
                .unwrap();
            }
            let raised = poll(
                &conn,
                &mut logic,
                &mut sizes,
                &SpotterConfig::default(),
                5,
                &mut last_id,
                &mut epoch,
            )
            .unwrap();
            calls.extend(texts(raised));
        }
        calls
    }

    #[test]
    fn polls_with_the_recorded_sizes() {
        assert_eq!(poll_beside_a_long_car(true), ["car right"]);
        assert!(poll_beside_a_long_car(false).is_empty());
    }

    #[test]
    fn ignores_cars_in_line_and_says_still_there() {
        let mut logic = Logic::default();
        // Right behind, in line: not alongside
        assert!(run(&mut logic, 0.0, 1.0, &[other(2, -3.0, 0.2)]).is_empty());

        let mut logic = Logic::default();
        let calls = run(&mut logic, 0.0, 7.0, &[other(2, 0.0, -3.0)]);
        assert_eq!(calls, ["car left", "still there left"]);
    }

    #[test]
    fn stays_quiet_when_slow_or_on_the_formation_lap() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        for i in 0..30 {
            let mut p = player(i as f64 / 30.0);
            p.car.speed = Some(2.0);
            let calls = logic.update(
                &config,
                &p,
                &[other(2, 0.0, 3.0)],
                &Wheels::default(),
                Some(&Scoring::default()),
            );
            assert!(calls.is_empty());
        }

        let formation = Scoring {
            phase: Some("formation_lap".into()),
            ..Scoring::default()
        };
        let mut logic = Logic::default();
        for i in 0..30 {
            let p = player(i as f64 / 30.0);
            let calls = logic.update(
                &config,
                &p,
                &[other(2, 0.0, 3.0)],
                &Wheels::default(),
                Some(&formation),
            );
            assert!(calls.is_empty());
        }
    }

    #[test]
    fn stays_quiet_in_qualifying_only_when_switched_off_for_it() {
        let qualifying = Scoring {
            session_type: Some("qualifying".into()),
            ..Scoring::default()
        };
        let race = Scoring {
            session_type: Some("race".into()),
            ..Scoring::default()
        };
        let off = SpotterConfig::default();
        let mut on = SpotterConfig::default();
        on.qualifying.set(true);
        let run = |config: &SpotterConfig, scoring: &Scoring| {
            let mut logic = Logic::default();
            let mut calls = Vec::new();
            for i in 0..30 {
                calls.extend(texts(logic.update(
                    config,
                    &player(i as f64 / 30.0),
                    &[other(2, 0.0, 3.0)],
                    &Wheels::default(),
                    Some(scoring),
                )));
            }
            calls
        };

        // Off unless asked for
        assert!(!*off.qualifying());
        assert_eq!(run(&on, &qualifying), ["car right"]);
        assert!(run(&off, &qualifying).is_empty());
        assert_eq!(run(&off, &race), ["car right"]);
        // Saying lap times, it's quiet all the same
        let mut lap_times = off.clone();
        lap_times.qualifying_lap_times.set(true);
        assert!(run(&lap_times, &qualifying).is_empty());
    }

    #[test]
    fn starts_afresh_when_qualifying_is_switched_back_on() {
        let mut scoring = Scoring {
            session_type: Some("qualifying".into()),
            flag: Some("green".into()),
            ..Scoring::default()
        };
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        let mut logic = Logic::default();
        let step = |logic: &mut Logic, config: &SpotterConfig, t: f64, scoring: &Scoring| {
            texts(logic.update(config, &player(t), &[], &Wheels::default(), Some(scoring)))
        };

        assert!(step(&mut logic, &config, 0.0, &scoring).is_empty());
        config.qualifying.set(false);
        // The blue flag came while it was off: it isn't called once it's back on
        scoring.flag = Some("blue".into());
        assert!(step(&mut logic, &config, 0.1, &scoring).is_empty());
        assert!(logic.muted);
        config.qualifying.set(true);
        assert!(step(&mut logic, &config, 0.2, &scoring).is_empty());
        assert!(!logic.muted);
        scoring.flag = Some("green".into());
        assert!(step(&mut logic, &config, 0.3, &scoring).is_empty());
        scoring.flag = Some("blue".into());
        assert_eq!(step(&mut logic, &config, 0.4, &scoring), ["blue flag"]);

        // Nor when it's back on with no rows coming (the game paused, or in the garage)
        config.qualifying.set(false);
        scoring.flag = Some("green".into());
        assert!(step(&mut logic, &config, 0.5, &scoring).is_empty());
        config.qualifying.set(true);
        assert!(!logic.mute(&config));
        scoring.flag = Some("blue".into());
        assert!(step(&mut logic, &config, 0.6, &scoring).is_empty());
    }

    #[test]
    fn goes_quiet_when_switched_off_without_a_new_row() {
        let qualifying = Scoring {
            session_type: Some("qualifying".into()),
            ..Scoring::default()
        };
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        let mut logic = Logic::default();
        logic.update(
            &config,
            &player(0.0),
            &[],
            &Wheels::default(),
            Some(&qualifying),
        );
        assert!(!logic.mute(&config));

        config.qualifying.set(false);
        assert!(logic.mute(&config));
        assert!(logic.prev.is_none());
        config.qualifying.set(true);
        assert!(!logic.mute(&config));

        // Not in qualifying, it isn't quiet whatever the setting
        let mut logic = Logic::default();
        let race = Scoring {
            session_type: Some("race".into()),
            ..Scoring::default()
        };
        logic.update(&config, &player(0.0), &[], &Wheels::default(), Some(&race));
        config.qualifying.set(false);
        assert!(!logic.mute(&config));
        assert!(logic.prev.is_some());
    }

    #[test]
    fn stays_quiet_until_the_session_is_known_if_off_for_qualifying() {
        let race = Scoring {
            session_type: Some("race".into()),
            ..Scoring::default()
        };
        // A car alongside on the right for two seconds, the session known from `known_from`
        let run = |config: &SpotterConfig, known_from: f64| {
            let mut logic = Logic::default();
            let mut calls = Vec::new();
            for i in 0..60 {
                let t = i as f64 / 30.0;
                calls.extend(texts(logic.update(
                    config,
                    &player(t),
                    &[other(2, 0.0, 3.0)],
                    &Wheels::default(),
                    (t >= known_from).then_some(&race),
                )));
            }
            (calls, logic.muted)
        };

        // Off for qualifying, nothing's said before the first session row: it may be qualifying
        let off = SpotterConfig::default();
        assert_eq!(run(&off, f64::INFINITY), (vec![], true));
        // Once it's known to be a race, it calls as usual
        assert_eq!(run(&off, 1.0), (vec!["car right"], false));

        // On for qualifying, it doesn't wait for the session
        let mut on = SpotterConfig::default();
        on.qualifying.set(true);
        assert_eq!(run(&on, f64::INFINITY), (vec!["car right"], false));
    }

    #[test]
    fn follows_a_row_that_failed_to_read_once_it_can() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::recreate_tables(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO session (session_time, session_type) VALUES (0, 'qualifying');
             INSERT INTO telemetry (vehicle_id, is_player, session_time, speed)
             VALUES (1, 1, 10, 50);
             ALTER TABLE session RENAME TO broken;",
        )
        .unwrap();
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        let mut logic = Logic::default();
        let (mut last_id, mut epoch) = (None, None);
        let mut sizes = Sizes::default();

        assert!(
            poll(
                &conn,
                &mut logic,
                &mut sizes,
                &config,
                5,
                &mut last_id,
                &mut epoch
            )
            .is_err()
        );
        assert_eq!(last_id, None);

        // The same row (the game paused) is read once it can be, so switching qualifying off
        // still quiets it
        conn.execute_batch("ALTER TABLE broken RENAME TO session;")
            .unwrap();
        assert!(
            poll(
                &conn,
                &mut logic,
                &mut sizes,
                &config,
                5,
                &mut last_id,
                &mut epoch
            )
            .unwrap()
            .is_empty()
        );
        assert!(last_id.is_some());
        config.qualifying.set(false);
        assert!(
            poll(
                &conn,
                &mut logic,
                &mut sizes,
                &config,
                5,
                &mut last_id,
                &mut epoch
            )
            .unwrap()
            .is_empty()
        );
        assert!(logic.muted);
    }

    #[test]
    fn says_it_went_quiet_once_before_its_calls() {
        let call = |text| Raised {
            text,
            urgent: true,
            number: None,
            session_time: 0.0,
        };
        let texts = |heard: Vec<Heard>| {
            heard
                .into_iter()
                .map(|heard| match heard {
                    Heard::Call(call) => call.text,
                    Heard::Muted { lap_times } => {
                        if lap_times {
                            "muted, lap times"
                        } else {
                            "muted"
                        }
                    }
                    Heard::Epoch => "epoch",
                })
                .collect::<Vec<_>>()
        };
        let mut muted = false;
        assert_eq!(
            texts(outgoing(vec![call("car right")], false, false, &mut muted)),
            ["car right"]
        );
        assert_eq!(
            texts(outgoing(Vec::new(), true, false, &mut muted)),
            ["muted"]
        );
        assert!(texts(outgoing(Vec::new(), true, false, &mut muted)).is_empty());
        // Back on, its calls go through: it says so again only once it next goes quiet
        assert_eq!(
            texts(outgoing(vec![call("car left")], false, false, &mut muted)),
            ["car left"]
        );
        assert_eq!(
            texts(outgoing(Vec::new(), true, false, &mut muted)),
            ["muted"]
        );
        // A lap time on the update it goes quiet isn't dropped with what came before
        let mut muted = false;
        assert_eq!(
            texts(outgoing(vec![call(LAP_TIME)], true, true, &mut muted)),
            ["muted, lap times", LAP_TIME]
        );
        assert_eq!(
            texts(outgoing(vec![call(LAP_TIME)], true, true, &mut muted)),
            [LAP_TIME]
        );
    }

    #[test]
    fn going_quiet_drops_the_calls_waiting_and_being_said() {
        let at = Instant::now();
        let call = |text| Raised {
            text,
            urgent: false,
            number: None,
            session_time: 0.0,
        };
        let (mut spotter, send) = pending_call("car right", true, at);
        spotter.heard(Heard::Call(call("blue flag")), at);
        assert_eq!(spotter.queue.len(), 1);

        spotter.heard(Heard::Muted { lap_times: true }, at);
        assert!(spotter.queue.is_empty());
        assert!(spotter.saying.is_none());
        assert!(send.is_closed());

        // What comes after it's back on is said
        spotter.heard(Heard::Call(call("rain starting")), at);
        assert_eq!(spotter.queue.len(), 1);
    }

    #[test]
    fn going_quiet_keeps_the_lap_times_waiting_and_being_said() {
        let at = Instant::now();
        let call = |text| Raised {
            text,
            urgent: false,
            number: Some(100_000),
            session_time: 0.0,
        };
        let (mut spotter, send) = pending_call(LAP_TIME, false, at);
        spotter.heard(Heard::Call(call("blue flag")), at);
        spotter.heard(Heard::Call(call(LAP_TIME)), at);
        assert_eq!(spotter.queue.len(), 2);

        spotter.heard(Heard::Muted { lap_times: true }, at);
        assert_eq!(
            spotter
                .queue
                .iter()
                .map(|(call, _)| call.text)
                .collect::<Vec<_>>(),
            [LAP_TIME]
        );
        assert!(spotter.saying.is_some());
        assert!(!send.is_closed());

        // Unless they're no longer said
        spotter.heard(Heard::Muted { lap_times: false }, at);
        assert!(spotter.queue.is_empty());
        assert!(spotter.saying.is_none());
        assert!(send.is_closed());
    }

    #[test]
    fn another_epoch_drops_the_calls_waiting_and_being_said() {
        let at = Instant::now();
        let (mut spotter, send) = pending_call("car right", true, at);
        spotter.heard(
            Heard::Call(Raised {
                text: "blue flag",
                urgent: false,
                number: None,
                session_time: 0.0,
            }),
            at,
        );
        assert_eq!(spotter.queue.len(), 1);

        // They're about the last session's cars
        spotter.heard(Heard::Epoch, at);
        assert!(spotter.queue.is_empty());
        assert!(spotter.saying.is_none());
        assert!(send.is_closed());
    }

    /// Runs the logic at 30 Hz from `from` to `to` with the simulator reporting the cars
    /// `alongside` and nobody's position, returning the calls.
    fn run_reported(
        logic: &mut Logic,
        from: f64,
        to: f64,
        alongside: Option<[u8; 2]>,
    ) -> Vec<&'static str> {
        let config = SpotterConfig::default();
        let mut calls = Vec::new();
        let mut t = from;
        while t < to {
            let mut p = player(t);
            (p.car.x, p.car.z, p.car.heading) = (None, None, None);
            p.alongside = alongside;
            calls.extend(texts(logic.update(
                &config,
                &p,
                &[],
                &Wheels::default(),
                Some(&Scoring::default()),
            )));
            t += 1.0 / 30.0;
        }
        calls
    }

    #[test]
    fn calls_reported_cars_alongside_without_waiting() {
        let mut logic = Logic::default();
        assert_eq!(
            run_reported(&mut logic, 0.0, 1.0 / 60.0, Some([0, 1])),
            ["car right"]
        );
        assert!(run_reported(&mut logic, 1.0 / 60.0, 1.0, Some([0, 1])).is_empty());
        assert_eq!(
            run_reported(&mut logic, 1.0, 1.5, Some([0, 0])),
            ["clear right"]
        );
    }

    #[test]
    fn calls_three_wide_with_two_reported_on_one_side() {
        let mut logic = Logic::default();
        assert_eq!(
            run_reported(&mut logic, 0.0, 1.0, Some([1, 0])),
            ["car left"]
        );
        assert_eq!(
            run_reported(&mut logic, 1.0, 2.0, Some([2, 0])),
            ["three wide left"]
        );
        // One of the two went: the other's still there
        assert_eq!(
            run_reported(&mut logic, 2.0, 3.0, Some([1, 0])),
            ["car left"]
        );
        assert_eq!(
            run_reported(&mut logic, 3.0, 4.0, Some([2, 0])),
            ["three wide left"]
        );
        assert_eq!(
            run_reported(&mut logic, 4.0, 4.5, Some([0, 0])),
            ["clear left"]
        );
    }

    #[test]
    fn calls_three_wide_with_a_car_reported_each_side() {
        let mut logic = Logic::default();
        assert_eq!(
            run_reported(&mut logic, 0.0, 1.0, Some([1, 0])),
            ["car left"]
        );
        assert_eq!(
            run_reported(&mut logic, 1.0, 2.0, Some([1, 1])),
            ["three wide"]
        );
        assert_eq!(
            run_reported(&mut logic, 2.0, 3.0, Some([0, 1])),
            ["clear left"]
        );
        assert_eq!(
            run_reported(&mut logic, 3.0, 3.5, Some([0, 0])),
            ["clear right"]
        );
    }

    #[test]
    fn a_car_each_side_becoming_two_on_one_is_still_three_wide() {
        let mut logic = Logic::default();
        run_reported(&mut logic, 0.0, 1.0, Some([1, 1]));
        assert_eq!(
            run_reported(&mut logic, 1.0, 2.0, Some([0, 2])),
            ["clear left", "three wide right"]
        );

        // Even when the side went too soon to call clear
        let mut logic = Logic::default();
        run_reported(&mut logic, 0.0, 0.5, Some([1, 0]));
        run_reported(&mut logic, 0.5, 0.6, Some([1, 1]));
        assert_eq!(
            run_reported(&mut logic, 0.6, 0.8, Some([2, 0])),
            ["three wide left"]
        );

        // Back to one car too soon to call clear: that car is said again
        let mut logic = Logic::default();
        run_reported(&mut logic, 0.0, 0.1, Some([1, 0]));
        run_reported(&mut logic, 0.1, 0.3, Some([1, 1]));
        assert_eq!(
            run_reported(&mut logic, 0.3, 0.5, Some([1, 0])),
            ["car left"]
        );

        // Both go, one too soon to call clear: both are clear all the same
        let mut logic = Logic::default();
        run_reported(&mut logic, 0.0, 1.0, Some([1, 0]));
        run_reported(&mut logic, 1.0, 1.1, Some([1, 1]));
        assert_eq!(
            run_reported(&mut logic, 1.1, 1.5, Some([0, 0])),
            ["clear all round"]
        );

        // Both at once from one car: three wide is said once
        let mut logic = Logic::default();
        run_reported(&mut logic, 0.0, 1.0, Some([1, 0]));
        assert_eq!(
            run_reported(&mut logic, 1.0, 2.0, Some([0, 2])),
            ["three wide right", "clear left"]
        );
    }

    #[test]
    fn three_wide_is_not_replaced_by_a_reminder_due_at_once() {
        let mut logic = Logic::default();
        let from_start = run_reported(&mut logic, 0.0, 6.0 - 1.0 / 60.0, Some([1, 0]));
        assert_eq!(from_start, ["car left"]);
        // The reminder for the left falls due as a second car joins it
        assert_eq!(
            run_reported(&mut logic, 6.0, 6.5, Some([2, 0])),
            ["three wide left"]
        );
    }

    #[test]
    fn unknown_alongside_is_never_clear() {
        let mut logic = Logic::default();
        assert_eq!(
            run_reported(&mut logic, 0.0, 1.0, Some([1, 0])),
            ["car left"]
        );
        // The simulator stops reporting: nothing said, and no reminders
        assert!(run_reported(&mut logic, 1.0, 8.0, None).is_empty());
        // Reporting again: called afresh, and a clear side is no news
        assert_eq!(
            run_reported(&mut logic, 8.0, 9.0, Some([1, 0])),
            ["car left"]
        );
        assert!(run_reported(&mut logic, 9.0, 9.5, None).is_empty());
        assert!(run_reported(&mut logic, 9.5, 10.0, Some([0, 0])).is_empty());
    }

    #[test]
    fn reads_reported_cars_alongside_when_recorded() {
        let conn = Connection::open_in_memory().unwrap();
        // A recording from before the columns existed
        conn.execute_batch(
            "CREATE TABLE telemetry (id INTEGER PRIMARY KEY, vehicle_id INTEGER);
             INSERT INTO telemetry VALUES (1, 1);",
        )
        .unwrap();
        assert_eq!(alongside(&conn, 1).unwrap(), None);

        conn.execute_batch(
            "ALTER TABLE telemetry ADD COLUMN cars_left INTEGER;
             ALTER TABLE telemetry ADD COLUMN cars_right INTEGER;
             INSERT INTO telemetry VALUES (2, 1, 2, 0), (3, 1, 1, NULL), (4, 1, 5, -1);",
        )
        .unwrap();
        assert_eq!(alongside(&conn, 1).unwrap(), None);
        assert_eq!(alongside(&conn, 2).unwrap(), Some([2, 0]));
        assert_eq!(alongside(&conn, 3).unwrap(), None);
        assert_eq!(alongside(&conn, 4).unwrap(), Some([2, 0]));
    }

    #[test]
    fn calls_flags_as_they_change() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut scoring = Scoring {
            full_course_yellow: Some("none".into()),
            phase: Some("green".into()),
            flag: Some("green".into()),
            penalties: Some(0),
            ..Scoring::default()
        };
        let mut step = |t: f64, scoring: &Scoring| {
            logic
                .update(&config, &player(t), &[], &Wheels::default(), Some(scoring))
                .into_iter()
                .map(|call| (call.text, call.urgent))
                .collect::<Vec<_>>()
        };

        assert!(step(0.0, &scoring).is_empty());
        scoring.full_course_yellow = Some("pending".into());
        assert_eq!(step(0.1, &scoring), [("full course yellow", true)]);
        assert!(step(0.2, &scoring).is_empty());
        scoring.full_course_yellow = Some("none".into());
        assert_eq!(step(0.3, &scoring), [("green flag, green flag", true)]);
        scoring.yellow = true;
        scoring.flag = Some("blue".into());
        scoring.penalties = Some(1);
        assert_eq!(
            step(0.4, &scoring),
            [
                ("yellow flag on track", false),
                ("blue flag", false),
                ("penalty", false)
            ]
        );
        scoring.phase = Some("stopped".into());
        assert_eq!(step(0.5, &scoring), [("red flag", true)]);

        // A caution ending once the session's stopped is no green flag
        scoring.phase = Some("green".into());
        assert!(step(0.6, &scoring).is_empty());
        scoring.full_course_yellow = Some("pending".into());
        assert_eq!(step(0.7, &scoring), [("full course yellow", true)]);
        scoring.phase = Some("stopped".into());
        assert_eq!(step(0.8, &scoring), [("red flag", true)]);
        scoring.full_course_yellow = Some("none".into());
        assert!(step(0.9, &scoring).is_empty());
    }

    #[test]
    fn yellow_flag_calls_can_be_turned_off() {
        let mut off = SpotterConfig::default();
        off.yellow_flags.set(false);
        let clear = race("green", "none");
        let yellow = Scoring {
            yellow: true,
            ..clear.clone()
        };
        let updates = [clear.clone(), yellow];
        assert_eq!(
            calls_of(&SpotterConfig::default(), &updates)[1],
            [("yellow flag on track", false)]
        );
        assert!(calls_of(&off, &updates)[1].is_empty());
        // Full course yellows are still called
        assert_eq!(
            calls_of(&off, &[clear, race("full_course_yellow", "pending")])[1],
            [("full course yellow", true)]
        );
    }

    /// A race in `phase`, with the full course yellow in `fcy`.
    fn race(phase: &str, fcy: &str) -> Scoring {
        Scoring {
            session_type: Some("race".into()),
            phase: Some(phase.into()),
            full_course_yellow: Some(fcy.into()),
            ..Scoring::default()
        }
    }

    /// The calls of each update in turn, a tenth of a second apart, from a spotter just started.
    fn calls_of(config: &SpotterConfig, updates: &[Scoring]) -> Vec<Vec<(&'static str, bool)>> {
        let mut logic = Logic::default();
        updates
            .iter()
            .enumerate()
            .map(|(i, scoring)| {
                logic
                    .update(
                        config,
                        &player(i as f64 * 0.1),
                        &[],
                        &Wheels::default(),
                        Some(scoring),
                    )
                    .into_iter()
                    .map(|call| (call.text, call.urgent))
                    .collect()
            })
            .collect()
    }

    const START: (&str, bool) = ("green, green, green", true);
    const CAUTION_OVER: (&str, bool) = ("green flag, green flag", true);

    #[test]
    fn calls_the_race_start_once() {
        let config = SpotterConfig::default();
        for from in ["formation_lap", "countdown", "stopped"] {
            let green = race("green", "none");
            assert_eq!(
                calls_of(&config, &[race(from, "none"), green.clone(), green]),
                [vec![], vec![START], vec![]],
                "from {from}"
            );
        }

        // Following a race already under way
        let green = race("green", "none");
        assert_eq!(calls_of(&config, &[green.clone(), green]), [vec![], vec![]]);
        // A caution ending is its own call
        assert_eq!(
            calls_of(
                &config,
                &[race("full_course_yellow", "pending"), race("green", "none")]
            ),
            [vec![], vec![CAUTION_OVER]]
        );
        // A red flag restarting behind the safety car: green once the caution ends
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("stopped", "pending"),
                    race("full_course_yellow", "pending"),
                    race("green", "none"),
                ]
            ),
            [vec![], vec![], vec![CAUTION_OVER]]
        );
    }

    #[test]
    fn no_race_start_call_outside_races() {
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        for kind in [Some("practice"), Some("qualifying"), Some("warmup"), None] {
            let session = |phase: &str| Scoring {
                session_type: kind.map(str::to_owned),
                ..race(phase, "none")
            };
            assert_eq!(
                calls_of(&config, &[session("formation_lap"), session("green")]),
                [vec![], vec![]],
                "in {kind:?}"
            );
        }
    }

    #[test]
    fn one_call_for_a_start_as_a_caution_ends() {
        let config = SpotterConfig::default();
        // As it goes green
        assert_eq!(
            calls_of(
                &config,
                &[race("formation_lap", "last_lap"), race("green", "none")]
            ),
            [vec![], vec![START]]
        );
        // Just after
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("formation_lap", "last_lap"),
                    race("green", "resume"),
                    race("green", "none"),
                ]
            ),
            [vec![], vec![START], vec![]]
        );
        // Just before
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("countdown", "last_lap"),
                    race("countdown", "none"),
                    race("green", "none"),
                ]
            ),
            [vec![], vec![], vec![START]]
        );
        // A red flag after the start: its restart behind the safety car is called
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("formation_lap", "last_lap"),
                    race("green", "resume"),
                    race("stopped", "race_halt"),
                    race("full_course_yellow", "pending"),
                    race("green", "none"),
                ]
            ),
            [
                vec![],
                vec![START],
                vec![("red flag", true)],
                vec![],
                vec![CAUTION_OVER]
            ]
        );
        // A caution out again before the start's has cleared: its end is called
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("formation_lap", "last_lap"),
                    race("green", "resume"),
                    race("full_course_yellow", "pending"),
                    race("green", "none"),
                ]
            ),
            [vec![], vec![START], vec![], vec![CAUTION_OVER]]
        );
        // A caution coming out at the start is called, and so is its end
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("formation_lap", "none"),
                    race("green", "pending"),
                    race("green", "none"),
                ]
            ),
            [
                vec![],
                vec![START, ("full course yellow", true)],
                vec![CAUTION_OVER]
            ]
        );
    }

    #[test]
    fn race_start_call_can_be_turned_off() {
        let mut config = SpotterConfig::default();
        config.race_starts.set(false);
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("formation_lap", "none"),
                    race("green", "none"),
                    race("full_course_yellow", "pending"),
                    race("green", "none"),
                ]
            ),
            [
                vec![],
                vec![],
                vec![("full course yellow", true)],
                vec![CAUTION_OVER]
            ]
        );
        // A caution ending before the start is called as before
        assert_eq!(
            calls_of(
                &config,
                &[
                    race("formation_lap", "last_lap"),
                    race("formation_lap", "none")
                ]
            ),
            [vec![], vec![CAUTION_OVER]]
        );

        // Turned off after the start, before its caution ends
        let mut logic = Logic::default();
        let mut step = |config: &SpotterConfig, t: f64, scoring: Scoring| {
            logic
                .update(config, &player(t), &[], &Wheels::default(), Some(&scoring))
                .into_iter()
                .map(|call| (call.text, call.urgent))
                .collect::<Vec<_>>()
        };
        let on = SpotterConfig::default();
        assert!(step(&on, 0.0, race("formation_lap", "last_lap")).is_empty());
        assert_eq!(step(&on, 0.1, race("green", "resume")), [START]);
        assert_eq!(step(&config, 0.2, race("green", "none")), [CAUTION_OVER]);
    }

    #[test]
    fn keeps_flags_and_penalties_outside_the_standing_window() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id INTEGER PRIMARY KEY, session_time REAL,
             full_course_yellow TEXT, phase TEXT, sector_count INTEGER, rain REAL,
             track_wetness_average REAL, session_type TEXT, session_end_time REAL);
             CREATE TABLE session_sector (session_id INTEGER, sector INTEGER,
             local_yellow INTEGER);
             CREATE TABLE standings (id INTEGER PRIMARY KEY, is_player INTEGER,
             session_time REAL, flag TEXT, penalties INTEGER, laps_completed INTEGER,
             last_lap_time REAL, sector INTEGER);
             INSERT INTO session (session_time) VALUES (0);
             INSERT INTO standings VALUES (1, 1, 0, 'blue', 1, 0, NULL, 0);",
        )
        .unwrap();
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut step = |t| {
            let scoring = scoring(&conn, None, &Epoch::ALL).unwrap().unwrap();
            assert_eq!(scoring.flag.as_deref(), Some("blue"));
            assert_eq!(scoring.penalties, Some(1));
            texts(logic.update(&config, &player(t), &[], &Wheels::default(), Some(&scoring)))
        };
        assert!(step(0.0).is_empty());
        conn.execute_batch(
            "WITH RECURSIVE ids(id) AS (SELECT 2 UNION ALL SELECT id + 1 FROM ids WHERE id < 5001)
             INSERT INTO standings SELECT id, 0, 1, 'green', 0, 0, NULL, 0 FROM ids;",
        )
        .unwrap();
        assert!(step(1800.0).is_empty());
        conn.execute_batch("INSERT INTO standings VALUES (5002, 1, 1801, 'blue', 1, 0, NULL, 0);")
            .unwrap();
        assert!(step(1801.0).is_empty());
        // The recorder clears the tables for a new session.
        conn.execute_batch("DELETE FROM standings; DELETE FROM session; INSERT INTO session (session_time) VALUES (0);")
            .unwrap();
        let latest = scoring(&conn, None, &Epoch::ALL).unwrap().unwrap();
        assert_eq!(latest.flag, None);
        assert_eq!(latest.penalties, None);
        assert!(!latest.yellow);
    }

    #[test]
    fn takes_yellows_in_the_players_sector_and_the_next() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO session (id, session_time, sector_count) VALUES (1, 0, 4);
             INSERT INTO session_sector (session_id, sector, local_yellow)
             VALUES (1, 0, 0), (1, 1, 0), (1, 2, 0), (1, 3, 0);
             INSERT INTO standings (vehicle_id, is_player, session_time) VALUES (1, 1, 0);",
        )
        .unwrap();
        let yellow = |sector: Option<i64>, flagged: i64| {
            conn.execute("UPDATE standings SET sector = ?1", [sector])
                .unwrap();
            conn.execute(
                "UPDATE session_sector SET local_yellow = sector = ?1",
                [flagged],
            )
            .unwrap();
            scoring(&conn, None, &Epoch::ALL).unwrap().unwrap().yellow
        };
        for sector in 0..4 {
            for flagged in 0..4 {
                assert_eq!(
                    yellow(Some(sector), flagged),
                    flagged == sector || flagged == (sector + 1) % 4,
                    "in sector {sector}, yellow in {flagged}"
                );
            }
        }
        // Not knowing where the player is, there's nothing to call
        assert!(!yellow(None, 0));
        // A full course caution is called on its own
        conn.execute("UPDATE session SET full_course_yellow = 'pending'", [])
            .unwrap();
        assert!(!yellow(Some(0), 0));
    }

    #[test]
    fn follows_the_newest_epoch_only() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        bono_sim::sql::begin_epoch(&conn, 1, bono_sim::sql::EpochReason::Start).unwrap();
        conn.execute_batch(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, speed) VALUES (1, 1, 100, 50);
             INSERT INTO session (session_time, session_type) VALUES (100, 'practice');
             INSERT INTO standings (vehicle_id, is_player, session_time, flag, vehicle_width, \
                 vehicle_length) VALUES (1, 1, 100, 'blue', 1.9, 4.7);",
        )
        .unwrap();
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut sizes = Sizes::default();
        let (mut last_id, mut epoch) = (None, None);
        poll(
            &conn,
            &mut logic,
            &mut sizes,
            &config,
            5,
            &mut last_id,
            &mut epoch,
        )
        .unwrap();
        assert_eq!((last_id, epoch), (Some(1), Some(1)));
        assert!(logic.prev.is_some());
        assert!(sizes.sizes.contains_key(&1));

        // Another session, spectating: its rows say nothing of the player, and the last session's
        // aren't taken for now
        bono_sim::sql::begin_epoch(&conn, 2, bono_sim::sql::EpochReason::Session).unwrap();
        conn.execute_batch(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, speed) VALUES (1, 0, 200, 50);
             INSERT INTO session (session_time, session_type) VALUES (200, 'qualifying');",
        )
        .unwrap();
        assert!(
            poll(
                &conn,
                &mut logic,
                &mut sizes,
                &config,
                5,
                &mut last_id,
                &mut epoch
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(epoch, Some(2));
        assert!(logic.prev.is_none(), "the calls start over");
        assert!(
            sizes.sizes.is_empty(),
            "the last session's sizes aren't this one's"
        );
        assert_eq!(
            last_id, None,
            "a cleared recording numbers its rows from 1 again"
        );
        let current = active_epoch(&conn).unwrap();
        assert!(
            latest_live(
                &conn,
                &current,
                &mut Sizes::default(),
                SchemaFlags::read(&conn).unwrap()
            )
            .unwrap()
            .is_none()
        );
        let scoring = scoring(&conn, None, &current).unwrap().unwrap();
        assert_eq!(scoring.session_type.as_deref(), Some("qualifying"));
        assert_eq!(scoring.flag, None);
    }

    /// Simulators that don't say which sectors are yellow (iRacing) give the yellow shown to the
    /// player; the sectors' say wins where there is one.
    #[test]
    fn takes_the_players_yellow_without_sector_yellows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id INTEGER PRIMARY KEY, session_time REAL,
             full_course_yellow TEXT, phase TEXT, sector_count INTEGER, rain REAL,
             track_wetness_average REAL, session_type TEXT, session_end_time REAL);
             CREATE TABLE session_sector (session_id INTEGER, sector INTEGER,
             local_yellow INTEGER);
             CREATE TABLE standings (id INTEGER PRIMARY KEY, is_player INTEGER,
             session_time REAL, flag TEXT, penalties INTEGER, under_yellow INTEGER,
             laps_completed INTEGER, last_lap_time REAL, sector INTEGER);
             INSERT INTO session (session_time, sector_count) VALUES (0, 2);
             INSERT INTO session_sector VALUES (1, 0, NULL), (1, 1, NULL);
             INSERT INTO standings VALUES (1, 1, 0, 'green', 0, 1, NULL, NULL, 0);",
        )
        .unwrap();
        assert!(scoring(&conn, None, &Epoch::ALL).unwrap().unwrap().yellow);
        conn.execute_batch("INSERT INTO standings VALUES (2, 1, 1, 'green', 0, 0, NULL, NULL, 0);")
            .unwrap();
        assert!(!scoring(&conn, None, &Epoch::ALL).unwrap().unwrap().yellow);

        // Sectors that say they're clear outweigh the player's flag
        conn.execute_batch(
            "UPDATE session_sector SET local_yellow = 0;
             INSERT INTO standings VALUES (3, 1, 2, 'green', 0, 1, NULL, NULL, 0);",
        )
        .unwrap();
        assert!(!scoring(&conn, None, &Epoch::ALL).unwrap().unwrap().yellow);
    }

    #[test]
    fn resets_flag_and_penalty_edges_for_a_new_session() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut step = |t, scoring: &Scoring| {
            texts(logic.update(&config, &player(t), &[], &Wheels::default(), Some(scoring)))
        };
        assert!(step(1800.0, &Scoring::default()).is_empty());
        let mut scoring = Scoring {
            flag: Some("blue".into()),
            penalties: Some(1),
            ..Scoring::default()
        };
        // The first row of a new session seeds the edges without calling them.
        assert!(step(0.0, &scoring).is_empty());
        scoring = Scoring::default();
        assert!(step(0.1, &scoring).is_empty());
        scoring.flag = Some("blue".into());
        scoring.penalties = Some(1);
        assert_eq!(step(0.2, &scoring), ["blue flag", "penalty"]);
    }

    #[test]
    fn calls_the_cars_own_alerts() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut step = |p: &Player, wheels: &Wheels| {
            texts(logic.update(&config, p, &[], wheels, Some(&Scoring::default())))
        };

        let mut p = player(30.0);
        assert!(step(&p, &Wheels::default()).is_empty());

        // A flat front right, parts off, the engine overheating and the lap invalidated
        p.car.time = Some(30.1);
        p.parts_detached = true;
        p.engine_overheating = true;
        p.lap_invalidated = true;
        let flat = Wheels {
            flat: [Some(false), Some(true), Some(false), Some(false)],
            wet: 0,
        };
        assert_eq!(
            step(&p, &flat),
            [
                "puncture front right",
                "parts off the car",
                "engine overheating",
                "lap invalidated"
            ]
        );
        // Called once, while they last
        p.car.time = Some(30.2);
        assert!(step(&p, &flat).is_empty());

        // Into the pit lane with the limiter off
        p.car.time = Some(30.3);
        p.car.in_pit_lane = true;
        assert_eq!(step(&p, &flat), ["limiter, limiter"]);
    }

    #[test]
    fn calls_a_car_closing_behind_once() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let scoring = Scoring {
            session_type: Some("race".into()),
            ..Scoring::default()
        };
        let mut at = |t: f64, gap: f64| {
            let mut p = player(t);
            p.gap_behind = Some(gap);
            texts(logic.update(&config, &p, &[], &Wheels::default(), Some(&scoring)))
        };

        assert!(at(30.0, 2.0).is_empty());
        assert_eq!(at(30.1, 0.8), ["car within a second behind"]);
        // Still there: not again
        assert!(at(30.2, 0.5).is_empty());
        // Dropped back and closed again
        assert!(at(30.3, 1.6).is_empty());
        assert_eq!(at(30.4, 0.1), ["car close behind"]);
    }

    #[test]
    fn car_behind_call_can_be_turned_off() {
        let on = SpotterConfig::default();
        let mut off = SpotterConfig::default();
        off.gap_behind.set(false);
        let mut logic = Logic::default();
        let scoring = Scoring {
            session_type: Some("race".into()),
            ..Scoring::default()
        };
        let mut at = |config: &SpotterConfig, t: f64, gap: f64| {
            let mut p = player(t);
            p.gap_behind = Some(gap);
            texts(logic.update(config, &p, &[], &Wheels::default(), Some(&scoring)))
        };

        assert!(at(&off, 30.0, 2.0).is_empty());
        assert!(at(&off, 30.1, 0.8).is_empty());
        assert!(at(&off, 30.2, 1.6).is_empty());
        assert!(at(&off, 30.3, 0.1).is_empty());
        // Turned on with the car already there: called the next time it closes
        assert!(at(&on, 30.4, 0.8).is_empty());
        assert!(at(&on, 30.5, 1.6).is_empty());
        assert_eq!(at(&on, 30.6, 0.8), ["car within a second behind"]);
    }

    #[test]
    fn does_not_call_standings_gaps_outside_races() {
        let mut config = SpotterConfig::default();
        // Not merely quiet in qualifying
        config.qualifying.set(true);
        for kind in [Some("practice"), Some("qualifying"), Some("warmup"), None] {
            for gap in [0.8, 0.1] {
                let scoring = Scoring {
                    session_type: kind.map(str::to_owned),
                    ..Scoring::default()
                };
                for scoring in [Some(&scoring), None] {
                    let mut logic = Logic::default();
                    for (t, gap) in [(30.0, 2.0), (30.1, gap)] {
                        let mut p = player(t);
                        p.gap_behind = Some(gap);
                        assert!(
                            logic
                                .update(&config, &p, &[], &Wheels::default(), scoring)
                                .is_empty()
                        );
                    }
                }
            }
        }
    }

    /// The lap times called in a session of `session_type`, given the player's rows (`t`, laps,
    /// last lap time, in the pit lane, lap invalidated).
    fn lap_calls(
        config: &SpotterConfig,
        session_type: &str,
        rows: &[(f64, i64, Option<f64>, bool, bool)],
    ) -> Vec<String> {
        let mut logic = Logic::default();
        let mut calls = Vec::new();
        for &(t, laps, last, in_pit_lane, invalidated) in rows {
            let scoring = Scoring {
                session_type: Some(session_type.into()),
                laps_completed: Some(laps),
                last_lap_time: last,
                ..Scoring::default()
            };
            let mut p = player(t);
            p.car.in_pit_lane = in_pit_lane;
            p.lap_invalidated = invalidated;
            calls.extend(
                logic
                    .update(config, &p, &[], &Wheels::default(), Some(&scoring))
                    .into_iter()
                    .filter(|call| call.text == LAP_TIME)
                    .map(|call| call.words(arrstr!("en"))),
            );
        }
        calls
    }

    fn lap_times_on() -> SpotterConfig {
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        config.qualifying_lap_times.set(true);
        config
    }

    /// The lap invalidation calls in a green practice session, given the player's rows (`t`, laps,
    /// last lap time, in the pit lane, lap invalidated, lap time counts) and its finish status.
    fn line_calls_with(
        finish_status: &str,
        rows: &[(f64, i64, Option<f64>, bool, bool, Option<bool>)],
    ) -> Vec<String> {
        let mut logic = Logic::default();
        let mut calls = Vec::new();
        for &(t, laps, last, in_pit_lane, invalidated, counts) in rows {
            let scoring = Scoring {
                session_type: Some("practice".into()),
                phase: Some("green".into()),
                laps_completed: Some(laps),
                last_lap_time: last,
                lap_time_counts: counts,
                finish_status: Some(finish_status.into()),
                ..Scoring::default()
            };
            let mut p = player(t);
            p.car.in_pit_lane = in_pit_lane;
            p.lap_invalidated = invalidated;
            calls.extend(
                logic
                    .update(
                        &SpotterConfig::default(),
                        &p,
                        &[],
                        &Wheels::default(),
                        Some(&scoring),
                    )
                    .into_iter()
                    .map(|call| call.words(arrstr!("en")))
                    .filter(|words| words.contains("invalidated")),
            );
        }
        calls
    }

    /// The calls of `rows`, with the lap before them seen from its start: the spotter only judges
    /// laps it saw begin.
    fn line_calls(rows: &[(f64, i64, Option<f64>, bool, bool, Option<bool>)]) -> Vec<String> {
        seen_line_calls("none", rows)
    }

    fn seen_line_calls(
        finish_status: &str,
        rows: &[(f64, i64, Option<f64>, bool, bool, Option<bool>)],
    ) -> Vec<String> {
        let (t, laps, _, _, _, counts) = rows[0];
        let mut seen = vec![(t - 100.0, laps - 1, None, false, false, counts)];
        seen.extend_from_slice(rows);
        line_calls_with(finish_status, &seen)
    }

    /// The invalidation calls of rows (`t`, laps, session phase, lap invalidated) in practice,
    /// none of their laps timed.
    fn phased_line_calls(rows: &[(f64, i64, &str, bool)]) -> Vec<String> {
        let mut logic = Logic::default();
        let mut calls = Vec::new();
        for &(t, laps, phase, invalidated) in rows {
            let scoring = Scoring {
                session_type: Some("practice".into()),
                phase: Some(phase.into()),
                laps_completed: Some(laps),
                lap_time_counts: Some(true),
                finish_status: Some("none".into()),
                ..Scoring::default()
            };
            let mut p = player(t);
            p.lap_invalidated = invalidated;
            calls.extend(
                logic
                    .update(
                        &SpotterConfig::default(),
                        &p,
                        &[],
                        &Wheels::default(),
                        Some(&scoring),
                    )
                    .into_iter()
                    .map(|call| call.words(arrstr!("en")))
                    .filter(|words| words.contains("invalidated")),
            );
        }
        calls
    }

    #[test]
    fn a_lap_is_judged_by_how_it_began() {
        // Begun green, over at its end: judged
        assert_eq!(
            phased_line_calls(&[
                (0.0, 3, "green", false),
                (10.0, 4, "green", false),
                (100.0, 4, "full_course_yellow", false),
                (110.0, 5, "full_course_yellow", false),
                (120.0, 5, "full_course_yellow", false),
            ]),
            ["lap invalidated"]
        );
        // Begun under a caution, green at its end: not
        assert!(
            phased_line_calls(&[
                (0.0, 3, "green", false),
                (10.0, 4, "full_course_yellow", false),
                (100.0, 4, "green", false),
                (110.0, 5, "green", false),
                (120.0, 5, "green", false),
            ])
            .is_empty()
        );
    }

    #[test]
    fn called_lap_is_not_called_again_after_being_quiet_for_a_while() {
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        let mut logic = Logic::default();
        let mut calls = Vec::new();
        for (t, laps, invalidated, on) in [
            (0.0, 3, false, true),
            (10.0, 4, false, true),
            (50.0, 4, true, true),
            (60.0, 4, true, false),
            (70.0, 4, true, true),
            (110.0, 5, false, true),
            (120.0, 5, false, true),
        ] {
            config.qualifying.set(on);
            let scoring = Scoring {
                session_type: Some("qualifying".into()),
                phase: Some("green".into()),
                laps_completed: Some(laps),
                lap_time_counts: Some(true),
                finish_status: Some("none".into()),
                ..Scoring::default()
            };
            let mut p = player(t);
            p.lap_invalidated = invalidated;
            calls.extend(
                logic
                    .update(&config, &p, &[], &Wheels::default(), Some(&scoring))
                    .into_iter()
                    .map(|call| call.words(arrstr!("en")))
                    .filter(|words| words.contains("invalidated")),
            );
        }
        assert_eq!(calls, ["lap invalidated"]);
    }

    #[test]
    fn called_lap_unjudged_then_carried_over_says_next_lap() {
        // Joined mid-lap: the lap's line isn't checked, but the next lap's loss is still news
        assert_eq!(
            line_calls_with(
                "none",
                &[
                    (50.0, 4, None, false, false, Some(true)),
                    (60.0, 4, None, false, true, Some(false)),
                    (110.0, 5, None, false, false, Some(false)),
                    (110.2, 5, None, false, true, Some(false)),
                    (113.5, 5, None, false, true, Some(false)),
                    (150.0, 5, None, false, true, Some(false)),
                ]
            ),
            ["lap invalidated", "next lap invalidated"]
        );
    }

    #[test]
    fn raceroom_lap_invalidated_is_said_before_the_flags_as_before() {
        let mut logic = Logic::default();
        let mut said = Vec::new();
        for (t, invalidated, penalties) in [(10.0, false, 0), (20.0, true, 1)] {
            let scoring = Scoring {
                session_type: Some("practice".into()),
                laps_completed: Some(4),
                penalties: Some(penalties),
                ..Scoring::default()
            };
            let mut p = player(t);
            p.lap_invalidated = invalidated;
            said = texts(logic.update(
                &SpotterConfig::default(),
                &p,
                &[],
                &Wheels::default(),
                Some(&scoring),
            ));
        }
        assert_eq!(said, ["lap invalidated", "penalty"]);
    }

    #[test]
    fn rise_before_the_count_is_not_called_twice() {
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (50.0, 4, None, false, true, Some(false)),
                (109.9, 4, None, false, false, Some(false)),
                (110.0, 4, None, false, true, Some(false)),
                (110.1, 5, None, false, true, Some(false)),
                (113.5, 5, None, false, true, Some(false)),
                (150.0, 5, None, false, true, Some(false)),
            ]),
            ["lap invalidated", "next lap invalidated"]
        );
    }

    #[test]
    fn first_lap_end_after_a_reset_is_not_line_checked() {
        // Joined on a lap begun unseen (an out lap, maybe), then a lap of its own
        assert_eq!(
            line_calls_with(
                "none",
                &[
                    (50.0, 4, None, false, false, Some(false)),
                    (110.0, 5, None, false, false, Some(true)),
                    (115.0, 5, None, false, false, Some(true)),
                    (200.0, 5, None, false, false, Some(false)),
                    (210.0, 6, None, false, false, Some(true)),
                    (215.0, 6, None, false, false, Some(true)),
                ]
            ),
            ["lap invalidated"]
        );
    }

    #[test]
    fn count_and_rise_together_say_one_call() {
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (100.0, 4, None, false, false, Some(false)),
                (110.0, 5, None, false, true, Some(false)),
                (113.5, 5, None, false, true, Some(false)),
                (150.0, 5, None, false, true, Some(false)),
            ]),
            ["lap invalidated, next lap too"]
        );
    }

    #[test]
    fn called_lap_carried_over_after_the_flag_resets_says_next_lap_once() {
        // The plugin starts the lap afresh as the telemetry's lap ticks over, before its scoring
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (50.0, 4, None, false, true, Some(false)),
                (109.9, 4, None, false, false, Some(false)),
                (110.0, 5, None, false, true, Some(false)),
                (113.5, 5, None, false, true, Some(false)),
                (150.0, 5, None, false, true, Some(false)),
            ]),
            ["lap invalidated", "next lap invalidated"]
        );
    }

    #[test]
    fn lap_decided_at_the_line_is_called() {
        let rows = [
            (10.0, 4, None, false, false, Some(true)),
            (100.0, 4, None, false, false, Some(false)),
            (110.0, 5, None, false, false, Some(true)),
            (112.0, 5, None, false, false, Some(true)),
        ];
        // Not before the time's had its chance to come
        assert!(line_calls(&rows).is_empty());
        let mut rows = rows.to_vec();
        rows.extend([
            (113.5, 5, None, false, false, Some(true)),
            (120.0, 5, None, false, false, Some(true)),
        ]);
        assert_eq!(line_calls(&rows), ["lap invalidated"]);
    }

    #[test]
    fn lap_and_next_decided_at_the_line_are_called_together() {
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (100.0, 4, None, false, false, Some(false)),
                (110.0, 5, None, false, false, Some(false)),
                (110.2, 5, None, false, true, Some(false)),
                (113.5, 5, None, false, true, Some(false)),
                (150.0, 5, None, false, true, Some(false)),
            ]),
            ["lap invalidated, next lap too"]
        );
    }

    #[test]
    fn called_lap_then_carried_over_says_next_lap() {
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (50.0, 4, None, false, true, Some(false)),
                (110.0, 5, None, false, false, Some(false)),
                (110.2, 5, None, false, true, Some(false)),
                (113.5, 5, None, false, true, Some(false)),
            ]),
            ["lap invalidated", "next lap invalidated"]
        );
    }

    #[test]
    fn called_lap_is_not_called_again_at_the_line() {
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (50.0, 4, None, false, true, Some(false)),
                (110.0, 5, None, false, false, Some(true)),
                (113.5, 5, None, false, false, Some(true)),
                (150.0, 5, None, false, false, Some(true)),
            ]),
            ["lap invalidated"]
        );
    }

    #[test]
    fn forgiven_off_before_the_line_is_not_called() {
        // The time with the count, or a row either side of it
        for rows in [
            [
                (10.0, 4, None, false, false, Some(true)),
                (109.0, 4, None, false, false, Some(false)),
                (110.0, 5, Some(100.0), false, false, Some(true)),
                (113.5, 5, Some(100.0), false, false, Some(true)),
            ],
            [
                (10.0, 4, None, false, false, Some(true)),
                (109.0, 4, None, false, false, Some(false)),
                (110.0, 5, None, false, false, Some(true)),
                (110.4, 5, Some(100.0), false, false, Some(true)),
            ],
            [
                (10.0, 4, None, false, false, Some(true)),
                (109.0, 4, None, false, false, Some(false)),
                (109.8, 4, Some(100.0), false, false, Some(false)),
                (110.0, 5, Some(100.0), false, false, Some(true)),
            ],
        ] {
            let mut rows = rows.to_vec();
            rows.push((120.0, 5, Some(100.0), false, false, Some(true)));
            assert!(line_calls(&rows).is_empty(), "{rows:?}");
        }
    }

    #[test]
    fn pit_lap_without_a_time_is_not_called() {
        assert!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(false)),
                (50.0, 4, None, true, false, Some(false)),
                (110.0, 5, None, false, false, Some(true)),
                (120.0, 5, None, false, false, Some(true)),
            ])
            .is_empty()
        );
    }

    #[test]
    fn no_line_call_after_the_finish() {
        let rows = [
            (10.0, 4, None, false, false, Some(false)),
            (110.0, 5, None, false, false, Some(false)),
            (120.0, 5, None, false, false, Some(false)),
        ];
        assert!(seen_line_calls("finished", &rows).is_empty());
        assert_eq!(seen_line_calls("none", &rows), ["lap invalidated"]);
    }

    #[test]
    fn first_standing_says_nothing() {
        assert!(
            line_calls_with(
                "none",
                &[
                    (110.0, 5, None, false, false, Some(true)),
                    (120.0, 5, None, false, false, Some(true)),
                ]
            )
            .is_empty()
        );
    }

    #[test]
    fn a_lap_lost_before_it_begins_is_called_after_joining_on_a_lost_lap() {
        // Joined on a lap already invalidated, never called, that carries over to the next
        assert_eq!(
            line_calls_with(
                "none",
                &[
                    (50.0, 4, None, false, true, Some(false)),
                    (110.0, 5, None, false, true, Some(false)),
                    (113.5, 5, None, false, true, Some(false)),
                    (150.0, 5, None, false, true, Some(false)),
                ]
            ),
            ["lap invalidated"]
        );
    }

    #[test]
    fn a_line_check_left_pending_in_the_garage_says_nothing_later() {
        // Lost at the line, then straight to the garage: no rows until driving out minutes later
        assert!(
            line_calls(&[
                (10.0, 4, None, false, false, Some(true)),
                (100.0, 4, None, false, false, Some(false)),
                (110.0, 5, None, false, false, Some(false)),
                (400.0, 5, None, false, false, Some(false)),
            ])
            .is_empty()
        );
    }

    #[test]
    fn raceroom_invalidation_calls_unchanged() {
        // No lap time counts: the flag's rise is called as it comes, just past the line too
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, None),
                (50.0, 4, None, false, true, None),
                (110.0, 5, None, false, false, None),
                (110.2, 5, None, false, true, None),
                (120.0, 5, None, false, true, None),
            ]),
            ["lap invalidated", "lap invalidated"]
        );
        // Every rise, the flag having gone off within the lap
        assert_eq!(
            line_calls(&[
                (10.0, 4, None, false, false, None),
                (20.0, 4, None, false, true, None),
                (30.0, 4, None, false, false, None),
                (40.0, 4, None, false, true, None),
            ]),
            ["lap invalidated", "lap invalidated"]
        );
    }

    #[test]
    fn translates_the_new_calls() {
        for text in ["lap invalidated, next lap too", "next lap invalidated"] {
            assert_ne!(translate(text, arrstr!("es")), text);
        }
    }

    #[test]
    fn says_lap_times_even_when_quiet_in_qualifying() {
        let mut config = lap_times_on();
        config.qualifying.set(false);
        let rows = [
            (10.0, 0, None, false, false),
            // Invalidated, then through the pits: not called while quiet either
            (50.0, 0, None, false, true),
            (110.0, 1, Some(100.0), false, false),
            (150.0, 1, Some(100.0), true, false),
            (210.0, 2, Some(99.0), false, false),
            (310.0, 3, Some(100.25), false, false),
        ];
        assert_eq!(lap_calls(&config, "qualifying", &rows), ["lap time 1 40.3"]);
        config.qualifying.set(true);
        assert_eq!(lap_calls(&config, "qualifying", &rows), ["lap time 1 40.3"]);
    }

    #[test]
    fn follows_the_lap_as_qualifying_is_switched_off_and_on() {
        let mut config = lap_times_on();
        let mut logic = Logic::default();
        let mut step = |config: &SpotterConfig, t, laps, last, invalidated| {
            let scoring = Scoring {
                session_type: Some("qualifying".into()),
                laps_completed: Some(laps),
                last_lap_time: last,
                ..Scoring::default()
            };
            let mut p = player(t);
            p.lap_invalidated = invalidated;
            logic
                .update(config, &p, &[], &Wheels::default(), Some(&scoring))
                .into_iter()
                .filter(|call| call.text == LAP_TIME)
                .map(|call| call.words(arrstr!("en")))
                .collect::<Vec<_>>()
        };
        // Switched off mid-lap, and on again mid-lap: each lap's still timed
        assert!(step(&config, 10.0, 0, None, false).is_empty());
        config.qualifying.set(false);
        assert!(step(&config, 50.0, 0, None, false).is_empty());
        assert_eq!(
            step(&config, 110.0, 1, Some(100.0), false),
            ["lap time 1 40.0"]
        );
        config.qualifying.set(true);
        assert!(step(&config, 150.0, 1, Some(100.0), false).is_empty());
        assert_eq!(
            step(&config, 210.0, 2, Some(99.0), false),
            ["lap time 1 39.0"]
        );
        // Invalidated before it's switched off: not called
        assert!(step(&config, 250.0, 2, Some(99.0), true).is_empty());
        config.qualifying.set(false);
        assert!(step(&config, 260.0, 2, Some(99.0), false).is_empty());
        assert!(step(&config, 310.0, 3, Some(98.0), false).is_empty());
        // The lap's count comes before it's switched off, its time after
        config.qualifying.set(true);
        assert!(step(&config, 410.0, 4, Some(98.0), false).is_empty());
        config.qualifying.set(false);
        assert_eq!(
            step(&config, 410.2, 4, Some(97.0), false),
            ["lap time 1 37.0"]
        );
        // The lap ends as it's switched on
        config.qualifying.set(true);
        assert_eq!(
            step(&config, 510.0, 5, Some(96.0), false),
            ["lap time 1 36.0"]
        );
        // Quiet, the time first, then the count
        config.qualifying.set(false);
        assert!(step(&config, 609.8, 5, Some(95.0), false).is_empty());
        assert_eq!(
            step(&config, 610.0, 6, Some(95.0), false),
            ["lap time 1 35.0"]
        );
        // Still invalidated a moment past the line: the next lap isn't
        assert!(step(&config, 610.5, 6, Some(95.0), true).is_empty());
        assert!(step(&config, 611.0, 6, Some(95.0), false).is_empty());
        assert_eq!(
            step(&config, 710.0, 7, Some(94.0), false),
            ["lap time 1 34.0"]
        );
    }

    #[test]
    fn quiet_in_qualifying_follows_the_laps_with_their_times_off() {
        let mut config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut step = |config: &SpotterConfig, t, laps, last, in_pit_lane| {
            let scoring = Scoring {
                session_type: Some("qualifying".into()),
                laps_completed: Some(laps),
                last_lap_time: last,
                ..Scoring::default()
            };
            let mut p = player(t);
            p.car.in_pit_lane = in_pit_lane;
            texts(logic.update(config, &p, &[], &Wheels::default(), Some(&scoring)))
        };
        // Out of the pits with lap times off, then on mid-lap: the out lap isn't called...
        assert!(step(&config, 10.0, 0, None, true).is_empty());
        assert!(step(&config, 20.0, 0, None, false).is_empty());
        config.qualifying_lap_times.set(true);
        assert!(step(&config, 30.0, 0, None, false).is_empty());
        assert!(step(&config, 110.0, 1, Some(100.0), false).is_empty());
        // ...but the next one is
        assert_eq!(step(&config, 210.0, 2, Some(99.0), false), [LAP_TIME]);
    }

    #[test]
    fn a_new_session_while_quiet_forgets_the_last_ones_laps() {
        let mut config = lap_times_on();
        config.qualifying.set(false);
        let mut logic = Logic::default();
        let mut step = |t, laps, last| {
            let scoring = Scoring {
                session_type: Some("qualifying".into()),
                laps_completed: Some(laps),
                last_lap_time: last,
                ..Scoring::default()
            };
            texts(logic.update(&config, &player(t), &[], &Wheels::default(), Some(&scoring)))
        };
        // A lap ends, its time not yet come, as the session restarts
        assert!(step(500.0, 4, Some(100.0)).is_empty());
        assert!(step(600.0, 5, Some(100.0)).is_empty());
        // The new session's first standing is a lap done long ago, not the lap that ended
        assert!(step(10.0, 0, None).is_empty());
        assert!(step(20.0, 0, Some(99.0)).is_empty());
    }

    #[test]
    fn calls_lap_times_in_qualifying() {
        let config = lap_times_on();
        // The count and the time together, the count first, then the time first
        assert_eq!(
            lap_calls(
                &config,
                "qualifying",
                &[
                    (10.0, 0, None, false, false),
                    (110.0, 1, Some(100.25), false, false),
                    (210.0, 2, Some(100.25), false, false),
                    (210.2, 2, Some(99.96), false, false),
                    (309.8, 2, Some(99.5), false, false),
                    (310.0, 3, Some(99.5), false, false),
                ]
            ),
            ["lap time 1 40.3", "lap time 1 40.0", "lap time 1 39.5"]
        );
        // Each lap once, however many rows it's on
        assert_eq!(
            lap_calls(
                &config,
                "qualifying",
                &[
                    (10.0, 0, None, false, false),
                    (110.0, 1, Some(100.0), false, false),
                    (110.2, 1, Some(100.0), false, false),
                    (111.0, 1, Some(100.0), false, false),
                ]
            ),
            ["lap time 1 40.0"]
        );
        // A time that doesn't come with a lap ending is someone's correction, not a lap
        assert!(
            lap_calls(
                &config,
                "qualifying",
                &[
                    (10.0, 0, None, false, false),
                    (110.0, 1, None, false, false),
                    (120.0, 1, Some(100.0), false, false),
                ]
            )
            .is_empty()
        );
    }

    #[test]
    fn the_first_standing_heard_of_is_no_new_lap_time() {
        let config = lap_times_on();
        let mut logic = Logic::default();
        let mut step = |t, laps, last| {
            let scoring = Scoring {
                session_type: Some("qualifying".into()),
                laps_completed: laps,
                last_lap_time: last,
                ..Scoring::default()
            };
            logic
                .update(&config, &player(t), &[], &Wheels::default(), Some(&scoring))
                .into_iter()
                .map(|call| call.words(arrstr!("en")))
                .collect::<Vec<_>>()
        };
        // The session before the player's standing, which comes with a lap done long ago
        assert!(step(10.0, None, None).is_empty());
        assert!(step(108.0, Some(5), Some(100.0)).is_empty());
        // The lap ends: its own time, not that one
        assert!(step(110.0, Some(6), Some(100.0)).is_empty());
        assert_eq!(step(110.2, Some(6), Some(99.0)), ["lap time 1 39.0"]);
    }

    #[test]
    fn calls_no_lap_times_invalidated_or_through_the_pits() {
        let config = lap_times_on();
        assert_eq!(
            lap_calls(
                &config,
                "qualifying",
                &[
                    (10.0, 0, None, false, false),
                    // Invalidated on the way round, and still a moment past the line
                    (50.0, 0, None, false, true),
                    (110.0, 1, Some(100.0), false, true),
                    (110.5, 1, Some(100.0), false, false),
                    // The next lap's clean
                    (210.0, 2, Some(99.0), false, false),
                    // Into the pits: the in lap...
                    (300.0, 2, Some(99.0), true, false),
                    (320.0, 3, Some(120.0), true, false),
                    // ...and the out lap
                    (330.0, 3, Some(120.0), false, false),
                    (430.0, 4, Some(110.0), false, false),
                    // Then a flying lap
                    (530.0, 5, Some(98.0), false, false),
                    // Cut at the end, invalidating the next lap as well
                    (620.0, 5, Some(98.0), false, true),
                    (630.0, 6, Some(100.0), false, true),
                    (632.0, 6, Some(100.0), false, true),
                    (640.0, 6, Some(100.0), false, false),
                    (730.0, 7, Some(101.0), false, false),
                    (830.0, 8, Some(97.0), false, false),
                ]
            ),
            ["lap time 1 39.0", "lap time 1 38.0", "lap time 1 37.0"]
        );
        // Following from a lap already invalidated
        assert_eq!(
            lap_calls(
                &config,
                "qualifying",
                &[
                    (50.0, 0, None, false, true),
                    (110.0, 1, Some(100.0), false, true),
                    (110.5, 1, Some(100.0), false, false),
                    (210.0, 2, Some(99.0), false, false),
                ]
            ),
            ["lap time 1 39.0"]
        );
    }

    #[test]
    fn calls_lap_times_only_in_qualifying_when_asked() {
        let rows = [
            (10.0, 0, None, false, false),
            (110.0, 1, Some(100.0), false, false),
        ];
        for session in ["practice", "warmup", "race", "test"] {
            assert!(
                lap_calls(&lap_times_on(), session, &rows).is_empty(),
                "{session}"
            );
        }
        assert!(lap_calls(&SpotterConfig::default(), "qualifying", &rows).is_empty());
        assert_eq!(
            lap_calls(&lap_times_on(), "qualifying", &rows),
            ["lap time 1 40.0"]
        );
    }

    #[test]
    fn says_lap_times_as_numbers_in_each_language() {
        let call = |millis| Raised {
            text: LAP_TIME,
            number: Some(millis),
            urgent: false,
            session_time: 0.0,
        };
        assert_eq!(call(102_349).words(arrstr!("en")), "lap time 1 42.3");
        assert_eq!(call(102_350).words(arrstr!("en")), "lap time 1 42.4");
        assert_eq!(call(65_000).words(arrstr!("en")), "lap time 1 05.0");
        assert_eq!(call(119_960).words(arrstr!("en")), "lap time 2 00.0");
        assert_eq!(call(58_712).words(arrstr!("en")), "lap time 58.7");
        assert_eq!(
            call(102_349).words(arrstr!("es")),
            "tiempo de vuelta 1 42,3"
        );
        assert_eq!(call(102_349).words(arrstr!("it")), "tempo sul giro 1 42,3");
        assert_eq!(call(102_349).words(arrstr!("ja")), "ラップタイム 1分42秒3");
        assert_eq!(call(65_000).words(arrstr!("ja")), "ラップタイム 1分5秒0");
        assert_eq!(call(58_712).words(arrstr!("ja")), "ラップタイム 58秒7");
        // Without a translation, in English, read with the voice's own decimal separator
        assert_eq!(call(102_349).words(arrstr!("fr")), "lap time 1 42,3");
        assert!(!call(102_349).said_again());
    }

    #[test]
    fn a_lap_time_waits_longer_than_other_news() {
        let at = Instant::now();
        let lap = Raised {
            text: LAP_TIME,
            number: Some(100_000),
            urgent: false,
            session_time: 0.0,
        };
        // An engineer's long answer: other news is out of date by its end, the lap time isn't
        assert!(!call("penalty", false).valid_at(at, at + OTHER_FOR));
        assert!(lap.valid_at(at, at + OTHER_FOR));
        assert!(!lap.valid_at(at, at + LAP_TIME_FOR));
    }

    #[test]
    fn calls_the_weather_changing() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let mut at = |t: f64, rain: f64, wetness: f64, wet_wheels: usize| {
            let scoring = Scoring {
                rain: Some(rain),
                wetness: Some(wetness),
                ..Scoring::default()
            };
            let wheels = Wheels {
                wet: wet_wheels,
                ..Wheels::default()
            };
            texts(logic.update(&config, &player(t), &[], &wheels, Some(&scoring)))
        };

        assert!(at(0.0, 0.0, 0.0, 0).is_empty());
        // On an edge (0.05), within the margin: nothing
        assert!(at(1.0, 0.06, 0.0, 0).is_empty());
        assert_eq!(at(2.0, 0.1, 0.0, 0), ["rain starting"]);
        // Heavier within a minute of the last call: waits
        assert!(at(30.0, 0.4, 0.0, 0).is_empty());
        assert_eq!(at(62.0, 0.4, 0.0, 0), ["rain getting heavier"]);
        assert_eq!(at(63.0, 0.4, 0.1, 0), ["track getting wet"]);
        // Two tyres on a wet surface while the track's only damp
        assert_eq!(at(64.0, 0.4, 0.1, 2), ["wet patch"]);
        assert_eq!(at(130.0, 0.0, 0.1, 0), ["rain stopped"]);
    }

    #[test]
    fn calls_rain_on_the_way() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        let scoring = Scoring {
            rain: Some(0.0),
            phase: Some("green".into()),
            session_type: Some("race".into()),
            session_end_time: Some(3600.0),
            // Rain likely at the end, an hour in
            forecast: vec![(0.0, 0.0), (0.5, 0.1), (1.0, 0.8)],
            ..Scoring::default()
        };
        let mut at = |t: f64| {
            logic
                .update(&config, &player(t), &[], &Wheels::default(), Some(&scoring))
                .into_iter()
                .map(|call| call.words(arrstr!("en")))
                .collect::<Vec<_>>()
        };

        // Too far off
        assert!(at(2000.0).is_empty());
        assert_eq!(at(3060.0), ["rain likely in about 9 minutes"]);
        // Once
        assert!(at(3100.0).is_empty());
    }

    #[test]
    fn rain_on_the_way_is_not_called_again_once_qualifying_is_switched_back_on() {
        let mut config = SpotterConfig::default();
        config.qualifying.set(true);
        let mut logic = Logic::default();
        let scoring = Scoring {
            rain: Some(0.0),
            phase: Some("green".into()),
            session_type: Some("qualifying".into()),
            session_end_time: Some(3600.0),
            // Rain likely at the end, an hour in
            forecast: vec![(0.0, 0.0), (1.0, 0.8)],
            ..Scoring::default()
        };
        let mut at = |config: &SpotterConfig, t: f64| {
            texts(logic.update(config, &player(t), &[], &Wheels::default(), Some(&scoring)))
        };

        assert_eq!(at(&config, 3060.0), ["rain likely in about {} minutes"]);
        config.qualifying.set(false);
        assert!(at(&config, 3061.0).is_empty());
        config.qualifying.set(true);
        assert!(at(&config, 3062.0).is_empty());
    }

    #[test]
    fn no_rain_on_the_way_before_the_start() {
        let config = SpotterConfig::default();
        let mut logic = Logic::default();
        // As recorded on the grid: the end time is the countdown's, 5 s in
        let mut scoring = Scoring {
            rain: Some(0.0),
            phase: Some("before_start".into()),
            session_type: Some("race".into()),
            session_end_time: Some(5.0),
            forecast: vec![(0.0, 0.0), (0.25, 0.0), (0.5, 0.9), (0.75, 0.0), (1.0, 0.0)],
            ..Scoring::default()
        };
        let mut at = |t: f64, scoring: &Scoring| {
            logic
                .update(&config, &player(t), &[], &Wheels::default(), Some(scoring))
                .into_iter()
                .map(|call| call.words(arrstr!("en")))
                .collect::<Vec<_>>()
        };

        assert!(at(0.2, &scoring).is_empty());
        // The formation lap's end
        scoring.phase = Some("formation_lap".into());
        scoring.session_end_time = Some(83.0);
        assert!(at(30.0, &scoring).is_empty());
        // Under way, the rain's 15 minutes off: only the start's called
        scoring.phase = Some("green".into());
        scoring.session_end_time = Some(1883.0);
        assert_eq!(at(90.0, &scoring), ["green, green, green"]);
    }

    #[test]
    fn moves_cars_to_the_players_time() {
        // Recorded 0.1 s earlier at 50 m/s along -z: 5 m further on by now
        let car = at_time(other(2, 0.0, 3.0), 0.1);
        assert!((car.z.unwrap() - -5.0).abs() < 1e-9);
    }

    #[test]
    fn says_calls_in_the_pilots_language() {
        let call = Raised {
            text: "rain likely in about {} minutes",
            number: Some(4),
            urgent: false,
            session_time: 0.0,
        };
        assert_eq!(
            call.words(arrstr!("es")),
            "probable lluvia en unos 4 minutos"
        );
        assert_eq!(call.words(arrstr!("fr")), "rain likely in about 4 minutes");
        assert_eq!(translate("car left", arrstr!("es")), "coche a la izquierda");
        assert_eq!(translate("car left", arrstr!("ja")), "左に車");
    }

    #[tokio::test]
    async fn fixed_input_language_applies_to_calls_before_any_question() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
            "voices": {"en": "en.onnx", "es": "es.onnx"},
            "heard_language": "es", "spoken_language": "en"
        }"#,
        )
        .unwrap();
        let config = Config::new(&path).await.unwrap();
        let engineer = Engineer::new(reqwest::Client::new(), None);
        let spotter = Spotter::new();
        assert_eq!(
            spotter.language(&config, &config.get().spotter, &engineer),
            arrstr!("es")
        );
        config.update(|raw| raw.heard_language.set(Some(arrstr!("en"))));
        assert_eq!(
            spotter.language(&config, &config.get().spotter, &engineer),
            arrstr!("en")
        );
        config.update(|raw| {
            raw.heard_language.set(Some(arrstr!("es")));
            raw.spotter.language.set(Some(arrstr!("en")));
        });
        assert_eq!(
            spotter.language(&config, &config.get().spotter, &engineer),
            arrstr!("en")
        );
    }

    #[test]
    fn says_calls_in_italian() {
        for (text, expected) in WARM.into_iter().zip([
            "auto a sinistra",
            "auto a destra",
            "tre affiancati",
            "libero a sinistra",
            "libero a destra",
            "tutto libero",
            "verde, verde, verde",
        ]) {
            assert_eq!(translate(text, arrstr!("it")), expected);
        }
        assert_eq!(translate("red flag", arrstr!("it")), "bandiera rossa");
        let call = Raised {
            text: "rain likely in about {} minutes",
            number: Some(4),
            urgent: false,
            session_time: 0.0,
        };
        assert_eq!(
            call.words(arrstr!("it")),
            "pioggia probabile tra circa 4 minuti"
        );
    }

    #[test]
    fn every_spotter_call_has_italian_words() {
        let catalog: serde_json::Value =
            serde_json::from_str(include_str!("../i18n/intl.json")).unwrap();
        for (key, translations) in catalog.as_object().unwrap() {
            if key.starts_with("call.") {
                let italian = translations["it"].as_str().expect(key);
                let english = translations["en"].as_str().unwrap();
                assert!(!italian.is_empty(), "{key}");
                assert_ne!(italian, english, "{key}");
                assert_eq!(
                    italian.matches("{}").count(),
                    english.matches("{}").count(),
                    "{key}"
                );
                // Said through `translate`, by the right key
                assert_eq!(
                    translate(english.to_owned().leak(), arrstr!("it")),
                    italian,
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn new_callout_toggles_suppress_their_exact_calls() {
        let race = |phase: &str| Scoring {
            session_type: Some("race".into()),
            phase: Some(phase.into()),
            ..Scoring::default()
        };

        // 1. traffic = false suppresses all alongside/still-there/clear calls
        {
            let mut config = SpotterConfig::default();
            config.traffic.set(false);
            let mut logic = Logic::default();
            let s = race("green");
            let mut step = |t: f64, alongside: [u8; 2]| {
                let mut p = player(t);
                p.alongside = Some(alongside);
                texts(logic.update(&config, &p, &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(0.0, [0, 0]).is_empty());
            assert!(step(1.0, [1, 0]).is_empty()); // car left
            assert!(step(7.5, [1, 0]).is_empty()); // still there left
            assert!(step(8.0, [1, 1]).is_empty()); // three wide
            assert!(step(9.0, [0, 1]).is_empty()); // clear left
            assert!(step(15.5, [0, 1]).is_empty()); // still there right
            assert!(step(16.0, [0, 0]).is_empty()); // clear right
            assert!(step(17.0, [1, 1]).is_empty()); // three wide
            assert!(step(18.0, [0, 0]).is_empty()); // clear all round
        }

        // 2. full_course_yellow = false suppresses FCY, green flag restart, and red flag,
        //    while race_starts = true still calls green, green, green.
        {
            let mut config = SpotterConfig::default();
            config.full_course_yellow.set(false);
            let mut logic = Logic::default();
            let mut step = |t: f64, phase: &str, fcy: &str| {
                let s = Scoring {
                    session_type: Some("race".into()),
                    phase: Some(phase.into()),
                    full_course_yellow: Some(fcy.into()),
                    ..Scoring::default()
                };
                texts(logic.update(&config, &player(t), &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(0.0, "formation_lap", "none").is_empty());
            assert_eq!(step(1.0, "green", "none"), ["green, green, green"]);
            assert!(step(2.0, "full_course_yellow", "full").is_empty()); // full course yellow
            assert!(step(3.0, "green", "none").is_empty()); // green flag, green flag
            assert!(step(4.0, "stopped", "none").is_empty()); // red flag
            assert_eq!(step(5.0, "green", "none"), ["green, green, green"]); // restart after red
        }

        // 3. blue_flags = false suppresses blue flag
        {
            let mut config = SpotterConfig::default();
            config.blue_flags.set(false);
            let mut logic = Logic::default();
            let s0 = Scoring {
                flag: Some("none".into()),
                ..race("green")
            };
            let s1 = Scoring {
                flag: Some("blue".into()),
                ..race("green")
            };
            assert!(texts(logic.update(&config, &player(0.0), &[], &Wheels::default(), Some(&s0))).is_empty());
            assert!(texts(logic.update(&config, &player(1.0), &[], &Wheels::default(), Some(&s1))).is_empty());
        }

        // 4. penalties = false suppresses penalty
        {
            let mut config = SpotterConfig::default();
            config.penalties.set(false);
            let mut logic = Logic::default();
            let s0 = Scoring {
                penalties: Some(0),
                ..race("green")
            };
            let s1 = Scoring {
                penalties: Some(1),
                ..race("green")
            };
            assert!(texts(logic.update(&config, &player(0.0), &[], &Wheels::default(), Some(&s0))).is_empty());
            assert!(texts(logic.update(&config, &player(1.0), &[], &Wheels::default(), Some(&s1))).is_empty());
        }

        // 5. lap_invalidated = false suppresses direct (line_checked false & true) and post-line verdicts
        {
            let mut config = SpotterConfig::default();
            config.lap_invalidated.set(false);

            // Direct without line_checked
            let mut logic = Logic::default();
            let s = Scoring {
                session_type: Some("practice".into()),
                phase: Some("green".into()),
                ..Scoring::default()
            };
            assert!(texts(logic.update(&config, &player(0.0), &[], &Wheels::default(), Some(&s))).is_empty());
            let mut p = player(1.0);
            p.lap_invalidated = true;
            assert!(texts(logic.update(&config, &p, &[], &Wheels::default(), Some(&s))).is_empty());

            // Line-checked direct + post-line verdicts (lost, lost+next, next after called)
            let mut logic = Logic::default();
            let mut line_step = |t: f64, laps: i64, last: Option<f64>, invalidated: bool| {
                let s = Scoring {
                    session_type: Some("practice".into()),
                    phase: Some("green".into()),
                    laps_completed: Some(laps),
                    last_lap_time: last,
                    lap_time_counts: Some(true),
                    finish_status: Some("none".into()),
                    ..Scoring::default()
                };
                let mut p = player(t);
                p.lap_invalidated = invalidated;
                texts(logic.update(&config, &p, &[], &Wheels::default(), Some(&s)))
            };
            // Direct mid-lap invalidation + next-lap carry-over
            assert!(line_step(0.0, 0, None, false).is_empty());
            assert!(line_step(10.0, 1, None, false).is_empty());
            assert!(line_step(50.0, 1, None, true).is_empty()); // direct lap invalidated
            assert!(line_step(110.0, 2, None, false).is_empty());
            assert!(line_step(110.2, 2, None, true).is_empty());
            assert!(line_step(114.0, 2, None, true).is_empty()); // next lap invalidated
            // Uncalled lost lap + next lap invalidated
            assert!(line_step(210.0, 3, None, false).is_empty());
            assert!(line_step(214.0, 3, None, false).is_empty()); // lap invalidated
            assert!(line_step(310.0, 4, None, true).is_empty());
            assert!(line_step(314.0, 4, None, true).is_empty()); // lap invalidated, next lap too
        }

        // 6. pit_limiter = false suppresses limiter, limiter
        {
            let mut config = SpotterConfig::default();
            config.pit_limiter.set(false);
            let mut logic = Logic::default();
            let s = race("green");
            let mut p0 = player(0.0);
            p0.limiter = Some(false);
            let mut p1 = player(1.0);
            p1.car.in_pit_lane = true;
            p1.limiter = Some(false);
            assert!(texts(logic.update(&config, &p0, &[], &Wheels::default(), Some(&s))).is_empty());
            assert!(texts(logic.update(&config, &p1, &[], &Wheels::default(), Some(&s))).is_empty());
        }

        // 7. car_damage = false suppresses all 4 punctures, parts off, and overheating
        {
            let mut config = SpotterConfig::default();
            config.car_damage.set(false);
            let mut logic = Logic::default();
            let s = race("green");
            let p0 = player(0.0);
            let w0 = Wheels {
                flat: [Some(false); 4],
                wet: 0,
            };
            assert!(texts(logic.update(&config, &p0, &[], &w0, Some(&s))).is_empty());

            let mut p1 = player(1.0);
            p1.parts_detached = true;
            p1.engine_overheating = true;
            let w1 = Wheels {
                flat: [Some(true); 4],
                wet: 0,
            };
            assert!(texts(logic.update(&config, &p1, &[], &w1, Some(&s))).is_empty());
        }

        // 8. weather = false suppresses rain, track wetness, wet patch, and forecast calls
        {
            let mut config = SpotterConfig::default();
            config.weather.set(false);
            let mut logic = Logic::default();
            let mut step = |t: f64, rain: f64, wetness: f64, wet_wheels: usize, forecast: Vec<(f64, f64)>| {
                let s = Scoring {
                    session_type: Some("race".into()),
                    phase: Some("green".into()),
                    rain: Some(rain),
                    wetness: Some(wetness),
                    session_end_time: Some(3600.0),
                    forecast,
                    ..Scoring::default()
                };
                let w = Wheels {
                    wet: wet_wheels,
                    ..Wheels::default()
                };
                texts(logic.update(&config, &player(t), &[], &w, Some(&s)))
            };
            assert!(step(0.0, 0.0, 0.0, 0, vec![(1.0, 0.8)]).is_empty());
            assert!(step(3060.0, 0.0, 0.0, 0, vec![(1.0, 0.8)]).is_empty()); // forecast
            assert!(step(3061.0, 0.1, 0.1, 2, vec![]).is_empty()); // rain starting, track getting wet, wet patch
            assert!(step(3130.0, 0.4, 0.4, 0, vec![]).is_empty()); // heavier, wetter
            assert!(step(3200.0, 0.1, 0.1, 0, vec![]).is_empty()); // easing, drying
            assert!(step(3270.0, 0.0, 0.0, 0, vec![]).is_empty()); // stopped, dry
        }
    }

    #[test]
    fn reenabling_toggles_mid_condition_emits_no_stale_calls() {
        let race = |phase: &str| Scoring {
            session_type: Some("race".into()),
            phase: Some(phase.into()),
            ..Scoring::default()
        };

        // 1. traffic: car moves alongside while off -> re-enable while still alongside -> no stale call -> clears -> returns -> calls
        {
            let mut config = SpotterConfig::default();
            config.traffic.set(false);
            let mut logic = Logic::default();
            let s = race("green");
            let mut step = |cfg: &SpotterConfig, t: f64, alongside: [u8; 2]| {
                let mut p = player(t);
                p.alongside = Some(alongside);
                texts(logic.update(cfg, &p, &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(&config, 0.0, [0, 0]).is_empty());
            assert!(step(&config, 1.0, [1, 0]).is_empty());
            config.traffic.set(true);
            assert!(step(&config, 2.0, [1, 0]).is_empty());
            assert_eq!(step(&config, 3.0, [0, 0]), ["clear left"]);
            assert_eq!(step(&config, 4.0, [1, 0]), ["car left"]);
        }

        // 2. full_course_yellow: FCY starts while off -> re-enable during FCY -> no stale call -> green restart calls -> new FCY calls
        {
            let mut config = SpotterConfig::default();
            config.full_course_yellow.set(false);
            let mut logic = Logic::default();
            let mut step = |cfg: &SpotterConfig, t: f64, phase: &str, fcy: &str| {
                let s = Scoring {
                    session_type: Some("race".into()),
                    phase: Some(phase.into()),
                    full_course_yellow: Some(fcy.into()),
                    ..Scoring::default()
                };
                texts(logic.update(cfg, &player(t), &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(&config, 0.0, "green", "none").is_empty());
            assert!(step(&config, 1.0, "full_course_yellow", "full").is_empty());
            config.full_course_yellow.set(true);
            assert!(step(&config, 2.0, "full_course_yellow", "full").is_empty());
            assert_eq!(step(&config, 3.0, "green", "none"), ["green flag, green flag"]);
            assert_eq!(step(&config, 4.0, "full_course_yellow", "full"), ["full course yellow"]);
        }

        // 3. blue_flags: blue flag rises while off -> re-enable while still blue -> no stale call -> clears -> rises again -> calls
        {
            let mut config = SpotterConfig::default();
            config.blue_flags.set(false);
            let mut logic = Logic::default();
            let mut step = |cfg: &SpotterConfig, t: f64, flag: &str| {
                let s = Scoring {
                    flag: Some(flag.into()),
                    ..race("green")
                };
                texts(logic.update(cfg, &player(t), &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(&config, 0.0, "none").is_empty());
            assert!(step(&config, 1.0, "blue").is_empty());
            config.blue_flags.set(true);
            assert!(step(&config, 2.0, "blue").is_empty());
            assert!(step(&config, 3.0, "none").is_empty());
            assert_eq!(step(&config, 4.0, "blue"), ["blue flag"]);
        }

        // 4. penalties: penalty rises while off -> re-enable at same count -> no stale call -> increments -> calls
        {
            let mut config = SpotterConfig::default();
            config.penalties.set(false);
            let mut logic = Logic::default();
            let mut step = |cfg: &SpotterConfig, t: f64, count: i64| {
                let s = Scoring {
                    penalties: Some(count),
                    ..race("green")
                };
                texts(logic.update(cfg, &player(t), &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(&config, 0.0, 0).is_empty());
            assert!(step(&config, 1.0, 1).is_empty());
            config.penalties.set(true);
            assert!(step(&config, 2.0, 1).is_empty());
            assert_eq!(step(&config, 3.0, 2), ["penalty"]);
        }

        // 5. lap_invalidated: invalidation happens while off -> re-enable while still invalidated -> no stale call -> new lap invalidates -> calls
        {
            let mut config = SpotterConfig::default();
            config.lap_invalidated.set(false);
            let mut logic = Logic::default();
            let mut step = |cfg: &SpotterConfig, t: f64, laps: i64, invalidated: bool| {
                let s = Scoring {
                    session_type: Some("practice".into()),
                    phase: Some("green".into()),
                    laps_completed: Some(laps),
                    lap_time_counts: Some(true),
                    finish_status: Some("none".into()),
                    ..Scoring::default()
                };
                let mut p = player(t);
                p.lap_invalidated = invalidated;
                texts(logic.update(cfg, &p, &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(&config, 0.0, 0, false).is_empty());
            assert!(step(&config, 10.0, 1, false).is_empty());
            assert!(step(&config, 50.0, 1, true).is_empty());
            config.lap_invalidated.set(true);
            assert!(step(&config, 60.0, 1, true).is_empty());
            // Crossing the line with lap already called (while off) must not emit stale lap invalidated
            assert!(step(&config, 110.0, 2, false).is_empty());
            assert!(step(&config, 114.0, 2, false).is_empty());
            // A fresh invalidation on the new lap fires normally
            assert_eq!(step(&config, 150.0, 2, true), ["lap invalidated"]);
        }

        // 6. pit_limiter: enters pit with limiter off while toggle off -> re-enable while still off -> no stale call -> limiter on then off -> calls
        {
            let mut config = SpotterConfig::default();
            config.pit_limiter.set(false);
            let mut logic = Logic::default();
            let s = race("green");
            let mut step = |cfg: &SpotterConfig, t: f64, in_pit: bool, limiter: bool| {
                let mut p = player(t);
                p.car.in_pit_lane = in_pit;
                p.limiter = Some(limiter);
                texts(logic.update(cfg, &p, &[], &Wheels::default(), Some(&s)))
            };
            assert!(step(&config, 0.0, false, false).is_empty());
            assert!(step(&config, 1.0, true, false).is_empty());
            config.pit_limiter.set(true);
            assert!(step(&config, 2.0, true, false).is_empty());
            assert!(step(&config, 3.0, true, true).is_empty());
            assert_eq!(step(&config, 4.0, true, false), ["limiter, limiter"]);
        }

        // 7. car_damage: puncture + overheating rise while off -> re-enable while still active -> no stale call -> new puncture calls
        {
            let mut config = SpotterConfig::default();
            config.car_damage.set(false);
            let mut logic = Logic::default();
            let s = race("green");
            let w0 = Wheels {
                flat: [Some(false); 4],
                wet: 0,
            };
            assert!(texts(logic.update(&config, &player(0.0), &[], &w0, Some(&s))).is_empty());

            let mut p1 = player(1.0);
            p1.engine_overheating = true;
            let w1 = Wheels {
                flat: [Some(true), Some(false), Some(false), Some(false)],
                wet: 0,
            };
            assert!(texts(logic.update(&config, &p1, &[], &w1, Some(&s))).is_empty());

            config.car_damage.set(true);
            let mut p2 = player(2.0);
            p2.engine_overheating = true;
            assert!(texts(logic.update(&config, &p2, &[], &w1, Some(&s))).is_empty());

            let w3 = Wheels {
                flat: [Some(true), Some(true), Some(false), Some(false)],
                wet: 0,
            };
            let mut p3 = player(3.0);
            p3.engine_overheating = true;
            assert_eq!(
                texts(logic.update(&config, &p3, &[], &w3, Some(&s))),
                ["puncture front right"]
            );
        }

        // 8. weather: rain + wetness + forecast enter while off -> re-enable while steady -> no stale call -> next rain band calls
        {
            let mut config = SpotterConfig::default();
            config.weather.set(false);
            let mut logic = Logic::default();
            let mut step = |cfg: &SpotterConfig, t: f64, rain: f64, wetness: f64, forecast: Vec<(f64, f64)>| {
                let s = Scoring {
                    session_type: Some("race".into()),
                    phase: Some("green".into()),
                    rain: Some(rain),
                    wetness: Some(wetness),
                    session_end_time: Some(3600.0),
                    forecast,
                    ..Scoring::default()
                };
                texts(logic.update(cfg, &player(t), &[], &Wheels::default(), Some(&s)))
            };
            // Forecast point crosses lead time while weather is off
            assert!(step(&config, 0.0, 0.0, 0.0, vec![(1.0, 0.8)]).is_empty());
            assert!(step(&config, 3060.0, 0.0, 0.0, vec![(1.0, 0.8)]).is_empty());
            // Rain enters light band and track enters damp while weather is off
            assert!(step(&config, 3061.0, 0.1, 0.1, vec![(1.0, 0.8)]).is_empty());

            config.weather.set(true);
            // Steady state after re-enabling emits nothing (no stale rain, track, or forecast call)
            assert!(step(&config, 3062.0, 0.1, 0.1, vec![(1.0, 0.8)]).is_empty());
            // Even when rain stops later, the already-consumed forecast point does not re-fire
            assert_eq!(
                step(&config, 3130.0, 0.4, 0.1, vec![(1.0, 0.8)]),
                ["rain getting heavier"]
            );
        }
    }

    #[test]
    fn weather_changes_while_switched_off_are_never_called_late() {
        let mut config = SpotterConfig::default();
        config.weather.set(false);
        let mut logic = Logic::default();
        let mut step = |cfg: &SpotterConfig, t: f64, level: f64, wet_wheels: usize| {
            let s = Scoring {
                session_type: Some("race".into()),
                phase: Some("green".into()),
                rain: Some(level),
                wetness: Some(level),
                ..Scoring::default()
            };
            let w = Wheels {
                wet: wet_wheels,
                ..Wheels::default()
            };
            texts(logic.update(cfg, &player(t), &[], &w, Some(&s)))
        };
        assert!(step(&config, 0.0, 0.0, 0).is_empty());
        // Two changes within `weather_repeat`, and a wet patch, all while it's off
        assert!(step(&config, 100.0, 0.1, 2).is_empty());
        assert!(step(&config, 110.0, 0.4, 0).is_empty());
        config.weather.set(true);
        // The second one isn't called once `weather_repeat` has passed since the first
        assert!(step(&config, 120.0, 0.4, 0).is_empty());
        assert!(step(&config, 165.0, 0.4, 0).is_empty());
        // New changes are
        assert_eq!(step(&config, 166.0, 0.0, 0), ["rain stopped", "track dry"]);
    }

    #[test]
    fn silent_weather_changes_do_not_hold_back_new_ones() {
        let mut config = SpotterConfig::default();
        config.weather.set(false);
        let mut logic = Logic::default();
        let mut step = |cfg: &SpotterConfig, t: f64, rain: f64, wet_wheels: usize| {
            let s = Scoring {
                session_type: Some("race".into()),
                phase: Some("green".into()),
                rain: Some(rain),
                wetness: Some(0.0),
                ..Scoring::default()
            };
            let w = Wheels {
                wet: wet_wheels,
                ..Wheels::default()
            };
            texts(logic.update(cfg, &player(t), &[], &w, Some(&s)))
        };
        assert!(step(&config, 0.0, 0.0, 0).is_empty());
        assert!(step(&config, 100.0, 0.1, 2).is_empty());
        assert!(step(&config, 105.0, 0.1, 0).is_empty());
        config.weather.set(true);
        assert_eq!(step(&config, 110.0, 0.4, 0), ["rain getting heavier"]);
        assert_eq!(step(&config, 120.0, 0.4, 2), ["wet patch"]);
    }

    #[test]
    fn warm_skips_disabled_traffic_and_race_start_phrases() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let config = runtime
            .block_on(Config::new(dir.path().join("config.json")))
            .unwrap();
        let mut synth = Synthesizer::new(runtime.handle(), &config.get());
        let lang = arrstr!("en");

        // traffic = false, race_starts = true -> only "green, green, green"
        config.update(|raw| {
            raw.spotter.traffic.set(false);
            raw.spotter.race_starts.set(true);
        });
        let mut spotter = Spotter::new();
        spotter.warm(runtime.handle(), &config, &mut synth, lang);
        let words: Vec<_> = spotter.warming.iter().map(|(k, _)| k.words.as_str()).collect();
        assert_eq!(words, ["green, green, green"]);

        // traffic = true, race_starts = false -> only the 6 traffic phrases
        config.update(|raw| {
            raw.spotter.traffic.set(true);
            raw.spotter.race_starts.set(false);
        });
        let mut spotter = Spotter::new();
        spotter.warm(runtime.handle(), &config, &mut synth, lang);
        let words: Vec<_> = spotter.warming.iter().map(|(k, _)| k.words.as_str()).collect();
        assert_eq!(
            words,
            [
                "car left",
                "car right",
                "three wide",
                "clear left",
                "clear right",
                "clear all round",
            ]
        );

        // Both false -> nothing queued
        config.update(|raw| {
            raw.spotter.traffic.set(false);
            raw.spotter.race_starts.set(false);
        });
        let mut spotter = Spotter::new();
        spotter.warm(runtime.handle(), &config, &mut synth, lang);
        assert!(spotter.warming.is_empty());
    }

    #[test]
    fn suppressed_lap_invalidation_carrying_over_does_not_say_next_lap() {
        let mut config = SpotterConfig::default();
        config.lap_invalidated.set(false);
        let mut logic = Logic::default();
        let mut step = |cfg: &SpotterConfig, t: f64, laps: i64, invalidated: bool| {
            let s = Scoring {
                session_type: Some("practice".into()),
                phase: Some("green".into()),
                laps_completed: Some(laps),
                lap_time_counts: Some(true),
                finish_status: Some("none".into()),
                ..Scoring::default()
            };
            let mut p = player(t);
            p.lap_invalidated = invalidated;
            texts(logic.update(cfg, &p, &[], &Wheels::default(), Some(&s)))
        };

        // Lap 1 invalidated while toggle is off -> suppressed, no call
        assert!(step(&config, 0.0, 0, false).is_empty());
        assert!(step(&config, 10.0, 1, false).is_empty());
        assert!(step(&config, 50.0, 1, true).is_empty());

        // Toggle re-enabled before crossing the line; cut carries over into lap 2.
        // Lap 1 was never announced, so lap 2 says "lap invalidated" (not "next lap invalidated")
        // and lap 1 is not called late.
        config.lap_invalidated.set(true);
        assert!(step(&config, 110.0, 2, false).is_empty());
        assert!(step(&config, 110.2, 2, true).is_empty());
        assert_eq!(step(&config, 114.0, 2, true), ["lap invalidated"]);

        // Now lap 2 WAS announced: carrying over into lap 3 says "next lap invalidated".
        assert!(step(&config, 210.0, 3, false).is_empty());
        assert!(step(&config, 210.2, 3, true).is_empty());
        assert_eq!(step(&config, 214.0, 3, true), ["next lap invalidated"]);
    }

    /// Prints every call the spotter makes over a recording (`EVAL_DB`), e.g. my-engineer's race
    /// fixture, which ends with a lapped car alongside on the right.
    #[test]
    #[ignore]
    fn replays_a_recording() {
        let db = PathBuf::from(std::env::var("EVAL_DB").expect("EVAL_DB isn't set"));
        let calls = replay(&db, &SpotterConfig::default()).unwrap();
        for call in &calls {
            println!(
                "{:>8.1} {}{}",
                call.session_time,
                call.words(arrstr!("en")),
                if call.urgent { " (urgent)" } else { "" }
            );
        }
    }

    /// Times polls at the end of a real recording, with a new row of the player's and without.
    #[test]
    #[ignore = "benchmark on BONO_BENCH_DB, for release builds"]
    fn bench_spotter_on_recording() {
        let db = PathBuf::from(std::env::var("BONO_BENCH_DB").expect("BONO_BENCH_DB isn't set"));
        let conn = open(&db).unwrap();
        let config = SpotterConfig::default();
        let (mut logic, mut sizes) = (Logic::default(), Sizes::default());
        let (mut last_id, mut seen_epoch) = (None, None);
        for (what, polls, new_row) in [
            ("spotter, first poll", 1, true),
            ("spotter, 100 polls", 100, true),
            ("spotter, 100 polls without a new row", 100, false),
        ] {
            let started = Instant::now();
            for _ in 0..polls {
                if new_row {
                    last_id = None;
                }
                poll(
                    &conn,
                    &mut logic,
                    &mut sizes,
                    &config,
                    5,
                    &mut last_id,
                    &mut seen_epoch,
                )
                .unwrap();
            }
            println!("{what}: {:.2} ms", started.elapsed().as_secs_f64() * 1000.0);
        }
    }
}
