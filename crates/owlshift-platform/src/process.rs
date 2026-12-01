//! Finding a program on the `PATH`, running it to completion with a deadline,
//! and stopping a whole process tree.
//!
//! [`run`] is for short probes such as `git --version`: a run that has not
//! finished by its deadline is stopped with every process it started, never
//! waited on. [`run_command`] runs a command the caller prepared the same
//! way, keeping as much of its output as the caller asks for. [`ProcessTree`] is the mechanism, shared with the executor;
//! [`stop_trees_on_signal`] stops the live trees when the process is told to
//! end, and, on Unix, `stop_trees_when_killed` when it is killed outright;
//! [`stop_by_degrees`] makes it stop by degrees instead (OWL-161).
//! [`hand_over_on_descriptor`] gives a child a secret on an inherited
//! descriptor, never in its environment, and [`take_handed_over`] reads it;
//! [`bind_loopback`], [`hand_over_listener`] and [`adopt_listener`] hand the
//! web UI's listening socket from the daemon to its child (OWL-467).

#[cfg(unix)]
mod descendants;
mod handover;
#[cfg(unix)]
mod sentinel;
mod signals;
mod tree;

pub use handover::{
    adopt_file, adopt_listener, bind_loopback, hand_over_file, hand_over_listener,
    hand_over_on_descriptor, take_handed_over,
};
#[cfg(unix)]
pub use sentinel::{SentinelProbe, SentinelStatus, probe_sentinel};
pub use signals::{
    AtCheckedStop, Degree, asked, end_step_stop, step_stop_asked, stop_by_degrees, stop_step,
    stop_trees_on_signal, wait_asked,
};
#[cfg(unix)]
pub use signals::{sentinel_status, stop_trees_when_killed};
pub use tree::{ExitWatch, ProcessTree};

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

/// The most bytes [`run`] keeps from each output stream; the rest is read and
/// dropped.
pub const OUTPUT_CAP: usize = 64 * 1024;

/// How often the sentinel's waits check on a process.
#[cfg(unix)]
const POLL: Duration = Duration::from_millis(10);

/// What a finished program returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captured {
    /// The exit code; `None` when a signal ended the program.
    pub code: Option<i32>,
    /// Standard output, up to the run's output cap.
    pub stdout: Vec<u8>,
    /// Standard error, up to the run's output cap.
    pub stderr: Vec<u8>,
}

impl Captured {
    /// Whether the program exited with status 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Why a program gave no result.
#[derive(Debug)]
pub enum RunError {
    /// It could not be started or watched, or its output could not be read.
    Io(io::Error),
    /// It, or a process holding its output open, outlived the deadline.
    TimedOut,
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not run it: {error}"),
            Self::TimedOut => f.write_str("it did not answer in time"),
        }
    }
}

impl std::error::Error for RunError {}

/// This process's own binary, as a process it starts runs it (OWL-435,
/// architecture section 5, "An upgrade"): the binary resolved when this
/// process started, so that a binary replaced on disk since then is not the
/// one a later spawn runs, where the system allows it. A process started
/// from the copy [`pin_own_program`] made is that copy here, so the
/// daemon's children spawn their own children from it too (OWL-553).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnProgram {
    /// What to spawn: on Linux `/proc/self/exe`, which the kernel resolves to
    /// the very file this process runs, even once removed or replaced on
    /// disk (checked on 2026-10-25 in debian:12); elsewhere [`Self::path`],
    /// or the copy [`pin_own_program`] made.
    pub spawn: PathBuf,
    /// Where the binary was when this process started, for a person to read.
    pub path: PathBuf,
}

/// [`OwnProgram`] of this process.
pub fn own_program() -> io::Result<OwnProgram> {
    let path = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    {
        let pinned = PathBuf::from("/proc/self/exe");
        if pinned.exists() {
            return Ok(OwnProgram {
                spawn: pinned,
                path,
            });
        }
    }
    Ok(OwnProgram {
        spawn: path.clone(),
        path,
    })
}

/// This process's own binary, pinned for every process it starts until this
/// is dropped (OWL-553, architecture section 5, "An upgrade"): on Linux
/// [`own_program`]'s `/proc/self/exe`, which needs no copy; elsewhere a copy
/// of the binary, which no upgrade replaces, removed with its folder when
/// this is dropped. macOS has no path to a file replaced on disk since a
/// process started from it, and does not execute a descriptor held open on
/// it: executing `/dev/fd/3` was refused ("permission denied") on
/// 2026-11-13, on macOS 26.6.2.
#[derive(Debug)]
pub struct Pinned {
    /// What to spawn, and where the binary was.
    pub program: OwnProgram,
    /// The copy's folder, when a copy was made.
    folder: Option<PathBuf>,
}

impl Drop for Pinned {
    fn drop(&mut self) {
        if let Some(folder) = &self.folder {
            // A folder that stays is removed by the next pin.
            let _ = fs::remove_dir_all(folder);
        }
    }
}

/// Pins this process's own binary for the processes it starts ([`Pinned`]).
///
/// A copy goes to `dir/<pid>/`, under the binary's own file name, so that it
/// names itself as the binary does; whatever else `dir` holds is removed
/// first, being what an earlier pin left. So only one process may pin into
/// `dir` at a time, which the daemon's lock ensures. The copy is a clone
/// where the file system makes one (APFS), else a plain copy, as across two
/// volumes (`std::fs::copy`: `fclonefileat`, then `fcopyfile`, on macOS).
pub fn pin_own_program(dir: &Path) -> io::Result<Pinned> {
    pin_own(dir, Sweep::All)
}

/// [`pin_own_program`] for a process that may share `dir` with others
/// running at the same time, a watch typed in a terminal (OWL-560): the copy
/// goes to `dir/<pid>/` as well, but what the pin removes first is only the
/// folders, named by a process id, of processes that have ended, and its own
/// pid's, left by an ended process that had the same id. Whatever else `dir`
/// holds is left alone. A folder whose id another process has taken since
/// stays until that process ends.
#[cfg(unix)]
pub fn pin_own_program_among(dir: &Path) -> io::Result<Pinned> {
    pin_own(dir, Sweep::Ended)
}

/// This process's own binary pinned: on Linux with no copy, elsewhere by
/// [`pin_copy`].
fn pin_own(dir: &Path, sweep: Sweep) -> io::Result<Pinned> {
    let own = own_program()?;
    #[cfg(target_os = "linux")]
    {
        if own.spawn != own.path {
            return Ok(Pinned {
                program: own,
                folder: None,
            });
        }
    }
    pin_copy(own.path, dir, std::process::id(), sweep)
}

/// What a pin removes of what `dir` holds before it makes its copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sweep {
    /// Everything: the pinner is alone in `dir` ([`pin_own_program`]).
    All,
    /// The folders of processes that have ended
    /// ([`pin_own_program_among`]).
    #[cfg(unix)]
    Ended,
}

impl Sweep {
    /// Whether a pin by process `id` removes `left`, an entry of its folder.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn removes(self, left: &Path, id: u32) -> io::Result<bool> {
        match self {
            Self::All => Ok(true),
            #[cfg(unix)]
            Self::Ended => {
                let pid = left
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.parse::<u32>().ok());
                let Some(pid) = pid else {
                    return Ok(false);
                };
                if !fs::symlink_metadata(left)?.is_dir() {
                    return Ok(false);
                }
                Ok(pid == id || !runs(pid))
            }
        }
    }
}

