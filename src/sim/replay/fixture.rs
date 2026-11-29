//! A small saved recording for the replay's tests: practice (one epoch), then a race split by an
//! in-game replay (two epochs). Times are seconds; the player is car 1, an opponent car 2.

use bono_sim::sql::{self, EpochReason};
use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};

/// Writes the recording into `dir` (under a name with a space) and returns its path.
pub fn recording(dir: &Path) -> PathBuf {
    let path = dir.join("saved recording.db");
    let conn = Connection::open(&path).unwrap();
    sql::create_tables(&conn).unwrap();

    // Practice, laps 1 to 3
    sql::begin_epoch(&conn, 1, EpochReason::Start).unwrap();
    let first_setup = setup_set(&conn, None);
    setup(&conn, first_setup, "camber");
    for t in (0..300).step_by(10) {
        cars(&conn, 1, t as f64, Some(t / 100 + 1));
    }
    player(&conn, 1, 295.0, None);
    for t in (0..=250).step_by(50) {
        session(&conn, 1, t as f64, "practice");
        standing(&conn, 1, Some(t as f64));
    }
    // Read on the clock of the last scoring update, which needn't have written a session row
    forecast(&conn, 1, 200.0);
    event(&conn, 1, 0.0);

    // The race, laps 1 and 2
    sql::begin_epoch(&conn, 2, EpochReason::Session).unwrap();
    for t in (0..=190).step_by(10) {
        let id = cars(&conn, 2, t as f64, Some(t / 100 + 1));
        if t == 100 {
            let set = setup_set(&conn, Some(id));
            setup(&conn, set, "pressure");
        }
    }
    for t in [5, 55, 105, 155] {
        session(&conn, 2, t as f64, "race");
    }
    for t in [Some(0.0), Some(50.0), Some(100.0), None, Some(150.0)] {
        standing(&conn, 2, t);
    }
    // The clock went back: read in the race
    forecast(&conn, 2, 120.0);

    // Back from watching a replay: the race goes on, laps 3 and 4
    sql::begin_epoch(&conn, 3, EpochReason::Replay).unwrap();
    for t in (210..=390).step_by(10) {
        cars(&conn, 3, t as f64, Some(t / 100 + 1));
    }
    for t in [210, 260, 310, 360] {
        session(&conn, 3, t as f64, "race");
        standing(&conn, 3, Some(t as f64));
    }
    // After the last session row, past the race's first epoch
    forecast(&conn, 3, 380.0);
    path
}

/// The player's row (with a wheel and a car state) and then the opponent's. Returns the player's
/// telemetry id.
fn cars(conn: &Connection, epoch: i64, t: f64, lap: Option<i64>) -> i64 {
    let id = player(conn, epoch, t, lap);
    telemetry(conn, epoch, 2, false, Some(t), lap);
    id
}

fn player(conn: &Connection, epoch: i64, t: f64, lap: Option<i64>) -> i64 {
    let id = telemetry(conn, epoch, 1, true, Some(t), lap);
    conn.execute(
        "INSERT INTO telemetry_wheel (telemetry_id, wheel) VALUES (?1, 0)",
        [id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO car_state (telemetry_id, vehicle_id, session_time) VALUES (?1, 1, ?2)",
        params![id, t],
    )
    .unwrap();
    id
}

/// A telemetry row, returning its id.
fn telemetry(
    conn: &Connection,
    epoch: i64,
    vehicle: i64,
    is_player: bool,
    t: Option<f64>,
    lap: Option<i64>,
) -> i64 {
    conn.execute(
        "INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time, lap, delta_best) \
         VALUES (?1, ?2, ?3, ?4, ?5, 0.5)",
        params![epoch, vehicle, is_player, t, lap],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn session(conn: &Connection, epoch: i64, t: f64, session_type: &str) {
    conn.execute(
        "INSERT INTO session (epoch, session_time, session_type, track) VALUES (?1, ?2, ?3, 'Spa')",
        params![epoch, t, session_type],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO session_sector (session_id, sector) VALUES (?1, 0)",
        [id],
    )
    .unwrap();
}

fn standing(conn: &Connection, epoch: i64, t: Option<f64>) {
    conn.execute(
        "INSERT INTO standings (epoch, session_time, vehicle_id) VALUES (?1, ?2, 1)",
        params![epoch, t],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO standing_sector (standing_id, sector) VALUES (?1, 0)",
        [id],
    )
    .unwrap();
}

fn forecast(conn: &Connection, generation: i64, t: f64) {
    conn.execute(
        "INSERT INTO forecast (generation, session_time) VALUES (?1, ?2)",
        params![generation, t],
    )
    .unwrap();
}

fn event(conn: &Connection, generation: i64, t: f64) {
    conn.execute(
        "INSERT INTO event_session (generation, session_time) VALUES (?1, ?2)",
        params![generation, t],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO event_rule (generation, session_time, name) VALUES (?1, ?2, 'fuel')",
        params![generation, t],
    )
    .unwrap();
}

fn setup_set(conn: &Connection, telemetry_id: Option<i64>) -> i64 {
    conn.execute(
        "INSERT INTO setup_set (telemetry_id, vehicle_id) VALUES (?1, 1)",
        [telemetry_id],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn setup(conn: &Connection, set: i64, name: &str) {
    conn.execute(
        "INSERT INTO setup (setup_set_id, name, value) VALUES (?1, ?2, '1')",
        params![set, name],
    )
    .unwrap();
}
