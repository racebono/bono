use crate::{
    app::topbar::{
        SETUP_COLOR,
        audio::{
            ModelFiles, RecordingStream, SetupItem, SetupState, app_language,
            engine::{self, Engine, Note, Used, Why},
            parakeet::{self, Parakeet},
            sensevoice::{self, SenseVoice, Transcript},
        },
        engineer::heard_language_combo,
        section_header, size_text,
    },
    button::ConfigButton,
    config::{ArrayStr, Config, RawConfig},
    engineer::{Heard, NotListening},
    error, language,
    task::{JoinHandle, MaybeDone, spawn, spawn_blocking},
};
use bono_i18n::t;
use camino::{Utf8Path, Utf8PathBuf};
use egui::Widget;
use sdl3::{
    audio::{AudioFormat, AudioRecordingCallback, AudioSpec, AudioStream},
    event::{Event, WindowEvent},
    get_error,
    joystick::JoystickId,
    sys::audio::{SDL_AudioStream, SDL_GetAudioStreamAvailable, SDL_GetAudioStreamData},
};
use std::{
    ffi::c_int,
    mem::MaybeUninit,
    num::{NonZero, NonZeroUsize},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::runtime::Handle;

pub const RECORDING_SPEC: AudioSpec = AudioSpec {
    freq: Some(16000),
    channels: Some(1),
    format: Some(AudioFormat::f32_sys()),
};

/// How long a toggled microphone stays open before the pilot is taken to have [forgotten] it.
const TALK_LIMIT: Duration = Duration::from_secs(60);

/// Hears the pilot with Parakeet v3 or SenseVoiceSmall (see [`engine`]).
pub struct Stt {
    /// Loaded engine, shared with transcription workers and only freed on one.
    ctx: Option<MaybeDone<Option<Arc<LoadedModel>>>>,
    /// Which engine `ctx` was loaded (or is loading) for.
    loaded: Option<Engine>,
    /// The setup guide asked for this engine's model: downloaded and loaded once on disk.
    setup: Option<Engine>,
    /// Setup's download was started: one that fails isn't started again until asked for again.
    setup_started: bool,
    stream: Option<SttStream>,
    /// When the recording started.
    talk_started: Instant,
    /// The joystick whose talk button started the recording: unplugging it means the release
    /// never comes.
    talk_joystick: Option<JoystickId>,
    /// The [talk settings](talk_settings) the recording started with.
    talk_settings: (Option<ConfigButton>, bool),
    threads: NonZeroUsize,
    client: reqwest::Client,
    files: ModelFiles,
    parakeet: parakeet::Files,
    sensevoice: sensevoice::Files,
    /// Whether any STT download was active on the previous poll (to trigger an immediate disk refresh).
    had_active_download: bool,
    /// Whether any STT deletion task was running on the previous poll (to settle post-delete immediately).
    had_running_deletion: bool,
}

impl Stt {
    pub fn new(
        pref_path: &Arc<Utf8Path>,
        client: reqwest::Client,
        threads: Option<NonZeroUsize>,
        files: ModelFiles,
    ) -> Self {
        // Half the logical cores so CPU inference leaves plenty of headroom for the simulator.
        let threads = threads
            .or_else(|| NonZeroUsize::new(std::thread::available_parallelism().ok()?.get() / 2))
            .unwrap_or(NonZeroUsize::MIN);

        Self {
            ctx: None,
            loaded: None,
            setup: None,
            setup_started: false,
            stream: None,
            talk_started: Instant::now(),
            talk_joystick: None,
            talk_settings: (None, false),
            threads,
            client,
            files,
            parakeet: parakeet::Files::new(pref_path),
            sensevoice: sensevoice::Files::new(pref_path),
            had_active_download: false,
            had_running_deletion: false,
        }
    }

    /// Renders the inline Speech Recognition card for `Settings → Speech & Voices`.
    pub fn update_panel(
        &mut self,
        rt: &Handle,
        config: &mut Config,
        ui: &mut egui::Ui,
        getting: &[ArrayStr<2>],
    ) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_header(ui, t!("speech.section_recognition"));
            ui.add_space(2.0);
            self.note(rt, config, ui, getting);
        });
    }

    /// Conflicting languages when `Why::NeedsHeardLanguage` is active (`heard_language == None`
    /// with an incompatible mix of installed or currently-downloading voices).
    pub fn heard_language_conflict(
        &self,
        config: &RawConfig,
        getting: &[ArrayStr<2>],
    ) -> Option<Vec<ArrayStr<2>>> {
        if config.heard_language().is_some() {
            return None;
        }
        match self.wanted(config, getting).1 {
            Why::NeedsHeardLanguage(langs) => Some(langs),
            Why::Known(_) => None,
        }
    }

    /// What engine is active or needed, why, and download / cleanup controls.
    fn note(
        &mut self,
        rt: &Handle,
        config: &mut Config,
        ui: &mut egui::Ui,
        getting: &[ArrayStr<2>],
    ) {
        let wanted = self.wanted(&config.get(), getting);
        let active_engine = self.engine();
        let failed = self.failed();
        let wanted_engine = wanted.0;

        match engine::note(wanted, active_engine, failed) {
            Note::Using(engine, why) => {
                ui.strong(t!("audio.stt_using", engine = engine_name(engine)));
                why_text(ui, engine, &why, config);
            }
            Note::Missing { wanted, used, why } => {
                match used {
                    Some(used) => warning(ui, t!("audio.stt_still", engine = engine_name(used))),
                    None => warning(ui, t!("audio.stt_none").into()),
                }
                why_text(ui, wanted, &why, config);
                self.download_control(ui, wanted);
            }
            Note::Failed(engine) => {
                warning(ui, t!("audio.stt_failed", engine = engine_name(engine)));
                if ui.button(t!("onboarding.retry")).clicked() {
                    self.load_engine(engine);
                }
                if engine != wanted_engine {
                    self.download_control(ui, wanted_engine);
                }
            }
        }

        ui.weak(engine_credit(wanted_engine));

        // Let users delete any downloaded engine that isn't currently active (or that failed).
        let deletable = [Engine::Parakeet, Engine::SenseVoice]
            .into_iter()
            .filter(|&engine| self.deletable(rt, engine))
            .collect::<Vec<_>>();
        if !deletable.is_empty() {
            ui.separator();
            for engine in deletable {
                let in_use = active_engine == Some(engine) && !failed;
                ui.horizontal(|ui| {
                    ui.label(engine_name(engine));
                    ui.weak(size_text(engine_size(engine)));
                    if delete_button(ui, engine_size(engine), in_use) {
                        if self.loaded == Some(engine) {
                            drop_in_background(self.ctx.take());
                            self.loaded = None;
                        }
                        if self.setup == Some(engine) {
                            self.setup = None;
                        }
                        match engine {
                            Engine::Parakeet => self.parakeet.delete(),
                            Engine::SenseVoice => self.sensevoice.delete(),
                        }
                    }
                });
            }
        }
    }

    /// Whether the menu offers to delete `engine`'s model: also what an unfinished download left.
    fn deletable(&mut self, rt: &Handle, engine: Engine) -> bool {
        let files = &self.files;
        let found = |path: &Utf8PathBuf| files.checked(path) == Some(true);
        let (shown, progress, any) = match engine {
            Engine::Parakeet => (
                self.parakeet.shown_on_disk(rt, files),
                self.parakeet.progress(),
                self.parakeet.paths().iter().any(found),
            ),
            Engine::SenseVoice => (
                self.sensevoice.shown_on_disk(rt, files),
                self.sensevoice.progress(),
                self.sensevoice.paths().iter().any(found),
            ),
        };
        shown.is_some() && progress.is_none() && any
    }

    fn download_control(&mut self, ui: &mut egui::Ui, engine: Engine) {
        let progress = match engine {
            Engine::Parakeet => self.parakeet.progress(),
            Engine::SenseVoice => self.sensevoice.progress(),
        };
        if let Some(progress) = progress {
            egui::ProgressBar::new(progress as f32)
                .show_percentage()
                .ui(ui);
        } else if self.on_disk(engine) != Some(false) {
            // Not checked yet, or about to be loaded: it may be there
            ui.spinner();
        } else {
            let label = t!(
                "audio.stt_download",
                size = size_text(engine_size(engine))
            );
            if ui.button(label).clicked() {
                match engine {
                    Engine::Parakeet => self.parakeet.start_download(&self.client, &self.files),
                    Engine::SenseVoice => {
                        self.sensevoice.start_download(&self.client, &self.files)
                    }
                }
            }
        }
    }

    pub fn event(
        &mut self,
        rt: &Handle,
        event: &Event,
        config: &Config,
        device: Option<&sdl3::audio::AudioDevice>,
    ) -> Result<JoinHandle<anyhow::Result<Heard>>, bool> {
        let (button, toggle) = talk_settings(config);
        match talk(button.as_ref(), event, self.talking(), toggle) {
            // Judged by settings changed since it started: the change discards it (see `unwanted`)
            Talk::Begin if self.recording() => Err(false),
            Talk::Begin => {
                self.talk_settings = (button, toggle);
                self.talk_started = Instant::now();
                self.talk_joystick = match *event {
                    Event::JoyButtonDown { which, .. } => Some(which),
                    _ => None,
                };
                self.begin(rt, device)
            }
            Talk::Finish => self.finish(config),
            Talk::Ignore => Err(false),
        }
    }

    /// Discard an interrupted recording instead of transcribing silence or partial speech.
    pub fn cancel_recording(&mut self) {
        self.stream = None;
    }

    /// Whether `event` ends the recording, so it must reach [`Self::event`] even when the UI used
    /// it (a text field with focus takes the talk key's release).
    pub fn ends_recording(&self, config: &Config, event: &Event) -> bool {
        let (button, toggle) = talk_settings(config);
        talk(button.as_ref(), event, self.talking(), toggle) == Talk::Finish
    }

    /// What [`talk`] needs to know of the recording: whether there's one, and who started it.
    fn talking(&self) -> Option<Option<JoystickId>> {
        self.recording().then_some(self.talk_joystick)
    }

    /// Advances an in-flight model load and schedules a one-time background warmup when it
    /// finishes.
    fn update_ctx(&mut self, rt: &Handle) -> Option<Option<&Option<Arc<LoadedModel>>>> {
        update_and_warm_up(&mut self.ctx, rt, LoadedModel::warm_up)
    }

    /// Whether the model used is loaded, and can listen.
    pub fn ready(&mut self, rt: &Handle) -> bool {
        matches!(self.update_ctx(rt), Some(Some(Some(_))))
    }

    /// The microphone is open, from the talk button's press until its release (or next press).
    #[inline]
    pub fn recording(&self) -> bool {
        self.stream.is_some()
    }

    /// Whether the last recording was made with the talk button pressed to stop talking, rather
    /// than held.
    pub fn toggled(&self) -> bool {
        self.talk_settings.1
    }

    /// Whether the recording is to be thrown away: what would have ended it may not any more (the
    /// talk button, or how it's used, changed), or the pilot seems to have left it open.
    pub fn unwanted(&self, config: &Config) -> bool {
        if !self.recording() {
            return false;
        }
        if self.talk_settings != talk_settings(config) {
            log::info!("The talk button changed while talking: what was recorded is discarded");
            return true;
        }
        let (_, toggle) = self.talk_settings;
        let forgotten = forgotten(toggle, self.talk_started.elapsed());
        if forgotten {
            log::info!("The microphone was left open: what it recorded is discarded");
        }
        forgotten
    }

    /// Opens the microphone. When it can't be, what's heard right away says why.
    fn begin(
        &mut self,
        rt: &Handle,
        device: Option<&sdl3::audio::AudioDevice>,
    ) -> Result<JoinHandle<anyhow::Result<Heard>>, bool> {
        if self.stream.is_some() {
            return Err(false);
        }

        let heard = |heard| Ok(spawn(std::future::ready(heard)));
        let not_listening = |why| heard(Ok(Heard::NotListening(why)));
        let Some(device) = device else {
            return not_listening(NotListening::NoMicrophone);
        };
        let ctx = match self.update_ctx(rt) {
            Some(Some(Some(ctx))) => ctx.clone(),
            Some(None) => return not_listening(NotListening::Loading),
            Some(Some(None)) | None => return not_listening(NotListening::NoModel),
        };

        let f = || {
            let (send, recv) = oneshot::channel();
            let stream = RecordingStream::new(device.open_recording_stream_with_callback(
                &RECORDING_SPEC,
                Recorder {
                    send: Some(send),
                    samples: Ok(Vec::new()),
                    remaining_buf: [0; 3],
                    remaining_count: 0,
                },
            )?);
            stream.resume()?;
            log::debug!("Started microphone recording");

            Ok::<_, anyhow::Error>(SttStream {
                recv,
                session: PendingSession(DropInBackground::new(ctx)),
                stream,
            })
        };

        match f() {
            Ok(stream) => {
                self.stream = Some(stream);
                Err(true)
            }
            Err(e) => heard(Err(e.context(t!("error.recording")))),
        }
    }

    fn finish(&mut self, config: &Config) -> Result<JoinHandle<anyhow::Result<Heard>>, bool> {
        let Some(stream) = self.stream.take() else {
            return Err(false);
        };
        log::debug!("Finishing microphone recording");
        Ok(stream.finish(config.clone()))
    }

    /// Called every frame: loads the engine to use once it changes, and downloads the engine
    /// requested by the setup guide. `getting`: the languages whose voice is being set up.
    pub fn poll(&mut self, rt: &Handle, config: &Config, getting: &[ArrayStr<2>]) {
        // Settle deletions on both engines so closing the menu doesn't leave them pending.
        self.parakeet.shown_on_disk(rt, &self.files);
        self.sensevoice.shown_on_disk(rt, &self.files);
        let any_downloading =
            self.parakeet.progress().is_some() || self.sensevoice.progress().is_some();
        let any_running_deletion =
            self.parakeet.deletion_running() || self.sensevoice.deletion_running();
        if (self.had_active_download && !any_downloading)
            || (self.had_running_deletion && !any_running_deletion)
        {
            self.files.refresh();
        }
        self.had_active_download = any_downloading;
        self.had_running_deletion = any_running_deletion;

        let deleting = self.parakeet.deleting() || self.sensevoice.deleting();
        let target = self.target(&config.get(), getting).filter(|_| !deleting);
        if let Some(target) = target
            && target != self.loaded
        {
            match target {
                Some(engine) => self.load_engine(engine),
                None => {
                    drop_in_background(self.ctx.take());
                    self.loaded = None;
                }
            }
        }
        // Settle after engine switches so a load discarded on this tick never schedules warmup
        self.update_ctx(rt);

        let Some(wanted) = self.setup else {
            return;
        };
        let start = !self.setup_started;
        let on_disk = self.on_disk(wanted);
        match on_disk {
            Some(true) => self.setup = None,
            Some(false) if start => {
                match wanted {
                    Engine::Parakeet => self.parakeet.start_download(&self.client, &self.files),
                    Engine::SenseVoice => {
                        self.sensevoice.start_download(&self.client, &self.files)
                    }
                }
                self.setup_started = true;
            }
            Some(false) | None => {}
        }
    }

    /// Downloads `engine`'s model (again, if it failed).
    pub fn setup(&mut self, engine: Engine) {
        // Another engine than the one asked for before: that one's download isn't wanted now
        if let Some(before) = self.setup.filter(|&before| before != engine) {
            match before {
                Engine::Parakeet => self.parakeet.stop_downloads(),
                Engine::SenseVoice => self.sensevoice.stop_downloads(),
            }
        }
        self.setup = Some(engine);
        self.setup_started = false;
        // One that couldn't be loaded is forgotten: `poll` loads what's wanted now, it too if it is
        if self.failed() {
            drop_in_background(self.ctx.take());
            self.loaded = None;
        }
    }

    /// The engine whose model setup is getting.
    pub fn setting_up(&self) -> Option<Engine> {
        self.setup
    }

    /// The model of `engine`, as the setup guide shows it.
    pub fn setup_item(&mut self, engine: Engine) -> SetupItem {
        let used = self.loaded == Some(engine);
        let on_disk = self.on_disk(engine);
        let (progress, download_failed) = match engine {
            Engine::Parakeet => (self.parakeet.progress(), self.parakeet.failed()),
            Engine::SenseVoice => (self.sensevoice.progress(), self.sensevoice.failed()),
        };
        let state = match (on_disk, progress) {
            (Some(true), _) if used && self.failed() => SetupState::LoadFailed,
            (Some(true), _) if used && self.loading() => SetupState::Loading,
            (Some(true), _) => SetupState::Ready,
            (_, Some(progress)) => SetupState::Downloading(progress),
            _ if download_failed => SetupState::Failed,
            _ => SetupState::Missing,
        };
        SetupItem::Found {
            name: engine_name(engine).to_owned(),
            size: Some(engine_size(engine)),
            state,
        }
    }

    /// What engine is wanted now, and why. `getting`: the languages whose voice is being set up,
    /// which count as having one.
    pub fn wanted(&self, config: &RawConfig, getting: &[ArrayStr<2>]) -> (Engine, Why) {
        let voices = voices(config, getting);
        engine::wanted(*config.heard_language(), &voices, app_language(config.locale()))
    }

    /// Whether the wanted engine is missing on disk, or the loaded engine failed to load.
    pub fn missing(&self, config: &RawConfig, getting: &[ArrayStr<2>]) -> bool {
        self.failed() || self.on_disk(self.wanted(config, getting).0) == Some(false)
    }

    fn on_disk(&self, engine: Engine) -> Option<bool> {
        match engine {
            Engine::Parakeet => self.parakeet.on_disk(&self.files),
            Engine::SenseVoice => self.sensevoice.on_disk(&self.files),
        }
    }

    /// The engine to load: `Some(None)` for none, and `None` while that isn't known yet (what's
    /// loaded stays).
    fn target(&self, config: &RawConfig, getting: &[ArrayStr<2>]) -> Option<Option<Engine>> {
        let used = engine::used(
            self.wanted(config, getting).0,
            self.parakeet.on_disk(&self.files),
            self.sensevoice.on_disk(&self.files),
        );
        match used {
            Used::Engine(engine) => Some(Some(engine)),
            Used::Nothing => Some(None),
            Used::Wait => None,
        }
    }

    pub fn failed(&self) -> bool {
        matches!(self.ctx, Some(MaybeDone::Done(None)))
    }

    /// Whether a model is still being deleted.
    pub fn deleting(&self) -> bool {
        self.parakeet.deletion_running() || self.sensevoice.deletion_running()
    }

    /// The engine in use: `None` if nothing is.
    pub fn engine(&self) -> Option<Engine> {
        self.loaded
    }

    /// Whether an STT model load, download, deletion, or unstarted setup is in flight.
    /// Failed setup downloads (`setup_started == true` with no active download) do not count.
    pub fn has_pending_work(&self) -> bool {
        self.loading()
            || (self.setup.is_some() && !self.setup_started)
            || self.parakeet.deleting()
            || self.sensevoice.deleting()
            || self.parakeet.progress().is_some()
            || self.sensevoice.progress().is_some()
    }

    fn loading(&self) -> bool {
        matches!(self.ctx, Some(MaybeDone::Task(_)))
    }

    fn load_engine(&mut self, engine: Engine) {
        self.loaded = Some(engine);
        drop_in_background(self.ctx.take());
        let threads = self.threads;
        match engine {
            Engine::Parakeet => {
                let dir = self.parakeet.folder().to_owned();
                self.ctx = Some(MaybeDone::spawn_blocking(move || {
                    match Parakeet::load(&dir, threads) {
                        Ok(parakeet) => {
                            log::info!("Loaded {dir} for speech to text");
                            Some(Arc::new(LoadedModel::new(LoadedEngine::Parakeet(parakeet))))
                        }
                        Err(e) => {
                            error(t!("error.stt_model"), format!("{e:#}"));
                            None
                        }
                    }
                }));
            }
            Engine::SenseVoice => {
                let dir = self.sensevoice.folder().to_owned();
                self.ctx = Some(MaybeDone::spawn_blocking(move || {
                    match SenseVoice::load(&dir, threads) {
                        Ok(sensevoice) => {
                            log::info!("Loaded {dir} for speech to text");
                            Some(Arc::new(LoadedModel::new(LoadedEngine::SenseVoice(
                                sensevoice,
                            ))))
                        }
                        Err(e) => {
                            error(t!("error.stt_model"), format!("{e:#}"));
                            None
                        }
                    }
                }));
            }
        }
    }
}