/// Whether process `pid` still runs: one this process may not signal runs
/// too. A zombie runs until it is reaped.
#[cfg(unix)]
fn runs(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// `result` of removing a file or folder, one already gone, as another pin
/// removed it meanwhile, counting as removed.
fn removed(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// [`pin_own_program`]'s copy of `binary`, in `dir/<id>/`, what `sweep`
/// removes of `dir` removed first.
fn pin_copy(binary: PathBuf, dir: &Path, id: u32, sweep: Sweep) -> io::Result<Pinned> {
    let name = binary.file_name().map(ToOwned::to_owned).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} names no file", binary.display()),
        )
    })?;
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)? {
        let left = entry?.path();
        let removes = match sweep.removes(&left, id) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            removes => removes?,
        };
        if !removes {
            continue;
        }
        let metadata = match fs::symlink_metadata(&left) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            metadata => metadata?,
        };
        if metadata.is_dir() {
            removed(fs::remove_dir_all(&left))?;
        } else {
            removed(fs::remove_file(&left))?;
        }
    }
    let folder = dir.join(id.to_string());
    fs::create_dir(&folder)?;
    let copy = folder.join(name);
    // Made before the copy, so a copy that fails takes its folder with it.
    let pinned = Pinned {
        program: OwnProgram {
            spawn: copy.clone(),
            path: binary,
        },
        folder: Some(folder),
    };
    fs::copy(&pinned.program.path, &copy)?;
    Ok(pinned)
}

/// Finds a program on the `PATH`, with the `PATHEXT` extensions on Windows,
/// so an npm `.cmd` shim is found too.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    which::which(name).ok()
}

/// Finds a program in the given search path, a `PATH`-style list.
pub fn find_executable_in(name: &str, search_path: impl AsRef<OsStr>) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    which::which_in(name, Some(search_path), cwd).ok()
}

/// Runs a program with no input and captures its output, giving up at the
/// deadline.
///
/// The program runs in the C locale (`LC_ALL=C`, `LANGUAGE` empty), so its
/// messages are the English ones the callers match on, such as git's "not a
/// git repository" or the harness status phrases of live check C8, whatever
/// the user's own locale.
///
/// The program runs as the root of a [`ProcessTree`]. When the deadline
/// passes, whether the program itself is still running or a process it
/// started still holds its output open, the whole tree is stopped and the
/// output readers are left behind rather than waited on, so the call never
/// outlives `timeout` by more than the time it takes to stop the tree. A run
/// that finishes in time stops nothing: what it leaves running is left alone.
pub fn run(
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Captured, RunError> {
    run_command(
        &mut probe_command(program, args, cwd),
        None,
        timeout,
        OUTPUT_CAP,
    )
}

/// Runs a command the caller prepared (program, arguments, directory,
/// environment) as [`run`] runs a probe: output captured, the whole tree
/// stopped at the deadline. `input`, when given, is written on the command's
/// standard input from a thread of its own, which is then closed; without
/// it, the command gets no input. The standard streams set on `command` are
/// replaced.
///
/// Each output stream is read to its end and its first `output_cap` bytes
/// are kept: [`OUTPUT_CAP`] for a probe, `usize::MAX` for output that must be
/// read whole, such as a large repository's `git status`.
///
/// The call never outlives `timeout` by more than the time it takes to stop
/// the tree: it blocks until the command exits or the deadline passes,
/// without polling.
pub fn run_command(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
    output_cap: usize,
) -> Result<Captured, RunError> {
    let deadline = Instant::now() + timeout;
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, tree) = ProcessTree::spawn(command).map_err(RunError::Io)?;
    let stdout = read_capped(child.stdout.take(), output_cap);
    let stderr = read_capped(child.stderr.take(), output_cap);
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let input = input.to_vec();
        thread::spawn(move || {
            // A program that exits without reading its input closes the
            // pipe; its exit status and output tell the rest.
            let _ = stdin.write_all(&input);
        });
    }

    // The root is reaped only once its tree is withdrawn, through
    // `ProcessTree::reap`, here or in `stop`: until then its pid, the tree's
    // group id on Unix, cannot be reused, so stopping the tree never signals
    // another process.
    match ExitWatch::start(&child).and_then(|watch| watch.exited_by(&child, deadline)) {
        Ok(Some(_)) => {}
        Ok(None) => {
            stop(child, tree);
            return Err(RunError::TimedOut);
        }
        Err(error) => {
            stop(child, tree);
            return Err(RunError::Io(error));
        }
    }
    let receive = |stream: Receiver<io::Result<Vec<u8>>>| {
        stream
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| RunError::TimedOut)?
            .map_err(RunError::Io)
    };
    let output = receive(stdout).and_then(|stdout| Ok((stdout, receive(stderr)?)));
    match output {
        Ok((stdout, stderr)) => {
            let status = tree.reap(&mut child).map_err(RunError::Io)?;
            Ok(Captured {
                code: status.code(),
                stdout,
                stderr,
            })
        }
        Err(error) => {
            // The program is gone, but a process it started holds the output,
            // or the output could not be read whole: never a partial result.
            stop(child, tree);
            Err(error)
        }
    }
}

/// Stops the tree, then withdraws it and reaps its root.
///
/// Best effort: the error the run reports is the timeout or failure that led
/// here. The root is also killed on its own, in case it left its process
/// group; it is waited on only if one of the two succeeded, so a root that
/// could not be stopped never blocks the call.
fn stop(mut child: Child, tree: ProcessTree) {
    let tree_stopped = tree.kill().is_ok();
    let root_stopped = child.kill().is_ok();
    if tree_stopped || root_stopped {
        let _ = tree.reap(&mut child);
    }
}

/// The command [`run`] spawns, in the C locale.
fn probe_command(program: &Path, args: &[&str], cwd: Option<&Path>) -> Command {
    let mut command = Command::new(program);
    command.args(args).env("LC_ALL", "C").env("LANGUAGE", "");
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    command
}

