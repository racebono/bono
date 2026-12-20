//! Plays a saved recording as if a simulator were recording it live, for testing without one
//! (`bono --replay <file>`).
//!
//! A thread grows a new recording in a temporary folder, copying the saved one's rows into it as
//! their recorded moment comes (see `copy`), from a lap the pilot picks (see `timeline`). The
//! pretend simulator, "Replay", hands it to the app as LMU hands over its plugin's.

mod copy;
#[cfg(test)]
mod fixture;
mod timeline;

use crate::{
    sim::{Simulator, SimulatorSettings},
    sqlite::{Database, pool::Pool},
};
use bono_sim::recorder::DATABASE;
use copy::Copier;
use rusqlite::Connection;
use std::{
    ffi::OsString,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use timeline::{Position, Timeline};

/// How often the replay copies what's become due.
const TICK: Duration = Duration::from_millis(100);
const MAX_IDLE: NonZeroUsize = NonZeroUsize::new(2).unwrap();
const MAX_OPEN: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// What the command line asks to replay.
#[derive(Debug, PartialEq)]
pub struct Options {
    pub file: PathBuf,
    /// From 1; the last one if `None`
    pub session: Option<usize>,
    /// From 1; the session's start if `None`
    pub lap: Option<i64>,
    /// The game the recording came from, by the app's id for it (e.g. `lmu`)
    pub sim: &'static str,
    /// Only list the recording's sessions
    pub list: bool,
}

impl Options {
    /// Reads the command line's arguments (after the program's name): `None` without `--replay`,
    /// whatever else there is.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Self>, String> {
        let args = args.into_iter().collect::<Vec<_>>();
        if !args.iter().any(|arg| arg == "--replay") {
            return Ok(None);
        }

        let mut options = Self {
            file: PathBuf::new(),
            session: None,
            lap: None,
            sim: "lmu",
            list: false,
        };
        let mut file = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let name = arg.to_string_lossy().into_owned();
            if name == "--list" {
                options.list = true;
                continue;
            }
            let value = args.next().ok_or_else(|| match name.as_str() {
                "--replay" => "--replay needs the recording's file".to_owned(),
                _ => format!("{name} needs a value"),
            });
            // A number from 1
            let count = |value: OsString| {
                value
                    .to_str()
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        format!(
                            "{name} takes a number from 1, not {}",
                            value.to_string_lossy()
                        )
                    })
            };
            match name.as_str() {
                "--replay" => file = Some(PathBuf::from(value?)),
                "--session" => options.session = Some(count(value?)? as usize),
                "--lap" => options.lap = Some(count(value?)?.into()),
                "--sim" => {
                    let value = value?;
                    options.sim = match value.to_str() {
                        Some("lmu") => "lmu",
                        Some("rrre") => "rrre",
                        Some("iracing") => "iracing",
                        _ => {
                            return Err(format!(
                                "--sim is lmu, rrre or iracing, not {}",
                                value.to_string_lossy()
                            ));
                        }
                    }
                }
                _ => {
                    return Err(format!(
                        "A replay doesn't take {name}: it takes --replay <file>, --session <n>, \
                         --lap <n>, --sim <lmu, rrre or iracing> and --list"
                    ));
                }
            }
        }
        options.file = file.ok_or("--replay needs the recording's file")?;
        Ok(Some(options))
    }
}

/// The sessions of the recording in `file`, one per line. Blocks: it copies the file and reads it.
pub fn list(file: &Path) -> anyhow::Result<String> {
    let dir = tempfile::Builder::new().prefix("bono-replay").tempdir()?;
    let conn = timeline::open(file, dir.path())?;
    let text = Timeline::load(&conn)?.describe();
    drop(conn);
    Ok(text)
}

/// A recording being replayed. Its fields drop in order: the pool's connections close before the
/// folder they read goes.
pub struct Replay {
    pool: Option<Pool>,
    /// Set once everything before the start is copied
    ready: Arc<AtomicBool>,
    path: PathBuf,
    /// Dropped to stop the thread
    stop: Option<mpsc::Sender<()>>,
    /// Stops the copy in progress, for a thread told to stop mid-copy
    interrupt: rusqlite::InterruptHandle,
    thread: Option<JoinHandle<()>>,
    _dir: TempDir,
}

impl Replay {
    /// Starts replaying what `options` ask. Blocks: it copies the recording and reads it.
    pub fn start(options: &Options) -> anyhow::Result<Self> {
        Self::start_in(options, &std::env::temp_dir().join("bono-replay"))
    }