impl Drop for Stt {
    fn drop(&mut self) {
        drop_in_background(self.ctx.take());
    }
}

/// The languages with a voice, and those `getting` one (being set up), which count as having one.
fn voices(config: &RawConfig, getting: &[ArrayStr<2>]) -> Vec<ArrayStr<2>> {
    let mut voices = config.voices().keys().copied().collect::<Vec<_>>();
    for &lang in getting {
        if !voices.contains(&lang) {
            voices.push(lang);
        }
    }
    voices
}

fn engine_name(engine: Engine) -> &'static str {
    match engine {
        Engine::Parakeet => parakeet::NAME,
        Engine::SenseVoice => sensevoice::NAME,
    }
}

fn engine_size(engine: Engine) -> u64 {
    match engine {
        Engine::Parakeet => parakeet::SIZE,
        Engine::SenseVoice => sensevoice::SIZE,
    }
}

fn engine_credit(engine: Engine) -> &'static str {
    match engine {
        Engine::Parakeet => t!("audio.stt_credit"),
        Engine::SenseVoice => t!("audio.stt_credit_sensevoice"),
    }
}

fn language_names(langs: &[ArrayStr<2>]) -> String {
    langs
        .iter()
        .map(|&lang| language::ui_name(lang))
        .collect::<Vec<_>>()
        .join(", ")
}

