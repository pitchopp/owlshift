//! `owlshift do TICKET`, `owlshift continue TICKET` and `owlshift watch`:
//! open what a run needs, in this order, and hand it to
//! `owlshift_runner::on_demand`, or to `owlshift_runner::watch`, which
//! continues the tickets whose questions wait until it is asked to stop
//! (OWL-161: by degrees, architecture section 5, "Three ways to stop"). What any of them
//! can refuse without a credential, a host where agent runs cannot be
//! confined included, is refused before the keychain is opened.
//!
//! `owlshift watch --drain` runs each step in a child, this binary with
//! `continue TICKET --step ENVELOPE` (OWL-399), which opens what a run needs
//! as `continue` does and hands the step to `owlshift_runner::step::child`.
//!
//! A served project's watch, `owlshift watch --drain --served OWNER/REPO`,
//! which the service starts without a working directory, and its steps run
//! on the project file kept from its default branch (OWL-434,
//! `owlshift_runner::served`), never on a working tree's.

use std::cell::OnceCell;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use owlshift_adapters::forge::Repo;
use owlshift_adapters::forge::github::GitHubForge;
use owlshift_adapters::notifier::Notifier;
use owlshift_adapters::tracker::{Capability, Tracker};
use owlshift_contracts::config::{PersonalConfig, ProjectConfig};
use owlshift_contracts::format::{Format, strip_role_front_matter};
use owlshift_contracts::ids::TicketId;
use owlshift_contracts::service::WatchRecord;
use owlshift_contracts::step::StepEnvelope;
use owlshift_contracts::{Harness, Role, Tier};
use owlshift_platform::awake::KeepAwake;
use owlshift_platform::keychain::{Keychain, KeychainError, Secret};
use owlshift_runner::agent_env::AgentEnv;
use owlshift_runner::claims::{self, ClaimIdentity};
use owlshift_runner::codex_machine::codex_critic;
use owlshift_runner::config::{Effective, FileState, OWLSHIFT_VERSION};
use owlshift_runner::daemon::UNSERVABLE_EXIT;
use owlshift_runner::events::{EventLog, EventSink, printable};
use owlshift_runner::executor::CodexHarness;
use owlshift_runner::executor::codex::user_login;
use owlshift_runner::executor::harness::{CLAUDE_AGENT_ACCOUNT, ClaudeHarness};
use owlshift_runner::notify::{self, DesktopNotifier};
use owlshift_runner::on_demand::{self, CodexReviewer, Delivered, OnDemand, Stop};
use owlshift_runner::operator::{self, Taking};
use owlshift_runner::project::{self, ProjectDirs};
use owlshift_runner::refusal::Refusal;
use owlshift_runner::roles::{
    ANSWER_CHECK_ROLE, ARBITER_ROLE, BUILD_ROLE, DESIGN_REVIEW_ROLE, DESIGN_ROLE, INTAKE_ROLE,
    REBASE_ROLE, RESOLVER_ROLE, VERIFY_ROLE,
};
use owlshift_runner::routing::{ClaudeRouter, CodexRouter, claude_model};
use owlshift_runner::secrets::{ForgeSecret, TrackerSecrets};
use owlshift_runner::served::{self, Between, Served, ServedLock};
use owlshift_runner::slots::MachineSlots;
use owlshift_runner::step::{self, Children};
use owlshift_runner::system::System;
use owlshift_runner::usage::UsageStore;
use owlshift_runner::watch::offline::{self, Backoff, Opened};
use owlshift_runner::watch::{POLL_INTERVAL, Watch, drain_refusal, presence};
use owlshift_runner::{forge, secrets, tracker};

use crate::{fail, own_build};

/// How long to wait between two reads of a pull request's head after a
/// push.
const HEAD_WAIT: Duration = Duration::from_secs(2);

/// Which command runs: `owlshift do` from Ready, `owlshift continue` from
/// where the ticket's ref left it, each on its ticket, or `owlshift watch`
/// over the project's tickets whose questions wait, also draining the ready
/// column with `--drain` (OWL-250); or a step of `--drain`'s, `owlshift
/// continue` with the step's envelope (OWL-399); or `owlshift continue
/// --to-watch`, which leaves its ticket to watch (OWL-420).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode<'a> {
    Do(&'a str),
    Continue(&'a str),
    /// The ticket, and who restarts it when not a person at a terminal:
    /// `ui` for the web UI's Restart (OWL-473).
    ToWatch(&'a str, Option<&'static str>),
    Watch,
    Drain,
    Step(&'a str, &'a str),
}

impl<'a> Mode<'a> {
    fn command(self) -> &'static str {
        match self {
            Mode::Do(_) => "`owlshift do`",
            Mode::Continue(_) | Mode::Step(..) => "`owlshift continue`",
            Mode::ToWatch(..) => "`owlshift continue --to-watch`",
            Mode::Watch => "`owlshift watch`",
            Mode::Drain => "`owlshift watch --drain`",
        }
    }

    /// The ticket a command names; `watch` names none.
    fn ticket(self) -> Option<&'a str> {
        match self {
            Mode::Do(ticket)
            | Mode::Continue(ticket)
            | Mode::ToWatch(ticket, _)
            | Mode::Step(ticket, _) => Some(ticket),
            Mode::Watch | Mode::Drain => None,
        }
    }
}

/// Runs `mode` on the project of the working directory, or, with `served`,
/// on that served project (OWL-434), the keychain opened by `open_keychain`
/// (OWL-522: the binary's own choice, the system's in `owlshift`).
pub fn run(
    system: &dyn System,
    config: &Effective,
    mode: Mode<'_>,
    served: Option<&Repo>,
    open_keychain: fn() -> Result<Keychain, KeychainError>,
) -> ExitCode {
    let ran = match served {
        None => crate::data_dir()
            .map_err(Refusal::from)
            .and_then(|data_dir| run_with(system, config, mode, open_keychain, None, &data_dir))
            .map(Ended::code),
        Some(repo) => run_served(system, config, mode, repo, open_keychain),
    };
    ran.unwrap_or_else(|refusal| {
        for line in refusal_lines(&refusal) {
            fail(&line);
        }
        refused_code(&refusal, mode, served.is_some())
    })
}

/// The lines `refusal` is said in, each printed after `owlshift: `: its
/// technical detail first, when it has one, then its message, last, which
/// the daemon keeps as the pause's reason (OWL-650).
fn refusal_lines(refusal: &Refusal) -> Vec<String> {
    refusal
        .detail
        .iter()
        .chain(std::iter::once(&refusal.message))
        .cloned()
        .collect()
}

/// The exit code of `refusal` (OWL-435): [`UNSERVABLE_EXIT`] for a served
/// watch that no restart mends, which the daemon reads to pause its project
/// rather than start the watch again; a failure otherwise.
fn refused_code(refusal: &Refusal, mode: Mode<'_>, served: bool) -> ExitCode {
    if served && mode == Mode::Drain && refusal.lasting() {
        ExitCode::from(UNSERVABLE_EXIT)
    } else {
        ExitCode::FAILURE
    }
}

/// Whether `mode`, on a served project when `served`, waits for the network
/// while its tracker and forge give no answer at all (OWL-479): a watch the
/// daemon starts alone; a person at a terminal, and a step's child, are told
/// at once.
fn waits_for_network(served: bool, mode: Mode<'_>) -> bool {
    served && mode == Mode::Drain
}

/// How [`run_with`] ended.
enum Ended {
    /// With this exit code.
    Code(ExitCode),
    /// A served watch whose default branch holds a newer project file,
    /// once its steps under way ended: started again on it (OWL-434).
    Reload,
}

impl Ended {
    fn code(self) -> ExitCode {
        match self {
            Self::Code(code) => code,
            Self::Reload => ExitCode::SUCCESS,
        }
    }
}

