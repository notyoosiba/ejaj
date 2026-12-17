//! The review agent: the post-queue review pass.
//!
//! Runs unattended in a fresh transcript after each resolved ticket-queue
//! round. Receives the specification, the tickets executed so far, the
//! cumulative queue report, and any prior review rounds from this run; inspects
//! the repository read-only with `execute_script`; and ends on `finish_review`
//! carrying a [`ReviewReport`].

use crate::Config;
use crate::api::Message;
use crate::prompts;
use crate::review::{ReviewReport, render_reviews};
use crate::specification::Specification;
use crate::tickets::Ticket;
use crate::tools::{Phase, Source};

use super::FailureKind;
use super::InvocationContext;
use super::agent::{self, Stop};

/// Why one [`audit`] returned.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Outcome {
    /// The review agent called `finish_review`: carries the validated review
    /// report for this round.
    Handoff(ReviewReport),
    /// The model ended its turn without calling `finish_review`.
    TurnEnd,
    /// The loop broke off on an error or the step limit; the detail is already
    /// on screen.
    Failed(FailureKind),
}

/// The upstream context one review round reads: the caller's scope, the
/// specification, the tickets executed so far, the cumulative queue report, any
/// prior review rounds, and the identifiers a review may reference.
pub(crate) struct ReviewInputs<'a> {
    pub(crate) scope: &'a str,
    pub(crate) specification: &'a Specification,
    pub(crate) tickets: &'a [Ticket],
    pub(crate) report: &'a str,
    pub(crate) prior_reviews: &'a [ReviewReport],
    pub(crate) existing_ticket_ids: &'a [String],
}

/// Run one review round over the repository and the run's artifacts.
pub fn audit(
    config: &Config,
    scope: &str,
    specification: &Specification,
    tickets: &[Ticket],
    report: &str,
    prior_reviews: &[ReviewReport],
    existing_ticket_ids: &[String],
) -> Outcome {
    audit_in(
        config,
        ReviewInputs {
            scope,
            specification,
            tickets,
            report,
            prior_reviews,
            existing_ticket_ids,
        },
        InvocationContext::default(),
    )
}

/// The same fresh review round with an explicit invocation context.
pub(crate) fn audit_in(
    config: &Config,
    inputs: ReviewInputs<'_>,
    invocation: InvocationContext<'_>,
) -> Outcome {
    let mut messages = vec![
        Message::system(format!(
            "{}{}{}",
            prompts::REVIEW_SYSTEM_PROMPT,
            inputs.scope,
            prompts::decision_guidance(Phase::Review, config.has_jeff())
        )),
        Message::user(format!(
            "{}{}",
            prompts::REVIEW_KICKOFF_PROMPT,
            kickoff(
                inputs.specification,
                inputs.tickets,
                inputs.report,
                inputs.prior_reviews
            )
        )),
    ];

    match agent::run_agent_loop_with_context(
        &mut messages,
        config,
        Phase::Review,
        Source::Review(inputs.existing_ticket_ids),
        invocation,
    ) {
        Stop::Review(report) => Outcome::Handoff(report),
        Stop::Triage(_) => unreachable!("the review agent offers no triage handoff"),
        Stop::TurnEnd => Outcome::TurnEnd,
        Stop::Failed(kind) => Outcome::Failed(kind),
        Stop::Summary(_) => unreachable!("the review agent offers no summary pass"),
        Stop::Handoff(_) => unreachable!("the review agent offers no plan handoff"),
        Stop::Spec(_) => unreachable!("the review agent offers no specification handoff"),
        Stop::Tickets(_) => unreachable!("the review agent offers no ticket handoff"),
        Stop::Complete => unreachable!("the review agent offers no completion"),
    }
}