fn why_text(ui: &mut egui::Ui, engine: Engine, why: &Why, config: &mut Config) {
    match why {
        Why::Known(langs) => {
            ui.label(t!(
                "audio.stt_listening",
                engine = engine_name(engine),
                languages = language_names(langs)
            ));
        }
        Why::NeedsHeardLanguage(langs) => {
            warning(
                ui,
                t!(
                    "speech.stt_needs_heard_language",
                    languages = language_names(langs)
                ),
            );
            heard_language_combo(ui, "stt_inline_heard_language", config);
        }
    }
}

fn warning(ui: &mut egui::Ui, text: String) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(egui_phosphor::bold::WARNING).color(SETUP_COLOR));
        ui.label(text);
    });
}

fn delete_button(ui: &mut egui::Ui, size: u64, used: bool) -> bool {
    ui.add_enabled(!used, egui::Button::new(egui_phosphor::bold::TRASH))
        .on_hover_text(t!("audio.delete", size = size_text(size)))
        .on_disabled_hover_text(t!("audio.delete_in_use"))
        .clicked()
}

/// What an event does to the talk button's recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Talk {
    Begin,
    Finish,
    Ignore,
}

/// The talk button, and whether it's pressed again to stop talking rather than held.
fn talk_settings(config: &Config) -> (Option<ConfigButton>, bool) {
    let config = config.get();
    (config.talk_button().clone(), *config.talk_toggle())
}

