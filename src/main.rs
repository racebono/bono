#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use crate::{
    app::{App, RenderScheduler, set_vsync},
    config::ArrayStr,
};
use bono_i18n::t;
use sdl3::{
    Sdl,
    event::{Event, WindowEvent},
    filesystem::get_pref_path,
    messagebox::{MessageBoxFlag, show_simple_message_box},
    sys::guid::SDL_GUID,
};
use sha2::Digest;
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    fmt::Display,
    mem::{ManuallyDrop, MaybeUninit},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::ThreadId,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    runtime::{Handle, Runtime},
};

#[doc(hidden)]
pub extern crate std;

mod account;
mod app;
mod button;
mod config;
mod engineer;
mod i18n;
mod language;
mod logger;
mod provider;
mod recordings;
mod sim;
mod spotter;
mod sqlite;
mod process;
mod steam;
mod synthesizer;
mod task;
mod track;
mod update;

enum Lifecycle {
    Loading {
        task: task::LocalTask<anyhow::Result<App>>,
        polled: bool,
    },
    Running(App),
    Failed(StartupError),
    Stopped,
}

impl Lifecycle {
    fn wait_timeout(&mut self) -> Duration {
        match self {
            Lifecycle::Loading { polled: false, .. } => Duration::ZERO,
            Lifecycle::Loading { polled: true, .. } => Duration::from_millis(16),
            Lifecycle::Running(app) => app.wait_timeout(),
            Lifecycle::Failed(screen) => screen.wait_timeout(),
            Lifecycle::Stopped => Duration::ZERO,
        }
    }
}

/// Fatal startup errors still need a live, responsive window until the user dismisses them.
struct StartupError {
    ui: egui_sdl3::EguiCanvas,
    message: String,
    render: RenderScheduler,
}

impl StartupError {
    fn new(sdl: &Sdl, error: anyhow::Error) -> anyhow::Result<Self> {
        let message = format!("{error:#}");
        log::error!("{}: {message}", t!("error.initializing"));
        let video = sdl.video()?;
        let window = video
            .window(t!("error.initializing"), 640, 360)
            .resizable()
            .high_pixel_density()
            .build()?;
        let mut ui = egui_sdl3::EguiCanvas::new(window);
        let _ = set_vsync(&mut ui.painter.canvas, 1);
        Ok(Self {
            ui,
            message,
            render: RenderScheduler::new(),
        })
    }

    fn wait_timeout(&self) -> Duration {
        self.render
            .wait_timeout(Instant::now(), Duration::from_millis(250))
    }

    fn on_event(&mut self, event: &Event) -> Option<ExitCode> {
        if matches!(
            event,
            Event::Quit { .. }
                | Event::Window {
                    win_event: WindowEvent::CloseRequested,
                    ..
                }
        ) {
            return Some(ExitCode::FAILURE);
        }
        if let Event::Window {
            window_id,
            win_event,
            ..
        } = event
            && *window_id == self.ui.painter.canvas.window().id()
        {
            self.render.on_window_event(win_event);
        }
        if self.ui.on_event(event).repaint {
            self.render.mark_dirty();
        }
        None
    }

    fn iterate(&mut self) -> Option<ExitCode> {
        let now = Instant::now();
        if !self.render.should_render(now) {
            return None;
        }
        let mut dismissed = false;
        self.ui.run(|ctx| {
            let mut ui = egui::Ui::new(
                ctx.clone(),
                egui::Id::new("startup-error"),
                egui::UiBuilder::new()
                    .layer_id(egui::LayerId::background())
                    .max_rect(ctx.viewport_rect()),
            );
            egui::ScrollArea::vertical().show(&mut ui, |ui| {
                ui.heading(t!("error.initializing"));
                ui.label(&self.message);
                dismissed = ui.button("OK").clicked();
            });
        });
        self.ui.paint();
        self.ui.present();
        self.render
            .did_render(Instant::now(), self.ui.repaint_delay());
        dismissed.then_some(ExitCode::FAILURE)
    }
}

/// Shared main-thread state accessed from the event loop and from SDL's documented
/// `SDL_EVENT_WINDOW_EXPOSED` (`data1 == 1`) live-resize event watch during OS modal loops
/// (e.g., Windows drag/resize/system-menu loops where `wait_event_timeout` blocks until release).
struct LiveResizeContext {
    main_thread: ThreadId,
    sdl: Sdl,
    rt: Handle,
    lifecycle: RefCell<Lifecycle>,
    exit_code: Cell<Option<ExitCode>>,
    in_watch: Cell<bool>,
}