/// `mode` on the served project `repo`, located from the list of served
/// projects, never from the working directory, whose configuration
/// (`config`) gives only the personal file. A watch reads its project file
/// from the default branch first, and again before it starts on a newer
/// one; a step runs on the one its watch kept.
fn run_served(
    system: &dyn System,
    config: &Effective,
    mode: Mode<'_>,
    repo: &Repo,
    open_keychain: fn() -> Result<Keychain, KeychainError>,
) -> Result<ExitCode, Refusal> {
    let data_dir = crate::data_dir()?;
    let git = project::runner_git();
    let served = Served::locate(&git, &data_dir, repo)?;
    let personal = owlshift_platform::paths::personal_config_file();
    let accept = |text: &str| served::accept(repo, text, personal.clone());
    let desktop = notify::desktop_enabled(&config.personal)
        .then(|| DesktopNotifier::for_this_machine(system))
        .flatten();
    let desktop = desktop.as_ref().map(|d| d as &dyn Notifier);
    loop {
        if mode == Mode::Drain {
            let mut out = io::stdout();
            let mut sink = EventSink::new(repo.to_string(), EventLog::in_dir(&data_dir), &mut out);
            served::prepare(&git, &served, &accept, desktop, &mut sink)?;
        }
        let effective = served::effective(repo, &served.dirs, personal.clone())?;
        match run_with(
            system,
            &effective,
            mode,
            open_keychain,
            Some(&served),
            &data_dir,
        )? {
            Ended::Code(code) => return Ok(code),
            Ended::Reload => {}
        }
    }
}

