use crate::{
    account::Status as AccountStatus,
    app::{
        chat::Chat,
        onboarding::Onboarding,
        recordings::{RecordingsWindow, show_open_folder_dialog},
        settings::{SettingsTab, SettingsWindow},
        topbar::{Topbar, compute_badges},
    },
    button::{Button, ButtonWatcher, Joysticks},
    config::{Config, RawConfig},
    engineer::Engineer,
    recordings::RecordingsManager,
    sim::{ActiveSimulator, PitKeyStatus, SimulatorSettings, replay},
    spotter::Spotter,
    synthesizer::Synthesizer,
    track::TrackSync,
};
use anyhow::Context as AnyhowContext;
use camino::{Utf8Path, Utf8PathBuf};
use egui::FontFamily;
use egui_sdl3::EguiCanvas;
use sdl3::{
    AudioSubsystem, Error, EventSubsystem, JoystickSubsystem, Sdl,
    event::{Event, WindowEvent},
    filesystem::get_pref_path,
    get_error,
    render::WindowCanvas,
    sys::render::SDL_Renderer,
};
use std::{
    ffi::c_int,
    num::NonZeroU32,
    ops::{Deref, DerefMut},
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;

mod chat;
mod onboarding;
mod recordings;
mod settings;
mod topbar;

/// Minimum interval between presented UI frames (~60 Hz). Prevents uncapped spin loops when
/// `SDL_RenderPresent` returns immediately (e.g., DXGI occlusion or driver-forced VSync off).
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Main-loop wakeup cap while a simulator is running or audio/engineer/spotter work is active.
const ACTIVE_BACKGROUND_POLL: Duration = Duration::from_millis(16);
/// Main-loop wakeup cap while visible progress bars or non-realtime setup tasks are in flight.
const PROGRESS_POLL: Duration = Duration::from_millis(100);
/// Main-loop wakeup cap when completely idle (SDL input, window, and joystick events wake sooner).
const IDLE_BACKGROUND_POLL: Duration = Duration::from_millis(250);

/// Tracks window visibility and on-demand repaint deadlines so idle, minimized, or occluded
/// windows skip `egui` layout/painting/presenting without starving background work.
pub(crate) struct RenderScheduler {
    minimized: bool,
    hidden: bool,
    occluded: bool,
    dirty: bool,
    next_repaint: Option<Instant>,
    last_present: Option<Instant>,
}

impl RenderScheduler {
    pub(crate) fn new() -> Self {
        Self {
            minimized: false,
            hidden: false,
            occluded: false,
            dirty: true,
            next_repaint: None,
            last_present: None,
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        !self.minimized && !self.hidden && !self.occluded
    }

    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub(crate) fn on_window_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::Minimized => self.minimized = true,
            WindowEvent::Hidden => self.hidden = true,
            WindowEvent::Occluded => self.occluded = true,
            WindowEvent::Restored | WindowEvent::Maximized => {
                self.minimized = false;
                self.occluded = false;
                self.dirty = true;
            }
            WindowEvent::Shown => {
                self.hidden = false;
                self.occluded = false;
                self.dirty = true;
            }
            WindowEvent::Exposed
            | WindowEvent::Resized(..)
            | WindowEvent::PixelSizeChanged(..)
            | WindowEvent::Moved(..)
            | WindowEvent::DisplayChanged(..)
            | WindowEvent::ICCProfChanged => {
                self.occluded = false;
                self.dirty = true;
            }
            WindowEvent::FocusGained
            | WindowEvent::FocusLost
            | WindowEvent::MouseEnter
            | WindowEvent::MouseLeave => {
                self.dirty = true;
            }
            _ => {}
        }
    }

    /// Whether the UI should run, paint, and present at `now`.
    pub(crate) fn should_render(&self, now: Instant) -> bool {
        if !self.is_visible() {
            return false;
        }
        let wanted = self.dirty || self.next_repaint.is_some_and(|at| now >= at);
        if !wanted {
            return false;
        }
        self.last_present
            .is_none_or(|last| now.saturating_duration_since(last) >= MIN_FRAME_INTERVAL)
    }

    /// Records a completed frame and schedules egui's requested next repaint (if finite).
    pub(crate) fn did_render(&mut self, now: Instant, repaint_delay: Duration) {
        self.dirty = false;
        self.last_present = Some(now);
        self.next_repaint = (repaint_delay < Duration::MAX)
            .then(|| now.checked_add(repaint_delay))
            .flatten();
    }

    /// How long the main loop may block in `SDL_WaitEventTimeout` before the next background
    /// tick or scheduled UI frame is due.
    pub(crate) fn wait_timeout(&self, now: Instant, background_poll: Duration) -> Duration {
        let mut wait = background_poll;
        if self.is_visible() {
            let earliest = self
                .last_present
                .map_or(now, |last| last + MIN_FRAME_INTERVAL);
            let render_at = if self.dirty {
                Some(earliest)
            } else {
                self.next_repaint.map(|next| next.max(earliest))
            };
            if let Some(at) = render_at {
                wait = wait.min(at.saturating_duration_since(now));
            }
        }
        wait
    }
}

/// Snapshot of UI-visible state mutated by background ticks, used to invalidate on-demand rendering.
#[derive(PartialEq, Eq)]
struct UiSnapshot {
    sim_name: Option<&'static str>,
    sim_plugin_outdated: bool,
    sim_pit_key: Option<PitKeyStatus>,
    chat_len: usize,
    chat_total_bytes: usize,
    engineer_thinking: bool,
    analyst_entitled: bool,
    settings_setup: bool,
    audio_devices_setup: bool,
    speech_setup: bool,
    audio_ui_key: (bool, bool, bool, bool, bool, bool, u64, u64),
    provider_setup: bool,
    simulators_setup: bool,
    simulators_gen: u64,
    onboarding_simulators_gen: u64,
    synth_validation_gen: u64,
    account_signed_in: Option<bool>,
    account_busy: bool,
    update_key: (u8, bool, bool, u16),
    onboarding_open: bool,
    settings_window_key: (bool, SettingsTab, bool),
    recordings_ui_key: (bool, u64, u8, bool),
    recordings_gen: u64,
    recordings_root_unavailable: bool,
    recordings_finalizing: Option<(usize, usize, u64, u64)>,
    text_scale_bits: u32,
}

