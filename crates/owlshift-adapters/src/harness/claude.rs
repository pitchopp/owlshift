//! The Claude Code harness: one role run headless with `claude -p`, on the
//! user's own login.
//!
//! The work is split along the executor's boundary. [`command`] builds the
//! `claude` invocation for a [`Request`]; the executor spawns it, in a process
//! group or Job Object of its own, and hands its [`Root`] to [`drive`],
//! which sends the prompt, reads the `stream-json` output and returns a
//! [`Run`], never reaping the root. Stopping a run, timeouts, the reap and
//! the per-run log file stay with the executor: it stops a run by stopping
//! the root's process group, which ends [`drive`] too.
//!
//! This adapter sets no variable. The executor gives the child the agent
//! environment of `owlshift_core::agent_env`, which carries no tracker, forge
//! or cloud credential. The runner hands over the agent-run token (made with
//! `claude setup-token` and stored by `owlshift init`, architecture principle
//! 9) on an inherited descriptor named by [`LOGIN_TOKEN_FD_ENV`]: it is never
//! put in the environment, and it is never the user's own Claude Code login.
//! The runner also adds [`PEER_INBOX_ENV`].
//!
//! Every CLI behaviour relied on here was checked live and is recorded in
//! `docs/design/build-plan.md`, under checks C1 and C7 and the OWL-14
//! results: the flags, the permission mapping, the event shapes, and the
//! rule that `is_error` and the exit status decide, never `subtype`.
//!
//! A [`Run`] says how the harness process ended, not whether the role did its
//! job: the role's own answer is its `result.json`, which the executor
//! validates against `owlshift_contracts::result`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::Timestamp;
use serde_json::Value;

use owlshift_contracts::brief::{PermissionLevel, Permissions};
use owlshift_contracts::ids::RelativePath;
pub use owlshift_contracts::ids::SessionId;

use super::Root;
use super::stream::{self, Sink};
pub use super::stream::{EXIT_GRACE, LINE_CAP, STDERR_CAP};
pub use super::{ModelUsage, Usage};

/// The flags of check C1's guardrail finding, and of OWL-53: no settings file
/// and no MCP server but those passed explicitly.
///
/// `--setting-sources` with an empty value loads none of the user, project
/// and local settings files, so neither the user's hooks and plugins nor
/// the worktree's `.claude/settings.json` and
/// `.claude/settings.local.json` apply. The worktree is written by agents:
/// under `project,local`, a trusted worktree's allow rule, and even an
/// untrusted one's hook, let a read-only role run Bash and Write. The same
/// flag keeps Claude Code from loading the worktree's `CLAUDE.md`, rules,
/// skills, commands and agents; the brief carries the project's rules.
/// Claude Code's bundled skills are another matter ([`SKILL_ARGS`]).
/// `--settings` and managed settings still apply. Checked live (OWL-53,
/// recorded under check C1 in `docs/design/build-plan.md`).
///
/// The agent environment (`owlshift_core::agent_env`) covers what lies
/// outside Claude Code, and [`Run::mcp_servers`] lets the executor check that
/// no server was loaded.
const GUARDRAIL_ARGS: &[&str] = &["--setting-sources", "", "--strict-mcp-config"];

/// Switches off every skill and slash command, Claude Code's bundled ones
/// included. Under `GUARDRAIL_ARGS` alone, a confined run's `init` still
/// listed the CLI's own skills (`dataviz`, `schedule`, `update-config` and
/// others), offered the `Skill` tool, and a run asked to invoke `dataviz`
/// got the skill's text: an instruction Owlshift did not put in the brief.
/// With this flag `init` lists no skill and no slash command, and `Skill` is
/// not offered. Removing the `Skill` tool alone would leave the listing.
/// Checked live with Claude Code 2.1.302 (OWL-333, recorded under check C1
/// in `docs/design/build-plan.md`).
const SKILL_ARGS: &[&str] = &["--disable-slash-commands"];

