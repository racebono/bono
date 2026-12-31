//! What the model learns from: each finished session's weather log, kept in a history file, and
//! the numbers fitted on it, kept in a second one. Both live in Bono's data folder; a fresh
//! install starts from the calibration sessions and numbers shipped with Bono.

use super::{Fitted, Forecast, ForecastPoint, STEPS, rain::level_of};
use bono_sim::sql::Epoch;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

/// The calibration sessions shipped with Bono (`scripts/weather_history.py`)
const SHIPPED_HISTORY: &str = include_str!("shipped_history.jsonl");
/// The numbers fitted on them (`fit.rs`'s `writes_shipped_fitted`)
const SHIPPED_FITTED: &str = include_str!("shipped_fitted.json");

const HISTORY_FILE: &str = "history.jsonl";
const FITTED_FILE: &str = "fitted.json";

/// Rows this close after the first one still describe the load: their values replace the first's
/// (the first can be stale, left over from the previous session)
const LOAD_S: f64 = 0.5;
/// `raining` is kept when it moves this far from the last kept value...
const RAINING_MOVE: f64 = 0.002;
/// ...or this long after it
const RAINING_GAP_S: f64 = 30.0;
/// Temperatures (°C) are kept when they move this far, or this long after the last kept one
const TEMP_MOVE_C: f64 = 0.1;
const SLOW_GAP_S: f64 = 300.0;
/// Air and humidity for forecast points that lack them: every recorded forecast had 55%
const DEFAULT_AIR_C: f64 = 20.0;
const DEFAULT_HUMIDITY: f64 = 0.55;
/// The longest rain without `raining` between two answers that's filled from them. Before the first
/// answer and after the last there's no limit: the fits hold the nearest one, and a session's first
/// rows never have it (the plugin asks only once scoring arrives, up to minutes after a load).
const MAX_RAINING_GAP_S: f64 = 60.0;
/// A race's phases before its green flag. A race whose rows start at or after the green flag was
/// joined late: its clock start and length can't be told, so it isn't learned from.
const BEFORE_GREEN: [&str; 5] = [
    "before_start",
    "reconnaissance",
    "grid_walk",
    "formation_lap",
    "countdown",
];

/// One session's weather, as the model learns from it. Times are session times (s).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionLog {
    pub track: Option<String>,
    pub session_type: String,
    /// The timed length the forecast's fractions are of: from the green flag in races
    pub length_s: f64,
    /// The session time the forecast's fractions count from: the green flag in races, else 0
    pub clock_start_s: f64,
    /// The last recorded session time
    pub end_s: f64,
    pub game_build: Option<i64>,
    pub time_scale: Option<String>,
    pub timescaled_weather: Option<String>,
    /// LMU's "wet at start" setting; `None` when it's the default or unknown
    pub wet_start: Option<f64>,
    pub forecast: Vec<ForecastPoint>,
    /// The plugin's rain level (index into [`LEVELS`](super::LEVELS)) at the first row, then at
    /// each change
    pub levels: Vec<(f64, u8)>,
    /// The web API's continuous rain, downsampled. Rain without it is left to interpolation, up to
    /// [`MAX_RAINING_GAP_S`] at a stretch between answers; `None` past that, or when it never
    /// answered in rain.
    pub raining: Option<Vec<(f64, f64)>>,
    /// LMU's wetness step (index into [`STEPS`]) at the first row, then at each change
    pub steps: Vec<(f64, u8)>,
    pub track_c: Vec<(f64, f64)>,
    pub air_c: Vec<(f64, f64)>,
    /// Seconds since midnight
    pub time_of_day: Vec<(f64, f64)>,
    pub cars: Vec<(f64, u32)>,
    /// True only for the sessions shipped with Bono
    pub calibration: bool,
}

impl SessionLog {
    /// The session's forecast, on its own clock: session time minus `clock_start_s`
    pub fn forecast(&self) -> Forecast {
        Forecast {
            length_s: self.length_s,
            points: self.forecast.clone(),
        }
    }

    /// Whether it's a log of the same session: the same track, kind and game build, starting at the
    /// same session time and time of day. Bono restarted mid-session logs it twice, the second time
    /// longer.
    pub fn same_session(&self, other: &SessionLog) -> bool {
        let identity = |log: &SessionLog| {
            (
                log.track.clone(),
                log.session_type.clone(),
                log.game_build,
                log.levels.first().map(|&(t, _)| t),
                log.time_of_day.first().map(|&(_, time_of_day)| time_of_day),
            )
        };
        identity(self) == identity(other)
    }

    /// The session started in rain, recorded from its load
    pub fn raining_at_load(&self) -> bool {
        self.levels
            .first()
            .is_some_and(|&(t, level)| t < 1.0 && level > 0)
    }
}

/// The value of a series at `t`: the last sample at or before it, or the first
pub fn value_at<T: Copy>(series: &[(f64, T)], t: f64) -> Option<T> {
    let after = series.partition_point(|&(at, _)| at <= t);
    series.get(after.saturating_sub(1)).map(|&(_, value)| value)
}

