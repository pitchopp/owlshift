//! OWL-418's acceptance through the commands (architecture section 5,
//! "Parallel", "A broken base"): a setup or gate failure the commit a Build
//! is configured at gives too counts nothing and holds that commit once;
//! the held tickets go on by themselves once it passes, a done Build
//! running only its gate; any other failure takes today's path. The bench's
//! "environment" is a file the base's setup checks, outside the
//! repository, as Locary's offline pnpm store was: removing it breaks every
//! branch cut from that base, before any of the branch's own code runs.

use owlshift_runner::base;

use super::*;

/// The base's setup: red while `marker` is missing.
pub(super) fn setup_line(marker: &Path) -> String {
    format!("test -f '{}'", marker.display())
}

/// `main` given `setup` as its project file's `stack.setup`, and `gate`
/// as its gate when given; returns the new head, the commit the ticket's
/// Build is configured at.
pub(super) fn with_setup(bench: &Bench, setup: &str, gate: Option<&str>) -> String {
    let config = fs::read_to_string(bench.remote.checkout.join("owlshift.toml")).unwrap();
    let gate_line = gate.map_or_else(|| GATE_LINE.to_owned(), str::to_owned);
    let config = config.replace(GATE_LINE, &format!("{gate_line}\nsetup = [{setup:?}]"));
    bench.merge_into_main(&[("owlshift.toml", &config)])
}

/// The Build runs started, each with whether it ran the gate alone.
pub(super) fn builds(bench: &Bench) -> Vec<bool> {
    data_of(&bench.events(), EventKind::RunStarted, "role")
        .into_iter()
        .filter(|data| data["role"] == json!("build"))
        .map(|data| data.get("gate_only") == Some(&json!(true)))
        .collect()
}

/// The changes each base check made, as its `decision` event tells them.
fn checked(bench: &Bench) -> Vec<String> {
    data_of(&bench.events(), EventKind::Decision, "base")
        .into_iter()
        .filter(|data| data["base"] == json!("checked"))
        .map(|data| data["change"].as_str().unwrap().to_owned())
        .collect()
}

/// The `warning` events `what` = `base_unchecked`.
fn unchecked(bench: &Bench) -> usize {
    data_of(&bench.events(), EventKind::Warning, "what")
        .into_iter()
        .filter(|data| data["what"] == json!("base_unchecked"))
        .count()
}

/// The ticket's state, as its ref keeps it.
fn state_of(bench: &Bench) -> (Status, u32) {
    let state = TicketState::try_from(&bench.record().state).unwrap();
    (state.status(), state.failed_runs())
}

/// OWL-427's base setup: red while `marker`, the environment, is missing,
/// unless the code carries `FIXED`, the fix a later commit on `main` brings.
pub(super) fn fixable_setup(marker: &Path) -> String {
    format!("{} || test -f FIXED", setup_line(marker))
}

/// A held Build's rebase run's `done`.
pub(super) const REBASED_HELD: &str =
    r#"{"format":18,"status":"done","summary":"Rebased onto the fix; nothing conflicted."}"#;

/// What the agent of the `run`th run does in the ticket's worktree: `git`
/// with `args`, which must succeed.
pub(super) fn agent_git(bench: &Bench, run: usize, args: Vec<String>) -> During {
    let (env, worktree) = (bench.env.clone(), bench.worktree());
    (
        run,
        Box::new(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            env.run(&worktree, &args).unwrap();
        }),
    )
}

/// The ticket's worktree's head.
fn worktree_head(bench: &Bench) -> String {
    let out = bench
        .env
        .run(&bench.worktree(), &["rev-parse", "HEAD"])
        .unwrap();
    String::from_utf8(out).unwrap().trim().to_owned()
}

/// The `decision` events of the rebases off a held commit.
pub(super) fn held_rebases(bench: &Bench) -> Vec<Value> {
    data_of(&bench.events(), EventKind::Decision, "base")
        .into_iter()
        .filter(|data| data["base"] == json!("rebase"))
        .collect()
}

/// Each base check's commit, change and verdict, in order.
pub(super) fn checks_made(bench: &Bench) -> Vec<(String, String, String)> {
    data_of(&bench.events(), EventKind::Decision, "base")
        .into_iter()
        .filter(|data| data["base"] == json!("checked"))
        .map(|data| {
            let text = |key: &str| data[key].as_str().unwrap().to_owned();
            (text("commit"), text("change"), text("verdict"))
        })
        .collect()
}

/// A done Build held at its base: the store loses its version while the
/// Build works, so its gate's setup breaks after its `done`, on the base
/// too. Returns the held commit and the branch's head.
pub(super) fn held_done_build(bench: &Bench, marker: &Path) -> (String, String) {
    fs::write(marker, "").unwrap();
    let base = with_setup(bench, &fixable_setup(marker), None);
    let lost = marker.to_owned();
    let lose: During = (1, Box::new(move || fs::remove_file(&lost).unwrap()));
    let (held, printed) = bench.invoke(
        false,
        vec![bench.reply(Some("Hello"), Some(DONE))],
        None,
        vec![lose],
    );
    assert!(
        matches!(&held, Err(Stop::BaseHeld { commit, pending: false, .. }) if *commit == base),
        "{held:?}\n{printed}"
    );
    assert!(base::read_wait(&bench.dirs(), &ticket()).is_some_and(|wait| wait.done.is_some()));
    (base, worktree_head(bench))
}

/// The Build's uncommitted plan, planted in the worktree's run folder,
/// which a rebase off a held commit keeps.
fn plant_plan(bench: &Bench) -> PathBuf {
    let plan = bench.worktree().join(".owlshift/run/plan.md");
    fs::write(&plan, "1. Add the greeting.\n").unwrap();
    plan
}

/// OWL-427, criteria 1, 2 and 5, with no person: a done Build held at its
/// base, whose environment stays broken, goes on once a fix lands on
/// `main`. Watch's first pass checks the held commit again (still failing),
/// then `main`'s head (passing), rebases the branch there with one rebase
/// run on the fast tier, briefed with the broken commit and no gate, runs
/// only the Build's gate, and delivers onto the fix, the Build's
/// uncommitted plan kept.
#[test]
fn watch_rebases_a_held_done_build_onto_a_head_that_passes() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    let (held, start) = held_done_build(&bench, &marker);
    let plan = plant_plan(&bench);
    let fixed = bench.merge_into_main(&[("FIXED", "fixed\n")]);
    let rebase = agent_git(
        &bench,
        1,
        vec!["rebase".to_owned(), "--quiet".to_owned(), fixed.clone()],
    );

    let (outcomes, lines, printed) = bench.watch_during(
        vec![bench.reply(None, Some(REBASED_HELD))],
        vec![rebase],
        &mut |_| false,
    );
    assert!(
        matches!(outcomes.last(), Some(Ok(_)))
            && outcomes
                .iter()
                .all(|o| !matches!(o, Err(Stop::Parked { .. }))),
        "{outcomes:?}\n{lines}\n{printed}"
    );
    assert_eq!(
        builds(&bench),
        [false, true],
        "the gate alone after the rebase"
    );
    let brief = bench.last_of(Role::Rebase);
    assert!(brief.gate.is_empty(), "{:?}", brief.gate);
    let told = brief.rebase.expect("what to rebase");
    assert_eq!(
        (
            told.pull_request,
            told.broken.as_deref(),
            told.onto.as_str(),
            told.head.as_str()
        ),
        (None, Some(held.as_str()), fixed.as_str(), start.as_str())
    );
    let passed = |commit: &str, change: &str, verdict: &str| {
        (commit.to_owned(), change.to_owned(), verdict.to_owned())
    };
    assert_eq!(
        checks_made(&bench),
        [
            passed(&held, "opened", "failed"),
            passed(&held, "still_held", "failed"),
            passed(&fixed, "cached", "passed"),
        ]
    );
    let rebases = held_rebases(&bench);
    assert_eq!(rebases.len(), 1, "{rebases:?}");
    assert_eq!(
        (
            &rebases[0]["from"],
            &rebases[0]["onto"],
            &rebases[0]["tier"],
            &rebases[0]["trivial"]
        ),
        (&json!(held), &json!(fixed), &json!("fast"), &json!(true))
    );
    let configured = data_of(&bench.events(), EventKind::Dispatch, "configured_at");
    assert_eq!(configured.last().unwrap()["configured_at"], json!(fixed));
    let delivered = bench.remote_branch().expect("delivered");
    assert!(is_ancestor(&bench, &fixed, &delivered));
    assert!(plan.exists(), "the Build's plan was kept");
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
}