/// Refuses what the user's other Claude Code sessions send to a run. Every
/// `claude -p` listens on a local socket, the `messaging_socket_path` of its
/// `init` event, and a message another session sends there with
/// `SendMessage` reaches the model as input. The `crossSessionInbound`
/// setting, given with `--settings`, refuses it, and a repository's settings
/// set to accept did not bring it back. Checked live (OWL-52, recorded under
/// check C1 in `docs/design/build-plan.md`).
const PEER_INBOX_ARGS: &[&str] = &["--settings", r#"{"crossSessionInbound":"refuse"}"#];

/// Switches the inbox itself off: with this variable, `claude -p` binds no
/// socket and its `init` names none, confined or not. The CLI reads it as
/// the override of a feature gate; it is not documented, so
/// `PEER_INBOX_ARGS` stays as the documented layer. This adapter cannot
/// set it, since the executor replaces the command's whole environment:
/// `AgentEnv::from_runner` does, for every agent the CLI launches. Checked
/// live (OWL-52 and OWL-65, recorded under check C1 in
/// `docs/design/build-plan.md`): under the macOS sandbox the inbox is shut
/// today only because `/tmp` is closed, and pointing `CLAUDE_CODE_TMPDIR`
/// at the run's own temporary folder reopens it without this variable.
/// Since OWL-100 the executor does point it there ([`TMPDIR_ENV`]), so this
/// variable is what keeps the socket unbound.
pub const PEER_INBOX_ENV: (&str, &str) = ("CLAUDE_CODE_HARBOR_KITE", "0");

/// The folder where Claude Code keeps its temporary files, a folder per
/// project in a `claude-<uid>` folder, by default under `/tmp`. The macOS
/// sandbox closes `/tmp`, and a confined `claude -p` whose user already has
/// a `/tmp/claude-<uid>`, made by their own sessions, exits at start-up with
/// "Error processing settings: EPERM". The executor sets it on the harness
/// command to a folder in the run's own temporary folder, which the CLI makes
/// itself. Not documented. Checked live with Claude Code 2.1.284 (OWL-100,
/// recorded under OWL-41 in `docs/design/build-plan.md`).
pub const TMPDIR_ENV: &str = "CLAUDE_CODE_TMPDIR";

/// The variable naming the descriptor through which a confined run logs in:
/// a pipe holding a long-lived token of the operator's subscription, made by
/// `claude setup-token`, then a newline. With a token, the Keychain closed
/// and [`CONFIG_DIR_ENV`] naming an empty folder, `claude -p` completed on
/// the subscription (`apiKeySource: "none"`); `claude auth status` then says
/// `authMethod: "oauth_token"` without checking the token (OWL-94, then
/// through `CLAUDE_CODE_OAUTH_TOKEN`). Claude Code reads the pipe at start-up
/// and drops this variable, so its tools find the pipe drained; unlike
/// `CLAUDE_CODE_OAUTH_TOKEN`, the token is in no process's exec block, which
/// a confined shell can read. Checked live with a made-up token and Claude
/// Code 2.1.284 (OWL-96, recorded under OWL-41 in `docs/design/build-plan.md`).
/// The runner sets it on the harness command alone.
/// `CLAUDE_CODE_OAUTH_TOKEN` stays on the credential floor: no process of a
/// run is given it.
pub const LOGIN_TOKEN_FD_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR";

/// The folder where Claude Code keeps its configuration and its session
/// files. A confined run gets a fresh, empty one, so it finds no login but
/// the token of [`LOGIN_TOKEN_FD_ENV`].
pub const CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";

/// The tools removed from every run because a call can act outside the run's
/// worktree and budget. Checked live with Claude Code 2.1.283 (OWL-42 and
/// OWL-46, recorded under check C1 in `docs/design/build-plan.md`): each is
/// offered under both permission modes, and none that was called asked
/// first, so only removing it keeps it out of reach.
///
/// - `RemoteTrigger` lists, creates and runs cloud agents on the user's
///   claude.ai account.
/// - `PushNotification` notifies the user's terminal and, with Remote
///   Control connected, their phone.
/// - `DesignSync` reads and writes the user's claude.ai/design projects.
/// - `Workflow` runs subagents in the background, and the CLI carries a path
///   that launches a workflow in a cloud session; not run, so denied by
///   default.
/// - `CronCreate` can persist a job to `.claude/scheduled_tasks.json`, a
///   schedule meant to outlive the run; `CronDelete` and `CronList` act on
///   the same jobs.
/// - `SendMessage` messages, and `ListAgents` lists, the user's other Claude
///   sessions on this machine, in the cloud and over Remote Control.
/// - `EnterWorktree` creates a worktree and branch under the main checkout's
///   `.claude/worktrees/` and moves the session there; `ExitWorktree` leaves
///   or removes it.
/// - `Agent` (listed as `Task` in the `init` event) creates such a worktree
///   with `isolation: "worktree"` and launches a cloud agent with `"remote"`;
///   the second was not tried.
///
/// `Monitor` and `ScheduleWakeup` stay: a monitor has Bash's permission and
/// lives in the run's process tree, and a wakeup dies with the process.
const BEYOND_RUN_TOOLS: &[&str] = &[
    "RemoteTrigger",
    "PushNotification",
    "DesignSync",
    "Workflow",
    "CronCreate",
    "CronDelete",
    "CronList",
    "SendMessage",
    "ListAgents",
    "EnterWorktree",
    "ExitWorktree",
    "Agent",
];

/// The web tools: removed from a run that has no network access, and
/// allowed by name to a read-only run that has it, since `dontAsk` denies a
/// call to one that is offered but not allowed. Checked live with Claude
/// Code 2.1.302 on 2026-10-22 (OWL-415, recorded under the adapter's
/// "Permissions" in `docs/design/build-plan.md`). A run that writes the
/// worktree, a Build's since OWL-618, needs no such rule: under
/// `bypassPermissions` an offered WebFetch went through, checked live with
/// 2.1.302 and 2.1.318 on 2026-11-21 (`docs/design/records/OWL-618.md`).
const NETWORK_TOOLS: &[&str] = &["WebFetch", "WebSearch"];

/// How hard the model thinks, as `claude --effort` names it: the contracts'
/// vocabulary, which intake's routing verdict uses too (OWL-245).
pub use owlshift_contracts::result::Effort;

/// One role run, as the executor asks for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// The directory the run works in: the ticket's worktree.
    pub workdir: PathBuf,
    /// A model alias or full name; `None` leaves the CLI's default.
    pub model: Option<String>,
    /// `None` leaves the CLI's default.
    pub effort: Option<Effort>,
    /// What the role may do, from its brief.
    pub permissions: Permissions,
    /// Where the role writes `result.json`, relative to `workdir`: the one
    /// file a read-only role may write.
    pub result_path: RelativePath,
    /// A JSON Schema for the final answer, returned in
    /// [`Run::structured_output`].
    pub json_schema: Option<String>,
    /// A dollar cap on this run, passed as `--max-budget-usd`: the personal
    /// file's `budget_usd`, a cap on each run of a harness, not on a day's
    /// total, whatever the billing. On a subscription the CLI counts the
    /// run's cost at list price.
    pub max_budget_usd: Option<f64>,
    /// A read-only run allowed Bash, beside its web tools when it has
    /// network, in place of its result's rule, which gives its result as its
    /// last message: the resolver's (OWL-344) and, since OWL-563, Design's,
    /// Design review's, Verify's and the arbiter's. Refused at the
    /// write-in-worktree level, which already allows every tool.
    pub bash: bool,
    /// The session the run starts or resumes (OWL-394); `None` keeps no
    /// session at all (`--no-session-persistence`).
    pub session: Option<Session>,
}

/// How a run's session is kept (OWL-394). Checked live with Claude Code
/// 2.1.302 (C18, recorded in `docs/design/build-plan.md`): a confined run
/// started with `--session-id` keeps its transcript in [`transcript_path`]
/// of its configuration folder, and a run given that file alone, in an
/// empty configuration folder, at the same place, goes on with
/// `--resume` under the same id, the guardrail flags holding. A resumed
/// session's final record gives `total_cost_usd` and `modelUsage` for the
/// whole session, the earlier runs included; its `usage`, `num_turns` and
/// `duration_ms` are its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Session {
    /// A new session under this id (`--session-id`).
    Start(SessionId),
    /// The session of this id, whose transcript the configuration folder
    /// holds (`--resume`).
    Resume(SessionId),
}