/// [`run`], with the keychain opened by `open_keychain`, on the served
/// project `served` when there is one, Owlshift's data directory being
/// `data_dir`: a refusal before the run is returned, for the caller to
/// print, lasting unless it says otherwise (OWL-435).
fn run_with(
    system: &dyn System,
    config: &Effective,
    mode: Mode<'_>,
    open_keychain: fn() -> Result<Keychain, KeychainError>,
    served: Option<&Served>,
    data_dir: &Path,
) -> Result<Ended, Refusal> {
    let ticket = mode
        .ticket()
        .map(TicketId::new)
        .transpose()
        .map_err(|error| error.to_string())?;
    let envelope = match (mode, &ticket) {
        (Mode::Step(_, text), Some(ticket)) => Some(envelope_of(text, ticket)?),
        _ => None,
    };
    let (project_file, project) = loaded_project(config, mode.command())?;
    if mode == Mode::Drain
        && let Some(refusal) = drain_refusal(project)
    {
        return Err(refusal.into());
    }
    if let Some(ticket) = &ticket {
        on_demand::check_team(project, ticket)?;
    }
    let git = project::runner_git();
    // A served project's checkout only locates it (OWL-434): its project
    // file is the one kept from the default branch.
    let (root, remote_url, repo) = match served {
        Some(served) => (
            served.checkout.as_path(),
            served.remote_url.clone(),
            served.repo.clone(),
        ),
        None => {
            let root = project_file.parent().unwrap_or(project_file);
            let remote_url = project::origin_url(&git, root)?;
            let repo = on_demand::check_origin(&remote_url)?;
            (root, remote_url, repo)
        }
    };
    // A watch typed in a terminal shares its project's served lock for its
    // life, so it never runs on a project the background service serves,
    // and the service waits for it to end (OWL-435): first, needing no
    // credential, so a served project is said whatever the host.
    let _served_share = match (served, mode) {
        (None, Mode::Watch | Mode::Drain) => share_served_lock(data_dir, &repo)?,
        _ => None,
    };
    // OWL-98: a host where agent runs cannot be confined is refused before
    // the keychain is opened, so it never prompts for or loads a secret for
    // a run that cannot happen. `do`, `continue` and `watch` always confine
    // their agents (`AgentEnv::from_runner`); `OnDemand` checks again.
    system.sandbox().map_err(|error| error.to_string())?;
    // The machine's run slots every project's drain shares (OWL-409), in
    // Owlshift's data directory, which is the user's state directory the
    // design names. A step's child takes one before anything else, the
    // keychain included, and keeps it to its end; with none free, it writes
    // its "no slot" record and ends, its ticket untouched.
    let slots = MachineSlots::new(
        data_dir,
        owlshift_runner::usage::concurrent_runs(&config.personal),
    );
    let _slot = match &envelope {
        Some(envelope) => {
            let dirs = ProjectDirs::new(data_dir, &repo);
            let now = on_demand::system_clock();
            match step::take_slot(&slots, &dirs, &repo.to_string(), envelope, now)
                .map_err(|error| format!("the machine's run slots: {error}"))?
            {
                Some(slot) => Some(slot),
                None => return Ok(Ended::Code(ExitCode::SUCCESS)),
            }
        }
        None => None,
    };
    let Some(claude) = system.locate("claude") else {
        return Err(
            "`claude` is not on the PATH: install Claude Code (agent runs log in with the token `owlshift init` stores; `owlshift doctor` checks it)"
                .into(),
        );
    };
    let prompt = strip_role_front_matter(Role::Build, BUILD_ROLE)
        .map_err(|error| format!("the built-in build role: {error}"))?;
    let check_prompt = strip_role_front_matter(Role::AnswerCheck, ANSWER_CHECK_ROLE)
        .map_err(|error| format!("the built-in answer-check role: {error}"))?;
    let resolver_prompt = strip_role_front_matter(Role::Resolver, RESOLVER_ROLE)
        .map_err(|error| format!("the built-in resolver role: {error}"))?;
    let rebase_prompt = strip_role_front_matter(Role::Rebase, REBASE_ROLE)
        .map_err(|error| format!("the built-in rebase role: {error}"))?;
    let intake_prompt = strip_role_front_matter(Role::Intake, INTAKE_ROLE)
        .map_err(|error| format!("the built-in intake role: {error}"))?;
    let design_prompt = strip_role_front_matter(Role::Design, DESIGN_ROLE)
        .map_err(|error| format!("the built-in design role: {error}"))?;
    let design_review_prompt = strip_role_front_matter(Role::DesignReview, DESIGN_REVIEW_ROLE)
        .map_err(|error| format!("the built-in design review role: {error}"))?;
    let arbiter_prompt = strip_role_front_matter(Role::Arbiter, ARBITER_ROLE)
        .map_err(|error| format!("the built-in arbiter role: {error}"))?;
    let verify_prompt = strip_role_front_matter(Role::Verify, VERIFY_ROLE)
        .map_err(|error| format!("the built-in verify role: {error}"))?;
    let agent = agent_env(config, project, &repo)?;

    // From here on, the credentials: the runner's own, never an agent's.
    // A refusal a person mends is said in their words, naming this folder
    // (OWL-650, OWL-658): the daemon's watch adds that it picks the project
    // up again, which no other command does.
    let resumes = waits_for_network(served.is_some(), mode);
    let dirs = ProjectDirs::new(data_dir, &repo);
    let secrets = Secrets::read(open_keychain, project, &repo, &dirs, &config.personal)
        .map_err(|refusal| refusal.in_checkout(&repo, root, resumes))?;
    // A step's child does not say again what its watch said at its start.
    if let Some(notice) = secrets::shared_notice(
        &repo,
        secrets.tracker.as_ref().map(|found| &found.accounts),
        &secrets.forge.account,
    ) && envelope.is_none()
    {
        eprintln!("owlshift: {notice}");
    }
    let opener = secrets.opener(project, root, &repo)?;
    // With the Linear app stored, its token is requested here, before any
    // work, and revoked when the tracker is dropped (OWL-157). The GitHub
    // App's token is refreshed under the project's account lock (OWL-384);
    // one already expired is refreshed here, before any work.
    // Which admitted tickets the drain takes (OWL-583): under `takes =
    // "mine"`, the account of the tracker key, read once here, a key that
    // cannot be read refusing the drain's start; a step's child takes what
    // its watch read, from its envelope; any other command reads no gesture.
    // A refusal a person mends is said in their words, as above.
    let mut open = || -> Result<(Box<dyn Tracker>, GitHubForge, Taking), Refusal> {
        let opened = || -> Result<(Box<dyn Tracker>, GitHubForge, Taking), Refusal> {
            let tracker = opener.open()?;
            let forge = forge::github(&secrets.forge, repo.clone(), &secrets.access)?;
            let takes = match (mode, &envelope) {
                (Mode::Drain, _) => config.taking(tracker.as_ref(), project.tracker.kind, &repo)?,
                (_, Some(envelope)) => Taking::of_envelope(envelope.operator.as_deref()),
                _ => Taking::All,
            };
            Ok((tracker, forge, takes))
        };
        opened().map_err(|refusal| refusal.in_checkout(&repo, root, resumes))
    };
    // A watch the daemon starts waits for the network rather than end while
    // neither answers at all (OWL-479); any other command refuses at once.
    let (tracker, forge, takes) = if resumes {
        let mut out = io::stdout();
        let mut sink = EventSink::new(repo.to_string(), EventLog::in_dir(data_dir), &mut out);
        match offline::open(
            &dirs,
            Backoff::SERVICE,
            &mut sink,
            &mut io::stdout(),
            &mut open,
        )? {
            Opened::Open(opened) => opened,
            Opened::Stopped => return Ok(Ended::Code(ExitCode::SUCCESS)),
        }
    } else {
        open()?
    };
    if mode == Mode::Drain && !tracker.capabilities().contains(&Capability::ListAdmitted) {
        return Err("`owlshift watch --drain` needs a tracker that lists admitted tickets".into());
    }
    // This machine's operator, told only of the asks they decide (OWL-584):
    // the drain's under `takes = "mine"`; a watch reads it as it starts,
    // for its record, which the daemon's digest reads; any other command
    // at the first ask it would notify. One that cannot be told is a
    // warning, never a refusal: every ask then notifies, as before P10.
    let operator_cell: OnceCell<Option<String>> = OnceCell::new();
    let personal_file = match &config.personal {
        FileState::Loaded { config, .. } => Some(config),
        _ => None,
    };
    let read_operator =
        || match operator::known(tracker.as_ref(), project.tracker.kind, personal_file) {
            Ok(operator) => operator,
            Err(why) => {
                let _ = writeln!(
                    io::stderr(),
                    "owlshift: warning: this machine's operator cannot be told ({why}), so every \
                 question notifies it, whoever decides it"
                );
                None
            }
        };
    if let Some(operator) = takes.operator() {
        let _ = operator_cell.set(Some(operator.to_owned()));
    } else if matches!(mode, Mode::Watch | Mode::Drain) {
        let _ = operator_cell.set(read_operator());
    }
    let operator_now = || operator_cell.get_or_init(read_operator).clone();
    // Who this machine claims tickets as (OWL-586): read at the first take
    // under `policy.claims = "remote"` alone, its runner's identifier made
    // then, and its operator read as the notifications read it. One that
    // cannot be read refuses the take: a claim names its operator.
    let takes_operator = takes.operator().map(str::to_owned);
    let claimant_cell: OnceCell<Result<ClaimIdentity, String>> = OnceCell::new();
    let claimant = || {
        claimant_cell
            .get_or_init(|| {
                let runner = claims::runner_id(data_dir).map_err(|error| {
                    format!(
                        "this machine's runner identifier, in {}: {error}",
                        data_dir.display()
                    )
                })?;
                let account = match &takes_operator {
                    Some(operator) => operator.clone(),
                    None => operator::known(tracker.as_ref(), project.tracker.kind, personal_file)?
                        .ok_or_else(|| {
                            "the Markdown tracker's key names no account: set `identity.tracker` \
                             in the personal file to your tracker account"
                                .to_owned()
                        })?,
                };
                Ok(ClaimIdentity { runner, account })
            })
            .clone()
    };
    // The token agent runs log in with (OWL-94), read with the other
    // secrets and set on the harness command alone. None stored refuses the
    // run, with the fix, before anything is cloned.
    let login = secrets
        .keychain
        .read(CLAUDE_AGENT_ACCOUNT)
        .map_err(|error| error.to_string())?;
    let budget = match &config.personal {
        FileState::Loaded { config, .. } => config
            .harnesses
            .claude
            .as_ref()
            .and_then(|claude| claude.budget_usd),
        _ => None,
    };
    // The standard tier without an effort, as section 9 routes intake and
    // the answer check; the resolver's router routes each of its runs. Each
    // role's harness is this one with its prompt and, for a role that
    // searches the worktree, Bash (`role_harness`).
    let harness = ClaudeHarness {
        program: claude,
        prompt,
        model: claude_model(&project.models, Tier::Standard).map(str::to_owned),
        effort: None,
        max_budget_usd: budget,
        login,
        bash: false,
    };
    let routed = |role: Role, prompt: String| ClaudeRouter {
        harness: role_harness(&harness, role, prompt),
        models: project.models.clone(),
    };
    // Build on the ticket's routing (OWL-305): the tier of each run picks
    // its model from `[models]`.
    let build = routed(Role::Build, harness.prompt.clone());
    // The answer check runs on the same harness, model and login, with its
    // own prompt.
    let check = role_harness(&harness, Role::AnswerCheck, check_prompt);
    // The resolver on the tier and effort `OnDemand::resolve` routes each
    // run to (OWL-344).
    let resolver = routed(Role::Resolver, resolver_prompt);
    // Intake (OWL-248) on the standard tier.
    let intake = role_harness(&harness, Role::Intake, intake_prompt);
    // A rebase run (OWL-210) on the fast tier for a trivial conflict's first
    // run, `[models].fast` else the standard tier's model, then on the
    // ticket's tier.
    let rebase = routed(Role::Rebase, rebase_prompt);
    // Design on the ticket's routing, its reviewers on Claude Code on
    // another model than the author's (OWL-303, OWL-347), the arbiter on the
    // standard tier.
    let design = routed(Role::Design, design_prompt);
    let reviewer = routed(Role::DesignReview, design_review_prompt.clone());
    let verifier = routed(Role::Verify, verify_prompt.clone());
    let arbiter = routed(Role::Arbiter, arbiter_prompt);
    // The opt-in Codex reviewer (OWL-348), with each review stage's prompt,
    // when the project asks for it: whether Codex can serve is asked again
    // at each command's start, so a `codex login` made while `owlshift
    // watch` runs counts at its next command. A `codex` missing now is
    // missing for this process, its program being found here.
    let codex_program = system.locate("codex");
    let codex_login = user_login(&agent).unwrap_or_default();
    let codex_router = |prompt: &str| CodexRouter {
        harness: CodexHarness {
            program: codex_program
                .clone()
                .unwrap_or_else(|| PathBuf::from("codex")),
            prompt: prompt.to_owned(),
            model: None,
            effort: None,
            login: codex_login.clone(),
        },
        models: project.models.clone(),
    };
    let codex_design_review = codex_router(&design_review_prompt);
    let codex_verify = codex_router(&verify_prompt);
    let executor = on_demand::executor(git, agent);
    let codex_ready = || match &codex_program {
        Some(_) => codex_critic(system, &executor.agent).map(|_| ()),
        None => Err("`codex` was not on the PATH when this command started".to_owned()),
    };
    let codex_reviewer = CodexReviewer {
        design_review: &codex_design_review,
        verify: &codex_verify,
        ready: &codex_ready,
    };
    let codex = project.pipeline.codex_reviewer().then_some(codex_reviewer);
    // The review roles' fallback while Claude Code is at its usage limit
    // (OWL-406): Codex, on the same routers and readiness check, when the
    // personal file declares it; the fallback of a role other than a
    // reviewer is never used.
    let review_fallback = matches!(
        &config.personal,
        FileState::Loaded { config, .. }
            if config.harnesses.claude.as_ref().and_then(|claude| claude.fallback)
                == Some(Harness::Codex)
    )
    .then_some(codex_reviewer);
    let desktop = notify::desktop_enabled(&config.personal)
        .then(|| DesktopNotifier::for_this_machine(system))
        .flatten();
    let desktop = desktop.as_ref().map(|d| d as &dyn Notifier);
    // Every project's commands on this machine share each harness's usage
    // state (OWL-404).
    let usage = UsageStore::in_data_dir(data_dir)
        .with_caps(owlshift_runner::usage::caps_of(&config.personal));
    let on_demand = OnDemand {
        executor: &executor,
        tracker: tracker.as_ref(),
        forge: &forge,
        build: &build,
        intake: &intake,
        design: &design,
        design_review: &reviewer,
        verify: &verifier,
        codex,
        review_fallback,
        arbiter: &arbiter,
        answer_check: &check,
        resolver: &resolver,
        rebase: &rebase,
        remote_url: &remote_url,
        config: project,
        dirs: &dirs,
        head_wait: HEAD_WAIT,
        clock: &on_demand::system_clock,
        wake: &owlshift_platform::wake::read,
        // The quarantine's notification, sent as its marker is written
        // (OWL-368), and a usage limit's, once per outage (OWL-404); the
        // others are `report`'s.
        notifier: desktop,
        usage: &usage,
        web_tools: owlshift_runner::config::web_tools_enabled(&config.personal),
        takes,
        claimant: &claimant,
    };
    let mut stdout = io::stdout();
    let mut sink = EventSink::new(repo.to_string(), EventLog::in_dir(data_dir), &mut stdout);
    let (ticket, outcome) = match (mode, &ticket) {
        (Mode::Do(_), Some(ticket)) => (ticket, on_demand.run(ticket, &mut sink)),
        (Mode::Continue(_), Some(ticket)) => (ticket, on_demand.continue_ticket(ticket, &mut sink)),
        (Mode::ToWatch(_, by), Some(ticket)) => (
            ticket,
            on_demand.continue_to_watch_by(ticket, by, &mut sink),
        ),
        (Mode::Step(..), Some(ticket)) => {
            let envelope = envelope.ok_or("a step without its envelope")?;
            // The machine kept from idle sleep while this child holds its
            // slot (OWL-439): the binding holds the assertion to the end of
            // the step, so it must stay named (`_awake`, never `_`), and it
            // is taken before the step's runs start, from this one thread.
            let _awake = step::keep_awake(
                owlshift_runner::config::keep_awake_enabled(&config.personal),
                ticket,
                &mut sink,
                || KeepAwake::hold(&format!("a step of {ticket}")),
            );
            // Reported as `continue`'s, then the record written last, which
            // its watch reads once this process has ended.
            let mut code = ExitCode::SUCCESS;
            let mut reported = |outcome: &_, sink: &mut EventSink<'_>| {
                code = report(
                    system,
                    desktop,
                    tracker.as_ref(),
                    ticket,
                    outcome,
                    &operator_now,
                    sink,
                );
            };
            step::child(&on_demand, &envelope, &mut sink, &mut reported).map_err(|error| {
                format!("the step's outcome record could not be written: {error}")
            })?;
            return Ok(Ended::Code(code));
        }
        _ => {
            // OWL-152: until a stop ends it (OWL-161); each continue's outcome
            // is reported as `continue`'s, and so is each intake and dispatch
            // of the drain (OWL-250).
            let draining = if mode == Mode::Drain {
                format!(
                    "; admitted tickets of {} are taken in, then built one at a time",
                    project.tracker.states.ready
                )
            } else {
                String::new()
            };
            let _ = writeln!(
                io::stdout(),
                "Watching {repo}: each ticket whose questions wait is continued once its \
                 decider's reply counts{draining}, checked every {} seconds. Ctrl-C ends it once \
                 the steps under way finish, a second stops them checking their runs, a third \
                 stops now.",
                POLL_INTERVAL.as_secs()
            );
            // Held while watch runs, which `continue --to-watch` reads
            // (OWL-420).
            let _presence = match presence::hold(&dirs) {
                Ok(Some(held)) => Some(held),
                Ok(None) => {
                    let _ = writeln!(
                        io::stderr(),
                        "owlshift: warning: another command kept this watch's mark, so \
                         `owlshift continue --to-watch` will say no watch runs"
                    );
                    None
                }
                Err(error) => {
                    let _ = writeln!(
                        io::stderr(),
                        "owlshift: warning: this watch's mark could not be kept ({error}), so \
                         `owlshift continue --to-watch` will say no watch runs"
                    );
                    None
                }
            };
            // Which build this watch runs, which `owlshift doctor` reads
            // (OWL-462).
            let watch_record = WatchRecord {
                format: Format,
                pid: std::process::id(),
                project: repo.to_string(),
                served: served.is_some(),
                since: Timestamp::now(),
                binary: std::env::current_exe()
                    .map(|binary| binary.display().to_string())
                    .unwrap_or_default(),
                version: OWLSHIFT_VERSION.to_owned(),
                build: own_build(),
                operator: operator_cell.get().cloned().flatten(),
            };
            let _recorded = match presence::record(&dirs, &watch_record) {
                Ok(recorded) => recorded,
                Err(error) => {
                    let _ = writeln!(
                        io::stderr(),
                        "owlshift: warning: this watch's record could not be kept ({error}), so \
                         `owlshift doctor` cannot tell which build it runs"
                    );
                    None
                }
            };
            let watch = Watch {
                on_demand: &on_demand,
                interval: POLL_INTERVAL,
            };
            let mut continued = |ticket: &TicketId, outcome: &_, sink: &mut EventSink<'_>| {
                report(
                    system,
                    desktop,
                    tracker.as_ref(),
                    ticket,
                    outcome,
                    &operator_now,
                    sink,
                );
            };
            // A served watch reads its default branch again between two
            // passes, and ends once a newer project file is accepted there,
            // its steps under way ending first, to start again on it
            // (OWL-434); a watch in a terminal only sleeps.
            let mut between = served.map(|_| Between::new(POLL_INTERVAL));
            let mut reload = false;
            let served_git = project::runner_git();
            let personal = owlshift_platform::paths::personal_config_file();
            let accept = |text: &str| served::accept(&repo, text, personal.clone());
            let mut served_out = io::stdout();
            let mut served_sink = EventSink::new(
                repo.to_string(),
                EventLog::in_dir(data_dir),
                &mut served_out,
            );
            let mut sleep = |interval| {
                // A stop asked by a signal wakes it (OWL-161): the loop's
                // own check then ends the watch, so it goes on here.
                if owlshift_platform::process::wait_asked(interval).is_some() {
                    return true;
                }
                if let (Some(served), Some(between)) = (served, between.as_mut())
                    && between.check(
                        &served_git,
                        served,
                        &accept,
                        desktop,
                        &mut served_sink,
                        &mut io::stdout(),
                        Instant::now(),
                    )
                {
                    reload = true;
                    return false;
                }
                true
            };
            if mode == Mode::Drain {
                // Each step in a child, this binary itself (OWL-399), on the
                // served project's kept file when served (OWL-434): the one
                // this process runs, where the system can tell, even once
                // replaced on disk (OWL-435). A typed watch pins its own
                // copy (OWL-560); it stays bound until the loop below has
                // reaped every child, and goes when this branch returns.
                let step_program = step_program(data_dir, served.is_some(), &|pinned| {
                    crate::service_cmd::pinned_build_differs(pinned, "watch")
                })?;
                let program = step_program.spawn.clone();
                let served_repo = served.map(|served| served.repo.clone());
                // Each takes one of the machine's run slots (OWL-409).
                let children = Children::new(move |ticket, envelope| {
                    step_command(&program, ticket, envelope, served_repo.as_ref())
                })
                .with_slots(slots);
                watch.run_with_children(
                    true,
                    &children,
                    &mut sink,
                    &mut io::stdout(),
                    &mut continued,
                    &mut sleep,
                );
            } else {
                watch.run(&mut sink, &mut io::stdout(), &mut continued, &mut sleep);
            }
            return Ok(if reload {
                Ended::Reload
            } else {
                Ended::Code(ExitCode::SUCCESS)
            });
        }
    };
    Ok(Ended::Code(report(
        system,
        desktop,
        tracker.as_ref(),
        ticket,
        &outcome,
        &operator_now,
        &mut sink,
    )))
}

