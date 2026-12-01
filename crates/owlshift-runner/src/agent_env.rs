//! Spawning agents with the environment of [`owlshift_core::agent_env`],
//! inside the operating system's sandbox (OWL-41), and checking that no
//! credential is left within their reach (OWL-22).
//!
//! For the executor (OWL-15): before a run, [`AgentEnv::from_runner`] builds
//! the environment, [`AgentEnv::sandbox_ready`] refuses a machine where
//! agents cannot be confined, and [`AgentEnv::check`] probes, from inside the
//! sandbox, what the agent could still reach in the worktree; a finding stops
//! the run before it starts. The harness command, and each gate command, is
//! spawned as [`AgentEnv::confine`] (or, for a shell line,
//! [`AgentEnv::confine_shell`]) returns it: wrapped in the sandbox, with
//! exactly the agent's variables. After the run, [`mcp_findings`] reads the
//! MCP servers the harness reported loading, and [`billing_finding`] an API
//! key it reported using.
//!
//! The sandbox leaves the home unreadable but for the folders a run needs
//! ([`AgentEnv::policy`]), writes nowhere but the worktree, the repository's
//! git folder (not its hooks, configuration or the other worktrees' entries,
//! its own entry being written) and the run's own temporary
//! folder, which holds the harness's configuration, closes the temporary folders
//! the user's other processes share, and closes the system credential store.
//! Under the read-only profile ([`RunPaths::read_only`], OWL-298) the
//! worktree and the git folder are read only, and the run writes nowhere but
//! its own temporary folder and the folders its harness needs.
//! An agent environment is always confined: the only way out is
//! `without_confinement`, compiled for the test bench alone.
//!
//! The web UI's token folder, `<data>/service/ui` (OWL-467), is on the
//! hidden list of every policy of an environment that knows its data
//! directory ([`AgentEnv::from_runner`], [`AgentEnv::with_data_dir`]): the
//! run's, the read-only profile's, the setup's, the gate's and the
//! credential probes'. Every confined spawn first makes the folder when it
//! is missing, since bwrap hides only a path that exists.
//!
//! The probes run git and gh as the agent would, with its environment and in
//! its directory. They never keep, log or display a secret: a finding names a
//! variable, a host or a redacted setting, never a value.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use owlshift_adapters::harness::claude;
use owlshift_core::agent_env::{
    AgentEnvError, HIDDEN_IN_HOME, NO_CREDENTIAL, agent_environment, check_agent_variables,
};
use owlshift_core::floor::FloorViolation;
use owlshift_platform::process::{Captured, OUTPUT_CAP, find_executable_in, run_command};
use owlshift_platform::sandbox::{self, Policy, SandboxError};

use crate::executor::own_entry;
use crate::run_caches::RunCaches;
use crate::system::PROBE_TIMEOUT;
use crate::ui::token::{ensure_dir, token_dir};
use crate::warm::Warm;

/// The environment an agent process gets, and the sandbox it runs in: see
/// the module documentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentEnv {
    vars: Vec<(OsString, OsString)>,
    /// The names the project declares for its gate (`stack.gate_env`): the
    /// folders their values name in the home are opened, read-only
    /// ([`AgentEnv::policy`]).
    gate_env: Vec<String>,
    /// The folders of the home the project declares as caches and the
    /// operator allows (`stack.caches`, `allow_caches`, OWL-330), from the
    /// home: opened read-only ([`AgentEnv::policy`]).
    caches: Vec<String>,
    /// The caches of Owlshift's own the project's runs may write
    /// (`stack.run_caches`, OWL-617), each a variable and its folder: opened
    /// read and written, read-only under the read-only profile
    /// ([`AgentEnv::policy`]), and each variable set on every confined
    /// command alone, never among [`AgentEnv::vars`], which the runner's own
    /// git outside the sandbox gets too (`Git::as_agent`).
    run_caches: RunCaches,
    /// The warm start of the project's worktrees (`stack.warm`, OWL-678):
    /// the executor copies its slot into a worktree before a run or a gate,
    /// outside the sandbox. Never in [`AgentEnv::policy`]: no command reads
    /// or writes the slot.
    warm: Warm,
    /// The web UI's token folder, `<data>/service/ui`, hidden from every
    /// command (OWL-467). [`AgentEnv::from_runner`], the constructor every
    /// production run and gate uses, sets it; a production path that built
    /// its environment another way would miss it, so none does.
    ui_dir: Option<PathBuf>,
    /// Whether every command spawned for the agent is confined. Always true
    /// outside the test bench.
    confined: bool,
}

/// The paths of one run the sandbox opens, besides what every agent gets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunPaths {
    /// The worktree: the working directory, read and written.
    pub workdir: PathBuf,
    /// The repository's common git folder, read and written, but for its
    /// hooks and configuration: a commit writes objects and refs there.
    pub git_dir: Option<PathBuf>,
    /// The worktree's own entry in `git_dir` (`worktrees/<name>`), which a
    /// commit, an `add` or a rebase writes: the one entry of `worktrees` the
    /// run may write (OWL-339). `None`: `worktrees` is closed whole.
    pub worktree_git_dir: Option<PathBuf>,
    /// More folders read, such as the harness's install folder.
    pub readable: Vec<PathBuf>,
    /// More folders read and written.
    pub writable: Vec<PathBuf>,
    /// Paths neither read nor written, such as the runner's run folder.
    pub hidden: Vec<PathBuf>,
    /// The run's own temporary folder, made by the runner and removed with
    /// the run: the only temporary folder the agent writes, which `TMPDIR`,
    /// `TMP` and `TEMP` name, and where the harness keeps its configuration
    /// for the run. `None`: no temporary folder is written.
    pub temp: Option<PathBuf>,
    /// The read-only profile (OWL-298): the worktree and the git folder are
    /// read, never written. The folders of `writable` and `temp` stay
    /// written; the executor keeps them clear of both.
    pub read_only: bool,
}

/// The variables that name a temporary folder.
const TEMP_VARIABLES: &[&str] = &["TMPDIR", "TMP", "TEMP"];

/// Tool-chain folders under the home an agent reads: installed compilers and
/// their package caches, never their credentials ([`HIDDEN_IN_HOME`]). The
/// folders the agent's `PATH` and declared variables name under the home are
/// read too ([`named_folder`]).
const TOOL_CHAINS: &[&str] = &[".rustup", ".cargo/bin", ".cargo/registry", ".cargo/git"];