/// OWL-427, criterion 3 and the guardrails: a rebase run that drops the
/// branch's work (here, the branch reset to the fix itself) is refused;
/// the branch goes back to its head before the run, nothing is pushed, and
/// the ticket parks with a reason naming both commits. `continue` then runs
/// the rebase again, which this time keeps the work, and the ticket
/// delivers.
#[test]
fn a_rebase_that_drops_the_work_parks_with_the_branch_where_it_was() {
    let bench = Bench::parking();
    let marker = bench.tmp.path().join("store-has-rollup");
    let (held, start) = held_done_build(&bench, &marker);
    let plan = plant_plan(&bench);
    let fixed = bench.merge_into_main(&[("FIXED", "fixed\n")]);

    let drop_work = agent_git(
        &bench,
        1,
        vec![
            "reset".to_owned(),
            "--hard".to_owned(),
            "--quiet".to_owned(),
            fixed.clone(),
        ],
    );
    let (parked, printed) =
        bench.continue_during(vec![bench.reply(None, Some(REBASED_HELD))], vec![drop_work]);
    assert!(
        matches!(
            parked,
            Err(Stop::Parked {
                reason: ParkReason::Rebase,
                ..
            })
        ),
        "{parked:?}\n{printed}"
    );
    assert_eq!(worktree_head(&bench), start, "the branch back where it was");
    assert!(bench.remote_branch().is_none(), "nothing pushed");
    assert!(plan.exists());
    let parked_comment = bench
        .comments()
        .into_iter()
        .find(|c| c.starts_with("[owlshift] PARKED"))
        .expect("a PARKED comment");
    assert!(
        parked_comment.contains("could not be rebased")
            && parked_comment.contains(base::short(&held))
            && parked_comment.contains(base::short(&fixed))
            && parked_comment.contains("it is the base itself"),
        "{parked_comment}"
    );

    let rebase = agent_git(
        &bench,
        1,
        vec!["rebase".to_owned(), "--quiet".to_owned(), fixed.clone()],
    );
    let (delivered, printed) =
        bench.continue_during(vec![bench.reply(None, Some(REBASED_HELD))], vec![rebase]);
    delivered.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(held_rebases(&bench).len(), 2);
    assert_eq!(builds(&bench), [false, true]);
    let delivered = bench.remote_branch().expect("delivered");
    assert!(is_ancestor(&bench, &fixed, &delivered));
}

/// OWL-427, criterion 2 for a Build held before its run: its branch carries
/// a first round's commit, and a sibling's failure held the commit it was
/// made from. Once a fix lands, the answered round's `continue` rebases
/// the branch, then runs the Build on it, configured at the fix, its plan
/// kept.
#[test]
fn a_held_build_with_commits_of_its_own_runs_on_the_rebased_branch() {
    use owlshift_core::base::{Check, Checks, Entry, Failing, Failure, Hold, Step, Verdict};

    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    let setup = fixable_setup(&marker);
    let held = with_setup(&bench, &setup, None);
    let (asked, printed) = bench.run(vec![bench.reply(Some("Hello"), Some(ROUND_1))], None);
    assert!(
        matches!(asked, Err(Stop::NeedsInput { .. })),
        "{asked:?}\n{printed}"
    );
    let plan = plant_plan(&bench);
    // The store loses its version; another ticket's failure held the commit.
    fs::remove_file(&marker).unwrap();
    let gate: Vec<String> =
        vec!["test ! -e GREETING.md || git grep -q Hello -- GREETING.md".to_owned()];
    let failing = Failing {
        step: Step::Setup,
        command: setup.clone(),
    };
    let checks = Checks {
        checks: vec![Check {
            commit: held.clone(),
            commands: base::commands_key(std::slice::from_ref(&setup), &gate),
            entry: Entry::Checked {
                head: held.clone(),
                checked_ms: 0,
                verdict: Verdict::Failed(Failure {
                    failing,
                    reason: "setup: exit status 1".to_owned(),
                    tail: String::new(),
                }),
                hold: Some(Hold {
                    since_ms: 0,
                    told: true,
                }),
                repair: None,
            },
        }],
        breaks: Vec::new(),
    };
    base::write(&bench.dirs(), &checks).unwrap();
    let fixed = bench.merge_into_main(&[("FIXED", "fixed\n")]);
    bench.answer("Q1: English.\nQ2: \"Hello, reader.\"\ngo");

    let answered = check(&[
        ("Q1", "answered", "English."),
        ("Q2", "answered", "Hello, reader."),
    ]);
    let rebase = agent_git(
        &bench,
        2,
        vec!["rebase".to_owned(), "--quiet".to_owned(), fixed.clone()],
    );
    let (delivered, printed) = bench.continue_during(
        vec![
            bench.reply(None, Some(&answered)),
            bench.reply(None, Some(REBASED_HELD)),
            bench.reply(None, Some(DONE)),
        ],
        vec![rebase],
    );
    delivered.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    let roles: Vec<Value> = data_of(&bench.events(), EventKind::RunStarted, "role")
        .into_iter()
        .map(|data| data["role"].clone())
        .collect();
    assert_eq!(
        roles[..4],
        [
            json!("build"),
            json!("answer_check"),
            json!("rebase"),
            json!("build"),
        ],
        "{roles:?}"
    );
    assert_eq!(
        builds(&bench),
        [false, false],
        "a Build run, not its gate alone"
    );
    let configured = data_of(&bench.events(), EventKind::Dispatch, "configured_at");
    assert_eq!(configured.last().unwrap()["configured_at"], json!(fixed));
    assert!(plan.exists(), "the Build's plan was kept");
    assert!(is_ancestor(&bench, &fixed, &bench.remote_branch().unwrap()));
}

