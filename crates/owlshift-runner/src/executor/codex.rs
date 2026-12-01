//! Codex, run with `codex exec` as the critic of a review pass, through
//! `owlshift_adapters::harness::codex` (architecture section 5, "The Codex
//! harness").
//!
//! The run is confined by the read-only profile (OWL-298) with Codex's own
//! sandbox off, and refused when it cannot be confined. Its `CODEX_HOME` is
//! a folder of the run's own holding only a copy of the user's `auth.json`
//! ([`SandboxNeeds::home`]): the user's `config.toml`, `.env`, `AGENTS.md`
//! and skills stay out, and nothing the run writes there outlives it but a
//! refreshed login that [`codex_login_kept`] accepts. Codex cannot write
//! `result.json`: the run's last message is the result, which the executor
//! writes once the run is over ([`SandboxNeeds::result_in_message`]). A run
//! whose stream shows a call to one of Codex's collaboration tools is
//! stopped at that call, its whole process tree with it, and refused
//! (OWL-317, OWL-319).

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use owlshift_adapters::harness::codex::{self, Effort};
use owlshift_platform::confined::read_confined;
use owlshift_platform::keychain::Secret;

use super::harness::{
    self, Harness, HarnessEnd, HarnessError, HarnessHome, HarnessRun, HarnessStatus, SandboxNeeds,
    program_folders,
};
use super::{MAX_RESULT_BYTES, RunLog, RunRoot};
use crate::agent_env::AgentEnv;

/// The variable naming Codex's home folder.
pub const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// Codex's login file in its home folder.
pub const LOGIN_FILE: &str = "auth.json";

/// The output schema's file in the run's own files.
pub const SCHEMA_FILE: &str = "schema.json";

/// Where Codex writes its last message (`-o`), in the run's own files.
pub const LAST_MESSAGE_FILE: &str = "last-message.json";

/// Codex as the critic. Nothing runs it in the pipeline yet: Design review
/// and Verify take it up with OWL-303.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexHarness {
    /// The `codex` program.
    pub program: PathBuf,
    /// The role's prompt; the harness adds where the brief is and how the
    /// run ends.
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    /// The user's Codex login file, copied into the run's home
    /// ([`user_login`]).
    pub login: PathBuf,
}

/// The user's Codex login file: `auth.json` in the agent environment's
/// `CODEX_HOME`, or in `$HOME/.codex`. `None` without either variable.
pub fn user_login(agent: &AgentEnv) -> Option<PathBuf> {
    login_file(agent.var(CODEX_HOME_ENV), agent.var("HOME").map(Path::new))
}

/// Codex's login file given its `CODEX_HOME` and the user's home folder, as
/// Codex resolves them: `auth.json` in `CODEX_HOME`, or in `<home>/.codex`.
/// `owlshift doctor` looks for the same file (OWL-299).
pub fn login_file(codex_home: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let folder = match codex_home {
        Some(folder) if !folder.is_empty() => PathBuf::from(folder),
        _ => home?.join(".codex"),
    };
    Some(folder.join(LOGIN_FILE))
}

/// Why a Codex run cannot start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexRefusal {
    /// The agent environment is not confined: with its own sandbox off,
    /// nothing would keep Codex from writing the worktree.
    Unconfined,
    /// No login file where Codex keeps it.
    NoLogin(PathBuf),
}

impl fmt::Display for CodexRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unconfined => f.write_str(
                "Codex runs only inside my read-only confinement, which keeps it from \
                 writing the worktree once its own sandbox is off; this agent environment is \
                 not confined",
            ),
            Self::NoLogin(path) => write!(
                f,
                "Codex has no login file at {}: run `codex login`. I copy that file into \
                 each run, so a login Codex keeps elsewhere, such as in the system \
                 keyring, is not used",
                path.display()
            ),
        }
    }
}

impl std::error::Error for CodexRefusal {}

impl Harness for CodexHarness {
    fn usage_harness(&self) -> Option<owlshift_core::vocab::Harness> {
        Some(owlshift_core::vocab::Harness::Codex)
    }

