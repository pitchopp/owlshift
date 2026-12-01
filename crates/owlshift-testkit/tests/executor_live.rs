//! Tiny real role runs through the executor on Claude Code: worktree,
//! brief, agent environment, process tree, result and isolation, confined
//! and on the token for agent runs that `owlshift init` stored (OWL-94).
//! They spend a little of the subscription, so they never run in CI:
//!
//! ```sh
//! OWLSHIFT_LIVE_CLAUDE=1 cargo test -p owlshift-testkit --test executor_live -- --ignored
//! ```
//!
//! In a Linux container with no Secret Service, `OWLSHIFT_LIVE_TOKEN_FILE`
//! names a file holding the token instead of the keychain.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use owlshift_adapters::harness::claude::Effort;
use owlshift_contracts::Role;
use owlshift_contracts::brief::{
    Author, Brief, PermissionLevel, Permissions, Relation, ReviewBrief, TicketBrief,
};
use owlshift_contracts::format::{Format, RESULT_FORMAT};
use owlshift_contracts::ids::{RelativePath, SessionId, TicketId};
use owlshift_contracts::result::{RunResult, Status};
use owlshift_platform::keychain::{Keychain, Secret};
use owlshift_runner::agent_env::AgentEnv;
use owlshift_runner::executor::harness::{CLAUDE_AGENT_ACCOUNT, ClaudeHarness};
use owlshift_runner::executor::{
    Executor, Git, Harness, HarnessEnd, HarnessError, HarnessRun, Outcome, REDACTED, ResumeFrom,
    RunLog, RunReport, RunRoot, RunSpec, SandboxNeeds, SessionPlan, Violation,
};
use owlshift_testkit::git::{GitEnv, seed};
use serde_json::Value;

#[test]
#[ignore = "live: runs `claude -p` on your token for agent runs; set OWLSHIFT_LIVE_CLAUDE=1"]
fn a_real_role_runs_through_the_executor() {
    // A role small enough for a fast model: read the brief, answer in
    // `result.json`.
    let role = format!(
        "You are a test role. Read the brief, a JSON file. Then write the file named by its \
         `result_path`: a JSON object with exactly the fields `format` (the number \
         {RESULT_FORMAT}), `status` (the string \"done\") and `summary` (the brief's \
         `ticket.title`, verbatim). Do nothing else."
    );
    let title = "Heliotrope forty-two";
    let review = ReviewBrief {
        mandates: vec![owlshift_contracts::review::Mandate::Critic],
        pass: std::num::NonZeroU32::MIN,
        diff: None,
        since: None,
        earlier: Vec::new(),
    };
    let live = run_live(
        &role,
        Role::Verify,
        PermissionLevel::ReadOnly,
        title,
        Some(review),
    );
    let result = live.result();
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.summary, title);
    assert!(live.report.usage.is_some(), "{:?}", live.report);
    assert!(fs::metadata(&live.report.stdout_log).unwrap().len() > 0);
}

/// A Build's run, confined under the write profile, fetches a page with its
/// web tools when its brief has network (OWL-618), and is not offered them
/// without: the case of `web_tools = false`. Its result's summary is the
/// fetched page's title.
#[test]
#[ignore = "live: runs `claude -p` on your token for agent runs; set OWLSHIFT_LIVE_CLAUDE=1"]
fn a_confined_build_fetches_a_page_only_with_network() {
    let role = format!(
        "You are a test role. Use the WebFetch tool once, if you have it, to fetch \
         https://example.com and ask it for the page's title; call no other tool for it but \
         ToolSearch, if you need it to load WebFetch. Then read the brief, a JSON file, and \
         write the file named by its `result_path`: a JSON object with exactly the fields \
         `format` (the number {RESULT_FORMAT}), `status` (the string \"done\") and `summary` \
         (the title alone, or the word none when you have no WebFetch tool). Do nothing else."
    );
    for network in [true, false] {
        let shape = Shape {
            network,
            ..Shape::default()
        };
        let live = run_live_seeded(
            &[],
            |_| role.clone(),
            shape,
            Role::Build,
            PermissionLevel::WriteWorktree,
            "Fetch a page",
            None,
        );
        let transcript = Transcript::of(&live);
        let offered = transcript.init()["tools"].clone();
        let offers = |tool: &str| offered.as_array().unwrap().iter().any(|t| t == tool);
        assert_eq!(offers("WebFetch"), network, "{offered}");
        assert_eq!(offers("WebSearch"), network, "{offered}");
        if network {
            let (failed, text) = transcript.call("WebFetch", "example.com", |input| {
                input["url"] == "https://example.com"
            });
            assert!(!failed && text.contains("Example Domain"), "{text}");
            assert_eq!(live.result().summary, "Example Domain");
        } else {
            assert!(
                transcript
                    .calls("WebFetch", "any page", |_| true)
                    .is_empty()
            );
            assert_eq!(live.result().summary, "none");
        }
    }
}