pub struct App {
    state: AppState,
    ui: EguiCanvas,
    closing: Option<tokio::task::JoinHandle<()>>,
    render: RenderScheduler,
    last_ui_snapshot: Option<UiSnapshot>,
    had_progress_ui: bool,
}

impl App {
    /// With `replay`, plays a saved recording instead of following the games.
    pub async fn new(
        sdl: &Sdl,
        rt: &Handle,
        replay: Option<replay::Options>,
    ) -> anyhow::Result<Self> {
        let base_path = cfg_select! {
            debug_assertions => Utf8Path::new(env!("CARGO_MANIFEST_DIR")),
            _ => <&'static Utf8Path>::try_from(sdl3::filesystem::get_base_path()?)?
        };
        log::debug!("Base Path: {base_path}");

        let pref_path = Utf8PathBuf::try_from(get_pref_path(
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_NAME"),
        )?)?;
        log::debug!("Prefered Path: {pref_path}");

        let assets_path = base_path.join("assets");
        log::debug!("Assets Path: {assets_path}");

        // Initialize audio here (before loading config) so that audio device finder works correctly
        let audio = sdl.audio()?;
        let video = sdl.video()?;
        let joystick = sdl.joystick()?;
        let joysticks = Joysticks::new(&joystick);
        let event = sdl.event()?;
        let fonts = rt.spawn_blocking(load_fonts);
        // Initial Steam registry discovery and starting the watcher threads can wait on the OS too.
        // So does copying a recording to replay
        let replaying = replay.is_some();
        let simulators = rt.spawn_blocking(move || match replay {
            Some(options) => ActiveSimulator::replay(&options),
            None => Ok(ActiveSimulator::default()),
        });

        // Everything waited on happens before the window exists: SDL's init callback must return
        // before the first frame, so a window opened earlier would show unresponsive meanwhile.
        // It's all local (config and track cache files, the OS credential store), done at once
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        let account = async {
            let origin = option_env!("BONO_ACCOUNT_ORIGIN")?;
            match crate::account::Account::new(origin).await {
                Ok(account) => {
                    let restore = account.clone();
                    rt.spawn(async move {
                        if let Err(error) = restore.resume().await {
                            log::warn!("Account restoration: {error}");
                        }
                    });
                    Some(account)
                }
                Err(error) => {
                    log::warn!("Account initialization: {error}");
                    None
                }
            }
        };
        let (config, tracks, account) = tokio::join!(
            load_config(&pref_path),
            TrackSync::new(assets_path.as_std_path(), pref_path.as_std_path()),
            account,
        );
        let config = config?;
        let fonts = fonts.await??;
        let simulators = simulators.await??;
        let (width, height) = {
            let config = config.get();
            (*config.width(), *config.height())
        };

        let mut ui = EguiCanvas::new(
            video
                .window("Bono", width.get(), height.get())
                .resizable()
                .high_pixel_density()
                .build()?,
        );
        ui.ctx.set_fonts(fonts);
        set_vsync(&mut ui.painter.canvas, 1)?;

        let subsystems = Subsystems {
            audio,
            joystick,
            event,
        };

        let pref_path = Arc::<Utf8Path>::from(pref_path);
        let guard = config.get();
        let gui = Gui::new(&pref_path, &subsystems, &guard, &client, account.as_ref());
        let synth = Synthesizer::new(rt, &guard);
        let engineer = Engineer::new(client, account.clone());
        // A replayed recording's sessions were learned from as they were driven
        let engineer = match replaying {
            true => engineer,
            false => engineer.with_weather_dir(pref_path.join("weather").into()),
        };
        let recordings = RecordingsManager::start_if_live(
            replaying,
            bono_sim::recorder::recordings_root(),
        );
        drop(guard);

        let last_onboarding_sim_gen = gui.onboarding.simulators_generation();
        let was_onboarding_open = gui.onboarding.is_open();

        return Ok(Self {
            state: AppState {
                subsystems,
                joysticks,
                config,
                gui,
                synth,
                simulators,
                applied_settings: None,
                last_onboarding_sim_gen,
                was_onboarding_open,
                tracks,
                account,
                engineer,
                spotter: Spotter::new(),
                recordings,
            },
            ui,
            closing: None,
            render: RenderScheduler::new(),
            last_ui_snapshot: None,
            had_progress_ui: false,
        });
    }

    pub fn wait_timeout(&mut self) -> Duration {
        if self.closing.is_some() {
            return ACTIVE_BACKGROUND_POLL;
        }
        let background_poll = if self.state.has_active_background_work() {
            ACTIVE_BACKGROUND_POLL
        } else if self.render.is_visible() && self.state.has_progress_ui() {
            PROGRESS_POLL
        } else {
            IDLE_BACKGROUND_POLL
        };
        self.render.wait_timeout(Instant::now(), background_poll)
    }