/// Render the upstream context for a review round: the specification, every
/// ticket executed so far, the cumulative queue report, and any prior review
/// rounds.
fn kickoff(
    specification: &Specification,
    tickets: &[Ticket],
    report: &str,
    prior_reviews: &[ReviewReport],
) -> String {
    let rendered_tickets = tickets
        .iter()
        .map(Ticket::to_markdown)
        .collect::<Vec<_>>()
        .join("\n");
    let prior = if prior_reviews.is_empty() {
        "(none — this is review round 1)\n".to_string()
    } else {
        render_reviews(prior_reviews)
    };

    format!(
        "## Specification\n\n{}\n\
         ## Executed Tickets\n\n{}\n\
         ## Queue Report\n\n{}\n\
         ## Prior Review Rounds\n\n{}",
        specification.to_markdown(),
        rendered_tickets,
        report.trim(),
        prior
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CallError, Outgoing, RawResponse, Transport};
    use crate::loops::test_support::JEFF_GUIDANCE;
    use crate::specification::{
        DeferredItems, ImplementationDecisions, Specification, TestingDecisions, UserStory,
    };
    use std::sync::{Arc, Mutex};

    /// A transport that serves canned chat-completions replies in order and
    /// records every request body it saw.
    struct Script {
        bodies: Mutex<Vec<String>>,
        requests: Mutex<Vec<serde_json::Value>>,
    }

    impl Script {
        fn new(bodies: Vec<String>) -> Arc<Script> {
            Arc::new(Script {
                bodies: Mutex::new(bodies),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<serde_json::Value> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Transport for Script {
        fn send(&self, outgoing: &Outgoing) -> Result<RawResponse, CallError> {
            self.requests.lock().unwrap().push(outgoing.body.clone());
            let mut bodies = self.bodies.lock().unwrap();
            assert!(
                !bodies.is_empty(),
                "the review pass made an unexpected extra request"
            );
            Ok(RawResponse {
                status: 200,
                body: bodies.remove(0),
            })
        }
    }

    fn answer(text: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": text,
                    "tool_calls": [],
                }
            }]
        })
        .to_string()
    }

    fn config(script: Arc<Script>) -> Config {
        Config::new(
            "http://script.test/v1/chat/completions",
            "test-model",
            Some("test-key".to_string()),
        )
        .with_transport(script)
    }

    fn specification() -> Specification {
        Specification {
            feature_name: "Review the resolved queue".to_string(),
            problem_statement: "The queue round has no post-queue audit.".to_string(),
            solution_overview: "Inspect the repository and report findings.".to_string(),
            user_stories: vec![UserStory {
                title: "Audit the round".to_string(),
                requirement: "Every resolved round is reviewed.".to_string(),
                acceptance_criteria: vec!["A finding names its evidence.".to_string()],
            }],
            implementation_decisions: ImplementationDecisions {
                module_architecture: "The review loop owns the pass.".to_string(),
                data_models_and_contracts: "The report is typed.".to_string(),
                adr_compliance: "Mirrors the triage convention.".to_string(),
            },
            testing_decisions: TestingDecisions {
                test_seams: "The review pass boundary.".to_string(),
                coverage_strategy: "Unit tests over the pass.".to_string(),
                prior_art: "The triage pass tests.".to_string(),
            },
            out_of_scope: Vec::new(),
            deferred_items: DeferredItems {
                operational_risks: String::new(),
                follow_up_work: String::new(),
            },
        }
    }

    /// The first system message the review pass sends is the unchanged review
    /// prompt, then the scope, then the review phase's guidance, in that order.
    #[test]
    fn when_session_started_given_jeff_configured_then_first_message_is_prompt_scope_and_guidance_in_order()
     {
        let script = Script::new(vec![answer("ready for the review")]);
        let config = config(script.clone()).with_jeff(
            "http://jeff.test/v1/chat/completions",
            "jeff-model",
            Some("jeff-key".to_string()),
        );
        let scope = "# the approved review scope";

        assert!(matches!(
            audit(&config, scope, &specification(), &[], "", &[], &[]),
            Outcome::TurnEnd
        ));

        let requests = script.requests();
        assert_eq!(requests.len(), 1, "the review pass sent one request");
        let first = requests[0]["messages"][0]["content"]
            .as_str()
            .expect("the first request carries a system message");
        assert_eq!(
            first,
            format!(
                "{}{}{}",
                prompts::REVIEW_SYSTEM_PROMPT,
                scope,
                JEFF_GUIDANCE
            ),
            "the review system prompt, scope and review guidance keep their order"
        );
    }

    /// Empty/zero/nil boundary: without Jeff configured the appended guidance is
    /// empty, so the first system message is exactly the prompt followed by the
    /// scope, byte for byte.
    #[test]
    fn when_session_started_given_jeff_not_configured_then_first_message_is_byte_identical_to_before()
     {
        let script = Script::new(vec![answer("ready for the review")]);
        let config = config(script.clone());
        let scope = "# the approved review scope";

        assert!(matches!(
            audit(&config, scope, &specification(), &[], "", &[], &[]),
            Outcome::TurnEnd
        ));

        let requests = script.requests();
        let first = requests[0]["messages"][0]["content"]
            .as_str()
            .expect("the first request carries a system message");
        assert_eq!(
            first,
            format!("{}{}", prompts::REVIEW_SYSTEM_PROMPT, scope),
            "no guidance is appended while Jeff is not configured"
        );
        assert!(
            !first.contains("tools.decide"),
            "the disabled first message carries no decision guidance"
        );
    }
}
