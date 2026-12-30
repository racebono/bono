//! Same-weekend (`earlier_laps`) and local recording history (`<sim_dir>/.strategy-digests/`)
//! digests fed into [`super::worker::WorkerMsg::Digest`] off the UI thread.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{
    Compound,
    calibration::{LapDigest, LapRow, PitStopRecord, SessionId},
};

const DIGEST_DIR: &str = ".strategy-digests";
const DIGEST_VERSION: u32 = 1;
const MAX_CACHED_DIGESTS: usize = 64;
const MAX_DIGEST_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct StoredDigest {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    classes: Vec<String>,
    #[serde(default)]
    track: String,
    #[serde(default)]
    updated_unix_s: u64,
    digest: LapDigest,
}

#[derive(Default)]
struct WheelAgg {
    life_start: [Option<f64>; 4],
    life_end: [Option<f64>; 4],
    force_n: [Option<f64>; 4],
    carcass_c: [Option<f64>; 4],
    surface_c: [Option<f64>; 4],
    optimal_c: [Option<f64>; 4],
}

/// Builds a [`LapDigest`] from the derived database's `earlier_laps` and `earlier_lap_wheel_stats`
/// tables (Practice, Qualifying, Warmup, or earlier runs of this weekend).
#[allow(clippy::too_many_arguments)]
pub fn from_earlier_laps(
    conn: &Connection,
    track: &str,
    class: &str,
    car_model: &str,
    us: i64,
    game_build: Option<i64>,
    fuel_mult: Option<f64>,
    tyre_mult: Option<f64>,
) -> rusqlite::Result<Option<LapDigest>> {
    let mut wheels: BTreeMap<(String, i64, String, i64), WheelAgg> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT session_type, session_number, car, lap, wheel, life_start_pct, life_end_pct, \
             surface_avg_c, carcass_avg_c, optimal_c, grip_force_avg_n \
             FROM earlier_lap_wheel_stats WHERE COALESCE(this_session, 0) = 0",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let st: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let sn: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
            let car: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let lap: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let wheel: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(-1);
            if !(0..4).contains(&wheel) {
                continue;
            }
            if !car_model.is_empty() && !car.is_empty() && !car.eq_ignore_ascii_case(car_model) {
                continue;
            }
            let w = wheel as usize;
            let agg = wheels.entry((st, sn, car, lap)).or_default();
            agg.life_start[w] = r.get(5)?;
            agg.life_end[w] = r.get(6)?;
            agg.surface_c[w] = r.get(7)?;
            agg.carcass_c[w] = r.get(8)?;
            agg.optimal_c[w] = r.get(9)?;
            agg.force_n[w] = r.get(10)?;
        }
    }

    let mut laps = Vec::new();
    let mut stops = Vec::new();
    // Track last lap & minimum tyre life per (session_type, session_number) to disambiguate
    // restarted sessions (lap <= prev_lap) and split practice runs into stints at pit/reset laps.
    let mut session_runs: BTreeMap<(String, i64), (u32, i64, Option<f64>)> = BTreeMap::new();
    let has_saving_cols = conn
        .prepare("SELECT observed_coast_save_pct, observed_short_shift FROM earlier_laps LIMIT 0")
        .is_ok();
    {
        let sql = if has_saving_cols {
            "SELECT session_type, session_number, car, lap, time_s, complete, green, invalid, \
             pit, fuel_used_l, energy_used_pct, wetness_avg_pct, track_c, compound, \
             observed_coast_save_pct, observed_short_shift \
             FROM earlier_laps WHERE COALESCE(this_session, 0) = 0 ORDER BY rowid"
        } else {
            "SELECT session_type, session_number, car, lap, time_s, complete, green, invalid, \
             pit, fuel_used_l, energy_used_pct, wetness_avg_pct, track_c, compound \
             FROM earlier_laps WHERE COALESCE(this_session, 0) = 0 ORDER BY rowid"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let raw_session_type: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let session_number: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
            let car: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            if !car_model.is_empty() && !car.is_empty() && !car.eq_ignore_ascii_case(car_model) {
                continue;
            }
            let Some(lap) = r.get::<_, Option<i64>>(3)? else {
                continue;
            };
            let compound = r
                .get::<_, Option<String>>(13)?
                .filter(|s| !s.trim().is_empty())
                .map(|s| Compound::from_name(&s));
            let agg = wheels
                .get(&(raw_session_type.clone(), session_number, car.clone(), lap))
                .map(|w| {
                    let wear = (0..4)
                        .filter_map(|c| {
                            let s = w.life_start[c].filter(|v| v.is_finite())?;
                            let e = w.life_end[c].filter(|v| v.is_finite())?;
                            let d = s - e;
                            (d > 0.0).then_some(d)
                        })
                        .fold(None, |acc: Option<f64>, d| {
                            Some(acc.map_or(d, |a| a.max(d)))
                        });
                    (
                        wear,
                        w.life_start,
                        w.life_end,
                        w.force_n,
                        w.carcass_c,
                        w.surface_c,
                        w.optimal_c,
                    )
                });
            let (
                wear_pct,
                wheel_life_start_pct,
                wheel_life_end_pct,
                wheel_force_n,
                wheel_carcass_c,
                wheel_surface_c,
                wheel_optimal_c,
            ) = agg.unwrap_or((
                None,
                [None; 4],
                [None; 4],
                [None; 4],
                [None; 4],
                [None; 4],
                [None; 4],
            ));
            let min_life_start = wheel_life_start_pct
                .into_iter()
                .flatten()
                .filter(|v| v.is_finite())
                .reduce(f64::min);
            let pit = r.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0;
            let state = session_runs
                .entry((raw_session_type.clone(), session_number))
                .or_insert((0, i64::MIN, None));
            let same_run = state.1 != i64::MIN && lap > state.1;
            if state.1 != i64::MIN && !same_run {
                state.0 += 1;
                state.2 = None;
            }
            let session_type = if state.0 == 0 {
                raw_session_type
            } else {
                format!("{raw_session_type}#{}", state.0)
            };
            let session = SessionId {
                session_type,
                number: session_number,
            };
            let life_jumped = same_run
                && match (state.2, min_life_start) {
                    (Some(prev), Some(now)) => now > prev + 10.0,
                    _ => false,
                };
            if pit || life_jumped {
                let stop_lap = if pit { lap } else { (lap - 1).max(1) };
                stops.push(PitStopRecord {
                    session: session.clone(),
                    track: track.to_owned(),
                    vehicle_id: us,
                    lap: stop_lap,
                    is_player: true,
                    class: class.to_owned(),
                    stationary_s: None,
                    fuel_added_l: None,
                    energy_added_pct: None,
                    compound_before: compound.clone(),
                    compound_after: compound.clone(),
                    repaired: None,
                    corners_changed: life_jumped.then_some([true; 4]),
                });
            }
            state.1 = lap;
            if min_life_start.is_some() {
                state.2 = min_life_start;
            }
            let (observed_coast_save_pct, observed_short_shift) = if has_saving_cols {
                (
                    r.get::<_, Option<f64>>(14)?,
                    r.get::<_, Option<i64>>(15)?.unwrap_or(0) != 0,
                )
            } else {
                (None, false)
            };
            laps.push(LapRow {
                session,
                track: track.to_owned(),
                vehicle_id: us,
                lap,
                is_player: true,
                car_model: if !car.trim().is_empty() {
                    car
                } else {
                    car_model.to_owned()
                },
                class: class.to_owned(),
                time_s: r.get(4)?,
                complete: r.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
                green: r.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
                invalid: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                pit,
                front_compound: compound.clone(),
                rear_compound: compound,
                fuel_used_l: r.get(9)?,
                energy_used_pct: r.get(10)?,
                wetness_avg_pct: r.get(11)?,
                track_temp_c: r.get(12)?,
                fuel_use_multiplier: fuel_mult,
                tyre_wear_multiplier: tyre_mult,
                game_build,
                wear_pct,
                wheel_life_start_pct,
                wheel_life_end_pct,
                wheel_force_n,
                wheel_carcass_c,
                wheel_surface_c,
                wheel_optimal_c,
                observed_coast_save_pct,
                observed_short_shift,
                ..LapRow::default()
            });
        }
    }

    if laps.is_empty() {
        return Ok(None);
    }
    Ok(Some(LapDigest {
        source: "weekend:earlier_laps".into(),
        laps,
        stops,
    }))
}

