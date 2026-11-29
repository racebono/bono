//! Copies a saved recording's rows (`src`, see `timeline::open`) into the replay's own as their
//! moment comes, keeping their ids, so the `epoch` table's `*_from` ids and the rows' references to
//! each other stay right.
//!
//! The telemetry, session and standings rows carry an epoch and a time. Each is copied in id order
//! up to the first row that isn't due yet, so a row recorded a moment out of order (opponents are
//! kept at every Nth update) waits for the one before it instead of being skipped. The rows that
//! belong to one of them go with it. The forecast and the event, read now and then on the clock of
//! the last scoring update, go with the session row they were read after.

use super::timeline::{Position, Timeline};
use rusqlite::{Connection, OptionalExtension, params};

/// The tables whose rows carry an epoch and a time, with the tables of rows that belong to theirs
/// (by the column naming their row).
const TIMED: [(&str, &[(&str, &str)]); 3] = [
    (
        "telemetry",
        &[
            ("telemetry_wheel", "telemetry_id"),
            ("car_state", "telemetry_id"),
        ],
    ),
    ("session", &[("session_sector", "session_id")]),
    ("standings", &[("standing_sector", "standing_id")]),
];

/// Whether a row is due at epoch `?2`, time `?3`: rows without an epoch or a time go with those
/// around them.
const DUE: &str =
    "(coalesce(epoch, -1) < ?2 OR (epoch = ?2 AND coalesce(session_time, -1e300) <= ?3))";

pub struct Copier {
    /// The last id copied of each `TIMED` table
    cursors: [i64; 3],
    /// The highest epoch copied
    epoch: i64,
    /// Whether the setups recorded before any telemetry were copied
    started: bool,
    /// Each forecast generation with the session row it goes with, in order, and how many went
    forecasts: Vec<(i64, i64)>,
    forecasts_copied: usize,
    /// The same for the event's generations
    events: Vec<(i64, i64)>,
    events_copied: usize,
}