    fn command(&self, run: &HarnessRun<'_>) -> Result<Command, HarnessError> {
        let files = run_files(run)?;
        let schema = files.join(SCHEMA_FILE);
        let rendered = serde_json::to_string_pretty(&codex::review_schema())?;
        fs::write(&schema, rendered)?;
        let request = codex::Request {
            workdir: run.worktree.to_owned(),
            model: self.model.clone(),
            effort: self.effort,
            role: run.brief.role,
            permissions: run.brief.permissions.clone(),
            schema_file: schema,
            last_message_file: files.join(LAST_MESSAGE_FILE),
        };
        Ok(codex::command(&self.program, &request)?)
    }

    /// Drives Codex, then takes its last message as the result only when
    /// `-o`'s file holds the same text as the stream's last agent message:
    /// the stream comes from Codex itself, the file from a folder the run's
    /// shell can write.
    fn drive(
        &self,
        run: &HarnessRun<'_>,
        root: &mut RunRoot<'_>,
        log: &mut RunLog,
    ) -> io::Result<HarnessEnd> {
        let prompt = prompt_with_brief_file(&self.prompt, run.brief_file);
        let ran = codex::drive(
            root,
            &prompt,
            |line| log.stdout(line),
            || {
                if let Some(stop) = run.stop {
                    stop.stop();
                }
            },
        )?;
        log.stderr(&ran.stderr);
        let mut end = codex_end(ran, self.model.as_deref());
        if let (HarnessStatus::Completed, Some(text)) = (end.status.clone(), end.message.take()) {
            match last_message(run) {
                Some(written) if written.trim_end() == text.trim_end() => end.message = Some(text),
                Some(_) => {
                    end.status = HarnessStatus::Failed(
                        "Codex's `-o` file does not hold its last message".to_owned(),
                    );
                }
                None => {
                    end.status =
                        HarnessStatus::Failed("Codex wrote no readable `-o` file".to_owned());
                }
            }
        }
        Ok(end)
    }

    /// Confined only; the folders `codex` is installed in, read; a home of
    /// the run's own seeded with the user's login; the read-only profile;
    /// the result from the last message.
    fn sandbox_needs(&self, agent: &AgentEnv) -> Result<SandboxNeeds, HarnessError> {
        if !agent.is_confined() {
            return Err(CodexRefusal::Unconfined.into());
        }
        if !self.login.is_file() {
            return Err(CodexRefusal::NoLogin(self.login.clone()).into());
        }
        Ok(SandboxNeeds {
            readable: program_folders(&self.program, agent),
            home: Some(HarnessHome {
                variable: CODEX_HOME_ENV,
                login: self.login.clone(),
            }),
            read_only: true,
            result_in_message: true,
            ..SandboxNeeds::default()
        })
    }

    /// The login's tokens and key: the critic's shell can read the copy
    /// (C2, finding 3), so they are hidden in the logs and refused in the
    /// result.
    fn login_secrets(&self, login: &[u8]) -> Vec<Secret> {
        let Ok(login) = serde_json::from_slice::<Value>(login) else {
            return Vec::new();
        };
        let tokens = &login["tokens"];
        ["id_token", "access_token", "refresh_token"]
            .into_iter()
            .filter_map(|key| tokens[key].as_str())
            .chain(login["OPENAI_API_KEY"].as_str())
            .filter(|value| !value.is_empty())
            .map(Secret::new)
            .collect()
    }

    fn login_kept(&self, original: &[u8], updated: &[u8]) -> Result<(), String> {
        codex_login_kept(original, updated)
    }
}

