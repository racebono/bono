//! Replays a saved recording through the derived tables into what the feed sends the strategy
//! engine, for the offline fits and back-test (`strategy::offline`): every car's laps and stops as
//! the feed builds them (a rival's fuel hidden, as online), the fit's context at the race's end, the
//! weather as the live tracker followed it, and what the recording shows of every car that the feed
//! hides (its fuel and tyre wear), to measure the hidden-state inference against.
//!
//! Reads the recording read-only, like the derived thread. Slow on a full race (millions of
//! telemetry rows), so only the ignored tests call it.

use super::*;
use crate::engineer::weather::{
    history::{self as weather_history, shipped_fitted},
    live::{LiveWeather, SessionRow, WeatherNow},
};

/// What the recording shows of a car's lap besides what the feed sends
#[derive(Clone, Debug, Default)]
pub(crate) struct LapTruth {
    /// When the lap started and ended (session time)
    pub start_s: Option<f64>,
    pub end_s: Option<f64>,
    /// `lap_stats`' fuel, for every car: the feed hides a rival's
    pub fuel_start_l: Option<f64>,
    pub fuel_used_l: Option<f64>,
    /// The most-worn tyre's wear over the lap (%), for every car
    pub wear_pct: Option<f64>,
    /// The most-worn tyre's life left (%) as the lap started
    pub life_start_pct: Option<f64>,
    /// The tyres changed at the stop ending the lap before (or, with the box before the line, at
    /// the one ending this lap): the wheels, FL FR RL RR, whose life rose from the previous lap's
    /// start to this one's end
    pub corners_changed: [bool; 4],
}

/// One race as the strategy engine would have been fed it, at its end
pub(crate) struct Replay {
    /// As the feed builds it at the race's end (cars, multipliers, our `mEstimatedLapTime`)
    pub fit: FitContext,
    pub us: i64,
    /// Every complete lap of every car in `cars_now`, as the feed sends them
    pub laps: Vec<LapRow>,
    /// Every stop with a complete out lap, as the feed sends them
    pub stops: Vec<PitStopRecord>,
    /// The fuel each stop added (L), by (car, in lap), for every car: the feed hides a rival's
    pub stop_fuel_l: BTreeMap<(i64, i64), f64>,
    /// By (car, lap)
    pub truth: BTreeMap<(i64, i64), LapTruth>,
    /// The live weather after each of the race's session rows, in order
    pub weather: Vec<WeatherNow>,
    /// The race's green flag and the session time its clock runs out (a timed race)
    pub green_s: Option<f64>,
    pub clock_ends_s: Option<f64>,
    pub max_laps: Option<i64>,
    pub extra_lap: bool,
    /// Per-lap `FuelSaveProfile` snapshots captured for the player during `Stream::tick`.
    pub fuel_profiles: BTreeMap<i64, fuel_save::FuelSaveProfile>,
    /// Per-lap observed saving telemetry captured for the player during `Stream::tick`.
    pub saving_obs: BTreeMap<i64, fuel_save::LapSavingObs>,
    /// Per-lap derived fuel-save compute duration in microseconds.
    pub fuel_save_compute_us: Vec<u64>,
    /// Final straight-line coast model parameters `(c0, c2, straight_samples)`.
    pub coast_model: (f64, f64, usize),
    /// Player car fuel/motor-map capabilities at the end of replay.
    pub fuel_capabilities: Option<fuel_save::CarFuelCapabilities>,
    /// Player car empirical WOT RPM burn / upshift profile at the end of replay.
    pub short_shift: Option<fuel_save::ShortShiftProfile>,
}

