//! The tickets agent: the tickets pass.
//!
//! Holds no long-lived session. Every specification runs one fresh pass in a
//! fresh transcript, so nothing from an earlier pass is carried over; the
//! transcript is thrown away once the ticket set has been handed to the
//! orchestrator. This is the one place on this side of the boundary where the
//! specification object is rendered to markdown.

use crate::Config;
use crate::api::Message;
use crate::prompts;
use crate::specification::Specification;
use crate::tickets::{Ticket, TicketSet};
use crate::tools::{Phase, Source};
use crate::triage::TriageReport;

use super::FailureKind;
use super::InvocationContext;
use super::agent::{self, Stop};

/// Why one tickets pass returned.
#[derive(Debug)]
pub enum Outcome {
    /// The tickets agent called `finish_tickets`: carries the ordered set it
    /// handed over in that call, and nothing else from the pass.
    Handoff(TicketSet),
    /// The model ended its turn without calling `finish_tickets`. It may be
    /// done, or it may be waiting for the user -- the API cannot tell the two
    /// apart.
    TurnEnd,
    /// The loop broke off on an error or the step limit; the detail is already
    /// on screen.
    Failed(FailureKind),
}

/// Turn the specification object into an ordered ticket set and hand it over.
///
/// One fresh transcript per call: nothing from an earlier pass is carried over.
/// The specification is rendered to markdown here and nowhere else on the
/// tickets side of the boundary, so the tickets agent receives exactly the
/// document the spec agent's object describes.
pub fn to_tickets(config: &Config, scope: &str, specification: &Specification) -> Outcome {
    to_tickets_in(config, scope, specification, InvocationContext::default())
}

/// The same fresh tickets pass with an explicit invocation context.
pub(crate) fn to_tickets_in(
    config: &Config,
    scope: &str,
    specification: &Specification,
    invocation: InvocationContext<'_>,
) -> Outcome {
    let mut messages = vec![
        Message::system(format!("{}{}", prompts::TICKETS_SYSTEM_PROMPT, scope)),
        Message::user(format!(
            "{}{}",
            prompts::TICKETS_KICKOFF_PROMPT,
            specification.to_markdown()
        )),
    ];

    outcome(agent::run_agent_loop_with_context(
        &mut messages,
        config,
        Phase::Tickets,
        Source::Specification(specification),
        invocation,
    ))
}

/// Run one fresh tickets repair pass over an unchanged specification.
///
/// Triage audited the prior set against this same specification and the live
/// repository. The repair pass receives that unchanged specification, every
/// prior ticket rendered by [`Ticket::to_markdown`] in ticket-set order, and the
/// initial report rendered against that same set, in a fresh [`Phase::Tickets`]
/// transcript. Its handoff is validated by the ordinary `finish_tickets`
/// boundary against `Source::Specification`, so only a complete set that still
/// accounts for the specification is returned as repaired.
pub(crate) fn repair_tickets_in(
    config: &Config,
    scope: &str,
    specification: &Specification,
    prior_tickets: &TicketSet,
    triage_report: &TriageReport,
    invocation: InvocationContext<'_>,
) -> Outcome {
    let mut messages = vec![
        Message::system(format!("{}{}", prompts::TICKETS_SYSTEM_PROMPT, scope)),
        Message::user(format!(
            "{}{}",
            prompts::TICKETS_REPAIR_KICKOFF_PROMPT,
            repair_context(specification, prior_tickets, triage_report)
        )),
    ];

    outcome(agent::run_agent_loop_with_context(
        &mut messages,
        config,
        Phase::Tickets,
        Source::Specification(specification),
        invocation,
    ))
}

/// Render the upstream context of one repair pass: the unchanged specification,
/// every prior ticket in ticket-set order through the same renderer the ticket
/// files are written with, and the initial report rendered against that set.
fn repair_context(
    specification: &Specification,
    prior_tickets: &TicketSet,
    triage_report: &TriageReport,
) -> String {
    let rendered = prior_tickets
        .tickets
        .iter()
        .map(Ticket::to_markdown)
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "## Specification\n\n{}\n## Prior Tickets\n\n{}\n## Initial Triage Report\n\n{}",
        specification.to_markdown(),
        rendered,
        triage_report.to_markdown(prior_tickets)
    )
}