impl Copier {
    pub fn new(conn: &Connection) -> rusqlite::Result<Self> {
        let sessions = conn
            .prepare("SELECT id, session_time FROM src.session ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(i64, Option<f64>)>>>()?;
        // Each generation of the tables' rows, with when it was read. Tables the recording doesn't
        // have (older ones may not) have none
        let generations = |tables: &[&str]| {
            let mut rows = Vec::new();
            for table in tables {
                let exists = conn
                    .prepare_cached(
                        "SELECT 1 FROM src.sqlite_master WHERE type = 'table' AND name = ?1",
                    )?
                    .exists([table])?;
                if exists {
                    rows.push(format!(
                        "SELECT generation, session_time AS t FROM src.{table}"
                    ));
                }
            }
            if rows.is_empty() {
                return Ok(Vec::new());
            }
            conn.prepare(&format!(
                "SELECT generation, min(t) FROM ({}) GROUP BY generation ORDER BY generation",
                rows.join(" UNION ALL ")
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(i64, Option<f64>)>>>()
        };
        let forecasts = generations(&["forecast"])?;
        let events = generations(&["event_session", "event_rule"])?;
        Ok(Self {
            cursors: [0; 3],
            epoch: i64::MIN,
            started: false,
            forecasts: match_sessions(&sessions, &forecasts),
            forecasts_copied: 0,
            events: match_sessions(&sessions, &events),
            events_copied: 0,
        })
    }

    /// Copies every row due at `to` that isn't copied yet, in one transaction.
    pub fn copy_until(
        &mut self,
        conn: &Connection,
        timeline: &Timeline,
        to: Position,
    ) -> rusqlite::Result<()> {
        let epoch = timeline.epochs[to.epoch].id;
        let tx = conn.unchecked_transaction()?;

        if epoch > self.epoch {
            copy(
                conn,
                "epoch",
                "id > ?1 AND id <= ?2",
                params![self.epoch, epoch],
            )?;
            self.epoch = epoch;
        }
        if !self.started {
            copy_setups(conn, "telemetry_id IS NULL", params![])?;
            self.started = true;
        }

        for (i, (table, children)) in TIMED.iter().enumerate() {
            let from = self.cursors[i];
            let waiting: Option<i64> = conn
                .prepare_cached(&format!(
                    "SELECT id FROM src.{table} WHERE id > ?1 AND NOT {DUE} ORDER BY id LIMIT 1"
                ))?
                .query_row(params![from, epoch, to.time], |r| r.get(0))
                .optional()?;
            let to_id: Option<i64> = conn
                .prepare_cached(&format!(
                    "SELECT max(id) FROM src.{table} WHERE id > ?1 AND id < ?2"
                ))?
                .query_row(params![from, waiting.unwrap_or(i64::MAX)], |r| r.get(0))?;
            let Some(to_id) = to_id else {
                continue;
            };

            let range = params![from, to_id];
            copy(conn, table, "id > ?1 AND id <= ?2", range)?;
            for (child, parent) in *children {
                copy(
                    conn,
                    child,
                    &format!("{parent} > ?1 AND {parent} <= ?2"),
                    range,
                )?;
            }
            match *table {
                "telemetry" => {
                    copy_setups(conn, "telemetry_id > ?1 AND telemetry_id <= ?2", range)?
                }
                "session" => {
                    let gone = |list: &[(i64, i64)], copied: usize| {
                        list[copied..]
                            .iter()
                            .take_while(|(_, s)| *s <= to_id)
                            .count()
                    };
                    let n = gone(&self.forecasts, self.forecasts_copied);
                    for (generation, _) in &self.forecasts[self.forecasts_copied..][..n] {
                        copy(conn, "forecast", "generation = ?1", params![generation])?;
                    }
                    self.forecasts_copied += n;
                    let n = gone(&self.events, self.events_copied);
                    for (generation, _) in &self.events[self.events_copied..][..n] {
                        copy(
                            conn,
                            "event_session",
                            "generation = ?1",
                            params![generation],
                        )?;
                        copy(conn, "event_rule", "generation = ?1", params![generation])?;
                    }
                    self.events_copied += n;
                }
                _ => {}
            }
            self.cursors[i] = to_id;
        }
        tx.commit()
    }
}

/// The session row each generation was read after, in order: the next with the same time on the
/// clock, or else the next later one, or else the last.
fn match_sessions(
    sessions: &[(i64, Option<f64>)],
    generations: &[(i64, Option<f64>)],
) -> Vec<(i64, i64)> {
    let mut at = 0;
    generations
        .iter()
        .map(|&(generation, time)| {
            let Some(last) = sessions.len().checked_sub(1) else {
                // Without session rows, it goes with the first copy
                return (generation, i64::MIN);
            };
            if let Some(time) = time {
                let ahead = || sessions[at..].iter().map(|(_, t)| *t).enumerate();
                at += ahead()
                    .find(|(_, t)| *t == Some(time))
                    .or_else(|| ahead().find(|(_, t)| t.is_some_and(|t| t > time)))
                    .map_or(last - at, |(i, _)| i);
            }
            (generation, sessions[at].0)
        })
        .collect()
}

/// Copies `table`'s rows matching `filter` (with `params`), in the columns both recordings have.
/// Rows already there are left as they are. A table the saved recording doesn't have is skipped.
fn copy(
    conn: &Connection,
    table: &str,
    filter: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<()> {
    let columns = conn
        .prepare_cached(
            "SELECT group_concat('\"' || replace(m.name, '\"', '\"\"') || '\"') \
             FROM pragma_table_info(?1, 'main') m \
             JOIN pragma_table_info(?1, 'src') s ON s.name = m.name",
        )?
        .query_row([table], |r| r.get::<_, Option<String>>(0))?;
    let Some(columns) = columns else {
        return Ok(());
    };
    conn.prepare_cached(&format!(
        "INSERT OR IGNORE INTO main.{table} ({columns}) SELECT {columns} FROM src.{table} \
         WHERE {filter}"
    ))?
    .execute(params)?;
    Ok(())
}

/// Copies the setup sets matching `filter`, with their settings.
fn copy_setups(
    conn: &Connection,
    filter: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<()> {
    copy(conn, "setup_set", filter, params)?;
    copy(
        conn,
        "setup",
        &format!("setup_set_id IN (SELECT id FROM src.setup_set WHERE {filter})"),
        params,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::replay::{fixture::recording, timeline::open};
    use std::path::Path;

    fn replay(dir: &Path) -> (Connection, Timeline) {
        edited(dir, "")
    }

    /// The fixture, changed by `edit` before it's opened (the replay only reads it).
    fn edited(dir: &Path, edit: &str) -> (Connection, Timeline) {
        let saved = recording(dir);
        Connection::open(&saved)
            .unwrap()
            .execute_batch(edit)
            .unwrap();
        let conn = open(&saved, dir).unwrap();
        let timeline = Timeline::load(&conn).unwrap();
        (conn, timeline)
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn at(epoch: usize, time: f64) -> Position {
        Position { epoch, time }
    }

    #[test]
    fn copies_only_what_is_due() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 210.0)).unwrap();

        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM main.telemetry WHERE epoch <= 2"
            ),
            count(&conn, "SELECT count(*) FROM src.telemetry WHERE epoch <= 2"),
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM main.telemetry WHERE epoch = 3 AND session_time > 210"
            ),
            0
        );
        assert_eq!(
            count(&conn, "SELECT count(*) FROM main.telemetry WHERE epoch = 3"),
            2
        );
        let epochs: String = conn
            .query_row(
                "SELECT group_concat(id) FROM (SELECT id FROM main.epoch ORDER BY id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(epochs, "1,2,3");

        // The wheels and car states of exactly the player rows copied
        let players = count(
            &conn,
            "SELECT count(*) FROM main.telemetry WHERE is_player = 1",
        );
        for child in ["telemetry_wheel", "car_state"] {
            assert_eq!(
                count(&conn, &format!("SELECT count(*) FROM main.{child}")),
                players,
                "{child}"
            );
            assert_eq!(
                count(
                    &conn,
                    &format!(
                        "SELECT count(*) FROM main.{child} \
                         WHERE telemetry_id NOT IN (SELECT id FROM main.telemetry)"
                    )
                ),
                0,
                "{child}"
            );
        }
    }

    #[test]
    fn copying_again_adds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 210.0)).unwrap();
        let before = count(&conn, "SELECT count(*) FROM main.telemetry");
        copier.copy_until(&conn, &timeline, at(2, 210.0)).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM main.telemetry"), before);

