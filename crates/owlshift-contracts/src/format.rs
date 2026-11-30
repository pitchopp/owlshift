//! Format versions and the parsing entry point shared by the JSON contracts.
//!
//! Every JSON contract carries a `format` number. A reader peeks at it before
//! anything else, so a document written by a newer Owlshift fails with an
//! "upgrade" error instead of an unknown-field error about a shape this binary
//! has never seen.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::Role;

/// The format version of the brief. Format 4 added the resolver's `resolve`
/// field and the thread's `decision` entries (OWL-138); format 5 leaves the
/// raising run's category out of `resolve` (OWL-144); format 6 adds the
/// project's `always_human` categories (OWL-151); format 7 Build's
/// `result_refusal` (OWL-180); format 8 gives it to the answer check too
/// (OWL-184); format 9 adds Build's `decisions_refused` (OWL-186); format 10
/// gives `result_refusal` to the resolver too (OWL-191); format 11 adds
/// Build's `refused_choices` (OWL-198); format 12 adds Build's `check_failure`
/// (OWL-112); format 13 the rebase role's `rebase` (OWL-210); format 14
/// Build's `correction` and a thread decision's `reversed` (OWL-146); format
/// 15 the quality pipeline's `plan`, `approval`, `findings`, `review` and
/// `pull_request_reviews`, and a question's `replan` (OWL-300); format 16 a
/// question's lettered options and structured recommendation (OWL-324);
/// format 17 the resolver's `delegation` (OWL-337); format 18 the
/// resolver's `asked_by` and a question's `finding` in `resolve` (OWL-343),
/// the latter removed in format 23 without a bump, as no runner wrote it
/// since OWL-377 (OWL-379);
/// format 19 the thread's `answered` entries and a decision's short
/// question (OWL-359); format 20 leaves the plan's `forks` and
/// `alternatives` out of Build's brief (OWL-365); format 21 adds a review
/// run's `since` and `earlier` and Build's findings to `note` (OWL-356);
/// format 22 the author's `disagreed` and `deferred` answers, beside a
/// confirmed ruling, in `earlier`, and answers to findings to `fix`
/// (OWL-377); format 23 Build's `setup_failure`, beside its `gate_failure`
/// (OWL-389); format 24 intake's `named_resources` and `result_refusal`, and
/// `zones` and `resources` as what the ticket holds once intake ran
/// (OWL-402); format 25 `pull_request_reviews` in a review loop's verify and
/// arbiter briefs too (OWL-396); format 26 intake's `relations` (OWL-416);
/// format 27 a rebase's optional `pull_request` and `url` and its `broken`,
/// for a held Build's rebase off a broken base (OWL-427); format 28 gives
/// `result_refusal` to the design role and the review stages' roles too,
/// design review, verify and the arbiter (OWL-430); format 29 the build
/// role's `overlaps` (OWL-449); format 30 `check_failure.rerun`, the
/// runner's re-run that failed again before the fix run (OWL-513); format 31
/// a plan step's `by` and `when`, a person's step (OWL-619); format 32
/// Build's `person_steps`, a person's results its run at Watch follows
/// (OWL-619); format 33 the resolver's `unblock`, a run that stopped
/// `blocked` (OWL-620); format 34 gives `result_refusal` to the rebase role
/// too, its retry starting from the refused run's rebased commit (OWL-669);
/// format 35 a plan fork's `stakes` (OWL-689).
pub const BRIEF_FORMAT: u32 = 35;
/// The format version of `result.json`. Format 4 added the resolver's
/// `resolutions` (OWL-138); format 5 the resolver's own `category` on each
/// decision (OWL-144); format 6 refuses `decisions` from the build role
/// (OWL-176); format 7 adds Build's `refused_choices_asked` (OWL-193);
/// format 8 the intake role's `intake` (OWL-245); format 9 the quality
/// pipeline's `plan`, `approval`, `findings`, `rulings` and
/// `finding_responses`, a question's `replan`, and `premise_false` from the
/// intake, design and build roles only (OWL-300); format 10 a question's
/// options as `{label, detail}` and its required `recommendation` as
/// `{option, why}` (OWL-324); format 11 the resolver's `basis_kind` on each
/// decision, and its `quote` on a `ticket` one (OWL-337); format 12 the
/// `judgment` basis kind and a decision's `option` (OWL-343); format 13
/// `finding_responses` to findings to `fix` too, and their `disagreed` and
/// `deferred` outcomes (OWL-377); format 14 intake's `zones` and
/// `resources` (OWL-402); format 15 the answer check's chosen `option` on a
/// verdict (OWL-585); format 16 a plan step's `by` and `when`, and the build
/// role's `owed` (OWL-619); format 17 intake's `person_only`, the ticket's
/// words that say a person does all of it (OWL-619); format 18 the
/// resolver's `unblock` verdict on a run that stopped `blocked` (OWL-620),
/// and a plan fork's required `stakes` without a bump, as a design run
/// writes against the prompt built into the same binary and no older reader
/// meets it (OWL-689).
pub const RESULT_FORMAT: u32 = 18;
/// The format version of an event. Format 2 added the `warning` kind (OWL-134);
/// the log is append-only, so [`Event::parse`](crate::event::Event::parse)
/// still reads the format-1 lines already written.
pub const EVENT_FORMAT: u32 = 2;
/// The format version of a claim (`claim.json` on a claim ref). Format 2
/// (OWL-586) names the runner by its identifier, keeps when it was claimed
/// and what the ticket holds; format 1, P0's, was never written and is not
/// read.
pub const CLAIM_FORMAT: u32 = 2;
/// The format version of the record of a ticket's claim this runner last
/// pushed (`claimed.json` in a ticket's folder, OWL-586).
pub const CLAIMED_FORMAT: u32 = 1;
/// The format version of the record of a ticket whose claim this runner
/// lost (`claim_lost.json` in a ticket's folder, OWL-586).
pub const CLAIM_LOST_FORMAT: u32 = 1;
/// The format version of a break's repair claim (`repair.json` on a repair
/// claim ref, OWL-642).
pub const REPAIR_CLAIM_FORMAT: u32 = 1;
/// The format version of a ticket's state (`state.json` on a ticket ref).
/// Format 3 adds the fix passes and repairs at Watch (OWL-55); format 4 the
/// review passes of the current stage (OWL-300); formats 2 and 3 are still
/// read, with what they lack at 0.
pub const TICKET_STATE_FORMAT: u32 = 4;
/// The format version of a ticket's asks (`questions.json` on a ticket ref).
/// Format 4 added the resolver's kept `decisions` (OWL-138); format 5 an
/// ask's `result_refusal` (OWL-184); format 6 Build's kept `build_refusal`
/// (OWL-192); format 7 the resolver's kept `resolver_refusal` (OWL-191);
/// format 8 every refused list of choices in `build_refusal` (OWL-195);
/// format 9 the refused choices typed in it (OWL-198); format 10 a
/// decision's `reversed` (OWL-146); format 11 a question's `replan`
/// (OWL-300); format 12 a question's options as `{label, detail}` and its
/// recommendation as `{option, why}` (OWL-324); format 13 a decision's
/// `basis_kind` (OWL-343); format 14 a decision's `asked_by` (OWL-345);
/// format 15 a decision's `number` in its DECISION comment and the
/// `decisions_document` (OWL-351); format 16 a decision's `recommendation`
/// basis kind (OWL-375); format 17 drops a decision's `asked_by`
/// (OWL-379); format 18 an ask's resolver `labels` (OWL-482); format 19 a
/// verdict's chosen `option` (OWL-585); format 20 a decision's `unblock`,
/// the verdict on a run that stopped `blocked` (OWL-620); formats 2 to 19
/// are still read, formats 14 to 16 without a decision's `asked_by`.
pub const QUESTIONS_FORMAT: u32 = 20;
/// The format version of a ticket's delivery (`delivery.json` on a ticket
/// ref, OWL-209). Format 2 adds the `owed` report and the push's kept
/// `report` (OWL-218); format 3 a correction run's push (OWL-146); format 4
/// the first delivery's owed report, with its kept `notes`, and a
/// correction's owed report that pushed nothing (OWL-236); format 5 a review
/// loop's push and its report's answered `reviews` (OWL-300); format 6 merge
/// on green's `merging` and `merge_retry` (OWL-445); format 7 the automatic
/// re-run's `rerun` (OWL-513); format 8 the rebase run's commit,
/// `pushing.rebased` (OWL-514); format 9 a correction's report naming the
/// person's `steps` its run followed (OWL-619); format 10 a rebase's report
/// saying it is a clean refresh the runner merged itself, `refreshed`
/// (OWL-655); format 11 a report's `gate_elapsed_s`, what the gate's status
/// says (OWL-665); formats 1 to 10 are still read.
pub const DELIVERY_FORMAT: u32 = 11;
/// The format version of a ticket's intake record (`intake.json` on a ticket
/// ref, OWL-245). Format 2 adds the `zones` and `resources` intake declared
/// (OWL-402); format 3 intake's `person_only` (OWL-619); format 1 is still
/// read, as holding the whole repository, and format 2 as a ticket intake
/// did not read as a person's.
pub const INTAKE_FORMAT: u32 = 3;
/// The format version of a ticket's handback (`handback.json` on a ticket
/// ref, OWL-619): the ticket was handed back to a person, and no gesture
/// made at or before its time admits it again.
pub const HANDBACK_FORMAT: u32 = 1;
/// The format version of a ticket's proposed follow-ups (`proposals.json` on
/// a ticket ref, OWL-245). Format 2 lets a review loop's run propose
/// (OWL-300); format 1 is still read.
pub const PROPOSALS_FORMAT: u32 = 2;
/// The format version of a ticket's plan (`plan.json` on a ticket ref,
/// OWL-300). Format 2 adds a step's `by` and `when` and the Build's `owed`
/// (OWL-619); format 3 the `checks` of a person's steps asked at Watch
/// (OWL-619); format 4 the steps the resolver `handed` to a person
/// (OWL-620); format 5 a fork's `stakes` (OWL-689); format 1 is still read,
/// every step the agent's, format 2 with no check, format 3 with no step
/// handed, and formats 1 to 4 with no fork's stake.
pub const PLAN_FORMAT: u32 = 5;
/// The format version of a ticket's review record (`review.json` on a ticket
/// ref, OWL-300). Format 2 adds the colleagues' reviews `relayed` to the
/// decider (OWL-585); format 3 the kept Build's `gate_elapsed_s`, what the
/// gate's status says (OWL-665); formats 1 and 2 are still read.
pub const REVIEW_FORMAT: u32 = 3;
/// The format version of what a ticket's runs cost (`cost.json` on a ticket
/// ref, OWL-378).
pub const COST_FORMAT: u32 = 1;
/// The format version of the session of a ticket's latest asking run
/// (`session.json` on a ticket ref, OWL-394).
pub const SESSION_FORMAT: u32 = 1;
/// The format version of what a ticket holds against the project's other
/// tickets (`held.json` on a ticket ref, OWL-403). Format 2 adds the
/// admission's time and plan (OWL-448): a dispatch admits nothing, the
/// Build's admission does; format 1 is still read, as admitted at its
/// dispatch. Format 3 adds the overlaps the ticket tolerates under
/// `policy.overlap = "rebase"` (OWL-449); format 2 is still read, with none.
/// Format 4 adds the yield's time, the rebase a re-admission leaves due and
/// an overlap's named resources (OWL-621); format 3 is still read, not
/// yielded.
pub const HELD_FORMAT: u32 = 4;
/// The format version of a step's envelope, the hidden argument of the
/// child `owlshift continue` (OWL-399).
pub const STEP_ENVELOPE_FORMAT: u32 = 1;
/// The format version of a step's outcome record (`outcome-<attempt>.json`
/// in a ticket's folder, OWL-399). Format 2 adds the `no_slot` end
/// (OWL-409); format 3 drops the `paused` hold, a usage limit holding its
/// harness machine-wide instead (OWL-404); format 4 adds the `base_held` end
/// (OWL-418); format 5 adds the `stopped` end (OWL-161); format 6 adds the
/// `not_mine` end (OWL-583). Formats 1 to 5 are still read, a `paused` hold
/// read as none.
pub const STEP_OUTCOME_FORMAT: u32 = 6;
/// The format version of what a step carries to the next (`carry.json` in a
/// ticket's folder, OWL-399).
pub const CARRY_FORMAT: u32 = 1;
/// The format version of the last `continue` comment the runner settled
/// (`restart.json` in a ticket's folder, OWL-488).
pub const TICKET_RESTART_FORMAT: u32 = 1;
/// The format version of a ticket found not the operator's (`not_mine.json`
/// in a ticket's folder, OWL-583).
pub const NOT_MINE_FORMAT: u32 = 1;
/// The format version of what the runner knows of a ticket's branch and ref
/// between its runs (`run.json` in a ticket's folder, OWL-400).
pub const RUN_FORMAT: u32 = 1;
/// The format version of a run's obligation (`unverified/<ticket>-<run>` in
/// a project's folder, OWL-400).
pub const OBLIGATION_FORMAT: u32 = 1;
/// The format version of what the runner knows of a base check's branch and
/// worktree entry (`base/run.json` in a project's folder, OWL-660).
pub const BASE_RUN_FORMAT: u32 = 1;
/// The format version of the work outside Owlshift a pass read, handed to a
/// dispatch's step (`outside-<attempt>.json` in a ticket's folder, OWL-401).
pub const OUTSIDE_FORMAT: u32 = 1;
/// The format version of a harness's usage state on one machine
/// (`<data>/usage/<harness>.json`, OWL-404).
pub const USAGE_FORMAT: u32 = 1;
/// The format version of a project's checks of its bases (`base.json` in a
/// project's folder, OWL-418). Format 2 adds a hold's repair ticket
/// (OWL-622), format 3 the breaks standing (OWL-639); formats 1 and 2 are
/// still read, with none.
pub const BASE_FORMAT: u32 = 3;
/// The format version of a ticket's failure waiting for its base
/// (`base_wait.json` in a ticket's folder, OWL-418).
pub const BASE_WAIT_FORMAT: u32 = 1;
/// The format version of a marked comment's footer.
pub const FOOTER_FORMAT: u32 = 1;
/// The format version of the machine's served projects
/// (`<data>/service/projects.json`, OWL-434).
pub const SERVED_PROJECTS_FORMAT: u32 = 1;
/// The format version of the project file a served project runs on
/// (`served.json` in a project's folder, OWL-434).
pub const SERVED_CONFIG_FORMAT: u32 = 1;
/// The format version of the running daemon's record
/// (`<data>/service/daemon.json`, OWL-435). Format 2 adds the build of its
/// binary (OWL-462); format 3 the path of the binary it watches (OWL-616).
/// Formats 1 and 2 are still read, as an unknown build and as a daemon that
/// watches nothing.
pub const DAEMON_FORMAT: u32 = 3;
/// The format version of a running watch's record (`watches/<pid>.json` in
/// a project's folder, OWL-462). Format 2 adds its operator (OWL-584);
/// format 1 is still read, as an operator unknown.
pub const WATCH_FORMAT: u32 = 2;
/// The format version of the install manifest
/// (`<data>/service/manifest.json`, OWL-437).
pub const MANIFEST_FORMAT: u32 = 1;
/// The format version of the daily digest's record
/// (`<data>/service/digest.json`, OWL-440).
pub const DIGEST_FORMAT: u32 = 1;
/// The format version of what each ticket in flight waits on, as `owlshift
/// status --waits --json` prints it (OWL-459).
pub const WAITS_FORMAT: u32 = 1;
/// The format version of the drain's ready snapshot
/// (`<project data>/ready.json`, OWL-468).
pub const READY_FORMAT: u32 = 1;
/// The format version of the web UI's record (`<data>/service/ui.json`,
/// OWL-467).
pub const UI_FORMAT: u32 = 1;

