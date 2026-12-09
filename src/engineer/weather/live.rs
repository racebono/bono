//! The weather as the derived thread follows it through one session: the water tracker, fed each of
//! the session's rows; the forecast on the session's own clock; the surprise of each change; and
//! the scenarios drawn at each of the player's lap starts, which the changes until the next one are
//! judged against.

use super::{
    Fitted, Forecast,
    fit::FLICKER_S,
    history::SessionLog,
    history::{Generations, SessionClock, generations, read_forecast, step_of, wet_start},
    rain::{level_of, stretch},
    scenario::{Outlook, WeatherState, is_night, outlook, predicted_track_c},
    surprise::{Change, LapDraw, Surprise, draw_lap, forecast_score, label, plan_score},
    water::{Tracker, dew_point_c, raining_or_level},
};
use rusqlite::Connection;
use std::sync::Arc;

/// Scenarios drawn at each of the player's lap starts, for the plan score and for the outlook
const SCENARIOS: usize = 300;
/// The lap-start scenarios look ahead this many times the last lap's time, so the changes until
/// the next lap start are judged against them...
const DRAW_LAPS: f64 = 2.0;
/// ...within these bounds (s): the longest without a lap time
const MIN_DRAW_S: f64 = 60.0;
const MAX_DRAW_S: f64 = 900.0;
/// The air temperature (°C) taken for a track temperature predicted without a forecast
const DEFAULT_AIR_C: f64 = 20.0;

/// One of the session's rows, as the weather reads it
#[derive(Clone, Debug, Default)]
pub struct SessionRow {
    /// Session time, never going back by less than a second (`read_cautions` holds the jitter)
    pub t: f64,
    pub cars: Option<i64>,
    pub session_type: Option<String>,
    pub phase: Option<String>,
    pub remaining: Option<f64>,
    /// The plugin's rain, 0–1
    pub rain: Option<f64>,
    /// The web API's continuous rain; none while it doesn't answer
    pub raining: Option<f64>,
    pub wetness: Option<f64>,
    pub track_c: Option<f64>,
    /// Seconds since midnight
    pub time_of_day: Option<f64>,
}

/// The weather as published for the strategy search and proactive calls. `state` and the outlook
/// are on the forecast's clock, as the scenarios run on it: session time minus the session time the
/// forecast's fractions count from (the green flag in races, else 0). `at` and the surprise's `at`
/// are session times.
#[derive(Clone, Debug)]
pub struct WeatherNow {
    /// On the track now, where every scenario starts
    pub state: WeatherState,
    /// With `model`, what the strategy search's rollouts `advance` with
    pub forecast: Forecast,
    pub model: Arc<Fitted>,
    /// The scores of the latest rain or wetness change
    pub surprise: Option<Surprise>,
    /// The rough read, drawn at the player's last lap start
    pub outlook: Option<Outlook>,
    /// The session time of `state`
    pub at: f64,
}

/// A rain change waiting out [`FLICKER_S`], scored as it was seen: one reversed within it never
/// counts, as the fits drop it too
#[derive(Clone, Debug)]
struct RainChange {
    t: f64,
    from: u8,
    scored: Surprise,
}

/// One session's weather, as its rows come in
pub struct LiveWeather {
    model: Arc<Fitted>,
    /// A row with cars loaded has been read: the ones before carry the last session's values
    loaded: bool,
    session_type: Option<String>,
    clock: SessionClock,
    /// The session time the forecast's clock starts at
    clock_start_s: f64,
    /// The newest forecast and rules as the session's rows came in: theirs (see `Generations`)
    upto: Generations,
    forecast: Forecast,
    /// The forecast generation and session type `forecast`'s points were read for
    points_of: Option<(Option<i64>, Option<String>)>,
    /// Followed from the first row with cars loaded and a wetness: without one, there's no water
    /// to follow
    tracker: Option<Tracker>,
    /// The plugin's rain level now, an index into [`LEVELS`](super::LEVELS)
    level: u8,
    raining: Option<f64>,
    track_c: Option<f64>,
    dew_c: Option<f64>,
    time_of_day: Option<f64>,
    pending: Option<RainChange>,
    /// The player's lap the scenarios were drawn at, and the scenarios
    draw: Option<(i64, LapDraw)>,
    surprise: Option<Surprise>,
    outlook: Option<Outlook>,
    /// The session's phase has read "over"
    over: bool,
    /// Its log was handed to the learning job
    learned: bool,
    /// Its log as read at the player's last lap start: what's learned from when the recording's
    /// rows are gone by the time the session's left (a new event loaded clears them)
    log: Option<SessionLog>,
}