/// Unregisters `live_resize_watch` before [`LiveResizeContext`] is dropped.
struct LiveResizeWatch {
    userdata: *mut c_void,
}

impl LiveResizeWatch {
    fn register(ctx: &LiveResizeContext) -> Option<Self> {
        let userdata = std::ptr::from_ref(ctx) as *mut c_void;
        let ok = unsafe {
            sdl3::sys::events::SDL_AddEventWatch(Some(live_resize_watch), userdata)
        };
        if !ok {
            log::warn!(
                "Failed to register live-resize event watch: {}",
                sdl3::get_error()
            );
            return None;
        }
        Some(Self { userdata })
    }
}

impl Drop for LiveResizeWatch {
    fn drop(&mut self) {
        unsafe {
            sdl3::sys::events::SDL_RemoveEventWatch(Some(live_resize_watch), self.userdata);
        }
    }
}

fn dispatch_event(lifecycle: &mut Lifecycle, rt: &Handle, event: Event) -> Option<ExitCode> {
    match lifecycle {
        Lifecycle::Running(app) => app.event(rt, event),
        Lifecycle::Loading { .. } if matches!(event, Event::Quit { .. }) => Some(ExitCode::SUCCESS),
        Lifecycle::Loading { .. } => None,
        Lifecycle::Failed(screen) => screen.on_event(&event),
        Lifecycle::Stopped => Some(ExitCode::SUCCESS),
    }
}

fn step_lifecycle(lifecycle: &mut Lifecycle, sdl: &Sdl, rt: &Handle) -> Option<ExitCode> {
    if let Lifecycle::Loading { task, polled } = lifecycle {
        *polled = true;
        match task.update(rt) {
            None => return None,
            Some(Ok(app)) => *lifecycle = Lifecycle::Running(app),
            Some(Err(e)) => match StartupError::new(sdl, e) {
                Ok(screen) => *lifecycle = Lifecycle::Failed(screen),
                Err(e) => {
                    log::error!("Unable to display startup error: {e}");
                    return Some(ExitCode::FAILURE);
                }
            },
        }
    }
    match lifecycle {
        Lifecycle::Running(app) => app.iterate(rt),
        Lifecycle::Loading { .. } => None,
        Lifecycle::Failed(screen) => screen.iterate(),
        Lifecycle::Stopped => Some(ExitCode::SUCCESS),
    }
}

/// Pulls one already-queued event from SDL without pumping OS messages (safe inside an event watch).
fn peep_queued_event() -> Option<Event> {
    let mut raw = MaybeUninit::<sdl3::sys::events::SDL_Event>::uninit();
    let count = unsafe {
        sdl3::sys::events::SDL_PeepEvents(
            raw.as_mut_ptr(),
            1,
            sdl3::sys::events::SDL_GETEVENT,
            sdl3::sys::events::SDL_EVENT_FIRST.0,
            sdl3::sys::events::SDL_EVENT_LAST.0,
        )
    };
    if count > 0 {
        Some(Event::from_ll(unsafe { raw.assume_init() }))
    } else {
        None
    }
}