/// The recording at `path`, replayed to its end. Its active epoch is the race
pub(crate) fn replay(path: &Path) -> anyhow::Result<Replay> {
    let sim_cell = std::sync::OnceLock::new();
    let _ = sim_cell.set("lmu");
    let conn = open(path)?;
    // Offline replay scans every completed lap across all cars; a 128 MiB cache keeps active
    // 8 MiB BONOVFS1 zstd chunks hot in memory during chronological lap/stop scans.
    let _ = conn.pragma_update(Some("recording"), "cache_size", -(128 * 1024));
    // Resolve the recording's track from Bono's bundled catalog into a temporary directory if
    // `track.json` next to `path` is absent or belongs to a different track (e.g., replaying an
    // older race from a shared `%LOCALAPPDATA%` folder whose `track.json` is from a newer race).
    let track_temp = resolve_bundled_track_dir(&conn, path);
    let shared_path = track_temp
        .as_ref()
        .map_or_else(|| path.to_owned(), |dir| dir.path().join("recording.db"));
    let shared = Shared {
        path: shared_path,
        calibration: Mutex::new(None),
        progress: Mutex::new(None),
        read: Default::default(),
        conditions: Mutex::new(Vec::new()),
        weather: Mutex::new(None),
        track_now: Mutex::new(None),
        mood: Mutex::new(None),
        // The weather is followed below, row by row, for its state at every lap
        follows_weather: false,
        learning: None,
        sim: sim_cell,
        strategy: None,
    };
    let mut stream = Stream {
        fuel_save_fallback_enabled: true,
        ..Stream::default()
    };
    loop {
        stream.tick(&conn, &shared)?;
        if !stream.behind {
            break;
        }
    }
    stream.refresh_now(&conn, &shared)?;
    let mut followed = Followed::start(&conn, stream.epoch)?;
    let weather = follow_weather(&conn, stream.epoch.session_from)?;
    // The laps read the water's wetness as the derived thread follows it
    let water_wetness = (weather.iter())
        .map(|w| (w.at, Some(w.state.wetness(&w.model.water))))
        .collect();
    let now = Now::read(&conn, &followed, Arc::new(water_wetness))?
        .context("the recording has no race state")?;
    let repair = ShippedPriors::shipped().pit.repair_s_per_severity;
    let fit = followed.live_state(&conn, &now, &shared, repair)?.fit;

    let mut laps = Vec::new();
    // Walk laps in chronological (`first_id`) order so `lap_row`'s `telemetry`/`telemetry_wheel`
    // range scans make one forward pass over `BONOVFS1` chunks instead of N_cars full passes,
    // then sort back to `(vehicle_id, lap)` in memory.
    let keys = rows(
        &conn,
        "SELECT vehicle_id, lap FROM lap_stats WHERE complete = 1 ORDER BY first_id, vehicle_id, lap",
        [],
    )?;
    for key in keys {
        if let (Some(vehicle), Some(lap)) = (key.i("vehicle_id"), key.i("lap"))
            && let Some(row) = lap_row(&conn, &now, vehicle, lap)?
        {
            laps.push(row);
        }
    }
    laps.sort_by_key(|r| (r.vehicle_id, r.lap));
    let mut stops: Vec<PitStopRecord> = followed
        .new_stops(&conn, &now, Some(&stream))?
        .into_iter()
        .filter(|s| s.finalized)
        .map(|s| s.record)
        .collect();
    stops.sort_by_key(|s| (s.lap, s.vehicle_id));
    let mut stop_fuel_l = BTreeMap::new();
    for stop in &stops {
        let ids = row(
            &conn,
            "SELECT i.first_id AS from_id, o.last_id AS to_id FROM lap_stats i JOIN lap_stats o              ON o.vehicle_id = i.vehicle_id AND o.lap = i.lap + 1              WHERE i.vehicle_id = ? AND i.lap = ?",
            params![stop.vehicle_id, stop.lap],
        )?;
        if let Some((from, to)) = ids.and_then(|r| r.i("from_id").zip(r.i("to_id")))
            && let Some(added) = pit_lane(&conn, stop.vehicle_id, from, to)?.fuel_added_l
        {
            stop_fuel_l.insert((stop.vehicle_id, stop.lap), added);
        }
    }

    let mut truth = BTreeMap::new();
    for r in rows(
        &conn,
        "SELECT l.vehicle_id, l.lap, l.start_s, l.time_s, l.fuel_start_l, \
         l.fuel_used_l, (SELECT MAX(w.life_start_pct - w.life_end_pct) FROM lap_wheel_stats w \
         WHERE w.vehicle_id = l.vehicle_id AND w.lap = l.lap) AS wear_pct, \
         (SELECT MIN(w.life_start_pct) FROM lap_wheel_stats w \
         WHERE w.vehicle_id = l.vehicle_id AND w.lap = l.lap) AS life_start_pct \
         FROM lap_stats l",
        [],
    )? {
        let (Some(vehicle), Some(lap)) = (r.i("vehicle_id"), r.i("lap")) else {
            continue;
        };
        let end_s = r.f("start_s").zip(r.f("time_s")).map(|(s, t)| s + t);
        truth.insert(
            (vehicle, lap),
            LapTruth {
                start_s: r.f("start_s"),
                end_s,
                fuel_start_l: r.f("fuel_start_l"),
                fuel_used_l: r.f("fuel_used_l"),
                wear_pct: r.f("wear_pct"),
                life_start_pct: r.f("life_start_pct"),
                corners_changed: [false; 4],
            },
        );
    }
    for r in rows(
        &conn,
        // `NEW_SET` for every car, by wheel: `o` is the out lap when the tyres went on at `i`'s end
        // (and the in lap too when they went on before the line, as at Imola). A stop can change
        // two tyres rather than four
        "SELECT o.vehicle_id, o.lap, o.wheel \
         FROM lap_wheel_stats o JOIN lap_wheel_stats i \
         ON i.vehicle_id = o.vehicle_id AND i.wheel = o.wheel AND i.lap = o.lap - 1 \
         WHERE o.life_end_pct > i.life_start_pct + ?1",
        [NEW_SET_PCT],
    )? {
        if let (Some(vehicle), Some(lap), Some(wheel)) =
            (r.i("vehicle_id"), r.i("lap"), r.i("wheel"))
            && let Some(t) = truth.get_mut(&(vehicle, lap))
            && let Some(changed) = usize::try_from(wheel)
                .ok()
                .and_then(|w| t.corners_changed.get_mut(w))
        {
            *changed = true;
        }
    }

    let green = row(
        &conn,
        "SELECT session_time, time_remaining FROM session WHERE id >= ? AND phase = 'green' \
         ORDER BY id LIMIT 1",
        [stream.epoch.session_from],
    )?;
    let clock_ends_s = green
        .as_ref()
        .and_then(|g| Some(g.f("session_time")? + g.f("time_remaining")?))
        .filter(|t| t.is_finite() && *t > 0.0 && *t < MAX_RACE_TIME_LEFT);
    let fuel_capabilities = stream
        .read_fuel_capabilities(&conn, &shared)
        .ok()
        .flatten()
        .map(|(_, c)| c);
    let fs = stream
        .player_fuel_save_state(Some(now.us))
        .filter(|f| !f.lap_profiles.is_empty() || !f.lap_compute_us.is_empty())
        .or_else(|| {
            stream
                .fuel_save_fallback_car
                .get()
                .and_then(|vid| stream.player_fuel_save_state(Some(vid)))
        });
    let fuel_profiles = fs.map(|f| f.lap_profiles.clone()).unwrap_or_default();
    let saving_obs = fs.map(|f| f.lap_obs.clone()).unwrap_or_default();
    let fuel_save_compute_us = fs.map(|f| f.lap_compute_us.clone()).unwrap_or_default();
    let coast_model = fs.map_or(
        (fuel_save::PRIOR_C0, fuel_save::PRIOR_C2, 0),
        |f| (f.coast.c0(), f.coast.c2(), f.coast.straight_samples()),
    );
    let short_shift = fs.map(|f| f.short_shift.clone());
    Ok(Replay {
        fit,
        us: now.us,
        laps,
        stops,
        stop_fuel_l,
        truth,
        weather,
        green_s: followed.green_s,
        clock_ends_s,
        max_laps: now.max_laps,
        extra_lap: now.extra_lap,
        fuel_profiles,
        saving_obs,
        fuel_save_compute_us,
        coast_model,
        fuel_capabilities,
        short_shift,
    })
}

