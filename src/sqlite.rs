use rusqlite::{InterruptHandle, OpenFlags, PrepFlags};
use slab::Slab;
use std::{
    mem::ManuallyDrop,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::OwnedSemaphorePermit;

type DatabasePath = Arc<dyn AsRef<Path> + Send + Sync>;

pub mod pool;

#[derive(Clone)]
pub struct Database {
    path: DatabasePath,
    flags: OpenFlags,
}

impl Database {
    #[inline]
    pub fn path(&self) -> &Path {
        (*self.path).as_ref()
    }

    /// Read-write, created if missing, in WAL mode. `path` can be a `TempPath`, deleting the
    /// database with the last clone.
    #[inline]
    pub fn new(path: Arc<impl AsRef<Path> + Send + Sync + 'static>) -> Self {
        Self {
            path,
            flags: OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE,
        }
    }

    /// Read-only, for a database another process writes: it must exist, and is never changed.
    #[inline]
    pub fn read_only(path: Arc<impl AsRef<Path> + Send + Sync + 'static>) -> Self {
        Self {
            path,
            flags: OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_READ_ONLY,
        }
    }

    pub async fn open(&self) -> anyhow::Result<Connection> {
        let (path, flags) = (self.path.clone(), self.flags);
        let (send, recv) = tokio::sync::oneshot::channel();
        let handle = std::thread::Builder::new()
            .name("sqlite thread".into())
            .spawn(move || {
                worker(path, flags, send)
            })?;

        let conn = recv.await??;
        return Ok(Connection {
            conn: ManuallyDrop::new(conn),
            handle: ManuallyDrop::new(handle),
        });
    }

    async fn open_permited(&self, permit: OwnedSemaphorePermit) -> anyhow::Result<Connection> {
        let (path, flags) = (self.path.clone(), self.flags);
        let (send, recv) = tokio::sync::oneshot::channel();
        let handle = std::thread::Builder::new()
            .name("sqlite thread".into())
            .spawn(move || {
                worker(path, flags, send);
                drop(permit);
            })?;

        let conn = recv.await??;
        return Ok(Connection {
            conn: ManuallyDrop::new(conn),
            handle: ManuallyDrop::new(handle),
        });
    }
}

pub struct Connection {
    conn: ManuallyDrop<OpenConnection>,
    handle: ManuallyDrop<std::thread::JoinHandle<()>>,
}

impl Connection {
    pub fn prepare<'conn>(
        &'conn self,
        sql: String,
    ) -> impl Future<Output = rusqlite::Result<Statement<'conn>>> + Send + 'conn {
        self.prepare_with_flags(sql, PrepFlags::default())
    }

    pub fn prepare_with_flags<'conn>(
        &'conn self,
        sql: String,
        flags: PrepFlags,
    ) -> impl Future<Output = rusqlite::Result<Statement<'conn>>> + Send + 'conn {
        let id = self.run_impl(move |conn, stmts| {
            Ok::<_, rusqlite::Error>(stmts.insert(conn.prepare_with_flags(&sql, flags)?))
        });

        return async move {
            Ok::<_, rusqlite::Error>(Statement {
                conn: self,
                id: id.await?,
            })
        };
    }

    pub fn run<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> T + Send + 'static,
    ) -> impl Future<Output = T> + Send + 'static
    where
        T: Send + 'static,
    {
        return self.run_impl(move |conn, _| f(conn));
    }

    fn run_impl<T, F>(&self, f: F) -> impl Future<Output = T> + Send + 'static + use<T, F>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a rusqlite::Connection, &mut Slab<rusqlite::Statement<'a>>) -> T
            + Send
            + 'static,
    {
        let (send, recv) = tokio::sync::oneshot::channel::<std::thread::Result<T>>();
        if self
            .conn
            .channel
            .send(Box::new(move |conn, stmts| {
                let _ = send.send(catch_unwind(AssertUnwindSafe(move || f(conn, stmts))));
            }))
            .is_err()
        {
            panic!("channel closed");
        }

        return async move {
            match recv.await.unwrap() {
                Ok(t) => t,
                Err(payload) => resume_unwind(payload),
            }
        };
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let handle = unsafe { ManuallyDrop::take(&mut self.handle) };
        unsafe { ManuallyDrop::drop(&mut self.conn) };
        tokio::task::block_in_place(move || {
            if let Err(payload) = handle.join() {
                resume_unwind(payload);
            }
        });
    }
}

pub struct Statement<'conn> {
    conn: &'conn Connection,
    id: usize,
}

impl Statement<'_> {
    pub fn run<T>(
        &self,
        f: impl FnOnce(&rusqlite::Statement) -> T + Send + 'static,
    ) -> impl Future<Output = T> + Send + 'static
    where
        T: Send + 'static,
    {
        let id = self.id;
        return self.conn.run_impl(move |_, stmts| f(&stmts[id]));
    }

    pub fn finalize(self) -> impl Future<Output = rusqlite::Result<()>> + Send + 'static {
        let this = ManuallyDrop::new(self);
        let id = this.id;
        return this
            .conn
            .run_impl(move |_, stmts| stmts.remove(id).finalize());
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        let id = self.id;
        let _ = self
            .conn
            .run_impl(move |_, stmts| drop(stmts.try_remove(id)));
    }
}