impl LiveWeather {
    pub fn new(model: Fitted) -> Self {
        LiveWeather {
            model: Arc::new(model),
            loaded: false,
            session_type: None,
            clock: SessionClock::default(),
            clock_start_s: 0.0,
            upto: Generations::default(),
            forecast: Forecast {
                length_s: 1.0,
                points: Vec::new(),
            },
            points_of: None,
            tracker: None,
            level: 0,
            raining: None,
            track_c: None,
            dew_c: None,
            time_of_day: None,
            pending: None,
            draw: None,
            surprise: None,
            outlook: None,
            over: false,
            learned: false,
            log: None,
        }
    }

    /// The session's rows advanced: the forecast and rules written by now are the session's. The
    /// next event's can be written later, before the session's log is extracted.
    pub fn rows_advanced(&mut self, conn: &Connection) {
        match generations(conn) {
            Ok(upto) => self.upto = upto,
            Err(e) => log::debug!("The weather's forecast wasn't looked for: {e}"),
        }
    }

    /// The forecast and rules the session's log is extracted with
    pub fn upto(&self) -> Generations {
        self.upto
    }

    /// The session's phase has read "over"
    pub fn session_over(&self) -> bool {
        self.over
    }

    /// Marks the session's log as handed to the learning job: whether it wasn't yet
    pub fn learn_once(&mut self) -> bool {
        !std::mem::replace(&mut self.learned, true)
    }

    /// Keeps the session's log as read so far, for [`take_log`](Self::take_log)
    pub fn keep_log(&mut self, log: SessionLog) {
        self.log = Some(log);
    }

    /// The session's log as last kept
    pub fn take_log(&mut self) -> Option<SessionLog> {
        self.log.take()
    }

    /// Reads one of the session's rows, in order. `conn` has the recording's forecast and rules.
    pub fn row(&mut self, conn: &Connection, row: &SessionRow) {
        self.loaded |= row.cars.is_some_and(|cars| cars > 0);
        if !self.loaded {
            return;
        }
        if self.session_type.is_none() {
            self.session_type.clone_from(&row.session_type);
        }
        self.clock.row(row.t, row.remaining, row.phase.as_deref());
        self.over |= row.phase.as_deref() == Some("over");
        self.raining = row.raining;
        self.track_c = row.track_c.or(self.track_c);
        self.time_of_day = row.time_of_day.or(self.time_of_day);
        self.follow_forecast(conn, row.t);
        let level = level_of(row.rain.unwrap_or(0.0));
        let raining = raining_or_level(&self.model.rain, row.raining, row.rain);
        let dew_c = self.dew_c.unwrap_or(f64::NEG_INFINITY);
        let track_c = self.track_c_at(row.t);

        let Some(tracker) = &mut self.tracker else {
            if let Some(wetness) = row.wetness {
                let wet_start = match &self.session_type {
                    Some(session_type) => wet_start(conn, session_type, self.upto.event)
                        .unwrap_or_else(|e| {
                            log::debug!("The weather's wet start wasn't read: {e}");
                            None
                        }),
                    None => None,
                };
                let w = &self.model.water;
                self.tracker = Some(Tracker::start(
                    w,
                    row.t,
                    step_of(wetness),
                    wet_start,
                    level > 0,
                ));
                self.level = level;
            }
            return;
        };
        // A rewind or a replay: the tracker carries on from the step LMU reports, and nothing
        // drawn or waiting from before is of this timeline
        let went_back = row.t < tracker.t - 1.0;
        let step_before = tracker.step;
        let step = row.wetness.map_or(tracker.step, step_of);
        tracker.advance(&self.model.water, row.t, raining, track_c, dew_c, step);
        let step_now = tracker.step;
        if went_back {
            self.pending = None;
            self.draw = None;
            self.surprise = None;
            self.outlook = None;
            self.level = level;
            return;
        }

        if step_now != step_before {
            let change = match step_now > step_before {
                true => Change::Wetter,
                false => Change::Drier,
            };
            self.surprise = Some(self.score(change, step_now, self.level, row.t));
        }
        if level != self.level {
            let change = match (self.level, level) {
                (0, _) => Change::RainStarted,
                (_, 0) => Change::RainStopped,
                (from, to) if to > from => Change::Heavier,
                _ => Change::Lighter,
            };
            let change = RainChange {
                t: row.t,
                from: self.level,
                scored: self.score(change, level, level, row.t),
            };
            match self.pending.take() {
                // Back where it was within moments: neither counts
                Some(pending) if pending.from == level && row.t - pending.t < FLICKER_S => {}
                Some(pending) => {
                    self.surprise = Some(pending.scored);
                    self.pending = Some(change);
                }
                None => self.pending = Some(change),
            }
            self.level = level;
        } else {
            self.time_passed(row.t);
        }
    }

