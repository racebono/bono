//! A saved recording's sessions, and where in it playback is.
//!
//! A replay reads the saved file, attached read-only as `src` to the database it grows (see
//! `copy`), so the pilot's file is never changed. A recording is split into epochs (see
//! `bono_sim::sql`); the pilot picks sessions, each a run of epochs: a new session, a clear or the
//! start of recording begins one, while the epochs a replay or a clock jump begin carry on the
//! session before.

use anyhow::{Context, bail};
use bono_sim::{recorder::DATABASE, sql};
use rusqlite::{Connection, OptionalExtension};
use std::{ops::Range, path::Path, time::Duration};

/// Opens a new recording in `dir`, with `source` attached read-only as `src`. Blocks: it opens
/// files.
pub fn open(source: &Path, dir: &Path) -> anyhow::Result<Connection> {
    bono_sim::recorder::ensure_vfs()
        .map_err(|e| anyhow::anyhow!("Failed to register bono-vfs: {e}"))?;
    // Copying a recording of a long race (gigabytes) would take minutes: it's read where it is
    let source = std::path::absolute(source)?;
    if !source.is_file() {
        bail!("There's no recording at {}", source.display());
    }

    let conn = Connection::open(dir.join(DATABASE))?;
    // A throwaway file: what's copied before playback starts (up to gigabytes) is written once,
    // without a journal, and nothing waits for the disk. Playback switches it to WAL (`go_live`)
    conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")?;
    sql::create_tables(&conn)?;
    conn.execute("ATTACH ?1 AS src", [read_only_uri(&source)?])
        .with_context(|| format!("Can't read {}", source.display()))?;
    // The default 2 MiB cache is smaller than one 8 MiB BONOVFS1 chunk
    conn.pragma_update(Some("src"), "cache_size", -16_384)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;

    let epochs = conn
        .prepare("SELECT 1 FROM src.sqlite_master WHERE type = 'table' AND name = 'epoch'")?
        .exists([])?;
    if !epochs {
        bail!(
            "This recording is too old to replay: it was made before Bono split recordings into \
             sessions (2026-11-13)."
        );
    }
    Ok(conn)
}

/// Puts the replay's recording in WAL mode, so the app's connections can read it while it grows.
pub fn go_live(conn: &Connection) -> rusqlite::Result<()> {
    conn.query_row("PRAGMA main.journal_mode = WAL", [], |_| Ok(()))
}

/// The absolute `path` as an SQLite URI that opens it read-only (see
/// https://www.sqlite.org/uri.html): SQLite never writes to it, though it may make the `-shm` file
/// a WAL database needs beside it.
fn read_only_uri(path: &Path) -> anyhow::Result<String> {
    let path = path
        .to_str()
        .context("The recording's path isn't valid Unicode")?
        .replace('\\', "/");
    // e.g. file:///D:/races/telemetry.db on Windows, file:///home/races/telemetry.db elsewhere
    let mut uri = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro&vfs=bvfs");
    Ok(uri)
}

/// An epoch of the recording, with the times its rows span (both 0 if it has none).
pub struct EpochSpan {
    pub id: i64,
    pub first_time: f64,
    pub last_time: f64,
}

/// A session, as the pilot picks one.
pub struct Session {
    /// Its epochs, in `Timeline::epochs`
    pub epochs: Range<usize>,
    pub session_type: Option<String>,
    pub track: Option<String>,
    /// The highest lap the player was on
    pub laps: Option<i64>,
}

impl Session {
    /// e.g. "race at Spa"
    fn name(&self) -> String {
        format!(
            "{} at {}",
            self.session_type.as_deref().unwrap_or("session"),
            self.track.as_deref().unwrap_or("an unknown track")
        )
    }
}

/// Where playback is: an epoch, by its place in `Timeline::epochs`, and a time on its clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    pub epoch: usize,
    pub time: f64,
}

pub struct Timeline {
    pub epochs: Vec<EpochSpan>,
    /// Only those the player drove in
    pub sessions: Vec<Session>,
}

/// The tables whose rows carry an epoch and a time.
const TIMED: [&str; 3] = ["telemetry", "session", "standings"];