/// Where a session's transcript is, relative to the configuration folder,
/// when `config` holds it: `projects/<folder>/<id>.jsonl`, the folder named
/// after the run's working directory (C18). A folder or a file that is a
/// link is never followed, so a run cannot point the runner at a file
/// elsewhere. `Ok(None)` when no regular file of that name is there.
pub fn transcript_path(config: &Path, id: &SessionId) -> io::Result<Option<String>> {
    let projects = config.join("projects");
    let entries = match std::fs::symlink_metadata(&projects) {
        Ok(meta) if meta.is_dir() => std::fs::read_dir(&projects)?,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let name = format!("{id}.jsonl");
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let file = entry.path().join(&name);
        match std::fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() => {
                let folder = entry.file_name();
                return Ok(Some(format!(
                    "projects/{}/{name}",
                    folder.to_string_lossy()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Why a request cannot be turned into a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// The result path would not name one file in a permission rule.
    ResultPath(String),
    /// The request asks for something this adapter does not provide.
    Unsupported(&'static str),
    /// The budget is negative or not a number.
    Budget(String),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResultPath(path) => write!(
                f,
                "result path {path:?} cannot be used in a permission rule: use `/`-separated \
                 segments of ASCII letters, digits, `.`, `_` and `-`, with no `.` segment"
            ),
            Self::Unsupported(what) => write!(f, "the Claude Code harness does not provide {what}"),
            Self::Budget(budget) => write!(f, "budget {budget} is not a dollar amount"),
        }
    }
}

impl std::error::Error for CommandError {}

/// Builds the `claude -p` invocation of a request, ready to spawn: working
/// directory set, the three standard streams piped. The prompt is not on the
/// command line; [`drive`] writes it on standard input.
///
/// Permission levels map onto Claude Code's own mechanism, through
/// [`permission_mode`]:
///
/// - read-only: `--permission-mode dontAsk`, which denies every tool that
///   would ask (Bash, writes), plus one allow rule for the result file,
///   anchored at the working directory (`Edit(/<result path>)`). A `./`
///   rule is relative to the shell's current directory, which a Bash `cd`
///   moves: the result's write was then refused, and the same name below
///   allowed. Checked live with Claude Code 2.1.300 (OWL-323, recorded under
///   check C1 in `docs/design/build-plan.md`);
/// - read-only with [`Request::bash`]: `--permission-mode dontAsk` with one
///   allow rule, bare `Bash`, and no rule for a result file, which the run
///   gives as its last message. Every command is then allowed: what the run
///   reads and writes is bounded by the executor's read-only sandbox profile
///   (worktree and git folder read, never written), never by the CLI, and
///   the network stays open to Bash. Checked live with Claude Code 2.1.302
///   on macOS and Linux (OWL-344), then with 2.1.318 for a Design-shaped
///   run with network (OWL-563), recorded in `docs/design/build-plan.md`;
/// - write in worktree: `--permission-mode bypassPermissions`, so no tool
///   asks. What the run writes is bounded by the executor, never by the CLI:
///   the operating system's sandbox (`AgentEnv::confine`) keeps every write
///   in the worktree and the repository's git folder, never its hooks or
///   configuration, and the isolation check after the run catches any other
///   ref and the main checkout. `acceptEdits` refused the repository's
///   `.claude/` files as sensitive, with no one to approve, so a ticket whose
///   work included a rule file there could never finish. This presumes a
///   confined run: `AgentEnv::from_runner`, which every agent the CLI
///   launches gets, always confines. Checked live with Claude Code 2.1.302
///   (OWL-346, recorded under check C1 in `docs/design/build-plan.md`).
///
/// The tools that reach beyond the run are always removed and, without network
/// access, the web tools too, all in one `--disallowedTools` flag; Bash, when
/// allowed, can still reach the network. With network access, a read-only run
/// allows the web tools in its `--allowedTools` flag, beside its one rule:
/// `dontAsk` would deny them otherwise. A run that writes the worktree with
/// network access is offered them and needs no rule (OWL-618). No settings
/// file is read, so nothing in the worktree grants a permission or runs a
/// hook (`GUARDRAIL_ARGS`), and no skill, Claude Code's own included, reaches
/// the model (`SKILL_ARGS`). Messages from the user's other sessions are
/// refused on every launch (`PEER_INBOX_ARGS`). A run keeps no session unless
/// the request names one ([`Request::session`]); every flag above holds on a
/// resumed one too.
pub fn command(program: &Path, request: &Request) -> Result<Command, CommandError> {
    if request.permissions.browser {
        return Err(CommandError::Unsupported("a browser"));
    }
    let result_path = permission_rule_path(&request.result_path)?;
    if let Some(budget) = request.max_budget_usd
        && !(budget.is_finite() && budget >= 0.0)
    {
        return Err(CommandError::Budget(budget.to_string()));
    }

    let mut command = Command::new(program);
    command.args(["-p", "--output-format", "stream-json", "--verbose"]);
    if let Some(model) = &request.model {
        command.args(["--model", model]);
    }
    if let Some(effort) = request.effort {
        command.args(["--effort", effort.as_str()]);
    }
    let level = request.permissions.level;
    command.args(["--permission-mode", permission_mode(level)]);
    match (level, request.bash) {
        (PermissionLevel::ReadOnly, bash) => {
            let first = if bash {
                "Bash".to_owned()
            } else {
                format!("Edit(/{result_path})")
            };
            command.arg("--allowedTools").arg(first);
            // `dontAsk` denies a web tool that is not allowed, even one
            // that is offered (OWL-415, checked live with 2.1.302).
            if request.permissions.network {
                command.args(NETWORK_TOOLS);
            }
        }
        (PermissionLevel::WriteWorktree, false) => {}
        (PermissionLevel::WriteWorktree, true) => {
            return Err(CommandError::Unsupported(
                "a Bash flag at the write-in-worktree level, which allows every tool",
            ));
        }
    }
    command.args(["--permission-prompts", "none"]);
    command.arg("--disallowedTools").args(BEYOND_RUN_TOOLS);
    if !request.permissions.network {
        command.args(NETWORK_TOOLS);
    }
    if let Some(schema) = &request.json_schema {
        command.args(["--json-schema", schema]);
    }
    if let Some(budget) = request.max_budget_usd {
        command.arg("--max-budget-usd").arg(budget.to_string());
    }
    command.args(GUARDRAIL_ARGS);
    command.args(SKILL_ARGS);
    command.args(PEER_INBOX_ARGS);
    match &request.session {
        None => command.arg("--no-session-persistence"),
        Some(Session::Start(id)) => command.args(["--session-id", id.as_str()]),
        Some(Session::Resume(id)) => command.args(["--resume", id.as_str()]),
    };
    command
        .current_dir(&request.workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// A result path as it may appear in a permission rule, where `*`, `?`,
/// brackets and spaces would be patterns rather than one file, and a `.`
/// segment would name a directory.
fn permission_rule_path(path: &RelativePath) -> Result<&str, CommandError> {
    let path = path.as_str();
    let safe_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let safe = path
        .split('/')
        .all(|segment| segment != "." && segment.chars().all(safe_char));
    if safe {
        Ok(path)
    } else {
        Err(CommandError::ResultPath(path.to_owned()))
    }
}

/// The permission mode [`command`] asks for at `level`, as `claude
/// --permission-mode` names it and the `init` event reports it
/// ([`Run::permission_mode`]).
pub fn permission_mode(level: PermissionLevel) -> &'static str {
    match level {
        PermissionLevel::ReadOnly => "dontAsk",
        PermissionLevel::WriteWorktree => "bypassPermissions",
    }
}

/// What a finished run reported.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// The exit code; `None` when a signal ended the process.
    pub exit_code: Option<i32>,
    pub outcome: Outcome,
    /// Usage from the final record; `None` when the run left none, so an
    /// interrupted run's usage is unknown rather than zero.
    pub usage: Option<Usage>,
    /// The last rate-limit report of the stream.
    pub rate_limit: Option<RateLimit>,
    /// Every usage window the stream's rate-limit reports named, each as its
    /// latest report gave it, in the order first named (OWL-404).
    pub windows: Vec<UsageWindow>,
    /// The Claude Code version, to record with every run.
    pub harness_version: Option<String>,
    /// The main model, as the CLI resolved it.
    pub model: Option<String>,
    pub billing: Billing,
    /// The MCP servers the CLI listed in its `init` event, by name, whatever
    /// their status: a server that failed to start is listed too. C1's
    /// guardrail flags leave none; empty as well when no `init` came.
    pub mcp_servers: Vec<String>,
    /// The permission mode the CLI ran in, as the last `init` event reports
    /// it; `None` when no `init` came or it named none. A setting Owlshift
    /// does not pass can change it: under managed settings that disable
    /// bypass mode, a run asked for `bypassPermissions` reports `default`,
    /// and says so nowhere else (OWL-346).
    pub permission_mode: Option<String>,
    /// The tools the permission mode refused, one entry per refusal.
    pub permission_denials: Vec<String>,
    /// The final answer, when the request carried a JSON Schema.
    pub structured_output: Option<Value>,
    /// The session id the `init` event reports (OWL-394).
    pub session_id: Option<String>,
    /// The run's context at its end: the input tokens of its last request,
    /// uncached, read from the cache and written to it, from the last
    /// assistant message of the main thread that reports its usage (a
    /// subagent's, `parent_tool_use_id` set, is not the run's). What a cold
    /// resume writes to the cache again (OWL-394); `None` when no such
    /// message came.
    pub context_tokens: Option<u64>,
    /// Output lines that were not JSON objects.
    pub malformed_lines: usize,
    /// Output lines longer than [`LINE_CAP`], not parsed.
    pub oversized_lines: usize,
    /// Standard error, up to [`STDERR_CAP`] bytes.
    pub stderr: Vec<u8>,
}

/// How the harness process ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// The CLI finished without error: exit status 0 and a final record with
    /// `is_error: false`. The role's `result.json` still needs validating.
    Completed {
        /// The final message.
        text: String,
    },
    /// The subscription's usage limit stopped the run.
    UsageLimit {
        /// When the limit resets, if the CLI reported it in a rate-limit
        /// event; never read from the message text.
        resets_at: Option<Timestamp>,
        /// The window that is exhausted, such as `five_hour`.
        window: Option<String>,
    },
    Failed(Failure),
}

/// Why a run did not complete.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The output held no final record.
    NoResult,
    /// The final record has no `is_error` flag.
    MalformedResult,
    /// A signal ended the process before it reported anything conclusive.
    Signal,
    /// The prompt could not be written whole to the CLI.
    PromptNotDelivered,
    /// The CLI reported an error or exited with a non-zero status.
    Error {
        exit_code: Option<i32>,
        /// The HTTP status of the failed API call, such as 404.
        api_error_status: Option<u16>,
        /// The CLI's `terminal_reason`, such as `api_error`.
        terminal_reason: Option<String>,
        /// The error kind of the last failed assistant message, such as
        /// `model_not_found`.
        kind: Option<String>,
        /// The final message.
        message: Option<String>,
    },
}

/// A rate-limit report: the state of the subscription's usage windows.
#[derive(Clone, Debug, PartialEq)]
pub struct RateLimit {
    pub status: RateLimitStatus,
    /// The window the report is about, such as `five_hour`.
    pub window: Option<String>,
    pub resets_at: Option<Timestamp>,
    /// How much of the five-hour window is used, from 0 to 1.
    pub five_hour_utilization: Option<f64>,
    /// How much of the seven-day window is used, from 0 to 1.
    pub seven_day_utilization: Option<f64>,
}

/// One usage window of the subscription, as a rate-limit report gave it
/// (OWL-404, check (g)): every report names each window in
/// `rate_limit_info.unifiedWindows`, `five_hour` and `seven_day` so far.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    /// The window's name, such as `five_hour`.
    pub name: String,
    /// The share used, from 0 to 1 (`utilization`).
    pub share: f64,
    pub resets_at: Timestamp,
    /// When the report was read from the stream, not when the run ended.
    pub read_at: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimitStatus {
    Allowed,
    AllowedWarning,
    Rejected,
    Unknown,
}

/// Whether the run used an API key, from the CLI's `apiKeySource`.
///
/// Checked live with Claude Code 2.1.284 (OWL-120, recorded under OWL-22 in
/// `docs/design/build-plan.md`): the CLI reports `none` for a login, such as
/// the subscription token of agent runs, and also when a gateway
/// (`ANTHROPIC_BASE_URL`) or Bedrock, Vertex or Foundry routing is set, so
/// this does not tell which provider served the run: the agent environment
/// keeps those variables out. It names the key's source otherwise, whether
/// the key came from the environment or a settings file's `env`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Billing {
    /// `none`: no API key, the run logged in.
    Subscription,
    /// An API key, from the source the CLI names: `ANTHROPIC_API_KEY`,
    /// `apiKeyHelper`, or any other value but `none`, a value that is not a
    /// string included (kept as JSON text).
    ApiKey(String),
    /// Not reported: no `init` event, or one without `apiKeySource`.
    Unknown,
}

/// Sends the prompt to a root spawned from [`command`], reads its output to
/// the end and returns what it reported, never reaping the root.
///
/// Every byte of standard output reaches `on_line`, in order, one line at a
/// time (a line longer than [`LINE_CAP`] comes in several pieces), so the
/// executor can log the run as it goes.
///
/// It returns at most [`EXIT_GRACE`] after the root exits, even if a process
/// the root started still holds the output open. To stop a run, stop the
/// root's process group: the output then closes and this returns.
pub fn drive(root: &mut impl Root, prompt: &str, on_line: impl FnMut(&[u8])) -> io::Result<Run> {
    let mut transcript = Transcript::default();
    let driven = stream::drive(root, prompt, on_line, &mut transcript)?;
    let mut run = transcript.finish(driven.exit_code, driven.stderr);
    if !driven.prompt_delivered && matches!(run.outcome, Outcome::Completed { .. }) {
        run.outcome = Outcome::Failed(Failure::PromptNotDelivered);
    }
    Ok(run)
}

impl Sink for Transcript {
    fn line(&mut self, line: &[u8]) {
        self.feed(line);
    }

    fn oversized(&mut self) {
        self.oversized_lines += 1;
    }
}

/// Reads a `claude -p --output-format stream-json` output one line at a
/// time. [`drive`] uses it on a live child; contract tests replay recorded
/// output through it.
#[derive(Debug, Default)]
pub struct Transcript {
    harness_version: Option<String>,
    model: Option<String>,
    billing: Option<Billing>,
    mcp_servers: Vec<String>,
    permission_mode: Option<String>,
    rate_limit: Option<RateLimit>,
    windows: Vec<UsageWindow>,
    /// The latest rejection, cleared by a later report that allows again.
    rejection: Option<RateLimit>,
    /// An assistant message reported a rate limit, and no later report
    /// allowed again.
    limit_message: bool,
    error_kind: Option<String>,
    result: Option<FinalRecord>,
    session_id: Option<String>,
    context_tokens: Option<u64>,
    malformed_lines: usize,
    oversized_lines: usize,
}

/// The final `result` record.
#[derive(Debug)]
struct FinalRecord {
    is_error: Option<bool>,
    text: Option<String>,
    api_error_status: Option<u16>,
    terminal_reason: Option<String>,
    usage: Usage,
    denials: Vec<String>,
    structured_output: Option<Value>,
}

impl Transcript {
    /// Reads one output line, read now. Events of an unknown type are
    /// skipped; a line that is not a JSON object is counted.
    pub fn feed(&mut self, line: &[u8]) {
        self.feed_at(line, Timestamp::now());
    }

    /// [`Transcript::feed`] for a line read at `at`, the read time its usage
    /// windows are kept with.
    pub fn feed_at(&mut self, line: &[u8], at: Timestamp) {
        let event = match serde_json::from_slice::<Value>(line) {
            Ok(event) if event.is_object() => event,
            _ if line.iter().all(u8::is_ascii_whitespace) => return,
            _ => {
                self.malformed_lines += 1;
                return;
            }
        };
        match str_field(&event, "type") {
            Some("system") if str_field(&event, "subtype") == Some("init") => self.init(&event),
            Some("rate_limit_event") => self.rate_limit_event(&event, at),
            Some("assistant") => {
                if let Some(kind) = str_field(&event, "error") {
                    self.limit_message |= kind == "rate_limit";
                    self.error_kind = Some(kind.to_owned());
                }
                let usage = &event["message"]["usage"];
                if event["parent_tool_use_id"].is_null() && usage.is_object() {
                    self.context_tokens = Some(
                        count(usage, "input_tokens")
                            .saturating_add(count(usage, "cache_read_input_tokens"))
                            .saturating_add(count(usage, "cache_creation_input_tokens")),
                    );
                }
            }
            Some("result") => self.result = Some(final_record(&event)),
            _ => {}
        }
    }

    fn init(&mut self, event: &Value) {
        self.harness_version = str_field(event, "claude_code_version").map(str::to_owned);
        self.model = str_field(event, "model").map(str::to_owned);
        self.session_id = str_field(event, "session_id").map(str::to_owned);
        self.permission_mode = str_field(event, "permissionMode").map(str::to_owned);
        let billing = match event.get("apiKeySource") {
            None => Billing::Unknown,
            Some(Value::String(source)) if source == "none" => Billing::Subscription,
            Some(Value::String(source)) => Billing::ApiKey(source.clone()),
            Some(other) => Billing::ApiKey(other.to_string()),
        };
        // An API key once reported stays reported: a later `init` does not
        // clear it.
        if !matches!(self.billing, Some(Billing::ApiKey(_))) {
            self.billing = Some(billing);
        }
        // Live shape (OWL-22): `[{"name":…,"status":"failed","source":"dynamic"}]`.
        self.mcp_servers = event["mcp_servers"]
            .as_array()
            .map(|servers| {
                servers
                    .iter()
                    .map(|server| str_field(server, "name").unwrap_or("unnamed").to_owned())
                    .collect()
            })
            .unwrap_or_default();
    }

    fn rate_limit_event(&mut self, event: &Value, at: Timestamp) {
        let info = &event["rate_limit_info"];
        let windows = &info["unifiedWindows"];
        if let Some(named) = windows.as_object() {
            for (name, window) in named {
                self.window(name, window, at);
            }
        }
        let report = RateLimit {
            status: match str_field(info, "status") {
                Some("allowed") => RateLimitStatus::Allowed,
                Some("allowed_warning") => RateLimitStatus::AllowedWarning,
                Some("rejected") => RateLimitStatus::Rejected,
                _ => RateLimitStatus::Unknown,
            },
            window: str_field(info, "rateLimitType").map(str::to_owned),
            resets_at: info["resetsAt"]
                .as_i64()
                .and_then(|second| Timestamp::from_second(second).ok()),
            five_hour_utilization: windows["five_hour"]["utilization"].as_f64(),
            seven_day_utilization: windows["seven_day"]["utilization"].as_f64(),
        };
        match report.status {
            RateLimitStatus::Rejected => self.rejection = Some(report.clone()),
            RateLimitStatus::Allowed | RateLimitStatus::AllowedWarning => {
                self.rejection = None;
                self.limit_message = false;
            }
            RateLimitStatus::Unknown => {}
        }
        self.rate_limit = Some(report);
    }

    /// Keeps the report of window `name` read at `at`, unless the one kept
    /// resets later: within a run every report is read later than the last.
    fn window(&mut self, name: &str, window: &Value, at: Timestamp) {
        let share = window["utilization"]
            .as_f64()
            .filter(|share| share.is_finite());
        let resets_at = window["resetsAt"]
            .as_i64()
            .and_then(|second| Timestamp::from_second(second).ok());
        let (Some(share), Some(resets_at)) = (share, resets_at) else {
            return;
        };
        let report = UsageWindow {
            name: name.to_owned(),
            share,
            resets_at,
            read_at: at,
        };
        match self.windows.iter_mut().find(|kept| kept.name == name) {
            Some(kept) if kept.resets_at <= resets_at => *kept = report,
            Some(_) => {}
            None => self.windows.push(report),
        }
    }

    /// Classifies the run once the process has exited.
    ///
    /// A run completed only with exit status 0 and a final record saying
    /// `is_error: false`. Otherwise, a usage limit still in force at the end
    /// of the stream wins over the other failures; the CLI's `subtype` is
    /// never read (check C1).
    pub fn finish(self, exit_code: Option<i32>, stderr: Vec<u8>) -> Run {
        let completed = exit_code == Some(0)
            && self
                .result
                .as_ref()
                .is_some_and(|record| record.is_error == Some(false));
        let outcome = if completed {
            let text = self.result.as_ref().and_then(|r| r.text.clone());
            Outcome::Completed {
                text: text.unwrap_or_default(),
            }
        } else if self.rejection.is_some() || self.limit_message {
            let rejection = self.rejection.as_ref();
            Outcome::UsageLimit {
                resets_at: rejection.and_then(|r| r.resets_at),
                window: rejection.and_then(|r| r.window.clone()),
            }
        } else {
            Outcome::Failed(match &self.result {
                _ if exit_code.is_none() => Failure::Signal,
                None => Failure::NoResult,
                Some(record) if record.is_error.is_none() => Failure::MalformedResult,
                Some(record) => Failure::Error {
                    exit_code,
                    api_error_status: record.api_error_status,
                    terminal_reason: record.terminal_reason.clone(),
                    kind: self.error_kind.clone(),
                    message: record.text.clone(),
                },
            })
        };
        let (usage, permission_denials, structured_output) = match self.result {
            Some(record) => (Some(record.usage), record.denials, record.structured_output),
            None => (None, Vec::new(), None),
        };
        Run {
            exit_code,
            outcome,
            usage,
            rate_limit: self.rate_limit,
            windows: self.windows,
            harness_version: self.harness_version,
            model: self.model,
            billing: self.billing.unwrap_or(Billing::Unknown),
            mcp_servers: self.mcp_servers,
            permission_mode: self.permission_mode,
            permission_denials,
            structured_output,
            session_id: self.session_id,
            context_tokens: self.context_tokens,
            malformed_lines: self.malformed_lines,
            oversized_lines: self.oversized_lines,
            stderr,
        }
    }
}

/// Reads the final record field by field, so a change in the telemetry
/// fields never hides the outcome.
fn final_record(event: &Value) -> FinalRecord {
    let usage = &event["usage"];
    let models = event["modelUsage"]
        .as_object()
        .map(|models| {
            models
                .iter()
                .map(|(name, model)| {
                    let usage = ModelUsage {
                        input_tokens: count(model, "inputTokens"),
                        output_tokens: count(model, "outputTokens"),
                        cache_read_input_tokens: count(model, "cacheReadInputTokens"),
                        cache_creation_input_tokens: count(model, "cacheCreationInputTokens"),
                        cost_usd: model["costUSD"].as_f64(),
                    };
                    (name.clone(), usage)
                })
                .collect()
        })
        .unwrap_or_default();
    let denials = event["permission_denials"]
        .as_array()
        .map(|denials| {
            denials
                .iter()
                .map(|denial| {
                    str_field(denial, "tool_name")
                        .unwrap_or("unknown")
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default();
    FinalRecord {
        is_error: event["is_error"].as_bool(),
        text: str_field(event, "result").map(str::to_owned),
        api_error_status: event["api_error_status"]
            .as_u64()
            .and_then(|status| u16::try_from(status).ok()),
        terminal_reason: str_field(event, "terminal_reason").map(str::to_owned),
        usage: Usage {
            input_tokens: count(usage, "input_tokens"),
            output_tokens: count(usage, "output_tokens"),
            cache_read_input_tokens: count(usage, "cache_read_input_tokens"),
            cache_creation_input_tokens: count(usage, "cache_creation_input_tokens"),
            cost_usd: event["total_cost_usd"].as_f64(),
            duration_ms: event["duration_ms"].as_u64(),
            num_turns: event["num_turns"]
                .as_u64()
                .and_then(|turns| u32::try_from(turns).ok()),
            models,
        },
        denials,
        structured_output: Some(&event["structured_output"])
            .filter(|output| !output.is_null())
            .cloned(),
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// A token count; an absent counter in a present record counts as zero.
fn count(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn request(level: PermissionLevel) -> Request {
        Request {
            workdir: PathBuf::from("/work"),
            model: None,
            effort: None,
            permissions: Permissions {
                level,
                network: true,
                browser: false,
            },
            result_path: RelativePath::new(".owlshift/result.json").unwrap(),
            json_schema: None,
            max_budget_usd: None,
            bash: false,
            session: None,
        }
    }

    fn args(request: &Request) -> Vec<String> {
        let command = command(Path::new("claude"), request).unwrap();
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn joined(request: &Request) -> String {
        args(request).join(" ")
    }

    /// The removed tools as they appear on the command line; which tools
    /// belong there is pinned by the contract tests, not here.
    fn denied() -> String {
        BEYOND_RUN_TOOLS.join(" ")
    }

    /// The inbox flag as it appears on the command line; its value is pinned
    /// by the contract tests.
    fn inbox() -> String {
        PEER_INBOX_ARGS.join(" ")
    }

    /// The settings-source and MCP flags as they appear on the command line;
    /// their values are pinned by the contract tests.
    fn guardrail() -> String {
        GUARDRAIL_ARGS.join(" ")
    }

    /// The skills flag as it appears on the command line; that every launch
    /// carries it is pinned by the contract tests.
    fn skills() -> String {
        SKILL_ARGS.join(" ")
    }

    /// With network access, the web tools are allowed beside the result's
    /// rule, never denied (OWL-415); without it, denied and not allowed.
    #[test]
    fn a_read_only_run_may_write_only_its_result_file() {
        let mut request = request(PermissionLevel::ReadOnly);
        assert_eq!(
            joined(&request),
            format!(
                "-p --output-format stream-json --verbose \
                 --permission-mode dontAsk --allowedTools Edit(/.owlshift/result.json) \
                 WebFetch WebSearch --permission-prompts none --disallowedTools {} \
                 {} {} {} --no-session-persistence",
                denied(),
                guardrail(),
                skills(),
                inbox()
            )
        );
        request.permissions.network = false;
        assert_eq!(
            joined(&request),
            format!(
                "-p --output-format stream-json --verbose \
                 --permission-mode dontAsk --allowedTools Edit(/.owlshift/result.json) \
                 --permission-prompts none --disallowedTools {} WebFetch WebSearch \
                 {} {} {} --no-session-persistence",
                denied(),
                guardrail(),
                skills(),
                inbox()
            )
        );
        request.permissions.network = true;
        let command = command(Path::new("claude"), &request).unwrap();
        assert_eq!(command.get_current_dir(), Some(Path::new("/work")));
    }

    #[test]
    fn a_write_run_edits_the_worktree_and_runs_bash() {
        let mut request = request(PermissionLevel::WriteWorktree);
        request.model = Some("haiku".into());
        request.effort = Some(Effort::Xhigh);
        request.permissions.network = false;
        request.json_schema = Some(r#"{"type":"object"}"#.into());
        request.max_budget_usd = Some(2.5);
        assert_eq!(
            joined(&request),
            format!(
                "-p --output-format stream-json --verbose --model haiku --effort xhigh \
                 --permission-mode bypassPermissions \
                 --permission-prompts none --disallowedTools {} WebFetch WebSearch \
                 --json-schema {{\"type\":\"object\"}} --max-budget-usd 2.5 \
                 {} {} {} --no-session-persistence",
                denied(),
                guardrail(),
                skills(),
                inbox()
            )
        );
    }

    /// OWL-394: a run starts a session under the id it is given, resumes
    /// one, or keeps none, never two of these at once, and a resumed run
    /// keeps every guardrail flag of a run that keeps none.
    #[test]
    fn a_session_is_started_resumed_or_not_kept() {
        let id = SessionId::new("75744e41-7eac-4fdf-aeea-df03acb72bff").unwrap();
        let with = |session: Option<Session>| {
            let mut request = request(PermissionLevel::WriteWorktree);
            request.session = session;
            args(&request)
        };
        let none = with(None);
        let started = with(Some(Session::Start(id.clone())));
        let resumed = with(Some(Session::Resume(id.clone())));
        let flags = ["--no-session-persistence", "--session-id", "--resume"];
        let given = |args: &[String]| -> Vec<&str> {
            flags
                .into_iter()
                .filter(|flag| args.iter().any(|arg| arg == flag))
                .collect()
        };
        assert_eq!(given(&none), ["--no-session-persistence"]);
        assert_eq!(given(&started), ["--session-id"]);
        assert_eq!(given(&resumed), ["--resume"]);
        assert!(started.ends_with(&["--session-id".to_owned(), id.to_string()]));
        assert!(resumed.ends_with(&["--resume".to_owned(), id.to_string()]));
        // Everything before the session flags is the same command.
        assert_eq!(none[..none.len() - 1], resumed[..resumed.len() - 2]);
        let joined = resumed.join(" ");
        for kept in [guardrail(), skills(), inbox(), denied()] {
            assert!(joined.contains(&kept), "{kept} missing from {joined}");
        }
    }

    /// OWL-394: the session id comes from the `init` event, and the context
    /// from the last assistant message of the main thread that reports its
    /// usage, its uncached, cached and newly cached input added; a
    /// subagent's message is not the run's.
    #[test]
    fn the_session_and_the_context_are_read_from_the_stream() {
        let init = r#"{"type":"system","subtype":"init","session_id":"75744e41-7eac-4fdf-aeea-df03acb72bff","mcp_servers":[]}"#;
        let first = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"usage":{"input_tokens":6,"cache_read_input_tokens":63854,"cache_creation_input_tokens":10,"output_tokens":5}}}"#;
        let last = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"usage":{"input_tokens":2,"cache_read_input_tokens":100000,"cache_creation_input_tokens":18826,"output_tokens":740}}}"#;
        let subagent = r#"{"type":"assistant","parent_tool_use_id":"toolu_1","message":{"usage":{"input_tokens":1,"cache_read_input_tokens":5,"cache_creation_input_tokens":0}}}"#;
        let bare = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[]}}"#;
        let run = replay(&[init, first, last, subagent, bare, OK], Some(0));
        assert_eq!(
            run.session_id.as_deref(),
            Some("75744e41-7eac-4fdf-aeea-df03acb72bff")
        );
        assert_eq!(run.context_tokens, Some(118_828));
        let run = replay(&[OK], Some(0));
        assert_eq!((run.session_id, run.context_tokens), (None, None));
    }

    /// OWL-394: the transcript is found in the folder of the run's working
    /// directory under `projects`, through no link.
    #[test]
    fn a_transcript_is_found_through_no_link() {
        let id = SessionId::new("75744e41-7eac-4fdf-aeea-df03acb72bff").unwrap();
        let config = tempfile::tempdir().unwrap();
        assert_eq!(transcript_path(config.path(), &id).unwrap(), None);
        let folder = config.path().join("projects/-work-DEMO-1");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("other.jsonl"), "{}\n").unwrap();
        assert_eq!(transcript_path(config.path(), &id).unwrap(), None);
        std::fs::write(folder.join(format!("{id}.jsonl")), "{}\n").unwrap();
        assert_eq!(
            transcript_path(config.path(), &id).unwrap().as_deref(),
            Some(format!("projects/-work-DEMO-1/{id}.jsonl").as_str())
        );
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().unwrap();
            std::fs::write(elsewhere.path().join(format!("{id}.jsonl")), "secret\n").unwrap();
            // A linked folder, then a linked file, are never followed.
            let config = tempfile::tempdir().unwrap();
            std::fs::create_dir(config.path().join("projects")).unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), config.path().join("projects/-work"))
                .unwrap();
            assert_eq!(transcript_path(config.path(), &id).unwrap(), None);
            let config = tempfile::tempdir().unwrap();
            let folder = config.path().join("projects/-work");
            std::fs::create_dir_all(&folder).unwrap();
            std::os::unix::fs::symlink(
                elsewhere.path().join(format!("{id}.jsonl")),
                folder.join(format!("{id}.jsonl")),
            )
            .unwrap();
            assert_eq!(transcript_path(config.path(), &id).unwrap(), None);
        }
    }

    #[test]
    fn requests_the_adapter_cannot_honour_are_refused() {
        for path in ["result *.json", "out/./result.json", "a/[b].json", "."] {
            let mut request = request(PermissionLevel::ReadOnly);
            request.result_path = RelativePath::new(path).unwrap();
            let refused = command(Path::new("claude"), &request).unwrap_err();
            assert_eq!(refused, CommandError::ResultPath(path.into()), "{path}");
        }
        for budget in [-1.0, f64::NAN, f64::INFINITY] {
            let mut request = request(PermissionLevel::WriteWorktree);
            request.max_budget_usd = Some(budget);
            let refused = command(Path::new("claude"), &request).unwrap_err();
            assert!(matches!(refused, CommandError::Budget(_)), "{budget}");
        }
        let mut request = request(PermissionLevel::WriteWorktree);
        request.permissions.browser = true;
        assert!(matches!(
            command(Path::new("claude"), &request),
            Err(CommandError::Unsupported(_))
        ));
    }

    #[test]
    fn the_prompt_and_the_environment_are_left_alone() {
        let command = command(Path::new("claude"), &request(PermissionLevel::ReadOnly)).unwrap();
        assert_eq!(command.get_envs().count(), 0);
        assert!(!command.get_args().any(|arg| arg == OsStr::new("--bare")));
    }

    fn replay(lines: &[&str], exit_code: Option<i32>) -> Run {
        let mut transcript = Transcript::default();
        for line in lines {
            transcript.feed(line.as_bytes());
        }
        transcript.finish(exit_code, Vec::new())
    }

    const OK: &str =
        r#"{"type":"result","is_error":false,"result":"done","usage":{"output_tokens":3}}"#;
    const REJECTED: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1790613600,"rateLimitType":"seven_day"}}"#;
    const ALLOWED: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1790600000}}"#;
    const LIMIT_MESSAGE: &str = r#"{"type":"assistant","error":"rate_limit","message":{"content":[{"type":"text","text":"You've hit your limit · resets 2pm"}]}}"#;
    const FAILED: &str =
        r#"{"type":"result","is_error":true,"api_error_status":500,"result":"boom"}"#;

    #[test]
    fn a_limit_counts_only_while_in_force_and_only_when_the_run_did_not_complete() {
        // A run that completes despite a rejection is complete; the report stays visible.
        let run = replay(&[REJECTED, OK], Some(0));
        assert_eq!(
            run.outcome,
            Outcome::Completed {
                text: "done".into()
            }
        );
        assert_eq!(run.rate_limit.unwrap().status, RateLimitStatus::Rejected);

        // A rejection a later report lifted does not explain a later failure.
        let run = replay(&[REJECTED, ALLOWED, FAILED], Some(1));
        assert!(matches!(
            run.outcome,
            Outcome::Failed(Failure::Error {
                api_error_status: Some(500),
                ..
            })
        ));

        // The reset time comes from the rejection, never from the message or
        // an unrelated report.
        let run = replay(&[ALLOWED, REJECTED, FAILED], Some(1));
        assert_eq!(
            run.outcome,
            Outcome::UsageLimit {
                resets_at: Some(Timestamp::from_second(1790613600).unwrap()),
                window: Some("seven_day".into()),
            }
        );
        let run = replay(&[ALLOWED, LIMIT_MESSAGE], None);
        assert_eq!(
            run.outcome,
            Outcome::UsageLimit {
                resets_at: None,
                window: None
            }
        );
    }

    #[test]
    fn a_run_without_a_conclusive_final_record_failed() {
        let run = replay(&[], Some(0));
        assert_eq!(run.outcome, Outcome::Failed(Failure::NoResult));
        assert_eq!(run.usage, None);
        assert_eq!(run.billing, Billing::Unknown);

        let run = replay(&[OK], None);
        assert_eq!(run.outcome, Outcome::Failed(Failure::Signal));

        let run = replay(&[OK], Some(1));
        assert!(matches!(
            run.outcome,
            Outcome::Failed(Failure::Error {
                exit_code: Some(1),
                ..
            })
        ));

        let run = replay(&[r#"{"type":"result","result":"done"}"#], Some(0));
        assert_eq!(run.outcome, Outcome::Failed(Failure::MalformedResult));
    }

    #[test]
    fn noise_is_counted_and_skipped() {
        let run = replay(
            &[
                "running 1 test\n",
                "\n",
                r#"{"type":"future_event","x":1}"#,
                "[1,2]",
                // The last line of a stream may lack its newline.
                OK,
            ],
            Some(0),
        );
        assert_eq!(run.malformed_lines, 2);
        assert_eq!(
            run.outcome,
            Outcome::Completed {
                text: "done".into()
            }
        );
        assert_eq!(run.usage.unwrap().output_tokens, 3);
    }

    #[test]
    fn the_mcp_servers_of_the_init_event_are_reported() {
        // As in the recorded runs, made with C1's guardrail flags.
        let init = r#"{"type":"system","subtype":"init","mcp_servers":[],"apiKeySource":"none"}"#;
        assert!(replay(&[init, OK], Some(0)).mcp_servers.is_empty());
        // The shape of a live run given one server that failed to start
        // (OWL-22); a server without a name is still counted.
        let init = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"owlshift-probe","status":"failed","source":"dynamic"},{"status":"connected"}]}"#;
        assert_eq!(
            replay(&[init, OK], Some(0)).mcp_servers,
            ["owlshift-probe", "unnamed"]
        );
    }

    /// OWL-120: any reported source but `none` is an API key, and stays one
    /// whatever a later `init` says.
    #[test]
    fn an_api_key_source_is_reported_and_sticks() {
        let init = |source: &str| {
            format!(r#"{{"type":"system","subtype":"init","mcp_servers":[]{source}}}"#)
        };
        let billing = |sources: &[&str]| {
            let lines: Vec<String> = sources.iter().map(|source| init(source)).collect();
            let lines: Vec<&str> = lines.iter().map(String::as_str).chain([OK]).collect();
            replay(&lines, Some(0)).billing
        };
        let none = r#","apiKeySource":"none""#;
        let helper = r#","apiKeySource":"apiKeyHelper""#;
        assert_eq!(billing(&[none]), Billing::Subscription);
        assert_eq!(billing(&[""]), Billing::Unknown);
        assert_eq!(billing(&[helper]), Billing::ApiKey("apiKeyHelper".into()));
        assert_eq!(
            billing(&[r#","apiKeySource":null"#]),
            Billing::ApiKey("null".into())
        );
        assert_eq!(
            billing(&[helper, none, ""]),
            Billing::ApiKey("apiKeyHelper".into())
        );
        assert_eq!(
            billing(&[none, helper]),
            Billing::ApiKey("apiKeyHelper".into())
        );
    }
}