/// What a drain spawns its steps from, and the copy it keeps for them.
struct StepProgram {
    /// The program each step runs.
    spawn: PathBuf,
    /// The typed watch's copy, removed when this is dropped: held while a
    /// step may still start.
    _pinned: Option<owlshift_platform::process::Pinned>,
}

/// Where a watch typed in a terminal keeps the copy of its binary that its
/// steps run (OWL-560): `<data>/pinned/<pid>/`, beside the copies of the
/// other typed watches; the daemon's is in `<data>/service/pinned/`.
#[cfg(unix)]
fn typed_pinned_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("pinned")
}

/// The program a drain's steps run (architecture section 5, "An upgrade").
/// A served watch runs the daemon's copy already, so its own binary is
/// that copy. A watch typed in a terminal pins its binary (OWL-560): on
/// macOS a copy in `<data>/pinned/<pid>/`, refused, the copy removed, when
/// `differs`, the build check, finds it is not this build. On Windows its
/// own path, which no upgrade runs under it there.
fn step_program(
    data_dir: &Path,
    served: bool,
    differs: &dyn Fn(&owlshift_platform::process::OwnProgram) -> Option<String>,
) -> Result<StepProgram, String> {
    #[cfg(unix)]
    if !served {
        return pin_typed(data_dir, differs);
    }
    #[cfg(not(unix))]
    let _ = (data_dir, served, differs);
    let own = owlshift_platform::process::own_program()
        .map_err(|error| format!("this program's own path, which runs each step: {error}"))?;
    Ok(StepProgram {
        spawn: own.spawn,
        _pinned: None,
    })
}