/// Appends a sample of a changing value, kept when it's the first, it moved at least `min_move`
/// from the last kept one, or `max_gap` seconds passed since it. A sample within [`LOAD_S`] of
/// the first replaces it.
fn keep(series: &mut Vec<(f64, f64)>, t: f64, value: f64, min_move: f64, max_gap: f64) {
    match series.as_mut_slice() {
        [] => series.push((t, value)),
        [first] if t <= first.0 + LOAD_S => first.1 = value,
        [.., last] if (value - last.1).abs() >= min_move || t - last.0 >= max_gap => {
            series.push((t, value));
        }
        _ => {}
    }
}

/// Appends a step or level when it changes. One within [`LOAD_S`] of the first replaces it.
fn keep_change<T: Copy + PartialEq>(series: &mut Vec<(f64, T)>, t: f64, value: T) {
    match series.as_mut_slice() {
        [] => series.push((t, value)),
        [first] if t <= first.0 + LOAD_S => first.1 = value,
        [.., last] if last.1 != value => series.push((t, value)),
        _ => {}
    }
}

/// The nearest of LMU's wetness [`STEPS`], as an index
pub fn step_of(wetness: f64) -> u8 {
    let mut nearest = 0;
    for (i, step) in STEPS.iter().enumerate() {
        if (wetness - step).abs() < (wetness - STEPS[nearest]).abs() {
            nearest = i;
        }
    }
    nearest as u8
}

/// The newest forecast and event (rules) generations in a recording. Taken while a session's rows
/// are coming in, they tie the forecast and rules to that session: the next event's can be written
/// before the session's log is extracted, and nothing else in the recording says which came first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Generations {
    pub forecast: Option<i64>,
    pub event: Option<i64>,
}

/// Whether any attached schema has a table named `name` (older recordings lack `event_*` tables)
fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM pragma_table_list WHERE name = ?1")?
        .exists([name])
}

/// The recording's newest generations (see [`Generations`])
pub fn generations(conn: &Connection) -> rusqlite::Result<Generations> {
    let forecast = if table_exists(conn, "forecast")? {
        conn.prepare_cached("SELECT generation FROM forecast ORDER BY id DESC LIMIT 1")?
            .query_row([], |row| row.get(0))
            .optional()?
            .flatten()
    } else {
        None
    };
    let event = if table_exists(conn, "event_session")? && table_exists(conn, "event_rule")? {
        bono_sim::sql::newest_event_generation(conn)?
    } else {
        None
    };
    Ok(Generations { forecast, event })
}

/// The `session` column `name` for a SELECT: recordings from before it read it as NULL
pub fn session_column(conn: &Connection, name: &str) -> rusqlite::Result<String> {
    Ok(if conn.column_exists(None, "session", name)? {
        name.to_owned()
    } else {
        format!("NULL AS {name}")
    })
}

/// When a session's forecast clock starts and how long it runs, from its rows in order: the
/// forecast's fractions are of the timed length, in races from the green flag
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionClock {
    /// The first green row's session time and time remaining
    green: Option<(f64, Option<f64>)>,
    /// A row from before the green flag was seen
    before_green: bool,
    /// The session time the clock runs out at: Bono may have attached after the start
    clock_end: Option<f64>,
}

impl SessionClock {
    /// Reads a row: its session time, time remaining and phase
    pub fn row(&mut self, t: f64, remaining: Option<f64>, phase: Option<&str>) {
        // After the end the time remaining reads 0, which says nothing
        if let Some(end) = remaining.filter(|&r| r > 0.0).map(|r| t + r) {
            self.clock_end = Some(self.clock_end.map_or(end, |e| e.max(end)));
        }
        if self.green.is_none() {
            match phase {
                Some("green") => self.green = Some((t, remaining)),
                Some(phase) if BEFORE_GREEN.contains(&phase) => self.before_green = true,
                _ => {}
            }
        }
    }

    /// A race whose rows start at or after its green flag: its clock start and length can't be
    /// told
    pub fn joined_late(&self, session_type: &str) -> bool {
        session_type == "race" && !self.before_green
    }

    /// The session time the forecast's clock starts at, and the length its fractions are of, for a
    /// session of `session_type` whose rows have run to `end_s`
    pub fn clock(&self, session_type: &str, end_s: f64) -> (f64, f64) {
        let race_green = self.green.filter(|_| session_type == "race");
        let start = race_green.map_or(0.0, |(t, _)| t);
        let length = race_green
            .and_then(|(_, remaining)| remaining)
            .or(self.clock_end)
            .filter(|length| *length > 0.0)
            .unwrap_or((end_s - start).max(1.0));
        (start, length)
    }
}