impl AgentEnv {
    /// The agent environment built from `parent`, with no declared variable.
    /// A project's run, which declares some, uses
    /// [`AgentEnv::for_project`]. It is confined.
    pub fn new(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, AgentEnvError> {
        Self::for_project(parent, &[], &[])
    }

    /// The agent environment built from `parent`, with the variables named in
    /// `declared` (the project's `stack.gate_env`) that `allowed` (the
    /// operator's personal `allow_gate_env`) lets through; a declared name
    /// not allowed is refused (OWL-63). It is confined.
    pub fn for_project(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        declared: &[&str],
        allowed: &[&str],
    ) -> Result<Self, AgentEnvError> {
        agent_environment(parent, declared, allowed).map(|vars| Self {
            vars,
            gate_env: declared.iter().map(|name| (*name).to_owned()).collect(),
            caches: Vec::new(),
            run_caches: RunCaches::default(),
            warm: Warm::default(),
            ui_dir: None,
            confined: true,
        })
    }

    /// The agent environment built from the runner's own, as
    /// [`AgentEnv::for_project`] builds it, confined. Claude Code's inbox for
    /// the user's other sessions is switched off ([`claude::PEER_INBOX_ENV`],
    /// OWL-65), whatever the runner's environment and the declared variables
    /// say; only this constructor sets it. No login is among the variables:
    /// the sandbox closes the Keychain, where the operator's own login lives
    /// on macOS, and the login of agent runs is set by the executor on the
    /// harness command alone, never on a gate command or a probe
    /// (`executor::harness::HarnessLogin`, OWL-94). `caches` are the
    /// project's cache folders the operator allows ([`AgentEnv::with_caches`]).
    /// The web UI's token folder of the data directory
    /// (`owlshift_platform::paths::data_dir`) is hidden from every command
    /// ([`AgentEnv::with_data_dir`]); with no data directory resolved, which
    /// every caller has refused before, there is no token to hide.
    pub fn from_runner(
        declared: &[&str],
        allowed: &[&str],
        caches: &[&str],
    ) -> Result<Self, AgentEnvError> {
        let mut env =
            Self::for_project(std::env::vars_os(), declared, allowed)?.with_caches(caches);
        let (name, value) = claude::PEER_INBOX_ENV;
        env.set(name, value.into());
        env.ui_dir = owlshift_platform::paths::data_dir().map(|data| token_dir(&data));
        Ok(env)
    }

    /// The same environment, hiding the web UI's token folder of the data
    /// directory `data`, `<data>/service/ui`, from every command (OWL-467).
    pub fn with_data_dir(mut self, data: &Path) -> Self {
        self.ui_dir = Some(token_dir(data));
        self
    }

    /// The web UI's token folder hidden from every command, when known.
    pub fn ui_dir(&self) -> Option<&Path> {
        self.ui_dir.as_deref()
    }

    /// The same environment, with `caches`, folders of the home from the
    /// home, opened read-only to every command (OWL-330): the folders of the
    /// project's `stack.caches` that the operator allows in `allow_caches`,
    /// which the configuration checked when it was loaded. Each is judged as
    /// a folder the `PATH` names is ([`AgentEnv::policy`]).
    pub fn with_caches(mut self, caches: &[&str]) -> Self {
        self.caches = caches.iter().map(|cache| (*cache).to_owned()).collect();
        self
    }

    /// The cache folders, from the home.
    pub fn caches(&self) -> &[String] {
        &self.caches
    }

    /// The same environment, with `run_caches`, each a variable and the
    /// folder of Owlshift's own it names (`stack.run_caches`, OWL-617), as
    /// `crate::run_caches::prepare` made them.
    pub fn with_run_caches(mut self, run_caches: RunCaches) -> Self {
        self.run_caches = run_caches;
        self
    }

    /// The run caches, each a variable and its folder.
    pub fn run_caches(&self) -> &[(String, PathBuf)] {
        self.run_caches.folders()
    }

    /// The same environment, with the project's warm start (`stack.warm`,
    /// OWL-678), which the sandbox never opens.
    pub fn with_warm(mut self, warm: Warm) -> Self {
        self.warm = warm;
        self
    }

    /// The project's warm start.
    pub fn warm(&self) -> &Warm {
        &self.warm
    }

    /// The same environment, with nothing confined: the test bench's way to
    /// run the fake harness and the isolation scenarios bare. It exists only
    /// in test builds and with the `testkit` feature, which no shipped crate
    /// enables.
    #[cfg(any(test, feature = "testkit"))]
    pub fn without_confinement(mut self) -> Self {
        self.confined = false;
        self
    }

    /// Whether commands spawned for the agent are confined.
    pub fn is_confined(&self) -> bool {
        self.confined
    }

    /// The variables, sorted by name.
    pub fn vars(&self) -> &[(OsString, OsString)] {
        &self.vars
    }

    /// The value of a variable, its name compared ASCII case-insensitively.
    pub fn var(&self, name: &str) -> Option<&OsStr> {
        self.vars
            .iter()
            .find(|(n, _)| n.to_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .map(|(_, value)| value.as_os_str())
    }

    /// Sets a variable, replacing one of the same name in any letter case.
    fn set(&mut self, name: &str, value: OsString) {
        self.vars
            .retain(|(n, _)| !n.to_str().is_some_and(|n| n.eq_ignore_ascii_case(name)));
        self.vars.push((OsString::from(name), value));
        self.vars.sort();
    }

    /// Gives `command` exactly these variables. It replaces the command's
    /// whole environment, including anything set on it before. It confines
    /// nothing: agent commands are spawned as [`AgentEnv::confine`] returns
    /// them.
    pub fn apply(&self, command: &mut Command) {
        command
            .env_clear()
            .envs(self.vars.iter().map(|(n, v)| (n, v)));
    }

    /// Whether agents can be confined on this machine; a confined
    /// environment where they cannot refuses to run anything. The error says
    /// what to fix: install bwrap, allow it user namespaces, or use WSL2 on
    /// Windows.
    pub fn sandbox_ready(&self) -> Result<(), SandboxError> {
        if self.confined {
            sandbox::available()
        } else {
            Ok(())
        }
    }

    /// The sandbox for a run: see the module documentation.
    ///
    /// Opened in the home: git's own configuration, the tool chains
    /// (`TOOL_CHAINS`), the folders the agent's `PATH` and declared
    /// variables name under it and the project's allowed caches, read-only, never the home itself nor a
    /// folder that is, lies in or holds a path the run hides, closes or
    /// writes (`named_folder`, OWL-68); then the run's own paths. Closed
    /// wherever they are: the credential files of `HIDDEN_IN_HOME` and the
    /// run's hidden paths. It reads the file system, to judge each named
    /// folder by its real path.
    pub fn policy(&self, run: &RunPaths) -> Policy {
        let home = self
            .var("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute());
        let config_home = self
            .var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| home.as_ref().map(|home| home.join(".config")));

        let mut readable = Vec::new();
        let mut hidden = Vec::new();
        if let Some(home) = &home {
            readable.push(home.join(".gitconfig"));
            readable.extend(TOOL_CHAINS.iter().map(|dir| home.join(dir)));
            hidden.extend(HIDDEN_IN_HOME.iter().map(|path| home.join(path)));
        }
        if let Some(config_home) = &config_home {
            readable.push(config_home.join("git"));
            hidden.push(config_home.join("git").join("credentials"));
        }
        readable.extend(run.readable.iter().cloned());
        hidden.extend(run.hidden.iter().cloned());
        hidden.extend(self.ui_dir.iter().cloned());

        let mut writable = Vec::new();
        let mut protected = Vec::new();
        let mut reopened = Vec::new();
        if run.read_only {
            // Read, never written: nothing in them needs protecting.
            readable.push(run.workdir.clone());
            readable.extend(run.git_dir.iter().cloned());
        } else {
            writable.push(run.workdir.clone());
            if let Some(git_dir) = &run.git_dir {
                writable.push(git_dir.clone());
                protected.extend(
                    ["hooks", "config", "config.worktree", "info"]
                        .iter()
                        .map(|name| git_dir.join(name)),
                );
                // The other worktrees' entries (OWL-339): their `index` and
                // `HEAD` are what another ticket's worktree stages and sees.
                // The run's own entry is written again inside the folder.
                protected.push(git_dir.join("worktrees"));
                reopened.extend(run.worktree_git_dir.iter().cloned());
            }
        }
        writable.extend(run.writable.iter().cloned());
        // The project's run caches (OWL-617): written, but read only where
        // the run writes nothing of its own.
        for (_, folder) in self.run_caches.folders() {
            if run.read_only {
                readable.push(folder.clone());
            } else {
                writable.push(folder.clone());
            }
        }

        // The temporary folders the runner inherited are shared with the
        // user's other processes: closed, never opened. Only the run's own
        // folder is written.
        let mut closed: Vec<PathBuf> = TEMP_VARIABLES
            .iter()
            .filter_map(|name| self.var(name).map(PathBuf::from))
            .chain([std::env::temp_dir()])
            .filter(|dir| dir.is_absolute() && dir.parent().is_some())
            .collect();
        closed.sort();
        closed.dedup();

        // The folders the agent's variables name in the home.
        let mut links = Vec::new();
        if let Some((home, real_home)) = home
            .as_ref()
            .and_then(|home| Some((home, std::fs::canonicalize(home).ok()?)))
        {
            let kept_out: Vec<PathBuf> = hidden
                .iter()
                .chain(&closed)
                .chain(&writable)
                .chain(&run.temp)
                .map(|path| sandbox::real(path))
                .filter(|path| path.starts_with(&real_home) && *path != real_home)
                .collect();
            let named = ["PATH"]
                .into_iter()
                .chain(self.gate_env.iter().map(String::as_str))
                .flat_map(|name| self.values_of(name))
                .flat_map(std::env::split_paths)
                .chain(self.caches.iter().map(|cache| home.join(cache)));
            // A folder named twice, by a name declared twice in two letter
            // cases, by `PATH` declared again, or by two variables, is
            // opened and linked once.
            for dir in named {
                let folder = named_folder(home, &real_home, &dir, &kept_out);
                if let Some(open) = folder.open
                    && !readable.contains(&open)
                {
                    readable.push(open);
                }
                if let Some(link) = folder.link
                    && !links.contains(&link)
                {
                    links.push(link);
                }
            }
        }

        Policy {
            home,
            closed,
            readable,
            writable,
            protected,
            reopened,
            hidden,
            temp: run.temp.iter().cloned().collect(),
            links,
            workdir: run.workdir.clone(),
        }
    }

    /// The values of every variable named `name`, in any letter case: on
    /// Unix, `JAVA_HOME` and `java_home` are two variables, and both reach
    /// the agent once either is declared.
    fn values_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a OsStr> + 'a {
        self.vars
            .iter()
            .filter(move |(n, _)| n.to_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .map(|(_, value)| value.as_os_str())
    }

    /// The command to spawn for `inner`, an agent command built with its
    /// program and arguments only: wrapped in the sandbox of `run`, in the
    /// run's working directory, with exactly the agent's variables. The
    /// caller then sets its standard streams. `inner`'s own directory,
    /// environment and streams are not carried over.
    ///
    /// Without confinement (the test bench), `inner` itself comes back, with
    /// the agent's variables.
    pub fn confine(&self, inner: Command, run: &RunPaths) -> Result<Command, SandboxError> {
        let command = self.sandboxed(inner, run)?;
        Ok(self.environment(command, run))
    }

    /// [`AgentEnv::confine`] for a command line run through the platform's
    /// shell: `sh -c` on Unix, and on Windows `cmd.exe` (`COMSPEC`) with
    /// `/d /s /c "line"`, given verbatim, since its quoting rules are not
    /// those of other programs. `/s` makes it strip the outer quotes and keep
    /// everything between them. `confine` would quote that line again: it
    /// rebuilds the command from `get_args`, which hands back a raw argument
    /// as a plain one.
    ///
    /// Confined on native Windows, it refuses with
    /// [`SandboxError::Unsupported`], as [`sandbox::wrap`] does there: native
    /// confinement is set aside (decision D9).
    pub fn confine_shell(&self, line: &str, run: &RunPaths) -> Result<Command, SandboxError> {
        #[cfg(unix)]
        let command = {
            let mut inner = Command::new("sh");
            inner.arg("-c").arg(line);
            self.sandboxed(inner, run)?
        };
        #[cfg(windows)]
        let command = {
            use std::os::windows::process::CommandExt;
            // Refused here rather than through `sandbox::wrap`, which would
            // quote the line again. Deliberate: revisit with any native
            // Windows confinement.
            if self.confined {
                return Err(SandboxError::Unsupported);
            }
            let shell = self.var("COMSPEC").unwrap_or(OsStr::new("cmd.exe"));
            let mut command = Command::new(shell);
            command
                .raw_arg(format!("/d /s /c \"{line}\""))
                .current_dir(&run.workdir);
            command
        };
        Ok(self.environment(command, run))
    }

    /// `inner` wrapped in the sandbox of `run`, or, without confinement,
    /// `inner` itself in the run's working directory. Confined, the web UI's
    /// token folder is made first when it is missing, since bwrap hides only
    /// a path that exists; a folder that cannot be made refuses the spawn.
    fn sandboxed(&self, inner: Command, run: &RunPaths) -> Result<Command, SandboxError> {
        // A run cache the operator deleted to empty it comes back, empty:
        // bwrap binds only a folder that exists; and each is checked again,
        // so a link planted since the command began is never opened
        // (OWL-617).
        self.run_caches.make().map_err(SandboxError::Refused)?;
        if self.confined {
            if let Some(dir) = &self.ui_dir {
                ensure_dir(dir).map_err(|_| SandboxError::Path(dir.clone()))?;
            }
            sandbox::wrap(&self.policy(run), inner.get_program(), inner.get_args())
        } else {
            let mut inner = inner;
            inner.current_dir(&run.workdir);
            Ok(inner)
        }
    }

    /// Gives an agent command exactly the agent's variables, each run cache's
    /// variable set to its folder, and the run's own temporary folder, never
    /// the one inherited.
    fn environment(&self, mut command: Command, run: &RunPaths) -> Command {
        self.apply(&mut command);
        for (name, folder) in self.run_caches.folders() {
            command.env(name, folder);
        }
        match &run.temp {
            Some(dir) => {
                for name in TEMP_VARIABLES {
                    command.env(name, dir);
                }
            }
            None if self.confined => {
                for name in TEMP_VARIABLES {
                    command.env_remove(name);
                }
            }
            None => {}
        }
        command
    }

    /// [`check_environment`] with these variables, each probe run as the
    /// agent would run it: inside the sandbox, when confined, so a finding
    /// means a credential the agent could still reach.
    pub fn check(&self, workdir: &Path, forge_hosts: &[&str]) -> Vec<CredentialFinding> {
        if !self.confined {
            return check_environment(&self.vars, workdir, forge_hosts);
        }
        let git_dir = match self.git_common_dir(workdir) {
            Ok(dir) => dir,
            Err(reason) => {
                return vec![CredentialFinding::ProbeFailed {
                    probe: "git rev-parse",
                    reason,
                }];
            }
        };
        let run = RunPaths {
            workdir: workdir.to_owned(),
            worktree_git_dir: own_entry(&git_dir, workdir).ok(),
            git_dir: Some(git_dir),
            ..RunPaths::default()
        };
        probe_environment(&self.vars, forge_hosts, &|program, args| {
            let mut inner = Command::new(program);
            inner.args(args);
            self.confine(inner, &run).map_err(|error| error.to_string())
        })
    }

    /// The common git folder of the repository `workdir` belongs to, as the
    /// agent's git reports it.
    fn git_common_dir(&self, workdir: &Path) -> Result<PathBuf, String> {
        let search_path = self.var("PATH").unwrap_or_default();
        let git = find_executable_in("git", search_path)
            .ok_or_else(|| "git is not on the agent's PATH".to_owned())?;
        let mut command = Command::new(git);
        command
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(workdir);
        self.apply(&mut command);
        let captured = run_command(&mut command, None, PROBE_TIMEOUT, OUTPUT_CAP)
            .map_err(|error| error.to_string())?;
        if captured.code != Some(0) {
            return Err(format!("it exited with status {:?}", captured.code));
        }
        let dir = String::from_utf8_lossy(&captured.stdout).trim().to_owned();
        Ok(PathBuf::from(dir))
    }
}

/// What the sandbox makes of a folder a variable names: see [`named_folder`].
#[derive(Debug, Default, PartialEq, Eq)]
struct NamedFolder {
    /// Its real path, read-only, when it lies in the home.
    open: Option<PathBuf>,
    /// The link to recreate, as `(at, target)`, when the variable names the
    /// folder through a link in the home, such as sdkman's `current`.
    link: Option<(PathBuf, PathBuf)>,
}

/// What the sandbox makes of `dir`, a folder named by the agent's `PATH` or
/// by a declared variable, in the home `home`, whose real path is
/// `real_home` (OWL-68).
///
/// The folder is judged by its real path, so that neither `..` nor a link
/// can name the home or a credential, and that real path is what is opened,
/// so the check and the sandbox see the same folder. Nothing is opened for a
/// relative or missing path, a file, the home or a folder above it, or a
/// folder that is, lies in or holds a path of `kept_out`: the real paths the
/// run hides, closes or writes in the home. The last rule keeps a broad
/// folder closed, such as `~/.config`, which holds `.config/gh` and may hold
/// credentials no list names; it also keeps a folder the agent writes, where
/// it could swap a link, from being judged at all. A folder outside the home
/// is not opened either: the sandbox already leaves it readable, or closes
/// it on purpose.
///
/// When `dir` lies in the home but names its folder through a link, the
/// link is recreated where it is named, as long as that place is not kept
/// out: the sandbox's home starts empty on Linux.
fn named_folder(home: &Path, real_home: &Path, dir: &Path, kept_out: &[PathBuf]) -> NamedFolder {
    let mut folder = NamedFolder::default();
    if !dir.is_absolute() {
        return folder;
    }
    let Ok(real) = std::fs::canonicalize(dir) else {
        return folder;
    };
    if !real.is_dir() || real_home.starts_with(&real) {
        return folder;
    }
    let touches = |path: &Path| {
        kept_out
            .iter()
            .any(|kept| path.starts_with(kept) || kept.starts_with(path))
    };
    if real.starts_with(real_home) {
        if touches(&real) {
            return folder;
        }
        folder.open = Some(real.clone());
    }
    let at = dir
        .strip_prefix(home)
        .ok()
        .filter(|rel| rel.components().all(|c| matches!(c, Component::Normal(_))))
        .map(|rel| real_home.join(rel));
    if let Some(at) = at
        && at != real
        && !kept_out.iter().any(|kept| at.starts_with(kept))
    {
        folder.link = Some((at, real));
    }
    folder
}

/// A credential an agent could reach, or a probe that could not tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialFinding {
    /// Credential variables set to something other than the placeholder.
    Variables(Vec<String>),
    /// `git credential fill` returned a password for `https://<host>`: a
    /// credential helper or an askpass program answered.
    GitCredential { host: String },
    /// `gh auth token` returned a login for the host.
    GhLogin { host: String },
    /// A git setting that carries a credential, its key redacted: a URL with
    /// user info, or an extra HTTP header.
    GitSetting { key: String },
    /// The harness loaded these MCP servers.
    McpServers(Vec<String>),
    /// Claude Code reported an API key, from this source (`apiKeySource`),
    /// instead of the login of agent runs (OWL-120).
    ApiKey { source: String },
    /// The run's result or an artifact holds the harness's own login token,
    /// which its shell inherits (OWL-94): named, never shown.
    LoginCopied { into: String },
    /// A probe could not run or did not finish: what it looks for is unknown,
    /// so it counts as found.
    ProbeFailed { probe: &'static str, reason: String },
}

impl fmt::Display for CredentialFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Variables(names) => write!(
                f,
                "credential variables would reach the agent: {}",
                names.join(", ")
            ),
            Self::GitCredential { host } => write!(
                f,
                "git hands the agent a credential for https://{host} (a credential helper \
                 or an askpass program)"
            ),
            Self::GhLogin { host } => write!(f, "gh hands the agent a login for {host}"),
            Self::GitSetting { key } => write!(f, "the git setting {key} carries a credential"),
            Self::McpServers(names) => {
                write!(f, "the harness loaded MCP servers: {}", names.join(", "))
            }
            Self::ApiKey { source } => write!(
                f,
                "Claude Code ran on an API key (apiKeySource {source}), not on the subscription \
                 token of agent runs: the agent environment carries no key, so look for one in \
                 the machine's managed settings (an `env` entry or `apiKeyHelper`)"
            ),
            Self::LoginCopied { into } => write!(
                f,
                "{into} holds the harness's login token, so the run's output is refused: \
                 revoke that token, then make a new one"
            ),
            Self::ProbeFailed { probe, reason } => write!(f, "could not check {probe}: {reason}"),
        }
    }
}