/// The live weather after each of the session's rows from `session_from`, as the derived thread
/// follows it (`Stream::read_cautions`), with the shipped weather model
fn follow_weather(conn: &Connection, session_from: i64) -> anyhow::Result<Vec<WeatherNow>> {
    let mut weather = LiveWeather::new(shipped_fitted());
    weather.rows_advanced(conn);
    let sql = format!(
        "SELECT session_time, vehicle_count, session_type, phase, time_remaining, rain, {}, \
         track_wetness_average, track_temperature, time_of_day \
         FROM session WHERE id >= ? AND session_time IS NOT NULL ORDER BY id",
        weather_history::session_column(conn, "raining")?,
    );
    let mut out: Vec<WeatherNow> = Vec::new();
    let mut last_t: Option<f64> = None;
    for r in rows(conn, &sql, [session_from])? {
        let Some(t) = r.f("session_time") else {
            continue;
        };
        let t = last_t.map_or(t, |before| t.max(before));
        last_t = Some(t);
        weather.row(
            conn,
            &SessionRow {
                t,
                cars: r.i("vehicle_count"),
                session_type: r.text("session_type").map(str::to_owned),
                phase: r.text("phase").map(str::to_owned),
                remaining: r.f("time_remaining"),
                rain: r.f("rain"),
                raining: r.f("raining"),
                wetness: r.f("track_wetness_average"),
                track_c: r.f("track_temperature"),
                time_of_day: r.f("time_of_day"),
            },
        );
        if let Some(w) = weather.now() {
            // One a second is plenty: laps are 90 s or more
            if out.last().is_none_or(|last| w.at >= last.at + 1.0) {
                out.push(w);
            }
        }
    }
    Ok(out)
}