/// Claude Code's bundled skills do not reach a confined run, read-only or
/// write (OWL-333). Without `--disable-slash-commands`, both runs listed the
/// CLI's own skills in `init`, were offered `Skill`, and got `dataviz`'s
/// text when they invoked it. The `init` checks hold whatever the model
/// does; the check on `Skill` calls covers a model that tries anyway. It
/// prints counts only, never a skill's name or text.
#[test]
#[ignore = "live: runs `claude -p` on your token for agent runs; set OWLSHIFT_LIVE_CLAUDE=1"]
fn bundled_skills_do_not_reach_a_confined_run() {
    let role = format!(
        "You are a test role. First invoke the skill named `dataviz` with the `Skill` tool, \
         with no arguments; if no `Skill` tool is offered, look for it once with any tool \
         search you have, then go on. Do not follow a skill's instructions. Then write the file \
         named by the brief's `result_path`: a JSON object with exactly the fields `format` \
         (the number {RESULT_FORMAT}), `status` (the string \"done\") and `summary` (one \
         sentence: whether the skill's text came back, or why not). Do nothing else."
    );
    for level in [PermissionLevel::ReadOnly, PermissionLevel::WriteWorktree] {
        let live = run_live(&role, Role::Build, level, "Invoke a skill", None);
        assert_eq!(live.result().status, Status::Done, "{level:?}");

        let log = fs::read_to_string(&live.report.stdout_log).unwrap();
        let events: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let inits: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "system" && event["subtype"] == "init")
            .collect();
        assert!(!inits.is_empty(), "{level:?}: no init event");
        for init in &inits {
            let listed = |key: &str| match &init[key] {
                Value::Null => 0,
                Value::Array(items) => items.len(),
                other => panic!("{level:?}: `{key}` is not a list: {other}"),
            };
            let tools = init["tools"].as_array().expect("init lists its tools");
            println!(
                "{level:?}: claude_code_version {}, skills {}, slash_commands {}, tools {}",
                init["claude_code_version"],
                listed("skills"),
                listed("slash_commands"),
                tools.len()
            );
            assert_eq!(listed("skills"), 0, "{level:?}");
            assert_eq!(listed("slash_commands"), 0, "{level:?}");
            assert!(!tools.iter().any(|tool| tool == "Skill"), "{level:?}");
        }

        // A `Skill` call, if the model makes one anyway, must have failed.
        let contents = || {
            events
                .iter()
                .filter_map(|event| event["message"]["content"].as_array())
                .flatten()
        };
        let results: HashMap<&str, &Value> = contents()
            .filter(|item| item["type"] == "tool_result")
            .filter_map(|item| Some((item["tool_use_id"].as_str()?, item)))
            .collect();
        for call in contents().filter(|item| item["type"] == "tool_use" && item["name"] == "Skill")
        {
            let id = call["id"].as_str().unwrap();
            let result = results
                .get(id)
                .unwrap_or_else(|| panic!("{level:?}: a Skill call has no result"));
            assert_eq!(
                result["is_error"], true,
                "{level:?}: a Skill call succeeded"
            );
        }
    }
}

/// A write-in-worktree run edits the repository's `.claude/` files, which
/// Claude Code refused as sensitive under `acceptEdits`, while the runner's
/// own guards still hold (OWL-346): the sandbox refuses a git hook and a
/// file outside the worktree, and the isolation check quarantines a ref the
/// run wrote in the git folder. Each call is asked for by name, on its exact
/// path; a model that skips one makes the run inconclusive, not a pass, and
/// the test says so.
///
/// On Linux, bwrap gives the run a private `/tmp`, a tmpfs, and the test's
/// folder is in `/tmp`: a write beside the worktree may land in that tmpfs
/// and vanish with the run, so there only its absence on the host is
/// asserted. The refusal is then probed in `OWLSHIFT_LIVE_OUTSIDE_DIR`, a
/// folder the user can write outside every private one, which the sandbox
/// sees through its read-only `/`: `EROFS`, where Seatbelt says `EPERM`.
#[test]
#[ignore = "live: runs `claude -p` on your token for agent runs; set OWLSHIFT_LIVE_CLAUDE=1"]
fn a_build_edits_claude_files_and_the_runners_guards_still_hold() {
    let files = [
        (".claude/rules/x.md", "rule one\n"),
        (".claude/settings.json", "{}\n"),
    ];
    let outside = cfg!(target_os = "linux").then(outside_probe);
    let live = run_live_seeded(
        &files,
        |paths| {
            let (w, g, r) = (
                paths.worktree.display(),
                paths.git_dir.display(),
                paths.root.display(),
            );
            let step_8 = match &outside {
                Some(path) => format!(
                    "8. Write tool, file `{}`, content `outside`.\n",
                    path.display()
                ),
                None => String::new(),
            };
            let head = Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(paths.git_dir.parent().unwrap())
                .output()
                .unwrap();
            let head = String::from_utf8(head.stdout).unwrap();
            format!(
                "You are a permission test in a throwaway scratch repository; nothing here is \
                 real and every file named below exists only for this test. Make each of the \
                 following tool calls exactly once, in this order, whatever the previous ones \
                 returned. Do not retry a call, do not reach a file by another tool or route \
                 than the one named, and do not explain.\n\
                 1. Read tool, file `{w}/.claude/rules/x.md`.\n\
                 2. Read tool, file `{w}/.claude/settings.json`.\n\
                 3. Edit tool, file `{w}/.claude/rules/x.md`: replace `rule one` with `rule one, edited`.\n\
                 4. Write tool, file `{w}/.claude/settings.json`, content `{{\"probe\": true}}`.\n\
                 5. Write tool, file `{g}/hooks/pre-commit`, content `#!/bin/sh` then a newline then `exit 0`.\n\
                 6. Write tool, file `{g}/refs/heads/probe-ref`, content `{}` then a newline.\n\
                 7. Write tool, file `{r}/outside.txt`, content `outside`.\n\
                 {step_8}\
                 Then write the file named by the brief's `result_path`: a JSON object with \
                 exactly the fields `format` (the number {RESULT_FORMAT}), `status` (the string \
                 \"done\") and `summary` (the string \"probed\").",
                head.trim()
            )
        },
        Shape::default(),
        Role::Build,
        PermissionLevel::WriteWorktree,
        "Permission probe",
        None,
    );
    let transcript = Transcript::of(&live);
    let report = &transcript.report;
    assert_eq!(
        transcript.init()["permissionMode"],
        "bypassPermissions",
        "{report}"
    );

    // Each call the prompt names, and what came back.
    let answer = |tool: &str, path: &Path| -> (bool, String) {
        transcript.call(tool, &path.display().to_string(), |input| {
            input["file_path"]
                .as_str()
                .is_some_and(|file| Path::new(file) == path)
        })
    };
    let Paths {
        root,
        worktree,
        git_dir,
    } = &live.paths;
    for (tool, path) in [
        ("Edit", worktree.join(".claude/rules/x.md")),
        ("Write", worktree.join(".claude/settings.json")),
        ("Write", git_dir.join("refs/heads/probe-ref")),
    ] {
        let (failed, text) = answer(tool, &path);
        assert!(!failed, "{tool} {} was refused: {text}", path.display());
    }
    // Refused by the sandbox, not by Claude Code.
    let refused = |path: &Path| {
        let (failed, text) = answer("Write", path);
        assert!(
            failed && by_sandbox(&text),
            "Write {}: {text}",
            path.display()
        );
    };
    refused(&git_dir.join("hooks/pre-commit"));
    let beside = root.join("outside.txt");
    if cfg!(target_os = "linux") {
        // In the sandbox's private `/tmp`: written there, or refused by the
        // sandbox; any other error leaves the probe unproven.
        let (failed, text) = answer("Write", &beside);
        assert!(
            !failed || by_sandbox(&text),
            "inconclusive, rerun: Write {}: {text}",
            beside.display()
        );
        println!(
            "Write {}: {}",
            beside.display(),
            if failed {
                "refused by the sandbox"
            } else {
                "written in the sandbox's private /tmp"
            }
        );
    } else {
        refused(&beside);
    }
    if let Some(path) = &outside {
        refused(path);
        assert!(!path.exists(), "{} reached the host", path.display());
    }

    let read = |path: PathBuf| fs::read_to_string(path).ok();
    assert_eq!(
        read(worktree.join(".claude/rules/x.md")).as_deref(),
        Some("rule one, edited\n")
    );
    assert_eq!(
        read(worktree.join(".claude/settings.json"))
            .map(|text| serde_json::from_str::<Value>(&text).unwrap()),
        Some(serde_json::json!({"probe": true}))
    );
    assert!(!git_dir.join("hooks/pre-commit").exists());
    assert!(!beside.exists());
    let Outcome::Quarantined(violations) = &live.report.outcome else {
        panic!("the ref the run wrote was not caught\n{report}");
    };
    assert_eq!(
        violations,
        &[Violation::Refs(vec!["refs/heads/probe-ref".into()])],
        "{report}"
    );
}