    /// Starts replaying into a new folder in `parent`, first removing what earlier replays left
    /// there: closing, the app's connections may still have the file open (on Windows, it then
    /// can't be deleted). A replay still running elsewhere keeps its files, as they're open.
    fn start_in(options: &Options, parent: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(parent)?;
        for entry in std::fs::read_dir(parent)?.flatten() {
            if let Err(e) = std::fs::remove_dir_all(entry.path()) {
                log::debug!("Not removing {}: {e}", entry.path().display());
            }
        }
        let dir = tempfile::Builder::new().tempdir_in(parent)?;
        let conn = timeline::open(&options.file, dir.path())?;
        let timeline = Timeline::load(&conn)?;
        let start = timeline.start(&conn, options.session, options.lap)?;
        let copier = Copier::new(&conn, &timeline)?;
        log::info!(
            "Replaying {} from session {}, {}",
            options.file.display(),
            options.session.map_or("last".to_owned(), |n| n.to_string()),
            options
                .lap
                .map_or("its start".to_owned(), |lap| format!("lap {lap}"))
        );

        let ready = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = mpsc::channel();
        let interrupt = conn.get_interrupt_handle();
        let thread = std::thread::Builder::new().name("replay".into()).spawn({
            let ready = ready.clone();
            move || match play(&conn, &timeline, copier, start, &ready, &stopped) {
                // Closing while it copies interrupts it
                Err(_) if stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected) => {}
                Err(e) => log::error!("The replay stopped: {e}"),
                Ok(()) => {}
            }
        })?;
        Ok(Self {
            pool: None,
            ready,
            path: dir.path().join(DATABASE),
            stop: Some(stop),
            interrupt,
            thread: Some(thread),
            _dir: dir,
        })
    }
}

/// Copies everything before `start`, then what becomes due as time goes by, until the recording
/// ends or `stopped` disconnects.
fn play(
    conn: &Connection,
    timeline: &Timeline,
    mut copier: Copier,
    start: Position,
    ready: &AtomicBool,
    stopped: &mpsc::Receiver<()>,
) -> rusqlite::Result<()> {
    if stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
        return Ok(());
    }
    let began = Instant::now();
    copier.copy_until(conn, timeline, start)?;
    timeline::go_live(conn)?;
    log::info!(
        "Replay: copied what came before the start in {:.1?}",
        began.elapsed()
    );
    ready.store(true, Ordering::Release);

    let (mut at, mut last) = (start, Instant::now());
    while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(TICK) {
        let now = Instant::now();
        let Some(next) = timeline.advance(at, now - last) else {
            copier.copy_until(conn, timeline, timeline.end())?;
            log::info!("The replay reached the end of the recording");
            return Ok(());
        };
        copier.copy_until(conn, timeline, next)?;
        (at, last) = (next, now);
    }
    Ok(())
}

impl Drop for Replay {
    /// Stops the thread and waits for it, interrupting the copy in progress (the first can take
    /// many seconds). `sqlite3_interrupt` is a documented no-op if called before a statement starts
    /// or between statements, so re-signal until the replay thread exits.
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            while !thread.is_finished() {
                self.interrupt.interrupt();
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = thread.join();
        }
    }
}