    pub fn iterate(&mut self, rt: &Handle) -> Option<ExitCode> {
        if let Some(closing) = &self.closing {
            return if closing.is_finished() && self.state.gui.topbar.audio.shutdown_ready() {
                Some(ExitCode::SUCCESS)
            } else {
                None
            };
        }

        // Always tick background subsystems regardless of window visibility or UI dirtiness
        // so PTT/audio, spotter, engineer, and simulator tracking stay responsive while
        // minimized or occluded behind VR.
        self.state.tick_background(rt, self.render.is_visible());

        let snapshot = self.state.ui_snapshot(rt);
        if self.last_ui_snapshot.as_ref() != Some(&snapshot) {
            self.render.mark_dirty();
        }
        let has_progress = self.state.has_progress_ui();
        if self.had_progress_ui != has_progress {
            // Falling edge (true -> false) guarantees a final frame when an async task finishes
            // without flipping a coarse badge (e.g., download finishing or provider check completing).
            self.render.mark_dirty();
            self.had_progress_ui = has_progress;
        }
        let now = Instant::now();
        if self.render.is_visible()
            && has_progress
            && self
                .render
                .last_present
                .is_none_or(|last| now.saturating_duration_since(last) >= PROGRESS_POLL)
        {
            self.render.mark_dirty();
        }

        if self.render.should_render(now) {
            let mut typed = None;
            self.ui.run(|ctx| {
                // Must happen before the root `Ui` is built, since it copies the style on creation
                let text_scale = *self.state.config.get().text_scale();
                if self.state.gui.applied_text_scale != Some(text_scale) {
                    set_text_scale(ctx, text_scale);
                    self.state.gui.applied_text_scale = Some(text_scale);
                }

                // egui-sdl3 only hands us the `Context`, so build a root `Ui` the same way `Context::run_ui` does
                let mut root_ui = egui::Ui::new(
                    ctx.clone(),
                    egui::Id::new("root"),
                    egui::UiBuilder::new()
                        .layer_id(egui::LayerId::background())
                        .max_rect(ctx.viewport_rect()),
                );

                typed = self.state.draw_ui(rt, &mut root_ui);
            });

            self.ui.paint();
            self.ui.present();
            self.render
                .did_render(Instant::now(), self.ui.repaint_delay());

            if self
                .state
                .gui
                .recordings_window
                .take_folder_picker_request()
            {
                let rx = show_open_folder_dialog(self.ui.painter.canvas.window());
                self.state.gui.recordings_window.start_folder_picker(rx);
                self.render.mark_dirty();
            }

            if let Some(question) = typed {
                self.state.engineer.ask_text(
                    rt,
                    self.state.simulators.current_mut(),
                    &self.state.config,
                    &mut self.state.synth,
                    question,
                );
                self.render.mark_dirty();
            }
            let after = self.state.ui_snapshot(rt);
            // If widgets mutated state after earlier UI drew (e.g., text scale, locale,
            // button rebind, modal close), schedule a follow-up frame immediately.
            if after != snapshot {
                self.render.mark_dirty();
            }
            self.last_ui_snapshot = Some(after);
        }

        None
    }

    /// The app is quitting: what the website holds for it is given back.
    pub fn quit(&mut self, rt: &Handle) {
        // Normal quits finish background cleanup before SDL asks us to dispose the UI.
        // An OS-forced exit can skip the normal Quit event; start best-effort cleanup then too.
        self.begin_quit(rt);
    }

    fn begin_quit(&mut self, rt: &Handle) {
        if self.closing.is_some() {
            return;
        }
        self.ui.painter.canvas.window_mut().hide();
        self.render.on_window_event(&WindowEvent::Hidden);
        self.state.gui.window_hidden();
        self.state.gui.topbar.audio.begin_shutdown();
        let engineer = self.state.engineer.quit(rt);
        let simulators = self.state.simulators.shutdown();
        let recordings = self.state.recordings.take().map(RecordingsManager::shutdown);
        self.state.synth.clear_pending();
        let voices = std::mem::take(&mut self.state.synth.inner);
        let speech = rt.spawn_blocking(move || drop(voices));
        self.closing = Some(rt.spawn(async move {
            let recordings = async {
                if let Some(handle) = recordings {
                    let _ = handle.await;
                }
            };
            let _ = tokio::join!(engineer, simulators, speech, recordings);
            // Flushing has a bounded wait, so it belongs on a worker after cleanup logs finish.
            let _ = tokio::task::spawn_blocking(|| log::logger().flush()).await;
        }));
    }

    pub fn event(&mut self, rt: &Handle, event: Event) -> Option<ExitCode> {
        if matches!(event, Event::Quit { .. }) {
            self.begin_quit(rt);
            return None;
        }
        if self.closing.is_some() {
            return None;
        }
        if let Event::Window {
            window_id,
            win_event,
            ..
        } = &event
            && *window_id == self.ui.painter.canvas.window().id()
        {
            if matches!(win_event, WindowEvent::CloseRequested) {
                self.begin_quit(rt);
                return None;
            }
            let was_visible = self.render.is_visible();
            self.render.on_window_event(win_event);
            if was_visible && !self.render.is_visible() {
                self.state.gui.window_hidden();
            }
            if let WindowEvent::Resized(w, h) = *win_event {
                self.config.on_resize(w, h);
            }
        }
        self.state.joysticks.event(&event);
        match event {
            Event::AudioDeviceRemoved {
                which,
                iscapture: true,
                ..
            } => {
                let state = &mut self.state;
                if state.gui.topbar.audio.microphone_removed(&state.config, which) {
                    self.state.engineer.microphone_removed();
                }
                self.render.mark_dirty();
            }
            Event::AudioDeviceRemoved {
                which,
                iscapture: false,
                ..
            } => {
                self.state.speaker_removed(which);
                self.render.mark_dirty();
            }
            Event::AudioDeviceAdded { iscapture, .. } => {
                let state = &mut self.state;
                state.gui.topbar.audio.device_added(
                    iscapture,
                    &state.subsystems.audio,
                    &state.config.get(),
                );
                self.render.mark_dirty();
            }
            _ => {}
        }
        // The press a button being changed waits for doesn't do what the button did until now
        let changes_button = self.state.gui.changing_button()
            && matches!(event, Event::KeyDown { .. } | Event::JoyButtonDown { .. });
        // A text field taking the event mustn't leave the microphone open
        let response = self.ui.on_event(&event);
        if response.repaint {
            self.render.mark_dirty();
        }
        let consumed = response.consumed
            && !(self.state.gui.topbar.audio.stt).ends_recording(&self.state.config, &event);
        if changes_button {
            // Joystick/wheel presses don't set `response.repaint`, so wake rendering explicitly
            // to poll `ChangeButton` and display the new binding immediately.
            self.render.mark_dirty();
            return None;
        }
        if consumed {
            return None;
        }

        let new_session = (self.state.config.get().session_button().as_ref())
            .is_some_and(|button| button.pressed(&event));
        if new_session {
            self.state.engineer.new_session();
            self.render.mark_dirty();
            return None;
        }

        if self.state.gui.event(rt, &self.state.config, &event) {
            self.render.mark_dirty();
        }

        None
    }
}

