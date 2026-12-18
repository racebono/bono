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
    api: LocalApi,
    /// The game's build, from the plugin's `Startup`.
    game_build: Option<NonZeroI64>,
}

/// Origin of LMU's local web API. LMU binds IPv4-only on loopback: using the IPv4 literal avoids
/// Windows resolving `localhost` to `[::1]` first and waiting for IPv6 to refuse before falling
/// back (see `rain::tests::times_localhost_vs_ip`).
const LMU_REST_ORIGIN: &str = "http://127.0.0.1:6397";

/// Max time to establish a loopback TCP connection to LMU's local web API. A normal loopback
/// handshake completes in under a millisecond; keeping this short also bounds `bono_lmu_close`,
/// because `ureq::Agent::shutdown()` interrupts active socket reads/writes immediately but does
/// not interrupt a `connect()` already in progress (and on Windows a closed loopback port
/// otherwise retries for ~2 s before returning `ConnectionRefused`).
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);

/// Default per-phase timeout (send request, receive headers, receive body) for local web API
/// requests.
const DEFAULT_STEP_TIMEOUT: Duration = Duration::from_millis(750);

fn rest_url(path: &str) -> String {
    format!("{LMU_REST_ORIGIN}{path}")
}

/// Shared client for LMU's local web API. Clones share the underlying `ureq` connection pool and
/// cancellation flag: calling `shutdown()` refuses further requests immediately, closes idle
/// sockets, and calls `TcpStream::shutdown` on active sockets (sending FIN). On Windows, a thread
/// already inside a blocking Winsock `recv()` against a peer that ignores FIN still waits out that
/// single read's `SO_RCVTIMEO` (`step`), and an in-progress `connect()` waits at most
/// `CONNECT_TIMEOUT`; checking `stop` between phases guarantees no further phase or request runs.
///
/// It's on this PC: anything slow means it isn't answering, so connecting gets `CONNECT_TIMEOUT`
/// and sending, waiting for the answer, and reading it each get `step`. Finding the host gets no
/// timeout, and neither does the request as a whole: ureq documents that a timeout covering the
/// lookup may make it look the host up on a thread of its own, which nothing waits for and could
/// outlive the DLL. Requests go to `LMU_REST_ORIGIN` (`127.0.0.1`), an IPv4 literal, so no
/// hostname lookup is needed and Windows doesn't try IPv6 `[::1]` first against LMU's IPv4-only
/// server. No proxy from the environment (finding one is part of connecting) and no redirects, so
/// nothing else is looked up or asked.
#[derive(Clone)]
pub(crate) struct LocalApi {
    agent: ureq::Agent,
    stop: Arc<AtomicBool>,
}

impl LocalApi {
    pub(crate) fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_send_request(Some(DEFAULT_STEP_TIMEOUT))
            .timeout_recv_response(Some(DEFAULT_STEP_TIMEOUT))
            .timeout_recv_body(Some(DEFAULT_STEP_TIMEOUT))
            .build()
            .into();
        Self {
            agent,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Marks the client stopped and shuts down its shared `ureq::Agent`.
    pub(crate) fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.agent.clone().shutdown();
    }

    /// GETs `path` under `LMU_REST_ORIGIN` using `DEFAULT_STEP_TIMEOUT` per I/O phase.
    pub(crate) fn get(&self, path: &str) -> Option<String> {
        self.get_with_timeout(path, DEFAULT_STEP_TIMEOUT)
    }

    /// GETs `path` under `LMU_REST_ORIGIN` with a custom per-phase I/O timeout `step`.
    pub(crate) fn get_with_timeout(&self, path: &str, step: Duration) -> Option<String> {
        self.get_url(&rest_url(path), step)
    }

    pub(crate) fn get_url(&self, url: &str, step: Duration) -> Option<String> {
        if self.is_stopped() {
            return None;
        }
        let mut request = self.agent.get(url);
        if step != DEFAULT_STEP_TIMEOUT {
            request = request
                .config()
                .timeout_connect(Some(CONNECT_TIMEOUT.min(step)))
                .timeout_send_request(Some(step))
                .timeout_recv_response(Some(step))
                .timeout_recv_body(Some(step))
                .build();
        }
        let mut response = request.call().ok()?;
        if self.is_stopped() {
            return None;
        }
        let body = response.body_mut().read_to_string().ok()?;
        // Discard a response that raced with shutdown (including a close-delimited body woken
        // with EOF by socket shutdown).
        (!self.is_stopped()).then_some(body)
    }
}