/// Keeps background subsystems (PTT/joystick, audio, engineer, spotter, simulators) and live
/// resize redraws ticking during OS modal drag/resize/system-menu loops.
///
/// Relies on SDL3's documented guarantee that `SDL_EVENT_WINDOW_EXPOSED` (with `data1 == 1` for
/// live-resize updates) is delivered on the main thread and may redraw directly from an event watch.
unsafe extern "C" fn live_resize_watch(
    userdata: *mut c_void,
    event: *mut sdl3::sys::events::SDL_Event,
) -> bool {
    if userdata.is_null() || event.is_null() {
        return true;
    }
    let raw = unsafe { *event };
    if unsafe { raw.r#type } != sdl3::sys::events::SDL_EVENT_WINDOW_EXPOSED.0
        || unsafe { raw.window.data1 } != 1
    {
        return true;
    }
    // SAFETY: `LiveResizeWatch::drop` unregisters this callback before `LiveResizeContext` is
    // dropped, and `main_thread` guards access to the `!Sync` cells below.
    let ctx = unsafe { &*(userdata as *const LiveResizeContext) };
    if std::thread::current().id() != ctx.main_thread
        || ctx.in_watch.get()
        || ctx.exit_code.get().is_some()
    {
        return true;
    }
    let Ok(mut lifecycle) = ctx.lifecycle.try_borrow_mut() else {
        return true;
    };
    struct Reset<'a>(&'a Cell<bool>);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }
    ctx.in_watch.set(true);
    let _reset = Reset(&ctx.in_watch);

    let _guard = ctx.rt.enter();
    // Explicitly poll open joysticks via SDL3's documented API rather than relying on SDL's
    // internal live-resize maintenance hook, so wheel PTT stays responsive during modal loops.
    unsafe {
        sdl3::sys::joystick::SDL_UpdateJoysticks();
    }
    for queued in std::iter::from_fn(peep_queued_event) {
        if let Some(code) = dispatch_event(&mut lifecycle, &ctx.rt, queued) {
            ctx.exit_code.set(Some(code));
            return true;
        }
    }
    if let Some(code) = dispatch_event(&mut lifecycle, &ctx.rt, Event::from_ll(raw)) {
        ctx.exit_code.set(Some(code));
        return true;
    }
    if let Some(code) = step_lifecycle(&mut lifecycle, &ctx.sdl, &ctx.rt) {
        ctx.exit_code.set(Some(code));
    }
    true
}

fn configure_sdl_hints() {
    // The talk and session buttons are pressed while the game has focus: without this, SDL
    // only reports joystick (wheel) buttons to a focused window
    if !sdl3::hint::set("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1") {
        log::warn!("Wheel buttons won't work while the game has focus");
    }

    // DirectInput opens a force-feedback wheel exclusively and resets its effects, taking the
    // game's force feedback away. Bono reads wheels through Raw Input instead (see `button`)
    #[cfg(windows)]
    if !sdl3::hint::set("SDL_JOYSTICK_DIRECTINPUT", "0") {
        log::warn!("Opening a wheel may take the game's force feedback away");
    }

    // SDL's HIDAPI `lg4ff` driver writes HID commands to supported Logitech wheels on detect and
    // first input, disabling autocenter and forcing a 900° range. Disable it explicitly (SDL's
    // docs specify its default follows `SDL_JOYSTICK_HIDAPI`) so Bono never alters a wheel's
    // settings while a sim is running; on Windows, Raw Input reads the wheel's buttons instead
    if !sdl3::hint::set("SDL_JOYSTICK_HIDAPI_LG4FF", "0") {
        log::warn!("Opening a Logitech wheel may change its rotation range or autocenter");
    }
}