/// [`step_program`] of a watch typed in a terminal.
#[cfg(unix)]
fn pin_typed(
    data_dir: &Path,
    differs: &dyn Fn(&owlshift_platform::process::OwnProgram) -> Option<String>,
) -> Result<StepProgram, String> {
    let dir = typed_pinned_dir(data_dir);
    let pinned = owlshift_platform::process::pin_own_program_among(&dir).map_err(|error| {
        format!(
            "the copy of this program that each step runs, in {}: {error}",
            dir.display()
        )
    })?;
    if let Some(why) = differs(&pinned.program) {
        // `pinned` goes as this returns, and its copy with it.
        return Err(format!(
            "the copy of this program that each step runs, {}, {why}: the watch ends rather than \
             run its steps on another build; started again, it runs the binary now at {}",
            pinned.program.spawn.display(),
            pinned.program.path.display()
        ));
    }
    Ok(StepProgram {
        spawn: pinned.program.spawn.clone(),
        _pinned: Some(pinned),
    })
}

/// Shares the served lock of `repo`'s project in `data_dir` for a watch typed
/// in a terminal (OWL-435): refused while the background service serves the
/// project. A lock that cannot be read is a warning, the watch going on.
fn share_served_lock(data_dir: &Path, repo: &Repo) -> Result<Option<ServedLock>, Refusal> {
    match served::share_served(&ProjectDirs::new(data_dir, repo)) {
        Ok(Some(share)) => Ok(Some(share)),
        Ok(None) => Err(format!(
            "{repo} is served by the background service on this machine, which runs its watch: \
             `owlshift stop --forget` in its checkout stops serving it, `owlshift stop` stops the \
             service"
        )
        .into()),
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                printable(&format!(
                    "owlshift: warning: the served lock of {repo} could not be read ({error}), so \
                     this watch cannot tell whether the background service serves the project"
                ))
            );
            Ok(None)
        }
    }
}

/// The step `text` names for `ticket`: refused, before anything is read,
/// when it does not read or names another ticket.
fn envelope_of(text: &str, ticket: &TicketId) -> Result<StepEnvelope, String> {
    let envelope =
        StepEnvelope::parse(text).map_err(|error| format!("the step's envelope: {error}"))?;
    if envelope.ticket != *ticket {
        return Err(format!(
            "the step's envelope is {}'s, not {ticket}'s",
            envelope.ticket
        ));
    }
    Ok(envelope)
}

/// The child that runs a step of `ticket` for `owlshift watch --drain`:
/// `program`, this binary, as `owlshift continue <TICKET> --step
/// <ENVELOPE>` (OWL-399), with `--served <OWNER/REPO>` for a served
/// project's watch (OWL-434).
fn step_command(
    program: &Path,
    ticket: &TicketId,
    envelope: &str,
    served: Option<&Repo>,
) -> Command {
    let mut command = Command::new(program);
    command.args(["continue", ticket.as_str(), "--step", envelope]);
    if let Some(repo) = served {
        command.args(["--served", &repo.to_string()]);
    }
    command
}

/// The harness of `role`: the shared one with the role's prompt and, for a
/// role that searches the worktree (`Role::takes_bash`: the resolver since
/// OWL-344; Design, Design review, Verify and the arbiter since OWL-563),
/// Bash inside the read-only profile; its program, model, login and budget
/// kept.
fn role_harness(shared: &ClaudeHarness, role: Role, prompt: String) -> ClaudeHarness {
    ClaudeHarness {
        prompt,
        bash: role.takes_bash(),
        ..shared.clone()
    }
}

/// What a command reads of the keychain for a project's tracker and forge
/// (OWL-308): the tracker's set, the forge credential and the GitHub App's
/// access, each entry read once, the project's own or the shared ones it has
/// none of its own for. `do`, `continue` and `watch` read them, and
/// `release`, which posts its comment through the same tracker (OWL-588).
pub(crate) struct Secrets {
    pub(crate) keychain: Arc<Keychain>,
    pub(crate) tracker: Option<TrackerSecrets<Secret>>,
    pub(crate) forge: ForgeSecret<Secret>,
    pub(crate) access: forge::AppAccess,
}

impl Secrets {
    /// Opens the keychain with `open_keychain` and reads `project`'s
    /// secrets for `repo`, the App's token refreshed under the account lock
    /// of `dirs`, with the App's settings of the personal file `personal`.
    /// A keychain that does not open, and an entry of the tracker's set or
    /// the forge's that does not read, refuse as [`Refusal::keychain`],
    /// which a person mends by unlocking it (OWL-658).
    pub(crate) fn read(
        open_keychain: fn() -> Result<Keychain, KeychainError>,
        project: &ProjectConfig,
        repo: &Repo,
        dirs: &ProjectDirs,
        personal: &FileState<PersonalConfig>,
    ) -> Result<Self, Refusal> {
        let keychain =
            Arc::new(open_keychain().map_err(|error| Refusal::keychain(error.to_string()))?);
        let mut read = |account: &str| keychain.read(account).map_err(|error| error.to_string());
        let (tracker, forge) = (|| {
            Ok::<_, String>((
                tracker::keychain_set(project, repo, &mut read)?,
                secrets::forge(repo, &mut read)?,
            ))
        })()
        .map_err(Refusal::keychain)?;
        let access = forge::AppAccess::for_project(
            keychain.clone(),
            dirs,
            forge::GitHubApp::from_personal(match personal {
                FileState::Loaded { config, .. } => Some(config),
                _ => None,
            }),
        );
        Ok(Self {
            keychain,
            tracker,
            forge,
            access,
        })
    }

    /// What opens `project`'s tracker, its checkout at `root`, for `repo`.
    pub(crate) fn opener<'a>(
        &'a self,
        project: &'a ProjectConfig,
        root: &'a Path,
        repo: &'a Repo,
    ) -> Result<tracker::Opener<'a>, Refusal> {
        Ok(tracker::of(project.tracker.kind).opener(
            &project.tracker,
            root,
            self.tracker.as_ref(),
            tracker::ForgeCredential {
                secret: &self.forge,
                repo,
                access: &self.access,
            },
        )?)
    }
}

/// The agent environment of `project`'s runs for the GitHub repository
/// `repo`, as `do` and `gate` build it: the variables its `stack.gate_env`
/// declares and the home folders its `stack.caches` declares, as far as the
/// operator allows them for this repository (the load refused any other,
/// OWL-330), its run caches, made (`stack.run_caches`, OWL-617), and its
/// warm start (`stack.warm`, OWL-678). The personal file is valid here; were
/// it not, no name would be allowed.
pub(crate) fn agent_env(
    config: &Effective,
    project: &ProjectConfig,
    repo: &Repo,
) -> Result<AgentEnv, String> {
    let allowed = config.allowed_gate_env(Some(repo)).unwrap_or_default();
    let allowed_caches = config.allowed_caches(Some(repo)).unwrap_or_default();
    let caches: Vec<&str> = project
        .stack
        .cache_folders()
        .into_iter()
        .filter(|cache| allowed_caches.contains(cache))
        .collect();
    let cache_dir = owlshift_platform::paths::cache_dir();
    let run_caches = owlshift_runner::run_caches::prepare(
        cache_dir.as_deref(),
        repo,
        &project.stack.run_cache_entries(),
    )?;
    let warm = owlshift_runner::warm::Warm::new(cache_dir.as_deref(), repo, &project.stack.warm);
    AgentEnv::from_runner(&project.stack.gate_env_names(), &allowed, &caches)
        .map(|agent| agent.with_run_caches(run_caches).with_warm(warm))
        .map_err(|error| format!("the agent environment: {error}"))
}

