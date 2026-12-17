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
    sync::Arc,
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
    /// The game's build, from the plugin's `Startup`.
    game_build: Option<NonZeroI64>,
}

/// What the recorder's writer thread reads from the web API now and then. Closing the recorder waits
/// for the writer on the game's thread, so a hung web API can hold the game's exit for every
/// request's timeouts: the car numbers, the forecast and the event's two requests, about 3 s each,
/// 12 s at most. They need the writer's own thread as nothing else should wait on them, and the wait
/// only happens if the API stops answering just as the game closes.
fn web_api(numbers: Arc<CarNumbers>) -> WebSource {
    Box::new(move |session_time| {
        numbers.refresh();
        read_web(
            || forecast::fetch(session_time),
            || event::fetch(session_time),
        )
    })
}

/// Origin of LMU's local web API. LMU binds IPv4-only on loopback: using the IPv4 literal avoids
/// Windows resolving `localhost` to `[::1]` first and waiting for IPv6 to refuse before falling
/// back (see `rain::tests::times_localhost_vs_ip`).
const LMU_REST_ORIGIN: &str = "http://127.0.0.1:6397";

fn rest_url(path: &str) -> String {
    format!("{LMU_REST_ORIGIN}{path}")
}

/// Reads both the forecast and the event independently, so one failing or unavailable endpoint
/// doesn't skip the other.
fn read_web(
    forecast: impl FnOnce() -> Option<Vec<bono_forecast_point>>,
    event: impl FnOnce() -> Option<Event>,
) -> WebRead {
    WebRead {
        forecast: forecast(),
        event: event(),
    }
}

/// A client for LMU's local web API. It's on this PC: anything slow means it isn't answering, so
/// connecting, sending, waiting for the answer and reading it each get `step`. Finding the host gets
/// no timeout, and neither does the request as a whole: ureq documents that a timeout covering the
/// lookup may make it look the host up on a thread of its own, which nothing waits for and could
/// outlive the DLL. Requests go to `LMU_REST_ORIGIN` (`127.0.0.1`), an IPv4 literal, so no
/// hostname lookup is needed and Windows doesn't try IPv6 `[::1]` first against LMU's IPv4-only
/// server. No proxy from the environment (finding one is part of connecting) and no redirects, so
/// nothing else is looked up or asked.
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
        match Recorder::new(dir, Some(web_api(numbers.clone()))) {
            Ok(recorder) => Box::into_raw(Box::new(LmuRecorder {
                recorder,
                numbers,
                track_limits: TrackLimits::default(),
                condition: VehicleCondition::start(),
                lap_validity: LapValidity::default(),
                rain: RainReading::start(),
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
        recorder, numbers, ..
    } = unsafe { &mut *recorder };
    guard((), || {
        let _ = recorder.restart(Some(web_api(numbers.clone())));
    })
}

/// # Safety
/// `recorder` must come from `bono_lmu_open`, and isn't used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bono_lmu_close(recorder: *mut LmuRecorder) {
    let recorder = unsafe { Box::from_raw(recorder) };
    guard((), move || {
        let dir = recorder.recorder.dir().to_owned();
        // The damage's and the rain's threads stop first, so their requests and the writer's time
        // out together: the game waits about 12 s at most (see `web_api`), not one wait after the
        // other. Then this waits for the writer, so the database is closed before it's deleted,
        // and for those threads (see `VehicleCondition`'s and `RainReading`'s `drop`)
        recorder.condition.stop();
        recorder.rain.stop();
        drop(recorder);
        recorder::remove_database(&dir);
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

    #[test]
    fn fetch_failing_keeps_the_forecast() {
        let read = read_web(|| Some(vec![bono_forecast_point::default()]), || None);
        assert_eq!(read.forecast.map(|forecast| forecast.len()), Some(1));
        assert!(read.event.is_none());
    }

    #[test]
    fn forecast_failing_still_fetches_the_event() {
        let event = Event {
            sessions: vec![bono_event_session::default()],
            ..Event::default()
        };
        let read = read_web(|| None, || Some(event));
        assert!(read.forecast.is_none());
        assert_eq!(read.event.map(|event| event.sessions.len()), Some(1));
    }

    #[test]
    fn rest_url_uses_ipv4_loopback_origin() {
        assert_eq!(
            rest_url("/rest/sessions/weather"),
            "http://127.0.0.1:6397/rest/sessions/weather"
        );
    }
}
