//! The Le Mans Ultimate plugin's recorder: the functions `lmu.cpp` calls, declared in `recorder.h`.
//! The plugin itself (the game's interface, and converting its data) is in `lmu.cpp`, compiled into
//! this DLL by `build.rs`.
#![cfg(windows)]

use bono_sim::{
    recorder::{self, Recorder, WebRead, WebSource},
    sql::{EpochReason, Event},
    sys::{bono_forecast_point, bono_session_info, bono_standing, bono_telemetry},
};
use std::{
    ffi::OsString,
    num::NonZeroI64,
    os::windows::ffi::OsStringExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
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

use car_numbers::CarNumbers;
use condition::VehicleCondition;
use lap_validity::LapValidity;
use rain::RainReading;
use track_limits::TrackLimits;

/// What `bono_lmu_recorder*` points to.
pub struct LmuRecorder {
    recorder: Recorder,
    numbers: Arc<CarNumbers>,
    track_limits: TrackLimits,
    condition: VehicleCondition,
    lap_validity: LapValidity,
    rain: RainReading,
    api: LocalApi,
    /// The game's build, from the plugin's `Startup`.
    game_build: Option<NonZeroI64>,
}

/// What the recorder's writer thread reads from the web API now and then. Closing the recorder
/// shuts down `api` before joining the writer on the game's thread, so remaining requests in this
/// pass are skipped and at most one in-flight connect (`CONNECT_TIMEOUT`) or active read
/// (`DEFAULT_STEP_TIMEOUT`, or ~0 ms if the peer closes on FIN) can run during shutdown.
fn web_api(numbers: Arc<CarNumbers>, api: LocalApi) -> WebSource {
    Box::new(move |session_time| {
        if api.is_stopped() {
            return WebRead {
                forecast: None,
                event: None,
            };
        }
        numbers.refresh(&api);
        read_web(
            || api.is_stopped(),
            || forecast::fetch(&api, session_time),
            || event::fetch(&api, session_time),
        )
    })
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

/// Reads both the forecast and the event independently, so one failing or unavailable endpoint
/// doesn't skip the other, stopping early if shutdown begins.
fn read_web(
    stopped: impl Fn() -> bool,
    forecast: impl FnOnce() -> Option<Vec<bono_forecast_point>>,
    event: impl FnOnce() -> Option<Event>,
) -> WebRead {
    if stopped() {
        return WebRead {
            forecast: None,
            event: None,
        };
    }
    let forecast = forecast();
    if stopped() {
        return WebRead {
            forecast: None,
            event: None,
        };
    }
    let event = event();
    if stopped() {
        return WebRead {
            forecast: None,
            event: None,
        };
    }
    WebRead { forecast, event }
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
/// `dir` must be valid for reads of `len` UTF-16 units. `game_build` is the game's build from the
/// plugin's `Startup`, 0 if it never came.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_open(
    dir: *const u16,
    len: usize,
    game_build: i64,
) -> *mut LmuRecorder {
    let dir = unsafe { path(dir, len) };
    guard(std::ptr::null_mut(), || {
        let numbers = Arc::new(CarNumbers::default());
        let api = LocalApi::new();
        match Recorder::new(dir, Some(web_api(numbers.clone(), api.clone()))) {
            Ok(recorder) => Box::into_raw(Box::new(LmuRecorder {
                recorder,
                numbers,
                track_limits: TrackLimits::default(),
                condition: VehicleCondition::start(api.clone()),
                lap_validity: LapValidity::default(),
                rain: RainReading::start(api.clone()),
                api,
                game_build: NonZeroI64::new(game_build).filter(|build| build.get() > 0),
            })),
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
        api,
        ..
    } = unsafe { &mut *recorder };
    guard((), || {
        let _ = recorder.restart(Some(web_api(numbers.clone(), api.clone())));
    })
}

/// Shuts down all local web API requests and background threads, joins them so no code remains
/// running in the DLL when `bono_lmu_close` returns, and removes the database once closed.
fn close_recorder(recorder: LmuRecorder) {
    let dir = recorder.recorder.dir().to_owned();
    // Shut down the shared local web API first so no further requests start and active sockets
    // receive FIN across the writer, damage, and rain threads. Then signal the polling threads
    // before dropping `recorder` (which joins all three threads) so any in-progress connect
    // (`CONNECT_TIMEOUT`) or silently stalled read (at most one `step`) winds down concurrently
    // instead of sequentially, and the database is closed before it's deleted.
    recorder.api.shutdown();
    recorder.condition.stop();
    recorder.rain.stop();
    drop(recorder);
    recorder::remove_database(&dir);
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`, and isn't used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_close(recorder: *mut LmuRecorder) {
    let recorder = unsafe { Box::from_raw(recorder) };
    guard((), move || close_recorder(*recorder))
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
        ..
    } = unsafe { &*recorder };
    guard((), || {
        numbers.clear();
        track_limits.clear();
        condition.clear();
        lap_validity.clear();
        rain.clear();
        recorder.clear()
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
    use bono_sim::sys::bono_event_session;
    use std::{
        io::{Read as _, Write as _},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        time::Instant,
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
        let read = read_web(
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
        let read = read_web(|| false, || None, || Some(event));
        assert!(read.forecast.is_none());
        assert_eq!(read.event.map(|event| event.sessions.len()), Some(1));
    }

    #[test]
    fn read_web_skips_remaining_fetches_once_stopped() {
        // Already stopped before starting: neither fetch runs
        let read = read_web(
            || true,
            || panic!("forecast called after stop"),
            || panic!("event called after stop"),
        );
        assert!(read.forecast.is_none());
        assert!(read.event.is_none());

        // Stopped during forecast: event is skipped and partial result is discarded
        let stop = AtomicBool::new(false);
        let read = read_web(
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
        let read = read_web(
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
        // A server that accepts the request and holds it open until it observes the client's FIN
        // (from `Agent::shutdown()`) instead of waiting out a 10 s header timeout.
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
        // A server that sends headers + partial body, then closes once it observes the client's
        // FIN (from `Agent::shutdown()`) instead of waiting out a 10 s body timeout.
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
            // Wait for the client's FIN from `api.shutdown()`, then close our side.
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
        // Even if a peer ignores our TCP FIN while a Winsock `recv()` is already blocked,
        // shutdown limits the wait to that single `recv()` step and skips every later request.
        let (url, accepted) = stalling_server(b"");
        let api = LocalApi::new();
        let second_called = Arc::new(AtomicBool::new(false));
        let worker = {
            let api = api.clone();
            let second_called = second_called.clone();
            std::thread::spawn(move || {
                read_web(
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
    fn close_recorder_cancels_in_flight_web_api_and_joins_fast() {
        let (url, accepted) = stalling_server(b"");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bono-lmu-close-test-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let api = LocalApi::new();
        let second_called = Arc::new(AtomicBool::new(false));
        let web: WebSource = {
            let api = api.clone();
            let second_called = second_called.clone();
            let url = url.clone();
            Box::new(move |_| {
                read_web(
                    || api.is_stopped(),
                    || {
                        let first = api.get_url(&url, DEFAULT_STEP_TIMEOUT);
                        assert!(first.is_none());
                        None
                    },
                    || {
                        second_called.store(true, Ordering::Relaxed);
                        None
                    },
                )
            })
        };
        let recorder = LmuRecorder {
            recorder: Recorder::new(&dir, Some(web)).unwrap(),
            numbers: Arc::new(CarNumbers::default()),
            track_limits: TrackLimits::default(),
            condition: VehicleCondition::start(api.clone()),
            lap_validity: LapValidity::default(),
            rain: RainReading::start(api.clone()),
            api,
            game_build: None,
        };

        // Trigger the writer thread's first web pass and wait for it to stall in HTTP I/O
        recorder
            .recorder
            .push_scoring(bono_session_info::default(), Vec::new());
        let _conn = accepted.recv_timeout(Duration::from_secs(5)).unwrap();

        let start = Instant::now();
        close_recorder(recorder);
        let elapsed = start.elapsed();

        let db_removed = !dir.join(recorder::DATABASE).exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(db_removed, "database should be removed after closing");
        assert!(
            !second_called.load(Ordering::Relaxed),
            "subsequent web request ran after close_recorder started"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "close_recorder waited {:?} on a stalled web API",
            elapsed
        );
    }
}
