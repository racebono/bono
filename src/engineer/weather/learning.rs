//! Learning from finished sessions: each session's log is kept in the history by the thread that
//! read it, then a job refits the model from all of it and saves the numbers when they're no worse.
//! One job thread for the whole app, so one refit runs at a time and `fitted.json` has one writer.

use super::{
    fit::{accept, refit},
    history::{SessionLog, append, load_fitted, load_history, save_fitted, worth_keeping},
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

/// Where finished sessions' logs go: the folder of the history and the numbers, and the refit job
/// to wake. Cheap to clone.
#[derive(Clone)]
pub struct Learning {
    dir: PathBuf,
    refit: mpsc::Sender<()>,
}

impl Learning {
    /// Starts the refit job, on a thread of its own, keeping its files in `dir`. It ends once every
    /// clone is dropped. Nothing waits for it: Bono can quit mid-refit, as the numbers are saved
    /// whole or not at all, and the next refit covers the history it missed.
    pub fn start(dir: PathBuf) -> Self {
        let (refit, wakes) = mpsc::channel();
        let job_dir = dir.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("weather learning".into())
            .spawn(move || learn(&job_dir, &wakes))
        {
            log::warn!("The weather model won't be refitted in this run: {e}");
        }
        Self { dir, refit }
    }

    /// A `Learning` whose refits are only counted on the receiver returned, for a test
    #[cfg(test)]
    pub fn capture(dir: PathBuf) -> (Self, mpsc::Receiver<()>) {
        let (refit, wakes) = mpsc::channel();
        (Self { dir, refit }, wakes)
    }

    /// The folder the history and the fitted numbers are kept in
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Keeps a finished session's log in the history, if it teaches the model anything, and wakes
    /// the refit job. Appends one line on the caller's thread (the data thread's): saved before
    /// it returns, so a log isn't lost to Bono quitting. Never waits for a refit.
    pub fn keep(&self, log: &SessionLog) {
        if keep(&self.dir, log) && self.refit.send(()).is_err() {
            log::warn!("The weather model wasn't refitted: the learning job isn't running");
        }
    }
}

/// The job: a refit for each wake, the wakes that came in the meantime covered by it
fn learn(dir: &Path, wakes: &mpsc::Receiver<()>) {
    while wakes.recv().is_ok() {
        wakes.try_iter().for_each(drop);
        refit_and_save(dir);
    }
}

/// Appends `log` to the history in `dir` if it teaches the model anything and isn't there yet.
/// Whether it was appended.
fn keep(dir: &Path, log: &SessionLog) -> bool {
    if !worth_keeping(log) {
        return false;
    }
    match append(dir, log) {
        Ok(appended) => appended,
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
    fn a_kept_session_wakes_the_refit_once() {
        let dir = tempfile::tempdir().unwrap();
        let (learning, wakes) = Learning::capture(dir.path().to_owned());
        learning.keep(&dry_log(0.0));
        learning.keep(&dry_log(0.5));
        // The same session again teaches nothing new
        learning.keep(&dry_log(0.5));
        assert_eq!(wakes.try_iter().count(), 1);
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