fn main() -> ExitCode {
    if let Err(e) = setup_logger() {
        eprintln!("failed to set up logger: {e}");
    }
    log::info!("bono {}", env!("BONO_VERSION"));
    if let Err(e) = bono_sim::recorder::ensure_vfs() {
        log::error!("Failed to register bono-vfs: {e}");
    }
    let replay = match sim::replay::Options::parse(std::env::args_os().skip(1)) {
        Ok(replay) => replay,
        Err(e) => {
            error_blocking("Replay", e);
            return ExitCode::FAILURE;
        }
    };
    if let Some(options) = replay.as_ref().filter(|options| options.list) {
        // Reads the recording here, on the main thread: no window exists yet, and Bono exits
        // once the list is dismissed, so nothing waits on it
        match sim::replay::list(&options.file) {
            Ok(text) => {
                let _ =
                    show_simple_message_box(MessageBoxFlag::INFORMATION, "Replay", &text, None);
            }
            Err(e) => error_blocking("Replay", format!("{e:#}")),
        }
        return ExitCode::SUCCESS;
    }

    configure_sdl_hints();

    let sdl = match sdl3::init() {
        Ok(sdl) => sdl,
        Err(e) => {
            error_blocking(t!("error.initializing"), e);
            return ExitCode::FAILURE;
        }
    };
    // Bono only handles joystick buttons and hotplug, never axes/hats/balls/battery.
    // Disabling axis motion prevents noisy sim-rig pedals/wheels from waking `wait_event_timeout`
    // hundreds of times per second while idle.
    unsafe {
        use sdl3::sys::events::{
            SDL_EVENT_JOYSTICK_AXIS_MOTION, SDL_EVENT_JOYSTICK_BALL_MOTION,
            SDL_EVENT_JOYSTICK_BATTERY_UPDATED, SDL_EVENT_JOYSTICK_HAT_MOTION,
            SDL_SetEventEnabled,
        };
        for event_type in [
            SDL_EVENT_JOYSTICK_AXIS_MOTION,
            SDL_EVENT_JOYSTICK_BALL_MOTION,
            SDL_EVENT_JOYSTICK_HAT_MOTION,
            SDL_EVENT_JOYSTICK_BATTERY_UPDATED,
        ] {
            SDL_SetEventEnabled(event_type.0, false);
        }
    }
    let mut event_pump = match sdl.event_pump() {
        Ok(pump) => pump,
        Err(e) => {
            error_blocking(t!("error.initializing"), e);
            return ExitCode::FAILURE;
        }
    };
    let mut rt = match build_runtime() {
        Ok(rt) => ManuallyDrop::new(rt),
        Err(e) => {
            error_blocking(t!("error.initializing"), e);
            return ExitCode::FAILURE;
        }
    };

    // Cap Rayon's global thread pool before any dependency (`lingua`, `tokenizers`) initializes it.
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build_global();

    let loading = {
        let _guard = rt.enter();
        let handle = rt.handle().clone();
        let sdl = sdl.clone();
        // SDL work stays on the main thread; each iteration only polls ready startup work.
        // File and credential operations yield to workers instead of blocking event delivery.
        task::LocalTask::spawn_local(async move { App::new(&sdl, &handle, replay).await })
    };
    let ctx = Box::new(LiveResizeContext {
        main_thread: std::thread::current().id(),
        sdl: sdl.clone(),
        rt: rt.handle().clone(),
        lifecycle: RefCell::new(Lifecycle::Loading {
            task: loading,
            polled: false,
        }),
        exit_code: Cell::new(None),
        in_watch: Cell::new(false),
    });

    let exit_code = {
        let _live_resize_watch = LiveResizeWatch::register(&ctx);
        loop {
            if let Some(code) = ctx.exit_code.get() {
                break code;
            }
            let wait = ctx.lifecycle.borrow_mut().wait_timeout();
            let first = if wait.is_zero() {
                event_pump.poll_event()
            } else {
                // Clamp sub-millisecond waits to 1 ms so wait_event_timeout blocks instead of polling.
                event_pump.wait_event_timeout(wait.max(Duration::from_millis(1)))
            };
            if let Some(code) = ctx.exit_code.get() {
                break code;
            }

            let _guard = rt.enter();
            let mut quit = None;
            for event in first
                .into_iter()
                .chain(std::iter::from_fn(|| event_pump.poll_event()))
            {
                let mut lifecycle = ctx.lifecycle.borrow_mut();
                quit = dispatch_event(&mut lifecycle, rt.handle(), event);
                if quit.is_some() {
                    break;
                }
            }
            if let Some(code) = quit.or_else(|| ctx.exit_code.get()) {
                break code;
            }

            let done = {
                let mut lifecycle = ctx.lifecycle.borrow_mut();
                step_lifecycle(&mut lifecycle, &sdl, rt.handle())
            };
            if let Some(code) = done.or_else(|| ctx.exit_code.get()) {
                break code;
            }
        }
    };

    {
        let _guard = rt.enter();
        let mut lifecycle = ctx.lifecycle.borrow_mut();
        if let Lifecycle::Running(app) = &mut *lifecycle {
            app.quit(rt.handle());
        }
        // SDL objects are disposed on their owning thread while their worker runtime is alive.
        drop(std::mem::replace(&mut *lifecycle, Lifecycle::Stopped));
    }
    // Before SDL quits: the Raw Input thread mustn't push wake events after that
    #[cfg(windows)]
    button::raw_input::stop();
    drop(ctx);
    drop(event_pump);
    drop(sdl);
    // Normal shutdown has already awaited required work through App::iterate. Never join
    // leftover runtime tasks on the UI thread (also covers an OS-forced early exit).
    unsafe { ManuallyDrop::take(&mut rt) }.shutdown_background();
    exit_code
}