/// One `session` table row fed incrementally into [`SessionLogBuilder`].
#[derive(Clone, Copy, Debug)]
pub struct SessionLogRow<'a> {
    pub t: f64,
    pub session_type: Option<&'a str>,
    pub track: Option<&'a str>,
    pub time_remaining: Option<f64>,
    pub phase: Option<&'a str>,
    pub vehicle_count: Option<i64>,
    pub rain: Option<f64>,
    pub raining: Option<f64>,
    pub wetness: Option<f64>,
    pub track_c: Option<f64>,
    pub air_c: Option<f64>,
    pub time_of_day: Option<f64>,
    pub game_build: Option<i64>,
}

/// Incremental builder for [`SessionLog`] so streaming readers (`derived::Stream`) accumulate
/// weather series as `session` rows arrive instead of rescanning the full epoch on every lap start.
#[derive(Clone, Debug, Default)]
pub struct SessionLogBuilder {
    track: Option<String>,
    session_type: Option<String>,
    game_build: Option<i64>,
    end_s: f64,
    levels: Vec<(f64, u8)>,
    steps: Vec<(f64, u8)>,
    track_c: Vec<(f64, f64)>,
    air_c: Vec<(f64, f64)>,
    time_of_day: Vec<(f64, f64)>,
    cars: Vec<(f64, u32)>,
    clock: SessionClock,
    loaded: bool,
    raining: Vec<(f64, f64)>,
    gap_from: Option<f64>,
    longest_gap: f64,
    answered: bool,
}

impl SessionLogBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn push_row(&mut self, row: &SessionLogRow<'_>) {
        let t = row.t;
        // Rows before the cars load carry the previous session's values
        self.loaded |= row.vehicle_count.is_some_and(|cars| cars > 0);
        if !self.loaded {
            return;
        }
        if self.session_type.is_none() {
            self.session_type = row.session_type.map(ToOwned::to_owned);
        }
        if self.track.is_none() {
            self.track = row.track.map(ToOwned::to_owned);
        }
        self.clock.row(t, row.time_remaining, row.phase);
        if let Some(build) = row.game_build {
            self.game_build = Some(build);
        }

        let level = level_of(row.rain.unwrap_or(0.0));
        keep_change(&mut self.levels, t, level);
        // The plugin reads 0 only while `raining` is under 0.001, so a dry row without it is 0. A
        // rainy one is left out: the fits interpolate between the answers around it
        let value = match row.raining {
            Some(value) => {
                self.answered = true;
                Some(value)
            }
            None if level == 0 => Some(0.0),
            None => None,
        };
        match value {
            Some(value) => {
                keep(&mut self.raining, t, value, RAINING_MOVE, RAINING_GAP_S);
                if let Some(from) = self.gap_from.take() {
                    self.longest_gap = self.longest_gap.max(t - from);
                }
            }
            // Counted only between answers; one still open at the end isn't
            None if !self.raining.is_empty() => {
                self.gap_from.get_or_insert(t);
            }
            None => {}
        }
        if let Some(wetness) = row.wetness {
            keep_change(&mut self.steps, t, step_of(wetness));
        }
        if let Some(track_c) = row.track_c {
            keep(&mut self.track_c, t, track_c, TEMP_MOVE_C, SLOW_GAP_S);
        }
        if let Some(air_c) = row.air_c {
            keep(&mut self.air_c, t, air_c, TEMP_MOVE_C, SLOW_GAP_S);
        }
        if let Some(time_of_day) = row.time_of_day {
            keep(
                &mut self.time_of_day,
                t,
                time_of_day,
                f64::INFINITY,
                SLOW_GAP_S,
            );
        }
        if let Some(cars) = row
            .vehicle_count
            .and_then(|cars| u32::try_from(cars).ok())
        {
            keep_change(&mut self.cars, t, cars);
        }
        self.end_s = t;
    }

    pub fn finish(
        &self,
        conn: &Connection,
        upto: Generations,
    ) -> rusqlite::Result<Option<SessionLog>> {
        if !self.loaded {
            return Ok(None);
        }
        let session_type = self.session_type.clone().unwrap_or_default();
        if self.clock.joined_late(&session_type) {
            return Ok(None);
        }
        let rained = self.levels.iter().any(|&(_, level)| level > 0);
        let raining = (self.longest_gap <= MAX_RAINING_GAP_S && (self.answered || !rained))
            .then(|| self.raining.clone());
        let (clock_start_s, length_s) = self.clock.clock(&session_type, self.end_s);

        let forecast = read_forecast(conn, &session_type, upto.forecast)?;
        let rule = |name: &str, st: Option<&str>| read_rule(conn, name, st, upto.event);
        let wet_start = wet_start(conn, &session_type, upto.event)?;
        let time_scale = rule("time_scale", None)?;
        let timescaled_weather = rule("timescaled_weather", None)?;
        Ok(Some(SessionLog {
            track: self.track.clone(),
            session_type,
            length_s,
            clock_start_s,
            end_s: self.end_s,
            game_build: self.game_build,
            time_scale,
            timescaled_weather,
            wet_start,
            forecast,
            levels: self.levels.clone(),
            raining,
            steps: self.steps.clone(),
            track_c: self.track_c.clone(),
            air_c: self.air_c.clone(),
            time_of_day: self.time_of_day.clone(),
            cars: self.cars.clone(),
            calibration: false,
        }))
    }
}