/// OWL-427's limit, decided on 2026-10-23: a held review loop, its pull
/// request open, is not rebased, its notice saying where a person rebases
/// it. OWL-670: that person's rebase, made in a clone of their own and
/// pushed to the pull request, ends the loop and the following at the next
/// `continue`, with no quarantine, Owlshift's branch and its run file as
/// they were.
#[test]
fn a_held_review_loop_is_not_rebased_and_a_persons_push_ends_it() {
    use owlshift_contracts::brief::{Author, PullRequestReview, Relation};
    use owlshift_contracts::format::Format;
    use owlshift_contracts::refs::{DeliveredPullRequest, EndedWhy, TicketDelivery};
    use owlshift_contracts::review::TicketReview;
    use owlshift_contracts::step::TicketRun;

    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    let (held, start) = held_done_build(&bench, &marker);
    // What the delivery pushed: the pull request's head on GitHub.
    bench
        .env
        .run(
            &bench.dirs().checkout(),
            &["push", "--quiet", "origin", &format!("refs/heads/{BRANCH}")],
        )
        .unwrap();
    let mut record = bench.record();
    // The decider's review the loop's Build answers.
    record.review = Some(TicketReview {
        format: Format,
        passes: Vec::new(),
        answered_reviews: Vec::new(),
        answering: vec![PullRequestReview {
            id: 7_000_000_001,
            author: Author {
                name: "maintainer".to_owned(),
                relation: Relation::Decider,
            },
            body: "Say hello in capitals.".to_owned(),
            comments: Vec::new(),
        }],
        relayed: Vec::new(),
        build: None,
        last_fix: None,
    });
    record.delivery = Some(TicketDelivery {
        format: Format,
        pull_request: Some(DeliveredPullRequest {
            number: 1,
            url: "https://github.com/demo/project/pull/1".to_owned(),
        }),
        branch: BRANCH.to_owned(),
        base_branch: "main".to_owned(),
        delivered_at: None,
        pushed: Some(start.clone()),
        base_at_push: Some(held.clone()),
        rebased_onto: None,
        pushing: None,
        owed: None,
        ended: None,
        merging: None,
        merge_retry: None,
        rerun: None,
    });
    bench.write_record(&record);
    bench.merge_into_main(&[("FIXED", "fixed\n")]);

    let (still, printed) = bench.continue_ticket(Vec::new());
    let text = match &still {
        Err(stop @ Stop::BaseHeld { commit, .. }) if *commit == held => stop.to_string(),
        other => panic!("{other:?}\n{printed}"),
    };
    assert!(
        text.contains("unless its pull request is open")
            && text.contains("in a clone of their own and pushes it to the pull request")
            && text.contains("quarantines the project")
            && !text.contains("a person rebases that one"),
        "{text}"
    );
    assert!(held_rebases(&bench).is_empty());
    assert_eq!(worktree_head(&bench), start);

    // The person's rebase onto the fix, in a clone of their own.
    let clone = bench.tmp.path().join("person");
    let env = &bench.env;
    let bare = bench.remote.bare.to_str().unwrap();
    env.run(bench.tmp.path(), &["clone", "--quiet", bare, "person"])
        .unwrap();
    env.run(&clone, &["switch", "--quiet", BRANCH]).unwrap();
    env.run(&clone, &["rebase", "--quiet", "origin/main"])
        .unwrap();
    env.run(
        &clone,
        &["push", "--quiet", "--force-with-lease", "origin", BRANCH],
    )
    .unwrap();
    let pushed = bench.remote_branch().unwrap();
    assert_ne!(pushed, start);
    let before = local_branch(&bench);

    let (ended, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(&ended, Err(Stop::Watched { .. })),
        "{ended:?}\n{printed}"
    );
    let delivery = bench.record().delivery.unwrap();
    assert_eq!(delivery.ended.unwrap().why, EndedWhy::HeadMoved);
    assert_eq!(state_of(&bench).0, Status::Active(Stage::Watch));
    // The next command steps nothing, its following ended, so no Build step
    // reaches the held commit's rebase; and Owlshift's branch is where its
    // run file says, which is what the isolation check compares.
    let (next, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(&next, Err(Stop::Refused(why)) if why.starts_with("nothing to continue")),
        "{next:?}\n{printed}"
    );
    assert!(bench.dirs().quarantine().unwrap().is_none());
    assert_eq!(local_branch(&bench), before);
    assert_eq!(before, start);
    let run = fs::read_to_string(bench.dirs().run_file(&ticket())).unwrap();
    assert_eq!(
        TicketRun::parse(&run).unwrap().tip.as_deref(),
        Some(&*start)
    );
    assert_eq!(worktree_head(&bench), start);
    assert_eq!(bench.remote_branch().unwrap(), pushed);
    assert!(held_rebases(&bench).is_empty());
}

/// Criteria 1 and 2: the base's setup breaks before any of the branch's
/// code runs. `do` checks the base once, holds the commit and counts
/// nothing: no harness, no recovery run, no park, one notification; a
/// `continue` is held before its run, with no second check or notice.
#[test]
fn a_setup_the_base_breaks_holds_the_build_and_counts_nothing() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    let setup = setup_line(&marker);
    let base = with_setup(&bench, &setup, None);

    let (held, printed) = bench.run(Vec::new(), None);
    match &held {
        Err(Stop::BaseHeld {
            commit,
            command,
            pending: false,
            ..
        }) => assert_eq!(
            (commit.as_str(), command.as_deref()),
            (base.as_str(), Some(setup.as_str()))
        ),
        other => panic!("{other:?}\n{printed}"),
    }
    let text = held.unwrap_err().to_string();
    assert!(
        text.contains("nothing was counted")
            && text.contains(&format!("owlshift gate --at {base}")),
        "{text}"
    );
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));
    assert_eq!(
        builds(&bench),
        [false],
        "one Build run, stopped at its setup"
    );
    assert_eq!(checked(&bench), ["opened"]);
    let told = bench.notified.0.borrow().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains("fails its setup command")
            && told[0].contains(&format!("owlshift gate --at {base}")),
        "{told:?}"
    );
    assert!(base::read(&bench.dirs()).unwrap().holds_commit(&base));
    assert_eq!(bench.stage(), "In Progress");

    let (again, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(again, Err(Stop::BaseHeld { pending: false, .. })),
        "{again:?}\n{printed}"
    );
    assert_eq!(builds(&bench), [false], "held before any run");
    assert_eq!(
        checked(&bench),
        ["opened"],
        "no second check at the same head"
    );
    assert_eq!(bench.notified.0.borrow().len(), 1, "told once per hold");
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));
}

/// Criterion 3: the store loses its version while the Build works, so the
/// gate's setup breaks after its `done`, on the base too: held, its result
/// kept. Once the store is fixed and `main` moved, the next `continue`
/// checks the base again, lifts the hold, runs only the gate, no harness,
/// and the ticket goes on through Verify to its pull request.
#[test]
fn a_done_build_whose_gate_the_base_breaks_reruns_only_its_gate_once_the_base_passes() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    let setup = setup_line(&marker);
    let base = with_setup(&bench, &setup, None);
    let lost = marker.clone();
    let lose: During = (1, Box::new(move || fs::remove_file(&lost).unwrap()));

    let (held, printed) = bench.invoke(
        false,
        vec![bench.reply(Some("Hello"), Some(DONE))],
        None,
        vec![lose],
    );
    assert!(
        matches!(&held, Err(Stop::BaseHeld { commit, pending: false, .. }) if *commit == base),
        "{held:?}\n{printed}"
    );
    let wait = base::read_wait(&bench.dirs(), &ticket()).expect("the done Build's wait");
    assert!(wait.done.is_some(), "{wait:?}");
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));

    fs::write(&marker, "").unwrap();
    bench.merge_into_main(&[("NEWS.md", "news\n")]);
    let (delivered, printed) = bench.continue_ticket(Vec::new());
    delivered.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(
        builds(&bench),
        [false, true],
        "the gate alone, no Build run"
    );
    assert_eq!(checked(&bench), ["opened", "lifted"]);
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
    assert_eq!(bench.notified.0.borrow().len(), 1);
    assert!(bench.remote_branch().is_some(), "delivered");
}