fn setup_logger() -> anyhow::Result<()> {
    let level = log::LevelFilter::Debug;
    let logger = logger::AsyncLogger::with_sinks(level, logger::QUEUE_CAPACITY, || {
        use std::io::Write as _;
        let mut sinks: Vec<Box<dyn std::io::Write + Send>> = vec![Box::new(std::io::stdout())];
        // Discovery, directory creation and opening the log all run on the writer thread.
        let log_file = get_pref_path(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_NAME"))
            .map_err(|e| e.to_string())
            .and_then(|dir| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("output.log"))
                    .map_err(|e| e.to_string())
            });
        match log_file {
            Ok(file) => sinks.push(Box::new(file)),
            Err(e) => {
                // The writer never calls log: it may start before the global logger is installed.
                let _ = writeln!(
                    &mut sinks[0],
                    "Could not open log file, logging to stdout only: {e}"
                );
            }
        }
        sinks
    })?;
    log::set_boxed_logger(Box::new(logger))?;
    log::set_max_level(level);
    Ok(())
}

fn build_runtime() -> std::io::Result<Runtime> {
    // Bono's async work is lightweight I/O (HTTP, watch channels, task coordination); heavy CPU
    // and SQLite work runs on blocking or dedicated worker threads. Capping reactor workers keeps
    // idle thread count small on high-core-count CPUs without limiting throughput.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
}

pub(crate) fn error(title: &'static str, message: impl Display) {
    let message = message.to_string();
    log::error!("{title}: {message}");
    // Tests run unattended; a modal dialog would pop up on screen and block.
    if cfg!(test) {
        return;
    }
    std::thread::spawn(move || {
        let _ = show_simple_message_box(MessageBoxFlag::ERROR, title, &message, None);
    });
}

pub(crate) fn error_blocking(title: &str, message: impl Display) {
    let message = message.to_string();
    log::error!("{title}: {message}");
    if cfg!(test) {
        return;
    }
    let _ = show_simple_message_box(MessageBoxFlag::ERROR, title, &message, None);
}

pub(crate) fn guid_to_str(guid: &SDL_GUID) -> ArrayStr<32> {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    #[inline(always)]
    fn out(buf: &mut [u8; 32], i: usize) -> &mut u8 {
        unsafe { buf.get_unchecked_mut(i) }
    }

    #[inline(always)]
    fn hex(i: usize) -> u8 {
        unsafe { *HEX.get_unchecked(i) }
    }

    let mut inner = [0u8; 32];
    for (i, &b) in guid.data.iter().enumerate() {
        *out(&mut inner, 2 * i) = hex((b >> 4) as usize);
        *out(&mut inner, 2 * i + 1) = hex((b & 0x0F) as usize);
    }

    return unsafe { ArrayStr::from_utf8_unchecked(inner) };
}

/// How long a download may go without receiving anything before it's given up on.
const DOWNLOAD_STALL: Duration = Duration::from_secs(30);
/// How long a download may take in all, overriding the client's (much shorter) timeout: a big
/// model on a slow connection takes long, so it's `DOWNLOAD_STALL` that catches a dead one
const DOWNLOAD_TIMEOUT: Duration = Duration::from_hours(24);

// Tokio file writes may still be running after write_all returns. Surface their errors
// and persist the data before making the completed download visible.
async fn publish_download(
    file: &mut tokio::fs::File,
    temp_path: &Path,
    perm_path: &Path,
) -> std::io::Result<()> {
    file.flush().await?;
    file.sync_all().await?;
    tokio::fs::rename(temp_path, perm_path).await
}

pub(crate) struct Download {
    task: tokio::task::JoinHandle<()>,
    progress: tokio::sync::watch::Receiver<f64>,
    /// Set once the file is in place
    done: Arc<AtomicBool>,
}

pub(crate) enum DownloadDigest {
    Sha256(String),
    Md5(String),
}

impl Download {
    pub fn new(
        src: reqwest::RequestBuilder,
        dst: impl AsRef<Path> + Send + 'static,
        size_hint: Option<u64>,
        digest: Option<DownloadDigest>,
    ) -> Self {
        struct TempFile<'a> {
            perm_path: &'a Path,
            temp_path: Option<PathBuf>,
            file: ManuallyDrop<tokio::fs::File>,
        }

        impl<'a> TempFile<'a> {
            async fn new(path: &'a Path) -> std::io::Result<Self> {
                let temp_path = path.with_added_extension("tmp");
                let file = tokio::fs::File::options()
                    .write(true)
                    // A crashed download can leave this file behind. Restart from byte zero.
                    .create(true)
                    .truncate(true)
                    .open(&temp_path)
                    .await?;

                return Ok(Self {
                    perm_path: path,
                    temp_path: Some(temp_path),
                    file: ManuallyDrop::new(file),
                });
            }

