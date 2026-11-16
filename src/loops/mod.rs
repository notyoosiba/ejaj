//! The agents and the shared tool loop behind them.
//!
//! `plan` owns the plan agent (the design interview), `spec` owns the spec
//! agent (one fresh specification pass per handoff), `tickets` owns the tickets
//! agent (one fresh ticket set per specification), `triage` owns the triage
//! agent (one fresh read-only audit of the draft ticket set, after the ticket
//! writes and before the queue), `code` owns the code agent (one fresh
//! transcript per ticket), `review` owns the review pass (one fresh audit per
//! resolved queue round), `summary` owns the change-summary pass (one fresh
//! read-only transcript per queue run), `diagnose` owns the read-only
//! diagnostic session opened over the run corpus or one session's artifacts,
//! and `agent` holds the one tool loop every one of them runs on. `agent` is
//! never an agent name.

mod agent;
pub mod code;
pub mod diagnose;
pub mod plan;
pub mod review;
pub mod spec;
pub mod summary;
pub mod tickets;
pub mod triage;

pub use agent::FailureKind;
pub(crate) use agent::InvocationContext;
pub use agent::LoopTelemetry;

/// Test-only fixtures shared by the loop startup tests.
#[cfg(test)]
pub(crate) mod test_support {
    /// The exact decision guidance every Jeff-enabled phase carries. It is
    /// copied here as a known literal so a startup test asserts the contract
    /// instead of recomputing the value it is checking.
    pub(crate) const JEFF_GUIDANCE: &str = "When Jeff is enabled, `tools.decide(states, questions)` is available inside `execute_script`. Use it when an exploratory search or a run-artifact scan yields 8 to 64 candidates that benefit from semantic filtering or ranking in JavaScript before returning a compact result: give each candidate its own state and ask a focused question. Never use `tools.decide` for exact symbol or text searches, which belong to the repository search tools (`tools.grep` and `tools.list`), and never for candidate sets of fewer than 8 items, which are inspected directly.";
}
