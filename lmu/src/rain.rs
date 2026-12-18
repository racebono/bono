//! LMU's continuous rain, from its local web API: `raining` in `/rest/watch/sessionInfo`. The
//! plugin interface's rain only takes six levels, read off this smooth amount, and the engineer's
//! weather model fills the track's water with the amount itself. A thread of its own asks every
//! 2 s, so the game's threads never wait on the web API: they only take the last answer. It asks
//! only while the game sends scoring (a session is on), not at the menus or while a track loads,
//! so the game is asked no more than the rain is needed.
//!
//! The endpoint is undocumented, and doesn't always answer: not at all for minutes while a track
//! loads, an empty body at the menus, a frozen value while paused. An answer older than `STALE`
//! leaves the session's `raining` NULL rather than a guess.

use bono_sim::sys::bono_session_info;
use serde_json::Value;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// By IP: through `localhost`, a client may try IPv6 first and wait for it to fail (see
/// `times_localhost_vs_ip`).
const URL: &str = "http://127.0.0.1:6397/rest/watch/sessionInfo";
/// How often it's asked.
const POLL: Duration = Duration::from_secs(2);
/// An answer older than this isn't used: the web API stopped answering, so it may be out of date.
const STALE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct State {
    /// The last answer, and when it came
    answer: Option<(f64, Instant)>,
    /// Bumped by `clear`, so an answer asked for before it is dropped
    generation: u64,
    /// When the game last sent scoring: the web API is asked only within `STALE` of it
    scoring: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Set without the state's lock, as `VehicleCondition`'s is: a wake-up sent just before the
    /// thread waits is missed, and it stops at its next poll instead
    stop: AtomicBool,
    exit: crate::ThreadExit,
}

/// The web API's continuous rain, as of its last answer.
pub struct RainReading {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl RainReading {
    /// Starts asking the web API. If its thread can't start, the rain stays unknown.
    pub fn start() -> Self {
        // Anything slow means it isn't answering. About 3 s in all
        let agent = crate::local_agent(Duration::from_millis(750));
        Self::with(POLL, move || fetch(&agent))
    }

    pub(crate) fn with(poll: Duration, mut fetch: impl FnMut() -> Option<f64> + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("bono-lmu-rain".into())
                .spawn(move || {
                    let _signal = shared.exit.guard();
                    shared.run(poll, &mut fetch);
                })
                .ok()
        };
        if thread.is_none() {
            shared.exit.mark_done();
        }
        Self { shared, thread }
    }

    /// Forgets the last answer, and any asked for before now: a new session or event starts with
    /// rain of its own.
    pub fn clear(&self) {
        let mut state = lock(&self.shared.state);
        state.answer = None;
        state.generation = state.generation.wrapping_add(1);
    }

    /// Fills in the session's `raining`, when the web API answered recently.
    pub fn fill_session(&self, session: &mut bono_session_info) {
        self.fill_at(session, Instant::now());
    }

    fn fill_at(&self, session: &mut bono_session_info, now: Instant) {
        let answer = {
            let mut state = lock(&self.shared.state);
            state.scoring = Some(now);
            state.answer
        };
        session.raining = answer
            .filter(|(_, at)| now.saturating_duration_since(*at) < STALE)
            .map(|(raining, _)| raining)
            .into();
    }

    /// Asks the thread to stop after any request in flight, without waiting for it.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        for _ in 0..20 {
            if !matches!(
                self.shared.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.shared.wake.notify_all();
    }

    /// Waits until the polling thread finishes or `deadline` passes. Joins and returns `true` if
    /// stopped in time; otherwise detaches and returns `false`.
    pub fn wait_until(&mut self, deadline: Instant) -> bool {
        self.stop();
        self.shared.exit.wait_and_join(&mut self.thread, deadline)
    }
}

impl Drop for RainReading {
    /// Waits for the thread, as the DLL may be unloaded next. As `VehicleCondition`'s `drop`, this
    /// runs on the game's thread when the game closes: a request in flight holds it for up to the
    /// request's timeouts, about 3 s, and only if the web API stops answering just then.
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            // Caught, as in `Recorder`'s drop: joining a thread the system already ended can panic
            let _ = catch_unwind(AssertUnwindSafe(|| thread.join()));
        }
    }
}

impl Shared {
    fn run(&self, poll: Duration, fetch: &mut impl FnMut() -> Option<f64>) {
        let mut state = lock(&self.state);
        loop {
            state = self
                .wake
                .wait_timeout_while(state, poll, |_| !self.stop.load(Ordering::Relaxed))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let session_on = state.scoring.is_some_and(|at| at.elapsed() < STALE);
            if !session_on {
                continue;
            }

            // Asked without the lock: the game's threads never wait for the answer
            let generation = state.generation;
            drop(state);
            let answer = fetch();
            state = lock(&self.state);
            if let Some(raining) = answer
                && state.generation == generation
            {
                state.answer = Some((raining, Instant::now()));
            }
        }
    }
}

fn fetch(agent: &ureq::Agent) -> Option<f64> {
    let body = agent
        .get(URL)
        .call()
        .ok()?
        .body_mut()
        .read_to_string()
        .ok()?;
    parse(&body)
}