impl Timeline {
    pub fn load(conn: &Connection) -> anyhow::Result<Self> {
        struct Row {
            id: i64,
            reason: String,
            /// Each `TIMED` table's first id in the epoch
            from: [i64; 3],
        }
        let rows = conn
            .prepare(
                "SELECT id, reason, telemetry_from, session_from, standings_from FROM src.epoch \
                 ORDER BY id",
            )?
            .query_map([], |row| {
                Ok(Row {
                    id: row.get(0)?,
                    reason: row.get(1)?,
                    from: [row.get(2)?, row.get(3)?, row.get(4)?],
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // An epoch's rows are each table's from its `*_from` id up to the next epoch's: id ranges
        // read a table's rows in order, without looking at the rest of it
        let range = |i: usize, table: usize| {
            let end = rows.get(i + 1).map_or(i64::MAX, |next| next.from[table]);
            (rows[i].from[table], end)
        };

        // The first or last value of `column` in an id range (rows are recorded in time order, and
        // laps only go up): read from one end, it never scans a long race's gigabytes
        let end_value = |table: &str, column: &str, filter: &str, (from, to), last: bool| {
            conn.prepare_cached(&format!(
                "SELECT {column} FROM src.{table} WHERE id >= ?1 AND id < ?2 AND {column} IS NOT \
                 NULL{filter} ORDER BY id {} LIMIT 1",
                if last { "DESC" } else { "ASC" }
            ))?
            .query_row([from, to], |r| r.get::<_, f64>(0))
            .optional()
        };

        let mut epochs = Vec::with_capacity(rows.len());
        // Whether the player drove in each epoch, and the highest lap they were on
        let mut player = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let (mut first, mut last) = (None::<f64>, None::<f64>);
            for (table, name) in TIMED.iter().enumerate() {
                let start = end_value(name, "session_time", "", range(i, table), false)?;
                let end = end_value(name, "session_time", "", range(i, table), true)?;
                first = [first, start].into_iter().flatten().reduce(f64::min);
                last = [last, end].into_iter().flatten().reduce(f64::max);
            }
            epochs.push(EpochSpan {
                id: row.id,
                first_time: first.unwrap_or(0.0),
                last_time: last.unwrap_or(0.0),
            });
            let drove = conn
                .prepare_cached(
                    "SELECT 1 FROM src.telemetry WHERE id >= ?1 AND id < ?2 AND is_player = 1",
                )?
                .exists(<[i64; 2]>::from(range(i, 0)))?;
            let lap = match drove {
                true => end_value("telemetry", "lap", " AND is_player = 1", range(i, 0), true)?,
                false => None,
            };
            player.push((drove, lap.map(|lap| lap as i64)));
        }

        let mut sessions = Vec::new();
        let mut begin = 0;
        for end in 1..=rows.len() {
            let carries_on = rows
                .get(end)
                .is_some_and(|row| !matches!(row.reason.as_str(), "start" | "session" | "cleared"));
            if carries_on {
                continue;
            }
            let epochs = begin..end;
            begin = end;
            if !epochs.clone().any(|i| player[i].0) {
                continue;
            }
            let laps = epochs.clone().filter_map(|i| player[i].1).max();
            let (from, to) = (range(epochs.start, 1).0, range(epochs.end - 1, 1).1);
            let (session_type, track) = conn
                .query_row(
                    "SELECT session_type, track FROM src.session WHERE id >= ?1 AND id < ?2 \
                     ORDER BY id DESC LIMIT 1",
                    [from, to],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .unwrap_or((None, None));
            sessions.push(Session {
                epochs,
                session_type,
                track,
                laps,
            });
        }
        if sessions.is_empty() {
            bail!("This recording has no laps driven by the player.");
        }
        Ok(Self { epochs, sessions })
    }

    /// Where playback starts: as the player begins `lap` of `session` (from 1; the last one if
    /// `None`), or at the session's start without a lap.
    pub fn start(
        &self,
        conn: &Connection,
        session: Option<usize>,
        lap: Option<i64>,
    ) -> anyhow::Result<Position> {
        let count = self.sessions.len();
        let number = session.unwrap_or(count);
        let Some(chosen) = number.checked_sub(1).and_then(|i| self.sessions.get(i)) else {
            bail!(
                "There are {count} sessions in this recording; session {number} isn't one of them."
            );
        };
        let first = chosen.epochs.start;
        let Some(lap) = lap else {
            return Ok(Position {
                epoch: first,
                time: self.epochs[first].first_time,
            });
        };

        let ids = (self.epochs[first].id, self.epochs[chosen.epochs.end - 1].id);
        let found: Option<(i64, Option<f64>)> = conn
            .query_row(
                "SELECT epoch, session_time FROM src.telemetry \
                 WHERE id >= (SELECT telemetry_from FROM src.epoch WHERE id = ?2) \
                 AND is_player = 1 AND lap = ?1 AND epoch BETWEEN ?2 AND ?3 \
                 ORDER BY id LIMIT 1",
                rusqlite::params![lap, ids.0, ids.1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((epoch, time)) = found else {
            bail!(
                "Session {number} ({}) has laps 1 to {}; lap {lap} isn't in it.",
                chosen.name(),
                chosen.laps.unwrap_or(0)
            );
        };
        let epoch = self
            .epochs
            .iter()
            .position(|span| span.id == epoch)
            .context("The lap's epoch isn't in the recording")?;
        Ok(Position {
            epoch,
            time: time.unwrap_or(self.epochs[epoch].first_time),
        })
    }

    /// Where playback is `by` after `at`: past an epoch's last row, the next epoch starts at its
    /// first, straight away. `None` past the recording's end.
    pub fn advance(&self, at: Position, by: Duration) -> Option<Position> {
        let time = at.time + by.as_secs_f64();
        if time <= self.epochs[at.epoch].last_time {
            return Some(Position { time, ..at });
        }
        let epoch = at.epoch + 1;
        let next = self.epochs.get(epoch)?;
        Some(Position {
            epoch,
            time: next.first_time,
        })
    }

    /// The recording's last moment.
    pub fn end(&self) -> Position {
        let epoch = self.epochs.len() - 1;
        Position {
            epoch,
            time: self.epochs[epoch].last_time,
        }
    }

    /// The sessions, one per line, for `--list`.
    pub fn describe(&self) -> String {
        self.sessions
            .iter()
            .enumerate()
            .map(|(i, session)| {
                let laps = match session.laps {
                    Some(1) => "1 lap".to_owned(),
                    Some(laps) => format!("{laps} laps"),
                    None => "no laps".to_owned(),
                };
                format!("{}. {}, {laps}", i + 1, session.name())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::replay::fixture::recording;

    fn replay(dir: &Path) -> (Connection, Timeline) {
        let conn = open(&recording(dir), dir).unwrap();
        let timeline = Timeline::load(&conn).unwrap();
        (conn, timeline)
    }

    #[test]
    fn sessions_join_epochs_split_by_a_replay() {
        let dir = tempfile::tempdir().unwrap();
        let (_conn, timeline) = replay(dir.path());
        assert_eq!(timeline.sessions.len(), 2);
        let race = &timeline.sessions[1];
        assert_eq!(race.epochs, 1..3);
        assert_eq!(race.session_type.as_deref(), Some("race"));
        assert_eq!(race.laps, Some(4));
        assert_eq!(timeline.sessions[0].laps, Some(3));
    }

    #[test]
    fn a_file_without_epochs_is_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        Connection::open(&old)
            .unwrap()
            .execute_batch("CREATE TABLE telemetry (id INTEGER PRIMARY KEY)")
            .unwrap();
        let error = open(&old, dir.path()).err().unwrap();
        assert!(error.to_string().contains("too old to replay"), "{error}");
    }

    #[test]
    fn default_is_the_last_session_from_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let start = timeline.start(&conn, None, None).unwrap();
        assert_eq!(
            start,
            Position {
                epoch: 1,
                time: 0.0
            }
        );
    }

    #[test]
    fn lap_found_in_a_later_epoch_of_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let start = timeline.start(&conn, None, Some(3)).unwrap();
        assert_eq!(
            start,
            Position {
                epoch: 2,
                time: 210.0
            }
        );
    }

    #[test]
    fn null_laps_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let start = timeline.start(&conn, Some(1), Some(3)).unwrap();
        assert_eq!(
            start,
            Position {
                epoch: 0,
                time: 200.0
            }
        );
    }

    #[test]
    fn missing_lap_says_what_there_is() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let error = timeline.start(&conn, None, Some(30)).unwrap_err();
        assert!(error.to_string().contains("laps 1 to 4"), "{error}");
    }

    #[test]
    fn missing_session_says_how_many() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, timeline) = replay(dir.path());
        let error = timeline.start(&conn, Some(5), None).unwrap_err();
        assert!(error.to_string().contains("2 sessions"), "{error}");
    }

    #[test]
    fn advance_moves_through_epochs_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let (_conn, timeline) = replay(dir.path());
        let by = Duration::from_secs(20);
        assert_eq!(
            timeline.advance(
                Position {
                    epoch: 0,
                    time: 280.0
                },
                by
            ),
            Some(Position {
                epoch: 1,
                time: 0.0
            })
        );
        assert_eq!(
            timeline.advance(
                Position {
                    epoch: 1,
                    time: 180.0
                },
                by
            ),
            Some(Position {
                epoch: 2,
                time: 210.0
            })
        );
        assert_eq!(
            timeline.advance(
                Position {
                    epoch: 1,
                    time: 100.0
                },
                by
            ),
            Some(Position {
                epoch: 1,
                time: 120.0
            })
        );
        assert_eq!(
            timeline.end(),
            Position {
                epoch: 2,
                time: 390.0
            }
        );
        assert_eq!(
            timeline.advance(timeline.end(), Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn describe_lists_each_session() {
        let dir = tempfile::tempdir().unwrap();
        let (_conn, timeline) = replay(dir.path());
        let text = timeline.describe();
        assert!(text.contains("1. practice at Spa, 3 laps"), "{text}");
        assert!(text.contains("2. race at Spa, 4 laps"), "{text}");
    }
}