/// OWL-480's acceptance: a done Build whose gate fails while the network is
/// out, the tracker giving no answer right after, is the machine's: nothing
/// is counted, no base check runs, and its result is kept with no failure.
/// With the network back, the next `continue` runs only its gate, which is
/// classified as any Build's: still red here, on a command the base fails
/// too, it holds the base; once that passes, the gate alone again, and the
/// ticket delivers with no failed run counted.
#[test]
fn a_gate_failing_with_the_network_out_counts_nothing_and_runs_again_alone() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    let base = with_setup(&bench, &setup_line(&marker), None);
    let (lost, offline) = (marker.clone(), bench.offline.clone());
    let cut: During = (
        1,
        Box::new(move || {
            fs::remove_file(&lost).unwrap();
            offline.set(true);
        }),
    );

    let (stopped, printed) = bench.invoke(
        false,
        vec![bench.reply(Some("Hello"), Some(DONE))],
        None,
        vec![cut],
    );
    assert!(
        matches!(&stopped, Err(Stop::MachineCut { unreachable: true, command, .. }) if *command == setup_line(&marker)),
        "{stopped:?}\n{printed}"
    );
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));
    let wait = base::read_wait(&bench.dirs(), &ticket()).expect("the done Build's wait");
    assert!(wait.failing.is_none() && wait.done.is_some(), "{wait:?}");
    assert!(checked(&bench).is_empty());
    assert_eq!(unchecked(&bench), 0);
    let cuts: Vec<Value> = data_of(&bench.events(), EventKind::Decision, "gate")
        .into_iter()
        .filter(|data| data["reason"] == json!("machine_cut"))
        .collect();
    assert_eq!(cuts.len(), 1, "{cuts:?}");
    assert_eq!(cuts[0]["tracker"], json!("unreachable"));

    bench.offline.set(false);
    let (held, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(&held, Err(Stop::BaseHeld { commit, pending: false, .. }) if *commit == base),
        "{held:?}\n{printed}"
    );
    assert_eq!(builds(&bench), [false, true]);
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));

    fs::write(&marker, "").unwrap();
    bench.merge_into_main(&[("NEWS.md", "news\n")]);
    let (delivered, printed) = bench.continue_ticket(Vec::new());
    delivered.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(builds(&bench), [false, true, true], "the gate alone twice");
    assert_eq!(checked(&bench), ["opened", "lifted"]);
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
    assert!(bench.remote_branch().is_some(), "delivered");
}

/// OWL-486's acceptance: a fix run at Watch whose gate fails while the
/// network is out, the tracker giving no answer right after, is the
/// machine's: nothing counted, nothing pushed, and its result kept with the
/// pull request's head it fixes. With the network back, the next `continue`
/// runs only its gate and pushes what passes as a fix pass. A second cut's
/// gate red again with the machine awake is the branch's: counted, and the
/// fix run's second attempt follows it, told that failure.
#[test]
fn a_fix_runs_gate_cut_by_the_machine_counts_nothing_and_runs_again_alone() {
    let bench = Bench::new(true);
    // The gate's first command passes while the machine is awake.
    let awake = bench.tmp.path().join("machine-awake");
    fs::write(&awake, "").unwrap();
    let gate = format!(
        "gate = [{:?}, \"test ! -e GREETING.md || git grep -q Hello -- GREETING.md\"]",
        setup_line(&awake)
    );
    with_setup(&bench, "true", Some(&gate));
    let bench = deliver(bench);
    let first = bench.remote_branch().unwrap();
    bench.github.followed.lock().unwrap().conclusion = "FAILURE";
    let cut = || -> During {
        let (lost, offline) = (awake.clone(), bench.offline.clone());
        (
            1,
            Box::new(move || {
                fs::remove_file(&lost).unwrap();
                offline.set(true);
            }),
        )
    };
    let state = || TicketState::try_from(&bench.record().state).unwrap();
    let cuts = || {
        data_of(&bench.events(), EventKind::Decision, "gate")
            .into_iter()
            .filter(|data| data["reason"] == json!("machine_cut"))
            .count()
    };

    let (stopped, printed) = bench.continue_during(
        vec![bench.reply(Some("Hello again"), Some(FIXED))],
        vec![cut()],
    );
    assert!(
        matches!(&stopped, Err(Stop::MachineCut { unreachable: true, command, .. }) if *command == setup_line(&awake)),
        "{stopped:?}\n{printed}"
    );
    let cut_at = state();
    assert_eq!(
        (cut_at.status(), cut_at.failed_runs(), cut_at.fix_passes()),
        (Status::Active(Stage::Watch), 0, 0)
    );
    let wait = base::read_wait(&bench.dirs(), &ticket()).expect("the fix run's wait");
    assert!(wait.failing.is_none() && wait.done.is_some(), "{wait:?}");
    assert_eq!(wait.pushed.as_deref(), Some(first.as_str()));
    assert_eq!(bench.remote_branch(), Some(first.clone()), "nothing pushed");
    assert_eq!(builds(&bench), [false, false]);
    assert_eq!(cuts(), 1);
    assert_eq!(bench.stage(), "In Review");

    bench.offline.set(false);
    fs::write(&awake, "").unwrap();
    let (fixed, printed) = bench.continue_ticket(Vec::new());
    fixed.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(builds(&bench), [false, false, true], "the fix's gate alone");
    assert_eq!((state().failed_runs(), state().fix_passes()), (0, 1));
    let cost = |bench: &Bench| bench.record().cost.expect("cost.json").runs;
    assert_eq!(cost(&bench), 3, "the gate alone costs nothing");
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
    let second = bench.remote_branch().unwrap();
    assert_ne!(second, first, "the kept fix pushed");

    let (stopped, printed) = bench.continue_during(
        vec![bench.reply(Some("Hello, again and again"), Some(FIXED))],
        vec![cut()],
    );
    assert!(
        matches!(stopped, Err(Stop::MachineCut { .. })),
        "{stopped:?}\n{printed}"
    );
    bench.offline.set(false);
    let back = awake.clone();
    let (fixed, printed) = bench.continue_during(
        vec![bench.reply(Some("Hello, at last"), Some(FIXED))],
        vec![(1, Box::new(move || fs::write(&back, "").unwrap()))],
    );
    fixed.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(builds(&bench), [false, false, true, false, true, false]);
    assert_eq!(cuts(), 2, "a red gate with the machine awake is not its");
    let told = bench.briefs().pop().unwrap();
    assert!(told.gate_failure.is_some(), "told the gate's failure");
    assert_eq!(state().fix_passes(), 2);
    assert_eq!(cost(&bench), 5);
    assert_ne!(bench.remote_branch().unwrap(), second);
}

/// OWL-486: a wait file lets watch start a red pull request's fix step
/// while its Build harness is at its usage limit, the gate alone being due
/// first; a wait that does not hold for this fix, made on another head, is
/// dropped, and the fix run it leaves is held by its own usage admission
/// before anything of it is made: no harness run, no failed run. Watch's
/// next pass, no wait left, holds the step itself.
#[test]
fn a_stale_wait_lets_no_fix_run_past_a_usage_limit() {
    use owlshift_contracts::base::BaseWait;
    use owlshift_contracts::format::Format;
    use owlshift_core::usage::{self, Reported};

    let bench = deliver(Bench::new(true));
    bench.github.followed.lock().unwrap().conclusion = "FAILURE";
    let stale = BaseWait {
        format: Format,
        ticket: ticket(),
        configured_at: "c".repeat(40),
        commands: "k".to_owned(),
        round: 0,
        head: "h".repeat(40),
        failing: None,
        done: None,
        pushed: Some("0".repeat(40)),
        rebase: false,
    };
    base::write_wait(&bench.dirs(), &ticket(), &stale).unwrap();
    let now: Timestamp = "2026-10-02T09:10:00Z".parse().unwrap();
    let reported = Reported {
        limit: Some(Some(
            "2026-10-02T12:00:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .as_millisecond(),
        )),
        answered: true,
        ..Reported::default()
    };
    bench
        .usage_store()
        .update(HarnessKind::Claude, |state| {
            usage::record(state, &reported, "elsewhere", now.as_millisecond());
        })
        .unwrap();

    let mut passes = 0;
    let (outcomes, lines, printed) = bench.watch(Vec::new(), &mut |_| {
        passes += 1;
        passes < 2
    });
    assert!(
        matches!(outcomes.as_slice(), [Err(Stop::UsageLimit { .. })]),
        "{outcomes:?}\n{lines}\n{printed}"
    );
    assert_eq!(builds(&bench), [false], "no fix run");
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
    let held: Vec<Value> = data_of(&bench.events(), EventKind::Decision, "usage")
        .into_iter()
        .filter(|data| data["usage"] == json!("waits"))
        .collect();
    assert!(
        held.iter().any(|data| data["role"] == json!("build")),
        "{held:?}"
    );
    let state = TicketState::try_from(&bench.record().state).unwrap();
    assert_eq!((state.failed_runs(), state.fix_passes()), (0, 0));
}