/// Reads a stream to its end on its own thread, keeping the first `cap`
/// bytes, and sends them once the stream closes, or sends the error that
/// stopped the reading: what was read before it is not a whole output.
pub(crate) fn read_capped(
    stream: Option<impl Read + Send + 'static>,
    cap: usize,
) -> Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut outcome = Ok(());
        if let Some(mut stream) = stream {
            let mut buffer = [0u8; 8192];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = cap - kept.len();
                        kept.extend_from_slice(&buffer[..n.min(room)]);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
        }
        // The receiver is gone when the run timed out: nothing to report.
        let _ = sender.send(outcome.map(|()| kept));
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs one of the helper tests below in a fresh copy of this test binary,
    /// as a probe.
    fn helper(name: &str, cwd: Option<&Path>, timeout: Duration) -> Result<Captured, RunError> {
        helper_capped(name, cwd, timeout, OUTPUT_CAP)
    }

    /// [`helper`], keeping `cap` bytes of each output stream.
    fn helper_capped(
        name: &str,
        cwd: Option<&Path>,
        timeout: Duration,
        cap: usize,
    ) -> Result<Captured, RunError> {
        let exe = std::env::current_exe().unwrap();
        let test = format!("process::tests::{name}");
        let args = [
            "--exact",
            &test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ];
        run_command(&mut probe_command(&exe, &args, cwd), None, timeout, cap)
    }

    /// The helpers act only when run alone by [`helper`], never in a plain
    /// `cargo test -- --ignored`.
    fn helper_requested() -> bool {
        std::env::args().any(|arg| arg == "--exact")
    }

    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_flood() {
        if helper_requested() {
            use std::io::Write;
            let chunk = vec![b'x'; 1024 * 1024];
            std::io::stdout().write_all(&chunk).unwrap();
        }
    }

    /// Starts a long-lived grandchild that inherits this process's output,
    /// and writes both pids to `pids` in the working directory.
    fn spawn_grandchild() -> Child {
        let exe = std::env::current_exe().unwrap();
        let grandchild = Command::new(exe)
            .args([
                "--exact",
                "process::tests::helper_sleep",
                "--ignored",
                "--nocapture",
            ])
            .spawn()
            .unwrap();
        let pids = format!("{} {}", std::process::id(), grandchild.id());
        std::fs::write("pids", pids).unwrap();
        grandchild
    }

    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_leave_a_pipe_holder() {
        if helper_requested() {
            // The grandchild holds the output open after this process exits.
            drop(spawn_grandchild());
        }
    }

    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_wait_on_a_grandchild() {
        if helper_requested() {
            spawn_grandchild().wait().unwrap();
        }
    }

    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_sleep() {
        if helper_requested() {
            thread::sleep(Duration::from_secs(20));
        }
    }

    /// Runs a helper that starts a long-lived grandchild, as a probe, and
    /// checks that the run stops at its deadline and that neither the helper
    /// nor its grandchild outlives it.
    fn assert_nothing_outlives_the_deadline(name: &str) {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let test = format!("process::tests::{name}");
        let args = [
            "--exact",
            &test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ];
        let timeout = Duration::from_secs(4);
        let started = Instant::now();
        let outcome = run_command(
            &mut probe_command(&exe, &args, Some(dir.path())),
            None,
            timeout,
            OUTPUT_CAP,
        );
        assert!(matches!(outcome, Err(RunError::TimedOut)), "{outcome:?}");
        assert!(started.elapsed() < timeout + Duration::from_secs(2));

        let pids = std::fs::read_to_string(dir.path().join("pids"))
            .expect("the helper started its grandchild before the deadline");
        let pids: Vec<u32> = pids.split(' ').map(|pid| pid.parse().unwrap()).collect();
        // Killed processes take a moment to be gone: an orphan is reaped by
        // the system, a Windows process ends asynchronously.
        let settled = Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|&pid| is_alive(pid)) {
            assert!(Instant::now() < settled, "still running: {pids:?}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    use crate::test_proc::{command, is_alive, state, try_state};

    /// Whether a process is still running.
    #[cfg(windows)]
    fn is_alive(pid: u32) -> bool {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        // SAFETY: no pointer argument.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if raw.is_null() {
            // The only expected failure: no process has this id any more.
            let error = io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(ERROR_INVALID_PARAMETER as i32),
                "{error}"
            );
            return false;
        }
        // SAFETY: the call succeeded, so `raw` is a new handle owned here.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: `process` is open for the duration of the call.
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => true,
            WAIT_OBJECT_0 => false,
            other => panic!("wait returned {other}: {}", io::Error::last_os_error()),
        }
    }

    /// What keeps a reaped pid from being signalled: the watch reports the
    /// root's exit and leaves it unreaped, its pid still its own.
    ///
    /// With its status (OWL-685): an exit code, or the signal that ended
    /// it, given again on every later call, the reap's own status the same.
    #[cfg(unix)]
    #[test]
    fn the_exit_watch_leaves_the_root_unreaped() {
        use std::os::unix::process::ExitStatusExt;

        for (line, code, signal) in [
            ("true", Some(0), None),
            ("exit 3", Some(3), None),
            ("kill -KILL $$", None, Some(9)),
        ] {
            let (mut child, tree) =
                ProcessTree::spawn(Command::new("sh").args(["-c", line])).unwrap();
            let watch = ExitWatch::start(&child).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = watch.exited_by(&child, deadline).unwrap().unwrap();
            assert_eq!((status.code(), status.signal()), (code, signal), "{line}");
            let pid = child.id();
            assert!(state(pid).starts_with('Z'), "{line}: {}", state(pid));
            assert_eq!(
                watch.exited_by(&child, Instant::now()).unwrap(),
                Some(status)
            );
            assert_eq!(watch.wait(&child).unwrap(), status, "{line}");
            assert_eq!(tree.reap(&mut child).unwrap(), status, "{line}");
        }
    }

    /// A root a signal stopped, as a stop of its tree freezes it before its
    /// kill, has not exited: macOS reports it to `waitid` all the same
    /// (OWL-685). Its kill is its exit.
    #[cfg(unix)]
    #[test]
    fn a_stopped_root_has_not_exited() {
        use rustix::process::{Pid, Signal, kill_process_group};
        use std::os::unix::process::ExitStatusExt;

        let (mut child, tree) = ProcessTree::spawn(Command::new("sleep").arg("30")).unwrap();
        let watch = ExitWatch::start(&child).unwrap();
        kill_process_group(Pid::from_child(&child), Signal::STOP).unwrap();
        let soon = Instant::now() + Duration::from_millis(300);
        assert_eq!(watch.exited_by(&child, soon).unwrap(), None);
        tree.kill().unwrap();
        let status = watch.wait(&child).unwrap();
        assert_eq!(status.signal(), Some(9));
        assert_eq!(tree.reap(&mut child).unwrap(), status);
    }

    /// The watch gives the root's exit code on every platform (OWL-685),
    /// and nothing while it runs.
    #[test]
    fn the_exit_watch_gives_the_exit_code() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit 3"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "read line; exit 3"]);
            command
        };
        command.stdin(Stdio::piped());
        let (mut child, tree) = ProcessTree::spawn(&mut command).unwrap();
        let watch = ExitWatch::start(&child).unwrap();
        if cfg!(unix) {
            assert_eq!(watch.exited_by(&child, Instant::now()).unwrap(), None);
        }
        drop(child.stdin.take());
        let status = watch.wait(&child).unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(tree.reap(&mut child).unwrap().code(), Some(3));
    }

    #[test]
    fn output_is_capped() {
        let captured = helper("helper_flood", None, Duration::from_secs(30)).unwrap();
        assert_eq!(captured.code, Some(0));
        assert_eq!(captured.stdout.len(), OUTPUT_CAP);
    }

    /// A stream that gives some bytes, then fails.
    struct Failing(bool);

    impl Read for Failing {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                Err(io::Error::other("broken"))
            } else {
                buffer[..4].copy_from_slice(b"part");
                Ok(4)
            }
        }
    }

    #[test]
    fn a_read_error_is_reported_not_a_partial_output() {
        let read = read_capped(Some(Failing(false)), usize::MAX);
        let outcome = read.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(outcome.unwrap_err().to_string(), "broken");
    }

    #[test]
    fn output_is_read_whole_without_a_cap() {
        let timeout = Duration::from_secs(30);
        let captured = helper_capped("helper_flood", None, timeout, usize::MAX).unwrap();
        assert!(captured.success());
        // The whole flood, among the test harness's own lines.
        let flood = captured.stdout.iter().filter(|&&byte| byte == b'x').count();
        assert_eq!(flood, 1024 * 1024);
    }

    #[test]
    fn a_timed_out_probe_is_stopped_with_the_processes_it_started() {
        assert_nothing_outlives_the_deadline("helper_wait_on_a_grandchild");
    }

    /// Starts `/bin/sh` in a session and a process group of its own, as
    /// Claude Code runs each Bash call (OWL-451), with `sleep 30` as its job
    /// and another left orphaned in its group by a subshell; writes the pids
    /// of this process, the shell and both sleeps to `pids`, then sleeps
    /// until it is killed.
    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_escape_the_group() {
        if helper_requested() {
            escape_the_group(false);
        }
    }

    /// [`helper_escape_the_group`], which also leaves `sleep 30` as a Bash
    /// call that returned leaves a background job (OWL-452): started by a
    /// shell in a session of its own, which ended, so that neither its parent
    /// nor its group's leader is left; its pid follows the others in `pids`.
    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_escape_the_group_and_leave_a_job() {
        if helper_requested() {
            escape_the_group(true);
        }
    }

    #[cfg(unix)]
    fn escape_the_group(leave_a_job: bool) {
        use std::os::unix::process::CommandExt;

        /// `/bin/sh -c script` in a session and a process group of its own.
        fn shell_in_a_session(script: &str) -> Command {
            let mut shell = Command::new("/bin/sh");
            shell
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // SAFETY: `setsid` is async-signal-safe, and the closure calls
            // nothing else between the fork and the exec.
            unsafe {
                shell.pre_exec(|| rustix::process::setsid().map(drop).map_err(io::Error::from));
            }
            shell
        }
        let mut shell = shell_in_a_session(
            "sleep 30 & echo $! > job.tmp && mv job.tmp job; \
             (sleep 30 & echo $! > orphan.tmp && mv orphan.tmp orphan); wait",
        )
        .spawn()
        .unwrap();
        wait_until("the shell's sleeps", || {
            Path::new("job").exists() && Path::new("orphan").exists()
        });
        let read = |name: &str| -> u32 {
            std::fs::read_to_string(name)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };
        let mut pids = vec![std::process::id(), shell.id(), read("job"), read("orphan")];
        if leave_a_job {
            let call = shell_in_a_session(
                "sleep 30 >/dev/null 2>&1 & echo $! > left.tmp && mv left.tmp left",
            )
            .status()
            .unwrap();
            assert!(call.success(), "{call}");
            pids.push(read("left"));
        }
        write_pids(&pids);
        thread::sleep(Duration::from_secs(20));
        // Not reached when the test stops this helper, as it does.
        let _ = shell.kill();
        let _ = shell.wait();
    }

    /// OWL-451: a probe stopped at its deadline takes with it what left its
    /// group, a shell in a session of its own, its job and a job orphaned in
    /// its group, while a process outside the tree runs on.
    #[cfg(unix)]
    #[test]
    fn what_left_the_group_does_not_outlive_the_deadline() {
        use std::os::unix::process::CommandExt;

        /// Killed on the way out, the test passed or not.
        struct Outside(Child);
        impl Drop for Outside {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let outside = Outside(
            Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        assert_nothing_outlives_the_deadline("helper_escape_the_group");
        assert!(
            is_alive(outside.0.id()),
            "a process outside the tree was stopped"
        );
    }

    #[test]
    fn a_process_holding_the_output_open_is_stopped_at_the_deadline() {
        assert_nothing_outlives_the_deadline("helper_leave_a_pipe_holder");
    }

    /// Spawns `sleep 30` as the root of a tree.
    #[cfg(unix)]
    fn sleeper() -> (Child, ProcessTree) {
        ProcessTree::spawn(Command::new("sleep").arg("30")).unwrap()
    }

    /// Waits until `done` holds, 5 s at most.
    #[cfg(unix)]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "still waiting for {what} after 5 s"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Writes `pids`, space-separated, to `pids` in the working directory,
    /// whole or not at all.
    #[cfg(unix)]
    fn write_pids(pids: &[u32]) {
        let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
        std::fs::write("pids.tmp", pids.join(" ")).unwrap();
        std::fs::rename("pids.tmp", "pids").unwrap();
    }

    /// What a helper that owns trees does with its sentinel before it is
    /// killed.
    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Scenario {
        /// Leaves it running.
        Running,
        /// Stops it (OWL-93).
        Stopped,
        /// Stops it, then sends it more lines than its pipe holds, and only
        /// then drops the tree to spare, so that the line telling so is
        /// lost (OWL-93).
        Filled,
    }

    /// Owns a live tree, spawned before the sentinel starts, which learns of
    /// it then, and a tree whose handle it drops; writes the pids of both
    /// roots and of the sentinel, then sleeps until it is killed.
    #[cfg(unix)]
    fn own_trees_then_sleep(scenario: Scenario) {
        use rustix::process::{Pid, Signal, kill_process};

        let (live, _live) = sleeper();
        stop_trees_when_killed().unwrap();
        signals::with_sentinel(|sentinel| sentinel.wait_until_it_ignores_hangups()).unwrap();
        let (dropped, tree) = sleeper();
        let mut tree = Some(tree);
        if scenario != Scenario::Filled {
            drop(tree.take());
        }
        let status = sentinel_status();
        let SentinelStatus::Running { pid: sentinel } = status else {
            panic!("the sentinel does not run: {status:?}");
        };
        if scenario != Scenario::Running {
            let pid = Pid::from_raw(i32::try_from(sentinel).unwrap()).unwrap();
            kill_process(pid, Signal::STOP).unwrap();
            wait_until("the sentinel to stop", || {
                matches!(sentinel_status(), SentinelStatus::Stopped { .. })
            });
        }
        if scenario == Scenario::Filled {
            // Pid 1 leads no tree, so each line changes nothing; 256 KiB of
            // them, more than a pipe holds.
            let none = Pid::from_raw(1).unwrap();
            signals::with_sentinel(|sentinel| {
                for _ in 0..64 * 1024 {
                    sentinel.withdraw(none);
                }
            });
            drop(tree.take());
        }
        write_pids(&[live.id(), dropped.id(), sentinel]);
        thread::sleep(Duration::from_secs(20));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_own_trees_then_sleep() {
        if helper_requested() {
            own_trees_then_sleep(Scenario::Running);
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_own_trees_with_the_sentinel_stopped_then_sleep() {
        if helper_requested() {
            own_trees_then_sleep(Scenario::Stopped);
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_own_trees_with_the_sentinel_input_filled_then_sleep() {
        if helper_requested() {
            own_trees_then_sleep(Scenario::Filled);
        }
    }

    /// The name of the shell `helper_own_a_stopped_shell_then_sleep` starts.
    #[cfg(unix)]
    const ORPHAN: &str = "owlshift-test-orphan";

    /// Starts a shell in a process group of its own that writes `hup` to a
    /// file when it gets SIGHUP, and reads its input, a pipe this helper
    /// holds; stops it once it traps SIGHUP, writes its pid, then sleeps
    /// until it is killed.
    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_own_a_stopped_shell_then_sleep() {
        if helper_requested() {
            use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
            use std::os::unix::process::CommandExt;

            let mut shell = Command::new("/bin/sh")
                .args([
                    "-c",
                    "trap 'echo hup > hup' HUP; echo > ready; read -r line; :",
                    ORPHAN,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            wait_until("the shell to trap SIGHUP", || Path::new("ready").exists());
            let pid = Pid::from_child(&shell);
            kill_process(pid, Signal::STOP).unwrap();
            let stopped = WaitIdOptions::STOPPED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            wait_until(
                "the shell to stop",
                || matches!(waitid(WaitId::Pid(pid), stopped), Ok(Some(status)) if status.stopped()),
            );
            write_pids(&[shell.id()]);
            thread::sleep(Duration::from_secs(20));
            // Not reached when the test kills this helper, as it does.
            let _ = shell.kill();
            let _ = shell.wait();
        }
    }

    /// A helper of this test binary, run in a process of its own and in a
    /// directory of its own, where it writes the pids of what it owns.
    #[cfg(unix)]
    struct Owner {
        process: Child,
        dir: tempfile::TempDir,
        pids: Vec<u32>,
    }

    #[cfg(unix)]
    impl Owner {
        /// Starts the helper `name` and waits for its pids.
        fn start(name: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let exe = std::env::current_exe().unwrap();
            let test = format!("process::tests::{name}");
            let process = Command::new(exe)
                .args([
                    "--exact",
                    &test,
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .current_dir(dir.path())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let mut owner = Self {
                process,
                dir,
                pids: Vec::new(),
            };
            let pids = owner.dir.path().join("pids");
            let started = Instant::now() + Duration::from_secs(10);
            while !pids.exists() {
                if let Some(status) = owner.process.try_wait().unwrap() {
                    panic!("{name} ended before it wrote its pids: {status}");
                }
                assert!(Instant::now() < started, "{name} never wrote its pids");
                thread::sleep(Duration::from_millis(20));
            }
            owner.pids = std::fs::read_to_string(pids)
                .unwrap()
                .split(' ')
                .map(|pid| pid.parse().unwrap())
                .collect();
            owner
        }

        /// Kills it outright, with SIGKILL: no handler runs.
        fn kill(&mut self) {
            self.process.kill().unwrap();
            self.process.wait().unwrap();
        }
    }

    #[cfg(unix)]
    impl Drop for Owner {
        fn drop(&mut self) {
            // Once reaped, both do nothing.
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    /// Kills, on the way out, what a test leaves behind: the trees, `sleep`
    /// processes, and a process left stopped when its parent was killed, each
    /// only while the system still shows it as such, so that its pid is still its
    /// own. `KillIfStopped` in the CLI's tests does as much for `owlshift`'s
    /// sentinel, in a crate of its own.
    #[cfg(unix)]
    struct Left {
        trees: Vec<u32>,
        /// The pid and the name of the process that may be left stopped.
        stopped: (u32, &'static str),
    }

    #[cfg(unix)]
    impl Drop for Left {
        fn drop(&mut self) {
            // Nothing here may panic: it also runs while a failed test
            // unwinds.
            let shown = |pid: u32| {
                let state = try_state(pid);
                if state.is_empty() {
                    return String::new();
                }
                format!("{state} {}", command(pid))
            };
            let kill = |pid: u32| {
                let _ = Command::new("kill")
                    .args(["-s", "KILL", &pid.to_string()])
                    .status();
            };
            for &tree in &self.trees {
                let shown = shown(tree);
                if !shown.starts_with('Z') && shown.ends_with("sleep 30") {
                    kill(tree);
                }
            }
            let (pid, name) = self.stopped;
            let shown = shown(pid);
            if shown.starts_with('T') && shown.contains(name) {
                kill(pid);
            }
        }
    }

    /// Kills the owner of the trees outright, then checks that its live tree
    /// is gone within 5 s and that the tree whose handle it dropped still
    /// runs.
    #[cfg(unix)]
    fn assert_a_hard_kill_stops_only_the_live_tree(helper: &str) {
        let mut owner = Owner::start(helper);
        let &[live, dropped, sentinel] = owner.pids.as_slice() else {
            panic!("pids: {:?}", owner.pids);
        };
        let _left = Left {
            trees: vec![live, dropped],
            stopped: (sentinel, "owlshift-sentinel"),
        };
        owner.kill();
        wait_until("the live tree to be stopped", || !is_alive(live));
        // The sentinel stops every tree it knows of at once: give a wrong
        // stop time to land before checking it did not happen.
        thread::sleep(Duration::from_millis(300));
        assert!(is_alive(dropped), "the dropped tree was stopped");
    }

    /// OWL-86: once the sentinel runs, killing the process that owns the
    /// trees outright stops every live tree, one spawned before the sentinel
    /// started included, and leaves a tree whose handle was dropped running.
    #[cfg(unix)]
    #[test]
    fn a_hard_kill_stops_the_live_trees_and_leaves_a_dropped_one() {
        assert_a_hard_kill_stops_only_the_live_tree("helper_own_trees_then_sleep");
    }

    /// OWL-93: a sentinel stopped when the process owning the trees is killed
    /// outright still stops the live trees, and only them: that process's end
    /// orphans the sentinel's group, so the system sends it SIGHUP, which it
    /// ignores, then SIGCONT.
    #[cfg(unix)]
    #[test]
    fn a_hard_kill_with_the_sentinel_stopped_still_stops_the_live_trees() {
        assert_a_hard_kill_stops_only_the_live_tree(
            "helper_own_trees_with_the_sentinel_stopped_then_sleep",
        );
    }

    /// OWL-93: a stopped sentinel that lost a line, the one that spares a
    /// tree whose handle was dropped, never stops that tree, even once a hard
    /// kill of the process owning the trees has the system continue it.
    #[cfg(unix)]
    #[test]
    fn a_sentinel_that_lost_a_line_never_stops_a_dropped_tree() {
        let mut owner = Owner::start("helper_own_trees_with_the_sentinel_input_filled_then_sleep");
        let &[live, dropped, sentinel] = owner.pids.as_slice() else {
            panic!("pids: {:?}", owner.pids);
        };
        let _left = Left {
            trees: vec![live, dropped],
            stopped: (sentinel, "owlshift-sentinel"),
        };
        owner.kill();
        // Whatever the sentinel does, it has done once it is gone.
        wait_until("the sentinel to be gone", || !is_alive(sentinel));
        thread::sleep(Duration::from_millis(300));
        assert!(is_alive(dropped), "the dropped tree was stopped");
    }

    /// OWL-93, what the sentinel relies on: a stopped process whose group the
    /// end of its parent orphans gets SIGHUP, then SIGCONT, as POSIX requires
    /// of such an exit. Run on Linux and macOS; where a subreaper of the same
    /// session adopts the process, its group is not orphaned and this fails.
    #[cfg(unix)]
    #[test]
    fn a_stopped_group_is_hung_up_then_continued_when_its_parent_ends() {
        let mut owner = Owner::start("helper_own_a_stopped_shell_then_sleep");
        let shell = owner.pids[0];
        let _left = Left {
            trees: Vec::new(),
            stopped: (shell, ORPHAN),
        };
        let hup = owner.dir.path().join("hup");
        // While its parent lives, its group is not orphaned: nothing
        // continues it, nothing hangs it up.
        assert!(state(shell).starts_with('T'), "{}", state(shell));
        assert!(!hup.exists());
        owner.kill();
        // Continued, it runs its trap, then reads the end of its input.
        wait_until("the shell to be hung up and gone", || {
            hup.exists() && !is_alive(shell)
        });
        assert_eq!(std::fs::read_to_string(&hup).unwrap(), "hup\n");
    }

    /// The name of the shell [`window_root`] starts.
    #[cfg(unix)]
    const WINDOW: &str = "owlshift-test-window";

    /// A shell that waits on its input, which it inherits, and ends at its
    /// end: it lives on until the test closes that input, unless something
    /// stops it.
    #[cfg(unix)]
    fn window_root() -> Command {
        let mut root = Command::new("/bin/sh");
        root.args(["-c", "read -r line", WINDOW])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        root
    }

    /// Starts the sentinel, then a tree whose root, between fork and exec,
    /// writes its pid to `root` and kills this process outright, before
    /// `ProcessTree::spawn` returns. The root inherits this process's input.
    ///
    /// The kill does not always land at once: on a loaded machine the
    /// thread that takes it may not be the one in the spawn, which may then
    /// return and confirm the start before the process ends (OWL-673). The
    /// tree's handle is kept meanwhile: dropped, it would withdraw the tree,
    /// which the sentinel then rightly spares.
    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_start_a_tree_that_kills_this_process() {
        if helper_requested() {
            use rustix::process::{Signal, getpid, getppid, kill_process};
            use std::os::unix::process::CommandExt;

            stop_trees_when_killed().unwrap();
            let record = std::fs::File::create("root").unwrap();
            let mut root = window_root();
            // SAFETY: the closure runs in the root between fork and exec,
            // before the one that announces it to the sentinel, which
            // `ProcessTree::spawn` adds last. Async-signal-safe calls only,
            // on a line built on the stack: getpid, write, getppid, kill.
            unsafe {
                root.pre_exec(move || {
                    let line = sentinel::Line::new(b'?', Some(getpid()));
                    let _ = rustix::io::write(&record, line.as_bytes());
                    if let Some(owner) = getppid() {
                        let _ = kill_process(owner, Signal::KILL);
                    }
                    Ok(())
                });
            }
            let _started = ProcessTree::spawn(&mut root);
            // Ended by the kill meanwhile; the test fails should it not land.
            thread::sleep(crate::wait::OUTLASTS);
        }
    }

    /// A helper of this test binary whose input the test holds; on the way
    /// out its input is closed, which ends a tree that waits on it, and it
    /// is killed and reaped.
    #[cfg(unix)]
    struct Holding(Child);

    #[cfg(unix)]
    impl Drop for Holding {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// OWL-673: a hard kill of the process that owns the trees while it
    /// starts one, before it could tell its sentinel, still has the
    /// sentinel stop that tree: the root announced itself before its
    /// program ran, and held the sentinel's input open until then. The kill
    /// is sent from the root's side, before the root announces itself, so it
    /// lands during the start whatever the load, and most often before the
    /// owner confirmed it. Before OWL-673 the tree outlived its owner.
    #[cfg(unix)]
    #[test]
    fn a_hard_kill_during_a_start_leaves_no_tree() {
        use std::os::unix::process::ExitStatusExt;

        // The root's command runs here: a tree found gone below is not one
        // that never started.
        let mut control = window_root().stdin(Stdio::piped()).spawn().unwrap();
        crate::wait::until("the control root to run", || {
            command(control.id()).contains(WINDOW)
        });
        drop(control.stdin.take());
        control.wait().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mut owner = Holding(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::helper_start_a_tree_that_kills_this_process",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .current_dir(dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut status = None;
        crate::wait::until("the owner of the tree to end", || {
            status = owner.0.try_wait().unwrap();
            status.is_some()
        });
        let status = status.unwrap();
        assert_eq!(status.signal(), Some(9), "{status}: the start did not kill");
        let written = std::fs::read_to_string(dir.path().join("root")).unwrap();
        let root: u32 = written
            .strip_prefix("? ")
            .and_then(|pid| pid.trim_end().parse().ok())
            .unwrap_or_else(|| panic!("root: {written:?}"));
        crate::wait::until(
            "the tree started during its owner's kill to be stopped",
            || !(is_alive(root) && command(root).contains(WINDOW)),
        );
    }

    /// Writes `text` to `name` in the working directory, whole or not at all.
    #[cfg(unix)]
    fn write_whole(name: &str, text: &str) {
        let partial = format!("{name}.tmp");
        std::fs::write(&partial, text).unwrap();
        std::fs::rename(&partial, name).unwrap();
    }

    /// OWL-161: stops by degrees, with `bound`, owning three trees, one of
    /// each kind: `sleep 30` left, `helper_escape_the_group_and_leave_a_job`
    /// stopped, run in `escape`, where it writes its pids, so that what left
    /// the run's group is stopped too (OWL-451), and, its tree tied to
    /// `escape`, the job it left there (OWL-452), and a shell told, which
    /// writes `told` when it gets SIGTERM and ends. Writes their pids,
    /// then each degree asked to `asked`; once a checked stop is asked, the
    /// pid of a stopped tree it spawns then to `late`, and to `refused`
    /// whether a told tree was refused. Core dumps off, for SIGQUIT.
    #[cfg(unix)]
    fn stop_by_degrees_owning_trees(bound: Option<Duration>) {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

        let core = getrlimit(Resource::Core);
        setrlimit(
            Resource::Core,
            Rlimit {
                current: Some(0),
                ..core
            },
        )
        .unwrap();
        stop_by_degrees(bound).unwrap();
        let sleep = || {
            let mut command = Command::new("sleep");
            command.arg("30");
            command
        };
        let told = || {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                "trap 'echo told > told; exit 0' TERM; i=0; \
                 while [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done",
            ]);
            command
        };
        let escape = || {
            std::fs::create_dir_all("escape").unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "process::tests::helper_escape_the_group_and_leave_a_job",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .current_dir("escape")
                .stdout(Stdio::null());
            command
        };
        let (left, _left) = ProcessTree::spawn_for(&mut sleep(), AtCheckedStop::Left).unwrap();
        let (stopped, _stopped) =
            ProcessTree::spawn_in(&mut escape(), AtCheckedStop::Stopped, Path::new("escape"))
                .unwrap();
        let (shell, _shell) = ProcessTree::spawn_for(&mut told(), AtCheckedStop::Told).unwrap();
        write_pids(&[left.id(), stopped.id(), shell.id()]);
        let mut last = wait_asked(Duration::from_secs(20));
        let mut written = None;
        let mut late = Vec::new();
        let ends = Instant::now() + Duration::from_secs(20);
        while Instant::now() < ends {
            if last != written {
                let name = match last {
                    Some(Degree::Drain) => "drain",
                    Some(Degree::Checked) => "checked",
                    None => "",
                };
                write_whole("asked", name);
                written = last;
                if last == Some(Degree::Checked) {
                    let (child, tree) =
                        ProcessTree::spawn_for(&mut sleep(), AtCheckedStop::Stopped).unwrap();
                    write_whole("late", &child.id().to_string());
                    late.push((child, tree));
                    let refused = ProcessTree::spawn_for(&mut told(), AtCheckedStop::Told).is_err();
                    write_whole("refused", &refused.to_string());
                }
            }
            thread::sleep(Duration::from_millis(20));
            last = asked();
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_stop_by_degrees() {
        if helper_requested() {
            stop_by_degrees_owning_trees(None);
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_stop_by_degrees_within_a_second() {
        if helper_requested() {
            stop_by_degrees_owning_trees(Some(Duration::from_secs(1)));
        }
    }

    #[cfg(unix)]
    impl Owner {
        /// Sends it `signal`.
        fn signal(&self, signal: rustix::process::Signal) {
            let pid = rustix::process::Pid::from_child(&self.process);
            rustix::process::kill_process(pid, signal).unwrap();
        }

        /// The degree its helper last wrote it was asked, if any.
        fn asked(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("asked")).unwrap_or_default()
        }

        /// What left the group of its helper's stopped tree, once there
        /// (OWL-451): the shell and its two sleeps, then the job it left as a
        /// returned Bash call does (OWL-452), waited for 5 s at most.
        fn escaped(&self) -> Vec<u32> {
            let pids = self.dir.path().join("escape").join("pids");
            wait_until("the stopped tree's shell", || pids.exists());
            let pids = std::fs::read_to_string(pids).unwrap();
            pids.split(' ')
                .skip(1)
                .map(|pid| pid.parse().unwrap())
                .collect()
        }

        /// Waits for its end, 5 s at most: the signal that ended it.
        fn ended_by(&mut self) -> Option<i32> {
            use std::os::unix::process::ExitStatusExt;

            wait_until("the helper to end", || {
                self.process.try_wait().unwrap().is_some()
            });
            self.process.wait().unwrap().signal()
        }
    }

    /// OWL-161: each Ctrl-C asks one degree more. The first a drain, which
    /// stops nothing; the second a checked stop, which stops the tree of a
    /// run at once, what left its group included (OWL-451) and the job it
    /// left in its worktree (OWL-452), tells the step's
    /// child, leaves the process's own command, stops a run started after it
    /// as it starts and starts no step's child; the third stops every tree
    /// now, as the signal ends the process.
    #[cfg(unix)]
    #[test]
    fn each_ctrl_c_asks_one_degree_more() {
        use rustix::process::Signal;

        let mut owner = Owner::start("helper_stop_by_degrees");
        let &[left, stopped, told] = owner.pids.as_slice() else {
            panic!("pids: {:?}", owner.pids);
        };
        let escaped = owner.escaped();
        let _left = Left {
            trees: [left].into_iter().chain(escaped.iter().copied()).collect(),
            stopped: (told, "owlshift-never-stopped"),
        };
        owner.signal(Signal::INT);
        wait_until("a drain asked", || owner.asked() == "drain");
        for &pid in [left, stopped, told].iter().chain(&escaped) {
            assert!(is_alive(pid), "{pid} stopped by a drain");
        }

        owner.signal(Signal::INT);
        wait_until("a checked stop asked", || owner.asked() == "checked");
        wait_until("the run's tree stopped", || !is_alive(stopped));
        for &pid in &escaped {
            wait_until("what left the run's group stopped", || !is_alive(pid));
        }
        wait_until("the step's child told", || {
            owner.dir.path().join("told").exists() && !is_alive(told)
        });
        let late = owner.dir.path().join("late");
        wait_until("a late run spawned", || late.exists());
        let late: u32 = std::fs::read_to_string(late).unwrap().parse().unwrap();
        wait_until("the late run stopped", || !is_alive(late));
        let refused = owner.dir.path().join("refused");
        wait_until("a step's child tried", || refused.exists());
        assert_eq!(std::fs::read_to_string(refused).unwrap(), "true");
        assert!(is_alive(left), "the process's own command was stopped");
        assert!(owner.process.try_wait().unwrap().is_none(), "it ended");

        owner.signal(Signal::INT);
        assert_eq!(owner.ended_by(), Some(Signal::INT.as_raw()));
        wait_until("its own command stopped", || !is_alive(left));
    }

    /// OWL-161: SIGTERM asks a checked stop, and a second asks nothing more;
    /// past its bound the process stops every tree now, ended by SIGTERM.
    /// SIGQUIT stops every tree now, whatever was asked, what left a tree's
    /// group included (OWL-451), and the job a run's tree left in its
    /// worktree (OWL-452).
    #[cfg(unix)]
    #[test]
    fn sigterm_checks_until_its_bound_and_sigquit_stops_now() {
        use rustix::process::Signal;

        let mut owner = Owner::start("helper_stop_by_degrees_within_a_second");
        let &[left, stopped, told] = owner.pids.as_slice() else {
            panic!("pids: {:?}", owner.pids);
        };
        let _left = Left {
            trees: vec![left, stopped],
            stopped: (told, "owlshift-never-stopped"),
        };
        let asked = Instant::now();
        owner.signal(Signal::TERM);
        wait_until("a checked stop asked", || owner.asked() == "checked");
        owner.signal(Signal::TERM);
        assert!(is_alive(left), "the process's own command was stopped");
        assert_eq!(owner.ended_by(), Some(Signal::TERM.as_raw()));
        assert!(
            asked.elapsed() >= Duration::from_secs(1),
            "ended before its bound"
        );
        wait_until("its own command stopped", || !is_alive(left));

        let mut owner = Owner::start("helper_stop_by_degrees");
        let &[left, stopped, told] = owner.pids.as_slice() else {
            panic!("pids: {:?}", owner.pids);
        };
        let escaped = owner.escaped();
        let _left = Left {
            trees: [left].into_iter().chain(escaped.iter().copied()).collect(),
            stopped: (told, "owlshift-never-stopped"),
        };
        owner.signal(Signal::QUIT);
        assert_eq!(owner.ended_by(), Some(Signal::QUIT.as_raw()));
        assert_eq!(owner.asked(), "", "a degree was asked");
        for &pid in [left, stopped, told].iter().chain(&escaped) {
            wait_until("every tree stopped", || !is_alive(pid));
        }
    }

    /// OWL-474: a step stop stops a run's tree at once, and one spawned
    /// while it stands as it starts, leaves the process's own command and a
    /// step's child untold, asks no degree, and ends with `end_step_stop`,
    /// after which a run's tree runs. In the test's own process, the stop
    /// being the process's: nextest runs each test in a process of its own.
    #[cfg(unix)]
    #[test]
    fn a_step_stop_stops_the_runs_alone_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("told");
        let sleep = || {
            let mut command = Command::new("sleep");
            command.arg("30");
            command
        };
        let mut shell = Command::new("/bin/sh");
        shell.args([
            "-c",
            &format!(
                "trap 'echo told > \"{}\"; exit 0' TERM; i=0; \
                 while [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done",
                told.display()
            ),
        ]);
        let (mut left, left_tree) =
            ProcessTree::spawn_for(&mut sleep(), AtCheckedStop::Left).unwrap();
        let (mut run, _run) = ProcessTree::spawn_for(&mut sleep(), AtCheckedStop::Stopped).unwrap();
        let (mut child, child_tree) =
            ProcessTree::spawn_for(&mut shell, AtCheckedStop::Told).unwrap();
        let ended = |process: &mut Child| process.try_wait().unwrap().is_some();

        stop_step();
        assert!(step_stop_asked());
        assert_eq!(asked(), None, "a degree was asked");
        wait_until("the run's tree stopped", || ended(&mut run));
        let (mut late, _late) =
            ProcessTree::spawn_for(&mut sleep(), AtCheckedStop::Stopped).unwrap();
        wait_until("the late run's tree stopped", || ended(&mut late));

        end_step_stop();
        assert!(!step_stop_asked());
        let (mut after, after_tree) =
            ProcessTree::spawn_for(&mut sleep(), AtCheckedStop::Stopped).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(
            !ended(&mut after),
            "a run's tree was stopped after the stop ended"
        );
        assert!(!ended(&mut left), "the process's own command was stopped");
        assert!(!ended(&mut child), "the step's child ended");
        assert!(!told.exists(), "the step's child was told");
        for tree in [left_tree, child_tree, after_tree] {
            tree.kill().unwrap();
        }
        for mut process in [left, child, after] {
            let _ = process.wait();
        }
    }

    #[test]
    fn probes_run_in_the_c_locale() {
        let command = probe_command(Path::new("git"), &["--version"], None);
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("LC_ALL"), Some(OsStr::new("C")))));
        assert!(envs.contains(&(OsStr::new("LANGUAGE"), Some(OsStr::new("")))));
    }

    #[test]
    fn a_missing_program_is_an_io_error() {
        let missing = Path::new("owlshift-no-such-program-4f1c");
        let outcome = run(missing, &[], None, Duration::from_secs(5));
        assert!(matches!(outcome, Err(RunError::Io(_))), "{outcome:?}");
        assert_eq!(find_executable("owlshift-no-such-program-4f1c"), None);
    }

    /// An npm-installed CLI on Windows is a `.cmd` shim; it must be found and
    /// run with its arguments.
    #[cfg(windows)]
    #[test]
    fn a_cmd_shim_is_found_and_run() {
        let dir = tempfile::Builder::new()
            .prefix("owlshift shim ")
            .tempdir()
            .unwrap();
        std::fs::write(
            dir.path().join("fakecli.cmd"),
            "@echo off\r\necho args: %1 %2\r\necho oops 1>&2\r\nexit /b 3\r\n",
        )
        .unwrap();
        let program = find_executable_in("fakecli", dir.path()).expect("shim found");
        let captured = run(&program, &["auth", "status"], None, Duration::from_secs(20)).unwrap();
        assert_eq!(captured.code, Some(3));
        assert_eq!(
            String::from_utf8_lossy(&captured.stdout).trim(),
            "args: auth status"
        );
        assert_eq!(String::from_utf8_lossy(&captured.stderr).trim(), "oops");
    }

    /// OWL-435: on Linux a process spawns `/proc/self/exe`, which runs the
    /// file it started from even once that file was removed and another put
    /// in its place, as a package manager's upgrade does.
    #[cfg(target_os = "linux")]
    #[test]
    fn own_program_spawns_the_binary_this_process_started_from() {
        let own = own_program().unwrap();
        assert_eq!(own.spawn, PathBuf::from("/proc/self/exe"));
        assert_eq!(own.path, std::env::current_exe().unwrap());

        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("sh");
        crate::stand_in::copy_executable(Path::new("/bin/sh"), &shell);
        let output = Command::new(&shell)
            .arg("-c")
            .arg(r#"rm -- "$0" && cp /bin/true "$0" && exec /proc/self/exe -c 'echo pinned'"#)
            .arg(&shell)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "pinned\n",
            "{output:?}"
        );

        // OWL-553: so the daemon pins it with no copy.
        let pinned_dir = dir.path().join("pinned");
        let pinned = pin_own_program(&pinned_dir).unwrap();
        assert_eq!(pinned.program, own);
        assert!(!pinned_dir.exists(), "no copy on Linux");
    }

    /// OWL-553: the copy a daemon's children run where the system cannot pin
    /// its binary keeps the build it was made from, whether the binary is
    /// replaced by a rename (`self-update`) or its folder removed (a package
    /// manager's upgrade, then its cleanup). A pin removes what an earlier
    /// one left, and its end removes its copy.
    #[cfg(unix)]
    #[test]
    fn a_pinned_copy_keeps_the_build_it_was_made_from() {
        let root = tempfile::tempdir().unwrap();
        let script = |path: &Path, says: &str| {
            crate::stand_in::write_executable(path, format!("#!/bin/sh\necho {says}\n"));
        };
        let said = |program: &Path| {
            let output = Command::new(program).output().unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let installed = root.path().join("cellar/1.0");
        fs::create_dir_all(&installed).unwrap();
        let binary = installed.join("prog");
        script(&binary, "old");
        let dir = root.path().join("pinned");
        fs::create_dir_all(dir.join("41")).unwrap();
        fs::write(dir.join("41/prog"), "an earlier pin's copy").unwrap();

        let pinned = pin_copy(binary.clone(), &dir, 42, Sweep::All).unwrap();
        assert_eq!(pinned.program.path, binary);
        assert_eq!(pinned.program.spawn, dir.join("42/prog"));
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(left, [dir.join("42")]);
        // The pin's copy, written in this process: its first start may be
        // refused a moment (OWL-646, `stand_in::start_once`).
        crate::stand_in::start_once(&mut Command::new(&pinned.program.spawn));
        assert_eq!(said(&pinned.program.spawn), "old\n");

        let staged = installed.join(".prog.new");
        script(&staged, "new");
        fs::rename(&staged, &binary).unwrap();
        assert_eq!(said(&binary), "new\n");
        assert_eq!(said(&pinned.program.spawn), "old\n", "after a rename");

        fs::remove_dir_all(&installed).unwrap();
        assert_eq!(said(&pinned.program.spawn), "old\n", "after a cleanup");

        drop(pinned);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// OWL-560: a watch typed in a terminal pins its binary among the copies
    /// of other watches running at the same time. Its pin keeps theirs,
    /// removes the folders of processes that ended and its own pid's, leaves
    /// alone whatever else the folder holds, and its copy keeps its build.
    #[cfg(unix)]
    #[test]
    fn a_pin_among_others_keeps_the_copies_of_running_processes() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("prog");
        crate::stand_in::write_executable(&binary, "#!/bin/sh\necho old\n");
        let mut ended = Command::new("true").spawn().unwrap();
        let ended_pid = ended.id();
        ended.wait().unwrap();
        let running = std::os::unix::process::parent_id();
        let own = std::process::id();
        let dir = root.path().join("pinned");
        for left in [running, ended_pid, own] {
            fs::create_dir_all(dir.join(left.to_string())).unwrap();
            fs::write(dir.join(format!("{left}/prog")), "a copy").unwrap();
        }
        fs::create_dir_all(dir.join("notes")).unwrap();
        fs::write(dir.join("README"), "kept").unwrap();

        let pinned = pin_copy(binary.clone(), &dir, own, Sweep::Ended).unwrap();
        let mut left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = vec![
            running.to_string(),
            own.to_string(),
            "README".to_owned(),
            "notes".to_owned(),
        ];
        expected.sort();
        assert_eq!(left, expected);
        assert_eq!(
            fs::read_to_string(dir.join(format!("{running}/prog"))).unwrap(),
            "a copy"
        );

        let staged = root.path().join(".prog.new");
        crate::stand_in::write_executable(&staged, "#!/bin/sh\necho new\n");
        fs::rename(&staged, &binary).unwrap();
        // The pin's copy, written in this process (OWL-646).
        crate::stand_in::start_once(&mut Command::new(&pinned.program.spawn));
        let output = Command::new(&pinned.program.spawn).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "old\n");

        drop(pinned);
        assert!(!dir.join(own.to_string()).exists());
        assert!(dir.join(running.to_string()).exists());
    }

    /// OWL-553: on macOS the daemon's children run a copy of its binary,
    /// which runs: its signature holds once copied.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_daemons_children_run_a_copy_of_its_binary_on_macos() {
        let dir = tempfile::tempdir().unwrap();
        let pinned = pin_own_program(dir.path()).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(pinned.program.path, exe);
        assert_eq!(
            pinned.program.spawn,
            dir.path()
                .join(std::process::id().to_string())
                .join(exe.file_name().unwrap())
        );
        let listed = Command::new(&pinned.program.spawn)
            .args(["--list", "the_daemons_children_run"])
            .output()
            .unwrap();
        assert!(listed.status.success(), "{listed:?}");
    }
}