/// Map the shared loop stop to the tickets agent's outcome.
fn outcome(stop: Stop) -> Outcome {
    match stop {
        Stop::Tickets(tickets) => Outcome::Handoff(tickets),
        Stop::TurnEnd => Outcome::TurnEnd,
        Stop::Failed(kind) => Outcome::Failed(kind),
        // The tickets agent offers none of the others: only the plan and spec
        // agents hand off a document, only the code agent completes, and the
        // summary pass is the summary agent's alone.
        Stop::Summary(_) => unreachable!("the tickets agent offers no summary pass"),
        Stop::Handoff(_) => unreachable!("the tickets agent offers no plan handoff"),
        Stop::Spec(_) => unreachable!("the tickets agent offers no specification handoff"),
        Stop::Review(_) => unreachable!("the tickets agent offers no review handoff"),
        Stop::Triage(_) => unreachable!("the tickets agent offers no triage handoff"),
        Stop::Complete => unreachable!("the tickets agent offers no completion"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CallError, Outgoing, RawResponse, Transport};
    use crate::loops::test_support::JEFF_GUIDANCE;
    use crate::specification::{
        DeferredItems, ImplementationDecisions, TestingDecisions, UserStory,
    };
    use crate::triage::{AgentBrief, TriageCategory, TriageReport, TriageState, TriageTicket};
    use std::sync::{Arc, Mutex};

    const MID_URL: &str = "http://mid.test/v1/chat/completions";
    /// The standard kickoff the ordinary tickets pass has always sent, copied
    /// here as a literal so a change to the production prompt is caught.
    const STANDARD_KICKOFF_LITERAL: &str = "The specification is reproduced below. Turn it into the ordered ticket set that implements it and hand it over with `finish_tickets`. Inspect the codebase read-only as needed; do not implement anything.\n\n# Technical specification\n\n";

    /// The specification the repair fixture was sliced from, copied here as an
    /// independent literal so the repair context is checked against known text
    /// rather than against the production renderer.
    const SPECIFICATION_MARKDOWN_LITERAL: &str = r#"# Repair a sliced ticket set

## 1. Problem Statement

Triage found slicing defects in the draft ticket set.

## 2. Solution Overview

Correct the set against the unchanged specification.

## 3. User Stories & Acceptance Criteria

1. **First slice**

The first slice survives the repair.

- The first slice survives repair.

2. **Second slice**

The second slice survives the repair.

- The second slice survives repair.

## 4. Implementation Decisions

### Module Architecture

The tickets loop owns the repair pass.

### Data Models & Contracts

The handoff stays a complete TicketSet.

### ADR Compliance

Mirrors the fresh tickets pass convention.

## 5. Testing Decisions & Seams

### Test Seams

repair_tickets_in.

### Coverage Strategy

Unit tests over the repair pass.

### Prior Art

The triage pass tests.

## 6. Out of Scope

None.
"#;

    /// The first prior ticket, copied here as an independent literal.
    const FIRST_TICKET_MARKDOWN_LITERAL: &str = r#"---
id: "1-first"
blocked_by: []
blocks: []
---

# 1-first: First slice

## Objective

Deliver First slice end to end.

## Acceptance Criteria

- The first slice survives repair.

## Context & Boundaries

**Prerequisites assumed:** The crate builds.

**Out of scope for this ticket:**

None.

## Scope of Changes

- Change what First slice needs.

## Test Expectations

- when_running_the_slice_given_setup_then_passes

## Verification Gate

The exact terminal command below must exit with code 0:

```bash
cargo test tickets
```
"#;

    /// The second prior ticket, copied here as an independent literal.
    const SECOND_TICKET_MARKDOWN_LITERAL: &str = r#"---
id: "2-second"
blocked_by:
  - "1-first"
blocks: []
---

# 2-second: Second slice

## Objective

Deliver Second slice end to end.

## Acceptance Criteria

- The second slice survives repair.

## Context & Boundaries

**Prerequisites assumed:** The crate builds.

**Out of scope for this ticket:**

None.

## Scope of Changes

- Change what Second slice needs.

## Test Expectations

- when_running_the_slice_given_setup_then_passes

## Verification Gate

The exact terminal command below must exit with code 0:

```bash
cargo test tickets
```
"#;

    /// The initial report rendered against the prior set, copied here as an
    /// independent literal.
    const TRIAGE_REPORT_MARKDOWN_LITERAL: &str = r#"# Ticket triage report

## 1-first: First slice

- **Category:** enhancement
- **State:** ready-for-agent
- **Notes:**
  - 1-first needs no change beyond the reported repair.
### Agent Brief

**Target behavior:** Deliver First slice.

**Acceptance criteria:**

- 1-first is delivered.

**Out of scope:**

- None.

**Blocked by:** None.

## 2-second: Second slice

- **Category:** enhancement
- **State:** ready-for-agent
- **Notes:**
  - 2-second needs no change beyond the reported repair.
### Agent Brief

**Target behavior:** Deliver Second slice.

**Acceptance criteria:**

- 2-second is delivered.

**Out of scope:**

- None.

**Blocked by:** `1-first`
"#;

    /// A transport that serves canned chat-completions bodies in order and
    /// records every request body it saw. Running out of bodies fails the test:
    /// it means the pass sent a request the script did not expect.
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
                "the tickets pass made an unexpected extra request"
            );
            Ok(RawResponse {
                status: 200,
                body: bodies.remove(0),
            })
        }
    }

    fn config(transport: Arc<dyn Transport>) -> Config {
        Config::new(MID_URL, "mid-model", Some("mid-key".to_string()))
            .with_smoll("https://smoll.test/v1/messages", "smoll-model", "smoll-key")
            .with_transport(transport)
    }

    /// One chat-completions assistant message: optional text and the given
    /// (name, arguments) tool calls.
    fn reply(content: Option<&str>, calls: &[(&str, String)]) -> String {
        let tool_calls: Vec<serde_json::Value> = calls
            .iter()
            .enumerate()
            .map(|(index, (name, arguments))| {
                serde_json::json!({
                    "id": format!("call-{index}"),
                    "type": "function",
                    "function": { "name": name, "arguments": arguments },
                })
            })
            .collect();
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": content,
                    "tool_calls": tool_calls,
                }
            }]
        })
        .to_string()
    }

    /// The (role, content) pairs of one recorded request.
    fn messages(body: &serde_json::Value) -> Vec<(String, String)> {
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|message| {
                (
                    message["role"].as_str().unwrap_or_default().to_string(),
                    message["content"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    /// The tools one recorded request advertised, in order.
    fn tool_names(body: &serde_json::Value) -> Vec<String> {
        body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    /// The unchanged specification the prior set was sliced from.
    fn specification() -> Specification {
        Specification {
            feature_name: "Repair a sliced ticket set".to_string(),
            problem_statement: "Triage found slicing defects in the draft ticket set.".to_string(),
            solution_overview: "Correct the set against the unchanged specification.".to_string(),
            user_stories: vec![
                UserStory {
                    title: "First slice".to_string(),
                    requirement: "The first slice survives the repair.".to_string(),
                    acceptance_criteria: vec!["The first slice survives repair.".to_string()],
                },
                UserStory {
                    title: "Second slice".to_string(),
                    requirement: "The second slice survives the repair.".to_string(),
                    acceptance_criteria: vec!["The second slice survives repair.".to_string()],
                },
            ],
            implementation_decisions: ImplementationDecisions {
                module_architecture: "The tickets loop owns the repair pass.".to_string(),
                data_models_and_contracts: "The handoff stays a complete TicketSet.".to_string(),
                adr_compliance: "Mirrors the fresh tickets pass convention.".to_string(),
            },
            testing_decisions: TestingDecisions {
                test_seams: "repair_tickets_in.".to_string(),
                coverage_strategy: "Unit tests over the repair pass.".to_string(),
                prior_art: "The triage pass tests.".to_string(),
            },
            out_of_scope: Vec::new(),
            deferred_items: DeferredItems {
                operational_risks: String::new(),
                follow_up_work: String::new(),
            },
        }
    }

    /// One ticket carrying the criterion its specification story requires.
    fn ticket(id: &str, title: &str, blocked_by: &[String], criterion: &str) -> Ticket {
        Ticket {
            id: id.to_string(),
            blocked_by: blocked_by.to_vec(),
            blocks: Vec::new(),
            title: title.to_string(),
            objective: format!("Deliver {title} end to end."),
            acceptance_criteria: vec![criterion.to_string()],
            prerequisites_assumed: "The crate builds.".to_string(),
            out_of_scope: Vec::new(),
            scope_of_changes: vec![format!("Change what {title} needs.")],
            test_expectations: vec!["when_running_the_slice_given_setup_then_passes".to_string()],
            verification_gate: "cargo test tickets".to_string(),
        }
    }

    /// The complete prior set, in ticket-set order, with one dependency edge.
    fn prior_tickets() -> TicketSet {
        TicketSet {
            tickets: vec![
                ticket(
                    "1-first",
                    "First slice",
                    &[],
                    "The first slice survives repair.",
                ),
                ticket(
                    "2-second",
                    "Second slice",
                    &["1-first".to_string()],
                    "The second slice survives repair.",
                ),
            ],
        }
    }

    /// One ready classification per prior ticket, rendered in prior-set order.
    fn prior_report(tickets: &TicketSet) -> TriageReport {
        TriageReport {
            tickets: tickets
                .tickets
                .iter()
                .map(|ticket| TriageTicket {
                    ticket_id: ticket.id.clone(),
                    ticket_title: ticket.title.clone(),
                    category: TriageCategory::Enhancement,
                    state: TriageState::ReadyForAgent,
                    notes: vec![format!(
                        "{} needs no change beyond the reported repair.",
                        ticket.id
                    )],
                    blocker_explanation: None,
                    agent_brief: Some(AgentBrief {
                        target_behavior: format!("Deliver {}.", ticket.title),
                        acceptance_criteria: vec![format!("{} is delivered.", ticket.id)],
                        out_of_scope: vec!["None.".to_string()],
                        blocked_by: ticket.blocked_by.clone(),
                    }),
                })
                .collect(),
        }
    }

    /// The arguments of one finish_tickets call carrying the set.
    fn finish_tickets_call(tickets: &TicketSet) -> String {
        serde_json::json!({ "tickets": tickets }).to_string()
    }

    /// The repair pass is handed a fresh tickets-phase transcript: the tickets
    /// system and repair kickoff prompts, the unchanged specification, every
    /// prior ticket rendered by the ticket renderer in ticket-set order, and
    /// the initial report rendered against that same set. Its one request
    /// advertises the tickets-phase tool contract.
    #[test]
    fn when_repairing_tickets_given_prior_set_and_findings_then_uses_fresh_tickets_phase_context() {
        let specification = specification();
        let prior = prior_tickets();
        let report = prior_report(&prior);

        let script = Script::new(vec![reply(
            None,
            &[("finish_tickets", finish_tickets_call(&prior))],
        )]);
        let config = config(script.clone());

        match repair_tickets_in(
            &config,
            "The project root is the working directory.",
            &specification,
            &prior,
            &report,
            InvocationContext::default(),
        ) {
            Outcome::Handoff(handed) => assert_eq!(handed, prior),
            other => panic!("expected the repair handoff, got {other:?}"),
        }

        let requests = script.requests();
        assert_eq!(
            requests.len(),
            1,
            "the repair pass must be one request away from its handoff"
        );
        let transcript = messages(&requests[0]);
        assert_eq!(
            transcript.len(),
            2,
            "the transcript is fresh: the tickets prompts and the repair context, nothing else"
        );
        assert_eq!(transcript[0].0, "system");
        assert!(transcript[0].1.contains(prompts::TICKETS_SYSTEM_PROMPT));
        assert!(
            transcript[0]
                .1
                .contains("The project root is the working directory.")
        );
        assert_eq!(transcript[1].0, "user");
        assert!(
            transcript[1]
                .1
                .contains(prompts::TICKETS_REPAIR_KICKOFF_PROMPT),
            "the repair kickoff must open the repair context"
        );

        let context = &transcript[1].1;
        assert!(
            context.contains(SPECIFICATION_MARKDOWN_LITERAL),
            "the unchanged specification literal is missing from the repair context"
        );
        let first_ticket = context
            .find(FIRST_TICKET_MARKDOWN_LITERAL)
            .expect("the first prior ticket is missing from the repair context");
        let second_ticket = context
            .find(SECOND_TICKET_MARKDOWN_LITERAL)
            .expect("the second prior ticket is missing from the repair context");
        assert!(
            first_ticket < second_ticket,
            "the prior tickets must be carried in ticket-set order"
        );
        assert!(
            context.contains(TRIAGE_REPORT_MARKDOWN_LITERAL),
            "the initial report literal is missing from the repair context"
        );
        assert_eq!(
            tool_names(&requests[0]),
            ["execute_script", "finish_tickets"],
            "the repair pass must offer the tickets-phase tool contract"
        );
    }

    /// A structurally valid but incomplete handoff is rejected by the real
    /// ticket parser and specification validation: the rejection reaches the
    /// model, and only the corrected complete set is returned as repaired.
    #[test]
    fn when_repairing_tickets_given_invalid_handoff_then_accepts_only_a_valid_complete_set() {
        let specification = specification();
        let prior = prior_tickets();
        let report = prior_report(&prior);

        let mut incomplete = prior.clone();
        incomplete.tickets[1].acceptance_criteria =
            vec!["The second slice was rewritten.".to_string()];

        let script = Script::new(vec![
            reply(
                None,
                &[("finish_tickets", finish_tickets_call(&incomplete))],
            ),
            reply(None, &[("finish_tickets", finish_tickets_call(&prior))]),
        ]);
        let config = config(script.clone());

        match repair_tickets_in(
            &config,
            "",
            &specification,
            &prior,
            &report,
            InvocationContext::default(),
        ) {
            Outcome::Handoff(handed) => {
                assert_eq!(handed, prior);
                assert_ne!(
                    handed, incomplete,
                    "the rejected incomplete handoff must never be returned as repaired"
                );
            }
            other => panic!("the corrected handoff must end the pass, got {other:?}"),
        }

        let requests = script.requests();
        assert_eq!(
            requests.len(),
            2,
            "a rejected handoff must not end the repair pass"
        );
        let rejection = messages(&requests[1])
            .into_iter()
            .filter(|(role, _)| role == "tool")
            .map(|(_, content)| content)
            .find(|content| content.contains("criterion"))
            .expect("the specification rejection reaches the model as a tool result");
        assert!(
            rejection.contains("The second slice survives repair."),
            "the rejection must name the dropped criterion: {rejection}"
        );
    }

    /// Regression: the ordinary tickets pass still sends its original kickoff
    /// and specification, with none of the repair context.
    #[test]
    fn when_running_standard_ticket_pass_given_existing_kickoff_then_preserves_standard_prompt() {
        let specification = specification();
        let tickets = prior_tickets();

        let script = Script::new(vec![reply(
            None,
            &[("finish_tickets", finish_tickets_call(&tickets))],
        )]);
        let config = config(script.clone());

        match to_tickets_in(
            &config,
            "The project root is the working directory.",
            &specification,
            InvocationContext::default(),
        ) {
            Outcome::Handoff(handed) => assert_eq!(handed, tickets),
            other => panic!("expected the standard tickets handoff, got {other:?}"),
        }

        let requests = script.requests();
        assert_eq!(requests.len(), 1);
        let transcript = messages(&requests[0]);
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[0].0, "system");
        assert!(transcript[0].1.contains(prompts::TICKETS_SYSTEM_PROMPT));
        assert_eq!(transcript[1].0, "user");
        assert_eq!(
            transcript[1].1,
            format!("{STANDARD_KICKOFF_LITERAL}{SPECIFICATION_MARKDOWN_LITERAL}"),
            "the standard tickets pass must keep its existing kickoff unchanged"
        );
    }

    /// Boundary/unauthorized case: the tickets pass is excluded from decision
    /// guidance even when Jeff is configured, so its system message stays the
    /// unchanged tickets prompt followed by the scope.
    #[test]
    fn when_tickets_or_summary_pass_built_given_jeff_configured_then_no_guidance_appended() {
        let specification = specification();
        let script = Script::new(vec![reply(None, &[])]);
        let config = config(script.clone()).with_jeff(
            "http://jeff.test/v1/chat/completions",
            "jeff-model",
            Some("jeff-key".to_string()),
        );
        let scope = "# the approved tickets scope";

        assert!(matches!(
            to_tickets_in(&config, scope, &specification, InvocationContext::default()),
            Outcome::TurnEnd
        ));

        let requests = script.requests();
        assert_eq!(requests.len(), 1, "the tickets pass sent one request");
        let first = requests[0]["messages"][0]["content"]
            .as_str()
            .expect("the first request carries a system message");
        assert_eq!(
            first,
            format!("{}{}", prompts::TICKETS_SYSTEM_PROMPT, scope),
            "the tickets system message stays prompt and scope only"
        );
        assert!(
            !first.contains(JEFF_GUIDANCE),
            "the tickets pass carries no decision guidance"
        );
    }
}