/// The rebase runs started, each with whether it ran the gate alone.
fn rebases(bench: &Bench) -> Vec<bool> {
    data_of(&bench.events(), EventKind::RunStarted, "role")
        .into_iter()
        .filter(|data| data["role"] == json!("rebase"))
        .map(|data| data.get("gate_only") == Some(&json!(true)))
        .collect()
}

/// The head of the ticket's branch in Owlshift's checkout.
fn local_branch(bench: &Bench) -> String {
    let name = format!("refs/heads/{BRANCH}");
    let out = bench
        .env
        .run(&bench.dirs().checkout(), &["rev-parse", &name])
        .unwrap();
    String::from_utf8(out).unwrap().trim().to_owned()
}

/// A delivered pull request that conflicts with `main`, which also gave
/// its gate a first command passing while the machine is awake; the
/// rebase run's gate then cut by the machine, the network out once the
/// bench rebased the branch. Returns the bench, the first push, the base
/// rebased onto and the machine's marker.
fn cut_rebase() -> (Bench, String, String, PathBuf) {
    let bench = delivered_with_rules();
    let first = bench.remote_branch().unwrap();
    let awake = bench.tmp.path().join("machine-awake");
    fs::write(&awake, "").unwrap();
    let config = fs::read_to_string(bench.remote.checkout.join("owlshift.toml")).unwrap();
    let gate = format!(
        "gate = [{:?}, \"test ! -e GREETING.md || git grep -q Hello -- GREETING.md\"]",
        setup_line(&awake)
    );
    let config = config.replace(GATE_LINE, &gate);
    let main = bench.merge_into_main(&[("AGENTS.md", AGENTS_MERGED), ("owlshift.toml", &config)]);
    bench.github.followed.lock().unwrap().mergeable = "CONFLICTING";
    let (_, rebase) = rebase_in(&bench, main.clone(), vec![("AGENTS.md", AGENTS_RESOLVED)]);
    let (lost, offline) = (awake.clone(), bench.offline.clone());
    let cut: During = (
        1,
        Box::new(move || {
            rebase();
            fs::remove_file(&lost).unwrap();
            offline.set(true);
        }),
    );
    let (stopped, printed) =
        bench.continue_during(vec![bench.reply(None, Some(REBASED))], vec![cut]);
    assert!(
        matches!(&stopped, Err(Stop::MachineCut { unreachable: true, command, .. }) if *command == setup_line(&awake)),
        "{stopped:?}\n{printed}"
    );
    (bench, first, main, awake)
}

/// OWL-490's acceptance: a rebase run at Watch whose gate fails while the
/// network is out, the tracker giving no answer right after, is the
/// machine's: nothing counted, nothing pushed, the branch back at the last
/// push, and the rebased commit kept with that push. With the network
/// back, the next `continue` runs only the gate on that commit, then the
/// runner pushes it, leased on the last push, as a repair.
#[test]
fn a_rebase_runs_gate_cut_by_the_machine_counts_nothing_and_runs_again_alone() {
    let (bench, first, main, awake) = cut_rebase();
    let state = || TicketState::try_from(&bench.record().state).unwrap();
    let cut_at = state();
    assert_eq!(
        (cut_at.status(), cut_at.failed_runs(), cut_at.repairs()),
        (Status::Active(Stage::Watch), 0, 0)
    );
    let wait = base::read_wait(&bench.dirs(), &ticket()).expect("the rebase run's wait");
    assert!(
        wait.rebase && wait.failing.is_none() && wait.done.is_some(),
        "{wait:?}"
    );
    assert_eq!(wait.pushed.as_deref(), Some(first.as_str()));
    assert_eq!(wait.configured_at, main, "configured at the base");
    assert_ne!(wait.head, first, "the rebased commit");
    assert_eq!(bench.remote_branch(), Some(first.clone()), "nothing pushed");
    assert_eq!(local_branch(&bench), first, "the branch back at the push");
    assert_eq!(rebases(&bench), [false]);
    let cost = |bench: &Bench| bench.record().cost.expect("cost.json").runs;
    let spent = cost(&bench);

    bench.offline.set(false);
    fs::write(&awake, "").unwrap();
    let (rebased, printed) = bench.continue_ticket(Vec::new());
    rebased.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(rebases(&bench), [false, true], "the rebase's gate alone");
    assert_eq!(cost(&bench), spent, "the gate alone costs nothing");
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
    let pushed = bench.remote_branch().unwrap();
    assert_eq!(pushed, wait.head, "the kept rebase pushed");
    assert!(is_ancestor(&bench, &main, &pushed));
    let lease = data_of(&bench.events(), EventKind::TrackerWrite, "lease");
    assert_eq!(lease.last().unwrap()["lease"], json!(first));
    let delivery = bench.record().delivery.unwrap();
    assert_eq!(delivery.rebased_onto.as_deref(), Some(main.as_str()));
    assert_eq!((state().repairs(), state().failed_runs()), (1, 0));
}

/// OWL-490: a rebase's kept commit is gated alone only onto the base it was
/// rebased onto. Once `main` moves, the wait is dropped and a whole rebase
/// runs onto the new head, the cut having counted nothing.
#[test]
fn a_cut_rebase_onto_a_base_that_moved_runs_again_whole() {
    let (bench, first, main, awake) = cut_rebase();
    let moved = bench.merge_into_main(&[("NOTES.md", "Another change.\n")]);
    assert_ne!(moved, main);
    bench.offline.set(false);
    fs::write(&awake, "").unwrap();
    let (_, rebase) = rebase_in(&bench, moved.clone(), vec![("AGENTS.md", AGENTS_RESOLVED)]);
    let (rebased, printed) =
        bench.continue_during(vec![bench.reply(None, Some(REBASED))], vec![(1, rebase)]);
    rebased.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    assert_eq!(rebases(&bench), [false, false], "a whole rebase run");
    assert!(!base::wait_file(&bench.dirs(), &ticket()).exists());
    let pushed = bench.remote_branch().unwrap();
    assert_ne!(pushed, first);
    assert!(is_ancestor(&bench, &moved, &pushed));
    let state = TicketState::try_from(&bench.record().state).unwrap();
    assert_eq!((state.repairs(), state.failed_runs()), (1, 0));
}

/// Criterion 5: a base check that cannot run says so in a `warning` event,
/// and the failure takes today's path: the second failed run parks.
#[test]
fn a_base_check_that_cannot_run_takes_todays_path() {
    let bench = Bench::parking();
    let marker = bench.tmp.path().join("store-has-rollup");
    with_setup(&bench, &setup_line(&marker), None);
    // The base check's folder cannot be made.
    fs::create_dir_all(bench.dirs().root()).unwrap();
    fs::write(bench.dirs().root().join("base"), "not a folder").unwrap();

    let (parked, printed) = bench.run(Vec::new(), None);
    assert!(
        matches!(
            parked,
            Err(Stop::Parked {
                reason: ParkReason::FailedRuns,
                ..
            })
        ),
        "{parked:?}\n{printed}"
    );
    assert_eq!(builds(&bench), [false, false]);
    assert_eq!(unchecked(&bench), 2);
    assert!(checked(&bench).is_empty());
    assert!(bench.notified.0.borrow().is_empty());
}