/// The git settings that can carry a forge credential: remote URLs, URL
/// rewrites and extra HTTP headers. Git matches it, extended syntax, against
/// keys whose section and name are lowercase.
const CREDENTIAL_SETTINGS: &str = "^(remote\\..*\\.(url|pushurl)|url\\..*\\.(insteadof|pushinsteadof)|http\\.(.*\\.)?extraheader)$";

/// Probes, with exactly `vars` as environment and in `workdir`, whether an
/// agent could reach a credential, and returns every finding; none means none
/// was reachable. `forge_hosts` are the hosts git and gh are asked about,
/// such as `github.com`.
///
/// It checks the variables themselves ([`check_agent_variables`]), asks
/// `git credential fill` and `gh auth token` for each host, and reads the git
/// settings that can hold a credential. git and gh are the ones on the `PATH`
/// of `vars`; no gh means no gh login, while no git is a failed probe.
pub fn check_environment(
    vars: &[(OsString, OsString)],
    workdir: &Path,
    forge_hosts: &[&str],
) -> Vec<CredentialFinding> {
    probe_environment(vars, forge_hosts, &|program, args| {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(workdir)
            .env_clear()
            .envs(vars.iter().map(|(n, v)| (n, v)));
        Ok(command)
    })
}

/// Builds a probe's command from a program and its arguments, or says why
/// it cannot.
type BuildProbe<'a> = &'a dyn Fn(&Path, &[&str]) -> Result<Command, String>;