fn worker(
    path: DatabasePath,
    flags: OpenFlags,
    start: tokio::sync::oneshot::Sender<rusqlite::Result<OpenConnection>>,
) {
    let conn = (|| {
        let conn = if flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE) {
            rusqlite::Connection::open_with_flags((*path).as_ref(), flags)?
        } else {
            bono_sim::recorder::ensure_vfs()
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            rusqlite::Connection::open_with_flags_and_vfs(
                (*path).as_ref(),
                flags,
                bono_vfs::VFS_NAME,
            )?
        };
        if flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE) {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        } else {
            // The writer can briefly hold the database (a checkpoint, clearing it): wait for it
            conn.busy_timeout(Duration::from_secs(1))?;
            // The default 2 MiB cache is smaller than one 8 MiB BONOVFS1 chunk
            conn.pragma_update(None, "cache_size", -16_384)?;
            conn.pragma_update(None, "temp_store", "MEMORY")?;
        }
        Ok(conn)
    })();

    let conn = match conn {
        Ok(conn) => conn,
        Err(e) => {
            let _ = start.send(Err(e));
            return;
        }
    };

    let mut stmts = Slab::<rusqlite::Statement>::new();
    let (send, recv) = std::sync::mpsc::channel();
    if start
        .send(Ok(OpenConnection {
            channel: send,
            interrupt: conn.get_interrupt_handle(),
        }))
        .is_err()
    {
        return;
    }

    while let Ok(f) = recv.recv() {
        f(&conn, &mut stmts);
    }
}

struct OpenConnection {
    channel: std::sync::mpsc::Sender<Task>,
    interrupt: InterruptHandle,
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.interrupt.interrupt();
    }
}

type Task = Box<
    dyn for<'a> FnOnce(&'a rusqlite::Connection, &mut Slab<rusqlite::Statement<'a>>)
        + Send
        + 'static,
>;

#[cfg(test)]
mod tests {
    use super::*;
    use bono_sim::{
        recorder::{Recorder, latest_recording},
        sql,
        sys::{bono_session_info, bono_standing, bono_telemetry},
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn reads_bvfs_container_and_legacy_plain_db() {
        let dir = tempfile::tempdir().unwrap();

        // 1. bvfs container written by Recorder
        let bvfs_dir = dir.path().join("bvfs");
        let recorder = Recorder::new(&bvfs_dir).unwrap();
        let mut session = bono_session_info::default();
        session.session_time = Some(10.0).into();
        session.track = Some("Spa".to_owned()).into();
        session.session_type = Some("race".to_owned()).into();
        let mut standing = bono_standing::default();
        standing.vehicle_id = Some(1).into();
        standing.is_player = Some(true).into();
        recorder.push_scoring(session, vec![standing]);
        let mut telem = bono_telemetry::default();
        telem.vehicle_id = Some(1).into();
        telem.session_time = Some(10.0).into();
        assert!(recorder.wants_telemetry(1, 10.0, 0.0));
        recorder.push_telemetry(&telem);
        recorder.flush();
        let bvfs_path = latest_recording(&bvfs_dir).unwrap();
        drop(recorder);
        assert!(std::fs::read(&bvfs_path).unwrap().starts_with(b"BONOVFS1"));

        // 2. Legacy plain SQLite file
        let plain_path = dir.path().join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&plain_path).unwrap();
            sql::create_tables(&conn).unwrap();
            sql::begin_epoch(&conn, 1, sql::EpochReason::Start).unwrap();
            conn.execute(
                "INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time) VALUES (1, 1, 1, 10.0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session (epoch, track, session_type, session_time) VALUES (1, 'Spa', 'race', 10.0)",
                [],
            )
            .unwrap();
        }
        assert!(
            std::fs::read(&plain_path)
                .unwrap()
                .starts_with(b"SQLite format 3\0")
        );

        for path in [bvfs_path, plain_path] {
            // Database::read_only (sqlite.rs)
            let db = Database::read_only(Arc::new(path.clone()));
            let conn = db.open().await.unwrap();
            let count: i64 = conn
                .run(|c| c.query_row("SELECT count(*) FROM telemetry", [], |r| r.get(0)))
                .await
                .unwrap();
            assert_eq!(count, 1, "sqlite.rs failed on {}", path.display());
            drop(conn);

            // spotter::open (bvfs read-only + 1s busy timeout)
            let sconn = crate::spotter::open(&path).unwrap();
            let scount: i64 = sconn
                .query_row("SELECT count(*) FROM telemetry", [], |r| r.get(0))
                .unwrap();
            assert_eq!(scount, 1, "spotter::open failed on {}", path.display());
            drop(sconn);

            // replay::list (timeline::open + ATTACH ?mode=ro&vfs=bvfs)
            let listing = crate::sim::replay::list(&path).unwrap();
            assert!(listing.contains("Spa"), "replay list failed on {}: {listing}", path.display());
        }
    }
}