/// Why a contract document was refused.
#[derive(Debug)]
pub enum ContractError {
    /// The document declares a format newer than this binary understands.
    NewerFormat {
        contract: &'static str,
        found: u64,
        supported: u32,
    },
    /// The document is not valid JSON for the contract, or breaks its shape.
    Json {
        contract: &'static str,
        source: serde_json::Error,
    },
    /// The document is not valid TOML for the contract, or breaks its shape.
    /// Boxed: the TOML error is large, and every contract's result carries
    /// this type.
    Toml {
        contract: &'static str,
        source: Box<toml::de::Error>,
    },
    /// The document parses but breaks a rule of the contract.
    Invalid {
        contract: &'static str,
        reason: String,
    },
}

impl ContractError {
    pub(crate) fn invalid(contract: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid {
            contract,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NewerFormat {
                contract,
                found,
                supported,
            } => write!(
                f,
                "{contract} has format {found}, written by a newer Owlshift; this binary reads \
                 format {supported}: upgrade Owlshift"
            ),
            Self::Json { contract, source } => write!(f, "invalid {contract}: {source}"),
            Self::Toml { contract, source } => write!(f, "invalid {contract}: {source}"),
            Self::Invalid { contract, reason } => write!(f, "invalid {contract}: {reason}"),
        }
    }
}