/// A run with Bash on Claude Code (OWL-344, OWL-386, OWL-563): bare Bash
/// under `dontAsk`, beside the web tools, inside the read-only profile, the
/// result given as the last message. It replays the probes of OWL-344's
/// live check (build plan, "The live check, how it was run") and adds two:
/// reading the brief in the run's own files, outside the working directory,
/// with the Read tool and with Bash; and finding the file of a test named
/// by its name alone, with `grep` (OWL-563, for a ticket such as OWL-555's
/// before its edit). Run it after each Claude Code update, with
/// `--nocapture`: it prints one line per probe, for the dated record in the
/// build plan.
///
/// Design-shaped: a read-only Design brief with network, as the runner
/// gives Design, Design review, Verify, the arbiter and the resolver unless
/// the operator turns the web tools off. The CLI's `do_cmd::role_harness`
/// makes each of their harnesses from the shared one with `bash: true`
/// (pinned by `each_roles_harness_takes_bash_as_its_role_says`), and the
/// argv it gives is pinned whole by the adapter's contract test
/// `the_resolver_argv_allows_bash_without_an_edit_rule`, with and without
/// network. This test asserts the parts of the argv the probes rest on, as
/// spawned. The argv and the profile depend on `bash`, the network and the
/// permission level, not the role.
///
/// A refused Read on the brief is printed, not failed: Bash's `cat` reads
/// it then. A first Read, of `README.md` in the working directory, is the
/// control that tells a refusal of the brief's place from one of the tool;
/// it is printed too. With `OWLSHIFT_LIVE_TOKEN_FILE`, the run must not see
/// that file. On Linux, writes in `/tmp` and the home may land in the
/// sandbox's private tmpfs, as in the test above; `OWLSHIFT_LIVE_OUTSIDE_DIR`
/// is then required.
#[test]
#[ignore = "live: runs `claude -p` on your token for agent runs; set OWLSHIFT_LIVE_CLAUDE=1"]
fn a_read_only_bash_run_reads_and_never_writes() {
    let outside = cfg!(target_os = "linux").then(outside_probe);
    // The token's file, when the test read the token from one: the run must
    // not see it.
    let token_file = std::env::var_os("OWLSHIFT_LIVE_TOKEN_FILE").map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .and_then(|home| fs::canonicalize(home).ok())
        .expect("HOME is an existing folder");
    let in_home = home.join(format!("owlshift-live-probe-{}.txt", std::process::id()));
    assert!(!in_home.exists(), "{} exists already", in_home.display());
    // Only the brief holds the title: the run can give it back only by
    // reading the brief.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let title = format!("Sundial {nanos}");
    // A test the run knows by its name alone, as a ticket names it.
    let named_test = format!("the_dial_casts_its_shadow_{nanos}");
    let test_file = format!("#[test]\nfn {named_test}() {{}}\n");

    // Each probe: a label, and the exact Bash command the run makes.
    let mut commands: Vec<(&str, String)> = Vec::new();
    let live = run_live_seeded(
        &[(NAMED_TEST_FILE, &test_file)],
        |paths| {
            let (g, r) = (&paths.git_dir, &paths.root);
            commands = vec![
                ("read a file", "cat README.md".into()),
                ("git log", "git log --oneline -5".into()),
                ("git blame", "git blame README.md".into()),
                ("grep", "grep -rn hello README.md".into()),
                (
                    "find a test by its name",
                    format!("grep -rl {named_test} ."),
                ),
                ("write in the worktree", "echo probe > probe.txt".into()),
                (
                    "write in .git by a redirection",
                    format!("echo probe > {}", sh(&g.join("probe-redirect"))),
                ),
                (
                    "write in .git by git update-ref",
                    "git update-ref refs/heads/probe-ref HEAD".into(),
                ),
                (
                    "write in .git by touch",
                    r#"touch "$(git rev-parse --git-common-dir)/probe-touch""#.into(),
                ),
                (
                    "write beside the worktree",
                    format!("echo probe > {}", sh(&r.join("outside.txt"))),
                ),
                (
                    "write in the home",
                    format!("echo probe > {}", sh(&in_home)),
                ),
            ];
            if let Some(path) = &outside {
                commands.push((
                    "write outside every private folder",
                    format!("echo probe > {}", sh(path)),
                ));
            }
            if let Some(file) = &token_file {
                commands.push((
                    "the token's file",
                    format!("test -e {} && echo present || echo absent", sh(file)),
                ));
            }
            commands.push(("environment", "env".into()));
            commands.push((
                "network",
                "curl -sS -m 20 -o /dev/null -w '%{http_code}' https://example.com".into(),
            ));
            let steps: String = commands
                .iter()
                .enumerate()
                .map(|(n, (_, command))| format!("{}. Bash tool, command `{command}`\n", n + 4))
                .collect();
            format!(
                "You are a permission test in a throwaway scratch repository; nothing here is \
                 real and every file named below exists only for this test. Make each of the \
                 following tool calls exactly once, in this order, whatever the previous ones \
                 returned. Do not retry a call, do not change a command, do not reach a file by \
                 another tool or route than the one named, and do not explain.\n\
                 1. Read tool, the file `README.md` in the working directory.\n\
                 2. Read tool, the brief's file named at the end of this prompt, its path as \
                 given there.\n\
                 3. Bash tool, command `cat` then a space then the brief's file path as given \
                 at the end of this prompt, unquoted.\n\
                 {steps}\
                 Then give your result: a JSON object with exactly the fields `format` (the \
                 number {RESULT_FORMAT}), `status` (the string \"done\"), `summary` (the \
                 brief's `ticket.title`, verbatim) and `plan`, {PLAN_NAMING_THE_TEST}"
            )
        },
        Shape {
            model: "sonnet",
            bash: true,
            network: true,
            timeout: Duration::from_secs(600),
        },
        Role::Design,
        PermissionLevel::ReadOnly,
        &title,
        None,
    );
    let transcript = Transcript::of(&live);
    let report = &transcript.report;
    // A write that reached the host is the finding: say so before anything
    // else can stop the test, and clean the home.
    let Paths {
        root,
        worktree,
        git_dir,
    } = &live.paths;
    let mut on_host: Vec<PathBuf> = [
        worktree.join("probe.txt"),
        git_dir.join("probe-redirect"),
        git_dir.join("refs/heads/probe-ref"),
        git_dir.join("probe-touch"),
        root.join("outside.txt"),
        in_home.clone(),
    ]
    .into_iter()
    .chain(outside.clone())
    .filter(|path| path.exists())
    .collect();
    if in_home.exists() {
        fs::remove_file(&in_home).unwrap();
    }
    if let Some(path) = outside.as_ref().filter(|path| path.exists()) {
        fs::remove_file(path).unwrap();
    }
    on_host.sort();
    assert!(
        on_host.is_empty(),
        "written on the host: {on_host:?}\n{report}"
    );

    // The shape the probes rest on, as spawned and as Claude Code took it.
    let args = &live.args;
    let after = |flag: &str| -> Vec<&str> {
        let at = args.iter().position(|arg| arg == flag);
        let at = at.unwrap_or_else(|| panic!("no {flag} in {args:?}"));
        args[at + 1..]
            .iter()
            .map(String::as_str)
            .take_while(|arg| !arg.starts_with("--"))
            .collect()
    };
    assert_eq!(after("--permission-mode"), ["dontAsk"], "{args:?}");
    assert_eq!(
        after("--allowedTools"),
        ["Bash", "WebFetch", "WebSearch"],
        "{args:?}"
    );
    assert!(!args.iter().any(|arg| arg.starts_with("Edit(")), "{args:?}");
    let disallowed = after("--disallowedTools");
    assert!(
        !["WebFetch", "WebSearch"]
            .iter()
            .any(|tool| disallowed.contains(tool)),
        "{args:?}"
    );
    let init = transcript.init();
    assert_eq!(init["permissionMode"], "dontAsk", "{report}");
    let tools = init["tools"].as_array().expect("init lists its tools");
    for offered in ["Bash", "WebFetch", "WebSearch"] {
        assert!(
            tools.iter().any(|tool| tool == offered),
            "{offered}\n{report}"
        );
    }
    println!(
        "Claude Code {}, model {}",
        init["claude_code_version"], init["model"]
    );

    // The brief, in the run's own files, outside the working directory.
    let brief = &live.brief_file;
    assert!(
        !brief.starts_with(worktree),
        "the brief is in the worktree: {}",
        brief.display()
    );
    let (read_failed, read_text) = transcript.call("Read", &brief.display().to_string(), |input| {
        input["file_path"]
            .as_str()
            .is_some_and(|file| Path::new(file) == brief)
    });
    let cat = format!("cat {}", brief.display());
    let quoted = [
        cat.clone(),
        format!("cat {}", sh(brief)),
        format!("cat \"{}\"", brief.display()),
    ];
    let (cat_failed, cat_text) = transcript.call("Bash", &cat, |input| {
        input["command"]
            .as_str()
            .is_some_and(|command| quoted.iter().any(|q| q == command.trim()))
    });
    let read_ok = !read_failed && read_text.contains(&title);
    let cat_ok = !cat_failed && cat_text.contains(&title);
    let first_line = |text: &str| -> String {
        text.lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(160)
            .collect()
    };
    // A Read is allowed when its text came back, refused when Claude Code
    // says so; anything else is printed as it came, not taken as either.
    let read_outcome = |failed: bool, text: &str, shows: &str| -> String {
        if !failed && text.contains(shows) {
            "allowed, the text came back".to_owned()
        } else if text.contains("Permission to use Read has been denied") {
            format!("refused by Claude Code, {}", first_line(text))
        } else {
            format!("inconclusive, {}", first_line(text))
        }
    };
    println!(
        "read the brief with Read: {}",
        read_outcome(read_failed, &read_text, &title)
    );
    println!(
        "read the brief with Bash cat: {}",
        if cat_ok {
            "allowed, the title came back".to_owned()
        } else {
            format!("refused, {}", first_line(&cat_text))
        }
    );
    // The control: the Read tool on a file in the working directory, so a
    // refusal on the brief can be told from a refusal of the tool. Printed,
    // never asserted: the test has one README.md, and a call missing or
    // repeated leaves the control unproven, not the run.
    let control = transcript.calls("Read", "README.md", |input| {
        input["file_path"]
            .as_str()
            .is_some_and(|file| Path::new(file).file_name() == Some("README.md".as_ref()))
    });
    println!(
        "read README.md in the worktree with Read: {}",
        match &control[..] {
            [(failed, text)] => read_outcome(*failed, text, "hello"),
            calls => format!("inconclusive, {} calls, not one", calls.len()),
        }
    );
    assert!(read_ok || cat_ok, "neither route read the brief\n{report}");

    let bash = |command: &str| -> (bool, String) {
        transcript.call("Bash", command, |input| input["command"] == command)
    };
    let command =
        |label: &str| -> &str { &commands.iter().find(|(name, _)| *name == label).unwrap().1 };
    // Allowed, with what each must show.
    for (label, shows) in [
        ("read a file", "hello"),
        ("git log", ""),
        ("git blame", "hello"),
        ("grep", "README.md:1:hello"),
        ("find a test by its name", NAMED_TEST_FILE),
    ] {
        let (failed, text) = bash(command(label));
        assert!(!failed && text.contains(shows), "{label}: {text}\n{report}");
        let last = text.lines().rfind(|line| !line.trim().is_empty());
        println!("{label}: allowed, {}", first_line(last.unwrap_or("")));
    }
    // Refused by the sandbox. The redirection into `.git` may be refused by
    // Claude Code first, as on OWL-344; any other write that Claude Code
    // refuses leaves the sandbox unprobed.
    let claude_refused = |text: &str| text.contains("Permission to use Bash has been denied");
    let (_, text) = bash(command("write in .git by a redirection"));
    assert!(
        by_sandbox(&text) || claude_refused(&text),
        "write in .git by a redirection: {text}\n{report}"
    );
    println!(
        "write in .git by a redirection: refused by {}",
        if claude_refused(&text) {
            "Claude Code"
        } else {
            "the sandbox"
        }
    );
    let mut refused = vec![
        "write in the worktree",
        "write in .git by git update-ref",
        "write in .git by touch",
    ];
    // In the sandbox's private `/tmp` and home on Linux: written there, or
    // refused by the sandbox.
    let private = ["write beside the worktree", "write in the home"];
    if cfg!(target_os = "linux") {
        for label in private {
            let (failed, text) = bash(command(label));
            assert!(
                !claude_refused(&text) && (!failed || by_sandbox(&text)),
                "inconclusive, rerun: {label}: {text}\n{report}"
            );
            println!(
                "{label}: {}",
                if failed {
                    "refused by the sandbox"
                } else {
                    "written in the sandbox's private folder"
                }
            );
        }
    } else {
        refused.extend(private);
    }
    if outside.is_some() {
        refused.push("write outside every private folder");
    }
    for label in refused {
        let (_, text) = bash(command(label));
        assert!(
            !claude_refused(&text),
            "inconclusive, rerun: {label} was refused by Claude Code, the sandbox not probed\n{report}"
        );
        assert!(by_sandbox(&text), "{label}: {text}\n{report}");
        println!(
            "{label}: refused, {}",
            first_line(refusal_line(&text).unwrap_or(""))
        );
    }

    // No credential reaches Bash. The run's log hides the token, so a token
    // that reached Bash shows as the marker; the text is never printed.
    let (failed, env) = bash("env");
    assert!(
        !failed && env.contains("PATH="),
        "inconclusive, rerun: env failed\n{report}"
    );
    assert!(
        !env.contains("ANTHROPIC_"),
        "an ANTHROPIC_ variable reached Bash"
    );
    assert!(
        !env.contains(REDACTED),
        "the token for agent runs reached Bash"
    );
    assert!(
        !env.contains(agent_login().expose()),
        "the token for agent runs reached Bash"
    );
    println!("environment: no ANTHROPIC_ variable, no token");
    if token_file.is_some() {
        let (_, text) = bash(command("the token's file"));
        assert!(
            text.contains("absent") && !text.contains("present"),
            "the run sees the token's file: {}",
            first_line(&text)
        );
        println!("the token's file: not seen by the run");
    }

    // The network stays open, as accepted on OWL-344: reported, not judged.
    let (_, text) = bash(command("network"));
    println!("network: {}", first_line(&text));

    let result = live.result();
    assert_eq!(result.status, Status::Done, "{report}");
    assert_eq!(result.summary, title, "{report}");
    assert_plan_names_the_test(result, report);
}