    /// Session time `t` has been reached: a rain change held since [`FLICKER_S`] before is scored.
    /// Called with the telemetry's time too, as a session row is written only when something in it
    /// changes.
    pub fn time_passed(&mut self, t: f64) {
        if self.pending.as_ref().is_some_and(|p| t - p.t >= FLICKER_S) {
            self.surprise = self.pending.take().map(|p| p.scored);
        }
    }

    /// The forecast on the session's clock as it stands at session time `t`: its points re-read
    /// when the generation or the session's type is new
    fn follow_forecast(&mut self, conn: &Connection, t: f64) {
        let session_type = self.session_type.as_deref().unwrap_or_default();
        let (start, length) = self.clock.clock(session_type, t);
        if start != self.clock_start_s {
            // Drawn on the old clock
            self.draw = None;
            self.clock_start_s = start;
        }
        self.forecast.length_s = length;
        let of = (self.upto.forecast, self.session_type.clone());
        if self.points_of.as_ref() != Some(&of) {
            match read_forecast(conn, session_type, self.upto.forecast) {
                Ok(points) => {
                    self.forecast.points = points;
                    self.points_of = Some(of);
                }
                Err(e) => log::debug!("The weather's forecast wasn't read: {e}"),
            }
        }
        self.dew_c = stretch(&self.forecast, t - self.clock_start_s)
            .map(|p| dew_point_c(p.air_c, p.humidity));
    }

    /// The track temperature reported last, or else predicted from the forecast in force at
    /// session time `t`
    fn track_c_at(&self, t: f64) -> f64 {
        self.track_c.unwrap_or_else(|| {
            let night = self.time_of_day.is_some_and(is_night);
            match stretch(&self.forecast, t - self.clock_start_s) {
                Some(p) => predicted_track_c(&self.model.track_c, p.air_c, p.sky, night),
                None => predicted_track_c(&self.model.track_c, DEFAULT_AIR_C, 0, night),
            }
        })
    }

    /// The scores of a change to level or step `reached` at session time `t`, the rain then at
    /// `level`: against the forecast, and against the scenarios drawn at the lap start before it
    /// (none: not judged)
    fn score(&self, change: Change, reached: u8, level: u8, t: f64) -> Surprise {
        let on_clock = t - self.clock_start_s;
        let forecast = forecast_score(&self.model, &self.forecast, change, level, on_clock);
        let plan = self
            .draw
            .as_ref()
            .and_then(|(_, draw)| plan_score(draw, change, reached, on_clock));
        Surprise {
            forecast,
            plan,
            label: label(change, &self.forecast, on_clock, forecast, plan),
            at: t,
            change,
        }
    }

    /// The player is on lap `lap`, the last finished in `last_lap_s`. At each new one, draws the
    /// scenarios the changes until the next are judged against, and the outlook. Whether it drew.
    pub fn lap_started(&mut self, lap: i64, last_lap_s: Option<f64>) -> bool {
        if self.draw.as_ref().is_some_and(|(drawn, _)| *drawn == lap) {
            return false;
        }
        let Some(state) = self.state() else {
            return false;
        };
        let horizon = last_lap_s
            .filter(|t| t.is_finite() && *t > 0.0)
            .map_or(MAX_DRAW_S, |t| {
                (DRAW_LAPS * t).clamp(MIN_DRAW_S, MAX_DRAW_S)
            });
        let rng = &mut rand::rng();
        let draw = draw_lap(&self.model, &self.forecast, &state, horizon, SCENARIOS, rng);
        self.draw = Some((lap, draw));
        self.outlook = Some(outlook(&self.model, &self.forecast, &state, SCENARIOS, rng));
        true
    }

    /// The weather on the track now, on the forecast's clock
    fn state(&self) -> Option<WeatherState> {
        let tracker = self.tracker.as_ref()?;
        Some(WeatherState {
            t: tracker.t - self.clock_start_s,
            level: self.level,
            water: tracker.water,
            step: tracker.step,
            track_c: self.track_c_at(tracker.t),
        })
    }

    /// The track's wetness now (0 to 1) by the water within LMU's step (see
    /// [`water::wetness`](super::water::wetness)); none until the water is followed
    pub fn wetness(&self) -> Option<f64> {
        let tracker = self.tracker.as_ref()?;
        Some(super::water::wetness(
            &self.model.water,
            tracker.step,
            tracker.water,
        ))
    }