fn sanitize_stem(stem: &str) -> String {
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "recording".into()
    } else {
        trimmed.to_owned()
    }
}

/// Atomically persists a compact JSON digest under `<dir>/.strategy-digests/<stem>.json`,
/// pruning the oldest files beyond `MAX_CACHED_DIGESTS`.
pub fn save(dir: &Path, stem: &str, digest: &LapDigest) -> io::Result<()> {
    if digest.laps.is_empty() {
        return Ok(());
    }
    let cache_dir = dir.join(DIGEST_DIR);
    fs::create_dir_all(&cache_dir)?;

    let mut classes: Vec<String> = Vec::new();
    for row in &digest.laps {
        if !row.class.is_empty() && !classes.iter().any(|c| c == &row.class) {
            classes.push(row.class.clone());
        }
    }
    let track = digest
        .laps
        .iter()
        .find(|r| r.is_player && !r.track.is_empty())
        .or_else(|| digest.laps.iter().find(|r| !r.track.is_empty()))
        .map(|r| r.track.clone())
        .unwrap_or_default();
    let updated_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let stored = StoredDigest {
        version: DIGEST_VERSION,
        classes,
        track,
        updated_unix_s,
        digest: digest.clone(),
    };
    let bytes = serde_json::to_vec(&stored).map_err(io::Error::other)?;

    let safe_stem = sanitize_stem(stem);
    let target = cache_dir.join(format!("{safe_stem}.json"));
    let tmp = cache_dir.join(format!("{safe_stem}.{}.tmp", std::process::id()));
    fs::write(&tmp, &bytes)?;
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&target);
        if let Err(e2) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(if e2.kind() == io::ErrorKind::NotFound {
                e
            } else {
                e2
            });
        }
    }
    prune_oldest(&cache_dir, MAX_CACHED_DIGESTS);
    Ok(())
}