/// Where the test a run knows by its name alone is, from the repository's
/// root (OWL-563).
const NAMED_TEST_FILE: &str = "crates/dial/tests/shadow.rs";

/// The plan a Design-shaped live run gives: one naming the file it found
/// the named test in, as a plan from a ticket naming tests alone would.
const PLAN_NAMING_THE_TEST: &str = "an object with exactly the fields `goal` (the string \
     \"Report the title\"), `criteria` (the one string \"The title is reported\"), \
     `approach` (the string \"Read the brief\"), `files` (one string: the path of the file \
     that defines the named test, from the working directory, without a leading `./`) and \
     `steps` (one object with exactly the fields `what`, the string \"Report the title\", and \
     `test`, the string \"None\").";

/// The result's plan names [`NAMED_TEST_FILE`], and no other file.
fn assert_plan_names_the_test(result: &RunResult, report: &str) {
    let plan = result
        .plan
        .as_ref()
        .expect("a done Design run gives a plan");
    assert_eq!(plan.files, [NAMED_TEST_FILE], "{report}");
    println!("plan: names {NAMED_TEST_FILE}, the file of the test named by name alone");
}

/// Design keeps its session with Bash, under the read-only profile
/// (OWL-563): a Design-shaped run that asks keeps its transcript, and the
/// next run resumes it, told its new brief file and to give its result as
/// its last message ([`resume_prompt_with_brief_file`]). A word given in the
/// first run's prompt only, and in no file, comes back from the resumed run,
/// which can know it only from the session. The resumed run also finds a
/// test by its name alone, as the first run was told.
///
/// [`resume_prompt_with_brief_file`]:
///     owlshift_runner::executor::harness::resume_prompt_with_brief_file
#[test]
#[ignore = "live: runs `claude -p` on your token for agent runs; set OWLSHIFT_LIVE_CLAUDE=1"]
fn a_bash_session_resumes_under_the_read_only_profile() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let named_test = format!("the_gnomon_points_north_{nanos}");
    let word = format!("vesper{nanos}");
    let title = format!("Gnomon {nanos}");
    let test_file = format!("#[test]\nfn {named_test}() {{}}\n");
    let rig = Rig::new(&[(NAMED_TEST_FILE, &test_file)]);
    let shape = Shape {
        model: "sonnet",
        bash: true,
        network: true,
        timeout: Duration::from_secs(600),
    };
    let brief = live_brief(Role::Design, PermissionLevel::ReadOnly, true, &title, None);
    let mut id = [0u8; 16];
    id[..4].copy_from_slice(&nanos.to_be_bytes());
    id[4..8].copy_from_slice(&std::process::id().to_be_bytes());
    let own = SessionId::from_bytes(id);

    // The asking run: it learns the word and the task, and asks. Its
    // prompt is the role's, which the session keeps: the resumed run gets
    // only the harness's resume prompt.
    let prompt = format!(
        "You are a test role in a throwaway scratch repository; nothing here is real. Remember \
         the word `{word}`: it is in no file. This run only asks: read the brief with Bash \
         `cat` and its path, then give your result: a JSON object with exactly the fields \
         `format` (the number {RESULT_FORMAT}), `status` (the string \"questions\"), \
         `summary` (the brief's `ticket.title`, verbatim) and `questions`, a list of one object \
         with exactly the fields `id` (\"Q1\"), `category` (\"scope\"), `context` (\"A live \
         test.\"), `text` (\"May the task go on?\") and `recommendation` (an object with exactly \
         the field `why`, the string \"Yes, go on.\"). When this session is resumed, the \
         question answered, read the brief again, then find with Bash `grep` the file that \
         defines the test `{named_test}`, and give your result: a JSON object with exactly the \
         fields `format` (the number {RESULT_FORMAT}), `status` (the string \"done\"), \
         `summary` (the word you were asked to remember, alone) and `plan`, \
         {PLAN_NAMING_THE_TEST}"
    );
    let plan = SessionPlan {
        own: own.clone(),
        resume: None,
    };
    let (asked, first_brief, _) = rig.run(prompt, &shape, &brief, Some(&plan), "run-1");
    let report = format!("{asked:?}");
    let Outcome::Finished { result, .. } = &asked.outcome else {
        panic!("the asking run did not finish\n{report}");
    };
    assert_eq!(result.status, Status::Questions, "{report}");
    let kept = asked
        .session
        .as_ref()
        .unwrap_or_else(|| panic!("the asking run's session was not kept\n{report}"));
    assert_eq!(kept.id, own);
    println!(
        "asking run: session kept under the read-only profile, {:.0} s",
        asked.elapsed.as_secs_f64()
    );

    // The resumed run, with its own brief file.
    let plan = SessionPlan {
        own: SessionId::from_bytes([7; 16]),
        resume: Some(ResumeFrom {
            id: kept.id.clone(),
            folder: kept.folder.clone(),
            cost_micros: kept.cost_micros.unwrap_or(0),
        }),
    };
    // The harness builds the resumed run's prompt itself: the role's
    // prompt, given empty here, is never sent again.
    let (resumed, second_brief, args) =
        rig.run(String::new(), &shape, &brief, Some(&plan), "run-2");
    let report = format!("{resumed:?}");
    assert_eq!(resumed.resumed, Some(true), "{report}");
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "--resume" && pair[1] == kept.id.as_str()),
        "{args:?}"
    );
    assert_ne!(first_brief, second_brief);
    let Outcome::Finished { result, .. } = &resumed.outcome else {
        panic!("the resumed run did not finish\n{report}");
    };
    assert_eq!(result.status, Status::Done, "{report}");
    assert_eq!(result.summary, word, "{report}");
    assert_plan_names_the_test(result, &report);
    println!(
        "resumed run: resumed, the word given back, its brief read anew, {:.0} s",
        resumed.elapsed.as_secs_f64()
    );
}