impl std::error::Error for ContractError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json { source, .. } => Some(source),
            Self::Toml { source, .. } => Some(source.as_ref()),
            Self::NewerFormat { .. } | Self::Invalid { .. } => None,
        }
    }
}

/// The `format` field of a contract at version `N`: it serializes as `N` and
/// deserializes only from `N`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Format<const N: u32>;

impl<const N: u32> Format<N> {
    /// The version number this field carries.
    pub const VERSION: u32 = N;
}

impl<const N: u32> Serialize for Format<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(N)
    }
}

impl<'de, const N: u32> Deserialize<'de> for Format<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let found = u64::deserialize(deserializer)?;
        if found == u64::from(N) {
            Ok(Format)
        } else if found > u64::from(N) {
            Err(de::Error::custom(format_args!(
                "format {found} was written by a newer Owlshift; this binary reads format {N}: \
                 upgrade Owlshift"
            )))
        } else {
            Err(de::Error::custom(format_args!(
                "unsupported format {found}; this binary reads format {N}"
            )))
        }
    }
}

impl<const N: u32> JsonSchema for Format<N> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        format!("Format{N}").into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "The format version of this document.",
            "type": "integer",
            "const": N,
        })
    }
}

/// Only the `format` field, read leniently: other fields are ignored.
#[derive(Deserialize)]
struct FormatPeek {
    format: Option<serde_json::Value>,
}