/// The probes of [`check_environment`], each command built by `build` from
/// a program and its arguments: bare, or inside the sandbox.
fn probe_environment(
    vars: &[(OsString, OsString)],
    forge_hosts: &[&str],
    build: BuildProbe<'_>,
) -> Vec<CredentialFinding> {
    let mut findings = Vec::new();
    let pairs = vars.iter().map(|(n, v)| (n.as_os_str(), v.as_os_str()));
    if let Err(FloorViolation::CredentialVariables(names)) = check_agent_variables(pairs) {
        findings.push(CredentialFinding::Variables(names));
    }

    let search_path = vars
        .iter()
        .find(|(name, _)| {
            name.to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case("PATH"))
        })
        .map_or_else(OsString::new, |(_, value)| value.clone());
    let probe = |program: &Path, args: &[&str], input: Option<&[u8]>| {
        let mut command = build(program, args)?;
        run_command(&mut command, input, PROBE_TIMEOUT, OUTPUT_CAP)
            .map_err(|error| error.to_string())
    };

    match find_executable_in("git", &search_path) {
        None => findings.push(CredentialFinding::ProbeFailed {
            probe: "git",
            reason: "git is not on the agent's PATH".to_owned(),
        }),
        Some(git) => {
            for host in forge_hosts {
                let request = format!("protocol=https\nhost={host}\n\n");
                match probe(&git, &["credential", "fill"], Some(request.as_bytes())) {
                    Ok(captured) if holds_password(&captured.stdout) => {
                        findings.push(CredentialFinding::GitCredential {
                            host: (*host).to_owned(),
                        });
                    }
                    Ok(_) => {}
                    Err(error) => findings.push(failed("git credential fill", &error)),
                }
            }
            let args = ["config", "-z", "--get-regexp", CREDENTIAL_SETTINGS];
            match probe(&git, &args, None) {
                Ok(captured) if captured.code == Some(0) => findings.extend(
                    credential_settings(&captured.stdout)
                        .into_iter()
                        .map(|key| CredentialFinding::GitSetting { key }),
                ),
                // Status 1: no such setting.
                Ok(captured) if captured.code == Some(1) => {}
                Ok(captured) => findings.push(CredentialFinding::ProbeFailed {
                    probe: "git config",
                    reason: format!("it exited with status {:?}", captured.code),
                }),
                Err(error) => findings.push(failed("git config", &error)),
            }
        }
    }

    if let Some(gh) = find_executable_in("gh", &search_path) {
        for host in forge_hosts {
            match probe(&gh, &["auth", "token", "--hostname", host], None) {
                Ok(captured) if holds_gh_login(&captured) => {
                    findings.push(CredentialFinding::GhLogin {
                        host: (*host).to_owned(),
                    });
                }
                Ok(_) => {}
                Err(error) => findings.push(failed("gh auth token", &error)),
            }
        }
    }
    findings
}