/// `recording` is `None` without a recording, or the joystick that started it. `toggle` is whether
/// the button is pressed again to stop talking rather than held.
fn talk(
    button: Option<&ConfigButton>,
    event: &Event,
    recording: Option<Option<JoystickId>>,
    toggle: bool,
) -> Talk {
    let Some(button) = button else {
        return Talk::Ignore;
    };
    // The key held down repeats, but it's still the one press
    if button.pressed(event) {
        return match toggle && recording.is_some() {
            true => Talk::Finish,
            false => Talk::Begin,
        };
    }
    let Some(joystick) = recording else {
        return Talk::Ignore;
    };
    if !toggle && button.released(event) {
        return Talk::Finish;
    }
    // A key's events go to whichever window has focus, so once Bono loses it the one that ends the
    // recording may never come. Joysticks are heard in the background, so theirs still will
    if matches!(button, ConfigButton::Key(_))
        && matches!(
            event,
            Event::Window {
                win_event: WindowEvent::FocusLost,
                ..
            }
        )
    {
        return Talk::Finish;
    }
    // An unplugged joystick never sends its button's events
    if let Event::JoyDeviceRemoved { which, .. } = *event
        && joystick == Some(which)
    {
        return Talk::Finish;
    }
    Talk::Ignore
}

/// Whether a recording this long was left open: only a toggled one can be, as a held one ends once
/// the button is let go.
fn forgotten(toggle: bool, recorded: Duration) -> bool {
    toggle && recorded >= TALK_LIMIT
}

struct SttStream {
    recv: oneshot::Receiver<anyhow::Result<Vec<f32>>>,
    session: PendingSession,
    stream: RecordingStream<Recorder>,
}

impl SttStream {
    fn finish(self, config: Config) -> JoinHandle<anyhow::Result<Heard>> {
        self.session.finish(self.recv, self.stream, config)
    }
}

/// Frees `T` on a worker so large ONNX sessions aren't dropped on the UI thread.
fn drop_in_background<T: Send + 'static>(value: T) {
    if let Ok(rt) = Handle::try_current() {
        // Not this crate's `spawn_blocking`: its handle aborts the task once dropped
        rt.spawn_blocking(move || drop(value));
    }
}

/// Owns `T`, and frees it with [`drop_in_background`] unless taken back.
struct DropInBackground<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> DropInBackground<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }

    fn as_ref(&self) -> &T {
        self.0.as_ref().expect("taken only once")
    }

    fn into_inner(mut self) -> T {
        self.0.take().expect("taken only once")
    }
}

impl<T: Send + 'static> Drop for DropInBackground<T> {
    fn drop(&mut self) {
        drop_in_background(self.0.take());
    }
}

/// Warms `model` up on a worker while it's still alive (not replaced before warmup starts).
///
/// Not part of loading, as questions are refused until that's done.
fn schedule_warm_up<T: Send + Sync + 'static>(
    rt: &Handle,
    model: std::sync::Weak<T>,
    warm_up: impl FnOnce(&T) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    rt.spawn_blocking(move || {
        if let Some(model) = model.upgrade() {
            warm_up(&model);
        }
    })
}

/// Advances `ctx`, scheduling `warm_up` on a worker once when a load settles to `Some(model)`.
///
/// Replaced or dropped loads never settle here, so they never schedule warmup.
fn update_and_warm_up<'a, T: Send + Sync + 'static>(
    ctx: &'a mut Option<MaybeDone<Option<Arc<T>>>>,
    rt: &Handle,
    warm_up: impl FnOnce(&T) + Send + 'static,
) -> Option<Option<&'a Option<Arc<T>>>> {
    let slot = ctx.as_mut()?;
    let was_loading = matches!(slot, MaybeDone::Task(_));
    let done = slot.update(rt).map(|done| &*done);
    if was_loading
        && let Some(Some(model)) = done
    {
        schedule_warm_up(rt, Arc::downgrade(model), warm_up);
    }
    Some(done)
}

/// Runs `warm_up` serialized on `turn` unless inference or warmup has already run (`warmed`),
/// logging timing and swallowing errors so a failed warmup does not break a loaded model.
fn run_warm_up(
    turn: &Mutex<()>,
    warmed: &AtomicBool,
    engine: Engine,
    warm_up: impl FnOnce() -> anyhow::Result<()>,
) {
    let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
    if warmed.swap(true, Ordering::Relaxed) {
        return;
    }
    let start = Instant::now();
    match warm_up() {
        Ok(()) => log::debug!(
            "Warmed up {} for speech to text in {:?}",
            engine_name(engine),
            start.elapsed()
        ),
        Err(e) => log::warn!(
            "Unable to warm up {} for speech to text: {e:#}",
            engine_name(engine)
        ),
    }
}