/// Parses a JSON contract document: format check first, then the strict parse.
///
/// A `format` above `supported` gives [`ContractError::NewerFormat`]; any other
/// value than `supported` is refused as invalid. A document that is not JSON,
/// or whose `format` is missing or not a number, falls through to the strict
/// parse, whose error names the problem.
pub(crate) fn parse_json<T: DeserializeOwned>(
    contract: &'static str,
    supported: u32,
    input: &str,
) -> Result<T, ContractError> {
    if let Ok(FormatPeek {
        format: Some(format),
    }) = serde_json::from_str::<FormatPeek>(input)
        && let Some(found) = format.as_u64()
    {
        if found > u64::from(supported) {
            return Err(ContractError::NewerFormat {
                contract,
                found,
                supported,
            });
        }
        if found != u64::from(supported) {
            return Err(ContractError::invalid(
                contract,
                format!("unknown format {found}; this binary reads format {supported}"),
            ));
        }
    }
    serde_json::from_str(input).map_err(|source| ContractError::Json { contract, source })
}

/// A JSON document of format `older` read as format `current`, which only
/// adds the optional field `added`: `None` when `input` is not of format
/// `older`, and an invalid document when it holds `added`, which `older`
/// never wrote.
pub(crate) fn parse_json_older<T: DeserializeOwned>(
    contract: &'static str,
    older: u32,
    current: u32,
    added: &str,
    input: &str,
) -> Option<Result<T, ContractError>> {
    let mut document: serde_json::Value = serde_json::from_str(input).ok()?;
    if document.get("format").and_then(serde_json::Value::as_u64) != Some(u64::from(older)) {
        return None;
    }
    if document.get(added).is_some() {
        return Some(Err(ContractError::invalid(
            contract,
            format!("format {older} records no {added}"),
        )));
    }
    document["format"] = current.into();
    Some(
        serde_json::from_value(document).map_err(|source| ContractError::Json { contract, source }),
    )
}