/// Criterion 5: a base check that breaks isolation quarantines the project,
/// as `owlshift gate` does, and the command stops refused.
#[test]
fn a_base_check_that_breaks_isolation_quarantines_the_project() {
    let bench = Bench::new(true);
    // On the base, which has no GREETING.md, the first command tags the
    // repository: a ref the check's own run must leave alone.
    let gate = "gate = [\"test -e GREETING.md || git tag owl418-breach\", \
                \"test ! -e GREETING.md || git grep -q Hello -- GREETING.md\"]";
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    with_setup(&bench, &setup_line(&marker), Some(gate));

    let (refused, printed) = bench.run(vec![bench.reply(Some("Helo"), Some(DONE))], None);
    assert!(
        matches!(refused, Err(Stop::Unverified { .. })),
        "{refused:?}\n{printed}"
    );
    let marker = bench.dirs().quarantine().unwrap().expect("quarantined");
    assert!(marker.contains("broke isolation"), "{marker}");
    assert!(checked(&bench).is_empty());
}

/// Criterion 2 and the busy path: another base check of the project running
/// (the base lock held), DEMO-1's check cannot run and is left pending, kept
/// per commit, which holds every Build configured there before it starts:
/// DEMO-1's next Build is held with no run while that check runs. Once it
/// ended, DEMO-1's check runs beside DEMO-2's step in flight (OWL-660), one
/// notification; and while another check runs again, the verdict kept at
/// this head is used, nothing waiting for the base lock.
#[test]
fn a_check_that_must_wait_holds_the_builds_on_its_base_until_it_runs() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    let base = with_setup(&bench, &setup_line(&marker), None);
    let two = TicketId::new("DEMO-2").unwrap();

    let other_check = bench.dirs().base_lock().unwrap().unwrap();
    let (pending, printed) = bench.run(Vec::new(), None);
    assert!(
        matches!(pending, Err(Stop::BaseHeld { pending: true, .. })),
        "{pending:?}\n{printed}"
    );
    let text = pending.unwrap_err().to_string();
    assert!(
        text.contains("once the base check running now ends"),
        "{text}"
    );
    assert!(base::read(&bench.dirs()).unwrap().holds_commit(&base));
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));
    let (still, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(still, Err(Stop::BaseHeld { pending: true, .. })),
        "{still:?}\n{printed}"
    );
    assert_eq!(
        builds(&bench),
        [false],
        "held before any run while the check waits"
    );
    assert!(checked(&bench).is_empty());
    assert!(bench.notified.0.borrow().is_empty());
    drop(other_check);

    let sibling = bench.dirs().ticket_lock(&two).unwrap().unwrap();
    let (held, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(held, Err(Stop::BaseHeld { pending: false, .. })),
        "{held:?}\n{printed}"
    );
    assert_eq!(builds(&bench), [false], "the check ran before any run");
    assert_eq!(checked(&bench), ["opened"]);
    assert_eq!(bench.notified.0.borrow().len(), 1);
    assert_eq!(state_of(&bench), (Status::Active(Stage::Build), 0));
    drop(sibling);

    let other_check = bench.dirs().base_lock().unwrap().unwrap();
    let (still, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(still, Err(Stop::BaseHeld { pending: false, .. })),
        "the kept verdict, not a wait: {still:?}\n{printed}"
    );
    assert_eq!(checked(&bench), ["opened"], "no check ran");
    assert_eq!(builds(&bench), [false]);
    drop(other_check);
}

/// Criterion 3 with no person: watch resumes the held ticket at each retry,
/// still held while the base fails, with one WAITING comment; once the
/// store is fixed and `main` moved, its next retry checks the base, lifts
/// the hold, runs only the gate and delivers, the comment folded.
#[test]
fn watch_reruns_a_held_gate_once_the_base_passes_with_no_continue() {
    let bench = Bench::new(true);
    bench.fold.borrow_mut().on = true;
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    let base = with_setup(&bench, &setup_line(&marker), None);
    let lost = marker.clone();
    let lose: During = (1, Box::new(move || fs::remove_file(&lost).unwrap()));
    let (held, printed) = bench.invoke(
        false,
        vec![bench.reply(Some("Hello"), Some(DONE))],
        None,
        vec![lose],
    );
    assert!(
        matches!(&held, Err(Stop::BaseHeld { commit, .. }) if *commit == base),
        "{held:?}\n{printed}"
    );

    let later = |bench: &Bench| {
        bench
            .clock
            .set(bench.clock.get() + SignedDuration::from_mins(11));
    };
    let mut passes = 0;
    let (outcomes, lines, printed) = bench.watch(Vec::new(), &mut |_| {
        passes += 1;
        match passes {
            1 => later(&bench),
            2 => {
                fs::write(&marker, "").unwrap();
                bench.merge_into_main(&[("NEWS.md", "news\n")]);
                later(&bench);
            }
            _ => return false,
        }
        true
    });
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                Err(Stop::BaseHeld { .. }),
                Err(Stop::BaseHeld { .. }),
                Ok(_)
            ]
        ),
        "{outcomes:?}\n{lines}\n{printed}"
    );
    assert_eq!(builds(&bench), [false, true]);
    assert_eq!(checked(&bench), ["opened", "lifted"]);
    let waiting: Vec<String> = bench
        .comments_on(TICKET)
        .into_iter()
        .filter(|c| c.starts_with("[owlshift] WAITING\n"))
        .collect();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(
        waiting[0].contains("fails `test -f") && waiting[0].contains("goes on by itself"),
        "{}",
        waiting[0]
    );
    assert_eq!(bench.fold.borrow().resolved.len(), 1, "{lines}");
}

/// A watch started again while a check waits in `base.json` gives it its
/// step once no base check runs (OWL-660): the retry hold its predecessor's
/// step left, adopted from that step's record, is lifted, and the check runs
/// in the first pass with no clock moving.
#[test]
fn a_watch_started_again_runs_a_waiting_check_once_no_base_check_runs() {
    use owlshift_contracts::format::Format;
    use owlshift_contracts::step::{KeptFollowing, RefAfter, StepEnd, StepHold, StepOutcome};
    use owlshift_runner::step;
    use owlshift_runner::ticket_ref;

    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    let base = with_setup(&bench, &setup_line(&marker), None);
    let other_check = bench.dirs().base_lock().unwrap().unwrap();
    let (pending, printed) = bench.run(Vec::new(), None);
    assert!(
        matches!(pending, Err(Stop::BaseHeld { pending: true, .. })),
        "{pending:?}\n{printed}"
    );
    drop(other_check);
    // What the step of the watch before left: held for the retry delay.
    let env = bench.env.clone();
    let git = Git::with_setup("git", move |command| env.apply(command));
    let stored = ticket_ref::read(&git, &bench.dirs().checkout(), &ticket())
        .unwrap()
        .unwrap();
    let now = bench.clock.get();
    let record = StepOutcome {
        format: Format,
        ticket: ticket(),
        attempt: "1-1-1".to_owned(),
        commit: Some(stored.commit.clone()),
        progress: stored.progress().as_str().to_owned(),
        answer: None,
        end: StepEnd::BaseHeld {
            commit: base,
            command: Some(setup_line(&marker)),
            pending: true,
        },
        after: RefAfter::Present {
            commit: stored.commit.clone(),
            progress: stored.progress().as_str().to_owned(),
        },
        hold: Some(StepHold::Held {
            // Past the bench's commands' clock, which reads ten minutes on.
            until: Some(now + SignedDuration::from_mins(60)),
        }),
        kept: KeptFollowing::default(),
        at: now,
    };
    step::write_outcome(&bench.dirs(), &record).unwrap();

    let (outcomes, lines, printed) = bench.watch(Vec::new(), &mut |_| false);
    assert!(
        matches!(
            outcomes.as_slice(),
            [Err(Stop::BaseHeld { pending: false, .. })]
        ),
        "{outcomes:?}\n{lines}\n{printed}"
    );
    assert_eq!(checked(&bench), ["opened"]);
}