/// One loaded model generation, kept by the recordings that started with it.
struct LoadedModel {
    engine: LoadedEngine,
    /// The last recording finished: earlier ones still waiting aren't heard.
    latest: AtomicU64,
    /// Held while a recording or warmup runs inference: the others wait for their turn.
    turn: Mutex<()>,
    /// Whether inference or warmup has already run on this model (synchronized by `turn`).
    warmed: AtomicBool,
}

impl LoadedModel {
    fn new(engine: LoadedEngine) -> Self {
        Self {
            engine,
            latest: AtomicU64::new(0),
            turn: Mutex::new(()),
            warmed: AtomicBool::new(false),
        }
    }

    /// Runs a silent transcription so cold-start ONNX initialization happens before the first
    /// question.
    fn warm_up(&self) {
        run_warm_up(&self.turn, &self.warmed, self.engine.kind(), || {
            match &self.engine {
                LoadedEngine::Parakeet(parakeet) => parakeet.warm_up(),
                LoadedEngine::SenseVoice(sensevoice) => sensevoice.warm_up(),
            }
        });
    }
}

enum LoadedEngine {
    Parakeet(Parakeet),
    SenseVoice(SenseVoice),
}

impl LoadedEngine {
    fn kind(&self) -> Engine {
        match self {
            Self::Parakeet(_) => Engine::Parakeet,
            Self::SenseVoice(_) => Engine::SenseVoice,
        }
    }
}

/// A recording retains its model generation, including when settings or the engine change
/// mid-recording.
struct PendingSession(DropInBackground<Arc<LoadedModel>>);

impl PendingSession {
    fn finish(
        self,
        recv: oneshot::Receiver<anyhow::Result<Vec<f32>>>,
        mut stream: RecordingStream<Recorder>,
        config: Config,
    ) -> JoinHandle<anyhow::Result<Heard>> {
        let released = Instant::now();
        // Supersede queued workers even if capture shutdown below fails.
        let ticket = self
            .0
            .as_ref()
            .latest
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        // Blocks the UI thread, briefly: sdl3's stream can't be sent to another thread (it holds
        // the `!Send` `AudioSubsystem`), and the callback must be done with before it's freed.
        // Pausing, flushing and locking each wait for at most one callback call; draining copies
        // what arrived since the last one (a device buffer, milliseconds of audio). The
        // transcription, the slow part, runs in the background.
        if let Err(e) = stream.pause() {
            return spawn(std::future::ready(Err(e.into())));
        }

        if let Err(e) = stream.flush() {
            return spawn(std::future::ready(Err(e.into())));
        }

        // The callback only runs when new data arrives, so read what `flush` released
        // (and anything else still queued) ourselves before the `Recorder` is dropped
        let raw = stream.raw();
        match stream.lock() {
            Some(mut recorder) => recorder.drain(raw),
            None => return spawn(std::future::ready(Err(get_error().into()))),
        }

        spawn_blocking(move || {
            let samples = recv.recv()??;
            self.0.into_inner().hear(&samples, &config, ticket, released)
        })
    }
}

impl LoadedModel {
    /// What was said in `samples`, the recording `ticket` (released at `released`). Blocks.
    fn hear(
        &self,
        samples: &[f32],
        config: &Config,
        ticket: u64,
        released: Instant,
    ) -> anyhow::Result<Heard> {
        let start = Instant::now();
        log::debug!("Sample count: {}", samples.len());
        if samples.len() < MIN_SAMPLES {
            return Ok(Heard::TooShort);
        }
        let (voices, heard_language, spoken_language) = {
            let config = config.get();
            let voices = config.voices().keys().copied().collect::<Vec<_>>();
            (
                voices,
                *config.heard_language(),
                config.engineer_reply_language(),
            )
        };

        if let Some(problem) =
            transcription_problem(self.engine.kind(), heard_language, &voices)
        {
            return Ok(problem);
        }
        if !voiced(samples) {
            log::debug!("Only silence on the radio");
            return Ok(Heard::Nothing);
        }
        // A newer recording may finish while this one waits, so that's checked afterwards
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if self.latest.load(Ordering::Relaxed) != ticket {
            return Ok(Heard::Nothing);
        }
        // A real inference is about to run, so a pending background warmup is no longer needed
        self.warmed.store(true, Ordering::Relaxed);

        let hint = only_language(heard_language, &voices);
        match &self.engine {
            LoadedEngine::Parakeet(parakeet) => {
                let text = speech(&parakeet.transcribe(samples)?);
                log::debug!("Speech to text took {:?} with Parakeet", start.elapsed());
                if text.is_empty() {
                    let (duration_s, rms, peak) = clip_diagnostics(samples);
                    if duration_s > 5.0 {
                        let voiced_s = voiced_duration_s(samples);
                        log::warn!(
                            "Parakeet returned empty transcript on long voiced clip: \
                             duration={duration_s:.2}s, voiced={voiced_s:.2}s, \
                             rms={rms:.5}, peak={peak:.4}"
                        );
                    }
                    Ok(Heard::Nothing)
                } else {
                    // Parakeet doesn't say which language it heard: it's only known if there's one
                    Ok(Heard::Question {
                        text,
                        lang: hint,
                        released,
                    })
                }
            }
            LoadedEngine::SenseVoice(sensevoice) => {
                let transcript = sensevoice.transcribe(samples, hint)?;
                log::debug!(
                    "Speech to text took {:?} with SenseVoiceSmall (lang: {:?})",
                    start.elapsed(),
                    transcript.lang
                );
                Ok(resolve_sensevoice_transcript(
                    transcript,
                    hint,
                    spoken_language,
                    &voices,
                    released,
                ))
            }
        }
    }
}

/// Resolves a SenseVoiceSmall [`Transcript`] into a [`Heard`] result.
fn resolve_sensevoice_transcript(
    transcript: Transcript,
    hint: Option<ArrayStr<2>>,
    spoken_language: Option<ArrayStr<2>>,
    voices: &[ArrayStr<2>],
    released: Instant,
) -> Heard {
    let text = speech(&transcript.text);
    if text.is_empty() {
        return Heard::Nothing;
    }
    if let Some(lang) = hint {
        return Heard::Question {
            text,
            lang: Some(lang),
            released,
        };
    }
    match transcript.lang {
        Some(lang) if spoken_language.is_some() || voices.contains(&lang) => Heard::Question {
            text,
            lang: Some(lang),
            released,
        },
        Some(lang) => Heard::Unvoiced { text, lang },
        None => Heard::Question {
            text,
            lang: None,
            released,
        },
    }
}

/// Less than this is too short to have said anything (0.3 s): the talk button was likely
/// pressed by accident.
const MIN_SAMPLES: usize = 16000 * 3 / 10;

/// What loudness is measured over (20 ms).
const FRAME: usize = 16000 / 50;

/// How loud (RMS) a frame must be to be more than silence: -50 dBFS.
const SILENCE: f32 = 0.003_162;

