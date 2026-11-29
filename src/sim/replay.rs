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
    num::NonZeroUsize,
    path::PathBuf,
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

/// A recording being replayed. Its fields drop in order: the pool's connections close before the
/// folder they read goes.
pub struct Replay {
    pool: Option<Pool>,
    /// Set once everything before the start is copied
    ready: Arc<AtomicBool>,
    path: PathBuf,
    /// Dropped to stop the thread
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    _dir: TempDir,
}

impl Replay {
    /// Starts replaying what `options` ask. Blocks: it copies the recording and reads it.
    pub fn start(options: &Options) -> anyhow::Result<Self> {
        let dir = tempfile::Builder::new().prefix("bono-replay").tempdir()?;
        let conn = timeline::open(&options.file, dir.path())?;
        let timeline = Timeline::load(&conn)?;
        let start = timeline.start(&conn, options.session, options.lap)?;
        let copier = Copier::new(&conn)?;
        log::info!(
            "Replaying {} from session {}, {}",
            options.file.display(),
            options.session.map_or("last".to_owned(), |n| n.to_string()),
            options.lap.map_or("its start".to_owned(), |lap| format!("lap {lap}"))
        );

        let ready = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::Builder::new().name("replay".into()).spawn({
            let ready = ready.clone();
            move || {
                if let Err(e) = play(&conn, &timeline, copier, start, &ready, &stopped) {
                    log::error!("The replay stopped: {e}");
                }
            }
        })?;
        Ok(Self {
            pool: None,
            ready,
            path: dir.path().join(DATABASE),
            stop: Some(stop),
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
    let began = Instant::now();
    copier.copy_until(conn, timeline, start)?;
    log::info!("Replay: copied what came before the start in {:.1?}", began.elapsed());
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
    /// Stops the thread and waits for it: blocks for as long as its copy in progress takes.
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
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
