//! Periodic LMU local web API polling (car numbers, weather forecast, event sessions & rules) on
//! its own background thread so localhost HTTP stalls never block SQLite writes or plugin shutdown.

use crate::{ThreadExit, car_numbers::CarNumbers, event, forecast};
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
    pub forecast: Option<Vec<bono_forecast_point>>,
    pub event: Option<Event>,
}

/// The forecast, and the event only if the forecast answered, so an API that doesn't answer costs
/// no more than the forecast's timeouts.
pub fn read_web(
    forecast: impl FnOnce() -> Option<Vec<bono_forecast_point>>,
    event: impl FnOnce() -> Option<Event>,
) -> WebRead {
    let forecast = forecast();
    let event = if forecast.is_some() { event() } else { None };
    WebRead { forecast, event }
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
}

pub struct WebPoller {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl WebPoller {
    pub fn start(numbers: Arc<CarNumbers>, sink: RecorderSink) -> Self {
        Self::with(
            POLL,
            sink,
            move |session_time| {
                numbers.refresh();
                read_web(
                    || forecast::fetch(session_time),
                    || event::fetch(session_time),
                )
            },
        )
    }

    pub(crate) fn with(
        poll: Duration,
        sink: RecorderSink,
        mut fetch: impl FnMut(f64) -> WebRead + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State { refresh_now: true }),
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
                    shared.run(poll, &sink, &mut fetch);
                })
                .ok()
        };
        if thread.is_none() {
            shared.exit.mark_done();
        }
        Self { shared, thread }
    }

    /// Triggers an immediate poll (e.g., after a new weekend clears earlier data).
    pub fn clear(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.refresh_now = true;
        self.shared.wake.notify_all();
    }

    /// Signals the polling thread to stop without waiting.
    pub fn stop(&self) {
        let _state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.notify_all();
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
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = catch_unwind(AssertUnwindSafe(|| thread.join()));
        }
    }
}

impl Shared {
    fn run(
        &self,
        poll: Duration,
        sink: &RecorderSink,
        fetch: &mut impl FnMut(f64) -> WebRead,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if !state.refresh_now {
                state = self
                    .wake
                    .wait_timeout_while(state, poll, |s| {
                        !self.stop.load(Ordering::Relaxed) && !s.refresh_now
                    })
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            state.refresh_now = false;
            drop(state);

            let session_time = sink.session_time();
            let read = fetch(session_time);
            if !self.stop.load(Ordering::Relaxed) {
                if let Some(points) = read.forecast {
                    sink.push_forecast(points);
                }
                if let Some(event) = read.event {
                    sink.push_event(event);
                }
            }
            state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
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
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let poller = WebPoller::with(Duration::from_secs(30), recorder.sink(), move |t| {
            calls_clone.fetch_add(1, Ordering::Relaxed);
            let mut point = bono_forecast_point::default();
            point.session_time = Some(t).into();
            point.sky_text = Some("Clear".to_owned()).into();
            let mut race = bono_event_session::default();
            race.event_order = Some(0).into();
            race.session_type = Some("race".to_owned()).into();
            race.session_number = Some(1).into();
            WebRead {
                forecast: Some(vec![point]),
                event: Some(Event {
                    sessions: vec![race],
                    rules: Vec::new(),
                }),
            }
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::Relaxed) < 1 {
            assert!(Instant::now() < deadline, "initial web poll never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        poller.clear();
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
    fn web_poller_skips_event_when_forecast_is_silent() {
        let read = read_web(|| None, || panic!("asked for the event"));
        assert!(read.forecast.is_none());
        assert!(read.event.is_none());
    }
}