fn prune_oldest(cache_dir: &Path, max_files: usize) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("json") {
                return None;
            }
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((meta.modified().unwrap_or(UNIX_EPOCH), path))
        })
        .collect();
    if files.len() <= max_files {
        return;
    }
    let excess = files.len() - max_files;
    files.sort_by_key(|(t, _)| *t);
    for (_, path) in files.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
}

/// Loads up to `limit` matching cached digests from `<dir>/.strategy-digests/`, prioritizing
/// same `(class, track)` before same `class` on another track, newest first, skipping corrupt files.
pub fn load_matching(
    dir: &Path,
    exclude_stem: &str,
    class: &str,
    track: &str,
    limit: usize,
) -> Vec<LapDigest> {
    if limit == 0 || class.is_empty() {
        return Vec::new();
    }
    let cache_dir = dir.join(DIGEST_DIR);
    let Ok(entries) = fs::read_dir(&cache_dir) else {
        return Vec::new();
    };
    let exclude = format!("{}.json", sanitize_stem(exclude_stem));
    let mut candidates: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("json") {
                return None;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some(exclude.as_str()) {
                return None;
            }
            let meta = e.metadata().ok()?;
            if !meta.is_file() || meta.len() > MAX_DIGEST_FILE_BYTES {
                return None;
            }
            Some((meta.modified().unwrap_or(UNIX_EPOCH), path))
        })
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    let mut same_track = Vec::new();
    let mut other_track = Vec::new();
    for (_, path) in candidates {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(stored) = serde_json::from_slice::<StoredDigest>(&bytes) else {
            continue;
        };
        if !stored.classes.iter().any(|c| c == class) {
            continue;
        }
        if stored.track == track {
            same_track.push(stored.digest);
            if same_track.len() >= limit {
                break;
            }
        } else if other_track.len() < limit {
            other_track.push(stored.digest);
        }
    }
    same_track.into_iter().chain(other_track).take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::strategy::{
        Compound,
        calibration::{CarNow, FitContext, LapPool, LapRow, SessionId},
        math::{KeyedRng, RngPurpose},
        priors::ShippedPriors,
    };

    fn sample_digest(source: &str, class: &str, track: &str, time_s: f64) -> LapDigest {
        LapDigest {
            source: source.into(),
            laps: vec![LapRow {
                session: SessionId {
                    session_type: "race".into(),
                    number: 1,
                },
                track: track.into(),
                vehicle_id: 1,
                lap: 5,
                is_player: true,
                car_model: "Ferrari 499P".into(),
                class: class.into(),
                time_s: Some(time_s),
                complete: true,
                green: true,
                front_compound: Some(Compound::from_name("Hard")),
                rear_compound: Some(Compound::from_name("Hard")),
                wetness_avg_pct: Some(0.0),
                track_temp_c: Some(25.0),
                ..LapRow::default()
            }],
            stops: Vec::new(),
        }
    }

    #[test]
    fn local_digest_roundtrip_prioritizes_same_class_and_track_and_skips_corrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        save(
            dir.path(),
            "other-track",
            &sample_digest("other-track", "Hyper", "Spa", 125.0),
        )
        .expect("save other-track");
        save(
            dir.path(),
            "same-track",
            &sample_digest("same-track", "Hyper", "Watkins Glen", 95.0),
        )
        .expect("save same-track");
        save(
            dir.path(),
            "other-class",
            &sample_digest("other-class", "GT3", "Watkins Glen", 107.0),
        )
        .expect("save other-class");
        save(
            dir.path(),
            "current-run",
            &sample_digest("current-run", "Hyper", "Watkins Glen", 94.5),
        )
        .expect("save current");
        let cache = dir.path().join(".strategy-digests");
        std::fs::create_dir_all(&cache).expect("cache dir");
        std::fs::write(cache.join("corrupt.json"), b"{ not valid json").expect("corrupt");

        let loaded = load_matching(dir.path(), "current-run", "Hyper", "Watkins Glen", 5);
        assert_eq!(loaded.len(), 2, "expected 2 matching Hyper digests, got {loaded:?}");
        assert_eq!(loaded[0].source, "same-track");
        assert_eq!(loaded[1].source, "other-track");
    }

    #[test]
    fn earlier_laps_digest_breaks_race_stint1_collinearity() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            "CREATE TABLE earlier_laps (
                session_type TEXT, session_number INTEGER, this_session INTEGER, car TEXT, lap INTEGER,
                time_s REAL, complete INTEGER, green INTEGER, invalid INTEGER, pit INTEGER, fuel_used_l REAL,
                energy_used_pct REAL, wetness_avg_pct REAL, track_c REAL, compound TEXT
            );
            CREATE TABLE earlier_lap_wheel_stats (
                session_type TEXT, session_number INTEGER, this_session INTEGER, car TEXT, lap INTEGER,
                wheel INTEGER, wheel_name TEXT, life_start_pct REAL, life_end_pct REAL,
                surface_avg_c REAL, surface_peak_c REAL, inner_avg_c REAL, middle_avg_c REAL, outer_avg_c REAL,
                carcass_avg_c REAL, optimal_c REAL, pressure_avg_kpa REAL, brake_avg_c REAL, brake_peak_c REAL,
                grip_force_avg_n REAL
            );",
        )
        .expect("schema");
        for l in 2..=6_i64 {
            conn.execute(
                "INSERT INTO earlier_laps VALUES ('practice', 1, 0, 'Ferrari 499P', ?1, 95.5, 1, 1, 0, 0, 2.4, 3.2, 0.0, 28.0, 'Hard')",
                [l],
            )
            .expect("practice");
            for w in 0..4_i64 {
                conn.execute(
                    "INSERT INTO earlier_lap_wheel_stats VALUES ('practice', 1, 0, 'Ferrari 499P', ?1, ?2, 'FL', 98.0, 96.5, 88.0, 92.0, 88.0, 88.0, 88.0, 89.0, 92.0, 175.0, 400.0, 600.0, 2500.0)",
                    rusqlite::params![l, w],
                )
                .expect("wheel");
            }
        }
        for l in 2..=4_i64 {
            conn.execute(
                "INSERT INTO earlier_laps VALUES ('qualifying', 1, 0, 'Ferrari 499P', ?1, 94.2, 1, 1, 0, 0, 2.3, 3.1, 0.0, 28.0, 'Hard')",
                [l],
            )
            .expect("quali");
        }
        // Rows from another car or marked `this_session = 1` must be excluded; a pit lap must
        // emit a PitStopRecord so practice runs split into stints.
        conn.execute(
            "INSERT INTO earlier_laps VALUES ('practice', 1, 0, 'Porsche 963', 7, 93.0, 1, 1, 0, 0, 2.4, 3.2, 0.0, 28.0, 'Hard')",
            [],
        )
        .expect("other car");
        conn.execute(
            "INSERT INTO earlier_laps VALUES ('race', 1, 1, 'Ferrari 499P', 2, 95.0, 1, 1, 0, 0, 2.4, 3.2, 0.0, 28.0, 'Hard')",
            [],
        )
        .expect("this session");
        conn.execute(
            "INSERT INTO earlier_laps VALUES ('practice', 1, 0, 'Ferrari 499P', 7, 115.0, 1, 1, 0, 1, 2.0, 2.8, 0.0, 28.0, 'Hard')",
            [],
        )
        .expect("pit lap");

        let digest = from_earlier_laps(
            &conn,
            "Watkins Glen",
            "Hyper",
            "Ferrari 499P",
            1,
            Some(100),
            Some(1.0),
            Some(1.0),
        )
        .expect("query")
        .expect("digest");
        assert_eq!(digest.laps.len(), 9, "must exclude other car & this_session=1");
        assert_eq!(digest.stops.len(), 1, "pit lap must emit a stop record");
        assert_eq!(digest.stops[0].lap, 7);
        assert!(digest.laps[0].wear_pct.is_some_and(|w| (w - 1.5).abs() < 1e-6));
        assert_eq!(digest.laps[0].wheel_optimal_c[0], Some(92.0));

        let mut pool = LapPool::new();
        pool.ingest_digest(digest);
        let ctx = FitContext {
            session: SessionId {
                session_type: "race".into(),
                number: 1,
            },
            track: "Watkins Glen".into(),
            class: "Hyper".into(),
            game_build: Some(100),
            cars: vec![CarNow {
                vehicle_id: 1,
                is_player: true,
                class: "Hyper".into(),
                car_model: Some("Ferrari 499P".into()),
                laps_completed: 0,
                tank_capacity_l: Some(90.0),
                energy_left_pct: Some(100.0),
                in_garage: false,
                finish_status: None,
            }],
            compounds: vec![Compound::from_name("Hard")],
            estimated_lap_time_s: Some(120.0), // deliberately far from real 95s pace
            track_temp_c: Some(28.0),
            air_temp_c: Some(25.0),
            tire_warmers: Some(false),
            game_use_per_lap: None,
            fuel_use_multiplier: Some(1.0),
            tyre_wear_multiplier: Some(1.0),
            min_stop_s: None,
            live_damage: None,
        };
        let mut rng = KeyedRng::new(1, 0, 0, RngPurpose::ParamDraw);
        let cal = pool.fit(&ctx, ShippedPriors::shipped(), &mut rng);
        let pred_lap = cal.lap_time_s(
            crate::engineer::strategy::calibration::MEAN_DRAW,
            1,
            &crate::engineer::strategy::calibration::LapConditions {
                compound: &Compound::from_name("Hard"),
                wetness: 0.0,
                tyre_age: 1.0,
                load: 50.0,
                faster_passed_by: 0.0,
                slower_passed: 0.0,
                track_c: 28.0,
            },
        );
        assert!(
            pred_lap < 105.0,
            "earlier weekend laps should anchor Race Lap 0 pace near ~95s instead of 120s estimate, got {pred_lap:.2}s"
        );
        assert!(
            (cal.warmup().t_ss_dry_c - 92.0).abs() < 0.5,
            "earlier wheel optimal temp should calibrate t_ss_dry_c before Race Lap 1, got {:.1}",
            cal.warmup().t_ss_dry_c
        );
    }

    #[test]
    fn earlier_laps_preserves_observed_saving_tags_for_calibration_isolation() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            "CREATE TABLE earlier_laps (
                session_type TEXT, session_number INTEGER, this_session INTEGER, car TEXT, lap INTEGER,
                time_s REAL, complete INTEGER, green INTEGER, invalid INTEGER, pit INTEGER, fuel_used_l REAL,
                energy_used_pct REAL, wetness_avg_pct REAL, track_c REAL, compound TEXT,
                observed_coast_save_pct REAL, observed_short_shift INTEGER
            );
            CREATE TABLE earlier_lap_wheel_stats (
                session_type TEXT, session_number INTEGER, this_session INTEGER, car TEXT, lap INTEGER,
                wheel INTEGER, wheel_name TEXT, life_start_pct REAL, life_end_pct REAL,
                surface_avg_c REAL, surface_peak_c REAL, inner_avg_c REAL, middle_avg_c REAL, outer_avg_c REAL,
                carcass_avg_c REAL, optimal_c REAL, pressure_avg_kpa REAL, brake_avg_c REAL, brake_peak_c REAL,
                grip_force_avg_n REAL
            );",
        )
        .expect("schema");
        conn.execute(
            "INSERT INTO earlier_laps VALUES ('practice', 1, 0, 'Ferrari 499P', 2, 95.5, 1, 1, 0, 0, 2.4, 3.5, 0.0, 28.0, 'Hard', 0.0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO earlier_laps VALUES ('practice', 1, 0, 'Ferrari 499P', 3, 96.0, 1, 1, 0, 0, 2.3, 3.35, 0.0, 28.0, 'Hard', 4.2, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO earlier_laps VALUES ('practice', 1, 0, 'Ferrari 499P', 4, 96.1, 1, 1, 0, 0, 2.3, 3.36, 0.0, 28.0, 'Hard', 0.2, 1)",
            [],
        )
        .unwrap();

        let digest = from_earlier_laps(
            &conn,
            "Monza",
            "Hyper",
            "Ferrari 499P",
            1,
            Some(100),
            Some(1.0),
            Some(1.0),
        )
        .expect("query")
        .expect("digest");
        assert_eq!(digest.laps.len(), 3);
        assert_eq!(digest.laps[0].observed_coast_save_pct, Some(0.0));
        assert!(!digest.laps[0].observed_short_shift);
        assert_eq!(digest.laps[1].observed_coast_save_pct, Some(4.2));
        assert!(!digest.laps[1].observed_short_shift);
        assert_eq!(digest.laps[2].observed_coast_save_pct, Some(0.2));
        assert!(digest.laps[2].observed_short_shift);
    }
}
