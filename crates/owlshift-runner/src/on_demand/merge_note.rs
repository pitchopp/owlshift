//! `owlshift continue` at Watch on a project that opted into merge on green
//! (D14, OWL-445; architecture section 5, "Merge on green", "`continue` at
//! Watch"): it never merges, since it has no earlier read to count as the
//! first green one. It keeps a person's asking for a merge, `merge_retry`,
//! which lifts a refusal watch keeps for the head, and says what watch's
//! next pass would do, by `owlshift_core::follow::merge_due` on the facts
//! it reads, the earlier green read taken as a minute old.

use owlshift_core::follow::{
    self as core, FirstGreen, GREEN_TWICE_AFTER, MergeDue, MergeFacts, MergePolicy,
};

use super::*;

impl OnDemand<'_> {
    /// What watch's next pass would do with the pull request `seen` read,
    /// on a project whose `[forge] merge`, read at the base this command
    /// fetched, is not `never`; `None` otherwise, which says that Owlshift
    /// never merges. Keeps `merge_retry` in the ref first.
    pub(super) fn merge_note(&self, p: &mut Prepared, seen: &Seen) -> Option<String> {
        let stored = p.stored.clone()?;
        let delivery = stored
            .record
            .delivery
            .clone()
            .filter(TicketDelivery::followed)?;
        let checkout = self.dirs.checkout();
        let settings =
            project::forge_merge_at(&self.executor.git, &checkout, &p.base).unwrap_or_default();
        if settings.switch == MergeSwitch::Never {
            return None;
        }
        const NEVER: &str = "`continue` never merges";
        let mut asked = delivery.clone();
        asked.merge_retry = Some((self.clock)());
        let kept = TicketState::try_from(&stored.record.state)
            .map_err(|e| format!("{e:?}"))
            .and_then(|state| {
                self.store_delivery(p, &state, stored.record.questions.clone(), Some(asked))
            });
        if let Err(e) = kept {
            return Some(format!(
                "{NEVER}, and asking `owlshift watch` to try a refused merge again could not be \
                 kept in the ticket's ref: {e}."
            ));
        }
        let green = seen.decision
            == (FollowDecision::Follow {
                adopt: false,
                action: FollowAction::Green,
            });
        if !green {
            return Some(format!(
                "{NEVER}: `owlshift watch` merges it once it reads it green twice a minute apart, \
                 or reads no check on it for 10 minutes, and nothing is left for a person (merge \
                 on green)."
            ));
        }
        let would = self.would_merge(p, seen, &delivery, settings);
        Some(match would {
            Ok(MergeDue::Merge(_)) => format!(
                "{NEVER}: the next pass of `owlshift watch` would merge it, once its read is \
                 green again (merge on green)."
            ),
            Ok(MergeDue::Wait(blocker)) => format!(
                "{NEVER}, and the next pass of `owlshift watch` would not merge it: {}.",
                crate::merge::blocker_words(&blocker)
            ),
            Err(e) => format!(
                "{NEVER}, and whether the next pass of `owlshift watch` would merge it could not \
                 be told: {e}."
            ),
        })
    }

    /// `merge_due` on the facts this command reads, as watch's next pass
    /// would read them, its first green read a minute old. Advisory: the
    /// base may move before that pass, and a head GitHub refused to merge on
    /// a moved base is in watch's memory alone (OWL-520).
    fn would_merge(
        &self,
        p: &Prepared,
        seen: &Seen,
        delivery: &TicketDelivery,
        settings: project::MergeSettings,
    ) -> Result<MergeDue, String> {
        let pushed = delivery
            .pushed
            .as_deref()
            .ok_or("its delivery keeps no pushed commit")?;
        let pr = delivery
            .pull_request
            .as_ref()
            .ok_or("its delivery keeps no pull request")?;
        if p.base.branch != delivery.base_branch {
            return Err(format!(
                "its pull request's base `{}` is not the branch this command fetched, `{}`",
                delivery.base_branch, p.base.branch
            ));
        }
        let stage = self
            .tracker
            .stage(&p.ticket)
            .map_err(|e| format!("reading the ticket's stage: {e}"))?;
        let draft = self
            .forge
            .merge_read(pr.number)
            .map_err(|e| format!("reading the pull request: {e}"))?
            .draft;
        let tracker = &self.config.tracker;
        let labels = &p.found.labels;
        let questions = p.questions();
        let asked = crate::merge::questions(&questions);
        let gate = self.config.gate_policy();
        // A moved base merges when its move leaves the delivery's paths
        // alone (OWL-520), read in the checkout this command fetched; watch's
        // memory of a head GitHub refused on a moved base is not this
        // command's, so the answer is advisory there.
        let disjoint = delivery
            .base_at_push
            .as_deref()
            .filter(|at_push| *at_push != p.base.commit)
            .is_some_and(|at_push| {
                crate::merge::MovedBase::read(
                    &self.executor.git,
                    &p.checkout,
                    pushed,
                    at_push,
                    (&p.base.branch, &p.base.commit),
                )
                .disjoint()
            });
        let overlap = self.overlap_base(p, delivery);
        // The base head's own checks decide last on a base that moved apart
        // (OWL-521), read as watch reads them.
        let moved_apart =
            disjoint && delivery.base_at_push.as_deref() != Some(p.base.commit.as_str());
        let base_checks = if moved_apart {
            let at_push = delivery
                .base_at_push
                .as_deref()
                .and_then(|c| CommitId::new(c).ok());
            let read = Branch::new(&delivery.base_branch)
                .and_then(|branch| self.forge.base_checks(&branch, at_push.as_ref()))
                .map_err(|e| format!("reading the base's checks: {e}"))?;
            Some(crate::follow::base_read_of(&read))
        } else {
            None
        };
        let facts = MergeFacts {
            decision: &seen.decision,
            pushed,
            first_green: Some(FirstGreen {
                head: pushed,
                ago: GREEN_TWICE_AFTER,
            }),
            base_head: &p.base.commit,
            base_at_push: delivery.base_at_push.as_deref(),
            disjoint,
            base_checks: base_checks.as_ref(),
            // Green: the commits are read for a head no check ran on alone.
            ci_skipped: None,
            labeled: labels.iter().any(|label| label == core::MERGE_LABEL),
            excluded: tracker
                .exclude
                .as_ref()
                .is_some_and(|exclude| labels.contains(exclude)),
            questions: &asked,
            person_steps: crate::merge::person_steps(p.plan.as_ref()),
            at_review: stage == tracker.states.review,
            draft,
            something_due: crate::merge::owes_first(delivery),
            // An owed overlap refresh, as this command's fetch reads it
            // (OWL-654): `continue` names it, and watch's next pass runs it.
            overlap: overlap.as_deref(),
        };
        // Green, so open: the read watch's merge pass takes too.
        let read = seen.merge_read();
        // Who lifts a `security` hold, the ticket's variant as this command
        // read it (OWL-664).
        let security = crate::merge::security_rule(settings.security, || {
            crate::merge::merge_variant(labels, p.intake.as_ref(), self.config.pipeline.default)
        });
        let policy = MergePolicy {
            switch: settings.switch,
            method: settings.method,
            gate: &gate,
            security,
        };
        Ok(core::merge_due(&policy, &facts, &read))
    }
}
