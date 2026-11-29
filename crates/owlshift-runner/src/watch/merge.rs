//! Watch's merge on green (D14, OWL-445; architecture section 5, "Merge on
//! green"): at a pass whose read of a followed pull request is green and
//! that left nothing due, the facts `owlshift_core::follow::merge_due`
//! decides on, read without the lock but the stage and the ticket ref, read
//! again under it; then the last read, `confirm_merge`, the merge under way
//! kept in the ref, the Writer's merge and its answer. A base that moved
//! since the push merges as it is when its move leaves the delivery's paths
//! alone (OWL-520); otherwise it gets a refresh rebase, a repair step of its
//! own. Every
//! condition the core checks is the core's; this is the reading, the
//! locking, the writing and the telling.

use std::collections::HashMap;
use std::io::Write;

use jiff::Timestamp;
use serde_json::json;

use owlshift_adapters::forge::{self, Branch, CommitId, MergeAnswer, ReviewDecision};
use owlshift_contracts::Role;
use owlshift_contracts::event::EventKind;
use owlshift_contracts::ids::TicketId;
use owlshift_contracts::refs::{DeliveredPullRequest, Merging, TicketDelivery};
use owlshift_contracts::step::{StepEnd, StepKind};
use owlshift_core::floor::MergeGrant;
use owlshift_core::follow::{
    self as core, Decision, EndReason, FirstGreen, LastRead, MergeBlocker, MergeDue, MergeFacts,
    MergePolicy, MergeQuestion, ReviewState,
};
use owlshift_core::state::{Status, TicketState};
use owlshift_core::vocab::{MergeSwitch, Stage};

use super::{Continued, HeldBack, Memory, Seen, Until, Watch};
use crate::events::{Data, EventSink, data};
use crate::follow::{self, MergeRefused, Switch};
use crate::merge::{self, MovedBase};
use crate::on_demand::PIPELINE;
use crate::project::{self, ProjectLock, TicketLock};
use crate::ticket_ref::{self, ProposalsFile, RefAt, Stored, TicketRecord};
use crate::usage as machine_usage;
use crate::writer::{WriteError, Writer};

/// The base heads merge on green read at this pass, by base branch: one
/// read a pass serves every pull request of the project (OWL-445).
pub(super) type BaseHeads = HashMap<String, Result<String, forge::Error>>;

/// Why [`Watch::merge_lock`] holds nothing.
enum Unlocked {
    /// The project or the ticket is busy, or the ref moved since the
    /// snapshot: the next pass tries again, a wait told (OWL-499).
    Busy,
    /// Quarantined, no longer a followed ticket at Watch, or a ref that
    /// does not read (warned of): nothing to tell here.
    Gone,
}

/// What the merge step holds under the lock: the locks, the ticket ref read
/// again under them, its delivery, and the base head read at this pass.
struct Locked {
    _project: ProjectLock,
    ticket_lock: TicketLock,
    current: Stored,
    delivery: TicketDelivery,
    base_head: String,
}