impl Deref for App {
    type Target = AppState;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for App {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

pub struct AppState {
    account: Option<crate::account::Account>,
    gui: Gui,
    config: Config,
    subsystems: Subsystems,
    /// Kept open so their buttons can be bound and pressed
    joysticks: Joysticks,
    synth: Synthesizer,
    simulators: ActiveSimulator,
    /// The recording settings last passed to the simulators
    applied_settings: Option<(NonZeroU32, f64, bool)>,
    /// Tracks onboarding's simulator lookup/install generation so `Topbar.simulators` refreshes too.
    last_onboarding_sim_gen: u64,
    /// Tracks whether onboarding was open on the previous tick so closing refreshes `Topbar.simulators`.
    was_onboarding_open: bool,
    /// Keeps the running simulator's track description next to its database
    tracks: TrackSync,
    // FIXME: Do we want this to be `MaybeDone`?
    engineer: Engineer,
    /// Calls cars alongside and flags by itself, in the engineer's voice
    spotter: Spotter,
    /// Optimizes live recordings, finalizes closed ones when idle, and manages folder moves/deletes
    recordings: Option<RecordingsManager>,
}

impl AppState {
    /// Clone the account handle to run account operations in a background task.
    pub fn account(&self) -> Option<&crate::account::Account> {
        self.account.as_ref()
    }

    /// The speaker `which` is gone (unplugged): whatever plays on it stops, and the engineer and
    /// the spotter carry on.
    fn speaker_removed(&mut self, which: u32) {
        let picked = self.gui.topbar.audio.speaker_removed(which);
        self.engineer.speaker_removed(which, picked);
        self.spotter.speaker_removed(which);
    }

    /// Whether latency-sensitive background subsystems are active (a simulator is running, or
    /// audio/engineer/spotter work is in progress).
    fn has_active_background_work(&mut self) -> bool {
        self.simulators.current().is_some()
            || self.gui.topbar.audio.is_active()
            || self.engineer.is_active()
            || self.spotter.is_busy()
    }

    /// Whether non-realtime UI background tasks (downloads, model/voice loading, updates,
    /// account login, provider lookups, simulator plugin lookups/installs) are in flight.
    fn has_progress_ui(&self) -> bool {
        self.gui.topbar.audio.has_pending_work()
            || self.gui.topbar.update.has_pending_work()
            || self.gui.topbar.account.is_busy()
            || self.gui.topbar.simulators.has_pending_work()
            || self.gui.topbar.provider.has_pending_work()
            || self.gui.onboarding.has_pending_work()
            || self.gui.recordings_window.has_pending_work()
            || self
                .recordings
                .as_ref()
                .is_some_and(RecordingsManager::is_finalizing)
            || self.synth.is_loading()
    }

    /// Runs every non-UI subsystem: simulator detection, telemetry tracks, audio/STT/voice/update
    /// polling, radio transcription handoff, engineer, and spotter.
    fn tick_background(&mut self, rt: &Handle, window_visible: bool) {
        self.update_simulators();
        let sim_running = self.simulators.any_running();
        let active_db = self
            .simulators
            .current_mut()
            .and_then(|sim| sim.database())
            .map(|pool| pool.database().path().to_path_buf());
        if let Some(recordings) = &mut self.recordings {
            recordings.sync(sim_running, active_db.as_deref());
        }
        if let Some(new_root) = self.gui.recordings_window.poll(
            rt,
            self.recordings.as_ref(),
            active_db.as_deref(),
            sim_running,
        ) {
            self.simulators.set_recordings_root(&new_root);
            self.applied_settings = None;
        }
        self.tracks.update(rt, self.simulators.current_mut());
        let auto_session = *self.config.get().auto_session();
        self.engineer
            .follow_recording(rt, self.simulators.current_mut(), auto_session);
        self.gui.onboarding.poll(rt, &mut self.simulators);
        let onboarding_open = self.gui.onboarding.is_open();
        let onboarding_sim_gen = self.gui.onboarding.simulators_generation();
        if onboarding_sim_gen != self.last_onboarding_sim_gen
            || (self.was_onboarding_open && !onboarding_open)
        {
            self.last_onboarding_sim_gen = onboarding_sim_gen;
            self.gui.topbar.simulators.invalidate();
        }
        self.was_onboarding_open = onboarding_open;
        self.gui
            .topbar
            .audio
            .set_guide_open(window_visible && onboarding_open);
        self.gui
            .topbar
            .audio
            .set_speech_ui_open(window_visible && self.gui.settings_window.is_speech_tab_open());
        self.gui.topbar.poll(
            rt,
            &self.subsystems,
            &self.config,
            &mut self.synth,
            &mut self.simulators,
        );

        // Its answer waits while the pilot talks, and for the closing beep after: told first, so the
        // answer doesn't carry on in between. Both are told before what was heard: the pilot
        // stopping is seen no later than what was said before it
        self.engineer.beep(self.gui.topbar.audio.beeping());
        self.engineer.talk(self.gui.topbar.audio.recording());
        // Nothing is on its way from a recording thrown away, unless one before it is still heard
        let audio = &mut self.gui.topbar.audio;
        if audio.take_discarded() && !audio.transcribing() {
            self.engineer.recording_discarded();
        }
        // What the pilot says on the radio goes to the engineer, and its answers come back
        if let Some(heard) = self.gui.topbar.audio.transcription(rt) {
            self.engineer.hear(
                rt,
                self.simulators.current_mut(),
                &self.config,
                &mut self.synth,
                heard,
            );
        }
        // Before the spotter's update, which this frame may start a call: told whether one is
        // being said or waits, so the engineer's unprompted speech doesn't start over it
        self.engineer.update(
            rt,
            self.simulators.current_mut(),
            &self.config,
            &mut self.synth,
            self.gui.topbar.audio.speaker.get(),
            self.spotter.is_busy(),
        );
        self.spotter.update(
            rt,
            self.simulators.current_mut(),
            &self.config,
            &mut self.synth,
            self.gui.topbar.audio.speaker.get(),
            &mut self.engineer,
        );
        // Never unload voices mid-session while a simulator is running; when idle, keep the
        // engineer's and spotter's active languages loaded alongside the primary voice.
        if self.simulators.current().is_none() {
            let mut keep_loaded = Vec::with_capacity(2);
            if let Some(lang) = self.engineer.active_voice(&self.config) {
                keep_loaded.push(lang);
            }
            if let Some(lang) = self.spotter.active_voice(&self.config, &self.engineer) {
                keep_loaded.push(lang);
            }
            self.synth
                .unload_idle(rt, &self.config.get(), &keep_loaded, Instant::now());
        }
    }

    fn draw_ui(&mut self, rt: &Handle, ui: &mut egui::Ui) -> Option<String> {
        let sim_running = self.simulators.any_running();
        let active_db = self
            .simulators
            .current_mut()
            .and_then(|sim| sim.database())
            .map(|pool| pool.database().path().to_path_buf());
        self.gui.update(
            rt,
            &self.subsystems,
            ui,
            &mut self.config,
            &mut self.synth,
            &mut self.simulators,
            &self.engineer,
            self.account.as_ref(),
            self.recordings.as_ref(),
            active_db.as_deref(),
            sim_running,
        )
    }

    fn ui_snapshot(&mut self, rt: &Handle) -> UiSnapshot {
        let sim = self.simulators.current();
        let sim_name = sim.map(|sim| sim.name());
        let sim_plugin_outdated = sim.is_some_and(|sim| sim.plugin_outdated());
        let sim_pit_key = sim.and_then(|sim| sim.pit_key());

        let chat = self.engineer.chat();
        let chat_total_bytes: usize = chat
            .iter()
            .map(|entry| entry.text.len() + entry.detail.as_ref().map_or(0, String::len))
            .sum();

        let talk_button_missing = self.config.get().talk_button().is_none();
        let audio_devices_setup = self.gui.topbar.audio.devices_need_setup();
        let speech_setup = self
            .gui
            .topbar
            .audio
            .speech_needs_setup(&self.config, &self.synth);
        let audio_ui_key = self.gui.topbar.audio.ui_state_key(rt);
        let provider_setup = self.gui.topbar.provider.needs_setup(rt, &self.config);
        let simulators_setup = self.gui.topbar.simulators.needs_setup();
        let simulators_gen = self.gui.topbar.simulators.generation();
        let onboarding_simulators_gen = self.gui.onboarding.simulators_generation();
        let synth_validation_gen = self.synth.validation_generation();
        let account_signed_in = self
            .account
            .as_ref()
            .map(|account| matches!(account.status(), AccountStatus::SignedIn(_)));
        let text_scale_bits = self.config.get().text_scale().to_bits();

        let settings_window_key = self.gui.settings_window.ui_state_key();
        let recordings_ui_key = self.gui.recordings_window.ui_state_key();
        let recordings_gen = self
            .recordings
            .as_ref()
            .map_or(0, RecordingsManager::generation);
        let recordings_root_unavailable = self
            .recordings
            .as_ref()
            .is_some_and(RecordingsManager::is_root_unavailable);
        let recordings_finalizing = self
            .recordings
            .as_ref()
            .and_then(RecordingsManager::finalization_progress)
            .map(|s| (s.files_done, s.files_total, s.chunks_done, s.chunks_total));
        let badges = compute_badges(
            talk_button_missing,
            recordings_root_unavailable,
            audio_devices_setup,
            speech_setup,
            provider_setup,
            simulators_setup,
            self.gui.topbar.update.ready(),
        );

        UiSnapshot {
            sim_name,
            sim_plugin_outdated,
            sim_pit_key,
            chat_len: chat.len(),
            chat_total_bytes,
            engineer_thinking: self.engineer.is_thinking(),
            analyst_entitled: self.engineer.analyst_entitled(),
            settings_setup: badges.settings_setup,
            audio_devices_setup,
            speech_setup,
            audio_ui_key,
            provider_setup,
            simulators_setup,
            simulators_gen,
            onboarding_simulators_gen,
            synth_validation_gen,
            account_signed_in,
            account_busy: self.gui.topbar.account.is_busy(),
            update_key: self.gui.topbar.update.ui_state_key(),
            onboarding_open: self.gui.onboarding.is_open(),
            settings_window_key,
            recordings_ui_key,
            recordings_gen,
            recordings_root_unavailable,
            recordings_finalizing,
            text_scale_bits,
        }
    }

    /// Passes the recording settings on to every simulator when they change (and at startup), and
    /// to a simulator again when it starts running, and follows which simulator is running.
    fn update_simulators(&mut self) {
        let opponent_frequency = *self.config.get().opponent_frequency();
        let opponent_wheel_rate = self.config.get().opponent_wheel_hz();
        let pit_requests = *self.config.get().pit_requests();
        let settings = SimulatorSettings {
            opponent_frequency,
            opponent_wheel_rate,
            pit_requests,
        };
        let applied = (opponent_frequency, opponent_wheel_rate, pit_requests);
        let changed = self.applied_settings != Some(applied);
        for simulator in self.simulators.simulators() {
            // Reapply on process starts too: Steam's running flag can lag behind a restart.
            if simulator.started() || changed {
                simulator.apply(&settings);
            }
        }
        self.applied_settings = Some(applied);

        // Synchronous check: no boxed futures or tokio timer churn on every tick.
        if let Some(current) = self.simulators.poll_changed() {
            match current {
                Some(simulator) => log::info!("{} is running", simulator.name()),
                None => log::info!("No simulator is running"),
            }

            // The one that stopped lets go of its database
            for simulator in self.simulators.simulators() {
                simulator.release_if_stopped();
            }
            // Refresh installed simulator plugin status once the running state flips.
            self.gui.topbar.simulators.invalidate();
        }
    }
}

impl Deref for AppState {
    type Target = Subsystems;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.subsystems
    }
}

impl DerefMut for AppState {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.subsystems
    }
}