/// The project file `command` works with, and its path, from a valid
/// configuration: why it cannot otherwise.
pub(crate) fn loaded_project<'c>(
    config: &'c Effective,
    command: &str,
) -> Result<(&'c PathBuf, &'c ProjectConfig), String> {
    let loaded = match &config.project {
        FileState::Loaded { path, config, .. } => (path, config),
        FileState::Absent(path) => {
            return Err(format!(
                "no project file at {}: run `owlshift init` first",
                path.display()
            ));
        }
        FileState::NotApplicable(reason) => {
            return Err(format!("{command} runs in a git repository: {reason}"));
        }
        FileState::Unavailable(reason) => return Err(reason.clone()),
        FileState::Invalid { path, error } => {
            return Err(format!("{} is invalid: {error}", path.display()));
        }
    };
    if !config.is_valid() {
        return Err("the personal configuration is invalid: see `owlshift config show`".to_owned());
    }
    Ok(loaded)
}

/// The end of one run of a ticket, `do`'s, `continue`'s, or each continue
/// `watch` runs: its outcome printed ([`finish`]), then (OWL-140) a desktop
/// notification when it makes the operator the blocker, a failure of which
/// is a warning event; an ask another person decides notifies nothing, the
/// operator given by `operator` (OWL-584).
fn report(
    system: &dyn System,
    desktop: Option<&dyn Notifier>,
    tracker: &dyn Tracker,
    ticket: &TicketId,
    outcome: &Result<Delivered, Stop>,
    operator: &dyn Fn() -> Option<String>,
    sink: &mut EventSink<'_>,
) -> ExitCode {
    let code = finish(system, outcome, &mut io::stdout(), &mut io::stderr());
    notify::notify_blocker(desktop, tracker, ticket, outcome, operator, sink);
    code
}