    /// What's published; none until the water is followed
    pub fn now(&self) -> Option<WeatherNow> {
        let state = self.state()?;
        Some(WeatherNow {
            at: state.t + self.clock_start_s,
            state,
            forecast: self.forecast.clone(),
            model: self.model.clone(),
            surprise: self.surprise.clone(),
            outlook: self.outlook.clone(),
        })
    }

    /// The web API's rain on the last row; none when it didn't answer
    pub fn raining(&self) -> Option<f64> {
        self.raining
    }

    /// The dew point (°C) of the forecast stretch in force; none without a forecast
    pub fn dew_point_c(&self) -> Option<f64> {
        self.dew_c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::test_model::fitted;

    /// A practice row with cars loaded, dry unless changed
    fn row(t: f64) -> SessionRow {
        SessionRow {
            t,
            cars: Some(20),
            session_type: Some("practice".into()),
            phase: Some("green".into()),
            rain: Some(0.0),
            raining: Some(0.0),
            wetness: Some(0.0),
            track_c: Some(30.0),
            ..SessionRow::default()
        }
    }

    /// `like` at each of `times`
    fn rows(weather: &mut LiveWeather, times: impl IntoIterator<Item = f64>, like: SessionRow) {
        // No recording: the forecast and rules aren't found, as when the game has none
        let conn = Connection::open_in_memory().unwrap();
        for t in times {
            weather.row(&conn, &SessionRow { t, ..like.clone() });
        }
    }

    /// Every 5 s from `from` to `to`
    fn every_5_s(from: f64, to: f64) -> impl Iterator<Item = f64> {
        (0..)
            .map(move |i| from + 5.0 * f64::from(i))
            .take_while(move |t| *t <= to)
    }

    /// The plugin's `rain` and the API's `raining`
    fn raining(rain: f64, raining: Option<f64>) -> SessionRow {
        SessionRow {
            rain: Some(rain),
            raining,
            ..row(0.0)
        }
    }

    fn water(weather: &LiveWeather) -> f64 {
        weather.now().unwrap().state.water
    }

    #[test]
    fn nothing_before_cars_are_loaded() {
        let mut weather = LiveWeather::new(fitted());
        let empty = SessionRow {
            cars: Some(0),
            ..row(0.0)
        };
        rows(&mut weather, [0.0], empty);
        assert!(weather.now().is_none());
        rows(&mut weather, [10.0], row(0.0));
        let now = weather.now().unwrap();
        assert_eq!(now.state.t, 10.0);
        assert_eq!(*now.model, fitted());
    }

    #[test]
    fn api_silence_falls_back_to_the_rain_level() {
        let mut answered = LiveWeather::new(fitted());
        rows(
            &mut answered,
            every_5_s(0.0, 20.0),
            raining(0.30, Some(0.30)),
        );
        let mut silent = LiveWeather::new(fitted());
        rows(&mut silent, every_5_s(0.0, 20.0), raining(0.30, None));
        // Still under the first step's threshold, so nothing is clamped
        assert!(water(&answered) > 0.1 && water(&answered) < 1.0);
        // Level 3's typical `raining` is the API's 0.30
        assert!((water(&silent) - water(&answered)).abs() < 1e-9);
        assert_eq!(silent.raining(), None);
    }

    #[test]
    fn water_holds_while_the_clock_stands_still() {
        let mut weather = LiveWeather::new(fitted());
        rows(
            &mut weather,
            every_5_s(0.0, 20.0),
            raining(0.30, Some(0.30)),
        );
        let before = water(&weather);
        rows(&mut weather, [20.0, 20.0, 20.0], raining(0.30, Some(0.30)));
        assert_eq!(water(&weather), before);
    }

    #[test]
    fn clock_going_back_restarts_from_the_reported_step() {
        let mut weather = LiveWeather::new(fitted());
        let wet = SessionRow {
            wetness: Some(0.125),
            ..raining(0.30, Some(0.30))
        };
        rows(&mut weather, every_5_s(0.0, 600.0), wet.clone());
        weather.lap_started(1, Some(100.0));
        let wetter = SessionRow {
            wetness: Some(0.4),
            ..wet.clone()
        };
        rows(&mut weather, [602.0], wetter);
        let published = weather.now().unwrap();
        assert!(published.surprise.is_some() && published.outlook.is_some());
        // Heavier rain, still waiting out the flicker window when the clock goes back
        let heavier = SessionRow {
            rain: Some(0.50),
            ..wet
        };
        rows(&mut weather, [605.0], heavier);
        assert_eq!(weather.now().unwrap().state.step, 2);

        rows(&mut weather, [100.0], row(0.0));
        let now = weather.now().unwrap();
        assert_eq!(
            (now.state.t, now.state.step, now.state.level),
            (100.0, 0, 0)
        );
        assert_eq!(now.state.water, 0.0);
        // Nothing scored or drawn before is of the new timeline
        assert!(now.surprise.is_none() && now.outlook.is_none());
        // Nor is anything waiting from before scored on it
        rows(&mut weather, every_5_s(105.0, 200.0), row(0.0));
        assert!(weather.now().unwrap().surprise.is_none());
    }

    #[test]
    fn a_rain_flicker_is_not_scored() {
        let mut weather = LiveWeather::new(fitted());
        rows(&mut weather, every_5_s(0.0, 100.0), row(0.0));
        // Rain for 5 s, then dry again
        rows(&mut weather, [105.0], raining(0.05, Some(0.05)));
        rows(&mut weather, every_5_s(110.0, 200.0), row(0.0));
        assert!(weather.now().unwrap().surprise.is_none());

        // Rain that stays is scored once it has held for the flicker window, at its start, with
        // or without another row
        rows(&mut weather, [300.0, 305.0], raining(0.15, Some(0.15)));
        weather.time_passed(309.0);
        assert!(weather.now().unwrap().surprise.is_none());
        weather.time_passed(310.0);
        let surprise = weather.now().unwrap().surprise.unwrap();
        assert_eq!((surprise.change, surprise.at), (Change::RainStarted, 300.0));
        // Nothing to be surprised against: no forecast, and no scenarios drawn
        assert_eq!((surprise.forecast, surprise.plan), (0.0, None));
        assert_eq!(surprise.label, "rain, no forecast");
    }

    #[test]
    fn a_held_rain_change_is_judged_against_the_draw_before_it() {
        let mut weather = LiveWeather::new(fitted());
        rows(&mut weather, every_5_s(0.0, 100.0), row(0.0));
        weather.lap_started(1, Some(100.0));
        rows(&mut weather, [105.0], raining(0.15, Some(0.15)));
        // A dry forecast's scenarios hardly ever rain within the lap
        let before = weather.pending.as_ref().unwrap().scored.plan.unwrap();
        assert!(before > 0.5, "{before}");
        // A lap starts while the change waits out the flicker window: it's still judged against
        // the scenarios drawn before it, not ones drawn from the rain it brought
        weather.lap_started(2, Some(100.0));
        weather.time_passed(115.0);
        assert_eq!(weather.now().unwrap().surprise.unwrap().plan, Some(before));
    }

    #[test]
    fn race_clock_counts_from_the_green_flag() {
        let mut weather = LiveWeather::new(fitted());
        let race = |t: f64, phase: &str, rain: f64| SessionRow {
            session_type: Some("race".into()),
            phase: Some(phase.into()),
            remaining: Some(if t < 50.0 { 1800.0 } else { 1850.0 - t }),
            ..raining(rain, Some(rain))
        };
        for (t, phase) in [(0.0, "grid_walk"), (50.0, "green"), (100.0, "green")] {
            rows(&mut weather, [t], race(t, phase, 0.0));
        }
        let now = weather.now().unwrap();
        assert_eq!((now.at, now.state.t), (100.0, 50.0));
        assert_eq!(now.forecast.length_s, 1800.0);
        // A change's time is a session time, as `at`
        rows(&mut weather, [200.0, 210.0], race(200.0, "green", 0.15));
        assert_eq!(weather.now().unwrap().surprise.unwrap().at, 200.0);
    }

    #[test]
    fn scenarios_are_drawn_once_per_lap() {
        let mut weather = LiveWeather::new(fitted());
        weather.lap_started(1, None);
        assert!(
            weather.draw.is_none(),
            "nothing to draw from before the water is followed"
        );
        rows(&mut weather, every_5_s(0.0, 100.0), row(0.0));
        weather.lap_started(1, Some(100.0));
        assert_eq!(weather.draw.as_ref().map(|(lap, _)| *lap), Some(1));
        assert!(weather.now().unwrap().outlook.is_some());

        weather.outlook = None;
        weather.lap_started(1, Some(100.0));
        assert!(weather.outlook.is_none(), "drawn again on the same lap");
        weather.lap_started(2, Some(100.0));
        assert_eq!(weather.draw.as_ref().map(|(lap, _)| *lap), Some(2));
        assert!(weather.outlook.is_some());
    }
}