        copier.copy_until(&conn, &timeline, at(2, 300.0)).unwrap();
        let added = count(&conn, "SELECT count(*) FROM main.telemetry") - before;
        assert_eq!(
            added,
            count(
                &conn,
                "SELECT count(*) FROM src.telemetry \
                 WHERE epoch = 3 AND session_time > 210 AND session_time <= 300"
            )
        );
    }

    #[test]
    fn forecast_generations_wait_for_their_session_row() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let mut copier = Copier::new(&conn).unwrap();
        let generations = |conn: &Connection| {
            count(
                conn,
                "SELECT coalesce(max(generation), 0) FROM main.forecast",
            )
        };

        copier.copy_until(&conn, &timeline, at(0, 0.0)).unwrap();
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM main.event_session WHERE generation = 1"
            ),
            1
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM main.event_rule WHERE generation = 1"
            ),
            1
        );
        copier.copy_until(&conn, &timeline, at(1, 100.0)).unwrap();
        assert_eq!(generations(&conn), 1);
        copier.copy_until(&conn, &timeline, at(1, 155.0)).unwrap();
        assert_eq!(generations(&conn), 2);
    }

    #[test]
    fn setups_go_with_their_telemetry_row() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let mut copier = Copier::new(&conn).unwrap();

        copier.copy_until(&conn, &timeline, at(0, 0.0)).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM main.setup_set"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM main.setup"), 1);
        copier.copy_until(&conn, &timeline, at(1, 100.0)).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM main.setup_set"), 2);
        assert_eq!(count(&conn, "SELECT count(*) FROM main.setup"), 2);
    }

    #[test]
    fn out_of_order_rows_are_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = edited(
            dir.path(),
            "INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time) \
             VALUES (3, 2, 0, 299.5)",
        );
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 300.0)).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 390.0)).unwrap();
        assert_eq!(
            count(&conn, "SELECT count(*) FROM main.telemetry"),
            count(&conn, "SELECT count(*) FROM src.telemetry"),
        );
    }

    #[test]
    fn missing_event_tables_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = edited(dir.path(), "DROP TABLE event_rule;");
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(0, 0.0)).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM main.event_session"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM main.event_rule"), 0);

        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = edited(dir.path(), "DROP TABLE forecast;");
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 390.0)).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM main.forecast"), 0);
    }

    #[test]
    fn the_saved_recording_is_never_changed() {
        let dir = tempfile::tempdir().unwrap();
        let saved = recording(dir.path());
        let before = std::fs::read(&saved).unwrap();
        let conn = open(&saved, dir.path()).unwrap();
        let timeline = Timeline::load(&conn).unwrap();
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 390.0)).unwrap();
        assert!(conn.execute("DELETE FROM src.telemetry", []).is_err());
        drop(conn);
        assert!(std::fs::read(&saved).unwrap() == before);
    }

    #[test]
    fn null_times_count_as_due() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let mut copier = Copier::new(&conn).unwrap();
        let untimed = |conn: &Connection| {
            count(
                conn,
                "SELECT count(*) FROM main.standings WHERE session_time IS NULL",
            )
        };
        copier.copy_until(&conn, &timeline, at(1, 99.0)).unwrap();
        assert_eq!(untimed(&conn), 0);
        copier.copy_until(&conn, &timeline, at(1, 150.0)).unwrap();
        assert_eq!(untimed(&conn), 1);
    }

    #[test]
    fn columns_missing_or_extra_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = edited(
            dir.path(),
            "ALTER TABLE telemetry DROP COLUMN delta_best;
             ALTER TABLE telemetry ADD COLUMN from_the_future REAL;
             CREATE TABLE future_table (x);",
        );
        let mut copier = Copier::new(&conn).unwrap();
        copier.copy_until(&conn, &timeline, at(2, 390.0)).unwrap();
        assert_eq!(
            count(&conn, "SELECT count(*) FROM main.telemetry"),
            count(&conn, "SELECT count(*) FROM src.telemetry"),
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM main.telemetry WHERE delta_best IS NOT NULL"
            ),
            0
        );
    }
}