impl Watch<'_> {
    /// Merge on green for `ticket`, whose ref the pass left at `at`, its
    /// pull request read green in `seen` with nothing due (OWL-445). Never
    /// on a project whose `[forge] merge`, read at the base branch's head
    /// at this pass, is `never`: then nothing more is read.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn merge(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        continued: &mut Continued<'_>,
        ticket: &TicketId,
        stored: &Stored,
        at: RefAt,
        seen: &follow::Seen,
    ) {
        let on_demand = self.on_demand;
        let now = (on_demand.clock)();
        let Some(delivery) = &stored.record.delivery else {
            return;
        };
        let (Some(pr), Some(pushed)) = (&delivery.pull_request, &delivery.pushed) else {
            return;
        };
        // Every wait below is told (OWL-499; architecture section 5,
        // "Merge on green", "Waits told"), but those that say themselves.
        if let Some(until) = memory.following.pause(now) {
            let wait = ("forge_paused", data([("until", json!(until))]));
            return self.tell_wait(memory, sink, out, ticket, pr, pushed, wait);
        }
        // An operator's pause (OWL-438): Owlshift merges nothing, nor reads
        // for a merge; the first pass after its lift decides it again.
        if self.operator_paused(memory, sink, out) {
            return;
        }
        let base_head = match self.base_head(memory, &delivery.base_branch) {
            Ok(head) => head,
            Err(error) => {
                return self.merge_read_failed(memory, sink, ticket, ("base", &error), now);
            }
        };
        let settings = match self.switch(memory, &delivery.base_branch, &base_head) {
            Ok(Some(settings)) => settings,
            // The project is busy: the next pass reads it.
            Ok(None) => {
                let wait = ("merge_busy", Data::new());
                return self.tell_wait(memory, sink, out, ticket, pr, pushed, wait);
            }
            Err(reason) => return self.merge_unread(memory, sink, ticket, "switch", reason),
        };
        // An owed overlap refresh reads on whoever merges (OWL-654; decided
        // Q1): the stage, the questions, the person's steps and the draft
        // say when it runs.
        let owed = memory.refreshes.due(ticket);
        if settings.switch == MergeSwitch::Never && owed.is_none() {
            return;
        }
        // A refusal that will not pass holds this head and base back, until
        // a person's `continue` asks again; it holds no owed refresh.
        if owed.is_none()
            && memory
                .following
                .merge_held(ticket, pushed, &base_head, delivery.merge_retry)
        {
            return;
        }
        let tracker = &on_demand.config.tracker;
        let labels = match on_demand.tracker.ticket(ticket) {
            Ok(found) => found.labels,
            Err(e) => {
                let reason = format!("reading the ticket's labels: {e}");
                return self.merge_unread(memory, sink, ticket, "label", reason);
            }
        };
        // Under the project's lock from here: the ticket ref read again, the
        // stage, the last read and the call (architecture section 5, "The
        // call").
        let locked = match self.merge_lock(memory, sink, ticket, &at.commit, &base_head) {
            Ok(locked) => locked,
            Err(Unlocked::Busy) => {
                let wait = ("merge_busy", Data::new());
                return self.tell_wait(memory, sink, out, ticket, pr, pushed, wait);
            }
            Err(Unlocked::Gone) => return,
        };
        let current = &locked.current;
        let stage = match on_demand.tracker.stage(ticket) {
            Ok(stage) => stage,
            Err(e) => {
                let reason = format!("reading the ticket's stage: {e}");
                return self.merge_unread(memory, sink, ticket, "stage", reason);
            }
        };
        memory.following.merge_read(ticket);
        let questions = merge::questions(&current.record.questions);
        let gate = on_demand.config.gate_policy();
        // Who lifts a `security` hold: the base's `policy.security_merge`,
        // the ticket's variant from the labels just read and the ref read
        // under the lock (OWL-664).
        let security = merge::security_rule(settings.security, || {
            merge::merge_variant(
                &labels,
                current.record.intake.as_ref(),
                on_demand.config.pipeline.default,
            )
        });
        let policy = MergePolicy {
            switch: settings.switch,
            method: settings.method,
            gate: &gate,
            security,
        };
        let first = memory.following.first_green(ticket, now);
        let delivery = &locked.delivery;
        // The ref under the lock says which head the merge expects.
        let Some(pushed) = delivery.pushed.as_deref() else {
            return;
        };
        let mut facts = MergeFacts {
            decision: &seen.decision,
            pushed,
            first_green: first
                .as_ref()
                .map(|(head, ago)| FirstGreen { head, ago: *ago }),
            base_head: &base_head,
            base_at_push: delivery.base_at_push.as_deref(),
            // Read below when it is the condition that decides (OWL-520).
            disjoint: false,
            // Read below when it is the condition that decides (OWL-521).
            base_checks: None,
            // Read below when it is the condition that decides (OWL-657).
            ci_skipped: None,
            labeled: labels.iter().any(|label| label == core::MERGE_LABEL),
            excluded: tracker
                .exclude
                .as_ref()
                .is_some_and(|exclude| labels.contains(exclude)),
            questions: &questions,
            // The steps the ticket owes a person before the merge, as the
            // ref read under the lock keeps its plan (OWL-619).
            person_steps: merge::person_steps(current.record.plan.as_ref()),
            at_review: stage == tracker.states.review,
            // Read below when it is the condition that decides: the pass's
            // own read (`FOLLOW_QUERY`, whose text fixtures recorded live
            // pin) does not say it.
            draft: false,
            something_due: merge::owes_first(delivery),
            // An owed overlap refresh (OWL-654), read at this pass.
            overlap: owed.as_deref(),
        };
        let read = seen.merge_read();
        // An owed overlap refresh runs once the pull request could otherwise
        // merge, onto the base head of this pass (OWL-654; architecture
        // section 5, "Tolerated overlap", "The refresh"); until then its
        // wait is told, and nothing merges.
        if let Some(refresh) = core::overlap_refresh(&gate, security, &facts, &read) {
            let onto = refresh.onto.to_owned();
            let mut wait = refresh.wait;
            if needs_draft(wait.as_ref()) {
                match on_demand.forge.merge_read(pr.number) {
                    Ok(read) => facts.draft = read.draft,
                    Err(error) => {
                        return self.merge_read_failed(
                            memory,
                            sink,
                            ticket,
                            ("pull_request", &error),
                            now,
                        );
                    }
                }
                wait = core::overlap_refresh(&gate, security, &facts, &read)
                    .and_then(|owed| owed.wait);
            }
            let pushed = pushed.to_owned();
            drop(locked);
            match wait {
                None => self.refresh(memory, sink, out, continued, (ticket, pr, &pushed), at),
                Some(blocker) => {
                    let wait = merge::refresh_wait(&onto, &blocker);
                    self.tell_refresh(memory, sink, out, ticket, pr, &pushed, wait);
                }
            }
            return;
        }
        let mut due = core::merge_due(&policy, &facts, &read);
        if needs_draft(waits_on(&due)) {
            let draft = match on_demand.forge.merge_read(pr.number) {
                Ok(read) => read.draft,
                Err(error) => {
                    return self.merge_read_failed(
                        memory,
                        sink,
                        ticket,
                        ("pull_request", &error),
                        now,
                    );
                }
            };
            facts.draft = draft;
            due = core::merge_due(&policy, &facts, &read);
        }
        // A base that moved since the push, the condition that decides: the
        // merge goes on when its move leaves the delivery's paths alone
        // (OWL-520; architecture section 5, "The base the checks ran on").
        if due == MergeDue::Wait(MergeBlocker::BaseMoved)
            && let Some(at_push) = delivery.base_at_push.as_deref()
        {
            let base = (delivery.base_branch.as_str(), base_head.as_str());
            let moved = self.moved_base(memory, ticket, pushed, at_push, base);
            facts.disjoint = moved.disjoint();
            due = core::merge_due(&policy, &facts, &read);
            self.tell_moved(
                memory,
                sink,
                out,
                (ticket, pr),
                (pushed, at_push, &base_head),
                &moved,
            );
        }
        // A head no check ran on, every other condition held but the base's
        // checks, which count none for it: its delivery's commit messages,
        // read in the dedicated checkout, may not ask CI to skip it
        // (OWL-657). A failed read is no merge, retried at the next pass.
        if due == MergeDue::Wait(MergeBlocker::CommitsUnread) {
            match self.ci_skipped(&base_head, pushed) {
                Ok(skipped) => facts.ci_skipped = Some(skipped),
                Err(reason) => return self.merge_unread(memory, sink, ticket, "commits", reason),
            }
            due = core::merge_due(&policy, &facts, &read);
        }
        // A base that moved apart from the delivery, every other condition
        // held: its head's own checks decide last (OWL-521; architecture
        // section 5, "The base's own checks").
        let base_read;
        if due == MergeDue::Wait(MergeBlocker::BaseUnchecked) {
            let at_push = delivery
                .base_at_push
                .as_deref()
                .and_then(|c| CommitId::new(c).ok());
            let checks = Branch::new(&delivery.base_branch)
                .and_then(|branch| on_demand.forge.base_checks(&branch, at_push.as_ref()));
            match checks {
                Ok(checks) => base_read = follow::base_read_of(&checks),
                Err(error) => {
                    return self.merge_read_failed(
                        memory,
                        sink,
                        ticket,
                        ("base_checks", &error),
                        now,
                    );
                }
            }
            facts.base_checks = Some(&base_read);
            due = core::merge_due(&policy, &facts, &read);
        }
        let grant = match due {
            MergeDue::Merge(grant) => grant,
            MergeDue::Wait(MergeBlocker::BaseMoved) => {
                let pushed = pushed.to_owned();
                drop(locked);
                return self.refresh(memory, sink, out, continued, (ticket, pr, &pushed), at);
            }
            // A hold only a person lifts is told once per head (OWL-464),
            // outside the locks, since a notification may take seconds; any
            // other wait is told at its second pass (OWL-499).
            MergeDue::Wait(blocker) => {
                let pushed = pushed.to_owned();
                drop(locked);
                if let Some(key) = blocker.kept_for_a_person() {
                    let question = core::held_question(&gate, security, &questions)
                        .filter(|(_, held)| *held == blocker)
                        .map(|(question, _)| question);
                    let waits = (pushed.as_str(), &blocker, key, question);
                    let no_checks = no_checks(seen);
                    self.waits_for_person(memory, sink, out, (ticket, pr, no_checks), waits);
                } else if let Some(wait) = merge::blocker_wait(&blocker) {
                    self.tell_wait(memory, sink, out, ticket, pr, &pushed, wait);
                }
                return;
            }
        };
        // The last read, right before the call (OWL-446).
        let last = match on_demand.forge.merge_read(pr.number) {
            Ok(last) => last,
            Err(error) => {
                return self.merge_read_failed(memory, sink, ticket, ("pull_request", &error), now);
            }
        };
        let confirmed = core::confirm_merge(
            grant,
            &delivery.base_branch,
            &locked.base_head,
            &LastRead {
                state: core_state(last.state),
                head: last.head.as_str(),
                base: last.base.as_str(),
                base_head: last.base_head.as_str(),
                draft: last.draft,
                review: review_state(last.review),
            },
        );
        let grant = match confirmed {
            MergeDue::Merge(grant) => grant,
            MergeDue::Wait(
                blocker @ (MergeBlocker::ReviewRequired | MergeBlocker::ChangesRequested),
            ) => {
                let reason = merge::blocker_words(&blocker);
                let refused = MergeRefused {
                    head: pushed.to_owned(),
                    base: base_head.clone(),
                    at: now,
                    review: true,
                };
                return self
                    .refused_for_good(memory, sink, out, ticket, pr, refused, None, &reason);
            }
            // The next pass reads what changed: a base that moved gets its
            // refresh rebase then. Told at its second pass (OWL-499).
            MergeDue::Wait(blocker) => {
                let pushed = pushed.to_owned();
                drop(locked);
                if let Some(wait) = merge::blocker_wait(&blocker) {
                    self.tell_wait(memory, sink, out, ticket, pr, &pushed, wait);
                }
                return;
            }
        };
        memory.following.review_cleared(ticket);
        // What its `pr_merged` event records of the `security` rule (OWL-664).
        let recorded = merge::security_data(security, &questions);
        self.merge_now(
            memory,
            sink,
            out,
            ticket,
            pr,
            (locked, recorded),
            grant,
            seen,
            now,
        );
    }

    /// The merge granted and confirmed: `merging` kept in the ref, the
    /// Writer's merge, and its answer (architecture section 5, "Its
    /// answers"), `recorded` what its `pr_merged` event records of the
    /// `security` rule (OWL-664).
    #[allow(clippy::too_many_arguments)]
    fn merge_now(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        ticket: &TicketId,
        pr: &DeliveredPullRequest,
        (locked, recorded): (Locked, Data),
        grant: MergeGrant,
        seen: &follow::Seen,
        now: Timestamp,
    ) {
        let on_demand = self.on_demand;
        let merging = Merging {
            commit: grant.head().to_owned(),
            method: grant.method(),
        };
        let mut record = locked.current.record.clone();
        if let Some(delivery) = record.delivery.as_mut() {
            delivery.merging = Some(merging.clone());
        }
        let Some(commit) = self.keep_merge(memory, sink, ticket, &locked, &record) else {
            return;
        };
        let answer =
            Writer::new(on_demand.tracker).merge_pull_request(on_demand.forge, pr.number, &grant);
        let head = grant.head();
        // A merge decided on a base that moved since the push (OWL-520).
        let on_moved_base =
            locked.delivery.base_at_push.as_deref() != Some(locked.base_head.as_str());
        // What the ref keeps once the merge did not happen: no merge under
        // way.
        let unmerged = |record: &TicketRecord| {
            let mut record = record.clone();
            if let Some(delivery) = record.delivery.as_mut() {
                delivery.merging = None;
            }
            record
        };
        match answer {
            Ok(MergeAnswer::Merged { commit: merged }) => {
                self.merged(
                    memory,
                    sink,
                    out,
                    ticket,
                    pr,
                    &locked,
                    (&record, &commit),
                    (&merging, recorded),
                    merged,
                    seen,
                    now,
                );
            }
            Ok(MergeAnswer::HeadMoved { message }) => {
                let _ =
                    self.keep_merge_at(memory, sink, ticket, &locked, &unmerged(&record), &commit);
                let event = merge::refused_data(pr.number, head, false, Some(409), &message);
                sink.emit(ticket, None, EventKind::Decision, event);
            }
            // Refused on a moved base, whatever GitHub says: that head
            // merges only on the base its checks ran on, so the next pass
            // gets it a refresh rebase, and no one is notified (OWL-520;
            // architecture section 5, "A refusal on a moved base").
            Ok(MergeAnswer::Refused(refusal)) if on_moved_base => {
                let _ =
                    self.keep_merge_at(memory, sink, ticket, &locked, &unmerged(&record), &commit);
                memory.following.refuse_moved(ticket, head);
                let mut event = merge::refused_data(
                    pr.number,
                    head,
                    false,
                    Some(refusal.status),
                    &refusal.message,
                );
                event.insert("refresh".to_owned(), json!(true));
                sink.emit(ticket, None, EventKind::Decision, event);
                self.line(
                    out,
                    &format!(
                        "{ticket}: GitHub refused to merge pull request #{} on a base that moved \
                         since the push ({}); the next pass gets it a refresh rebase",
                        pr.number,
                        refusal.message.trim_end_matches('.')
                    ),
                );
            }
            // On the base its checks ran on, a head no check ran on takes any
            // refusal as final (OWL-657): GitHub's words for a check its
            // branch protection requires and no workflow runs were not
            // observed, and one read as passing would be tried every pass.
            Ok(MergeAnswer::Refused(refusal)) if refusal.may_pass && !no_checks(seen) => {
                let _ =
                    self.keep_merge_at(memory, sink, ticket, &locked, &unmerged(&record), &commit);
                let event = merge::refused_data(
                    pr.number,
                    head,
                    false,
                    Some(refusal.status),
                    &refusal.message,
                );
                sink.emit(ticket, None, EventKind::Decision, event);
            }
            Ok(MergeAnswer::Refused(refusal)) => {
                let _ =
                    self.keep_merge_at(memory, sink, ticket, &locked, &unmerged(&record), &commit);
                let refused = MergeRefused {
                    head: head.to_owned(),
                    base: locked.base_head.clone(),
                    at: now,
                    review: false,
                };
                self.refused_for_good(
                    memory,
                    sink,
                    out,
                    ticket,
                    pr,
                    refused,
                    Some(refusal.status),
                    &refusal.message,
                );
            }
            // It may have merged: `merging` stays, and the next read says.
            Ok(MergeAnswer::NoVerdict { reason }) => {
                sink.emit(
                    ticket,
                    None,
                    EventKind::Warning,
                    data([
                        ("what", json!("merge_unanswered")),
                        ("pull_request", json!(pr.number)),
                        ("head", json!(head)),
                        ("reason", json!(reason)),
                    ]),
                );
            }
            // The call ran nothing: a refused token, a spent budget, or the
            // floor.
            Err(error) => {
                let _ =
                    self.keep_merge_at(memory, sink, ticket, &locked, &unmerged(&record), &commit);
                match error {
                    WriteError::Forge(error) => {
                        self.merge_read_failed(memory, sink, ticket, ("merge", &error), now);
                    }
                    other => {
                        let reason = format!("merging pull request #{}: {other}", pr.number);
                        self.merge_unread(memory, sink, ticket, "merge", reason);
                    }
                }
            }
        }
    }

    /// GitHub merged it: the MERGED comment, then the ref ends the
    /// following, then the `pr_merged` event and the end's own. A comment
    /// that cannot be posted leaves `merging` in the ref, so the next read
    /// of the pull request merged posts it ([`Self::write_merged`]).
    #[allow(clippy::too_many_arguments)]
    fn merged(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        ticket: &TicketId,
        pr: &DeliveredPullRequest,
        locked: &Locked,
        (record, commit): (&TicketRecord, &str),
        (merging, recorded): (&Merging, Data),
        merged: CommitId,
        seen: &follow::Seen,
        now: Timestamp,
    ) {
        let on_demand = self.on_demand;
        let no_checks = no_checks(seen);
        if let Err(reason) = merge::tell_merged(
            on_demand,
            ticket,
            pr,
            merging,
            (Some(merged.clone()), Some(no_checks)),
            sink,
        ) {
            return self.merge_warning(memory, sink, ticket, "merged_unposted", "merged", reason);
        }
        let ended = follow::Seen {
            decision: Decision::End(EndReason::Merged),
            ..seen.clone()
        };
        let stored = Stored {
            record: record.clone(),
            commit: commit.to_owned(),
            proposals: locked.current.proposals.clone(),
        };
        let change = follow::changed(&stored.record, PIPELINE, &ended, now);
        let written = match change {
            Ok(Some(changed)) => {
                self.keep_merge_at(memory, sink, ticket, locked, &changed.record, commit)
            }
            Ok(None) => Some(commit.to_owned()),
            Err(reason) => {
                return self.merge_warning(memory, sink, ticket, "merge_unkept", "end", reason);
            }
        };
        if written.is_none() {
            return;
        }
        let bases = locked
            .delivery
            .base_at_push
            .as_deref()
            .map(|at_push| (at_push, locked.base_head.as_str()));
        let told = (Some(&merged), Some(no_checks));
        merge::merged_event(ticket, pr.number, merging, told, bases, recorded, sink);
        if let Some(event) = memory.following.events(ticket, &ended) {
            sink.emit(ticket, None, EventKind::Decision, event);
        }
        let unchecked = if no_checks {
            ", no check having run on it"
        } else {
            ""
        };
        self.line(
            out,
            &format!(
                "{ticket}: pull request #{} {}: merged by me ({}) at {}{unchecked}, under \
                 merge on green",
                pr.number,
                pr.url,
                merging.method.as_str(),
                merging.commit
            ),
        );
    }

    /// A merge refused for good: one `merge_refused` event and one
    /// notification per head and base (and per review kept), none again
    /// while watch remembers it.
    #[allow(clippy::too_many_arguments)]
    fn refused_for_good(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        ticket: &TicketId,
        pr: &DeliveredPullRequest,
        refused: MergeRefused,
        status: Option<u16>,
        reason: &str,
    ) {
        let head = refused.head.clone();
        if !memory.following.merge_refused(ticket, refused) {
            return;
        }
        let event = merge::refused_data(pr.number, &head, true, status, reason);
        sink.emit(ticket, None, EventKind::Decision, event);
        self.line(
            out,
            &format!(
                "{ticket}: merge on green of pull request #{} refused: {}. A person must act; \
                 `owlshift continue {ticket}` asks for another try",
                pr.number,
                reason.trim_end_matches('.')
            ),
        );
        merge::notify_refused(self.on_demand, ticket, pr.number, reason, sink);
    }

    /// A green pull request merge on green leaves for a person, at `head`,
    /// for `blocker`, whose key is `key`, with the question that holds, if
    /// one does (OWL-464; architecture section 5, "Merge on green", "Kept
    /// for a person"): one `merge_waits` event, one line and one
    /// notification per head and hold, none again while watch remembers it.
    fn waits_for_person(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        (ticket, pr, no_checks): (&TicketId, &DeliveredPullRequest, bool),
        (head, blocker, key, question): (&str, &MergeBlocker, &'static str, Option<&MergeQuestion>),
    ) {
        if !memory.following.merge_waits(ticket, head, key) {
            return;
        }
        let reason = merge::hold_words(blocker, question);
        let event = merge::waits_data(pr.number, head, blocker, question, no_checks);
        sink.emit(ticket, None, EventKind::Decision, event);
        self.line(
            out,
            &format!(
                "{ticket}: pull request #{} {} {} and waits for a person: I will not merge \
                 it, as {reason}. Merge it yourself once you have read it",
                pr.number,
                pr.url,
                merge::standing_words(no_checks)
            ),
        );
        merge::notify_waits(
            self.on_demand,
            ticket,
            (pr.number, no_checks),
            &reason,
            sink,
        );
    }

    /// What merge on green reads of the base's move from `at_push` to
    /// `base_head` for `ticket`'s delivery `pushed` (OWL-520; architecture
    /// section 5, "The base the checks ran on"): [`MovedBase::Refused`] once
    /// GitHub refused this head's merge on a moved base; else read in the
    /// dedicated checkout, under the project's lock the caller holds,
    /// fetched first when it lacks one of the three commits, with the
    /// project's `policy.refresh_exempt` at `base_head` of `branch` (OWL-656).
    /// Nothing is kept: a reading git could not make is made again at the
    /// next pass.
    fn moved_base(
        &self,
        memory: &Memory,
        ticket: &TicketId,
        pushed: &str,
        at_push: &str,
        (branch, base_head): (&str, &str),
    ) -> MovedBase {
        if memory.following.moved_refused(ticket, pushed) {
            return MovedBase::Refused;
        }
        if let Err(why) = self.fetch_lacking(&[pushed, at_push, base_head]) {
            return MovedBase::Unread(why);
        }
        let on_demand = self.on_demand;
        let checkout = on_demand.dirs.checkout();
        MovedBase::read(
            &on_demand.executor.git,
            &checkout,
            pushed,
            at_push,
            (branch, base_head),
        )
    }

    /// Whether a commit of `ticket`'s delivery between `base_head` and
    /// `pushed` asks CI to skip it (OWL-657; [`merge::ci_skipped`]), read in
    /// the dedicated checkout under the project's lock the caller holds,
    /// fetched first when it lacks either commit.
    fn ci_skipped(&self, base_head: &str, pushed: &str) -> Result<bool, String> {
        self.fetch_lacking(&[pushed, base_head])?;
        let on_demand = self.on_demand;
        let checkout = on_demand.dirs.checkout();
        merge::ci_skipped(&on_demand.executor.git, &checkout, base_head, pushed)
    }

    /// Fetches the dedicated checkout when it lacks one of `commits`.
    fn fetch_lacking(&self, commits: &[&str]) -> Result<(), String> {
        let on_demand = self.on_demand;
        let git = &on_demand.executor.git;
        let checkout = on_demand.dirs.checkout();
        let held = |commit: &&str| {
            let object = format!("{commit}^{{commit}}");
            git.output(&checkout, &["cat-file", "-e", &object], None)
                .is_ok_and(|out| out.success())
        };
        if commits.iter().all(held) {
            return Ok(());
        }
        project::sync_checkout(git, on_demand.dirs, on_demand.remote_url)
            .map(drop)
            .map_err(|why| format!("fetching the dedicated checkout: {why}"))
    }

    /// Tells `moved`, what merge on green read of the base of `ticket`'s
    /// pull request `pr` at `head`, moved from `at_push` to `base`
    /// (OWL-520): once per head, base head and reason, one `decision` event
    /// (`watch` `base_moved`) and one line. No notification: a refresh or a
    /// merge follows by itself.
    fn tell_moved(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        (ticket, pr): (&TicketId, &DeliveredPullRequest),
        (head, at_push, base): (&str, &str, &str),
        moved: &MovedBase,
    ) {
        if !memory
            .following
            .moved_told(ticket, head, base, moved.reason())
        {
            return;
        }
        let event = moved.data(pr.number, head, at_push, base);
        sink.emit(ticket, None, EventKind::Decision, event);
        self.line(out, &format!("{ticket}: {}", moved.words(pr.number)));
    }

    /// A base that moved since the push, the pull request `pr` of `ticket`
    /// green at `head` and the merge otherwise due: a repair step of its
    /// own, the refresh rebase, held as a repair is. What holds it back is
    /// told at its second pass (OWL-499): a hold its last step left, a
    /// usage limit, the machine's run slots, another ticket's base check,
    /// a busy project or ticket; never a stop, an operator's pause, told
    /// for the project, or a ref that moved, which the next pass reads.
    fn refresh(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        continued: &mut Continued<'_>,
        (ticket, pr, head): (&TicketId, &DeliveredPullRequest, &str),
        at: RefAt,
    ) {
        let kind = StepKind::Repair {
            failing_for_ms: None,
            merge_refresh: true,
        };
        let run = self.held_run(
            memory,
            sink,
            out,
            continued,
            ticket,
            Seen::at(at, None),
            (kind, Some(Role::Rebase)),
            None,
        );
        let wait = match run {
            Err(HeldBack::Paused | HeldBack::DarkWake) => return,
            Err(HeldBack::Held(until)) => {
                let until = match until {
                    Until::At(at) => Some(at),
                    Until::Person => None,
                };
                ("refresh_held", data([("until", json!(until))]))
            }
            Err(HeldBack::Usage { harness, until_ms }) => (
                "refresh_usage_limit",
                data([
                    ("harness", json!(machine_usage::key(harness))),
                    ("until", json!(machine_usage::at(until_ms))),
                ]),
            ),
            Ok(Some(StepEnd::NoSlot)) => ("refresh_run_cap", Data::new()),
            // No refresh waits for a base check since OWL-660: the
            // `refresh_base_check` wait is no longer told.
            Ok(Some(StepEnd::Busy))
                if self.stopping().is_none() && memory.operator_pause.is_none() =>
            {
                ("refresh_busy", Data::new())
            }
            Ok(_) => return,
        };
        self.tell_wait(memory, sink, out, ticket, pr, head, wait);
    }

    /// A followed pull request whose head `head` lists no check at all,
    /// none for less than ten minutes (OWL-657; architecture section 5,
    /// "Merge on green", "A pull request no check runs on"): merge on green
    /// reads nothing more for it yet, its holds included, since a check may
    /// still register. On a project whose `[forge] merge`, read at the base
    /// branch's head, is not `never`, the wait is told as the others are
    /// (OWL-499), with when the ten minutes end; a read that fails, a busy
    /// project or an operator's pause tells nothing, the merge step telling
    /// them once the window ends.
    pub(super) fn no_checks_yet(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        ticket: &TicketId,
        delivery: &TicketDelivery,
        head: &str,
    ) {
        let (Some(pr), Some(until)) = (
            &delivery.pull_request,
            memory.following.no_checks_until(ticket, head),
        ) else {
            return;
        };
        if delivery.pushed.as_deref() != Some(head) || self.operator_paused(memory, sink, out) {
            return;
        }
        let Ok(base_head) = self.base_head(memory, &delivery.base_branch) else {
            return;
        };
        match self.switch(memory, &delivery.base_branch, &base_head) {
            Ok(Some(settings)) if settings.switch != MergeSwitch::Never => {
                let wait = ("merge_no_checks", data([("until", json!(until))]));
                self.tell_wait(memory, sink, out, ticket, pr, head, wait);
            }
            _ => {}
        }
    }

    /// Tells `wait`, a reason and its fields, for which `ticket`'s pull
    /// request `pr`, read green at `head`, or with no check at all
    /// (OWL-657), is neither merged nor refreshed at this pass (OWL-499;
    /// architecture section 5, "Merge on green", "Waits told"): at the
    /// second pass that finds it on that head, once, one `decision` event
    /// (`watch` `waits`) and one line, in the words `owlshift why` shows it
    /// with. No notification: it lifts by itself, or the person who caused
    /// it knows.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tell_wait(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        out: &mut dyn Write,
        ticket: &TicketId,
        pr: &DeliveredPullRequest,
        head: &str,
        (reason, fields): (&'static str, Data),
    ) {
        let event = merge::wait_data(pr.number, head, reason, fields);
        if !memory.following.merge_told(ticket, head, &event) {
            return;
        }
        let words = merge::wait_words(reason, &event).unwrap_or_else(|| reason.replace('_', " "));
        sink.emit(ticket, None, EventKind::Decision, event);
        self.line(out, &format!("{ticket}: {words}"));
    }

    /// The project's lock, then the ticket's, while the ref is still at
    /// `seen` and keeps a ticket at Watch whose delivery is followed: the
    /// ref read again under them. [`Unlocked::Busy`] when busy or moved;
    /// [`Unlocked::Gone`] when quarantined, no longer at Watch or followed,
    /// or when the ref cannot be read, which is warned of.
    fn merge_lock(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        seen: &str,
        base_head: &str,
    ) -> Result<Locked, Unlocked> {
        let on_demand = self.on_demand;
        let (project, ticket_lock) = match self.locked_at(ticket, seen) {
            Ok(Some(locks)) => locks,
            Ok(None) => return Err(Unlocked::Busy),
            Err(reason) => {
                self.merge_unread(memory, sink, ticket, "questions", reason);
                return Err(Unlocked::Gone);
            }
        };
        if !matches!(on_demand.dirs.quarantine(), Ok(None)) {
            return Err(Unlocked::Gone);
        }
        let git = &on_demand.executor.git;
        let current = match ticket_ref::read(git, &on_demand.dirs.checkout(), ticket) {
            Ok(Some(current)) => current,
            Ok(None) => return Err(Unlocked::Gone),
            Err(reason) => {
                let reason = format!("reading the ticket's ref: {reason}");
                self.merge_unread(memory, sink, ticket, "questions", reason);
                return Err(Unlocked::Gone);
            }
        };
        let at_watch = TicketState::try_from(&current.record.state)
            .is_ok_and(|state| state.status() == Status::Active(Stage::Watch));
        let delivery = current
            .record
            .delivery
            .clone()
            .filter(TicketDelivery::followed)
            .ok_or(Unlocked::Gone)?;
        if !at_watch {
            return Err(Unlocked::Gone);
        }
        Ok(Locked {
            _project: project,
            ticket_lock,
            current,
            delivery,
            base_head: base_head.to_owned(),
        })
    }

    /// Writes `record` as the ticket's ref from the one `locked` read,
    /// under its locks; returns where the ref is then, `None` with a
    /// warning when it could not be kept.
    fn keep_merge(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        locked: &Locked,
        record: &TicketRecord,
    ) -> Option<String> {
        self.keep_merge_at(memory, sink, ticket, locked, record, &locked.current.commit)
    }

    /// [`Self::keep_merge`] from the ref at `from`.
    fn keep_merge_at(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        locked: &Locked,
        record: &TicketRecord,
        from: &str,
    ) -> Option<String> {
        match self.write_ref(
            &locked.ticket_lock,
            ticket,
            record,
            ProposalsFile::Keep,
            from,
        ) {
            Ok(commit) => Some(commit),
            Err(reason) => {
                let reason = format!("keeping the merge in the ticket's ref: {reason}");
                self.merge_warning(memory, sink, ticket, "merge_unkept", "ref", reason);
                None
            }
        }
    }

    /// A merge on green read that failed: the forge's warnings, as a look's.
    fn merge_read_failed(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        (fact, error): (&'static str, &forge::Error),
        now: Timestamp,
    ) {
        // A spent budget holds every forge read, told once a pause, as a
        // look's; anything else is this merge's, told once until it reads.
        if error.kind == forge::ErrorKind::RateLimited {
            for warning in memory.following.read_failed(ticket, error, now) {
                sink.emit(ticket, None, EventKind::Warning, warning);
            }
            return;
        }
        self.merge_unread(memory, sink, ticket, fact, error.to_string());
    }

    /// One `merge_facts_unread` warning for `fact`, until every fact reads:
    /// no merge at this pass (architecture section 5, "When").
    fn merge_unread(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        fact: &'static str,
        reason: String,
    ) {
        self.merge_warning(memory, sink, ticket, "merge_facts_unread", fact, reason);
    }

    /// A warning `what` about `fact`, once until every fact of the merge
    /// reads again.
    fn merge_warning(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        what: &'static str,
        fact: &'static str,
        reason: String,
    ) {
        if !memory.following.merge_unread(ticket, fact) {
            return;
        }
        sink.emit(
            ticket,
            None,
            EventKind::Warning,
            data([
                ("what", json!(what)),
                ("fact", json!(fact)),
                ("reason", json!(reason)),
            ]),
        );
    }

    /// The head of `branch` on the forge, read once a pass.
    pub(super) fn base_head(
        &self,
        memory: &mut Memory,
        branch: &str,
    ) -> Result<String, forge::Error> {
        if let Some(read) = memory.base_heads.get(branch) {
            return read.clone();
        }
        let read = Branch::new(branch)
            .and_then(|branch| self.on_demand.forge.branch_head(&branch))
            .map(|head| head.to_string());
        memory.base_heads.insert(branch.to_owned(), read.clone());
        read
    }

    /// `[forge] merge` and `merge_method` at `commit` of `branch`, as kept
    /// or read in the dedicated checkout, fetched first under the project's
    /// lock when it does not hold that commit yet. `None` when the project
    /// is busy.
    fn switch(
        &self,
        memory: &mut Memory,
        branch: &str,
        commit: &str,
    ) -> Result<Option<Switch>, String> {
        if let Some(switch) = memory.following.switch_at(commit) {
            return Ok(Some(switch));
        }
        let on_demand = self.on_demand;
        let read = match merge::switch_in_checkout(on_demand, branch, commit)? {
            Some(switch) => switch,
            None => {
                let _lock = match on_demand.dirs.try_lock() {
                    Ok(Some(lock)) => lock,
                    Ok(None) => return Ok(None),
                    Err(e) => return Err(format!("the project's lock: {e}")),
                };
                project::sync_checkout(
                    &on_demand.executor.git,
                    on_demand.dirs,
                    on_demand.remote_url,
                )?;
                merge::switch_in_checkout(on_demand, branch, commit)?.ok_or_else(|| {
                    format!(
                        "the dedicated checkout does not hold {commit} of `{branch}` after a fetch"
                    )
                })?
            }
        };
        memory.following.keep_switch(commit, read);
        Ok(Some(read))
    }

    /// A read of `ticket`'s pull request that ended its following merged
    /// while the ref keeps the runner's merge under way (`merging`): the
    /// runner's merge, told once even after a crash between GitHub's
    /// answer and the ref write. Under the project's and the ticket's lock,
    /// while the ref is still the snapshot's: the MERGED comment, then
    /// `record`, the end, written. `None` with nothing written when busy or
    /// moved, or when the comment could not be posted (warned of), so the
    /// next read tries again.
    pub(super) fn write_merged(
        &self,
        memory: &mut Memory,
        sink: &mut EventSink<'_>,
        ticket: &TicketId,
        stored: &Stored,
        merging: &Merging,
        record: &TicketRecord,
    ) -> Result<Option<RefAt>, String> {
        let Some((_project, ticket_lock)) = self.locked_at(ticket, &stored.commit)? else {
            return Ok(None);
        };
        let delivery = stored.record.delivery.as_ref();
        let Some(pr) = delivery.and_then(|delivery| delivery.pull_request.as_ref()) else {
            return Ok(None);
        };
        if let Err(reason) =
            merge::tell_merged(self.on_demand, ticket, pr, merging, (None, None), sink)
        {
            self.merge_warning(memory, sink, ticket, "merged_unposted", "merged", reason);
            return Ok(None);
        }
        let commit = self.write_ref(
            &ticket_lock,
            ticket,
            record,
            ProposalsFile::Keep,
            &stored.commit,
        )?;
        Ok(Some(RefAt {
            commit,
            progress: ticket_ref::progress(record, stored.proposals.as_ref()),
        }))
    }
}

/// Whether the draft condition is the one that decides, `blocker` being
/// what merge on green or an owed overlap refresh (OWL-654) waits on with
/// the draft taken as not one, `None` when it would go on: every condition
/// before it held (architecture section 5, "When", in its order), so a
/// read says whether the pull request is a draft.
fn needs_draft(blocker: Option<&MergeBlocker>) -> bool {
    matches!(
        blocker,
        None | Some(
            MergeBlocker::SomethingDue
                | MergeBlocker::OverlapOwed
                | MergeBlocker::BaseUnknown
                | MergeBlocker::BaseMoved
                | MergeBlocker::GreenOnce
                | MergeBlocker::CommitsUnread
        )
    )
}

/// What `due` waits on, `None` for a merge: [`needs_draft`]'s reading.
fn waits_on(due: &MergeDue) -> Option<&MergeBlocker> {
    match due {
        MergeDue::Merge(_) => None,
        MergeDue::Wait(blocker) => Some(blocker),
    }
}

/// Whether `seen` read the pull request with no check at all (OWL-657):
/// the merge it leads to is said to be one no check ran on.
fn no_checks(seen: &follow::Seen) -> bool {
    seen.decision
        == (Decision::Follow {
            adopt: false,
            action: core::Action::NoChecks,
        })
}

fn core_state(state: forge::PrState) -> core::PrState {
    match state {
        forge::PrState::Open => core::PrState::Open,
        forge::PrState::Closed => core::PrState::Closed,
        forge::PrState::Merged => core::PrState::Merged,
    }
}

fn review_state(review: ReviewDecision) -> ReviewState {
    match review {
        ReviewDecision::NotRequired => ReviewState::NotRequired,
        ReviewDecision::Approved => ReviewState::Approved,
        ReviewDecision::Required => ReviewState::Required,
        ReviewDecision::ChangesRequested => ReviewState::ChangesRequested,
    }
}