/// The weather log of `epoch`'s session, from the recording on `conn` (attached or not), with the
/// forecast and rules of `upto` or older. Reads only the columns it needs, once, downsampling as it
/// goes. `None` when the epoch has no rows with cars loaded.
pub fn extract(
    conn: &Connection,
    epoch: &Epoch,
    upto: Generations,
) -> rusqlite::Result<Option<SessionLog>> {
    let sql = format!(
        "SELECT session_time, session_type, track, time_remaining, phase, vehicle_count, rain, \
         {raining}, track_wetness_average, track_temperature, ambient_temperature, time_of_day, \
         {game_build} FROM session \
         WHERE id >= ?1 AND (?2 IS NULL OR epoch = ?2) AND session_time IS NOT NULL ORDER BY id",
        raining = session_column(conn, "raining")?,
        game_build = session_column(conn, "game_build")?,
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![epoch.session_from, epoch.id])?;

    let mut builder = SessionLogBuilder::new();
    while let Some(row) = rows.next()? {
        let session_type: Option<String> = row.get(1)?;
        let track: Option<String> = row.get(2)?;
        let phase: Option<String> = row.get(4)?;
        builder.push_row(&SessionLogRow {
            t: row.get(0)?,
            session_type: session_type.as_deref(),
            track: track.as_deref(),
            time_remaining: row.get(3)?,
            phase: phase.as_deref(),
            vehicle_count: row.get(5)?,
            rain: row.get(6)?,
            raining: row.get(7)?,
            wetness: row.get(8)?,
            track_c: row.get(9)?,
            air_c: row.get(10)?,
            time_of_day: row.get(11)?,
            game_build: row.get(12)?,
        });
    }
    drop(rows);
    drop(stmt);
    builder.finish(conn, upto)
}

/// The points for `session_type` of forecast generation `generation` (none: no points)
pub fn read_forecast(
    conn: &Connection,
    session_type: &str,
    generation: Option<i64>,
) -> rusqlite::Result<Vec<ForecastPoint>> {
    if generation.is_none() || !table_exists(conn, "forecast")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT session_fraction, sky, rain_chance, temperature, humidity FROM forecast \
         WHERE session_type = ?1 AND session_fraction IS NOT NULL AND generation = ?2 \
         ORDER BY session_fraction",
    )?;
    stmt.query_map(rusqlite::params![session_type, generation], |row| {
        Ok(ForecastPoint {
            fraction: row.get(0)?,
            sky: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
            rain_chance: row.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
            air_c: row.get::<_, Option<f64>>(3)?.unwrap_or(DEFAULT_AIR_C),
            humidity: row.get::<_, Option<f64>>(4)?.unwrap_or(DEFAULT_HUMIDITY),
        })
    })?
    .collect()
}

/// LMU's "wet at start" setting for `session_type` in event set `generation`; `None` when it's
/// the default or unknown
pub fn wet_start(
    conn: &Connection,
    session_type: &str,
    generation: Option<i64>,
) -> rusqlite::Result<Option<f64>> {
    let value = read_rule(conn, "wet_start", Some(session_type), generation)?;
    Ok(value.and_then(|v| v.parse().ok()))
}

/// Rule `name` for `session_type` (`None`: the event-wide rule) in event set `generation` (none:
/// no rules). A set can have sessions and no rules: then it has none, whatever older sets said.
fn read_rule(
    conn: &Connection,
    name: &str,
    session_type: Option<&str>,
    generation: Option<i64>,
) -> rusqlite::Result<Option<String>> {
    if !table_exists(conn, "event_rule")? {
        return Ok(None);
    }
    conn.prepare_cached(
        "SELECT value FROM event_rule WHERE name = ?1 AND session_type IS ?2 \
         AND generation = ?3 LIMIT 1",
    )?
    .query_row(rusqlite::params![name, session_type, generation], |row| {
        row.get(0)
    })
    .optional()
    .map(Option::flatten)
}

/// Whether a session teaches the model anything: any chance of rain in its forecast, or any rain
/// or wetness. A dry session under a wet forecast is evidence against rain.
pub fn worth_keeping(log: &SessionLog) -> bool {
    log.forecast.iter().any(|p| p.rain_chance > 0.0)
        || log.levels.iter().any(|&(_, level)| level > 0)
        || log.steps.iter().any(|&(_, step)| step > 0)
}