/// Renders a contract document as pretty JSON with a final newline.
pub(crate) fn render_json<T: serde::Serialize>(value: &T) -> String {
    let mut out =
        serde_json::to_string_pretty(value).expect("contract types always serialize to JSON");
    out.push('\n');
    out
}

/// The `+++`-delimited TOML front matter atop a role prompt file: the role it
/// was written for, and the brief/result format versions it names.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleFrontMatter {
    role: Role,
    brief_format: u32,
    result_format: u32,
}

/// Splits a role prompt's `+++` TOML front matter from the body handed to the
/// model, without its leading blank line — the same `+++` convention as
/// `owlshift_adapters::tracker::markdown`'s ticket front matter. TOML allows
/// either LF or CRLF line endings, so a checkout that turns line endings into
/// CRLF needs no separate handling here.
fn split_front_matter(input: &str) -> Result<(&str, &str), ContractError> {
    const CONTRACT: &str = "role prompt";
    let mut lines = input.split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    if first.trim_end() != "+++" {
        return Err(ContractError::invalid(
            CONTRACT,
            "the prompt does not open with a `+++` line",
        ));
    }
    let mut offset = first.len();
    for line in lines {
        if line.trim_end() == "+++" {
            let front = &input[first.len()..offset];
            let body = &input[offset + line.len()..];
            return Ok((front, body.trim_start_matches(['\r', '\n'])));
        }
        offset += line.len();
    }
    Err(ContractError::invalid(
        CONTRACT,
        "the prompt's front matter is not closed by a `+++` line",
    ))
}

