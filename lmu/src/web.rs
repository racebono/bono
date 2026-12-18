//! Periodic LMU local web API polling (car numbers, weather forecast, event sessions & rules) on
//! its own background thread so localhost HTTP stalls never block SQLite writes or plugin shutdown.

use crate::{
    LocalApi, ThreadExit,
    car_numbers::{CarNumbers, CarSnapshot},
    event, forecast, signal_stop,
};
use bono_sim::{
    recorder::RecorderSink,
    sql::Event,
    sys::bono_forecast_point,
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_secs(30);

pub struct WebRead {
    pub cars: Option<CarSnapshot>,
    pub forecast: Option<Vec<bono_forecast_point>>,
    pub event: Option<Event>,
}

/// Reads both the forecast and the event independently, so one failing or unavailable endpoint
/// doesn't skip the other, stopping early if shutdown begins.
pub fn read_web(
    stopped: impl Fn() -> bool,
    forecast: impl FnOnce() -> Option<Vec<bono_forecast_point>>,
    event: impl FnOnce() -> Option<Event>,
) -> WebRead {
    if stopped() {
        return WebRead {
            cars: None,
            forecast: None,
            event: None,
        };
    }
    let forecast = forecast();
    if stopped() {
        return WebRead {
            cars: None,
            forecast: None,
            event: None,
        };
    }
    let event = event();
    if stopped() {
        return WebRead {
            cars: None,
            forecast: None,
            event: None,
        };
    }
    WebRead {
        cars: None,
        forecast,
        event,
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    stop: AtomicBool,
    exit: ThreadExit,
}

#[derive(Default)]
struct State {
    /// Set on startup and `clear()` so the poller fetches immediately without waiting `POLL`.
    refresh_now: bool,
    /// Bumped on `clear()` so any in-flight HTTP fetch from the previous weekend is discarded
    /// rather than written into the rotated recording.
    generation: u64,
}

pub struct WebPoller {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl WebPoller {
    pub fn start(numbers: Arc<CarNumbers>, api: LocalApi, sink: RecorderSink) -> Self {
        Self::with(POLL, numbers, sink, move |session_time| {
            if api.is_stopped() {
                return WebRead {
                    cars: None,
                    forecast: None,
                    event: None,
                };
            }
            let cars = CarNumbers::fetch(&api);
            let mut read = read_web(
                || api.is_stopped(),
                || forecast::fetch(&api, session_time),
                || event::fetch(&api, session_time),
            );
            read.cars = (!api.is_stopped()).then_some(cars).flatten();
            read
        })
    }

    pub(crate) fn with(
        poll: Duration,
        numbers: Arc<CarNumbers>,
        sink: RecorderSink,
        mut fetch: impl FnMut(f64) -> WebRead + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                refresh_now: true,
                generation: 0,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            exit: ThreadExit::new(),
        });
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("bono-lmu-web".into())
                .spawn(move || {
                    let _signal = shared.exit.guard();
                    shared.run(poll, &numbers, &sink, &mut fetch);
                })
                .ok()
        };
        if thread.is_none() {
            shared.exit.mark_done();
        }
        Self { shared, thread }
    }

    /// Invalidates any in-flight poll, runs `before_wake` while holding the poller state lock, and
    /// triggers an immediate fresh poll. Holding `state` across `before_wake` closes both the
    /// pre-clear stale-write window and the post-clear wipe window.
    pub fn clear_with(&self, before_wake: impl FnOnce()) {
        let mut state = self.shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        before_wake();
        state.refresh_now = true;
        self.shared.wake.notify_all();
    }

    /// Signals the polling thread to stop without waiting.
    pub fn stop(&self) {
        signal_stop(&self.shared.stop, &self.shared.state, &self.shared.wake);
    }

    /// Waits until the polling thread finishes or `deadline` passes. Joins and returns `true` if
    /// stopped in time; otherwise detaches and returns `false`.
    pub fn wait_until(&mut self, deadline: Instant) -> bool {
        self.stop();
        self.shared.exit.wait_and_join(&mut self.thread, deadline)
    }
}

impl Drop for WebPoller {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop();
            let _ = catch_unwind(AssertUnwindSafe(|| thread.join()));
        }
    }
}

