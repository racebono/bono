//! The job that learns from finished sessions: it keeps each session's log in the history, refits
//! the model from all of it and saves the numbers when they're no worse. One thread for the whole
//! app, so one refit runs at a time and the files have one writer.

use super::{
    fit::{accept, refit},
    history::{SessionLog, append, load_fitted, load_history, save_fitted, worth_keeping},
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

/// Where finished sessions' logs go: the folder of the history and the numbers, and the job's
/// queue. Cheap to clone.
#[derive(Clone)]
pub struct Learning {
    dir: PathBuf,
    queue: mpsc::Sender<SessionLog>,
}

impl Learning {
    /// Starts the job, on a thread of its own, keeping its files in `dir`. It ends once every
    /// clone is dropped and the logs queued by then are learned from. Nothing waits for it: Bono
    /// can quit mid-refit, as the numbers are saved whole or not at all.
    pub fn start(dir: PathBuf) -> Self {
        let (queue, logs) = mpsc::channel();
        let job_dir = dir.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("weather learning".into())
            .spawn(move || learn(&job_dir, &logs))
        {
            log::warn!("The weather model won't learn from this run's sessions: {e}");
        }
        Self { dir, queue }
    }

    /// A `Learning` whose logs go to the receiver returned, for a test to look at
    #[cfg(test)]
    pub fn capture(dir: PathBuf) -> (Self, mpsc::Receiver<SessionLog>) {
        let (queue, logs) = mpsc::channel();
        (Self { dir, queue }, logs)
    }

    /// The folder the history and the fitted numbers are kept in
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Queues a finished session's log. Never waits: logs queued while a refit runs wait their
    /// turn, in order.
    pub fn queue(&self, log: SessionLog) {
        if self.queue.send(log).is_err() {
            log::warn!("A session's weather wasn't learned from: the learning job isn't running");
        }
    }
}

/// The job: each log in turn, those already waiting kept before the refit, which then covers them
/// all
fn learn(dir: &Path, logs: &mpsc::Receiver<SessionLog>) {
    while let Ok(log) = logs.recv() {
        let mut kept = keep(dir, &log);
        for log in logs.try_iter() {
            kept |= keep(dir, &log);
        }
        if kept {
            refit_and_save(dir);
        }
    }
}

/// Appends `log` to the history in `dir` if it teaches the model anything. Whether it did.
pub(crate) fn keep(dir: &Path, log: &SessionLog) -> bool {
    if !worth_keeping(log) {
        return false;
    }
    match append(dir, log) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("A session's weather wasn't kept in {}: {e}", dir.display());
            false
        }
    }
}

/// Refits the numbers from the whole history and saves them, unless they're worse on the
/// reference sessions: then the current ones stay
fn refit_and_save(dir: &Path) {
    let history = load_history(dir);
    let current = load_fitted(dir);
    let candidate = refit(&current, &history);
    if !accept(&current, &candidate, &history) {
        log::info!(
            "The weather model's refit on {} sessions was worse on the reference sessions: the \
             current numbers stay",
            history.len()
        );
        return;
    }
    match save_fitted(dir, &candidate) {
        Ok(()) => log::info!(
            "The weather model was refitted on {} sessions",
            history.len()
        ),
        Err(e) => log::warn!(
            "The weather model's new numbers weren't saved in {}: {e}",
            dir.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engineer::weather::history::tests::dry_log;

    fn lines(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("history.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    #[test]
    fn keeps_only_sessions_that_teach_something() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!keep(dir.path(), &dry_log(0.0)));
        assert_eq!(lines(dir.path()), 0);
        assert!(keep(dir.path(), &dry_log(0.5)));
        assert_eq!(lines(dir.path()), 1);
    }

    #[test]
    fn a_folder_that_cant_be_written_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the folder should be
        let file = dir.path().join("weather");
        std::fs::write(&file, "").unwrap();
        assert!(!keep(&file, &dry_log(0.5)));
    }
}