/// # Safety
/// `game_build` is the game's build from the plugin's `Startup`, 0 if it never came.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_open(game_build: i64) -> *mut LmuRecorder {
    guard(std::ptr::null_mut(), || {
        let dir = recorder::recordings_dir("lmu");
        let numbers = Arc::new(CarNumbers::default());
        let api = LocalApi::new();
        match Recorder::new(dir) {
            Ok(recorder) => {
                let web = WebPoller::start(numbers.clone(), api.clone(), recorder.sink());
                Box::into_raw(Box::new(LmuRecorder {
                    recorder,
                    numbers,
                    track_limits: TrackLimits::default(),
                    condition: VehicleCondition::start(api.clone()),
                    lap_validity: LapValidity::default(),
                    rain: RainReading::start(api.clone()),
                    web,
                    api,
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
        api,
        ..
    } = unsafe { &mut *recorder };
    guard((), || {
        if recorder.restart().is_ok() {
            // Rebind the web poller to the restarted recorder's new Shared queue.
            web.stop();
            if !web.wait_until(Instant::now() + Duration::from_millis(50)) {
                pin_self_dll();
            }
            *web = WebPoller::start(numbers.clone(), api.clone(), recorder.sink());
        }
    })
}

/// Stops all plugin threads concurrently within a single shared wall-clock budget, cancelling
/// active local web API sockets first so healthy HTTP threads exit promptly. Returns `true` if
/// every thread joined within `budget`, or `false` if any thread was detached on timeout.
fn close_with_budget(mut lmu: LmuRecorder, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    lmu.api.shutdown();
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
    use bono_sim::{
        sql::Event,
        sys::{bono_event_session, bono_forecast_point},
    };
    use std::{
        io::{Read as _, Write as _},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    /// A server that accepts connections, optionally reads request bytes and writes `response`,
    /// then holds every connection open until the test drops the returned receiver.
    fn stalling_server(response: &'static [u8]) -> (String, mpsc::Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/rest/test", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                if !response.is_empty() {
                    let mut req = [0u8; 512];
                    let _ = stream.read(&mut req);
                    let _ = stream.write_all(response);
                    let _ = stream.flush();
                }
                if tx.send(stream).is_err() {
                    break;
                }
            }
        });
        (url, rx)
    }

    #[test]
    fn fetch_failing_keeps_the_forecast() {
        let read = web::read_web(
            || false,
            || Some(vec![bono_forecast_point::default()]),
            || None,
        );
        assert_eq!(read.forecast.map(|forecast| forecast.len()), Some(1));
        assert!(read.event.is_none());
    }

    #[test]
    fn forecast_failing_still_fetches_the_event() {
        let event = Event {
            sessions: vec![bono_event_session::default()],
            ..Event::default()
        };
        let read = web::read_web(|| false, || None, || Some(event));
        assert!(read.forecast.is_none());
        assert_eq!(read.event.map(|event| event.sessions.len()), Some(1));
    }

    #[test]
    fn read_web_skips_remaining_fetches_once_stopped() {
        // Already stopped before starting: neither fetch runs
        let read = web::read_web(
            || true,
            || panic!("forecast called after stop"),
            || panic!("event called after stop"),
        );
        assert!(read.forecast.is_none());
        assert!(read.event.is_none());

        // Stopped during forecast: event is skipped and partial result is discarded
        let stop = AtomicBool::new(false);
        let read = web::read_web(
            || stop.load(Ordering::Acquire),
            || {
                stop.store(true, Ordering::Release);
                Some(vec![bono_forecast_point::default()])
            },
            || panic!("event called after stop"),
        );
        assert!(read.forecast.is_none());
        assert!(read.event.is_none());

        // Stopped during event: both results are discarded so shutdown writes nothing
        let stop = AtomicBool::new(false);
        let read = web::read_web(
            || stop.load(Ordering::Acquire),
            || Some(vec![bono_forecast_point::default()]),
            || {
                stop.store(true, Ordering::Release);
                Some(Event::default())
            },
        );
        assert!(read.forecast.is_none());
        assert!(read.event.is_none());
    }

    #[test]
    fn rest_url_uses_ipv4_loopback_origin() {
        assert_eq!(
            rest_url("/rest/sessions/weather"),
            "http://127.0.0.1:6397/rest/sessions/weather"
        );
    }

    #[test]
    fn shutdown_sends_fin_and_interrupts_response_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/rest/test", listener.local_addr().unwrap());
        let (received_tx, received_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            received_tx.send(()).unwrap();
            while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
        });

        let api = LocalApi::new();
        let worker = {
            let api = api.clone();
            std::thread::spawn(move || api.get_url(&url, Duration::from_secs(10)))
        };

        received_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let start = Instant::now();
        api.shutdown();

        assert_eq!(worker.join().unwrap(), None);
        server.join().unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown waited {:?} for headers after FIN",
            start.elapsed()
        );
    }

    #[test]
    fn shutdown_sends_fin_and_interrupts_body_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/rest/test", listener.local_addr().unwrap());
        let (sent_tx, sent_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello")
                .unwrap();
            stream.flush().unwrap();
            sent_tx.send(()).unwrap();
            while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
        });

        let api = LocalApi::new();
        let worker = {
            let api = api.clone();
            std::thread::spawn(move || api.get_url(&url, Duration::from_secs(10)))
        };

        sent_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let start = Instant::now();
        api.shutdown();

        assert_eq!(worker.join().unwrap(), None);
        server.join().unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown waited {:?} for body read after FIN",
            start.elapsed()
        );
    }

    #[test]
    fn shutdown_bounds_silent_peer_to_one_step() {
        let (url, accepted) = stalling_server(b"");
        let api = LocalApi::new();
        let second_called = Arc::new(AtomicBool::new(false));
        let worker = {
            let api = api.clone();
            let second_called = second_called.clone();
            std::thread::spawn(move || {
                web::read_web(
                    || api.is_stopped(),
                    || {
                        assert_eq!(api.get_url(&url, Duration::from_millis(200)), None);
                        None
                    },
                    || {
                        second_called.store(true, Ordering::Relaxed);
                        None
                    },
                )
            })
        };

        let _conn = accepted.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let start = Instant::now();
        api.shutdown();

        let read = worker.join().unwrap();
        assert!(read.forecast.is_none() && read.event.is_none());
        assert!(!second_called.load(Ordering::Relaxed));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown waited {:?} on a silent peer",
            start.elapsed()
        );
    }

    #[test]
    fn shutdown_refuses_new_requests_without_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/rest/test", listener.local_addr().unwrap());

        let api = LocalApi::new();
        api.shutdown();

        let start = Instant::now();
        assert_eq!(api.get_url(&url, Duration::from_secs(5)), None);
        assert!(start.elapsed() < Duration::from_millis(100));
        assert!(listener.accept().is_err());
    }

    #[test]
    fn connect_timeout_bounds_closed_loopback_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let api = LocalApi::new();
        let url = format!("http://{addr}/rest/watch/standings");
        let start = Instant::now();
        assert_eq!(api.get_url(&url, DEFAULT_STEP_TIMEOUT), None);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "closed loopback connect waited {:?} (expected <= ~{:?})",
            start.elapsed(),
            CONNECT_TIMEOUT
        );
    }

    #[test]
    fn close_within_budget_joins_healthy_threads_fast() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let sink = recorder.sink();
        let numbers = Arc::new(CarNumbers::default());
        let api = LocalApi::new();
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
            api,
            game_build: None,
        };
        let started = std::time::Instant::now();
        let all_stopped = close_with_budget(lmu, Duration::from_millis(500));
        assert!(all_stopped);
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn close_within_budget_cancels_in_flight_web_api_and_skips_subsequent_requests() {
        let (url, accepted) = stalling_server(b"");
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let sink = recorder.sink();
        let numbers = Arc::new(CarNumbers::default());
        let api = LocalApi::new();
        let second_called = Arc::new(AtomicBool::new(false));
        let lmu = LmuRecorder {
            recorder,
            numbers: numbers.clone(),
            track_limits: TrackLimits::default(),
            condition: VehicleCondition::start(api.clone()),
            lap_validity: LapValidity::default(),
            rain: RainReading::start(api.clone()),
            web: {
                let api = api.clone();
                let second_called = second_called.clone();
                let url = url.clone();
                web::WebPoller::with(Duration::from_secs(10), numbers, sink, move |_| {
                    web::read_web(
                        || api.is_stopped(),
                        || {
                            assert_eq!(api.get_url(&url, Duration::from_millis(200)), None);
                            None
                        },
                        || {
                            second_called.store(true, Ordering::Relaxed);
                            None
                        },
                    )
                })
            },
            api,
            game_build: None,
        };

        let _conn = accepted.recv_timeout(Duration::from_secs(5)).unwrap();

        let start = Instant::now();
        let all_stopped = close_with_budget(lmu, CLOSE_BUDGET);
        let elapsed = start.elapsed();

        assert!(all_stopped, "200ms stalled web API should stop within 500ms budget");
        assert!(
            !second_called.load(Ordering::Relaxed),
            "subsequent web request ran after close_with_budget started"
        );
        assert!(
            elapsed < Duration::from_millis(450),
            "close_with_budget waited {:?} on a 200ms stalled web API",
            elapsed
        );
    }

    #[test]
    fn close_within_budget_returns_in_500ms_when_http_hangs() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let sink = recorder.sink();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let numbers = Arc::new(CarNumbers::default());
        let api = LocalApi::new();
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
            api,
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