/// How long (0.1 s) a recording must be louder than [`SILENCE`] to be transcribed: a click of
/// the talk button isn't speech.
const MIN_VOICED: usize = 16000 / 10;

/// Returns `(duration_s, rms, peak)` for a 16 kHz mono audio buffer (around its mean to ignore DC
/// offset).
fn clip_diagnostics(samples: &[f32]) -> (f32, f32, f32) {
    let duration_s = samples.len() as f32 / 16_000.0;
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let n = samples.len() as f32;
    let mean = samples.iter().sum::<f32>() / n;
    let rms = (samples.iter().map(|s| (s - mean).powi(2)).sum::<f32>() / n).sqrt();
    let peak = samples
        .iter()
        .map(|s| (s - mean).abs())
        .fold(0.0_f32, f32::max);
    (duration_s, rms, peak)
}

fn frame_is_voiced(frame: &[f32]) -> bool {
    let len = frame.len() as f32;
    // Around its mean: some inputs record silence offset from zero
    let mean = frame.iter().sum::<f32>() / len;
    let power = frame.iter().map(|s| (s - mean).powi(2)).sum::<f32>() / len;
    power > SILENCE * SILENCE
}

fn voiced_duration_s(samples: &[f32]) -> f32 {
    let loud = samples
        .chunks_exact(FRAME)
        .filter(|frame| frame_is_voiced(frame))
        .count();
    (loud * FRAME) as f32 / 16_000.0
}

/// Whether `samples` are loud enough, for long enough, to have anything said in them.
fn voiced(samples: &[f32]) -> bool {
    let loud = samples
        .chunks_exact(FRAME)
        .filter(|frame| frame_is_voiced(frame))
        .count();
    loud * FRAME >= MIN_VOICED
}

/// Reject incompatible settings before inference starts.
fn transcription_problem(
    engine: Engine,
    heard_language: Option<ArrayStr<2>>,
    voices: &[ArrayStr<2>],
) -> Option<Heard> {
    if voices.is_empty() {
        return Some(Heard::NoVoice);
    }
    let unknown = match only_language(heard_language, voices) {
        Some(lang) => Some(lang),
        None if !voices.iter().any(|&lang| engine::engine_hears(engine, lang)) => {
            voices.first().copied()
        }
        None => None,
    };
    if let Some(lang) = unknown.filter(|&lang| !engine::engine_hears(engine, lang)) {
        return Some(Heard::UnsupportedLanguage(lang));
    }
    None
}

/// The language of everything said, if there's only one: the Heard language, or a lone voice's.
fn only_language(heard: Option<ArrayStr<2>>, voices: &[ArrayStr<2>]) -> Option<ArrayStr<2>> {
    heard.or(match voices {
        [only] => Some(*only),
        _ => None,
    })
}

/// `text` without non-speech bracketed annotations (`[BLANK_AUDIO]`, `(music)`, `♪`): empty if
/// there are no words left.
fn speech(text: &str) -> String {
    let mut speech = String::with_capacity(text.len());
    let mut closing = None;
    for c in text.chars() {
        match (closing, c) {
            (Some(close), c) => {
                if c == close {
                    closing = None;
                }
            }
            (None, '[') => closing = Some(']'),
            (None, '(') => closing = Some(')'),
            (None, '♩' | '♪' | '♫' | '♬') => {}
            (None, c) => speech.push(c),
        }
    }

    match speech.chars().any(char::is_alphanumeric) {
        true => speech.split_whitespace().collect::<Vec<_>>().join(" "),
        false => String::new(),
    }
}

struct Recorder {
    send: Option<oneshot::Sender<anyhow::Result<Vec<f32>>>>,
    samples: anyhow::Result<Vec<f32>>,
    remaining_buf: [u8; 3],
    remaining_count: usize,
}

impl Recorder {
    /// Reads everything the stream currently has available.
    fn drain(&mut self, stream: *mut SDL_AudioStream) {
        if self.send.as_ref().is_none_or(oneshot::Sender::is_closed) {
            self.send = None;
            self.samples = Ok(Vec::new());
            return;
        }

        let Ok(ref mut samples) = self.samples else {
            return;
        };

        if let Err(e) = Self::try_drain(
            stream,
            samples,
            &mut self.remaining_buf,
            &mut self.remaining_count,
        ) {
            self.samples = Err(e);
            self.send = None;
        }
    }

    fn try_drain(
        stream: *mut SDL_AudioStream,
        samples: &mut Vec<f32>,
        remaining_buf: &mut [u8; 3],
        remaining_count: &mut usize,
    ) -> anyhow::Result<()> {
        loop {
            let available = unsafe { SDL_GetAudioStreamAvailable(stream) };
            let Some(available) =
                NonZero::new(usize::try_from(available).map_err(|_| get_error())?)
            else {
                return Ok(());
            };

            if Self::try_read(stream, available, samples, remaining_buf, remaining_count)? == 0 {
                return Ok(());
            }
        }
    }

    /// Reads up to `available` bytes, returning how many were read.
    fn try_read(
        stream: *mut SDL_AudioStream,
        available: NonZero<usize>,
        samples: &mut Vec<f32>,
        remaining_buf: &mut [u8; 3],
        remaining_count: &mut usize,
    ) -> anyhow::Result<usize> {
        unsafe {
            samples.try_reserve(
                available
                    .get()
                    .div_ceil(4)
                    .unchecked_add((*remaining_count > 0) as usize),
            )?;

            let spare_bytes = std::slice::from_raw_parts_mut(
                samples
                    .spare_capacity_mut()
                    .as_mut_ptr()
                    .cast::<MaybeUninit<u8>>(),
                available.get().unchecked_add(*remaining_count),
            );

            let (pre, post) = spare_bytes.split_at_mut_unchecked(*remaining_count);
            pre.write_copy_of_slice(remaining_buf.get_unchecked(..*remaining_count));

            match usize::try_from(SDL_GetAudioStreamData(
                stream,
                post.as_mut_ptr().cast(),
                post.len() as c_int,
            )) {
                Ok(read) => {
                    let count = remaining_count.unchecked_add(read);
                    let (full, partial) = spare_bytes
                        .get_unchecked(..count)
                        .assume_init_ref()
                        .as_chunks::<4>();

                    let len = samples.len();
                    samples.set_len(len.unchecked_add(full.len()));

                    std::ptr::copy_nonoverlapping(
                        partial.as_ptr(),
                        remaining_buf.as_mut_ptr(),
                        partial.len(),
                    );
                    *remaining_count = partial.len();
                    Ok(read)
                }
                Err(_) => Err(get_error().into()),
            }
        }
    }
}