/// The end of a run: the warning of a sentinel that ended during it, or is
/// stopped at its end, then its outcome.
#[cfg_attr(not(unix), allow(unused_variables))]
fn finish(
    system: &dyn System,
    outcome: &Result<Delivered, Stop>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    // OWL-88: a sentinel that ended during the run left it unprotected, and
    // is never restarted; one that never started was warned of in `main`.
    // OWL-91, OWL-95: one stopped at the end still stops the live trees once
    // continued at Owlshift's end, with the exceptions the warning names;
    // one the guard killed during the run is reported as ended.
    #[cfg(unix)]
    {
        use owlshift_runner::system::SentinelStatus;
        match system.sentinel() {
            SentinelStatus::Running { .. } | SentinelStatus::NotRunning => {}
            SentinelStatus::Stopped { .. } => {
                let _ = writeln!(
                    stderr,
                    "owlshift: warning: my sentinel is stopped at the end of this run: the \
                     system continues it as I end, and it then stops, best effort, the \
                     processes I started, unless it was stopped in its first milliseconds \
                     (before it ignores SIGHUP) or, on Linux, my end leaves it to a subreaper \
                     in the same session"
                );
            }
            SentinelStatus::Ended(how) => {
                let _ = writeln!(
                    stderr,
                    "owlshift: warning: my sentinel ended during this run ({}): had I been killed \
                     hard, the processes I started would have kept running",
                    printable(&how)
                );
            }
        }
    }
    match outcome {
        Ok(delivered) => {
            let _ = writeln!(stdout, "\n{}", printable(&delivered.to_string()));
            ExitCode::SUCCESS
        }
        Err(stop) => {
            let _ = writeln!(stdout, "\n{}", printable(&stop.to_string()));
            // A look at a followed pull request is no failure (OWL-209),
            // nor is a ticket back in the ready column (OWL-248), nor a
            // stage step of watch's (OWL-367), nor a ticket left to watch
            // (OWL-420), nor a step a checked stop ended (OWL-161).
            if matches!(
                stop,
                Stop::Watched { .. }
                    | Stop::Ready { .. }
                    | Stop::Stepped { .. }
                    | Stop::ToWatch { .. }
                    | Stop::Stopped
            ) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};

    use owlshift_runner::system::{Captured, RunError, SentinelStatus};

    use super::*;

    /// A host whose sentinel is as said; a run's end asks it nothing else.
    struct Sentinel(SentinelStatus);

    impl System for Sentinel {
        fn locate(&self, _program: &str) -> Option<PathBuf> {
            unreachable!("the end of a run locates no program")
        }

        fn run(&self, _: &Path, _: &[&str], _: Option<&Path>) -> Result<Captured, RunError> {
            unreachable!("the end of a run runs no program")
        }

        fn sentinel(&self) -> SentinelStatus {
            self.0.clone()
        }
    }

    /// OWL-344 and OWL-563: each role's harness has its own prompt and the
    /// shared harness's program, model, login and budget; the resolver,
    /// Design, Design review, Verify and the arbiter run with Bash, Intake,
    /// the answer check, Build and rebase without.
    #[test]
    fn each_roles_harness_takes_bash_as_its_role_says() {
        let shared = ClaudeHarness {
            program: PathBuf::from("/opt/claude"),
            prompt: "# Build".to_owned(),
            model: Some("sonnet".to_owned()),
            effort: None,
            max_budget_usd: Some(3.0),
            login: None,
            bash: false,
        };
        for (role, bash) in [
            (Role::Resolver, true),
            (Role::Design, true),
            (Role::DesignReview, true),
            (Role::Verify, true),
            (Role::Arbiter, true),
            (Role::Intake, false),
            (Role::AnswerCheck, false),
            (Role::Build, false),
            (Role::Rebase, false),
        ] {
            let prompt = format!("# {}", role.as_str());
            assert_eq!(
                role_harness(&shared, role, prompt.clone()),
                ClaudeHarness {
                    prompt,
                    bash,
                    ..shared.clone()
                },
                "{role:?}"
            );
        }
    }

    /// What the end of a refused run writes, on stdout and on stderr.
    fn finish_refused(sentinel: SentinelStatus) -> (ExitCode, String, String) {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code = finish(
            &Sentinel(sentinel),
            &Err(Stop::Refused("no ticket".to_owned())),
            &mut stdout,
            &mut stderr,
        );
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (code, text(stdout), text(stderr))
    }

    /// OWL-420: a ticket left to watch is no failure, a watch running or
    /// not, and the line says when none drives it.
    #[test]
    fn a_ticket_left_to_watch_ends_in_success() {
        for (watching, said) in [(Some(false), true), (Some(true), false)] {
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let stop = Stop::ToWatch {
                ticket: TicketId::new("OWL-1").unwrap(),
                stage: owlshift_contracts::Stage::Build,
                takes: owlshift_runner::on_demand::Takes::Resume,
                restarted: true,
                watching,
            };
            let code = finish(
                &Sentinel(SentinelStatus::Running { pid: 1 }),
                &Err(stop),
                &mut stdout,
                &mut stderr,
            );
            assert_eq!(code, ExitCode::SUCCESS);
            let stdout = String::from_utf8(stdout).unwrap();
            assert!(
                stdout.starts_with(
                    "\nOWL-1 is restarted at Build, and nothing runs now: `owlshift watch` \
                     resumes it at its next pass"
                ),
                "{stdout}"
            );
            assert_eq!(
                stdout.contains("nothing drives the ticket"),
                said,
                "{stdout}"
            );
        }
    }

    #[test]
    fn a_sentinel_that_ended_during_the_run_is_warned_of() {
        let (code, stdout, stderr) =
            finish_refused(SentinelStatus::Ended("signal: 9 (SIGKILL)".to_owned()));
        assert_eq!(
            stderr,
            "owlshift: warning: my sentinel ended during this run (signal: 9 (SIGKILL)): had I \
             been killed hard, the processes I started would have kept running\n"
        );
        // The outcome still follows.
        assert_eq!(stdout, "\nNot run: no ticket\n");
        assert_eq!(code, ExitCode::FAILURE);

        let (_, _, stderr) = finish_refused(SentinelStatus::Ended("\u{1b}[2J".to_owned()));
        assert!(stderr.contains("(\\u{1b}[2J)"), "{stderr}");
    }

    #[test]
    fn a_sentinel_stopped_at_the_end_of_the_run_is_warned_of() {
        let (code, stdout, stderr) = finish_refused(SentinelStatus::Stopped { pid: 4242 });
        assert_eq!(
            stderr,
            "owlshift: warning: my sentinel is stopped at the end of this run: the system \
             continues it as I end, and it then stops, best effort, the processes I started, \
             unless it was stopped in its first milliseconds (before it ignores SIGHUP) or, on \
             Linux, my end leaves it to a subreaper in the same session\n"
        );
        assert_eq!(stdout, "\nNot run: no ticket\n");
        assert_eq!(code, ExitCode::FAILURE);
    }

    #[test]
    fn a_sentinel_that_runs_or_never_started_is_not_warned_of() {
        for sentinel in [
            SentinelStatus::Running { pid: 4242 },
            // Warned of in `main`, when it failed to start.
            SentinelStatus::NotRunning,
        ] {
            let (code, stdout, stderr) = finish_refused(sentinel);
            assert_eq!(stderr, "");
            assert_eq!(stdout, "\nNot run: no ticket\n");
            assert_eq!(code, ExitCode::FAILURE);
        }
    }
}

#[cfg(test)]
mod refusals {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use owlshift_contracts::config::ProjectConfig;
    use owlshift_platform::sandbox::SandboxError;
    use owlshift_runner::system::{Captured, RunError};

    use super::*;

    /// A host where agent runs cannot be confined, asked nothing else.
    struct NoSandbox;

    impl System for NoSandbox {
        fn locate(&self, _program: &str) -> Option<PathBuf> {
            unreachable!("a host that cannot confine is refused before `claude` is looked for")
        }

        fn run(&self, _: &Path, _: &[&str], _: Option<&Path>) -> Result<Captured, RunError> {
            unreachable!("a host that cannot confine is refused before any program runs")
        }

        fn sandbox(&self) -> Result<(), SandboxError> {
            Err(SandboxError::Unsupported)
        }

        fn secret_stored(&self, _account: &str) -> Result<bool, String> {
            unreachable!("a host that cannot confine is refused before any secret is looked at")
        }
    }

    fn no_keychain() -> Result<Keychain, KeychainError> {
        panic!("the keychain was opened on a host that cannot confine agent runs")
    }

    #[test]
    fn a_host_that_cannot_confine_is_refused_before_the_keychain_is_opened() {
        // A project `do` would otherwise go on with: a Linear project of
        // team OWL, in a repository whose origin is on github.com.
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init", "--quiet"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/owlshift/demo.git",
            ],
        ] {
            let status = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        let project = ProjectConfig::parse(
            "requires = \">=0.0\"\n[tracker]\nkind = \"linear\"\nteam = \"OWL\"\n\
             admit = \"delegation\"\n\
             states = { ready = \"a\", working = \"b\", needs_input = \"c\", review = \"d\" }\n\
             [stack]\ngate = []\n[pipeline]\ndefault = \"trivial\"\nplan_approval = \"never\"\n\
             [models]\n[policy]\nalways_human = []\n",
        )
        .unwrap();
        let config = Effective {
            project: FileState::Loaded {
                path: repo.path().join("owlshift.toml"),
                config: project,
                entries: Vec::new(),
            },
            personal: FileState::Absent(repo.path().join("config.toml")),
        };

        let data = tempfile::tempdir().unwrap();
        let step = envelope("OWL-1").render();
        for mode in [
            Mode::Do("OWL-1"),
            Mode::Continue("OWL-1"),
            Mode::ToWatch("OWL-1", None),
            Mode::Watch,
            Mode::Step("OWL-1", &step),
        ] {
            let refusal = run_with(&NoSandbox, &config, mode, no_keychain, None, data.path())
                .err()
                .unwrap();
            assert_eq!(
                refusal.message,
                SandboxError::Unsupported.to_string(),
                "{mode:?}"
            );
            assert!(refusal.lasting(), "{mode:?}");
        }

        // OWL-435: a watch typed in a terminal on a project the background
        // service serves is refused for that first, whatever the host.
        let served = data.path().join("projects/github.com/owlshift/demo");
        std::fs::create_dir_all(&served).unwrap();
        let lock = std::fs::File::create(served.join("served.lock")).unwrap();
        lock.try_lock().unwrap();
        let refusal = run_with(
            &NoSandbox,
            &config,
            Mode::Watch,
            no_keychain,
            None,
            data.path(),
        )
        .err()
        .unwrap();
        assert!(
            refusal
                .message
                .starts_with("owlshift/demo is served by the background service"),
            "{refusal}"
        );
        drop(lock);

        // OWL-399: a step whose envelope does not read, or is another
        // ticket's, is refused before anything else.
        let other = envelope("OWL-2").render();
        for (text, said) in [
            ("{", "the step's envelope: invalid step envelope"),
            (
                other.as_str(),
                "the step's envelope is OWL-2's, not OWL-1's",
            ),
        ] {
            let refusal = run_with(
                &NoSandbox,
                &config,
                Mode::Step("OWL-1", text),
                no_keychain,
                None,
                data.path(),
            )
            .err()
            .unwrap();
            assert!(refusal.message.starts_with(said), "{refusal}");
        }
    }

    /// OWL-479: only a watch the daemon starts waits for the network; a
    /// refusal of no answer that reaches any other command fails plainly.
    #[test]
    fn only_a_served_drain_waits_for_the_network() {
        assert!(waits_for_network(true, Mode::Drain));
        for (served, mode) in [
            (false, Mode::Drain),
            (false, Mode::Watch),
            (true, Mode::Step("OWL-1", "{}")),
            (false, Mode::Do("OWL-1")),
            (false, Mode::Continue("OWL-1")),
        ] {
            assert!(!waits_for_network(served, mode), "{mode:?}");
        }
        let unanswered = Refusal::unreachable("Linear: io: x");
        assert_eq!(
            refused_code(&unanswered, Mode::Step("OWL-1", "{}"), true),
            ExitCode::FAILURE
        );
    }

    /// OWL-435: a served watch that no restart mends ends with the code the
    /// daemon pauses its project on; a refusal a restart may mend, a watch
    /// typed in a terminal and any other command end in a plain failure.
    #[test]
    fn only_a_lasting_refusal_of_a_served_watch_pauses_its_project() {
        let lasting = Refusal::from("no Linear API key");
        let passing = Refusal::passing("Linear did not answer");
        assert_eq!(
            refused_code(&lasting, Mode::Drain, true),
            ExitCode::from(UNSERVABLE_EXIT)
        );
        for (refusal, mode, served) in [
            (&passing, Mode::Drain, true),
            (&lasting, Mode::Drain, false),
            (&lasting, Mode::Watch, false),
            (&lasting, Mode::Step("OWL-1", "{}"), true),
            (&lasting, Mode::Do("OWL-1"), false),
        ] {
            assert_eq!(
                refused_code(refusal, mode, served),
                ExitCode::FAILURE,
                "{mode:?}"
            );
        }

        // OWL-650: a refused sign-in, said in its checkout, still pauses a
        // served watch's project.
        let repo = Repo::parse("acme/web").unwrap();
        let signed_out = Refusal::sign_in_to_github("refused").in_checkout(
            &repo,
            Path::new("/work/web"),
            waits_for_network(true, Mode::Drain),
        );
        assert_eq!(
            refused_code(&signed_out, Mode::Drain, true),
            ExitCode::from(UNSERVABLE_EXIT)
        );
    }

    /// OWL-650: a refused GitHub sign-in is said on two lines, the technical
    /// one first and the notice last, which the daemon keeps as the pause's
    /// reason; only the daemon's watch says it picks the project up again.
    #[test]
    fn a_refused_sign_in_ends_with_the_notice_for_its_folder() {
        let repo = Repo::parse("acme/web").unwrap();
        let folder = Path::new("/work/my web");
        let technical = "the GitHub App's token under service `owlshift`, account \
                         `github.com/acme/web/github-app`, does not read: run `owlshift init` \
                         in a terminal to sign in again";
        let said = |served: bool, mode: Mode<'_>| {
            Refusal::sign_in_to_github(technical).in_checkout(
                &repo,
                folder,
                waits_for_network(served, mode),
            )
        };

        let served = said(true, Mode::Drain);
        assert_eq!(
            refusal_lines(&served),
            [
                technical.to_owned(),
                forge::sign_in_notice(&repo, folder, true)
            ]
        );
        assert!(
            served
                .message
                .ends_with("I pick the project up again within a minute."),
            "{served}"
        );
        let typed = said(false, Mode::Watch);
        assert_eq!(typed.message, forge::sign_in_notice(&repo, folder, false));
        assert!(!typed.message.contains("within a minute"), "{typed}");

        let plain = Refusal::from("no Linear API key");
        assert_eq!(refusal_lines(&plain), ["no Linear API key".to_owned()]);
    }

    /// OWL-658: each other refusal of a credential or a secret ends with its
    /// notice, the technical words, which name the keychain entry, on the
    /// line before; it still pauses a served watch's project, and only the
    /// daemon's watch says it is picked up again.
    #[test]
    fn each_credential_refusal_ends_with_its_notice() {
        use owlshift_runner::secrets::TrackerAccounts;
        use owlshift_runner::tracker::{AppFault, AppFaultKind, LINEAR_SECRETS};

        let repo = Repo::parse("acme/web").unwrap();
        let folder = Path::new("/work/my web");
        let fault = AppFault {
            kind: AppFaultKind::Refused,
            accounts: TrackerAccounts::project(&repo, &LINEAR_SECRETS),
        };
        let technical = "the technical words, account `github.com/acme/web/linear`";
        for (refused, notice) in [
            (
                Refusal::no_github_token(technical),
                forge::no_token_notice(&repo, folder, true),
            ),
            (
                Refusal::keychain(technical),
                owlshift_runner::secrets::keychain_notice(&repo, true),
            ),
            (
                Refusal::no_linear_key(technical),
                owlshift_runner::tracker::linear_key_notice(&repo, folder, true),
            ),
            (
                Refusal::linear_app(technical, fault.clone()),
                fault.notice(&repo, folder, true),
            ),
        ] {
            let served =
                refused
                    .clone()
                    .in_checkout(&repo, folder, waits_for_network(true, Mode::Drain));
            assert_eq!(refusal_lines(&served), [technical.to_owned(), notice]);
            assert_eq!(
                refused_code(&served, Mode::Drain, true),
                ExitCode::from(UNSERVABLE_EXIT)
            );
            let typed = refused.in_checkout(&repo, folder, waits_for_network(false, Mode::Watch));
            assert!(!typed.message.contains("within a minute"), "{typed}");
            assert!(!typed.message.contains("by itself"), "{typed}");
        }
    }

    /// An intake's envelope for `ticket`.
    fn envelope(ticket: &str) -> StepEnvelope {
        StepEnvelope {
            format: owlshift_contracts::format::Format,
            ticket: TicketId::new(ticket).unwrap(),
            attempt: "1-2-3".to_owned(),
            step: owlshift_contracts::step::StepKind::Intake,
            commit: None,
            progress: "p".to_owned(),
            answer: None,
            generation: 0,
            kept: Default::default(),
            operator: None,
        }
    }

    /// OWL-399: the drain's child is this binary, continuing the ticket with
    /// the step's envelope as one argument.
    #[test]
    fn the_drains_child_continues_the_ticket_with_its_envelope() {
        let text = envelope("OWL-1").render();
        let ticket = TicketId::new("OWL-1").unwrap();
        let command = step_command(Path::new("/opt/owlshift"), &ticket, &text, None);
        assert_eq!(command.get_program(), "/opt/owlshift");
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["continue", "OWL-1", "--step", text.as_str()]);
        // A served project's step runs on its watch's kept file (OWL-434).
        let repo = Repo::parse("acme/web").unwrap();
        let command = step_command(Path::new("/opt/owlshift"), &ticket, &text, Some(&repo));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                "continue",
                "OWL-1",
                "--step",
                text.as_str(),
                "--served",
                "acme/web"
            ]
        );
    }
}