/// Appends `log` to the history in `dir` as one JSON line, then flushes, unless the history has
/// the same session already, as long or longer. Whether it was appended. A broken last line, left
/// by a crash mid-append, is ended first so it doesn't swallow this one.
pub fn append(dir: &Path, log: &SessionLog) -> io::Result<bool> {
    let kept = read_logs(&fs::read(dir.join(HISTORY_FILE)).unwrap_or_default());
    if kept
        .iter()
        .any(|other| other.same_session(log) && other.end_s >= log.end_s)
    {
        return Ok(false);
    }
    fs::create_dir_all(dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(dir.join(HISTORY_FILE))?;
    let mut line = serde_json::to_string(log)?;
    line.push('\n');
    if file.metadata()?.len() > 0 {
        let mut last = [0u8];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            line.insert(0, '\n');
        }
    }
    file.write_all(line.as_bytes())?;
    file.flush()?;
    Ok(true)
}

/// The shipped calibration sessions, then the local history in `dir`, keeping only the longest log
/// of each session in it. A missing or unreadable file adds nothing.
pub fn load_history(dir: &Path) -> Vec<SessionLog> {
    let local = read_logs(&fs::read(dir.join(HISTORY_FILE)).unwrap_or_default());
    let longest = |i: usize, log: &SessionLog| {
        !local.iter().enumerate().any(|(j, other)| {
            other.same_session(log)
                && (other.end_s > log.end_s || (other.end_s == log.end_s && j < i))
        })
    };
    let local = local
        .iter()
        .enumerate()
        .filter(|&(i, log)| longest(i, log))
        .map(|(_, log)| log.clone())
        .collect::<Vec<_>>();
    let mut history = read_logs(SHIPPED_HISTORY.as_bytes());
    history.extend(local);
    history
}

/// The logs in a history file's bytes. Lines that don't parse are skipped, as bytes: a line torn
/// mid-character isn't UTF-8, and mustn't cost the others.
fn read_logs(bytes: &[u8]) -> Vec<SessionLog> {
    bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| match serde_json::from_slice(line) {
            Ok(log) => Some(log),
            Err(e) => {
                if !line.iter().all(u8::is_ascii_whitespace) {
                    log::warn!("weather history: skipping a line that doesn't read: {e}");
                }
                None
            }
        })
        .collect()
}

/// The numbers shipped with Bono
pub fn shipped_fitted() -> Fitted {
    // Pinned by `shipped_files_load`
    serde_json::from_str(SHIPPED_FITTED).expect("the shipped weather numbers read")
}

/// The numbers saved in `dir`, or the shipped ones when there are none or they don't read
pub fn load_fitted(dir: &Path) -> Fitted {
    let path = dir.join(FITTED_FILE);
    let saved = match File::open(&path) {
        Ok(file) => serde_json::from_reader(io::BufReader::new(file)).map_err(io::Error::from),
        Err(e) => Err(e),
    };
    saved.unwrap_or_else(|e| {
        if e.kind() != io::ErrorKind::NotFound {
            log::warn!(
                "weather numbers in {}: {e}; using the shipped ones",
                path.display()
            );
        }
        shipped_fitted()
    })
}

