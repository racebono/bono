//! The Le Mans Ultimate plugin's recorder: the functions `lmu.cpp` calls, declared in `recorder.h`.
//! The plugin itself (the game's interface, and converting its data) is in `lmu.cpp`, compiled into
//! this DLL by `build.rs`.
#![cfg(windows)]

use bono_sim::{
    recorder::{self, Recorder},
    sql::EpochReason,
    sys::{bono_session_info, bono_standing, bono_telemetry},
};
use std::{
    ffi::OsString,
    num::NonZeroI64,
    os::windows::ffi::OsStringExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

mod car_numbers;
mod class_positions;
mod condition;
mod event;
mod forecast;
mod garage;
mod lap_validity;
mod rain;
mod track_limits;
mod web;

use car_numbers::CarNumbers;
use condition::VehicleCondition;
use lap_validity::LapValidity;
use rain::RainReading;
use track_limits::TrackLimits;
use web::WebPoller;

/// Total wall-clock budget `bono_lmu_close` spends waiting for all plugin threads on exit.
const CLOSE_BUDGET: Duration = Duration::from_millis(500);

/// Signals a worker thread to stop without blocking indefinitely if the OS terminated that thread
/// while it held `state`. Short-circuits repeat calls so shutdown stays within `CLOSE_BUDGET`.
pub(crate) fn signal_stop<T>(stop: &AtomicBool, state: &Mutex<T>, wake: &Condvar) {
    if stop.swap(true, Ordering::AcqRel) {
        wake.notify_all();
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(20);
    for attempt in 0u32.. {
        if !matches!(state.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    wake.notify_all();
}

/// Completion signal for bounded plugin shutdown waits.
#[derive(Default)]
pub(crate) struct ThreadExit {
    done: Arc<(Mutex<bool>, Condvar)>,
}

pub(crate) struct ExitGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        let (done, cv) = &*self.0;
        *done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    }
}

impl ThreadExit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn guard(&self) -> ExitGuard {
        ExitGuard(self.done.clone())
    }

    pub fn mark_done(&self) {
        let (done, cv) = &*self.done;
        *done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    }

    pub fn wait_and_join(&self, thread: &mut Option<JoinHandle<()>>, deadline: Instant) -> bool {
        let (done_lock, cv) = &*self.done;
        let mut done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, timeout) = cv
                .wait_timeout(done, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            done = guard;
            if timeout.timed_out() {
                break;
            }
        }
        let finished = *done;
        drop(done);
        if let Some(handle) = thread.take()
            && finished
        {
            let _ = catch_unwind(AssertUnwindSafe(|| handle.join()));
        }
        finished
    }
}

/// What `bono_lmu_recorder*` points to.
pub struct LmuRecorder {
    recorder: Recorder,
    numbers: Arc<CarNumbers>,
    track_limits: TrackLimits,
    condition: VehicleCondition,
    lap_validity: LapValidity,
    rain: RainReading,
    web: WebPoller,
    /// The game's build, from the plugin's `Startup`.
    game_build: Option<NonZeroI64>,
}

/// A client for LMU's local web API. It's on this PC: anything slow means it isn't answering, so
/// connecting, sending, waiting for the answer and reading it each get `step`. Finding the host gets
/// no timeout, and neither does the request as a whole: ureq documents that a timeout covering the
/// lookup may make it look the host up on a thread of its own, which nothing waits for and could
/// outlive the DLL. Windows answers for localhost itself. No proxy from the environment (finding
/// one is part of connecting) and no redirects, so nothing else is looked up or asked.
fn local_agent(step: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_connect(Some(step))
        .timeout_send_request(Some(step))
        .timeout_recv_response(Some(step))
        .timeout_recv_body(Some(step))
        .build()
        .into()
}

