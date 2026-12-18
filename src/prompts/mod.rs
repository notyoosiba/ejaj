//! Hardcoded model-facing prompt texts: one prompt file per agent.
//!
//! Declared here so `main.rs` only needs `mod prompts;`. This module owns the
//! five prompt files sitting alongside it in this directory: `plan` for the
//! plan agent, `spec` for the spec agent, `tickets` for the tickets agent,
//! `code` for the code agent, `summary` for the change-summary pass, and
//! `diagnose` for the read-only forensic diagnostic pass.

mod code;
mod diagnose;
mod plan;
mod review;
mod spec;
mod summary;
mod tickets;
mod triage;

pub use code::{
    CODE_SYSTEM_PROMPT, CODE_TDD_DISCIPLINE, CODE_TICKET_KICKOFF_PROMPT, ticket_kickoff,
};
pub use diagnose::{DIAGNOSE_SYSTEM_PROMPT, diagnostic_kickoff};
pub use plan::{CLARIFICATION_KICKOFF_MARKER, PLAN_SYSTEM_PROMPT, clarification_kickoff};
pub use review::{REVIEW_KICKOFF_PROMPT, REVIEW_SYSTEM_PROMPT};
pub use spec::{SPEC_KICKOFF_PROMPT, SPEC_SYSTEM_PROMPT};
pub use summary::{
    SUMMARY_KICKOFF_PROMPT, SUMMARY_SYSTEM_PROMPT, preexisting_changes_section, summary_correction,
};
pub use tickets::{TICKETS_KICKOFF_PROMPT, TICKETS_REPAIR_KICKOFF_PROMPT, TICKETS_SYSTEM_PROMPT};
pub use triage::{TRIAGE_KICKOFF_PROMPT, TRIAGE_SYSTEM_PROMPT};

/// Concise dynamic guidance for the optional `tools.decide` helper.
///
/// Returns an empty string unless Jeff is enabled and `phase` is one of the
/// phases whose script bindings include `tools.decide(states, questions)`.
/// Keeping this separate from the static system prompts leaves their bytes
/// unchanged when Jeff is disabled.
pub fn decision_guidance(phase: crate::tools::Phase, jeff_enabled: bool) -> &'static str {
    use crate::tools::Phase;

    if !jeff_enabled || matches!(phase, Phase::Tickets | Phase::Summary) {
        return "";
    }

    "When Jeff is enabled, `tools.decide(states, questions)` is available inside `execute_script`. Use it when an exploratory search or a run-artifact scan yields 8 to 64 candidates that benefit from semantic filtering or ranking in JavaScript before returning a compact result: give each candidate its own state and ask a focused question. Never use `tools.decide` for exact symbol or text searches, which belong to the repository search tools (`tools.grep` and `tools.list`), and never for candidate sets of fewer than 8 items, which are inspected directly."
}

#[cfg(test)]
mod tests {
    use super::decision_guidance;
    use crate::tools::Phase;

    const ALL_PHASES: [Phase; 8] = [
        Phase::Plan,
        Phase::Spec,
        Phase::Tickets,
        Phase::Triage,
        Phase::Code,
        Phase::Review,
        Phase::Summary,
        Phase::Diagnose,
    ];

    const ELIGIBLE_PHASES: [Phase; 6] = [
        Phase::Plan,
        Phase::Spec,
        Phase::Triage,
        Phase::Code,
        Phase::Review,
        Phase::Diagnose,
    ];

    const EXCLUDED_PHASES: [Phase; 2] = [Phase::Tickets, Phase::Summary];

    const FORBIDDEN_PHRASES: [&str; 8] = [
        "authorization header",
        "access control",
        "permission check",
        "authenticate",
        "at most ",
        "no more than ",
        "maximum of ",
        "upper limit",
    ];

    #[test]
    fn when_guidance_requested_given_each_phase_and_enabled_state_then_empty_only_for_disabled_tickets_and_summary()
     {
        for phase in ALL_PHASES {
            for enabled in [false, true] {
                let guidance = decision_guidance(phase, enabled);
                let expected_non_empty = enabled && ELIGIBLE_PHASES.contains(&phase);
                if expected_non_empty {
                    assert!(
                        !guidance.is_empty(),
                        "phase {:?} with jeff enabled must receive guidance",
                        phase
                    );
                } else {
                    assert_eq!(
                        guidance, "",
                        "phase {:?} with jeff enabled={enabled} must receive no guidance",
                        phase
                    );
                }
            }
        }

        assert!(
            !decision_guidance(Phase::Plan, true).is_empty(),
            "Plan is the minimum eligible phase"
        );
        for phase in EXCLUDED_PHASES {
            assert_eq!(
                decision_guidance(phase, true),
                "",
                "phase {:?} must stay excluded even when jeff is enabled",
                phase
            );
        }
    }

    #[test]
    fn when_enabled_guidance_read_given_eligible_phase_then_it_names_the_call_bounds_and_exclusions()
     {
        let needles = [
            "tools.decide(states, questions)",
            "execute_script",
            "exact symbol or text searches",
            "repository search tools",
            "fewer than 8 items",
            "inspected directly",
            "8 to 64 candidates",
            "run-artifact scan",
            "semantic filtering or ranking in JavaScript",
            "compact result",
        ];

        for phase in ELIGIBLE_PHASES {
            let guidance = decision_guidance(phase, true);
            for needle in needles {
                assert!(
                    guidance.contains(needle),
                    "the enabled guidance for phase {:?} must contain {needle}",
                    phase
                );
            }
        }
    }

    #[test]
    fn when_enabled_guidance_checked_given_any_eligible_phase_then_no_forbidden_phrase_appears() {
        for phase in ELIGIBLE_PHASES {
            let guidance = decision_guidance(phase, true).to_ascii_lowercase();
            for forbidden in FORBIDDEN_PHRASES {
                assert!(
                    !guidance.contains(forbidden),
                    "the enabled guidance for phase {:?} must not contain {forbidden}",
                    phase
                );
            }
        }
    }

    #[test]
    fn when_guidance_requested_given_jeff_disabled_then_empty_for_every_phase() {
        for phase in ALL_PHASES {
            assert_eq!(
                decision_guidance(phase, false),
                "",
                "phase {:?} must receive no guidance while jeff is disabled",
                phase
            );
        }
    }
}