#[derive(Debug, Clone)]
pub struct Subsystems {
    pub audio: AudioSubsystem,
    pub joystick: JoystickSubsystem,
    pub event: EventSubsystem,
}

impl Subsystems {
    fn next_button(&self) -> impl Future<Output = anyhow::Result<Button>> + Send + 'static {
        let watch = ButtonWatcher::new(&self.event);
        return async move {
            let mut watch = watch?;
            return watch
                .next()
                .await
                .context("Unexpected error waiting for next button input");
        };
    }
}

pub struct Gui {
    pub topbar: Topbar,
    chat: Chat,
    onboarding: Onboarding,
    settings_window: SettingsWindow,
    recordings_window: RecordingsWindow,
    applied_text_scale: Option<f32>,
}

impl Gui {
    fn new(
        pref_path: &Arc<Utf8Path>,
        ss: &Subsystems,
        config: &RawConfig,
        client: &reqwest::Client,
        account: Option<&crate::account::Account>,
    ) -> Self {
        Self {
            topbar: Topbar::new(pref_path, ss, config, client, account),
            chat: Chat::default(),
            onboarding: Onboarding::new(config),
            settings_window: SettingsWindow::default(),
            recordings_window: RecordingsWindow::default(),
            applied_text_scale: None,
        }
    }