/// Whether a Codex login the run changed may replace the user's: it must
/// still be a ChatGPT login (`auth_mode` `chatgpt`, no `OPENAI_API_KEY`) of
/// the same account (`tokens.account_id`), with its three tokens, and add no
/// key the user's file did not have. The shape is the one of codex-cli
/// 0.154.0's `auth.json`, read on 2026-10-15 (key names only): `auth_mode`,
/// `OPENAI_API_KEY`, `tokens` (`id_token`, `access_token`, `refresh_token`,
/// `account_id`), `last_refresh`. A Codex release that adds a key makes a
/// refresh dropped, with its warning, until this follows.
pub fn codex_login_kept(original: &[u8], updated: &[u8]) -> Result<(), String> {
    let parse = |bytes: &[u8], which: &str| {
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| format!("the {which} login is not a JSON object"))
    };
    let original = parse(original, "user's")?;
    let updated = parse(updated, "run's")?;
    let account = |login: &Value| {
        login["tokens"]["account_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    let chatgpt = |login: &Value| {
        login["auth_mode"] == "chatgpt"
            && login.get("OPENAI_API_KEY").is_none_or(Value::is_null)
            && ["id_token", "access_token", "refresh_token"]
                .iter()
                .all(|key| login["tokens"][key].as_str().is_some_and(|t| !t.is_empty()))
    };
    if !chatgpt(&original) {
        return Err("the user's login is not a ChatGPT login, which Codex never refreshes".into());
    }
    if !chatgpt(&updated) {
        return Err("it is no longer a ChatGPT login".into());
    }
    if account(&original).is_none() || account(&original) != account(&updated) {
        return Err("it is not a login of the same account".into());
    }
    let added = |at: &dyn Fn(&Value) -> &Value| {
        let known = at(&original).as_object().cloned().unwrap_or_default();
        at(&updated)
            .as_object()
            .is_some_and(|keys| keys.keys().any(|key| !known.contains_key(key)))
    };
    if added(&|login| login) || added(&|login| &login["tokens"]) {
        return Err("it holds a key the user's login does not".into());
    }
    Ok(())
}

/// The run's own files: the folder of its result under the read-only
/// profile, which every Codex run has.
fn run_files<'a>(run: &HarnessRun<'a>) -> io::Result<&'a Path> {
    run.result_file
        .parent()
        .ok_or_else(|| io::Error::other("the run's result file has no folder"))
}

/// `-o`'s file, links refused and its size capped; `None` when it is not
/// there, not text or refused.
fn last_message(run: &HarnessRun<'_>) -> Option<String> {
    let files = run_files(run).ok()?;
    let bytes = read_confined(files, LAST_MESSAGE_FILE, MAX_RESULT_BYTES).ok()?;
    String::from_utf8(bytes).ok()
}

/// The role's prompt, then where its brief is and how the run ends: a
/// Codex run cannot write `result.json`, so its last message is the result,
/// as the output schema describes.
pub fn prompt_with_brief_file(prompt: &str, brief_file: &Path) -> String {
    harness::prompt_with_brief_file(prompt, brief_file, ", as the output schema describes")
}

/// What a Codex run reported, as the executor reads it. Codex names neither
/// its version nor, by default, its model in the stream (C2): the model is
/// the one asked for, if any.
///
/// A run whose stream shows a call to a collaboration tool is refused
/// (architecture section 5, "Its sub-agents", OWL-317), and stopped at the
/// first such call (OWL-319): completed or stopped, it fails with the
/// refusal and its last message is not used; failed on its own, its reason
/// names the tools too. A usage limit Codex reported stays one; a timeout
/// counts only for a run its driver did not stop.
fn codex_end(run: codex::Run, model: Option<&str>) -> HarnessEnd {
    let refused = (!run.collaboration.is_empty()).then(|| {
        let mut refusal = collaboration_refusal(&run.collaboration);
        if run.stopped {
            refusal.push_str("; Owlshift stopped the run at that call");
        }
        refusal
    });
    let (status, message) = match (run.outcome, refused) {
        (codex::Outcome::Completed { text }, None) => (HarnessStatus::Completed, Some(text)),
        (codex::Outcome::UsageLimit { resets_at }, _) => {
            (HarnessStatus::UsageLimit { resets_at }, None)
        }
        // The stop ended the run: what its end looked like is the stop's.
        (codex::Outcome::Failed(_), Some(refusal)) if run.stopped => {
            (HarnessStatus::Failed(refusal), None)
        }
        (codex::Outcome::Completed { .. }, Some(refusal)) => (HarnessStatus::Failed(refusal), None),
        (codex::Outcome::Failed(failure), refusal) => {
            let mut reason = describe(&failure);
            if let Some(refusal) = refusal {
                reason.push_str("; ");
                reason.push_str(&refusal);
            }
            (HarnessStatus::Failed(reason), None)
        }
    };
    let mut end = HarnessEnd::new(run.exit_code, status);
    end.usage = run.usage;
    end.model = model.map(str::to_owned);
    end.message = message;
    end
}