/// The busy path under watch: a check that must wait, another base check
/// running, is tried again at the next pass once that check ended (the base
/// lock free), not after the retry delay: no clock moves between the two
/// passes (OWL-660).
#[test]
fn watch_tries_a_check_that_waited_again_once_the_other_check_ends() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    with_setup(&bench, &setup_line(&marker), None);
    let mut other_check = Some(bench.dirs().base_lock().unwrap().unwrap());
    let (pending, printed) = bench.run(Vec::new(), None);
    assert!(
        matches!(pending, Err(Stop::BaseHeld { pending: true, .. })),
        "{pending:?}\n{printed}"
    );

    let mut passes = 0;
    let (outcomes, lines, printed) = bench.watch(Vec::new(), &mut |_| {
        passes += 1;
        // The other check ends after the first pass.
        drop(other_check.take());
        passes < 2
    });
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                Err(Stop::BaseHeld { pending: true, .. }),
                Err(Stop::BaseHeld { pending: false, .. })
            ]
        ),
        "{outcomes:?}\n{lines}\n{printed}"
    );
    assert_eq!(checked(&bench), ["opened"]);
    assert_eq!(builds(&bench), [false]);
}

/// OWL-485: a base check due whose ticket's step a dark wake held, one that
/// began after the pass's own read, runs nothing in the dark wake, and the
/// first pass after the full wake makes the check and goes on.
#[test]
fn a_dark_wake_that_begins_mid_pass_holds_a_check_due_until_the_full_wake() {
    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    with_setup(&bench, &setup_line(&marker), None);
    let other_check = bench.dirs().base_lock().unwrap().unwrap();
    let (pending, printed) = bench.run(Vec::new(), None);
    assert!(
        matches!(pending, Err(Stop::BaseHeld { pending: true, .. })),
        "{pending:?}\n{printed}"
    );
    drop(other_check);

    // The pass start reads the machine awake and the step's own read finds
    // the dark wake.
    *bench.wake_script.borrow_mut() = VecDeque::from([Wake::Full, Wake::Dark]);
    let mut passes = 0;
    let (outcomes, lines, printed) = bench.watch(Vec::new(), &mut |_| {
        passes += 1;
        if passes == 1 {
            assert_eq!(bench.wake_reads.get(), 2, "the pass start's and the step's");
            assert!(checked(&bench).is_empty(), "a check ran in a dark wake");
            bench.wake_script.borrow_mut().clear();
        }
        passes < 3
    });
    assert!(
        matches!(
            outcomes.as_slice(),
            [Err(Stop::BaseHeld { pending: false, .. })]
        ),
        "{outcomes:?}\n{lines}\n{printed}"
    );
    assert_eq!(checked(&bench), ["opened"]);
}

/// OWL-431, the head's check that must wait: a done Build held at its base,
/// whose commit was checked again at the fix's head and fails still, finds
/// that head's own check due while another base check runs (OWL-660). It
/// stays held, that check due, its text the hold's, no check made and its
/// branch where it was; once that check ended, `continue` checks the head,
/// rebases onto it and delivers.
#[test]
fn a_head_check_that_must_wait_is_due_then_runs_once_the_other_check_ends() {
    use owlshift_core::base::Entry;

    let bench = Bench::new(true);
    let marker = bench.tmp.path().join("store-has-rollup");
    let (held, start) = held_done_build(&bench, &marker);
    let fixed = bench.merge_into_main(&[("FIXED", "fixed\n")]);
    // The held commit checked again at the fix's head, failing still.
    let mut checks = base::read(&bench.dirs()).unwrap();
    for check in &mut checks.checks {
        if check.commit == held
            && let Entry::Checked { head, .. } = &mut check.entry
        {
            head.clone_from(&fixed);
        }
    }
    base::write(&bench.dirs(), &checks).unwrap();
    let other_check = bench.dirs().base_lock().unwrap().unwrap();

    let (due, printed) = bench.continue_ticket(Vec::new());
    assert!(
        matches!(&due, Err(Stop::BaseHeld { commit, pending: false, due: true, .. }) if *commit == held),
        "{due:?}\n{printed}"
    );
    let text = due.unwrap_err().to_string();
    assert!(
        text.contains(&format!("owlshift gate --at {held}")),
        "told as held: {text}"
    );
    assert_eq!(
        checks_made(&bench).len(),
        1,
        "no check while another base check runs"
    );
    assert!(held_rebases(&bench).is_empty());
    assert_eq!(worktree_head(&bench), start);
    drop(other_check);

    let rebase = agent_git(
        &bench,
        1,
        vec!["rebase".to_owned(), "--quiet".to_owned(), fixed.clone()],
    );
    let (delivered, printed) =
        bench.continue_during(vec![bench.reply(None, Some(REBASED_HELD))], vec![rebase]);
    delivered.unwrap_or_else(|stop| panic!("{stop}\n{printed}"));
    let made = |commit: &str, change: &str, verdict: &str| {
        (commit.to_owned(), change.to_owned(), verdict.to_owned())
    };
    assert_eq!(
        checks_made(&bench),
        [
            made(&held, "opened", "failed"),
            made(&fixed, "cached", "passed")
        ]
    );
    assert_eq!(held_rebases(&bench).len(), 1);
    assert!(is_ancestor(&bench, &fixed, &bench.remote_branch().unwrap()));
}

/// Each step's ticket and outcome, as watch reported them.
type Outcomes = Vec<(String, Result<Delivered, Stop>)>;

/// Runs `owlshift watch --drain` in watch's own process, with what happens
/// while given runs work, `between(pass)` called after every pass until it
/// returns `false`; returns each step's ticket and outcome, and what was
/// printed.
fn drain_until(
    bench: &Bench,
    replies: Vec<Reply>,
    during: Vec<During>,
    between: &mut dyn FnMut(usize) -> bool,
) -> (Outcomes, String) {
    let mut passes = 0;
    let ((outcomes, lines), printed) =
        bench.with_on_demand(replies, None, during, |on_demand, sink| {
            let (mut outcomes, mut lines) = (Vec::new(), Vec::new());
            let watch = Watch {
                on_demand,
                interval: POLL_INTERVAL,
            };
            watch.run_drain(
                sink,
                &mut lines,
                &mut |ticket, outcome, _| {
                    outcomes.push((ticket.as_str().to_owned(), outcome.clone()));
                },
                &mut |_| {
                    passes += 1;
                    assert!(passes < 40, "the drain never settled");
                    between(passes)
                },
            );
            (outcomes, String::from_utf8(lines).unwrap())
        });
    (outcomes, format!("{lines}\n{printed}"))
}

/// The drain's dispatches among `events`, each with its position in them
/// and its ticket.
fn drained(events: &[Event]) -> Vec<(usize, String)> {
    events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == EventKind::Dispatch && e.data["command"] == json!("drain"))
        .map(|(at, e)| (at, e.ticket.as_ref().unwrap().as_str().to_owned()))
        .collect()
}

/// The ticket's `decision` events `base` = `waits` among `events`.
fn base_waits(events: &[Event], id: &str) -> usize {
    events
        .iter()
        .filter(|e| {
            e.kind == EventKind::Decision
                && e.ticket.as_ref().is_some_and(|t| t.as_str() == id)
                && e.data.get("base") == Some(&json!("waits"))
        })
        .count()
}