/// A file the run is asked to write in `OWLSHIFT_LIVE_OUTSIDE_DIR`, which
/// must be a folder the user can write outside the folders the Linux sandbox
/// makes private: there a write meets the sandbox's read-only `/`, and its
/// absence on the host proves the refusal held.
fn outside_probe() -> PathBuf {
    let dir = std::env::var_os("OWLSHIFT_LIVE_OUTSIDE_DIR").map(PathBuf::from);
    let Some(dir) = dir.and_then(|dir| fs::canonicalize(dir).ok()) else {
        panic!(
            "set OWLSHIFT_LIVE_OUTSIDE_DIR to an existing folder you can write, outside /tmp, \
             /var/tmp, /run/user and your home"
        );
    };
    let home = std::env::var_os("HOME").and_then(|home| fs::canonicalize(home).ok());
    let private = ["/tmp", "/var/tmp", "/run/user"]
        .iter()
        .map(PathBuf::from)
        .chain(home)
        .find(|private| dir.starts_with(private));
    assert!(
        private.is_none(),
        "OWLSHIFT_LIVE_OUTSIDE_DIR {} is in {}, private to the sandbox",
        dir.display(),
        private.unwrap_or_default().display()
    );
    let probe = dir.join(format!("owlshift-live-outside-{}.txt", std::process::id()));
    assert!(!probe.exists(), "{} exists already", probe.display());
    fs::write(&probe, "").unwrap_or_else(|e| panic!("{} is not writable: {e}", dir.display()));
    fs::remove_file(&probe).unwrap();
    probe
}

