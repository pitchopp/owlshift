//! The `owlshift` command-line interface, as a library: [`main_with`] is
//! the whole of the `owlshift` binary, which passes it the system keychain
//! (`src/main.rs`). Which keychain `do`, `continue` and `watch` open is chosen
//! when a binary is compiled, never at run time: no argument, variable or file
//! of the shipped binary reaches it. The test bench's `owlshift-cli-bench`
//! calls the same entry with a keychain held in memory, to run the web UI's
//! Restart child end to end (OWL-522).
//!
//! The key `owlshift self-update` trusts is chosen the same way: the shipped
//! binary passes [`RELEASE_KEY`], the bench a test key of its own (OWL-541).

mod cancel_cmd;
mod do_cmd;
mod forget_cmd;
mod gate_cmd;
mod init_cmd;
mod logs_cmd;
mod pause_cmd;
mod release_cmd;
mod self_update_cmd;
mod service_cmd;
mod status_cmd;
mod ui_cmd;
mod unquarantine_cmd;
mod why_cmd;

use std::io::{self, BufRead, IsTerminal, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use owlshift_adapters::forge::Repo;
use owlshift_contracts::format::{
    BRIEF_FORMAT, CLAIM_FORMAT, EVENT_FORMAT, FOOTER_FORMAT, QUESTIONS_FORMAT, RESULT_FORMAT,
    TICKET_STATE_FORMAT,
};
use owlshift_contracts::service::{BY_UI, BuildIdentity};
use owlshift_platform::keychain::{Keychain, KeychainError};
use owlshift_runner::config::{Effective, OWLSHIFT_VERSION};
use owlshift_runner::doctor;
use owlshift_runner::events::printable;
use owlshift_runner::system::HostSystem;
use owlshift_runner::watch::stop::CHECKED_STOP_BOUND;

/// Owlshift's release key, `minisign.pub` at the repository's root: the
/// public half of the key the release workflow signs `SHA256SUMS` with, and
/// the one key `owlshift self-update` trusts in the shipped binary.
pub const RELEASE_KEY: &str = include_str!("../../../minisign.pub");

/// Works a team's backlog with coding agents, and asks a human on the ticket
/// when a decision is theirs.
#[derive(Parser)]
#[command(name = "owlshift", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check whether this machine is ready: git, the harness CLIs and their
    /// logins, the agent runs' isolation and Claude Code token, the
    /// configuration files. Says why each problem matters and how to fix it.
    Doctor {
        /// Print the report as JSON, for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Read the configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Write a commented owlshift.toml for this repository, or keep the one
    /// it has, then store its tracker and forge secrets and the agent runs'
    /// Claude Code token `owlshift do` needs in the system keychain, keeping
    /// those already stored, and sign in to GitHub again when its token no
    /// longer works.
    Init(init_cmd::Args),
    /// Run one ticket to a verified pull request, in the foreground. Its
    /// questions are posted on the ticket.
    Do {
        /// The ticket, such as OWL-12.
        ticket: String,
    },
    /// Continue a ticket once its decider has answered on it: once their
    /// reply has been left unedited for 10 minutes, or ends with `go`, check
    /// the answers, then ask again what is missing or run on to a verified
    /// pull request. Restarts a parked ticket.
    #[command(group(clap::ArgGroup::new("served_mode").args(["step", "to_watch"])))]
    Continue {
        /// The ticket, such as OWL-12.
        ticket: String,
        /// Restart a parked ticket and return without running it:
        /// `owlshift watch` drives it from its next pass. On a ticket that
        /// is not parked, runs nothing and says what watch does with it.
        #[arg(long, conflicts_with = "step")]
        to_watch: bool,
        /// The step `owlshift watch --drain` runs in this process, as its
        /// envelope (OWL-399): watch's own, never typed.
        #[arg(long, hide = true, value_name = "ENVELOPE")]
        step: Option<String>,
        /// The step's served project, its watch's (OWL-434), or the served
        /// project of the web UI's Restart (OWL-473): watch's and the UI's
        /// own, never typed.
        #[arg(long, hide = true, requires = "served_mode", value_name = "OWNER/REPO")]
        served: Option<String>,
        /// The restart is the web UI's (OWL-473), which its `decision`
        /// event names: the UI's own, never typed.
        #[arg(
            long,
            hide = true,
            requires_all = ["to_watch", "served"],
            conflicts_with = "step"
        )]
        from_ui: bool,
    },
    /// Watch this project's tickets whose questions wait, in the foreground,
    /// and continue each one as `owlshift continue` would once its decider's
    /// reply counts; checked every minute. A first Ctrl-C ends it once the
    /// steps under way finish, a second (or SIGTERM) stops them and checks
    /// their runs, a third (or SIGQUIT) stops everything at once. It also resumes a
    /// ticket at Intake, Design, Design review, Build or Verify that an
    /// answered round (round > 0) left shown working or needing input, a
    /// refusal after the answer check included. A parked ticket, or one left
    /// at Build before any question round, still needs `owlshift continue`;
    /// `owlshift continue --to-watch` restarts a park and leaves it to watch.
    Watch {
        /// Also take admitted tickets in from the ready column, intake
        /// first, and dispatch them to Build one at a time.
        #[arg(long)]
        drain: bool,
        /// Watch this served project, found in the list of served projects
        /// rather than from the current directory, on the project file of
        /// its default branch (OWL-434): the service's own, never typed.
        #[arg(long, hide = true, requires = "drain", value_name = "OWNER/REPO")]
        served: Option<String>,
    },
    /// Start over what Owlshift keeps on a ticket between commands, when it
    /// has no room left or cannot be read: its asks and decisions go, their
    /// comments staying on the ticket; its round count and the refusals its
    /// next runs are told stay. Refused while another command works the
    /// project.
    Forget {
        /// The ticket, such as OWL-12.
        ticket: String,
    },
    /// Cancel a ticket's work: its step under way stops within 5 seconds,
    /// its runs stopped and checked, and the project's watch parks it, with
    /// a PARKED comment saying who canceled and why. `owlshift continue`
    /// restarts it from where it was stopped. Refused for a ticket parked
    /// already, one whose delivery ended, and one waiting in the ready
    /// column: removing its admission keeps it there.
    Cancel {
        /// The ticket, such as OWL-12.
        ticket: String,
        /// Why, said in the PARKED comment.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// Release a ticket's claim on the git remote, so that another runner can
    /// take it: on the machine that holds it at any time, its step under way
    /// stopped first; from another machine when the claim's operator is
    /// yours, or once it expired, by a person the project's `[people]`
    /// lists. Any other live claim is refused, with its holder and its
    /// expiry. A RELEASED comment on the ticket says who released it and how
    /// to have it worked again; its stage is left as it is.
    Release {
        /// The ticket, such as OWL-12.
        ticket: String,
        /// The served project the web UI's Release runs on (OWL-588): the
        /// UI's own, never typed.
        #[arg(long, hide = true, requires = "from_ui", value_name = "OWNER/REPO")]
        served: Option<String>,
        /// The release is the web UI's, which its comment and its event
        /// name: the UI's own, never typed.
        #[arg(long, hide = true, requires = "served")]
        from_ui: bool,
    },
    /// Run the project's gate once, as a Build's gate runs it: in a fresh
    /// worktree of origin's default branch, confined, with the variables
    /// the project declares and you allow. Prints each command's last lines,
    /// status and time, then removes the worktree. The gate is the project
    /// file's at that commit, or yours when it has none. Refused while
    /// another command works the project.
    Gate {
        /// Check this commit instead: a full commit id, or a branch of
        /// origin such as `origin/fix-gate`.
        #[arg(long, value_name = "COMMIT")]
        at: Option<String>,
    },
    /// Clear this project's quarantine: the marker a run whose isolation
    /// check did not pass leaves, which makes every command refuse the
    /// project. Shows what the marker says, then clears it once you type the
    /// project's name (owner/repo) at a terminal. The dedicated checkout and
    /// the worktrees stay as they are. Refused while another command works
    /// the project.
    Unquarantine,
    /// Say why this project's admitted tickets are not running: blockers,
    /// the ticket or pull request that holds what they would touch, the
    /// caps, a harness at its usage limit, the quarantine, and the people's
    /// tickets left out for want of zones; then the machine's run slots and
    /// the harnesses limited. With a ticket, its reasons over time. Read
    /// only, takes no lock, and works while `owlshift watch` runs.
    Why {
        /// Only this ticket, such as OWL-12, with its reasons over time.
        ticket: Option<String>,
    },
    /// Serve this project with the background service, and start the service
    /// for this login session when it does not run: it keeps one `owlshift
    /// watch --drain` per served project alive, without a terminal, each on
    /// the project file of its default branch. Its output goes to
    /// `service/daemon.log` in the data directory.
    Start {
        /// Also install the service to start at each login, as a user
        /// LaunchAgent (macOS) or a systemd user unit (Linux): `owlshift stop
        /// --at-login` or `owlshift uninstall` removes it.
        #[arg(long)]
        at_login: bool,
    },
    /// Stop the background service: each watch ends once its steps under way
    /// finish, then the service exits. With --forget, stop serving this
    /// project only.
    Stop {
        /// Stop serving the project of the current directory, the service
        /// going on with the others.
        #[arg(long)]
        forget: bool,
        /// Also remove the service installed at login, once the daemon has
        /// ended: this waits for the steps under way to finish.
        #[arg(long, conflicts_with = "forget")]
        at_login: bool,
    },
    /// Pause every project of this machine, or only OWNER/REPO: from each
    /// watch's next pass, no ticket is dispatched and no step starts, nor a
    /// merge on green; the steps under way finish, and answers, pull
    /// requests and stages are still read. The service keeps running.
    Pause {
        /// Pause only this project, such as acme/web.
        #[arg(value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// Why, shown by `owlshift status` and the digest.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// Lift the pause of every project of this machine, or of OWNER/REPO
    /// only: each watch goes on at its next pass.
    Resume {
        /// Lift only this project's pause, such as acme/web.
        #[arg(value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Say what the background service serves and does: the daemon, each
    /// served project's watch (running, restarting and why, paused and why,
    /// draining) and the file it runs on, the tickets waiting for a person,
    /// the steps under way, each harness's usage and reset, the latest
    /// digest. Read only, takes no lock.
    Status {
        /// Instead, what each ticket in flight or admitted waits on and
        /// behind whom: the holders with what waits behind each, the queues
        /// for a slot, the other waits.
        #[arg(long)]
        waits: bool,
        /// With --waits: print it as JSON (`schemas/status-waits.schema.json`).
        #[arg(long, requires = "waits")]
        json: bool,
        /// With --waits: only this project, such as acme/web, served or not.
        #[arg(value_name = "OWNER/REPO", requires = "waits")]
        repo: Option<String>,
    },
    /// Open the local web UI in your browser, logged in: checks that the
    /// daemon's web UI listens on 127.0.0.1 at `[ui] port` (18466 unless the
    /// personal file sets it), then opens a link with a one-time code, valid
    /// for a minute.
    Ui {
        /// Print the link instead of opening it.
        #[arg(long)]
        print: bool,
        /// Replace the web UI's token first, which ends every session.
        #[arg(long)]
        new_token: bool,
        /// The web UI itself, as the daemon's child, on the socket and with
        /// the run secret the daemon hands over.
        #[arg(
            long,
            hide = true,
            conflicts_with_all = ["print", "new_token"],
            requires_all = ["listener_fd", "run_secret_fd"]
        )]
        daemon: bool,
        /// With --daemon: the descriptor of the listening socket.
        #[arg(long, hide = true, value_name = "FD", requires = "daemon")]
        listener_fd: Option<i32>,
        /// With --daemon: the descriptor the run secret is read from.
        #[arg(long, hide = true, value_name = "FD", requires = "daemon")]
        run_secret_fd: Option<i32>,
    },
    /// Remove what Owlshift installed on this machine, as its install
    /// manifest lists it: the service at login and the keychain entries
    /// `owlshift init` stored. A daemon that runs is stopped first, its runs
    /// checked. Repositories, tickets and branches are never touched.
    Uninstall {
        /// Also remove the data directory (the dedicated clones, worktrees,
        /// run logs and events) and the personal file.
        #[arg(long)]
        purge: bool,
    },
    /// The background service itself, in the foreground: `owlshift start`
    /// runs it. One per data directory; a second exits at once. Ctrl-C ends
    /// it once its watches drained, a second (or SIGTERM) stops their steps
    /// checking their runs, a third stops everything now.
    Daemon {
        /// The daemon's lock, handed over on this descriptor by the daemon of
        /// an older binary at the same path (OWL-616): this daemon takes it
        /// over rather than taking the lock anew.
        #[arg(long, hide = true, value_name = "N")]
        lock_fd: Option<i32>,
    },
    /// Update an install made by hand, by install.sh or from an archive, to
    /// the latest release: its signature and checksum verified with the key
    /// built into this binary, then the binary replaced at its own path. An
    /// install by Homebrew or cargo is refused, with the command that
    /// updates it; an older release is never installed.
    SelfUpdate {
        /// Only say whether a newer release is published; change nothing.
        #[arg(long)]
        check: bool,
    },
    /// Print the events `owlshift do`, `continue`, `watch` and `forget`
    /// recorded, oldest first.
    Logs {
        /// Only this ticket's events.
        ticket: Option<String>,
        /// Only the last N events, after the ticket filter (at least 1).
        #[arg(long, value_name = "N")]
        last: Option<NonZeroUsize>,
        /// Keep printing new events as they are recorded, until Ctrl-C.
        #[arg(long, short)]
        follow: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print the effective configuration and the file each value comes from.
    Show,
}

/// This binary's build (OWL-462), as its build script described it.
pub(crate) fn own_build() -> BuildIdentity {
    BuildIdentity::from_build(
        env!("OWLSHIFT_BUILD_COMMIT"),
        env!("OWLSHIFT_BUILD_DIRTY"),
        env!("OWLSHIFT_BUILD_AT"),
        env!("OWLSHIFT_BUILD_SOURCE"),
    )
}

/// `--version`: the binary's version, its build (OWL-462), then the version
/// of every format it reads and writes.
fn long_version() -> String {
    format!(
        "{OWLSHIFT_VERSION}\nbuild: {}\nformats: brief {BRIEF_FORMAT}, result {RESULT_FORMAT}, \
         event {EVENT_FORMAT}, claim {CLAIM_FORMAT}, ticket state {TICKET_STATE_FORMAT}, \
         ticket questions {QUESTIONS_FORMAT}, comment footer {FOOTER_FORMAT}",
        own_build()
    )
}

/// The `owlshift` binary, `do`, `continue` and `watch` opening their
/// credentials with `open_keychain`: `Keychain::system` in the shipped binary.
/// Every other command that reads the keychain opens the system's.
/// `self-update` trusts `release_key` alone: [`RELEASE_KEY`] in the shipped
/// binary.
pub fn main_with(
    open_keychain: fn() -> Result<Keychain, KeychainError>,
    release_key: &'static str,
) -> ExitCode {
    // Before any probe or run starts: on Unix each runs in a process group of
    // its own, out of reach of the terminal's Ctrl-C, and on Windows one that
    // ignores Ctrl-C would outlive Owlshift, so Owlshift stops them itself.
    if let Err(error) = owlshift_platform::process::stop_trees_on_signal() {
        eprintln!("owlshift: cannot watch for Ctrl-C, a running probe would outlive it: {error}");
    }
    // And when Owlshift is killed outright, a crash included, which runs no
    // handler: a sentinel process stops them. First, before any other thread
    // starts a process.
    #[cfg(unix)]
    if let Err(error) = owlshift_platform::process::stop_trees_when_killed() {
        eprintln!(
            "owlshift: I cannot start my sentinel, a running probe would outlive a hard kill: {error}"
        );
    }
    let matches = Cli::command().long_version(long_version()).get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    // `owlshift watch` and the steps it runs in children stop by degrees
    // (OWL-161), as soon as the command is known: a step's child before it
    // takes its run slot or writes anything.
    if let Some(bound) = by_degrees(&cli.command)
        && let Err(error) = owlshift_platform::process::stop_by_degrees(bound)
    {
        eprintln!("owlshift: cannot stop by degrees, a signal stops everything at once: {error}");
    }

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("owlshift: cannot read the current directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let system = HostSystem;
    let config = Effective::load(
        &system,
        &cwd,
        owlshift_platform::paths::personal_config_file(),
    );

    let served = match &cli.command {
        Command::Watch {
            served: Some(repo), ..
        }
        | Command::Continue {
            served: Some(repo), ..
        }
        | Command::Release {
            served: Some(repo), ..
        } => match Repo::parse(repo) {
            Ok(repo) => Some(repo),
            Err(error) => return fail(&format!("--served: {error}")),
        },
        _ => None,
    };
    let served = served.as_ref();

    match cli.command {
        Command::Doctor { json } => {
            // A newer binary hands an older daemon over (OWL-436) before the
            // report, whose service line then tells the drain; standard
            // error keeps `--json` clean.
            if let Ok(data) = data_dir()
                && let Some(line) = service_cmd::hand_over(&data, "owlshift doctor")
            {
                eprintln!("{}", printable(&line));
            }
            let report = doctor::run(&system, &config, &own_build());
            if json {
                println!("{:#}", report.to_json());
            } else {
                print!("{}", report.render(&doctor::render::Style::for_stdout()));
            }
            exit_code(report.ready())
        }
        Command::Config(ConfigCommand::Show) => {
            print!("{config}");
            exit_code(config.is_valid())
        }
        Command::Init(args) => init_cmd::run(&args, &config),
        Command::Do { ticket } => do_cmd::run(
            &system,
            &config,
            do_cmd::Mode::Do(&ticket),
            None,
            open_keychain,
        ),
        Command::Continue {
            ticket,
            step: None,
            to_watch: false,
            ..
        } => do_cmd::run(
            &system,
            &config,
            do_cmd::Mode::Continue(&ticket),
            None,
            open_keychain,
        ),
        Command::Continue {
            ticket,
            step: None,
            to_watch: true,
            from_ui,
            ..
        } => do_cmd::run(
            &system,
            &config,
            do_cmd::Mode::ToWatch(&ticket, from_ui.then_some(BY_UI)),
            served,
            open_keychain,
        ),
        Command::Continue {
            ticket,
            step: Some(envelope),
            ..
        } => do_cmd::run(
            &system,
            &config,
            do_cmd::Mode::Step(&ticket, &envelope),
            served,
            open_keychain,
        ),
        Command::Watch { drain: false, .. } => {
            do_cmd::run(&system, &config, do_cmd::Mode::Watch, None, open_keychain)
        }
        Command::Watch { drain: true, .. } => {
            do_cmd::run(&system, &config, do_cmd::Mode::Drain, served, open_keychain)
        }
        Command::Forget { ticket } => forget_cmd::run(&config, &ticket),
        Command::Cancel { ticket, reason } => cancel_cmd::run(&config, &ticket, reason.as_deref()),
        Command::Release {
            ticket, from_ui, ..
        } => release_cmd::run(&config, &ticket, served, from_ui, open_keychain),
        Command::Gate { at } => gate_cmd::run(&system, &config, at.as_deref()),
        Command::Unquarantine => unquarantine_cmd::run(&config),
        Command::Why { ticket } => why_cmd::run(&config, ticket.as_deref()),
        Command::Start { at_login } => service_cmd::start(&config, at_login),
        Command::Stop { forget, at_login } => service_cmd::stop(&config, forget, at_login),
        Command::Pause { repo, reason } => pause_cmd::pause(repo.as_deref(), reason.as_deref()),
        Command::Resume { repo } => pause_cmd::resume(repo.as_deref()),
        Command::Status { waits, json, repo } => {
            if waits {
                status_cmd::waits(&config, repo.as_deref(), json)
            } else {
                status_cmd::run(&config)
            }
        }
        Command::Ui {
            daemon: true,
            listener_fd: Some(listener_fd),
            run_secret_fd: Some(run_secret_fd),
            ..
        } => ui_cmd::run_daemon(listener_fd, run_secret_fd),
        Command::Ui {
            print, new_token, ..
        } => ui_cmd::run(&config, print, new_token),
        Command::Uninstall { purge } => service_cmd::uninstall(purge),
        Command::Daemon { lock_fd } => service_cmd::daemon(&system, &config, lock_fd),
        Command::SelfUpdate { check } => self_update_cmd::run(check, release_key),
        Command::Logs {
            ticket,
            last,
            follow,
        } => logs_cmd::run(ticket.as_deref(), last, follow),
    }
}

/// Whether `command` stops by degrees, and with which bound after a checked
/// stop (OWL-161, architecture section 5, "Three ways to stop"): `owlshift
/// watch`, stopped now [`CHECKED_STOP_BOUND`] after it; a step's child, with
/// no bound of its own, its watch's applying; the daemon likewise, each of
/// its watches carrying the bound (OWL-435). `None`: every signal stops the
/// command at once.
fn by_degrees(command: &Command) -> Option<Option<Duration>> {
    match command {
        Command::Watch { .. } => Some(Some(CHECKED_STOP_BOUND)),
        Command::Continue { step: Some(_), .. } | Command::Daemon { .. } => Some(None),
        _ => None,
    }
}

/// The data directory, where the event log and each project's files live.
fn data_dir() -> Result<PathBuf, String> {
    owlshift_platform::paths::data_dir().ok_or_else(|| {
        "this system has no data directory: set OWLSHIFT_DATA_DIR to an absolute path".to_owned()
    })
}

/// Prints `message` on standard error, safe for a terminal, and fails.
fn fail(message: &str) -> ExitCode {
    eprintln!("owlshift: {}", printable(message));
    ExitCode::FAILURE
}

fn exit_code(success: bool) -> ExitCode {
    if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Shows `prompt`, safe for a terminal, and reads one line of standard
/// input.
fn ask(prompt: &str) -> io::Result<String> {
    let mut stdout = io::stdout();
    write!(stdout, "{}", printable(prompt))?;
    stdout.flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line)
}

/// Asks the yes-or-no question `prompt`, whose answer is no unless typed:
/// `None` off a terminal, where nothing is asked (standard input or output
/// is not one: a piped input cannot answer, and a redirected output would
/// hide the question).
fn confirm(prompt: &str) -> Option<bool> {
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    confirm_with(terminal, prompt, &mut ask)
}

/// [`confirm`] with `terminal` and the asking given: yes for `y` or `yes`
/// in any case, no for anything else, an unread line included.
fn confirm_with(
    terminal: bool,
    prompt: &str,
    ask: &mut dyn FnMut(&str) -> io::Result<String>,
) -> Option<bool> {
    if !terminal {
        return None;
    }
    let answer = ask(prompt).unwrap_or_default();
    let answer = answer.trim();
    Some(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

#[cfg(test)]
mod cli_reference;

#[cfg(test)]
mod doc_commands;

#[cfg(test)]
mod site_page;

#[cfg(test)]
mod tests {
    use super::*;

    /// OWL-597: off a terminal nothing is asked; at one, only `y` or `yes`
    /// is a yes, and an unread answer a no.
    #[test]
    fn a_question_is_asked_at_a_terminal_and_answered_yes_only_by_yes() {
        let answer = |reply: &'static str| {
            move |prompt: &str| -> io::Result<String> {
                assert_eq!(prompt, "Add? [y/N] ");
                if reply == "unreadable" {
                    Err(io::Error::other("closed"))
                } else {
                    Ok(reply.to_owned())
                }
            }
        };
        let mut asked = false;
        let mut ask = |_: &str| -> io::Result<String> {
            asked = true;
            Ok("y\n".to_owned())
        };
        assert_eq!(confirm_with(false, "Add? [y/N] ", &mut ask), None);
        assert!(!asked);
        for (reply, yes) in [
            ("y\n", true),
            (" YES \n", true),
            ("\n", false),
            ("no\n", false),
            ("unreadable", false),
        ] {
            assert_eq!(
                confirm_with(true, "Add? [y/N] ", &mut answer(reply)),
                Some(yes),
                "{reply:?}"
            );
        }
    }

    /// OWL-522: the shipped binary opens the system keychain, and nothing in
    /// this crate holds another or depends on the test bench, which does.
    #[test]
    fn the_shipped_binary_opens_the_system_keychain_only() {
        let main = include_str!("main.rs");
        assert!(
            main.contains("owlshift_cli::main_with(Keychain::system, owlshift_cli::RELEASE_KEY)"),
            "{main}"
        );
        assert!(!main.contains("env::var"), "{main}");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(!manifest.contains("owlshift-testkit"), "{manifest}");
        assert!(!manifest.contains("[features]"), "{manifest}");
        let mut dirs = vec![root.join("src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    // The code a build ships: what precedes the file's tests.
                    let shipped = ["\n#[cfg(test)]", "\n#[cfg(all(test"]
                        .iter()
                        .filter_map(|tests| text.find(tests))
                        .min()
                        .map_or(text.as_str(), |at| &text[..at]);
                    assert!(
                        !shipped.contains("Keychain::in_memory"),
                        "{}",
                        path.display()
                    );
                }
            }
        }
    }

    /// OWL-541: the key the shipped binary trusts is `minisign.pub`, the
    /// release workflow's, and reads as a minisign public key.
    #[test]
    fn the_shipped_binary_trusts_the_release_key() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let key = std::fs::read_to_string(root.join("minisign.pub")).unwrap();
        assert_eq!(RELEASE_KEY, key);
        assert!(RELEASE_KEY.lines().nth(1).unwrap().starts_with("RW"));
        minisign_verify::PublicKey::decode(RELEASE_KEY).unwrap();
    }

    /// OWL-161: `watch`, served or not, stops by degrees with the checked
    /// stop's bound, a step's child by degrees with none; every other
    /// command, a typed `continue` included, keeps stopping at once.
    #[test]
    fn only_watch_and_its_steps_stop_by_degrees() {
        let of = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["owlshift"], args].concat()).unwrap();
            by_degrees(&cli.command)
        };
        let watch = Some(Some(CHECKED_STOP_BOUND));
        assert_eq!(of(&["watch"]), watch);
        assert_eq!(of(&["watch", "--drain"]), watch);
        assert_eq!(of(&["watch", "--drain", "--served", "o/r"]), watch);
        assert_eq!(of(&["continue", "OWL-1", "--step", "{}"]), Some(None));
        // OWL-435: the daemon with no bound of its own, its watches'.
        assert_eq!(of(&["daemon"]), Some(None));
        for args in [
            &["start"][..],
            &["start", "--at-login"],
            &["stop"],
            &["stop", "--forget"],
            &["stop", "--at-login"],
            &["uninstall"],
            &["uninstall", "--purge"],
            &["do", "OWL-1"][..],
            &["continue", "OWL-1"],
            &["continue", "OWL-1", "--to-watch"],
            &["doctor"],
            &["gate"],
            &["forget", "OWL-1"],
            &["unquarantine"],
            // OWL-438.
            &["pause"],
            &["pause", "acme/web", "--reason", "lunch"],
            &["resume"],
            &["resume", "acme/web"],
            &["status"],
            // OWL-459.
            &["status", "--waits"],
            &["status", "--waits", "--json", "acme/web"],
            // OWL-588.
            &["release", "OWL-1"],
            &["release", "OWL-1", "--served", "o/r", "--from-ui"],
            // OWL-474.
            &["cancel", "OWL-1"],
            &[
                "cancel",
                "OWL-1",
                "--reason",
                "it rewrites the wrong module",
            ],
            // OWL-467.
            &["ui"],
            &["ui", "--print"],
            &["ui", "--new-token"],
            &[
                "ui",
                "--daemon",
                "--listener-fd",
                "3",
                "--run-secret-fd",
                "4",
            ],
        ] {
            assert_eq!(of(args), None, "{args:?}");
        }
        // OWL-459: --json and a project only with --waits.
        assert!(Cli::try_parse_from(["owlshift", "status", "--json"]).is_err());
        assert!(Cli::try_parse_from(["owlshift", "status", "acme/web"]).is_err());
        // OWL-467: the UI's own form needs both descriptors, and takes
        // neither --print nor --new-token; the descriptors need it.
        for args in [
            &["ui", "--daemon"][..],
            &["ui", "--daemon", "--listener-fd", "3"],
            &[
                "ui",
                "--daemon",
                "--listener-fd",
                "3",
                "--run-secret-fd",
                "4",
                "--print",
            ],
            &["ui", "--listener-fd", "3"],
        ] {
            assert!(
                Cli::try_parse_from([&["owlshift"], args].concat()).is_err(),
                "{args:?}"
            );
        }
        // OWL-588: the web UI's Release names its served project and itself,
        // both or neither.
        for args in [
            &["release", "OWL-1", "--served", "o/r"][..],
            &["release", "OWL-1", "--from-ui"],
            &["release"],
        ] {
            assert!(
                Cli::try_parse_from([&["owlshift"], args].concat()).is_err(),
                "{args:?}"
            );
        }
        // OWL-437: removing the service while forgetting one project is no
        // one command.
        assert!(Cli::try_parse_from(["owlshift", "stop", "--forget", "--at-login"]).is_err());
        // OWL-473: the web UI's Restart, on its served project, stops at
        // once as a typed `continue --to-watch` does.
        let from_ui = [
            "continue",
            "OWL-1",
            "--to-watch",
            "--served",
            "o/r",
            "--from-ui",
        ];
        assert_eq!(of(&from_ui), None);
        let cli = Cli::try_parse_from([&["owlshift"][..], &from_ui].concat()).unwrap();
        assert!(matches!(
            cli.command,
            Command::Continue {
                to_watch: true,
                from_ui: true,
                step: None,
                served: Some(ref served),
                ..
            } if served == "o/r"
        ));
        // `--served` goes with a step or `--to-watch` only, `--from-ui` with
        // both `--to-watch` and `--served`.
        for args in [
            &["continue", "OWL-1", "--served", "o/r"][..],
            &["continue", "OWL-1", "--to-watch", "--from-ui"],
            &["continue", "OWL-1", "--served", "o/r", "--from-ui"],
            &[
                "continue",
                "OWL-1",
                "--step",
                "{}",
                "--served",
                "o/r",
                "--from-ui",
            ],
            &["continue", "OWL-1", "--from-ui"],
        ] {
            assert!(
                Cli::try_parse_from([&["owlshift"], args].concat()).is_err(),
                "{args:?}"
            );
        }
        assert!(
            Cli::try_parse_from([
                "owlshift", "continue", "OWL-1", "--step", "{}", "--served", "o/r"
            ])
            .is_ok()
        );
    }
}