/// OWL-560: the program a drain's steps run.
#[cfg(all(test, unix))]
mod step_programs {
    use super::{step_program, typed_pinned_dir};

    /// A watch typed in a terminal runs its steps from a copy of its own
    /// binary on macOS, which no upgrade replaces, removed at its end; on
    /// Linux from `/proc/self/exe`, with no copy.
    #[test]
    fn a_typed_watch_runs_its_steps_from_its_own_pinned_build() {
        let data = tempfile::tempdir().unwrap();
        let step = step_program(data.path(), false, &|_| None).unwrap();
        let exe = std::env::current_exe().unwrap();
        let folder = typed_pinned_dir(data.path()).join(std::process::id().to_string());
        if cfg!(target_os = "macos") {
            assert_eq!(step.spawn, folder.join(exe.file_name().unwrap()));
            assert!(step.spawn.is_file());
        } else {
            assert_eq!(step.spawn, std::path::PathBuf::from("/proc/self/exe"));
        }
        assert!(step._pinned.is_some());
        drop(step);
        assert!(!folder.exists());
    }

    /// A copy of another build refuses the watch, and goes.
    #[test]
    fn a_typed_watch_refuses_a_copy_of_another_build() {
        let data = tempfile::tempdir().unwrap();
        let refused = step_program(data.path(), false, &|_| Some("is another".to_owned()))
            .err()
            .unwrap();
        assert!(refused.contains("is another: the watch ends"), "{refused}");
        let folder = typed_pinned_dir(data.path()).join(std::process::id().to_string());
        assert!(!folder.exists());
    }

    /// A served watch already runs the daemon's copy: no second one.
    #[test]
    fn a_served_watch_makes_no_copy() {
        let data = tempfile::tempdir().unwrap();
        let step = step_program(data.path(), true, &|_| panic!("no copy to check")).unwrap();
        assert_eq!(
            step.spawn,
            owlshift_platform::process::own_program().unwrap().spawn
        );
        assert!(step._pinned.is_none());
        assert!(!typed_pinned_dir(data.path()).exists());
    }
}

#[cfg(test)]
mod app_access {
    use owlshift_runner::events::EventLog;

    use super::*;

    /// OWL-649: the secrets `do`, `continue`, watch and its steps read
    /// refresh the GitHub App's token under the project's account lock,
    /// recorded in its data directory's log.
    #[test]
    fn the_app_access_is_the_projects() {
        let data = tempfile::tempdir().unwrap();
        let repo = Repo::parse("owner/repo").unwrap();
        let dirs = ProjectDirs::new(data.path(), &repo);
        let project = ProjectConfig::parse(
            "requires = \">=0.1\"\n[tracker]\nkind = \"markdown\"\n\
             admit = { label = \"owlshift\" }\n\
             states = { ready = \"Todo\", working = \"Doing\", needs_input = \"Asked\", \
             review = \"Review\" }\n[stack]\ngate = [\"make test\"]\n[pipeline]\n\
             default = \"trivial\"\nplan_approval = \"never\"\n[models]\n[policy]\n\
             always_human = []\n",
        )
        .unwrap();
        let personal = FileState::Absent(data.path().join("config.toml"));
        let Ok(secrets) = Secrets::read(
            || Ok(Keychain::in_memory()),
            &project,
            &repo,
            &dirs,
            &personal,
        ) else {
            panic!("the secrets were not read");
        };
        assert_eq!(secrets.access.lock(), dirs.account_lock_file());
        assert_eq!(secrets.access.log(), Some(&EventLog::in_dir(data.path())));
    }
}