impl AudioRecordingCallback<f32> for Recorder {
    // `_available` is the number of bytes just added in the *device's* format (divided by
    // `size_of::<f32>()` by sdl3-rs), not what can be read in `RECORDING_SPEC`, so ask SDL instead
    fn callback(&mut self, stream: &mut AudioStream, _available: i32) {
        self.drain(stream.raw());
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let Some(send) = self.send.take() else { return };

        if self.remaining_count != 0 {
            log::warn!("Audio recording returned unexpected trailing bytes");
        }

        let _ = send.send(std::mem::replace(&mut self.samples, Ok(Vec::new())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrstr;
    use sdl3::keyboard::{Keycode, Mod, Scancode};

    const EN: ArrayStr<2> = arrstr!("en");
    const ES: ArrayStr<2> = arrstr!("es");
    const JA: ArrayStr<2> = arrstr!("ja");
    const KO: ArrayStr<2> = arrstr!("ko");
    const ZH: ArrayStr<2> = arrstr!("zh");

    fn key_down(code: Scancode) -> Event {
        Event::KeyDown {
            timestamp: 0,
            window_id: 0,
            keycode: Some(Keycode::Space),
            scancode: Some(code),
            keymod: Mod::NOMOD,
            repeat: false,
            which: 0,
            raw: 0,
        }
    }

    fn key_up(code: Scancode) -> Event {
        Event::KeyUp {
            timestamp: 0,
            window_id: 0,
            keycode: Some(Keycode::Space),
            scancode: Some(code),
            keymod: Mod::NOMOD,
            repeat: false,
            which: 0,
            raw: 0,
        }
    }

    #[test]
    fn hold_and_toggle_talk_button_behaviour() {
        let button = ConfigButton::Key(Scancode::Space);
        let down = key_down(Scancode::Space);
        let up = key_up(Scancode::Space);

        // Hold mode
        assert_eq!(talk(Some(&button), &down, None, false), Talk::Begin);
        assert_eq!(talk(Some(&button), &up, Some(None), false), Talk::Finish);
        assert_eq!(talk(Some(&button), &up, None, false), Talk::Ignore);

        // Toggle mode
        assert_eq!(talk(Some(&button), &down, None, true), Talk::Begin);
        assert_eq!(talk(Some(&button), &up, Some(None), true), Talk::Ignore);
        assert_eq!(talk(Some(&button), &down, Some(None), true), Talk::Finish);

        // Unplugging the joystick that started recording ends it
        let joy = ConfigButton::Joystick {
            guid: sdl3::sys::guid::SDL_GUID { data: [0; 16] },
            button: 0,
        };
        let removed = Event::JoyDeviceRemoved {
            timestamp: 0,
            which: 7.into(),
        };
        assert_eq!(
            talk(Some(&joy), &removed, Some(Some(7.into())), false),
            Talk::Finish
        );
        assert_eq!(
            talk(Some(&joy), &removed, Some(Some(8.into())), false),
            Talk::Ignore
        );
    }

    #[test]
    fn losing_focus_finishes_a_key_recording() {
        let key = ConfigButton::Key(Scancode::Space);
        let focus_lost = Event::Window {
            timestamp: 0,
            window_id: 1,
            win_event: WindowEvent::FocusLost,
        };
        let joystick = ConfigButton::Joystick {
            guid: sdl3::sys::guid::SDL_GUID { data: [0; 16] },
            button: 0,
        };
        for toggle in [false, true] {
            assert_eq!(
                talk(Some(&key), &focus_lost, Some(None), toggle),
                Talk::Finish
            );
            assert_eq!(talk(Some(&key), &focus_lost, None, toggle), Talk::Ignore);
            // Joysticks are heard in the background
            assert_eq!(
                talk(Some(&joystick), &focus_lost, Some(Some(7.into())), toggle),
                Talk::Ignore
            );
        }
    }

    /// Sends the thread it's dropped on.
    struct DropThread(std::sync::mpsc::Sender<std::thread::ThreadId>);

    impl Drop for DropThread {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    #[test]
    fn dropping_frees_on_a_worker() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let (send, recv) = std::sync::mpsc::channel();
        drop(DropInBackground::new(DropThread(send)));
        let dropped_on = recv.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_ne!(dropped_on, std::thread::current().id());
    }

    #[test]
    fn update_and_warm_up_runs_once_on_load_and_skips_failed_loads() {
        use std::sync::atomic::AtomicUsize;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let handle = rt.handle();
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut ctx = {
            let _guard = rt.enter();
            Some(MaybeDone::spawn_blocking(|| Some(Arc::new(42u32))))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(
            update_and_warm_up(&mut ctx, handle, {
                let tx = tx.clone();
                let calls = calls.clone();
                move |val| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tx.send((*val, std::thread::current().id())).unwrap();
                }
            }),
            Some(None)
        ) {
            assert!(Instant::now() < deadline, "timed out waiting for load");
            std::thread::sleep(Duration::from_millis(10));
        }
        let (val, ran_on) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(val, 42);
        assert_ne!(ran_on, std::thread::current().id());

        // Subsequent polls while already Done must not schedule warmup again
        let second = update_and_warm_up(&mut ctx, handle, {
            let calls = calls.clone();
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
            }
        });
        assert!(matches!(second, Some(Some(Some(_)))));

        // Failed loads (Done(None)) must not schedule warmup
        let failed_calls = Arc::new(AtomicUsize::new(0));
        let mut failed: Option<MaybeDone<Option<Arc<u32>>>> = {
            let _guard = rt.enter();
            Some(MaybeDone::spawn_blocking(|| None))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(
            update_and_warm_up(&mut failed, handle, {
                let failed_calls = failed_calls.clone();
                move |_| {
                    failed_calls.fetch_add(1, Ordering::SeqCst);
                }
            }),
            Some(None)
        ) {
            assert!(Instant::now() < deadline, "timed out waiting for failed load");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Dropping the runtime waits for any spawned blocking tasks to finish
        drop(rt);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(failed_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn warm_up_holds_turn_lock_runs_once_and_swallows_errors() {
        let turn = Mutex::new(());
        let warmed = AtomicBool::new(false);
        let mut called = false;
        run_warm_up(&turn, &warmed, Engine::SenseVoice, || {
            assert!(
                turn.try_lock().is_err(),
                "turn lock must be held during warmup"
            );
            called = true;
            anyhow::bail!("warmup failed")
        });
        assert!(called);
        assert!(warmed.load(Ordering::Relaxed));

        // Once warmed (by warmup or a real inference), subsequent warmup is skipped
        run_warm_up(&turn, &warmed, Engine::Parakeet, || {
            panic!("warmup must be skipped once already warmed")
        });
    }

    #[test]
    fn warm_up_waits_for_turn_lock_and_skips_if_inference_wins() {
        let state = Arc::new((Mutex::new(()), AtomicBool::new(false)));
        let guard = state.0.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            run_warm_up(&worker_state.0, &worker_state.1, Engine::Parakeet, || {
                entered_tx.send(()).unwrap();
                Ok(())
            });
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // While `turn` is held, warmup must not enter the callback
        assert!(entered_rx.recv_timeout(Duration::from_millis(50)).is_err());
        // Simulate a real inference marking the model warmed before releasing `turn`
        state.1.store(true, Ordering::Relaxed);
        drop(guard);
        handle.join().unwrap();
        assert!(entered_rx.try_recv().is_err());
    }

    #[test]
    fn voiced_distinguishes_silence_and_dc_offset_from_speech() {
        let silent = vec![0.0; 16000];
        assert!(!voiced(&silent));
        let dc_offset = vec![0.5; 16000];
        assert!(!voiced(&dc_offset));
        let sine: Vec<f32> = (0..16000)
            .map(|i| 0.05 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin())
            .collect();
        assert!(voiced(&sine));
    }

    #[test]
    fn speech_strips_non_speech_markers_and_keeps_cjk() {
        assert_eq!(speech(" [BLANK_AUDIO]  "), "");
        assert_eq!(speech("(music) ♪"), "");
        assert_eq!(speech("  Box   this   lap  "), "Box this lap");
        assert_eq!(speech("燃料はあと何周？"), "燃料はあと何周？");
    }

    #[test]
    fn transcription_problem_checks_voices_and_engine_support() {
        assert!(matches!(
            transcription_problem(Engine::Parakeet, None, &[]),
            Some(Heard::NoVoice)
        ));
        assert!(matches!(
            transcription_problem(Engine::Parakeet, Some(JA), &[EN, JA]),
            Some(Heard::UnsupportedLanguage(lang)) if lang == JA
        ));
        assert!(matches!(
            transcription_problem(Engine::SenseVoice, Some(ES), &[ES]),
            Some(Heard::UnsupportedLanguage(lang)) if lang == ES
        ));
        assert!(transcription_problem(Engine::SenseVoice, Some(JA), &[EN]).is_none());
        assert!(transcription_problem(Engine::SenseVoice, None, &[EN, JA]).is_none());
        assert!(transcription_problem(Engine::Parakeet, None, &[EN, ES]).is_none());
    }

    #[test]
    fn resolves_sensevoice_transcripts() {
        let now = Instant::now();
        // Auto-detect matches an installed voice -> Question
        let t1 = Transcript {
            text: "タイヤ温度は？".into(),
            lang: Some(JA),
        };
        assert!(matches!(
            resolve_sensevoice_transcript(t1, None, None, &[EN, JA], now),
            Heard::Question { lang: Some(l), ref text, .. } if l == JA && text == "タイヤ温度は？"
        ));

        // Auto-detect hears unvoiced language with no fixed reply -> Unvoiced
        let t2 = Transcript {
            text: "연료 얼마나 남았어".into(),
            lang: Some(KO),
        };
        assert!(matches!(
            resolve_sensevoice_transcript(t2, None, None, &[EN, JA], now),
            Heard::Unvoiced { lang, .. } if lang == KO
        ));

        // Cantonese already normalized to zh by sensevoice::decode_ctc -> Question when zh installed
        let t3 = Transcript {
            text: "油量还剩多少".into(),
            lang: Some(ZH),
        };
        assert!(matches!(
            resolve_sensevoice_transcript(t3, None, None, &[EN, ZH], now),
            Heard::Question { lang: Some(l), .. } if l == ZH
        ));

        // Fixed reply language allows unvoiced spoken language -> Question
        let t4 = Transcript {
            text: "연료 얼마나 남았어".into(),
            lang: Some(KO),
        };
        assert!(matches!(
            resolve_sensevoice_transcript(t4, None, Some(EN), &[EN, JA], now),
            Heard::Question { lang: Some(l), .. } if l == KO
        ));

        // Empty / punctuation-only text -> Nothing
        let t5 = Transcript {
            text: " ... ".into(),
            lang: Some(EN),
        };
        assert!(matches!(
            resolve_sensevoice_transcript(t5, None, None, &[EN, JA], now),
            Heard::Nothing
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn target_switches_between_parakeet_and_sensevoice_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let pref = Arc::<Utf8Path>::from(Utf8Path::from_path(dir.path()).unwrap());
        let mut stt = Stt::new(&pref, reqwest::Client::new(), None, ModelFiles::new());
        let config = Config::new(dir.path().join("config.json")).await.unwrap();
        config.update(|raw| raw.heard_language.set(Some(JA)));

        assert_eq!(stt.wanted(&config.get(), &[]).0, Engine::SenseVoice);

        let wait_for = |pred: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(Instant::now() < deadline, "timed out waiting for ModelFiles");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        // Neither engine on disk -> target is Some(None) and missing is true
        wait_for(&|| stt.target(&config.get(), &[]) == Some(None));
        assert!(stt.missing(&config.get(), &[]));

        assert!(!stt.deletable(&Handle::current(), Engine::Parakeet));

        // One of Parakeet's files (an unfinished download) isn't enough, but can be deleted
        std::fs::create_dir_all(stt.parakeet.folder()).unwrap();
        let [encoder, rest @ ..] = stt.parakeet.paths();
        std::fs::write(&encoder, []).unwrap();
        stt.files.refresh();
        wait_for(&|| stt.files.checked(&encoder) == Some(true));
        assert_eq!(stt.target(&config.get(), &[]), Some(None));
        assert!(stt.deletable(&Handle::current(), Engine::Parakeet));

        // Create the rest -> fallback target becomes Parakeet while SenseVoice is still missing
        for path in rest {
            std::fs::write(&path, []).unwrap();
        }
        stt.files.refresh();
        wait_for(&|| stt.target(&config.get(), &[]) == Some(Some(Engine::Parakeet)));
        assert!(stt.missing(&config.get(), &[]));

        // Create SenseVoice files -> target switches to SenseVoice and missing becomes false
        std::fs::create_dir_all(stt.sensevoice.folder()).unwrap();
        for path in stt.sensevoice.paths() {
            std::fs::write(&path, []).unwrap();
        }
        stt.files.refresh();
        wait_for(&|| stt.target(&config.get(), &[]) == Some(Some(Engine::SenseVoice)));
        assert!(!stt.missing(&config.get(), &[]));

        // Cross-engine voice mix (Why::NeedsHeardLanguage) does not flag STT missing when
        // the deterministic fallback engine (Parakeet) is on disk.
        config.update(|raw| {
            raw.heard_language.set(None);
        });
        assert_eq!(
            stt.wanted(&config.get(), &[ES, JA]),
            (Engine::Parakeet, Why::NeedsHeardLanguage(vec![ES, JA]))
        );
        assert!(!stt.missing(&config.get(), &[ES, JA]));
    }

    #[test]
    fn clip_diagnostics_reports_duration_rms_and_peak() {
        // 10 s alternating +/-0.25 square wave (zero mean, exact RMS = 0.25, peak = 0.25).
        let samples: Vec<f32> = (0..160_000)
            .map(|i| if i % 2 == 0 { 0.25 } else { -0.25 })
            .collect();
        let (duration_s, rms, peak) = clip_diagnostics(&samples);
        assert!((duration_s - 10.0).abs() < 1e-4, "duration={duration_s}");
        assert!((rms - 0.25).abs() < 1e-4, "rms={rms}");
        assert!((peak - 0.25).abs() < 1e-4, "peak={peak}");
        assert_eq!(clip_diagnostics(&[]), (0.0, 0.0, 0.0));
    }
}