/// # Safety
/// `game_build` is the game's build from the plugin's `Startup`, 0 if it never came.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_open(game_build: i64) -> *mut LmuRecorder {
    guard(std::ptr::null_mut(), || {
        let dir = recorder::recordings_dir("lmu");
        let numbers = Arc::new(CarNumbers::default());
        match Recorder::new(dir) {
            Ok(recorder) => {
                let web = WebPoller::start(numbers.clone(), recorder.sink());
                Box::into_raw(Box::new(LmuRecorder {
                    recorder,
                    numbers,
                    track_limits: TrackLimits::default(),
                    condition: VehicleCondition::start(),
                    lap_validity: LapValidity::default(),
                    rain: RainReading::start(),
                    web,
                    game_build: NonZeroI64::new(game_build).filter(|build| build.get() > 0),
                }))
            }
            Err(_) => std::ptr::null_mut(),
        }
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_restart(recorder: *mut LmuRecorder) {
    let LmuRecorder {
        recorder,
        numbers,
        web,
        ..
    } = unsafe { &mut *recorder };
    guard((), || {
        if recorder.restart().is_ok() {
            // Rebind the web poller to the restarted recorder's new Shared queue.
            web.stop();
            if !web.wait_until(Instant::now() + Duration::from_millis(50)) {
                pin_self_dll();
            }
            *web = WebPoller::start(numbers.clone(), recorder.sink());
        }
    })
}

/// Stops all plugin threads concurrently within a single shared wall-clock budget. Returns `true`
/// if every thread joined within `budget`, or `false` if any thread was detached on timeout.
fn close_with_budget(mut lmu: LmuRecorder, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    lmu.recorder.stop();
    lmu.web.stop();
    lmu.condition.stop();
    lmu.rain.stop();

    // Bitwise `&` ensures every thread is waited/detached against the shared deadline.
    let all_stopped = lmu.recorder.wait_until(deadline)
        & lmu.web.wait_until(deadline)
        & lmu.condition.wait_until(deadline)
        & lmu.rain.wait_until(deadline);
    drop(lmu);
    all_stopped
}

fn pin_self_dll() {
    use windows_sys::Win32::{
        Foundation::HMODULE,
        System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
            GetModuleHandleExW,
        },
    };
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: `bono_lmu_close` resides in this DLL image; pinning keeps the DLL mapped until the
    // host process exits so detached threads never execute unmapped code.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            bono_lmu_close as *const () as windows_sys::core::PCWSTR,
            &mut module,
        );
    }
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`, and isn't used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_close(recorder: *mut LmuRecorder) {
    let recorder = unsafe { Box::from_raw(recorder) };
    guard((), move || {
        if !close_with_budget(*recorder, CLOSE_BUDGET) {
            pin_self_dll();
        }
    })
}

/// # Safety
/// `dir` must be valid for reads of `len` UTF-16 units.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_remove_database(dir: *const u16, len: usize) {
    let dir = unsafe { path(dir, len) };
    guard((), || recorder::remove_database(&dir))
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_wants_telemetry(
    recorder: *const LmuRecorder,
    vehicle_id: i64,
    session_time: f64,
    speed: f64,
) -> bool {
    let recorder = unsafe { &(*recorder).recorder };
    guard(false, || {
        recorder.wants_telemetry(vehicle_id, session_time, speed)
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`, and `telemetry` be valid for reads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_push_telemetry(
    recorder: *const LmuRecorder,
    telemetry: *const bono_telemetry,
) {
    let LmuRecorder {
        recorder,
        track_limits,
        condition,
        lap_validity,
        ..
    } = unsafe { &*recorder };
    let mut telemetry = unsafe { *telemetry };
    guard((), || {
        track_limits.fill_telemetry(&mut telemetry);
        lap_validity.fill_telemetry(&mut telemetry);
        let is_player = telemetry
            .vehicle_id
            .get()
            .is_some_and(|vehicle| recorder.is_player(vehicle));
        condition.fill_telemetry(&mut telemetry, is_player);
        recorder.push_telemetry(&telemetry);
        // After the telemetry, so the setup is recorded with this update's row
        if is_player && let Some(setup) = condition.take_setup() {
            recorder.push_setup(setup);
        }
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`, `session` be valid for reads and writes and
/// `standings` for reads and writes of `count` standings. They're moved out, leaving them empty
/// (every field NULL), so C++'s destructors free nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_push_scoring(
    recorder: *const LmuRecorder,
    session: *mut bono_session_info,
    standings: *mut bono_standing,
    count: usize,
) {
    let LmuRecorder {
        recorder,
        numbers,
        track_limits,
        condition,
        lap_validity,
        rain,
        game_build,
        ..
    } = unsafe { &*recorder };
    let session = std::mem::take(unsafe { &mut *session });
    let standings = match count {
        0 => Vec::new(),
        _ => unsafe { std::slice::from_raw_parts_mut(standings, count) }
            .iter_mut()
            .map(std::mem::take)
            .collect::<Vec<_>>(),
    };
    guard((), move || {
        let mut session = session;
        track_limits.fill_session(&mut session);
        rain.fill_session(&mut session);
        session.game_build = game_build.map(NonZeroI64::get).into();
        lap_validity.fill_scoring(&session, &standings);
        let mut standings = standings;
        numbers.fill(&mut standings);
        class_positions::fill(&mut standings);
        recorder.push_scoring(session, standings);
        condition.set_player(recorder.player());
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_clear(recorder: *const LmuRecorder) {
    let LmuRecorder {
        recorder,
        numbers,
        track_limits,
        condition,
        lap_validity,
        rain,
        web,
        ..
    } = unsafe { &*recorder };
    guard((), || {
        track_limits.clear();
        condition.clear();
        lap_validity.clear();
        rain.clear();
        // Hold `web.state` while bumping generation, clearing `numbers`, and clearing `recorder`
        // so neither an in-flight pre-clear fetch nor an immediate post-clear fetch can race with
        // rotation or repopulate stale weekend data.
        web.clear_with(|| {
            numbers.clear();
            recorder.clear();
        });
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_begin_session(recorder: *const LmuRecorder) {
    let LmuRecorder {
        recorder,
        track_limits,
        condition,
        lap_validity,
        rain,
        ..
    } = unsafe { &*recorder };
    guard((), || {
        // The session's rule, its scoring says again: until then, points are unknown
        track_limits.clear();
        // The last session's damage isn't this one's: it's asked again once the player drives
        condition.clear();
        // Its laps start afresh
        lap_validity.clear();
        // The new session loads with rain of its own: unknown until the web API answers for it
        rain.clear();
        recorder.begin_epoch(EpochReason::Session)
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_set_realtime(recorder: *const LmuRecorder, realtime: bool) {
    let condition = unsafe { &(*recorder).condition };
    guard((), || condition.set_realtime(realtime))
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_failed(recorder: *const LmuRecorder) -> bool {
    let recorder = unsafe { &(*recorder).recorder };
    recorder.failed()
}

unsafe fn path(dir: *const u16, len: usize) -> PathBuf {
    let dir = match len {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(dir, len) },
    };
    PathBuf::from(OsString::from_wide(dir))
}

/// A panic can't unwind into the game (it would abort it): it's caught, and `fallback` returned.
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bono_sim::sys::bono_forecast_point;

    #[test]
    fn fetch_failing_keeps_the_forecast() {
        let read = web::read_web(|| Some(vec![bono_forecast_point::default()]), || None);
        assert_eq!(read.forecast.map(|forecast| forecast.len()), Some(1));
        assert!(read.event.is_none());
    }

    #[test]
    fn a_silent_api_isnt_asked_for_the_event() {
        let read = web::read_web(|| None, || panic!("asked for the event"));
        assert!(read.forecast.is_none());
        assert!(read.event.is_none());
    }

    #[test]
    fn close_within_budget_joins_healthy_threads_fast() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let sink = recorder.sink();
        let numbers = Arc::new(CarNumbers::default());
        let lmu = LmuRecorder {
            recorder,
            numbers: numbers.clone(),
            track_limits: TrackLimits::default(),
            condition: VehicleCondition::with(Duration::from_secs(10), || None, || None),
            lap_validity: LapValidity::default(),
            rain: RainReading::with(Duration::from_secs(10), || None),
            web: web::WebPoller::with(Duration::from_secs(10), numbers, sink, |_| web::WebRead {
                cars: None,
                forecast: None,
                event: None,
            }),
            game_build: None,
        };
        let started = std::time::Instant::now();
        let all_stopped = close_with_budget(lmu, Duration::from_millis(500));
        assert!(all_stopped);
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn close_within_budget_returns_in_500ms_when_http_hangs() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let sink = recorder.sink();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let numbers = Arc::new(CarNumbers::default());
        let lmu = LmuRecorder {
            recorder,
            numbers: numbers.clone(),
            track_limits: TrackLimits::default(),
            condition: VehicleCondition::with(Duration::from_secs(10), || None, || None),
            lap_validity: LapValidity::default(),
            rain: RainReading::with(Duration::from_secs(10), || None),
            web: web::WebPoller::with(Duration::from_secs(10), numbers, sink, move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                web::WebRead {
                    cars: None,
                    forecast: None,
                    event: None,
                }
            }),
            game_build: None,
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let started = std::time::Instant::now();
        let all_stopped = close_with_budget(lmu, Duration::from_millis(500));
        let elapsed = started.elapsed();
        let _ = release_tx.send(());

        assert!(!all_stopped, "expected timeout when web poller is hung");
        assert!(
            elapsed >= Duration::from_millis(450) && elapsed < Duration::from_millis(900),
            "unexpected close duration: {elapsed:?}"
        );
    }
}