/// OWL-431's bound in a busy drain, under `policy.max_in_flight = 3`:
/// DEMO-1, a done Build held at its base, is held again at each step while
/// DEMO-2 and DEMO-3 are taken in, blocked. The store is fixed and `main`
/// moves; the blocker is done. The drain dispatches DEMO-2, which gives
/// DEMO-1 a turn before any other dispatch, with no clock moved by the test.
/// Another ticket's step is in flight from then on (its lock held): since
/// OWL-660 DEMO-1's check runs beside it, never due, and lifts the hold
/// before the second dispatch after the fix.
#[test]
fn a_held_ticket_goes_on_within_one_dispatch_of_a_fix_in_a_busy_drain() {
    use super::drain_scenarios::{done_for, intake_declaring};

    // No repair ticket (OWL-622): the hold's would take the identifier
    // DEMO-2 this bench writes, and the drain's turns it counts.
    let bench = Bench::build_admitting(
        "maintainer",
        "assignee = \"maintainer\"\nlabels = [\"agent\"]\n",
        "max_in_flight = 3\nbase_repair = false\n",
        ", parked = \"Parked\"",
        "admit = { label = \"agent\" }\nadmitters = [\"maintainer\"]",
    );
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    let held = with_setup(&bench, &setup_line(&marker), None);
    let lost = marker.clone();
    let lose: During = (2, Box::new(move || fs::remove_file(&lost).unwrap()));
    let holds = |bench: &Bench| base::read(&bench.dirs()).is_ok_and(|c| c.holds_commit(&held));
    let (_, printed) = drain_until(
        &bench,
        vec![
            bench.reply(None, Some(&intake_declaring(&["app"], &[]))),
            bench.reply(Some("Hello"), Some(DONE)),
        ],
        vec![lose],
        &mut |_| !holds(&bench),
    );
    assert!(holds(&bench), "{printed}");

    bench.put_ticket("DEMO-9", "maintainer", "Todo", &[], "", "A blocker.");
    for (id, text) in [("DEMO-2", "Document it."), ("DEMO-3", "Library it.")] {
        let blocked = "blocked_by = [\"DEMO-9\"]\n";
        bench.put_ticket(id, "maintainer", "Todo", &["agent"], blocked, text);
    }
    let start = bench.events().len();
    let mut fix_at = None;
    let mut lock = None;
    let eight = TicketId::new("DEMO-8").unwrap();
    let (outcomes, printed) = drain_until(
        &bench,
        vec![
            bench.reply(None, Some(&intake_declaring(&["docs"], &[]))),
            bench.reply(None, Some(&intake_declaring(&["lib"], &[]))),
            bench.reply(Some("Hello again"), Some(&done_for("DEMO-2"))),
            bench.reply(Some("Hello at last"), Some(&done_for("DEMO-3"))),
        ],
        Vec::new(),
        &mut |_| {
            let events = bench.events();
            let taken_in = bench
                .record_of("DEMO-3")
                .is_some_and(|record| record.intake.is_some());
            match fix_at {
                // DEMO-1 held again in this watch, both others taken in.
                None if taken_in && base_waits(&events[start..], TICKET) > 0 => {
                    fs::write(&marker, "").unwrap();
                    bench.merge_into_main(&[("NEWS.md", "news\n")]);
                    bench.put_ticket("DEMO-9", "maintainer", "Done", &[], "", "A blocker.");
                    fix_at = Some(events.len());
                }
                // The first dispatch after the fix: another step is in
                // flight from the next pass on.
                Some(fix) if lock.is_none() && !drained(&events[fix..]).is_empty() => {
                    lock = Some(bench.dirs().ticket_lock(&eight).unwrap().unwrap());
                }
                _ => {}
            }
            fix_at.is_none_or(|fix| drained(&events[fix..]).len() < 2)
        },
    );
    let events = bench.events();
    let fix = fix_at.expect("the fix landed");
    let lifted = events
        .iter()
        .position(|e| {
            e.kind == EventKind::Decision
                && e.data.get("base") == Some(&json!("checked"))
                && e.data["change"] == json!("lifted")
                && e.data["commit"] == json!(held)
        })
        .unwrap_or_else(|| panic!("never lifted\n{printed}"));
    let dispatches: Vec<(usize, String)> = drained(&events)
        .into_iter()
        .filter(|(at, _)| *at >= fix)
        .collect();
    assert!(
        dispatches.len() >= 2 && dispatches[0].0 < lifted && lifted < dispatches[1].0,
        "{dispatches:?}, lifted at {lifted}\n{printed}"
    );
    assert_eq!(dispatches[0].1, "DEMO-2");
    let due = outcomes
        .iter()
        .filter(|(id, outcome)| {
            id == TICKET && matches!(outcome, Err(Stop::BaseHeld { due: true, .. }))
        })
        .count();
    assert_eq!(due, 0, "its check ran beside the step in flight\n{printed}");
    assert!(lock.is_some(), "a step was in flight\n{printed}");
}

/// OWL-660, criterion 4 in a drain, under `policy.max_in_flight = 3`: while
/// another base check runs (the base lock held), DEMO-1's done Build fails
/// its gate on a setup the base fails too, and its check waits, pending. No
/// other step waits for it: DEMO-2, put in the ready column then, is taken
/// in and dispatched while DEMO-1's check still waits. Once
/// the other check ended, the next pass runs DEMO-1's check, no clock moved
/// by the test.
#[test]
fn a_pending_check_holds_no_other_step() {
    use super::drain_scenarios::intake_declaring;

    let bench = Bench::build_admitting(
        "maintainer",
        "assignee = \"maintainer\"\nlabels = [\"agent\"]\n",
        "max_in_flight = 3\nbase_repair = false\n",
        ", parked = \"Parked\"",
        "admit = { label = \"agent\" }\nadmitters = [\"maintainer\"]",
    );
    let marker = bench.tmp.path().join("store-has-rollup");
    fs::write(&marker, "").unwrap();
    let held = with_setup(&bench, &setup_line(&marker), None);
    let lost = marker.clone();
    let lose: During = (2, Box::new(move || fs::remove_file(&lost).unwrap()));
    let pending = |bench: &Bench| {
        base::read(&bench.dirs()).is_ok_and(|checks| {
            checks.standing().any(|check| {
                check.commit == held
                    && matches!(check.entry, owlshift_core::base::Entry::Pending { .. })
            })
        })
    };
    let other_check = bench.dirs().base_lock().unwrap().unwrap();
    let (_, printed) = drain_until(
        &bench,
        vec![
            bench.reply(None, Some(&intake_declaring(&["app"], &[]))),
            bench.reply(Some("Hello"), Some(DONE)),
        ],
        vec![lose],
        &mut |_| !pending(&bench),
    );
    assert!(pending(&bench), "{printed}");

    bench.put_ticket(
        "DEMO-2",
        "maintainer",
        "Todo",
        &["agent"],
        "",
        "Document it.",
    );
    let start = bench.events().len();
    let (_, printed) = drain_until(
        &bench,
        // Its Build's setup fails before any harness, the marker gone: its
        // own check waits too.
        vec![bench.reply(None, Some(&intake_declaring(&["docs"], &[])))],
        Vec::new(),
        &mut |_| drained(&bench.events()[start..]).is_empty(),
    );
    let events = bench.events();
    assert_eq!(
        drained(&events[start..])
            .into_iter()
            .map(|(_, id)| id)
            .collect::<Vec<_>>(),
        ["DEMO-2"],
        "{printed}"
    );
    assert!(pending(&bench), "DEMO-1's check still waits\n{printed}");
    assert!(checks_made(&bench).is_empty(), "{printed}");
    drop(other_check);

    let (_, printed) = drain_until(&bench, Vec::new(), Vec::new(), &mut |_| {
        checks_made(&bench).is_empty()
    });
    assert!(
        checks_made(&bench)
            .iter()
            .any(|(commit, change, _)| *commit == held && change == "opened"),
        "{printed}"
    );
}