    /// `ui` must be the root `Ui`: edge panels have to be added before the `CentralPanel`,
    /// which then fills the remaining space.
    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        rt: &Handle,
        ss: &Subsystems,
        ui: &mut egui::Ui,
        config: &mut Config,
        synth: &mut Synthesizer,
        simulators: &mut ActiveSimulator,
        engineer: &Engineer,
        account: Option<&crate::account::Account>,
        recordings: Option<&RecordingsManager>,
        active_db: Option<&std::path::Path>,
        sim_running: bool,
    ) -> Option<String> {
        let action = self
            .topbar
            .update(rt, ss, ui, config, synth, simulators, recordings);
        if action.toggle_settings {
            self.settings_window.open_toggle();
        }
        if let Some(tab) = action.open_settings_tab {
            self.settings_window.open_tab(tab);
        }
        if action.open_recordings {
            self.recordings_window.open();
        }
        let talk_toggle = *config.get().talk_toggle();
        let question = self.chat.update(ui, engineer, talk_toggle);
        let settings_action = self.settings_window.update(
            rt,
            ss,
            ui.ctx(),
            config,
            &mut self.topbar,
            synth,
            engineer,
            account,
            recordings,
        );
        if settings_action.open_recordings {
            self.recordings_window.open();
        }
        if settings_action.open_guide {
            self.onboarding.open();
        }
        self.onboarding.update(
            rt,
            ss,
            ui.ctx(),
            config,
            &mut self.topbar,
            synth,
            simulators,
            engineer,
            account,
        );
        self.recordings_window
            .update(rt, ui.ctx(), recordings, active_db, sim_running);
        // Not over the setup guide, settings modal, or recordings modal
        (self.topbar.update).popup(
            ui.ctx(),
            self.onboarding.is_open()
                || self.recordings_window.is_open()
                || self.settings_window.is_open(),
        );
        question
    }

    /// Cancels pending button rebinds and pauses menu-open polling when the window becomes hidden.
    fn window_hidden(&mut self) {
        self.topbar.window_hidden();
        self.settings_window.window_hidden();
        self.onboarding.window_hidden();
    }

    /// Whether a button being changed waits for a press.
    fn changing_button(&self) -> bool {
        self.settings_window.changing_button() || self.onboarding.changing_button()
    }

    fn event(&mut self, rt: &Handle, config: &Config, event: &Event) -> bool {
        self.topbar.event(rt, config, event)
    }
}

/// Scales every text style relative to egui's defaults, so repeated calls don't compound.
fn set_text_scale(ctx: &egui::Context, scale: f32) {
    let base = egui::style::default_text_styles();
    ctx.all_styles_mut(|style| {
        style.text_styles = base
            .iter()
            .map(|(text_style, font)| {
                let font = egui::FontId::new(font.size * scale, font.family.clone());
                (text_style.clone(), font)
            })
            .collect();
    });
}

#[inline]
pub(crate) fn set_vsync(canvas: &mut WindowCanvas, vsync: c_int) -> Result<(), Error> {
    unsafe extern "C" {
        fn SDL_SetRenderVSync(renderer: *mut SDL_Renderer, vsync: c_int) -> bool;
    }

    match unsafe { SDL_SetRenderVSync(canvas.raw(), vsync) } {
        true => Ok(()),
        false => Err(get_error()),
    }
}