/// A finding when the harness reported loading any MCP server: with C1's
/// guardrail flags, a run loads only servers passed with `--mcp-config`, and
/// Owlshift passes none.
pub fn mcp_findings(run: &claude::Run) -> Option<CredentialFinding> {
    (!run.mcp_servers.is_empty()).then(|| CredentialFinding::McpServers(run.mcp_servers.clone()))
}

/// A finding when the harness reported an API key (OWL-120): agent runs log
/// in with the subscription token alone. It is read once the run has ended,
/// so it refuses the run's work; what the run spent is spent. A run that
/// reported no `apiKeySource` gives none.
pub fn billing_finding(run: &claude::Run) -> Option<CredentialFinding> {
    match &run.billing {
        claude::Billing::ApiKey(source) => Some(CredentialFinding::ApiKey {
            source: source.clone(),
        }),
        claude::Billing::Subscription | claude::Billing::Unknown => None,
    }
}

fn failed(probe: &'static str, reason: &str) -> CredentialFinding {
    CredentialFinding::ProbeFailed {
        probe,
        reason: reason.to_owned(),
    }
}

/// Whether `git credential fill` printed a non-empty password.
fn holds_password(stdout: &[u8]) -> bool {
    stdout.split(|&byte| byte == b'\n').any(|line| {
        line.strip_prefix(b"password=")
            .is_some_and(|rest| !rest.trim_ascii().is_empty())
    })
}

/// Whether `gh auth token` printed a token other than the placeholder.
fn holds_gh_login(captured: &Captured) -> bool {
    let token = String::from_utf8_lossy(&captured.stdout);
    let token = token.trim();
    captured.code == Some(0) && !token.is_empty() && token != NO_CREDENTIAL
}

/// The keys, redacted, of the settings in `git config -z --get-regexp`
/// output that carry a credential: an http(s) URL with user info in a remote
/// URL, or in a rewrite's base or value, and any extra HTTP header, which is
/// how a token is usually passed.
fn credential_settings(output: &[u8]) -> Vec<String> {
    output
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let entry = String::from_utf8_lossy(entry);
            let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
            let carries = if key.ends_with(".extraheader") {
                !value.trim().is_empty()
            } else {
                has_userinfo(value) || has_userinfo(key)
            };
            carries.then(|| redact(key))
        })
        .collect()
}

/// Whether `text` holds an http(s) URL with user info: `https://<info>@host`.
fn has_userinfo(text: &str) -> bool {
    userinfo_span(text).is_some()
}

/// `text` with the user info of its http(s) URL replaced by `***`.
fn redact(text: &str) -> String {
    match userinfo_span(text) {
        Some((start, end)) => format!("{}***{}", &text[..start], &text[end..]),
        None => text.to_owned(),
    }
}