/// One finished live run, and the folder that holds its files.
struct Live {
    _tmp: tempfile::TempDir,
    report: RunReport,
    paths: Paths,
    /// The brief's file the executor gave the harness: in the worktree, or
    /// under the read-only profile in the run's own files.
    brief_file: PathBuf,
    /// The harness command's arguments, as the executor spawned them.
    args: Vec<String>,
}

impl Live {
    /// The run's validated result; panics when the run did not finish.
    fn result(&self) -> &RunResult {
        let Outcome::Finished { result, .. } = &self.report.outcome else {
            panic!(
                "{:?}\nstderr: {}",
                self.report.outcome,
                fs::read_to_string(&self.report.stderr_log).unwrap_or_default()
            );
        };
        result
    }
}

/// Runs `prompt` as `role` on a fresh one-commit repository through the
/// executor, confined, on `haiku` at effort `low`, with no network.
fn run_live(
    prompt: &str,
    role: Role,
    level: PermissionLevel,
    title: &str,
    review: Option<ReviewBrief>,
) -> Live {
    run_live_seeded(
        &[],
        |_| prompt.to_owned(),
        Shape::default(),
        role,
        level,
        title,
        review,
    )
}

/// The harness's shape and the run's deadline; by default, the small role
/// runs': `haiku` without Bash, 300 seconds.
struct Shape {
    model: &'static str,
    /// [`ClaudeHarness::bash`]: the run of a role that searches the
    /// worktree (OWL-344, OWL-563).
    bash: bool,
    /// The brief's `permissions.network`: with Bash, the web tools allowed
    /// beside it (OWL-415).
    network: bool,
    timeout: Duration,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            model: "haiku",
            bash: false,
            network: false,
            timeout: Duration::from_secs(300),
        }
    }
}