async fn load_config(pref_path: &Utf8Path) -> anyhow::Result<Config> {
    Config::new(pref_path.join_os("config.json")).await
}

fn load_fonts() -> anyhow::Result<egui::FontDefinitions> {
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Bold);

    fonts.font_data.insert(
        "proggy-forever".into(),
        Arc::new(egui::FontData::from_static(include_bytes!("../font.ttf"))),
    );

    // Each character comes from the first font that has it: Proggy only covers Latin-1, Ubuntu adds
    // the rest of the Latin, Greek and Cyrillic scripts and punctuation (dashes, √...), Noto the emoji,
    // and system CJK fallbacks cover Chinese, Japanese, and Korean.
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "proggy-forever".into());

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "proggy-forever".into());

    add_system_cjk_fallbacks(&mut fonts);

    Ok(fonts)
}

/// Loads OS-installed CJK fallback fonts so Chinese, Japanese, and Korean native names and chat
/// transcripts render without tofu boxes, without bloating the binary with bundled CJK fonts.
fn add_system_cjk_fallbacks(fonts: &mut egui::FontDefinitions) {
    for (name, candidates) in system_cjk_font_groups() {
        for path in candidates {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    log::debug!("Skipping system font {}: {err}", path.display());
                    continue;
                }
            };
            if !is_valid_sfnt(&bytes) {
                log::warn!("Skipping malformed system font {}", path.display());
                continue;
            }
            fonts
                .font_data
                .insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .push(name.into());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push(name.into());
            log::debug!("Loaded CJK fallback font '{name}' from {}", path.display());
            break;
        }
    }
}