impl Shared {
    fn run(
        &self,
        poll: Duration,
        numbers: &CarNumbers,
        sink: &RecorderSink,
        fetch: &mut impl FnMut(f64) -> WebRead,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if !state.refresh_now {
                state = self
                    .wake
                    .wait_timeout_while(state, poll, |s| {
                        !self.stop.load(Ordering::Acquire) && !s.refresh_now
                    })
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            state.refresh_now = false;
            let generation = state.generation;
            drop(state);

            let session_time = sink.session_time();
            let read = fetch(session_time);
            state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !self.stop.load(Ordering::Acquire) && state.generation == generation {
                if let Some(cars) = read.cars {
                    numbers.apply(cars);
                }
                if let Some(points) = read.forecast {
                    sink.push_forecast(points);
                }
                if let Some(event) = read.event {
                    sink.push_event(event);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bono_sim::{
        recorder::{Recorder, open_read_only},
        sys::bono_event_session,
    };
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn web_poller_pushes_forecast_and_event_and_wakes_on_clear() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let numbers = Arc::new(CarNumbers::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let poller = WebPoller::with(
            Duration::from_secs(30),
            numbers.clone(),
            recorder.sink(),
            move |t| {
                calls_clone.fetch_add(1, Ordering::Relaxed);
                let mut point = bono_forecast_point::default();
                point.session_time = Some(t).into();
                point.sky_text = Some("Clear".to_owned()).into();
                let mut race = bono_event_session::default();
                race.event_order = Some(0).into();
                race.session_type = Some("race".to_owned()).into();
                race.session_number = Some(1).into();
                WebRead {
                    cars: None,
                    forecast: Some(vec![point]),
                    event: Some(Event {
                        sessions: vec![race],
                        rules: Vec::new(),
                    }),
                }
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::Relaxed) < 1 {
            assert!(Instant::now() < deadline, "initial web poll never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        poller.clear_with(|| {});
        while calls.load(Ordering::Relaxed) < 2 {
            assert!(Instant::now() < deadline, "clear did not trigger immediate poll");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(poller);
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        let conn = open_read_only(&path).unwrap();
        let forecasts: i64 = conn
            .query_row("SELECT count(*) FROM forecast", [], |r| r.get(0))
            .unwrap();
        let events: i64 = conn
            .query_row("SELECT count(*) FROM event_session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(forecasts, 1);
        assert_eq!(events, 1);
    }

    #[test]
    fn web_poller_fetches_event_independently_when_forecast_is_silent() {
        let mut race = bono_event_session::default();
        race.session_type = Some("race".to_owned()).into();
        let read = read_web(
            || false,
            || None,
            || {
                Some(Event {
                    sessions: vec![race],
                    rules: Vec::new(),
                })
            },
        );
        assert!(read.forecast.is_none());
        assert_eq!(read.event.map(|e| e.sessions.len()), Some(1));
    }

    #[test]
    fn web_poller_drops_in_flight_fetch_and_car_numbers_when_cleared_mid_request() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let numbers = Arc::new(CarNumbers::default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();

        let poller = WebPoller::with(
            Duration::from_secs(30),
            numbers.clone(),
            recorder.sink(),
            move |t| {
                let call = calls_clone.fetch_add(1, Ordering::Relaxed);
                if call == 0 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                let mut point = bono_forecast_point::default();
                point.session_time = Some(t).into();
                point.sky_text = Some(if call == 0 { "Stale" } else { "Fresh" }.to_owned()).into();
                let cars = if call == 0 {
                    CarSnapshot::from_body(
                        r#"[{"slotID": 1, "carNumber": "99", "vehicleName": "Ferrari 499P"}]"#,
                    )
                } else {
                    None
                };
                WebRead {
                    cars,
                    forecast: Some(vec![point]),
                    event: None,
                }
            },
        );

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first fetch never started");
        poller.clear_with(|| {
            numbers.clear();
            recorder.clear();
        });
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::Relaxed) < 2 {
            assert!(Instant::now() < deadline, "post-clear fetch never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(poller);
        recorder.flush();
        let path = recorder.active_path().unwrap();
        drop(recorder);

        // Stale car number from the cleared in-flight fetch must not repopulate CarNumbers.
        let mut standing = bono_sim::sys::bono_standing::default();
        standing.vehicle_id = Some(1).into();
        standing.vehicle = Some("Ferrari 499P".to_owned()).into();
        numbers.fill(std::slice::from_mut(&mut standing));
        assert_eq!(standing.car_number.as_deref(), None);

        let conn = open_read_only(&path).unwrap();
        let skies: Vec<String> = conn
            .prepare("SELECT sky_text FROM forecast ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(skies, vec!["Fresh"]);
    }
}