            async fn permanent(mut self) -> std::io::Result<()> {
                let Some(temp_path) = self.temp_path.as_ref() else {
                    return Ok(());
                };
                publish_download(&mut self.file, temp_path, self.perm_path).await?;
                self.temp_path = None;
                return Ok(());
            }
        }

        impl Drop for TempFile<'_> {
            fn drop(&mut self) {
                unsafe { ManuallyDrop::drop(&mut self.file) };
                if let Some(path) = self.temp_path.take() {
                    match tokio::task::block_in_place(move || std::fs::remove_file(path)) {
                        // Cancelled as it was being put in place, which then went on
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => error(t!("error.removing_temporary"), e),
                        Ok(()) => {}
                    }
                }
            }
        }

        let req = src.timeout(DOWNLOAD_TIMEOUT).send();
        let (send, recv) = tokio::sync::watch::channel(0.0);
        let done = Arc::new(AtomicBool::new(false));
        let file = dst.as_ref().to_path_buf();

        let set_done = done.clone();
        let download = async move {
            let path = dst.as_ref();
            let req = async move {
                let resp = tokio::time::timeout(DOWNLOAD_STALL, req)
                    .await
                    .map_err(|_| anyhow::anyhow!("No answer in {DOWNLOAD_STALL:?}"))??;
                resp.error_for_status().map_err(anyhow::Error::from)
            };
            let parent = async {
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                Ok::<_, anyhow::Error>(())
            };

            let (mut resp, ()) = tokio::try_join!(req, parent)?;

            let mut temp_file = TempFile::new(path).await?;
            let expected_size = size_hint.or(resp.content_length());
            let size_hint = expected_size.map(|s| s as f64);
            let mut sha256 = sha2::Sha256::new();
            let mut md5 = md5::Md5::new();
            let mut downloaded = 0u64;

            while let Some(mut chunk) =
                tokio::time::timeout(DOWNLOAD_STALL, resp.chunk())
                    .await
                    .map_err(|_| anyhow::anyhow!("Nothing received in {DOWNLOAD_STALL:?}"))??
            {
                match &digest {
                    Some(DownloadDigest::Sha256(_)) => sha256.update(&chunk),
                    Some(DownloadDigest::Md5(_)) => md5.update(&chunk),
                    None => {}
                }
                let chunk_size = chunk.len();
                temp_file.file.write_all_buf(&mut chunk).await?;
                downloaded = downloaded.saturating_add(chunk_size as u64);
                if let Some(size_hint) = size_hint {
                    let _ = send.send(f64::clamp((downloaded as f64) / size_hint, 0.0, 1.0));
                }
            }

            if let Some(expected) = expected_size {
                anyhow::ensure!(
                    downloaded == expected,
                    "Download size mismatch: expected {expected} bytes, received {downloaded}"
                );
            }
            if let Some(digest) = digest {
                let (algorithm, expected, actual) = match digest {
                    DownloadDigest::Sha256(expected) => {
                        ("SHA-256", expected, format!("{:x}", sha256.finalize()))
                    }
                    DownloadDigest::Md5(expected) => {
                        ("MD5", expected, format!("{:x}", md5.finalize()))
                    }
                };
                anyhow::ensure!(
                    actual.eq_ignore_ascii_case(&expected),
                    "{algorithm} mismatch: expected {expected}, received {actual}"
                );
            }
            temp_file.permanent().await?;
            set_done.store(true, Ordering::Release);
            let _ = send.send(1.0);
            Ok::<_, anyhow::Error>(())
        };

        let task = tokio::task::spawn(async move {
            if let Err(e) = download.await {
                error(t!("error.download"), format!("{}: {e:#}", file.display()));
            }
        });

        return Self {
            task,
            progress: recv,
            done,
        };
    }

    #[inline]
    pub fn progress(&self) -> f64 {
        *self.progress.borrow()
    }

    /// Whether the file was put in place.
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Whether it stopped before it was done (the error was already shown).
    pub fn failed(&self) -> bool {
        self.task.is_finished() && !self.done.load(Ordering::Acquire)
    }

    /// Stops it, removing what it got. It may take a moment: it's stopped once it's `failed` (or
    /// `finished`, if it was just done).
    pub fn cancel(&self) {
        self.task.abort();
    }
}

impl Drop for Download {
    #[inline]
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;
    use std::io::{Read, Write};