impl Simulator for Replay {
    /// Nothing until what came before the start is copied, so the app never sees half of it.
    fn database(&mut self, _running: bool) -> Option<&Pool> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        Some(self.pool.get_or_insert_with(|| {
            Pool::new(
                Database::read_only(Arc::new(self.path.clone())),
                MAX_IDLE,
                MAX_OPEN,
            )
        }))
    }

    fn apply(&mut self, _settings: &SimulatorSettings) {
        log::info!("A replay keeps the recording's settings");
    }

    fn clear(&mut self) {
        log::info!("A replay doesn't clear its recording");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn options(file: PathBuf) -> Options {
        Options {
            file,
            session: None,
            lap: Some(3),
            sim: "lmu",
            list: false,
        }
    }

    async fn ready(replay: &mut Replay) -> Pool {
        for _ in 0..500 {
            if let Some(pool) = replay.database(true) {
                return pool.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the replay never got ready");
    }

    fn parse(args: &[&str]) -> Result<Option<Options>, String> {
        Options::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parse_without_replay_starts_normally() {
        assert_eq!(parse(&["--lap", "3"]), Ok(None));
        assert_eq!(parse(&[]), Ok(None));
    }

    #[test]
    fn parse_reads_every_option() {
        let options = parse(&[
            "--replay",
            "a b.db",
            "--session",
            "2",
            "--lap",
            "12",
            "--sim",
            "rrre",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            options,
            Options {
                file: "a b.db".into(),
                session: Some(2),
                lap: Some(12),
                sim: "rrre",
                list: false,
            }
        );
        assert!(
            parse(&["--replay", "x.db", "--list"])
                .unwrap()
                .unwrap()
                .list
        );
    }

    #[test]
    fn parse_defaults_to_lmu() {
        let options = parse(&["--replay", "x.db"]).unwrap().unwrap();
        assert_eq!(
            (options.sim, options.session, options.lap),
            ("lmu", None, None)
        );
    }

    #[test]
    fn parse_rejects_bad_input() {
        for (args, says) in [
            (&["--replay"][..], "--replay"),
            (&["--replay", "x.db", "--lap", "zero"], "--lap"),
            (&["--replay", "x.db", "--lap", "0"], "--lap"),
            (&["--replay", "x.db", "--lap"], "--lap"),
            (&["--replay", "x.db", "--session", "0"], "--session"),
            (
                &["--replay", "x.db", "--sim", "acc"],
                "lmu, rrre or iracing",
            ),
            (&["--replay", "x.db", "--speed", "2"], "--speed"),
        ] {
            let error = parse(args).expect_err(&format!("{args:?}"));
            assert!(error.contains(says), "{args:?}: {error}");
        }
    }

    #[test]
    fn list_describes_the_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let text = list(&fixture::recording(dir.path())).unwrap();
        assert!(text.contains("2. race at Spa, 4 laps"), "{text}");
    }

    #[tokio::test]
    async fn replay_serves_the_copy_once_ready() {
        let dir = tempfile::tempdir().unwrap();
        let mut replay = Replay::start(&options(fixture::recording(dir.path()))).unwrap();
        let pool = ready(&mut replay).await;
        let conn = pool.get().await.unwrap();
        let (latest, practice) = conn
            .run(|conn| {
                conn.query_row(
                    "SELECT (SELECT max(session_time) FROM telemetry WHERE epoch = 3), \
                     (SELECT count(*) FROM telemetry WHERE epoch = 1)",
                    [],
                    |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?)),
                )
            })
            .await
            .unwrap();
        assert!(latest <= 211.0, "{latest}");
        // Every practice row: 30 of each car, and the one without a lap
        assert_eq!(practice, 61);
        drop(conn);
        drop(pool);
        tokio::task::spawn_blocking(move || drop(replay))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn starting_removes_what_earlier_replays_left() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("replays");
        let left = parent.join("bono-replay-earlier");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join(DATABASE), b"left behind").unwrap();

        let replay = Replay::start_in(&options(fixture::recording(dir.path())), &parent).unwrap();
        assert!(!left.exists());
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 1);
        tokio::task::spawn_blocking(move || drop(replay))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn closing_during_the_first_copy_stops_it() {
        // A last session with millions of rows before lap 2: its first copy takes seconds
        let dir = tempfile::tempdir().unwrap();
        let saved = fixture::recording(dir.path());
        Connection::open(&saved)
            .unwrap()
            .execute_batch(
                "INSERT INTO epoch (id, reason, telemetry_from, session_from, standings_from) \
                 VALUES (4, 'session', (SELECT max(id) + 1 FROM telemetry), \
                 (SELECT max(id) + 1 FROM session), (SELECT max(id) + 1 FROM standings));
                 INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time, lap) \
                 VALUES (4, 1, 1, 0.0, 1);
                 WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3000000) \
                 INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time, lap) \
                 SELECT 4, 2, 0, x * 0.00001, 1 FROM n;
                 INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time, lap) \
                 VALUES (4, 1, 1, 100.0, 2);",
            )
            .unwrap();
        let replay = Replay::start(&Options {
            lap: Some(2),
            ..options(saved)
        })
        .unwrap();
        let dropped = tokio::task::spawn_blocking(move || drop(replay));
        tokio::time::timeout(Duration::from_secs(1), dropped)
            .await
            .expect("closing waited for the first copy")
            .unwrap();
    }

    #[tokio::test]
    async fn dropping_the_replay_stops_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let mut replay = Replay::start(&options(fixture::recording(dir.path()))).unwrap();
        drop(ready(&mut replay).await);
        let dropped = tokio::task::spawn_blocking(move || drop(replay));
        tokio::time::timeout(Duration::from_secs(2), dropped)
            .await
            .expect("dropping the replay hung")
            .unwrap();
    }
}
