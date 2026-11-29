//! The Owlshift runner: the daemon loop, the executor (worktrees, spawning,
//! isolation check), the writer and the local store; and, until the daemon
//! exists, `owlshift do`'s run of one ticket ([`on_demand`]) and `owlshift
//! watch`'s loop over the tickets whose questions wait ([`watch`]).

pub mod agent_env;
#[cfg(test)]
mod alone;
pub mod answer_check;
pub mod artifact;
pub mod base;
pub mod cache_offer;
pub mod cancel;
pub mod claims;
pub mod codex_machine;
pub mod config;
pub mod controls;
pub mod daemon;
pub mod doctor;
pub mod events;
pub mod executor;
pub mod fix;
pub mod follow;
pub mod forge;
pub mod forget;
pub mod gate_once;
pub mod github_sign_in;
pub mod github_token;
pub mod handed_back;
pub mod held;
pub mod in_flight;
pub mod init;
pub mod install;
mod merge;
pub mod neutral_commits;
pub mod notify;
pub mod on_demand;
pub mod operator;
pub mod personal_edit;
pub mod pr_reviews;
pub mod project;
pub mod proposals;
pub mod quarantine;
pub mod ready;
pub mod rebase;
pub mod refusal;
pub mod release;
pub mod resolver;
pub mod resume;
pub mod reversal;
pub mod roles;
pub mod routing;
pub mod rules;
pub mod run_caches;
pub mod secrets;
pub mod served;
pub mod slots;
/// The testkit's, which this crate cannot depend on (the testkit depends on
/// it): the executables the unit tests write (OWL-646).
#[cfg(all(test, unix))]
#[allow(dead_code, reason = "the unit tests use part of it")]
#[path = "../../owlshift-testkit/src/stand_in.rs"]
mod stand_in;
pub mod status;
pub mod step;
pub mod system;
pub mod ticket_ref;
pub mod ticket_run;
pub mod tracker;
pub mod ui;
pub mod usage;
pub mod voice;
pub mod warm;
pub mod watch;
pub mod why;
pub mod writer;