/// `{"raining": 0.147, "session": "PRACTICE1", ...}`. The web API doesn't document it: the rain
/// seen in the game stays under 1 (a storm settles about 0.68), so anything outside 0-1.5, or not
/// a number, is no answer.
fn parse(body: &str) -> Option<f64> {
    let Ok(Value::Object(json)) = serde_json::from_str::<Value>(body) else {
        return None;
    };
    json.get("raining")?
        .as_f64()
        .filter(|raining| (0.0..=1.5).contains(raining))
}

/// A panic on another thread mustn't stop the reading: the state behind the lock stays valid.
fn lock(mutex: &Mutex<State>) -> MutexGuard<'_, State> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    impl RainReading {
        /// Without its thread, holding `raining` as answered at `at`.
        fn with_last(raining: f64, at: Instant) -> Self {
            let reading = Self {
                shared: Arc::new(Shared::default()),
                thread: None,
            };
            lock(&reading.shared.state).answer = Some((raining, at));
            reading
        }
    }

    fn raining(reading: &RainReading) -> Option<f64> {
        let mut session = bono_session_info::default();
        reading.fill_session(&mut session);
        session.raining.get()
    }

    #[test]
    fn parses_raining() {
        assert_eq!(
            parse(include_str!("fixtures/session_info.json")),
            Some(0.14661759589075354)
        );
        assert_eq!(parse(r#"{"raining": 0}"#), Some(0.0));
    }

    #[test]
    fn empty_or_missing_is_none() {
        // The menus answer 200 with an empty body
        assert_eq!(parse(""), None);
        assert_eq!(parse("null"), None);
        assert_eq!(parse("[]"), None);
        assert_eq!(parse("{}"), None);
        assert_eq!(parse(r#"{"raining": null}"#), None);
        assert_eq!(parse(r#"{"raining": "x"}"#), None);
        // Outside 0..=1.5 isn't an amount of rain
        assert_eq!(parse(r#"{"raining": -0.1}"#), None);
        assert_eq!(parse(r#"{"raining": 1.6}"#), None);
    }

    #[test]
    fn fresh_reading_fills_the_session() {
        let reading = RainReading::with_last(0.2, Instant::now());
        assert_eq!(raining(&reading), Some(0.2));
    }

    #[test]
    fn stale_reading_leaves_null() {
        let reading = RainReading::with_last(0.2, Instant::now() - Duration::from_secs(6));
        assert_eq!(raining(&reading), None);
    }

    #[test]
    fn clearing_forgets_the_reading() {
        let reading = RainReading::with_last(0.2, Instant::now());
        reading.clear();
        assert_eq!(raining(&reading), None);
    }

    #[test]
    fn asks_only_while_scoring_arrives() {
        let (asked_tx, asked) = mpsc::channel();
        let reading = RainReading::with(Duration::from_millis(1), move || {
            let _ = asked_tx.send(());
            Some(0.2)
        });
        assert!(asked.recv_timeout(Duration::from_millis(100)).is_err());
        raining(&reading);
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn an_answer_asked_for_before_clearing_is_dropped() {
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel::<Option<f64>>();
        // Bounded, so a failing assertion can't leave dropping `reading` waiting on the question
        let reading = RainReading::with(Duration::from_millis(1), move || {
            let _ = asked_tx.send(());
            answer_rx
                .recv_timeout(Duration::from_secs(5))
                .ok()
                .flatten()
        });
        // A session is on
        raining(&reading);
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        reading.clear();
        answer.send(Some(0.3)).unwrap();
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(raining(&reading), None);

        // The next answer is kept, and one that doesn't come leaves it
        answer.send(Some(0.1)).unwrap();
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(raining(&reading), Some(0.1));
        answer.send(None).unwrap();
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(raining(&reading), Some(0.1));
        drop(answer);
    }

    /// Builder check, with LMU running: whether asking through `localhost` costs more than through
    /// the IP. A Python client spent about 2 s a call on a failed IPv6 attempt through `localhost`.
    /// Prints the mean of 20 calls each, through one agent each, as the poller asks:
    /// `just slot cargo test -p bono-lmu times_localhost_vs_ip -- --ignored --nocapture`
    #[test]
    #[ignore = "needs LMU running"]
    fn times_localhost_vs_ip() {
        let time = |url: &str| {
            let agent = crate::local_agent(Duration::from_millis(750));
            let start = Instant::now();
            let answered = (0..20)
                .filter(|_| {
                    agent
                        .get(url)
                        .call()
                        .ok()
                        .and_then(|mut answer| answer.body_mut().read_to_string().ok())
                        .is_some()
                })
                .count();
            (start.elapsed() / 20, answered)
        };
        let (ip, ip_answered) = time(URL);
        let (host, host_answered) = time(&URL.replace("127.0.0.1", "localhost"));
        println!("127.0.0.1: {ip:?} a call, {ip_answered}/20 answered");
        println!("localhost: {host:?} a call, {host_answered}/20 answered");
        assert_eq!(
            (ip_answered, host_answered),
            (20, 20),
            "LMU's web API didn't answer every call"
        );
    }
}