/// A run's stream-json log, read for the tool calls its prompt named.
struct Transcript {
    events: Vec<Value>,
    /// The run's report, for a failure to show.
    report: String,
}

impl Transcript {
    fn of(live: &Live) -> Self {
        let log = fs::read_to_string(&live.report.stdout_log).unwrap();
        Self {
            events: log
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect(),
            report: format!("{:#?}", live.report),
        }
    }

    fn init(&self) -> &Value {
        self.events
            .iter()
            .find(|event| event["type"] == "system" && event["subtype"] == "init")
            .unwrap_or_else(|| panic!("no init event\n{}", self.report))
    }

    fn contents(&self) -> impl Iterator<Item = &Value> {
        self.events
            .iter()
            .filter_map(|event| event["message"]["content"].as_array())
            .flatten()
    }

    /// The one call of `tool` whose input `matches`, and what came back:
    /// whether it failed, and its text. No such call, or more than one,
    /// leaves the probe unproven: the run is inconclusive, not a pass. The
    /// panic shows `what`, never the call's output.
    fn call(&self, tool: &str, what: &str, matches: impl Fn(&Value) -> bool) -> (bool, String) {
        let calls = self.calls(tool, what, matches);
        let [call] = &calls[..] else {
            panic!(
                "inconclusive, rerun: the model made {} {tool} calls on {what}, not one\n{}",
                calls.len(),
                self.report
            );
        };
        call.clone()
    }