/// Saves `m` in `dir`: written to a temporary file, then renamed over the old one, so a crash
/// leaves either the old numbers or the new
pub fn save_fitted(dir: &Path, m: &Fitted) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!("{FITTED_FILE}.tmp"));
    let mut file = File::create(&temp)?;
    file.write_all(serde_json::to_string_pretty(m)?.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, dir.join(FITTED_FILE))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bono_sim::sql::{EpochReason, active_epoch, begin_epoch, create_tables};
    use rusqlite::params;

    /// A dry practice log under a flat forecast at `chance`
    pub fn dry_log(chance: f64) -> SessionLog {
        SessionLog {
            track: Some("Imola".into()),
            session_type: "practice".into(),
            length_s: 1800.0,
            clock_start_s: 0.0,
            end_s: 1800.0,
            game_build: Some(14200),
            time_scale: None,
            timescaled_weather: None,
            wet_start: None,
            forecast: [0.0, 0.25, 0.5, 0.75, 1.0]
                .map(|fraction| ForecastPoint {
                    fraction,
                    sky: if chance > 0.0 { 6 } else { 1 },
                    rain_chance: chance,
                    air_c: 20.0,
                    humidity: 0.55,
                })
                .to_vec(),
            levels: vec![(0.0, 0)],
            raining: Some(vec![(0.0, 0.0)]),
            steps: vec![(0.0, 0)],
            track_c: vec![(0.0, 35.0)],
            air_c: vec![(0.0, 20.0)],
            // A session of its own for each chance
            time_of_day: vec![(0.0, 53100.0 + chance * 1000.0)],
            cars: vec![(0.0, 18)],
            calibration: false,
        }
    }

    /// A recording with a practice forecast at 50% and the event's rules
    fn recording() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        create_tables(&conn).unwrap();
        begin_epoch(&conn, 1, EpochReason::Start).unwrap();
        for fraction in [0.0, 0.25, 0.5, 0.75, 1.0] {
            conn.execute(
                "INSERT INTO forecast (generation, session_type, session_fraction, sky, \
                 rain_chance, temperature, humidity) VALUES (1, 'practice', ?1, 6, 0.5, 21.0, 0.55)",
                [fraction],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO event_rule (generation, name, session_type, value) VALUES
                 (1, 'wet_start', 'practice', '26'), (1, 'wet_start', 'race', 'default'),
                 (1, 'time_scale', NULL, 'x1'), (1, 'timescaled_weather', NULL, '1');",
        )
        .unwrap();
        conn
    }

    /// A session row: (time, cars, rain, raining, wetness)
    fn row(conn: &Connection, t: f64, cars: i64, rain: f64, raining: Option<f64>, wetness: f64) {
        conn.execute(
            "INSERT INTO session (epoch, session_time, session_type, track, time_remaining, phase, \
             vehicle_count, rain, raining, track_wetness_average, track_temperature, \
             ambient_temperature, time_of_day, game_build) \
             VALUES (1, ?1, 'practice', 'Imola', 1800.0 - ?1, 'green', ?2, ?3, ?4, ?5, 30.0, 21.0, \
             53100.0 + ?1, 14200)",
            params![t, cars, rain, raining, wetness],
        )
        .unwrap();
    }

    #[test]
    fn extracts_a_wet_session() {
        let conn = recording();
        row(&conn, 0.0, 0, 0.3, Some(0.3), 1.0); // before the cars load: the last session's
        row(&conn, 0.0, 18, 0.0, Some(0.0), 0.0);
        row(&conn, 100.0, 18, 0.05, Some(0.02), 0.0);
        row(&conn, 102.0, 18, 0.05, Some(0.0205), 0.0); // moved under 0.002: dropped
        row(&conn, 140.0, 18, 0.05, Some(0.03), 0.0);
        row(&conn, 200.0, 18, 0.15, Some(0.12), 0.05);
        row(&conn, 300.0, 18, 0.15, Some(0.121), 0.125);
        row(&conn, 400.0, 18, 0.0, Some(0.0), 0.125);
        row(&conn, 500.0, 18, 0.0, Some(0.0), 0.05);

        let log = extract(
            &conn,
            &active_epoch(&conn).unwrap(),
            generations(&conn).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(log.levels, [(0.0, 0), (100.0, 1), (200.0, 2), (400.0, 0)]);
        assert_eq!(log.steps, [(0.0, 0), (200.0, 1), (300.0, 2), (500.0, 1)]);
        assert_eq!(
            log.raining,
            Some(vec![
                (0.0, 0.0),
                (100.0, 0.02),
                (140.0, 0.03),
                (200.0, 0.12),
                (300.0, 0.121), // moved under 0.002, but 100 s on
                (400.0, 0.0),
                (500.0, 0.0),
            ])
        );
        assert_eq!(log.session_type, "practice");
        assert_eq!(log.track.as_deref(), Some("Imola"));
        assert_eq!(
            (log.length_s, log.clock_start_s, log.end_s),
            (1800.0, 0.0, 500.0)
        );
        assert_eq!(log.game_build, Some(14200));
        assert_eq!(log.wet_start, Some(26.0));
        assert_eq!(log.time_scale.as_deref(), Some("x1"));
        assert_eq!(log.timescaled_weather.as_deref(), Some("1"));
        assert_eq!(log.forecast.len(), 5);
        assert_eq!(log.forecast[2].rain_chance, 0.5);
        assert_eq!(log.cars, [(0.0, 18)]);
        assert!(!log.calibration);
        assert!(worth_keeping(&log));
    }

    #[test]
    fn a_race_runs_its_forecast_from_the_green_flag() {
        let conn = recording();
        for (t, phase, remaining) in [(0.0, "formation_lap", 900.0), (70.0, "green", 899.5)] {
            conn.execute(
                "INSERT INTO session (epoch, session_time, session_type, time_remaining, phase, \
                 vehicle_count, rain, track_wetness_average) \
                 VALUES (1, ?1, 'race', ?2, ?3, 18, 0.0, 0.0)",
                params![t, remaining, phase],
            )
            .unwrap();
        }
        let log = extract(
            &conn,
            &active_epoch(&conn).unwrap(),
            generations(&conn).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!((log.clock_start_s, log.length_s), (70.0, 899.5));
        // The race's wet start is the default; the forecast has no race points
        assert_eq!(log.wet_start, None);
        assert!(log.forecast.is_empty());
    }

    fn extract_now(conn: &Connection) -> SessionLog {
        extract(
            conn,
            &active_epoch(conn).unwrap(),
            generations(conn).unwrap(),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn short_gaps_in_raining_are_left_to_interpolation() {
        // Loads in rain: the first rows never have `raining`
        let conn = recording();
        row(&conn, 0.0, 18, 0.15, None, 0.0);
        row(&conn, 4.0, 18, 0.15, Some(0.12), 0.0);
        row(&conn, 100.0, 18, 0.15, None, 0.0);
        row(&conn, 150.0, 18, 0.15, Some(0.13), 0.0);
        row(&conn, 200.0, 18, 0.0, None, 0.0); // dry: 0
        let log = extract_now(&conn);
        assert_eq!(
            log.raining,
            Some(vec![(4.0, 0.12), (150.0, 0.13), (200.0, 0.0)])
        );
        assert_eq!(log.levels, [(0.0, 2), (200.0, 0)]);

        // A longer gap drops it
        row(&conn, 300.0, 18, 0.05, None, 0.0);
        row(&conn, 400.0, 18, 0.05, Some(0.03), 0.0);
        assert_eq!(extract_now(&conn).raining, None);
    }

    #[test]
    fn long_silences_before_the_first_answer_and_after_the_last_are_kept() {
        // A track load in rain: two minutes before the first answer, and none in the last two
        let conn = recording();
        row(&conn, 0.0, 18, 0.15, None, 0.0);
        row(&conn, 60.0, 18, 0.15, None, 0.0);
        row(&conn, 120.0, 18, 0.15, Some(0.12), 0.0);
        row(&conn, 140.0, 18, 0.15, Some(0.14), 0.0);
        row(&conn, 200.0, 18, 0.15, None, 0.0);
        row(&conn, 320.0, 18, 0.15, None, 0.0);
        assert_eq!(
            extract_now(&conn).raining,
            Some(vec![(120.0, 0.12), (140.0, 0.14)])
        );
    }

    #[test]
    fn a_race_joined_after_the_start_is_not_learned_from() {
        // The first row is already green: when the race started and how long it is aren't known
        let conn = recording();
        for (t, phase, remaining) in [(400.0, "green", 500.0), (500.0, "green", 400.0)] {
            conn.execute(
                "INSERT INTO session (epoch, session_time, session_type, time_remaining, phase, \
                 vehicle_count, rain, track_wetness_average) \
                 VALUES (1, ?1, 'race', ?2, ?3, 18, 0.0, 0.0)",
                params![t, remaining, phase],
            )
            .unwrap();
        }
        let upto = generations(&conn).unwrap();
        assert_eq!(
            extract(&conn, &active_epoch(&conn).unwrap(), upto).unwrap(),
            None
        );
    }

    #[test]
    fn forecast_and_rules_are_those_written_while_the_session_ran() {
        let conn = recording();
        row(&conn, 0.0, 18, 0.0, Some(0.0), 0.0);
        let upto = generations(&conn).unwrap();
        // The next event's, written before the session's log is extracted
        conn.execute_batch(
            "INSERT INTO forecast (generation, session_type, session_fraction, sky, rain_chance)
                 VALUES (6, 'practice', 0.0, 1, 0.0), (6, 'practice', 1.0, 1, 0.0);
             INSERT INTO event_rule (generation, name, session_type, value)
                 VALUES (2, 'wet_start', 'practice', '90');",
        )
        .unwrap();
        let log = extract(&conn, &active_epoch(&conn).unwrap(), upto)
            .unwrap()
            .unwrap();
        assert_eq!(log.forecast.len(), 5);
        assert_eq!(log.forecast[2].rain_chance, 0.5);
        assert_eq!(log.wet_start, Some(26.0));
        // Taken after, they're the next event's
        let log = extract_now(&conn);
        assert_eq!(log.forecast.len(), 2);
        assert_eq!(log.wet_start, Some(90.0));
        // Taken before anything was written: none
        let log = extract(&conn, &active_epoch(&conn).unwrap(), Generations::default())
            .unwrap()
            .unwrap();
        assert!(log.forecast.is_empty() && log.wet_start.is_none());
    }

    #[test]
    fn line_torn_mid_character_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let shipped = load_history(dir.path()).len();
        append(dir.path(), &dry_log(0.5)).unwrap();
        let mut torn = dry_log(0.7);
        torn.track = Some("Interlagos — Autódromo".into());
        let line = serde_json::to_string(&torn).unwrap();
        let cut = line.find('ó').unwrap() + 1; // inside the two bytes of "ó"
        let mut file = OpenOptions::new()
            .append(true)
            .open(dir.path().join(HISTORY_FILE))
            .unwrap();
        file.write_all(&line.as_bytes()[..cut]).unwrap();
        drop(file);
        append(dir.path(), &dry_log(0.3)).unwrap();

        let history = load_history(dir.path());
        assert_eq!(history.len(), shipped + 2);
        assert_eq!(history[shipped], dry_log(0.5));
        assert_eq!(history[shipped + 1], dry_log(0.3));
    }

    #[test]
    fn a_session_is_kept_once_at_its_longest() {
        let dir = tempfile::tempdir().unwrap();
        let shipped = load_history(dir.path()).len();
        let mut partial = dry_log(0.5);
        partial.end_s = 900.0;
        // Bono restarted mid-session: the partial log first, then the whole one
        assert!(append(dir.path(), &partial).unwrap());
        assert!(append(dir.path(), &dry_log(0.5)).unwrap());
        // Neither again
        assert!(!append(dir.path(), &dry_log(0.5)).unwrap());
        assert!(!append(dir.path(), &partial).unwrap());
        let history = load_history(dir.path());
        assert_eq!(history.len(), shipped + 1);
        assert_eq!(history[shipped], dry_log(0.5));
        // Another session is its own
        assert!(append(dir.path(), &dry_log(0.7)).unwrap());
        assert_eq!(load_history(dir.path()).len(), shipped + 2);
    }

    #[test]
    fn generations_reads_forecast_without_event_tables() {
        // Older recordings have `forecast` but predate `event_session` / `event_rule`; missing
        // event tables must not drop the forecast generation.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE forecast (id INTEGER PRIMARY KEY, generation INTEGER, session_type TEXT,
                 session_fraction REAL, sky INTEGER, rain_chance REAL, temperature REAL, humidity REAL);
             INSERT INTO forecast VALUES (1, 2, 'race', 0.75, 6, 0.8, 20.0, 0.55);",
        )
        .unwrap();
        let upto = generations(&conn).unwrap();
        assert_eq!(
            upto,
            Generations {
                forecast: Some(2),
                event: None,
            }
        );
        let points = read_forecast(&conn, "race", upto.forecast).unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!((points[0].sky, points[0].rain_chance), (6, 0.8));
    }

    #[test]
    fn incremental_builder_matches_extract_exactly() {
        let conn = recording();
        // Pre-load rows (cars = 0) carry stale values and must be ignored.
        conn.execute(
            "INSERT INTO session (epoch, session_time, session_type, track, time_remaining, phase, \
             vehicle_count, rain, raining, track_wetness_average, track_temperature, \
             ambient_temperature, time_of_day, game_build) \
             VALUES (1, 0.0, 'race', 'OldTrack', 3600.0, 'before_start', 0, 0.5, 0.5, 0.8, 10.0, 8.0, 100.0, 1)",
            [],
        )
        .unwrap();
        // First loaded row + LOAD_S=0.5 override + green start + dry->rain with raining gap + recovery.
        let rows_data = [
            (10.0, "race", "Watkins Glen", Some(5400.0), "before_start", 14_i64, 0.0, None, 0.0, 28.0, 20.0, 50000.0, Some(42_i64)),
            (10.4, "race", "Watkins Glen", Some(5400.0), "formation_lap", 14, 0.0, Some(0.0), 0.0, 28.5, 20.5, 50000.4, Some(42)),
            (120.0, "race", "Watkins Glen", Some(5400.0), "green", 14, 0.0, None, 0.0, 28.8, 20.6, 50110.0, Some(42)),
            (300.0, "race", "Watkins Glen", Some(5220.0), "green", 14, 0.2, Some(0.18), 0.05, 27.9, 19.9, 50290.0, Some(42)),
            (330.0, "race", "Watkins Glen", Some(5190.0), "green", 14, 0.3, None, 0.12, 27.2, 19.5, 50320.0, Some(42)),
            (355.0, "race", "Watkins Glen", Some(5165.0), "green", 14, 0.35, Some(0.32), 0.22, 26.8, 19.2, 50345.0, Some(42)),
            (700.0, "race", "Watkins Glen", Some(4820.0), "green", 13, 0.0, None, 0.10, 27.4, 19.6, 50690.0, Some(42)),
        ];
        let mut builder = SessionLogBuilder::new();
        for &(t, stype, track, rem, phase, cars, rain, raining, wet, tc, ac, tod, build) in &rows_data {
            conn.execute(
                "INSERT INTO session (epoch, session_time, session_type, track, time_remaining, phase, \
                 vehicle_count, rain, raining, track_wetness_average, track_temperature, \
                 ambient_temperature, time_of_day, game_build) \
                 VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![t, stype, track, rem, phase, cars, rain, raining, wet, tc, ac, tod, build],
            )
            .unwrap();
        }
        // Also feed the pre-load row first into builder so it exercises the `cars == 0` guard!
        builder.push_row(&SessionLogRow {
            t: 0.0,
            session_type: Some("race"),
            track: Some("OldTrack"),
            time_remaining: Some(3600.0),
            phase: Some("before_start"),
            vehicle_count: Some(0),
            rain: Some(0.5),
            raining: Some(0.5),
            wetness: Some(0.8),
            track_c: Some(10.0),
            air_c: Some(8.0),
            time_of_day: Some(100.0),
            game_build: Some(1),
        });
        for &(t, stype, track, rem, phase, cars, rain, raining, wet, tc, ac, tod, build) in &rows_data {
            builder.push_row(&SessionLogRow {
                t,
                session_type: Some(stype),
                track: Some(track),
                time_remaining: rem,
                phase: Some(phase),
                vehicle_count: Some(cars),
                rain: Some(rain),
                raining,
                wetness: Some(wet),
                track_c: Some(tc),
                air_c: Some(ac),
                time_of_day: Some(tod),
                game_build: build,
            });
        }
        let upto = generations(&conn).unwrap();
        let expected = extract(&conn, &active_epoch(&conn).unwrap(), upto).unwrap();
        let actual = builder.finish(&conn, upto).unwrap();
        assert_eq!(actual, expected);
        assert!(actual.is_some());
    }
}