    async fn checked_download(
        stale: Option<&[u8]>,
        body: &'static [u8],
        digest: Option<DownloadDigest>,
        size: Option<u64>,
        succeeds: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("model.bin");
        let temporary = destination.with_added_extension("tmp");
        if let Some(stale) = stale {
            std::fs::write(&temporary, stale).unwrap();
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(body).unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut download = Download::new(
            client.get(format!("http://{address}/model")),
            destination.clone(),
            size,
            digest,
        );
        tokio::time::timeout(Duration::from_secs(15), &mut download.task)
            .await
            .expect("download did not finish")
            .unwrap();
        server.join().unwrap();
        assert_eq!(download.done.load(Ordering::Acquire), succeeds);
        assert_eq!(download.failed(), !succeeds);
        if !succeeds {
            assert!(!destination.exists());
            assert!(!temporary.exists());
            return;
        }
        assert_eq!(download.progress(), 1.0);
        assert_eq!(std::fs::read(destination).unwrap(), body);
        assert!(!temporary.exists());
    }

    async fn download_over_temp(stale: Option<&[u8]>, body: &'static [u8]) {
        checked_download(stale, body, None, None, true).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn matching_digests_succeed() {
        for digest in [
            DownloadDigest::Sha256(
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
            ),
            DownloadDigest::Md5("900150983CD24FB0D6963F7D28E17F72".into()),
        ] {
            checked_download(None, b"abc", Some(digest), Some(3), true).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mismatched_digests_remove_download() {
        for digest in [
            DownloadDigest::Sha256("00".repeat(32)),
            DownloadDigest::Md5("00".repeat(16)),
        ] {
            checked_download(Some(b"stale"), b"abc", Some(digest), Some(3), false).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn catalog_size_mismatch_removes_download() {
        checked_download(None, b"abc", None, Some(4), false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_temp_is_truncated_before_retry() {
        download_over_temp(
            Some(b"old partial model with a trailing suffix"),
            b"new model",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn empty_response_removes_all_stale_bytes() {
        download_over_temp(Some(b"old partial model"), b"").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_creates_missing_temp_file() {
        download_over_temp(None, b"new model").await;
    }
}

#[cfg(test)]
mod download_publication_tests {
    use super::*;

    #[tokio::test]
    async fn publishes_complete_final_chunk_and_empty_download() {
        let dir = tempfile::tempdir().unwrap();
        for data in [vec![42; 128 * 1024 + 7], vec![]] {
            let temp = dir.path().join("model.tmp");
            let dest = dir.path().join("model");
            let mut file = tokio::fs::File::create(&temp).await.unwrap();
            file.write_all(&data).await.unwrap();
            assert!(!dest.exists());
            publish_download(&mut file, &temp, &dest).await.unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), data);
            assert!(!temp.exists());
            drop(file);
            std::fs::remove_file(dest).unwrap();
        }
    }

    #[tokio::test]
    async fn deferred_write_error_prevents_publication() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("model.tmp");
        let dest = dir.path().join("model");
        std::fs::write(&temp, b"partial").unwrap();
        // A read-only handle deterministically fails the background write, just as
        // a final write can fail on a full disk. Tokio initially buffers this write.
        let mut file = tokio::fs::File::open(&temp).await.unwrap();
        file.write_all(b"last chunk").await.unwrap();
        assert!(publish_download(&mut file, &temp, &dest).await.is_err());
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&temp).unwrap(), b"partial");
    }

    #[tokio::test]
    async fn rename_error_keeps_temporary_download() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("model.tmp");
        let dest = dir.path().join("missing").join("model");
        let mut file = tokio::fs::File::create(&temp).await.unwrap();
        file.write_all(b"complete").await.unwrap();
        assert!(publish_download(&mut file, &temp, &dest).await.is_err());
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&temp).unwrap(), b"complete");
    }
}

#[cfg(test)]
mod sdl_hint_tests {
    use super::*;

    #[test]
    fn configures_joystick_hints_without_lg4ff() {
        configure_sdl_hints();
        assert_eq!(
            sdl3::hint::get("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS").as_deref(),
            Some("1")
        );
        #[cfg(windows)]
        assert_eq!(
            sdl3::hint::get("SDL_JOYSTICK_DIRECTINPUT").as_deref(),
            Some("0")
        );
        assert_eq!(
            sdl3::hint::get("SDL_JOYSTICK_HIDAPI_LG4FF").as_deref(),
            Some("0")
        );
    }
}