/// Where the user info of the first http(s) URL in `text` starts and ends.
fn userinfo_span(text: &str) -> Option<(usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let scheme = ["https://", "http://"]
        .into_iter()
        .filter_map(|scheme| lower.find(scheme).map(|at| at + scheme.len()))
        .min()?;
    let authority_end = text[scheme..]
        .find(['/', '?', '#'])
        .map_or(text.len(), |at| scheme + at);
    let at = text[scheme..authority_end].rfind('@')?;
    Some((scheme, scheme + at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_with_user_info_are_found_and_redacted() {
        for url in [
            "https://user:secret@github.com/o/r.git",
            "https://ghp_token@github.com/o/r.git",
            "HTTP://u:p@example.invalid",
            "url.https://tok@github.com/.insteadof",
        ] {
            assert!(has_userinfo(url), "{url}");
            assert!(
                !redact(url).contains("secret") && !redact(url).contains("tok@"),
                "{url}"
            );
        }
        assert_eq!(
            redact("url.https://tok@github.com/.insteadof"),
            "url.https://***@github.com/.insteadof"
        );
        for url in [
            "https://github.com/o/r.git",
            "ssh://git@github.com/o/r.git",
            "git@github.com:o/r.git",
            "https://github.com/o/r.git?ref=a@b",
            "/srv/repos/r.git",
        ] {
            assert!(!has_userinfo(url), "{url}");
            assert_eq!(redact(url), url);
        }
    }

    #[test]
    fn credential_settings_are_read_from_git_config_output() {
        let output = b"remote.origin.url\nhttps://u:secret@example.invalid/r.git\0\
                       remote.upstream.url\ngit@example.invalid:r.git\0\
                       remote.mirror.pushurl\nhttps://example.invalid/r.git\0\
                       url.https://tok@example.invalid/.insteadof\nhttps://example.invalid/\0\
                       http.https://example.invalid/.extraheader\nAUTHORIZATION: basic eA==\0\
                       http.extraheader\n\0";
        assert_eq!(
            credential_settings(output),
            [
                "remote.origin.url",
                "url.https://***@example.invalid/.insteadof",
                "http.https://example.invalid/.extraheader",
            ]
        );
    }

    #[test]
    fn only_a_real_password_or_login_counts() {
        assert!(holds_password(
            b"protocol=https\nhost=h\nusername=u\npassword=p\n"
        ));
        assert!(!holds_password(b"protocol=https\nhost=h\npassword=\n"));
        assert!(!holds_password(b""));
        let gh = |code, stdout: &str| Captured {
            code: Some(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        assert!(holds_gh_login(&gh(0, "gho_x\n")));
        assert!(!holds_gh_login(&gh(0, &format!("{NO_CREDENTIAL}\n"))));
        assert!(!holds_gh_login(&gh(1, "")));
    }

    #[test]
    fn a_run_that_loaded_an_mcp_server_is_reported() {
        let mut transcript = claude::Transcript::default();
        transcript.feed(br#"{"type":"system","subtype":"init","mcp_servers":[{"name":"claude.ai Linear","status":"connected"}]}"#);
        let run = transcript.finish(Some(0), Vec::new());
        assert_eq!(
            mcp_findings(&run),
            Some(CredentialFinding::McpServers(vec![
                "claude.ai Linear".into()
            ]))
        );
        let run = claude::Transcript::default().finish(Some(0), Vec::new());
        assert_eq!(mcp_findings(&run), None);
    }

    fn env(pairs: &[(&str, &str)]) -> AgentEnv {
        let parent = pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        AgentEnv::new(parent).unwrap()
    }

    /// Whether `path` is, lies in or holds `folder`.
    fn reaches(path: &Path, folder: &Path) -> bool {
        path.starts_with(folder) || folder.starts_with(path)
    }

    /// OWL-467: the web UI's token folder is hidden from every shape of
    /// policy a run, the read-only profile, the setup, the gate and the
    /// probes build, and no folder they open is, lies in or holds it.
    #[test]
    fn no_policy_reaches_the_ui_token() {
        let base = tempfile::tempdir().unwrap();
        let data = base.path().join("data");
        let home = base.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let agent = env(&[("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin")])
            .with_data_dir(&data);
        let ui = data.join("service").join("ui");
        assert_eq!(agent.ui_dir(), Some(ui.as_path()));
        let worktree = base.path().join("wt");
        let git_dir = base.path().join("repo/.git");
        let run = RunPaths {
            workdir: worktree.clone(),
            git_dir: Some(git_dir.clone()),
            worktree_git_dir: Some(git_dir.join("worktrees/wt")),
            hidden: vec![data.join("runs/1")],
            ..RunPaths::default()
        };
        let shapes = [
            (
                "default",
                RunPaths {
                    workdir: worktree.clone(),
                    ..RunPaths::default()
                },
            ),
            (
                "read-only",
                RunPaths {
                    read_only: true,
                    readable: vec![base.path().join("harness")],
                    writable: vec![base.path().join("harness-state")],
                    temp: Some(base.path().join("tmp")),
                    ..run.clone()
                },
            ),
            ("executor", run.clone()),
            (
                "gate",
                RunPaths {
                    temp: Some(base.path().join("tmp")),
                    readable: Vec::new(),
                    writable: Vec::new(),
                    ..run.clone()
                },
            ),
            (
                "probe",
                RunPaths {
                    workdir: worktree.clone(),
                    git_dir: Some(git_dir.clone()),
                    ..RunPaths::default()
                },
            ),
        ];
        for (shape, paths) in shapes {
            let policy = agent.policy(&paths);
            assert!(policy.hidden.contains(&ui), "{shape}: {:?}", policy.hidden);
            let opened = policy
                .readable
                .iter()
                .chain(&policy.writable)
                .chain(&policy.reopened)
                .chain(&policy.temp);
            for path in opened {
                assert!(!reaches(path, &ui), "{shape} opens {}", path.display());
            }
        }
    }

    /// OWL-467: the runner's own environment hides the token folder of its
    /// data directory.
    #[test]
    fn the_runner_environment_hides_the_ui_token_of_its_data_directory() {
        let agent = AgentEnv::from_runner(&[], &[], &[]).unwrap();
        let expected = owlshift_platform::paths::data_dir().map(|data| token_dir(&data));
        assert_eq!(agent.ui_dir().map(Path::to_path_buf), expected);
        assert!(expected.is_some(), "the test machine has a data directory");
    }

    /// OWL-467: a confined spawn makes the token folder, so bwrap hides it.
    #[cfg(unix)]
    #[test]
    fn a_confined_spawn_makes_the_ui_token_folder() {
        let data = tempfile::tempdir().unwrap();
        let workdir = tempfile::tempdir().unwrap();
        let agent = AgentEnv::new(std::env::vars_os())
            .unwrap()
            .with_data_dir(data.path());
        let run = RunPaths {
            workdir: workdir.path().to_owned(),
            ..RunPaths::default()
        };
        let ui = data.path().join("service/ui");
        assert!(!ui.exists());
        let made = agent.confine(Command::new("true"), &run);
        if matches!(agent.sandbox_ready(), Ok(())) {
            made.unwrap();
        }
        assert!(ui.is_dir());
    }

    #[test]
    fn an_agent_environment_is_confined_unless_the_bench_says_otherwise() {
        let agent = env(&[("PATH", "/bin")]);
        assert!(agent.is_confined());
        assert!(!agent.without_confinement().is_confined());
    }

    /// The home is opened only where a run needs it, never whole, and the
    /// credential files stay closed even inside an opened folder.
    #[cfg(unix)]
    #[test]
    fn the_policy_opens_what_a_run_needs_and_nothing_of_the_home_itself() {
        let agent = env(&[
            ("HOME", "/home/op"),
            ("PATH", "/home/op/.cargo/bin:/home/op:relative:/usr/bin"),
            ("TMPDIR", "/tmp/op"),
        ]);
        let run = RunPaths {
            workdir: "/srv/wt".into(),
            git_dir: Some("/srv/repo/.git".into()),
            worktree_git_dir: Some("/srv/repo/.git/worktrees/wt".into()),
            readable: vec!["/opt/claude".into()],
            writable: vec!["/home/op/login".into()],
            hidden: vec!["/srv/run".into()],
            temp: Some("/srv/run-temp".into()),
            read_only: false,
        };
        let policy = agent.policy(&run);
        let has = |list: &[PathBuf], path: &str| list.iter().any(|p| p == Path::new(path));
        assert_eq!(policy.home.as_deref(), Some(Path::new("/home/op")));
        // The PATH entry that is the home itself, and a relative one, open
        // nothing.
        assert!(!has(&policy.readable, "/home/op"));
        assert!(!has(&policy.readable, "relative"));
        for path in [
            "/home/op/.cargo/bin",
            "/home/op/.gitconfig",
            "/home/op/.config/git",
            "/opt/claude",
        ] {
            assert!(has(&policy.readable, path), "{path}: {:?}", policy.readable);
        }
        assert_eq!(
            policy.writable,
            [
                PathBuf::from("/srv/wt"),
                "/srv/repo/.git".into(),
                "/home/op/login".into()
            ]
        );
        for name in ["hooks", "config", "config.worktree", "info", "worktrees"] {
            assert!(
                has(&policy.protected, &format!("/srv/repo/.git/{name}")),
                "{name}"
            );
        }
        // The other worktrees' entries are closed with `worktrees`; the
        // run's own is written again inside it (OWL-339).
        assert_eq!(
            policy.reopened,
            [PathBuf::from("/srv/repo/.git/worktrees/wt")]
        );
        for path in [
            "/home/op/.ssh",
            "/home/op/.config/gh",
            "/home/op/.cargo/credentials.toml",
            "/home/op/.config/git/credentials",
            "/srv/run",
        ] {
            assert!(has(&policy.hidden, path), "{path}");
        }
        // The inherited temporary folder is closed; the run's own is the
        // only one written.
        assert!(has(&policy.closed, "/tmp/op"), "{:?}", policy.closed);
        assert!(has(&policy.closed, &std::env::temp_dir().to_string_lossy()));
        assert_eq!(policy.temp, [PathBuf::from("/srv/run-temp")]);
        assert!(!has(&policy.writable, "/tmp/op"));
        assert_eq!(policy.workdir, Path::new("/srv/wt"));
    }

    /// A hand-built `RunPaths` that does not name the run's own entry closes
    /// `worktrees` whole and reopens nothing: the safe default (OWL-339).
    #[cfg(unix)]
    #[test]
    fn without_its_own_entry_worktrees_is_closed_whole() {
        let agent = env(&[("HOME", "/home/op"), ("PATH", "/usr/bin")]);
        let run = RunPaths {
            workdir: "/srv/wt".into(),
            git_dir: Some("/srv/repo/.git".into()),
            ..RunPaths::default()
        };
        let policy = agent.policy(&run);
        assert!(
            policy
                .protected
                .iter()
                .any(|p| p == Path::new("/srv/repo/.git/worktrees")),
            "{:?}",
            policy.protected
        );
        assert!(policy.reopened.is_empty(), "{:?}", policy.reopened);
    }

    /// OWL-298: under the read-only profile the worktree and the git folder
    /// are read, never written, and the run's other folders are as before.
    #[cfg(unix)]
    #[test]
    fn the_read_only_policy_reads_the_worktree_and_the_git_folder_and_writes_neither() {
        let agent = env(&[("HOME", "/home/op"), ("PATH", "/usr/bin")]);
        let run = RunPaths {
            workdir: "/srv/wt".into(),
            git_dir: Some("/srv/repo/.git".into()),
            worktree_git_dir: Some("/srv/repo/.git/worktrees/wt".into()),
            writable: vec!["/srv/run-temp/run-files".into()],
            hidden: vec!["/srv/run".into()],
            temp: Some("/srv/run-temp".into()),
            read_only: true,
            ..RunPaths::default()
        };
        let policy = agent.policy(&run);
        assert_eq!(policy.writable, [PathBuf::from("/srv/run-temp/run-files")]);
        for path in ["/srv/wt", "/srv/repo/.git"] {
            assert!(
                policy.readable.iter().any(|p| p == Path::new(path)),
                "{path}: {:?}",
                policy.readable
            );
        }
        assert!(policy.protected.is_empty(), "{:?}", policy.protected);
        assert!(policy.reopened.is_empty(), "{:?}", policy.reopened);
        assert_eq!(policy.temp, [PathBuf::from("/srv/run-temp")]);
        assert!(policy.hidden.iter().any(|p| p == Path::new("/srv/run")));
        assert_eq!(policy.workdir, Path::new("/srv/wt"));
    }

    /// OWL-68: a folder the `PATH` or a declared variable names in the home
    /// is opened by its real path, and a link naming it is recreated; the
    /// home, a credential folder, one holding a credential, closed or
    /// written paths, a file, a missing path and a value that is no path
    /// open nothing, and an inherited variable's folder is not opened. A
    /// folder named again (`PATH` declared, a name declared in two letter
    /// cases, `PATH` and a variable naming one link) is opened and linked
    /// once.
    #[cfg(unix)]
    #[test]
    fn the_policy_opens_named_folders_by_their_real_path_and_never_a_credential() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let home = base.join("home");
        for dir in [
            ".sdkman/candidates/java/17",
            ".local/bin",
            "go",
            ".nvm",
            ".config/tool",
            ".aws/bin",
            "tools/tmp",
            "wt/sdk",
            "bin",
            "claude",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        let java = home.join(".sdkman/candidates/java");
        symlink(java.join("17"), java.join("current")).unwrap();
        symlink(&home, home.join("homelink")).unwrap();
        std::fs::create_dir_all(base.join("opt/jdk")).unwrap();
        symlink(base.join("opt/jdk"), home.join("jdk")).unwrap();
        std::fs::write(home.join("tool.txt"), "").unwrap();

        let at = |path: &str| home.join(path).into_os_string();
        // A `:`-separated list, `~/` naming the home; a URL splits into
        // pieces that are no folder.
        let list = |paths: &[&str]| {
            let entries: Vec<String> = paths
                .iter()
                .map(|path| match path.strip_prefix("~/") {
                    Some(rest) => home.join(rest).display().to_string(),
                    None => (*path).to_owned(),
                })
                .collect();
            OsString::from(entries.join(":"))
        };
        let parent = [
            ("HOME".into(), home.clone().into_os_string()),
            ("TMPDIR".into(), at("tools/tmp")),
            (
                "PATH".into(),
                list(&[
                    "~/bin/..",
                    "~/.local/bin",
                    "~/.sdkman/candidates/java/current",
                    "/usr/bin",
                ]),
            ),
            ("CLAUDE_CONFIG_DIR".into(), at("claude")),
            ("SDK_A".into(), at(".sdkman/candidates/java/current")),
            ("sdk_a".into(), at("go")),
            (
                "TOOL_PATHS".into(),
                list(&[
                    "~/.nvm",
                    "~/homelink",
                    "~/.config",
                    "~/.aws/bin",
                    "~/tools",
                    "~/wt/sdk",
                    "~/tool.txt",
                    "~/missing",
                    "~/jdk",
                    "on",
                    "postgres://u:p@h/db",
                ]),
            ),
        ];
        let declared = ["SDK_A", "TOOL_PATHS", "sdk_a", "PATH"];
        let agent = AgentEnv::for_project(parent, &declared, &declared).unwrap();
        let run = RunPaths {
            workdir: home.join("wt"),
            ..RunPaths::default()
        };
        let policy = agent.policy(&run);

        let fixed = [
            ".gitconfig",
            ".rustup",
            ".cargo/bin",
            ".cargo/registry",
            ".cargo/git",
            ".config/git",
        ]
        .map(|path| home.join(path));
        let named: Vec<&PathBuf> = policy
            .readable
            .iter()
            .filter(|path| !fixed.contains(path))
            .collect();
        assert_eq!(
            named,
            [
                &home.join(".local/bin"),
                &java.join("17"),
                &home.join("go"),
                &home.join(".nvm"),
            ]
        );
        assert_eq!(
            policy.links,
            [
                (java.join("current"), java.join("17")),
                (home.join("jdk"), base.join("opt/jdk")),
            ]
        );
    }

    /// OWL-330: a project's allowed cache is read, never written, by its real
    /// path, as a folder the `PATH` names. A missing one, the home itself,
    /// one holding or inside a credential folder, and one inside a folder
    /// the run writes or its temporary folder open nothing; one named twice
    /// is opened once. Without caches nothing more is opened.
    #[cfg(unix)]
    #[test]
    fn the_policy_opens_the_allowed_caches_read_only() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let home = base.join("home");
        for dir in [
            "Library/pnpm/store",
            ".cache/uv",
            ".ssh/cache",
            ".config/tool",
            "wt/cache",
            "run-temp/cache",
            "writable/cache",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        let parent = [
            ("HOME".into(), home.clone().into_os_string()),
            ("PATH".into(), OsString::from("/usr/bin:/bin")),
        ];
        let bare = AgentEnv::for_project(parent.clone(), &[], &[]).unwrap();
        let caches = [
            "Library/pnpm",
            ".cache/uv",
            "Library/pnpm",
            "missing",
            ".ssh/cache",
            ".config",
            "wt/cache",
            "run-temp/cache",
            "writable/cache",
        ];
        let agent = bare.clone().with_caches(&caches);
        assert_eq!(agent.caches().len(), caches.len());
        let run = RunPaths {
            workdir: home.join("wt"),
            writable: vec![home.join("writable")],
            temp: Some(home.join("run-temp")),
            ..RunPaths::default()
        };
        let policy = agent.policy(&run);
        let without = bare.policy(&run);
        let opened: Vec<&PathBuf> = policy
            .readable
            .iter()
            .filter(|path| !without.readable.contains(path))
            .collect();
        assert_eq!(
            opened,
            [&home.join("Library/pnpm"), &home.join(".cache/uv")]
        );
        assert!(
            !policy
                .writable
                .iter()
                .any(|path| path.starts_with(home.join("Library"))),
            "{policy:?}"
        );
        assert_eq!(policy.writable, without.writable);
    }

    /// OWL-686: a gate place's kept build, beside its worktree and its log
    /// in the data directory under the home, is neither read nor written by
    /// the gate's commands.
    #[cfg(unix)]
    #[test]
    fn a_gate_places_kept_build_is_never_opened_to_a_command() {
        use crate::gate_once::{Place, kept_at, run_dir_at, worktree_at};
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let repo = owlshift_adapters::forge::Repo::parse("o/r").unwrap();
        let data = base.join("home/Library/Application Support/owlshift");
        let dirs = crate::project::ProjectDirs::new(&data, &repo);
        let agent = AgentEnv::new([
            ("PATH".into(), OsString::from("/usr/bin:/bin")),
            ("HOME".into(), base.join("home").into_os_string()),
        ])
        .unwrap();
        for place in [Place::Base, Place::Gate] {
            let kept = kept_at(&dirs, place);
            let policy = agent.policy(&RunPaths {
                workdir: worktree_at(&dirs, place),
                hidden: vec![run_dir_at(&dirs, place)],
                ..RunPaths::default()
            });
            let opened = policy
                .readable
                .iter()
                .chain(&policy.writable)
                .chain(&policy.reopened)
                .chain(&policy.temp);
            for path in opened {
                assert!(
                    !path.starts_with(&kept) && !kept.starts_with(path),
                    "{path:?} opens {kept:?}: {policy:?}"
                );
            }
        }
    }

    /// OWL-678: the warm start's slot, beside the run caches in their tree,
    /// is neither read nor written by a command, under either profile.
    #[cfg(unix)]
    #[test]
    fn the_warm_starts_slot_is_never_opened_to_a_command() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let caches = base.join("caches");
        let repo = owlshift_adapters::forge::Repo::parse("o/r").unwrap();
        let tree = crate::run_caches::tree(&caches, &repo);
        let warm = Warm::new(Some(&caches), &repo, &["target".to_owned()]);
        let place = warm.place().unwrap().to_owned();
        assert_eq!(place, tree.join(crate::warm::PLACE));
        let agent = AgentEnv::new([("PATH".into(), OsString::from("/usr/bin:/bin"))])
            .unwrap()
            .with_run_caches(RunCaches::new(
                caches.clone(),
                vec![("CARGO_HOME".to_owned(), tree.join("cargo"))],
            ))
            .with_warm(warm);
        for read_only in [false, true] {
            let policy = agent.policy(&RunPaths {
                workdir: base.join("wt"),
                read_only,
                ..RunPaths::default()
            });
            let opened = policy
                .readable
                .iter()
                .chain(&policy.writable)
                .chain(&policy.reopened)
                .chain(&policy.temp);
            for path in opened {
                assert!(
                    !path.starts_with(&place) && !place.starts_with(path),
                    "{path:?} opens the slot: {policy:?}"
                );
            }
        }
    }

    /// OWL-617: a run cache is written, but read only under the read-only
    /// profile; a declared cache holding it opens nothing; its variable is
    /// set on the spawned command alone, never among the variables the
    /// runner's own git gets; a deleted folder is made again at the spawn.
    /// OWL-629: a run cache named `XDG_RUNTIME_DIR` gets its folder, never
    /// the runner's own value, which no agent inherits.
    #[cfg(unix)]
    #[test]
    fn the_run_caches_are_written_and_named_on_the_command_alone() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let home = base.join("home");
        let cargo = home.join("Library/Caches/owlshift/github.com/o/r/cargo");
        let locks = home.join("Library/Caches/owlshift/github.com/o/r/pnpm-locks");
        std::fs::create_dir_all(home.join("wt")).unwrap();
        std::fs::create_dir_all(&cargo).unwrap();
        let parent = [
            ("HOME".into(), home.clone().into_os_string()),
            ("PATH".into(), OsString::from("/usr/bin:/bin")),
            ("XDG_RUNTIME_DIR".into(), OsString::from("/run/user/1000")),
        ];
        let agent = AgentEnv::for_project(parent, &[], &[])
            .unwrap()
            .with_caches(&["Library/Caches"])
            .with_run_caches(RunCaches::new(
                home.join("Library/Caches/owlshift"),
                vec![
                    ("CARGO_HOME".to_owned(), cargo.clone()),
                    ("XDG_RUNTIME_DIR".to_owned(), locks.clone()),
                ],
            ));
        assert!(agent.var("XDG_RUNTIME_DIR").is_none());
        for read_only in [false, true] {
            let run = RunPaths {
                workdir: home.join("wt"),
                read_only,
                ..RunPaths::default()
            };
            let policy = agent.policy(&run);
            assert_eq!(policy.writable.contains(&cargo), !read_only, "{policy:?}");
            assert_eq!(policy.readable.contains(&cargo), read_only, "{policy:?}");
            // Written, the run cache keeps the person's cache that holds it
            // closed, as any folder a run writes does.
            if !read_only {
                assert!(
                    !policy.readable.contains(&home.join("Library/Caches")),
                    "{policy:?}"
                );
            }
        }
        assert!(agent.var("CARGO_HOME").is_none());
        let run = RunPaths {
            workdir: home.join("wt"),
            ..RunPaths::default()
        };
        std::fs::remove_dir(&cargo).unwrap();
        let command = agent
            .clone()
            .without_confinement()
            .confine(Command::new("true"), &run)
            .unwrap();
        let set: Vec<_> = command.get_envs().collect();
        assert!(set.contains(&(OsStr::new("CARGO_HOME"), Some(cargo.as_os_str()))));
        let runtime: Vec<_> = set
            .iter()
            .filter(|(name, _)| *name == OsStr::new("XDG_RUNTIME_DIR"))
            .collect();
        assert_eq!(
            runtime,
            [&(OsStr::new("XDG_RUNTIME_DIR"), Some(locks.as_os_str()))]
        );
        assert!(cargo.is_dir() && locks.is_dir());
    }

    /// Whether agent runs can be confined here, as `executor::gate`'s tests
    /// ask: skipped with a message where they cannot, unless
    /// `OWLSHIFT_REQUIRE_CONFINEMENT` is set.
    #[cfg(unix)]
    fn sandbox_or_skip() -> bool {
        match sandbox::available() {
            Ok(()) => true,
            Err(error) => {
                assert!(
                    std::env::var_os("OWLSHIFT_REQUIRE_CONFINEMENT").is_none(),
                    "confinement is required here, but: {error}"
                );
                eprintln!("skipped: agent runs cannot be confined here: {error}");
                false
            }
        }
    }

    /// OWL-68's acceptance, with the real sandbox: a confined command, as the
    /// gate is spawned, reads a tool chain a declared variable names through
    /// sdkman's `current` link, and reads nothing in a declared folder that
    /// holds a credential folder or lies in one.
    #[cfg(unix)]
    #[test]
    fn a_confined_command_reads_a_declared_tool_chain_and_no_credential_folder() {
        use std::os::unix::fs::symlink;
        if !sandbox_or_skip() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("home");
        let worktree = base.path().join("worktree");
        let java = home.join(".sdkman/candidates/java");
        let config = home.join(".config");
        let cloud_bin = home.join(".aws/bin");
        for dir in [
            &java.join("17/bin"),
            &config.join("tool"),
            &cloud_bin,
            &worktree,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        symlink(java.join("17"), java.join("current")).unwrap();
        std::fs::write(java.join("17/bin/java"), "JDK_owl68\n").unwrap();
        std::fs::write(config.join("tool/settings"), "FAKE_owl68\n").unwrap();
        std::fs::write(cloud_bin.join("tool"), "FAKE_owl68\n").unwrap();

        let declared = ["JAVA_HOME", "CONFIG_DIR", "CLOUD_BIN"];
        let parent = std::env::vars_os()
            .filter(|(name, _)| {
                let name = name.to_string_lossy();
                !["HOME", "TMPDIR", "XDG_CONFIG_HOME"].contains(&&*name)
                    && !declared.iter().any(|d| d.eq_ignore_ascii_case(&name))
            })
            .chain([
                ("HOME".into(), home.clone().into_os_string()),
                ("JAVA_HOME".into(), java.join("current").into_os_string()),
                ("CONFIG_DIR".into(), config.clone().into_os_string()),
                ("CLOUD_BIN".into(), cloud_bin.clone().into_os_string()),
            ]);
        let agent = AgentEnv::for_project(parent, &declared, &declared).unwrap();
        let run = RunPaths {
            workdir: worktree,
            ..RunPaths::default()
        };
        let cat = |file: &Path| {
            let mut inner = Command::new("/bin/cat");
            inner.arg(file);
            agent.confine(inner, &run).unwrap().output().unwrap()
        };

        let out = cat(&java.join("current/bin/java"));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"JDK_owl68\n");
        for file in [config.join("tool/settings"), cloud_bin.join("tool")] {
            let out = cat(&file);
            assert!(!out.status.success(), "{}: {out:?}", file.display());
            assert!(!String::from_utf8_lossy(&out.stdout).contains("FAKE_owl68"));
        }
    }

    /// The shipped binary never turns confinement off: the switch is
    /// compiled for tests alone, and the CLI's code never names it.
    #[test]
    fn the_cli_never_turns_confinement_off() {
        let cli = Path::new(env!("CARGO_MANIFEST_DIR")).join("../owlshift-cli/src");
        let mut stack = vec![cli];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        !text.contains("without_confinement"),
                        "{} names without_confinement",
                        path.display()
                    );
                }
            }
        }
    }

    /// Native Windows has no sandbox: a confined agent command is refused on
    /// both paths, the harness's and the gate's, before anything runs.
    #[cfg(windows)]
    #[test]
    fn a_confined_command_is_refused_on_native_windows() {
        let env = AgentEnv::new(std::env::vars_os()).unwrap();
        assert!(env.is_confined());
        let run = RunPaths {
            workdir: std::env::temp_dir(),
            ..RunPaths::default()
        };
        let harness = env.confine(Command::new("git"), &run).unwrap_err();
        assert_eq!(harness, SandboxError::Unsupported);
        let gate = env.confine_shell("echo hi", &run).unwrap_err();
        assert_eq!(gate, SandboxError::Unsupported);
    }

    #[test]
    fn findings_name_what_they_found_and_never_a_value() {
        let findings = [
            CredentialFinding::Variables(vec!["LINEAR_API_KEY".into()]),
            CredentialFinding::GitCredential {
                host: "github.com".into(),
            },
            CredentialFinding::GhLogin {
                host: "github.com".into(),
            },
            CredentialFinding::GitSetting {
                key: "remote.origin.url".into(),
            },
            CredentialFinding::LoginCopied {
                into: ".owlshift/run/result.json".into(),
            },
        ];
        let text: Vec<String> = findings.iter().map(ToString::to_string).collect();
        assert_eq!(
            text,
            [
                "credential variables would reach the agent: LINEAR_API_KEY",
                "git hands the agent a credential for https://github.com (a credential helper \
                 or an askpass program)",
                "gh hands the agent a login for github.com",
                "the git setting remote.origin.url carries a credential",
                ".owlshift/run/result.json holds the harness's login token, so the run's \
                 output is refused: revoke that token, then make a new one",
            ]
        );
    }
}