/// Why a run that called a collaboration tool is refused, naming the tools.
fn collaboration_refusal(tools: &[String]) -> String {
    format!(
        "Codex's critic called its collaboration tools ({}): sub-agents run outside the \
         review's roster and the run's usage, so its result is refused",
        tools.join(", ")
    )
}

/// The most characters of Codex's failure message put in the reason.
const MESSAGE_CAP: usize = 300;

fn describe(failure: &codex::Failure) -> String {
    match failure {
        codex::Failure::NoThread => {
            "Codex stopped before its thread started (see the run's standard error)".to_owned()
        }
        codex::Failure::Unfinished => "Codex's stream ended without the turn's end".to_owned(),
        codex::Failure::Signal => "a signal ended Codex".to_owned(),
        codex::Failure::PromptNotDelivered => "the prompt could not be sent".to_owned(),
        codex::Failure::Error {
            exit_code,
            api_status,
            message,
        } => {
            let mut text = format!("Codex reported an error (exit code {exit_code:?}");
            if let Some(status) = api_status {
                text.push_str(&format!(", API status {status}"));
            }
            text.push(')');
            if let Some(message) = message {
                let cut: String = message.chars().take(MESSAGE_CAP).collect();
                text.push_str(&format!(": {cut}"));
            }
            if *api_status == Some(401) {
                text.push_str("; the API refused the login: run `codex login`");
            }
            text
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Write;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::json;

    use owlshift_contracts::brief::Brief;

    use super::super::watch;
    use super::*;

    fn login(account: &str) -> Value {
        json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": "id-SENTINEL",
                "access_token": "access-SENTINEL",
                "refresh_token": "refresh-SENTINEL",
                "account_id": account,
            },
            "last_refresh": "2026-10-15T12:00:00Z",
        })
    }

    fn kept(original: &Value, updated: &Value) -> Result<(), String> {
        codex_login_kept(
            original.to_string().as_bytes(),
            updated.to_string().as_bytes(),
        )
    }

    #[test]
    fn a_refreshed_login_of_the_same_account_is_kept() {
        let mut refreshed = login("acct-1");
        refreshed["tokens"]["access_token"] = json!("access-NEW");
        refreshed["last_refresh"] = json!("2026-10-16T12:00:00Z");
        assert_eq!(kept(&login("acct-1"), &refreshed), Ok(()));
    }

    #[test]
    fn any_other_change_is_refused() {
        let original = login("acct-1");
        let mut cases = vec![
            ("same account", login("acct-2")),
            ("ChatGPT", {
                let mut l = login("acct-1");
                l["OPENAI_API_KEY"] = json!("sk-planted");
                l
            }),
            ("ChatGPT", {
                let mut l = login("acct-1");
                l["auth_mode"] = json!("apikey");
                l
            }),
            ("ChatGPT", {
                let mut l = login("acct-1");
                l["tokens"]["refresh_token"] = json!("");
                l
            }),
            ("key", {
                let mut l = login("acct-1");
                l["base_url"] = json!("https://example.test");
                l
            }),
            ("key", {
                let mut l = login("acct-1");
                l["tokens"]["extra"] = json!("x");
                l
            }),
        ];
        cases.push(("same account", {
            let mut l = login("acct-1");
            l["tokens"].as_object_mut().unwrap().remove("account_id");
            l
        }));
        for (why, updated) in cases {
            let refused = kept(&original, &updated).unwrap_err();
            assert!(refused.contains(why), "{why}: {refused}");
        }
        let refused = codex_login_kept(original.to_string().as_bytes(), b"{\"auth_mo").unwrap_err();
        assert!(refused.contains("not a JSON object"), "{refused}");
        // An API-key login is never written back.
        let key = json!({"auth_mode": "apikey", "OPENAI_API_KEY": "sk-x", "tokens": null});
        assert!(kept(&key, &key).unwrap_err().contains("never refreshes"));
    }

    #[test]
    fn the_logins_tokens_are_secrets_of_the_run() {
        let harness = CodexHarness {
            program: PathBuf::from("codex"),
            prompt: String::new(),
            model: None,
            effort: None,
            login: PathBuf::from("/nowhere/auth.json"),
        };
        let secrets = harness.login_secrets(login("acct-1").to_string().as_bytes());
        let values: Vec<&str> = secrets.iter().map(Secret::expose).collect();
        assert_eq!(
            values,
            ["id-SENTINEL", "access-SENTINEL", "refresh-SENTINEL"]
        );
        assert!(harness.login_secrets(b"not json").is_empty());
    }

    #[test]
    fn the_users_login_is_found_where_codex_looks() {
        let env = |vars: &[(&str, &str)]| {
            AgentEnv::new(
                vars.iter()
                    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        assert_eq!(
            user_login(&env(&[("HOME", "/home/op"), ("CODEX_HOME", "/data/codex")])),
            Some(PathBuf::from("/data/codex/auth.json"))
        );
        assert_eq!(
            user_login(&env(&[("HOME", "/home/op")])),
            Some(PathBuf::from("/home/op/.codex/auth.json"))
        );
        assert_eq!(user_login(&env(&[("PATH", "/usr/bin")])), None);
    }

    #[test]
    fn an_unconfined_or_logged_out_codex_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut harness = CodexHarness {
            program: PathBuf::from("codex"),
            prompt: String::new(),
            model: None,
            effort: None,
            login: dir.path().join("auth.json"),
        };
        let agent = AgentEnv::new([(OsString::from("PATH"), OsString::from("/usr/bin"))]).unwrap();
        let bare = agent.clone().without_confinement();
        let refused = harness.sandbox_needs(&bare).unwrap_err().to_string();
        assert!(refused.contains("read-only confinement"), "{refused}");
        let refused = harness.sandbox_needs(&agent).unwrap_err().to_string();
        assert!(refused.contains("`codex login`"), "{refused}");

        fs::write(&harness.login, "{}").unwrap();
        let needs = harness.sandbox_needs(&agent).unwrap();
        assert!(needs.read_only && needs.result_in_message);
        assert_eq!(
            needs.home,
            Some(HarnessHome {
                variable: "CODEX_HOME",
                login: harness.login.clone()
            })
        );
        assert_eq!(needs.login, None);
        harness.login = dir.path().to_owned();
        assert!(
            harness.sandbox_needs(&agent).is_err(),
            "a folder is no login"
        );
    }

    #[test]
    fn a_failure_says_what_codex_said_and_a_refused_login_names_the_fix() {
        let error = |status, message: &str| codex::Failure::Error {
            exit_code: Some(1),
            api_status: status,
            message: Some(message.to_owned()),
        };
        let text = describe(&error(Some(401), "unexpected status 401 Unauthorized"));
        assert!(
            text.contains("API status 401") && text.contains("`codex login`"),
            "{text}"
        );
        let long = "x".repeat(1000);
        let text = describe(&error(Some(400), &long));
        assert!(!text.contains("codex login"), "{text}");
        assert!(text.len() < 400, "{}", text.len());
        assert!(describe(&codex::Failure::NoThread).contains("standard error"));
    }

    /// OWL-317: a call to a collaboration tool refuses a completed run and
    /// is added to a failed run's reason; a usage limit stays one, and the
    /// usage is kept.
    #[test]
    fn a_critic_run_that_called_the_collaboration_tools_is_refused() {
        let run = |outcome: codex::Outcome, tools: &[&str]| codex::Run {
            exit_code: Some(0),
            outcome,
            usage: Some(owlshift_adapters::harness::Usage::default()),
            collaboration: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            stopped: false,
            malformed_lines: 0,
            oversized_lines: 0,
            stderr: Vec::new(),
        };
        let completed = || codex::Outcome::Completed { text: "{}".into() };

        let end = codex_end(run(completed(), &[]), None);
        assert_eq!(
            (end.status, end.message.as_deref()),
            (HarnessStatus::Completed, Some("{}"))
        );

        let end = codex_end(run(completed(), &["wait", "spawn_agent"]), None);
        let HarnessStatus::Failed(reason) = &end.status else {
            panic!("{:?}", end.status);
        };
        assert!(
            reason.contains("collaboration tools (wait, spawn_agent)"),
            "{reason}"
        );
        assert_eq!(end.message, None);
        assert!(end.usage.is_some());

        let failed = codex::Outcome::Failed(codex::Failure::Unfinished);
        let end = codex_end(run(failed, &["wait"]), None);
        let HarnessStatus::Failed(reason) = &end.status else {
            panic!("{:?}", end.status);
        };
        assert!(
            reason.starts_with("Codex's stream ended without the turn's end; ")
                && reason.contains("collaboration tools (wait)"),
            "{reason}"
        );

        let limit = |resets_at| codex::Outcome::UsageLimit { resets_at };
        let end = codex_end(run(limit(None), &["wait"]), None);
        assert_eq!(end.status, HarnessStatus::UsageLimit { resets_at: None });
        let reset = "2026-10-18T03:54:00Z".parse::<jiff::Timestamp>().unwrap();
        let end = codex_end(run(limit(Some(reset)), &["wait"]), None);
        assert_eq!(
            end.status,
            HarnessStatus::UsageLimit {
                resets_at: Some(reset)
            }
        );
        assert_eq!(end.message, None);

        // OWL-319: a run stopped at the call fails with the refusal alone,
        // however its end looked; a usage limit Codex reported stays one.
        let stopped = |outcome| codex::Run {
            stopped: true,
            ..run(outcome, &["wait"])
        };
        for outcome in [
            codex::Outcome::Failed(codex::Failure::Signal),
            codex::Outcome::Failed(codex::Failure::Unfinished),
            completed(),
        ] {
            let end = codex_end(stopped(outcome.clone()), None);
            assert_eq!(
                end.status,
                HarnessStatus::Failed(format!(
                    "{}; Owlshift stopped the run at that call",
                    collaboration_refusal(&["wait".to_owned()])
                )),
                "{outcome:?}"
            );
            assert_eq!(end.message, None);
        }
        let end = codex_end(stopped(limit(None)), None);
        assert_eq!(end.status, HarnessStatus::UsageLimit { resets_at: None });
        let end = codex_end(stopped(limit(Some(reset))), None);
        assert_eq!(
            end.status,
            HarnessStatus::UsageLimit {
                resets_at: Some(reset)
            }
        );
    }

    /// The helpers act only when run alone by [`helper`].
    fn helper_requested() -> bool {
        std::env::args().any(|arg| arg == "--exact")
    }

    /// The command running one of the helper tests below in a fresh copy of
    /// this test binary.
    fn helper(name: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            &format!("executor::codex::tests::{name}"),
            "--ignored",
            "--nocapture",
            "--quiet",
            "--test-threads=1",
        ]);
        command
    }

    /// The variable naming the heartbeat file of [`helper_heartbeat`].
    const HEARTBEAT: &str = "OWLSHIFT_TEST_HEARTBEAT";

    /// How long the helpers last unless stopped.
    const HELPER_LIFE: Duration = Duration::from_secs(60);

    /// Plays `codex` as a Node wrapper: starts a child that inherits its
    /// output, as the native binary does, waits until that child beats, then
    /// prints the start of the recording `critic_collaboration`, up to its
    /// `wait` item, and sleeps, as the runs that hung did (OWL-317).
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_collaborate() {
        if helper_requested() {
            let heartbeat = std::env::var_os(HEARTBEAT).unwrap();
            // It outlives this process unless the tree is stopped.
            drop(helper("helper_heartbeat").spawn().unwrap());
            let started = Instant::now();
            while fs::metadata(&heartbeat).map_or(0, |m| m.len()) == 0 {
                assert!(started.elapsed() < Duration::from_secs(30), "no heartbeat");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Raw, after a newline: libtest's own output may hold a line
            // still open.
            let mut out = io::stdout();
            out.write_all(
                concat!(
                    "\n",
                    r#"{"thread_id":"t","type":"thread.started"}"#,
                    "\n",
                    r#"{"type":"turn.started"}"#,
                    "\n",
                    r#"{"item":{"agents_states":{},"id":"item_1","prompt":null,"receiver_thread_ids":[],"sender_thread_id":"t","status":"in_progress","tool":"wait","type":"collab_tool_call"},"type":"item.started"}"#,
                    "\n",
                )
                .as_bytes(),
            )
            .unwrap();
            out.flush().unwrap();
            std::thread::sleep(HELPER_LIFE);
        }
    }

    /// Appends a byte to the heartbeat file every 20 ms.
    #[test]
    #[ignore = "helper, run by the tests below"]
    fn helper_heartbeat() {
        if helper_requested() {
            let path = std::env::var_os(HEARTBEAT).unwrap();
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            let started = Instant::now();
            while started.elapsed() < HELPER_LIFE {
                file.write_all(b".").unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// Ends a helper's run however the test ends: its tree stopped and
    /// withdrawn, its root reaped. Once only: whether the deadline counted.
    struct Reaped(Option<watch::Watchdog>, Child);

    impl Reaped {
        fn end(&mut self) -> bool {
            self.0
                .take()
                .is_some_and(|watchdog| watchdog.end(&mut self.1))
        }
    }

    impl Drop for Reaped {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// OWL-319: a critic run is stopped at its first collaboration item, its
    /// whole process tree with it, well before the deadline, and refused;
    /// the deadline does not count. Runs on the three platforms.
    #[test]
    fn a_critic_run_is_stopped_at_its_first_collaboration_call() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("files");
        fs::create_dir(&files).unwrap();
        let heartbeat = dir.path().join("heartbeat");
        let brief = Brief::parse(&format!(
            r#"{{"format":{},"role":"intake","project":"p",
                "ticket":{{"id":"T-1","title":"t","author":{{"name":"a","relation":"decider"}},"description":"d"}},
                "decider":"a","permissions":{{"level":"read_only","network":false,"browser":false}},
                "gate":[],"always_human":[],"result_path":"result.json"}}"#,
            owlshift_contracts::format::BRIEF_FORMAT
        ))
        .unwrap();
        let harness = CodexHarness {
            program: PathBuf::from("codex"),
            prompt: "Review.".to_owned(),
            model: None,
            effort: None,
            login: dir.path().join("auth.json"),
        };
        let mut command = helper("helper_collaborate");
        command
            .env(HEARTBEAT, &heartbeat)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, watchdog) = watch::spawn(&mut command, Duration::from_secs(120), None).unwrap();
        let stop = watchdog.run_stop();
        let mut reaped = Reaped(Some(watchdog), child);
        let (brief_file, result_file) = (files.join("brief.json"), files.join("result.json"));
        let run = HarnessRun {
            worktree: dir.path(),
            brief: &brief,
            brief_file: &brief_file,
            result_file: &result_file,
            stop: Some(&stop),
            session: None,
        };
        let mut log = RunLog::create(dir.path()).unwrap();
        let started = Instant::now();
        let watchdog = reaped.0.as_ref().unwrap();
        let end = harness
            .drive(&run, &mut watchdog.root(&mut reaped.1), &mut log)
            .unwrap();
        let elapsed = started.elapsed();

        // The heartbeat child stopped with the tree: nothing has stopped it
        // since but the run's own stop.
        std::thread::sleep(Duration::from_secs(1));
        let beats = fs::metadata(&heartbeat).unwrap().len();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            fs::metadata(&heartbeat).unwrap().len(),
            beats,
            "the heartbeat child outlived the stop"
        );
        assert!(beats > 0);
        assert!(elapsed < Duration::from_secs(30), "{elapsed:?}");
        assert!(!reaped.end(), "the deadline does not count");
        let HarnessStatus::Failed(reason) = &end.status else {
            panic!("{:?}", end.status);
        };
        assert!(
            reason.contains("collaboration tools (wait)")
                && reason.ends_with("Owlshift stopped the run at that call"),
            "{reason}"
        );
        assert_eq!(end.message, None);
    }

    #[test]
    fn the_prompt_ends_with_the_brief_and_the_last_message() {
        let prompt = prompt_with_brief_file("# Verify\n\n", Path::new("/tmp/run/brief.json"));
        assert!(
            prompt.starts_with(
                "# Verify\n\nThe brief of this run is the file `/tmp/run/brief.json`."
            )
        );
        assert!(prompt.contains("do not write it"));
    }
}