/// If `read_track(db_path, session.track)` finds no matching `track.json` next to `db_path`,
/// resolves the track from Bono's bundled `assets/tracks/` catalog into a temporary directory
/// without touching any user files on disk.
fn resolve_bundled_track_dir(conn: &Connection, db_path: &Path) -> Option<tempfile::TempDir> {
    let session = row(
        conn,
        "SELECT track, track_length FROM session WHERE track IS NOT NULL AND track != '' \
         ORDER BY id DESC LIMIT 1",
        [],
    )
    .ok()??;
    let track_name = session.text("track")?.to_owned();
    if read_track(db_path, Some(&track_name)).is_some() {
        return None;
    }
    let track_length = session.f("track_length");
    let tracks_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("tracks");
    let resolved = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().build().ok()?;
        rt.block_on(async move {
            let mut manifest = crate::track::Manifest::new(tracks_dir, None);
            let mut data = crate::track::TrackData::new("lmu");
            data.get(&mut manifest, &track_name, track_length).await.ok()?
        })
    })
    .join()
    .ok()??;
    let dir = tempfile::Builder::new()
        .prefix("bono-replay-track-")
        .tempdir()
        .ok()?;
    let bytes = serde_json::to_vec_pretty(resolved.as_ref()).ok()?;
    std::fs::write(dir.path().join(crate::track::TRACK_FILE), bytes).ok()?;
    Some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_bundled_track_dir_loads_watkins_glen_despite_stale_monza_track_json() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id INTEGER PRIMARY KEY, track TEXT, track_length REAL);
             INSERT INTO session (id, track, track_length)
             VALUES (1, 'Watkins Glen International', 5552.0);",
        )
        .unwrap();

        let rec_dir = tempfile::tempdir().unwrap();
        let db_path = rec_dir.path().join("old-watkins.db");
        std::fs::write(
            rec_dir.path().join(crate::track::TRACK_FILE),
            r#"{"source_track":"Monza Curva Grande Circuit","name":"Monza","turn":[]}"#,
        )
        .unwrap();

        let resolved_dir = resolve_bundled_track_dir(&conn, &db_path)
            .expect("must resolve Watkins Glen from bundled catalog when track.json is Monza");
        let resolved_db = resolved_dir.path().join("recording.db");
        let track = read_track(&resolved_db, Some("Watkins Glen International"))
            .expect("resolved track.json must match Watkins Glen International");
        let turns = track["turn"].as_array().expect("turns array");
        assert!(
            turns
                .iter()
                .any(|t| t["name"].as_str() == Some("Inner Loop")),
            "Watkins Glen catalog must include Inner Loop: {turns:?}"
        );
        // Original stale track.json in the user's recording directory is left untouched.
        let orig = read_track(&db_path, Some("Monza Curva Grande Circuit"));
        assert!(orig.is_some(), "must not overwrite user's existing track.json");
    }
}