/// Platform candidate groups for CJK fallback fonts; the first readable, valid font in each group
/// is appended after the bundled Latin/Greek/Cyrillic/emoji/icon fonts.
fn system_cjk_font_groups() -> Vec<(&'static str, Vec<std::path::PathBuf>)> {
    #[cfg(target_os = "windows")]
    {
        let dir = std::env::var_os("WINDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("Fonts");
        vec![
            // Covers CJK Unified Ideographs, Hiragana, Katakana, and CJK punctuation
            (
                "system-cjk-han",
                ["msyh.ttc", "YuGothR.ttc", "simsun.ttc", "msgothic.ttc"]
                    .into_iter()
                    .map(|file| dir.join(file))
                    .collect(),
            ),
            // Covers Hangul syllables and Jamo
            (
                "system-cjk-hangul",
                ["malgunsl.ttf", "malgun.ttf"]
                    .into_iter()
                    .map(|file| dir.join(file))
                    .collect(),
            ),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        vec![
            (
                "system-cjk-han",
                [
                    "/System/Library/Fonts/PingFang.ttc",
                    "/System/Library/Fonts/Hiragino Sans GB.ttc",
                    "/System/Library/Fonts/STHeiti Medium.ttc",
                ]
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect(),
            ),
            (
                "system-cjk-hangul",
                vec![std::path::PathBuf::from(
                    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
                )],
            ),
        ]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let pan_cjk = [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        ]
        .into_iter()
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
        if pan_cjk.iter().any(|path| path.is_file()) {
            return vec![("system-cjk", pan_cjk)];
        }
        vec![
            (
                "system-cjk-han",
                [
                    "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
                    "/usr/share/fonts/opentype/noto/NotoSansSC-Regular.otf",
                ]
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect(),
            ),
            (
                "system-cjk-hangul",
                [
                    "/usr/share/fonts/opentype/noto/NotoSansKR-Regular.otf",
                    "/usr/share/fonts/truetype/unfonts-core/UnDotum.ttf",
                ]
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect(),
            ),
        ]
    }
}

/// Validates basic OpenType / TrueType / TTC header and table bounds for face 0 before passing
/// OS font bytes to `egui`, which panics if a font file fails to parse.
fn is_valid_sfnt(bytes: &[u8]) -> bool {
    let face_offset: usize = if bytes.get(..4) == Some(b"ttcf") {
        let Some(num_fonts) = bytes.get(8..12).and_then(|s| s.try_into().ok()).map(u32::from_be_bytes)
        else {
            return false;
        };
        if num_fonts == 0 {
            return false;
        }
        let Some(offset) = bytes.get(12..16).and_then(|s| s.try_into().ok()).map(u32::from_be_bytes)
        else {
            return false;
        };
        offset as usize
    } else {
        0
    };

    let Some(header) = bytes.get(face_offset..face_offset.saturating_add(12)) else {
        return false;
    };
    let sfnt_version: [u8; 4] = header[0..4].try_into().unwrap();
    if !matches!(
        &sfnt_version,
        b"\x00\x01\x00\x00" | b"OTTO" | b"true"
    ) {
        return false;
    }

    let num_tables = u16::from_be_bytes([header[4], header[5]]) as usize;
    if num_tables == 0 {
        return false;
    }
    let Some(records_end) = face_offset
        .checked_add(12)
        .and_then(|start| start.checked_add(num_tables.checked_mul(16)?))
    else {
        return false;
    };
    let Some(records) = bytes.get(face_offset + 12..records_end) else {
        return false;
    };

    let (mut has_cmap, mut has_head, mut has_hhea, mut has_maxp) = (false, false, false, false);
    for rec in records.chunks_exact(16) {
        let offset = u32::from_be_bytes(rec[8..12].try_into().unwrap()) as usize;
        let length = u32::from_be_bytes(rec[12..16].try_into().unwrap()) as usize;
        if offset.checked_add(length).is_none_or(|end| end > bytes.len()) {
            return false;
        }
        match &rec[0..4] {
            b"cmap" => has_cmap = true,
            b"head" => has_head = true,
            b"hhea" => has_hhea = true,
            b"maxp" => has_maxp = true,
            _ => {}
        }
    }
    has_cmap && has_head && has_hhea && has_maxp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_scheduler_skips_when_clean_or_minimized_and_caps_frame_rate() {
        let t0 = Instant::now();
        let mut sched = RenderScheduler::new();

        // Initial frame is dirty and renders immediately.
        assert!(sched.should_render(t0));
        assert_eq!(sched.wait_timeout(t0, IDLE_BACKGROUND_POLL), Duration::ZERO);

        // After presenting an idle frame (Duration::MAX), no further frames run until dirty.
        sched.did_render(t0, Duration::MAX);
        assert!(!sched.should_render(t0 + Duration::from_secs(1)));
        assert_eq!(
            sched.wait_timeout(t0 + Duration::from_millis(5), IDLE_BACKGROUND_POLL),
            IDLE_BACKGROUND_POLL
        );
        // Active background work tightens the wait timeout without forcing a UI repaint.
        assert_eq!(
            sched.wait_timeout(t0 + Duration::from_millis(5), ACTIVE_BACKGROUND_POLL),
            ACTIVE_BACKGROUND_POLL
        );
        assert!(!sched.should_render(t0 + Duration::from_millis(20)));

        // A spinner/animation (repaint_delay = ZERO) is still capped by MIN_FRAME_INTERVAL
        // so occluded/VSync-off DXGI presents cannot spin uncapped.
        sched.did_render(t0 + Duration::from_millis(20), Duration::ZERO);
        assert!(!sched.should_render(t0 + Duration::from_millis(25)));
        assert_eq!(
            sched.wait_timeout(t0 + Duration::from_millis(25), IDLE_BACKGROUND_POLL),
            MIN_FRAME_INTERVAL - Duration::from_millis(5)
        );
        assert!(sched.should_render(t0 + Duration::from_millis(20) + MIN_FRAME_INTERVAL));

        // Minimizing suppresses rendering even with a pending repaint, keeping background cadence.
        sched.on_window_event(&WindowEvent::Minimized);
        assert!(!sched.is_visible());
        assert!(!sched.should_render(t0 + Duration::from_secs(1)));
        assert_eq!(
            sched.wait_timeout(t0 + Duration::from_millis(25), ACTIVE_BACKGROUND_POLL),
            ACTIVE_BACKGROUND_POLL
        );

        // Restoring marks visible and dirty immediately.
        sched.on_window_event(&WindowEvent::Restored);
        assert!(sched.is_visible());
        assert!(sched.should_render(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn render_scheduler_respects_occluded_and_exposed() {
        let t0 = Instant::now();
        let mut sched = RenderScheduler::new();
        sched.did_render(t0, Duration::from_millis(50));

        sched.on_window_event(&WindowEvent::Occluded);
        assert!(!sched.is_visible());
        assert!(!sched.should_render(t0 + Duration::from_secs(1)));

        sched.on_window_event(&WindowEvent::Exposed);
        assert!(sched.is_visible());
        assert!(sched.should_render(t0 + Duration::from_secs(1)));

        // Overflowing finite repaint_delay treats as idle instead of spinning immediately.
        sched.did_render(t0, Duration::from_secs(u64::MAX / 2));
        assert!(!sched.should_render(t0 + Duration::from_secs(1)));
        assert_eq!(
            sched.wait_timeout(t0 + Duration::from_millis(5), IDLE_BACKGROUND_POLL),
            IDLE_BACKGROUND_POLL
        );
    }

    #[test]
    fn is_valid_sfnt_checks_headers_and_bounds() {
        assert!(!is_valid_sfnt(&[]));
        assert!(!is_valid_sfnt(b"not a font file at all"));
        // Bundled ProggyForever TTF must pass.
        let bundled = include_bytes!("../font.ttf");
        assert!(is_valid_sfnt(bundled));
        // Truncating a valid TTF fails table bounds checks.
        assert!(!is_valid_sfnt(&bundled[..bundled.len() / 2]));
        // Minimal malformed TTC header with 0 faces or out-of-bounds offset fails.
        let mut bad_ttc = vec![0u8; 32];
        bad_ttc[..4].copy_from_slice(b"ttcf");
        assert!(!is_valid_sfnt(&bad_ttc));
        bad_ttc[8..12].copy_from_slice(&1u32.to_be_bytes());
        bad_ttc[12..16].copy_from_slice(&9999u32.to_be_bytes());
        assert!(!is_valid_sfnt(&bad_ttc));
    }

    #[test]
    fn load_fonts_covers_supported_languages_and_cjk_fallbacks() {
        let defs = load_fonts().expect("load_fonts");
        let has_cjk = defs
            .font_data
            .keys()
            .any(|name| name.starts_with("system-cjk"));
        #[cfg(target_os = "windows")]
        assert!(
            has_cjk,
            "expected Windows system CJK fallback fonts to load"
        );

        let ctx = egui::Context::default();
        ctx.set_fonts(defs);
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let font = egui::TextStyle::Body.resolve(ui.style());
            ui.ctx().fonts_mut(|fonts| {
                for entry in crate::language::SUPPORTED {
                    let is_cjk = matches!(entry.code, "ja" | "ko" | "zh");
                    if !is_cjk || has_cjk {
                        assert!(
                            fonts.has_glyphs(&font, entry.native),
                            "missing glyphs for {} ({})",
                            entry.english,
                            entry.native
                        );
                    }
                }
                if has_cjk {
                    for sample in [
                        "中文 进站换胎 剩余燃料",
                        "日本語 ピットイン 残り燃料",
                        "한국어 피트인 남은 연료",
                    ] {
                        assert!(
                            fonts.has_glyphs(&font, sample),
                            "missing glyphs for CJK sample: {sample}"
                        );
                    }
                }
            });
        });
        output.textures_delta.clear();
    }
}