/// Strips a role prompt file's `+++` front matter and returns the prompt text
/// handed to the model.
///
/// The front matter names the role and the brief/result format versions the
/// prompt was written for. A value that does not match `expected_role` or
/// this binary's [`BRIEF_FORMAT`]/[`RESULT_FORMAT`] is refused, so a role
/// file written for a stale contract fails loudly instead of silently
/// confusing the agent.
pub fn strip_role_front_matter(expected_role: Role, input: &str) -> Result<String, ContractError> {
    const CONTRACT: &str = "role prompt";
    let (front, body) = split_front_matter(input)?;
    let front_matter: RoleFrontMatter =
        toml::from_str(front).map_err(|source| ContractError::Toml {
            contract: CONTRACT,
            source: Box::new(source),
        })?;
    if front_matter.role != expected_role {
        return Err(ContractError::invalid(
            CONTRACT,
            format!(
                "the front matter names role {:?}, expected {:?}",
                front_matter.role, expected_role
            ),
        ));
    }
    if front_matter.brief_format != BRIEF_FORMAT {
        return Err(ContractError::invalid(
            CONTRACT,
            format!(
                "the front matter names brief_format {}, this binary writes {BRIEF_FORMAT}",
                front_matter.brief_format
            ),
        ));
    }
    if front_matter.result_format != RESULT_FORMAT {
        return Err(ContractError::invalid(
            CONTRACT,
            format!(
                "the front matter names result_format {}, this binary writes {RESULT_FORMAT}",
                front_matter.result_format
            ),
        ));
    }
    Ok(body.to_owned())
}

#[cfg(test)]
mod role_prompt_tests {
    use super::*;

    /// A well-formed role prompt file, built from this binary's own format
    /// constants so it never drifts from them.
    fn valid() -> String {
        format!(
            "+++\nrole = \"build\"\nbrief_format = {BRIEF_FORMAT}\nresult_format = {RESULT_FORMAT}\n+++\n\n# Build\n\nDo it.\n"
        )
    }

    #[test]
    fn strip_role_front_matter_returns_the_body() {
        let body = strip_role_front_matter(Role::Build, &valid()).expect("valid front matter");
        assert_eq!(body, "# Build\n\nDo it.\n");
    }

    #[test]
    fn strip_role_front_matter_refuses_a_mismatched_brief_format() {
        let input = valid().replace(
            &format!("brief_format = {BRIEF_FORMAT}"),
            &format!("brief_format = {}", BRIEF_FORMAT + 1),
        );
        let err = strip_role_front_matter(Role::Build, &input).unwrap_err();
        assert!(err.to_string().contains("brief_format"), "{err}");
    }

    #[test]
    fn strip_role_front_matter_refuses_a_mismatched_result_format() {
        let input = valid().replace(
            &format!("result_format = {RESULT_FORMAT}"),
            &format!("result_format = {}", RESULT_FORMAT + 1),
        );
        let err = strip_role_front_matter(Role::Build, &input).unwrap_err();
        assert!(err.to_string().contains("result_format"), "{err}");
    }

    #[test]
    fn strip_role_front_matter_refuses_a_mismatched_role() {
        let err = strip_role_front_matter(Role::Design, &valid()).unwrap_err();
        assert!(err.to_string().contains("Design"), "{err}");
    }

    #[test]
    fn strip_role_front_matter_refuses_a_missing_opening_delimiter() {
        let err = strip_role_front_matter(Role::Build, "# Build\n").unwrap_err();
        assert!(err.to_string().contains("open"), "{err}");
    }

    #[test]
    fn strip_role_front_matter_refuses_an_unclosed_front_matter() {
        let err = strip_role_front_matter(Role::Build, "+++\nrole = \"build\"\n").unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }

    #[test]
    fn strip_role_front_matter_refuses_an_unknown_key() {
        let input = valid().replace(
            &format!("result_format = {RESULT_FORMAT}"),
            &format!("result_format = {RESULT_FORMAT}\nextra = true"),
        );
        let err = strip_role_front_matter(Role::Build, &input).unwrap_err();
        assert!(matches!(err, ContractError::Toml { .. }), "{err}");
    }
}
