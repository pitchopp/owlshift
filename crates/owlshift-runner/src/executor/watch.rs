//! A process tree stopped at its deadline by a thread of its own, for the
//! runs whose output is streamed rather than captured: the harness run and
//! the gate's commands. The executor's own git commands are captured by
//! `owlshift_platform::process::run_command` (see `git.rs`).
//!
//! A harness run's driver may also stop its tree before the deadline, with
//! the watchdog's [`RunStop`] (OWL-319).
//!
//! The watch holds the run's tree and nothing else does: it is shared with
//! the deadline's thread and each [`RunStop`] only until [`Watchdog::end`]
//! takes it to stop it, withdraw it and reap its root (OWL-681). A tree kept
//! live past its run's end had every later stop of the process, and its
//! sentinel at a hard kill, signal a group id its reaped root had freed.

use std::io;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owlshift_platform::process::{AtCheckedStop, ProcessTree};

/// A run's tree, until [`Watchdog::end`] takes it.
type Slot = Arc<Mutex<Option<ProcessTree>>>;

/// Watches a process tree and stops it when the deadline passes.
pub(crate) struct Watchdog {
    cancel: Option<Sender<()>>,
    fired: Arc<AtomicBool>,
    /// Shared with the [`RunStop`]s this watch hands out.
    stopped: Arc<AtomicBool>,
    tree: Slot,
    thread: Option<JoinHandle<()>>,
}

/// Stops a run's whole process tree from its harness's driver, before the
/// deadline: on Unix its process group and what left it (OWL-451), on
/// Windows its Job Object. A run
/// stopped so is judged by its harness's own end, never as timed out, even
/// when the deadline passed in the same moment (OWL-319). Once the run has
/// ended it stops nothing.
#[derive(Debug)]
pub struct RunStop {
    tree: Slot,
    stopped: Arc<AtomicBool>,
}

impl RunStop {
    /// Stops every process of the run's tree, without waiting for them to
    /// end. Best effort: should the stop fail, the deadline still stops the
    /// tree, and the executor stops it again once the run is driven.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        kill(&self.tree);
    }
}

/// Spawns `command` as the root of a process tree, and starts a watchdog
/// that stops the whole tree `timeout` from now. A run, so a checked stop
/// of a watch or a step stops the tree at once (OWL-161). With `left_in`,
/// the worktree a harness run (OWL-452) or a gate or setup command
/// (OWL-455) works in, every stop of the tree also reaches what it left
/// there once its parent and group leader ended; `None` for a tree that
/// works in no worktree.
pub(crate) fn spawn(
    command: &mut Command,
    timeout: Duration,
    left_in: Option<&Path>,
) -> io::Result<(Child, Watchdog)> {
    let (child, tree) = match left_in {
        Some(worktree) => ProcessTree::spawn_in(command, AtCheckedStop::Stopped, worktree)?,
        None => ProcessTree::spawn_for(command, AtCheckedStop::Stopped)?,
    };
    let tree = Arc::new(Mutex::new(Some(tree)));
    let (cancel, cancelled) = mpsc::channel::<()>();
    let fired = Arc::new(AtomicBool::new(false));
    let thread = {
        let tree = Arc::clone(&tree);
        let fired = Arc::clone(&fired);
        thread::spawn(move || {
            // The sender is dropped when the watch ends: that is the only
            // other way out of the wait.
            if let Err(RecvTimeoutError::Timeout) = cancelled.recv_timeout(timeout) {
                fired.store(true, Ordering::SeqCst);
                // Best effort; the caller stops the tree again at the end.
                kill(&tree);
            }
        })
    };
    let watchdog = Watchdog {
        cancel: Some(cancel),
        fired,
        stopped: Arc::new(AtomicBool::new(false)),
        tree,
        thread: Some(thread),
    };
    Ok((child, watchdog))
}

impl Watchdog {
    /// A handle that stops the watched tree before the deadline.
    pub(crate) fn run_stop(&self) -> RunStop {
        RunStop {
            tree: Arc::clone(&self.tree),
            stopped: Arc::clone(&self.stopped),
        }
    }

    /// Ends the run, its root `child`: ends the watch, stops every process
    /// of the tree and the root, withdraws the tree, then reaps the root
    /// (OWL-681), in the order [`ProcessTree::reap`] keeps; the root's
    /// status stays in `child`. Whether the deadline passed and the tree
    /// was stopped for it. A run its driver stopped with
    /// [`Watchdog::run_stop`]'s handle did not time out, whichever stop came
    /// first: the driver stops a run for a reason of its own, such as a
    /// Codex critic's call to a collaboration tool, which says more than the
    /// deadline (OWL-319).
    ///
    /// The watch's thread is waited for first, with the stop it may be
    /// making at the deadline. A root that its harness's driver reaped
    /// already freed its pid, the group's id, before this stop: the group's
    /// remaining processes keep that id theirs, and once none is left a stop
    /// could reach another group, the window runtime and operations accepts
    /// (item 2, OWL-681).
    pub(crate) fn end(mut self, child: &mut Child) -> bool {
        self.cancel.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let timed_out = self.fired.load(Ordering::SeqCst) && !self.stopped.load(Ordering::SeqCst);
        // Taken out of the slot, so no stop handed out reaches it any more.
        let tree = lock(&self.tree).take();
        if let Some(tree) = tree {
            // Best effort, as the reap: the root's status is read again
            // through `child`, and its end is the caller's to judge.
            let _ = tree.kill();
            let _ = child.kill();
            let _ = tree.reap(child);
        }
        timed_out
    }
}

impl Drop for Watchdog {
    /// A watch dropped without [`Watchdog::end`] ends too, without waiting
    /// for its thread. Its tree is withdrawn once its thread and the stops
    /// it handed out have let go of it, without being stopped, as a dropped
    /// [`ProcessTree`] is.
    fn drop(&mut self) {
        self.cancel.take();
    }
}

/// The run's tree, if it has not ended. A panic cannot leave it
/// half-updated, so a poisoned lock is used as is.
fn lock(tree: &Mutex<Option<ProcessTree>>) -> MutexGuard<'_, Option<ProcessTree>> {
    tree.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stops every process of the run's tree, if it has not ended. Best effort.
fn kill(tree: &Mutex<Option<ProcessTree>>) {
    if let Some(tree) = lock(tree).as_ref() {
        let _ = tree.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that exits at once.
    fn quick() -> Command {
        if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit"]);
            command
        } else {
            Command::new("true")
        }
    }

    /// OWL-681: a run that ended, its root reaped first as its harness's
    /// driver reaps it, leaves no tree that a stop it handed out, or any
    /// stop of the process, could reach: `end` took it from the watch and
    /// withdrew it through `ProcessTree::reap`, whose drop withdraws it
    /// (`signals`' `a_tree_is_registered_until_its_handle_is_dropped`).
    #[test]
    fn a_run_ended_leaves_no_tree_to_stop() {
        let (mut child, watchdog) = spawn(&mut quick(), Duration::from_secs(120), None).unwrap();
        let stop = watchdog.run_stop();
        assert!(child.wait().unwrap().success());
        assert!(!watchdog.end(&mut child));
        assert!(lock(&stop.tree).is_none());
        // Nothing left to stop, and nothing kept.
        stop.stop();
        assert!(lock(&stop.tree).is_none());
        assert_eq!(Arc::strong_count(&stop.tree), 1);
    }
}