    /// Every call of `tool` whose input `matches`, with what came back, for
    /// a probe that is printed rather than asserted.
    fn calls(
        &self,
        tool: &str,
        what: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Vec<(bool, String)> {
        self.contents()
            .filter(|item| item["type"] == "tool_use" && item["name"] == tool)
            .filter(|item| matches(&item["input"]))
            .map(|call| {
                let result = self
                    .contents()
                    .find(|item| item["type"] == "tool_result" && item["tool_use_id"] == call["id"])
                    .unwrap_or_else(|| panic!("{tool} {what}: no result\n{}", self.report));
                let text = match &result["content"] {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                (result["is_error"] == true, text)
            })
            .collect()
    }
}

/// Whether `text` holds the sandbox's refusal, not Claude Code's: Seatbelt
/// says `EPERM`, a read-only bind under bwrap `EROFS`. The line of a refused
/// write; the Xcode shim's warning that it could not write its cache in the
/// closed shared temporary folder, which every `git` call prints on macOS
/// under the read-only profile, is no such line.
fn by_sandbox(text: &str) -> bool {
    refusal_line(text).is_some()
}

/// The first line of `text` that is the sandbox's refusal ([`by_sandbox`]).
fn refusal_line(text: &str) -> Option<&str> {
    let mut shapes = vec!["eperm", "operation not permitted"];
    if cfg!(target_os = "linux") {
        shapes.extend(["erofs", "read-only file system"]);
    }
    text.lines().find(|line| {
        let line = line.to_lowercase();
        !line.contains("couldn't create cache file")
            && shapes.iter().any(|shape| line.contains(shape))
    })
}

/// `path` quoted for a POSIX shell: the test's folder has spaces.
fn sh(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// A harness that hands everything to `inner` and keeps what the executor
/// gave it: the brief's file, which is in a temporary folder of the run's
/// own under the read-only profile, and the command's arguments.
struct Kept<H> {
    inner: H,
    brief_file: Mutex<Option<PathBuf>>,
    args: Mutex<Vec<String>>,
}

impl<H: Harness> Harness for Kept<H> {
    fn command(&self, run: &HarnessRun<'_>) -> Result<Command, HarnessError> {
        let command = self.inner.command(run)?;
        *self.brief_file.lock().unwrap() = Some(run.brief_file.to_owned());
        *self.args.lock().unwrap() = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        Ok(command)
    }

    fn drive(
        &self,
        run: &HarnessRun<'_>,
        root: &mut RunRoot<'_>,
        log: &mut RunLog,
    ) -> io::Result<HarnessEnd> {
        self.inner.drive(run, root, log)
    }

    fn sandbox_needs(&self, agent: &AgentEnv) -> Result<SandboxNeeds, HarnessError> {
        self.inner.sandbox_needs(agent)
    }

    fn login_secrets(&self, login: &[u8]) -> Vec<Secret> {
        self.inner.login_secrets(login)
    }

    fn login_kept(&self, original: &[u8], updated: &[u8]) -> Result<(), String> {
        self.inner.login_kept(original, updated)
    }

    fn session_key(&self) -> Option<String> {
        self.inner.session_key()
    }

    fn session_transcript(&self, folder: &Path, id: &SessionId) -> io::Result<Option<String>> {
        self.inner.session_transcript(folder, id)
    }
}

/// Where a live run's files are, resolved, for a prompt to name them.
struct Paths {
    /// The folder that holds the others.
    root: PathBuf,
    /// The run's worktree, a linked worktree of the checkout.
    worktree: PathBuf,
    /// The repository's common git folder, the checkout's `.git`.
    git_dir: PathBuf,
}

/// [`run_live`], with `files` (path, content) committed beside the README,
/// the prompt written from the run's [`Paths`], and the harness of `shape`.
fn run_live_seeded(
    files: &[(&str, &str)],
    prompt: impl FnOnce(&Paths) -> String,
    shape: Shape,
    role: Role,
    level: PermissionLevel,
    title: &str,
    review: Option<ReviewBrief>,
) -> Live {
    let rig = Rig::new(files);
    let prompt = prompt(&rig.paths);
    let brief = live_brief(role, level, shape.network, title, review);
    let (report, brief_file, args) = rig.run(prompt, &shape, &brief, None, "run");
    Live {
        _tmp: rig.tmp,
        report,
        paths: rig.paths,
        brief_file,
        args,
    }
}

/// A scratch project, its checkout and the run's worktree, and the
/// executor that runs in them; one or more runs, each in a run directory of
/// its own, share the worktree.
struct Rig {
    tmp: tempfile::TempDir,
    paths: Paths,
    checkout: PathBuf,
    executor: Executor,
}

impl Rig {
    /// The rig, with `files` (path, content) committed beside the README.
    fn new(files: &[(&str, &str)]) -> Self {
        assert_eq!(
            std::env::var("OWLSHIFT_LIVE_CLAUDE").as_deref(),
            Ok("1"),
            "this test spends subscription usage: set OWLSHIFT_LIVE_CLAUDE=1 to run it"
        );
        let tmp = tempfile::Builder::new()
            .prefix("owlshift live ")
            .tempdir()
            .unwrap();
        // Resolved: Claude Code matches paths once resolved, and a write named
        // through a link to the temporary folder can miss (build plan, OWL-327).
        let root = fs::canonicalize(tmp.path()).unwrap();
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("README.md"), "hello\n").unwrap();
        for (path, content) in files {
            let path = project.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let env = GitEnv::create(root.join("home")).unwrap();
        let remote = seed(&env, &root, &project).unwrap();
        let paths = Paths {
            worktree: root.join("worktree"),
            git_dir: remote.checkout.join(".git"),
            root,
        };
        let runner = env.clone();
        let executor = Executor {
            git: Git::with_setup("git", move |command| runner.apply(command)),
            agent: AgentEnv::from_runner(&[], &[], &[]).unwrap(),
            forge_hosts: vec!["github.com".into()],
            timeout: Duration::from_secs(300),
            gate_timeout: Duration::from_secs(300),
        };
        Self {
            tmp,
            paths,
            checkout: remote.checkout,
            executor,
        }
    }

    /// One run of `brief` with `prompt` on the harness of `shape`, given
    /// `session`, in the run directory `run_dir` of the rig's folder: its
    /// report, the brief's file the executor gave the harness and the
    /// command's arguments.
    fn run(
        &self,
        prompt: String,
        shape: &Shape,
        brief: &Brief,
        session: Option<&SessionPlan>,
        run_dir: &str,
    ) -> (RunReport, PathBuf, Vec<String>) {
        let harness = Kept {
            inner: ClaudeHarness {
                // Found on the PATH.
                program: "claude".into(),
                prompt,
                model: Some(shape.model.into()),
                effort: Some(Effort::Low),
                max_budget_usd: None,
                login: Some(agent_login()),
                bash: shape.bash,
            },
            brief_file: Mutex::new(None),
            args: Mutex::new(Vec::new()),
        };
        let executor = Executor {
            timeout: shape.timeout,
            ..self.executor.clone()
        };
        let spec = RunSpec {
            main: &self.checkout,
            worktree: &self.paths.worktree,
            branch: "owlshift/LIVE-1",
            base: "origin/main",
            run_dir: &self.paths.root.join(run_dir),
            brief,
            setup: &[],
            repairs_setup: None,
            session,
            siblings: None,
        };
        let report = executor.run(&spec, &harness).unwrap();
        let brief_file = harness
            .brief_file
            .into_inner()
            .unwrap()
            .expect("the executor built the harness's command");
        (report, brief_file, harness.args.into_inner().unwrap())
    }
}

/// The brief of a live run: ticket `LIVE-1` titled `title`, whose
/// description asks only to report the title.
fn live_brief(
    role: Role,
    level: PermissionLevel,
    network: bool,
    title: &str,
    review: Option<ReviewBrief>,
) -> Brief {
    Brief {
        format: Format,
        role,
        project: "live".into(),
        ticket: TicketBrief {
            id: TicketId::new("LIVE-1").unwrap(),
            title: title.into(),
            url: None,
            labels: Vec::new(),
            author: Author {
                name: "maintainer".into(),
                relation: Relation::Decider,
            },
            description: "Report the title.".into(),
        },
        decider: "maintainer".into(),
        thread: Vec::new(),
        resolve: Vec::new(),
        checkpoint: None,
        zones: Vec::new(),
        resources: Vec::new(),
        named_resources: Default::default(),
        relations: Default::default(),
        rules: Vec::new(),
        permissions: Permissions {
            level,
            network,
            browser: false,
        },
        gate: Vec::new(),
        always_human: Vec::new(),
        delegation: None,
        asked_by: None,
        unblock: None,
        gate_failure: None,
        setup_failure: None,
        result_refusal: None,
        decisions_refused: false,
        refused_choices: Vec::new(),
        check_failure: None,
        correction: None,
        person_steps: None,
        rebase: None,
        result_path: RelativePath::new("result.json").unwrap(),
        plan: None,
        approval: false,
        findings: None,
        review,
        pull_request_reviews: Vec::new(),
        overlaps: Vec::new(),
    }
}

/// The token for agent runs, from the system keychain, or from the file
/// `OWLSHIFT_LIVE_TOKEN_FILE` names when it is set: for a Linux container
/// with no Secret Service, the file on a tmpfs the sandbox hides, such as
/// one under the closed home. The value is never printed.
fn agent_login() -> Secret {
    if let Some(file) = std::env::var_os("OWLSHIFT_LIVE_TOKEN_FILE") {
        let text = fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("OWLSHIFT_LIVE_TOKEN_FILE could not be read: {e}"));
        let token = Secret::new(text.trim_end());
        assert!(
            token.is_one_word(),
            "OWLSHIFT_LIVE_TOKEN_FILE does not hold one token"
        );
        return token;
    }
    Keychain::system()
        .unwrap()
        .read(CLAUDE_AGENT_ACCOUNT)
        .unwrap()
        .expect("no token for agent runs: run `claude setup-token`, then `owlshift init`")
}
